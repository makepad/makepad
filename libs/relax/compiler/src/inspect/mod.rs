//! makepad inspect: a running program answers questions about itself. One thread per `makepad run`
//! listens on a Unix socket next to a discovery file in the temp dir; a client (`makepad inspect
//! <pid|app|all> <command>`, or any agent speaking the line protocol) sends one request per line
//! and reads JSON lines back, ending with an `end` line.
//!
//! The basics never need the owner thread: thread lists and stacks come from the OS and the code
//! tables, waits from the lock-free wait registry, events from this module's own queue. Only names
//! and lines of JIT frames ask the owner (Job class: served inside its pumps too), with a short
//! timeout after which the reply says what it could not resolve.

//! This module is what the runtime itself needs of it: the endpoint, the events, ledgers and
//! recorders the JIT writes into, stack capture and naming. The command router, the analysis
//! commands and the client are the downstream crate relax-inspect, which plugs in through
//! [`register_server`]; a binary without it answers only what a hang is diagnosed by.

pub mod backtrace;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod cfi;
pub mod client;
pub mod codever;
pub mod engine_req;
pub mod eval;
pub mod events;
pub mod experiments;
pub mod flightrec;
pub mod hang;
#[cfg(test)]
pub(crate) use hang::budget_deadlock;
pub mod heap;
mod hooks;
pub use hooks::{register_server, Server};
/// What relax-inspect reads of the runtime that is not public otherwise.
#[doc(hidden)]
pub mod host;
pub mod instrument;
pub mod mem;
mod names;
pub use names::{hot_name, plain_name};

/// Of each of `slots`: whether a `#[relax(hot)]` or a level of the source covers it (as far as the
/// front is loaded), and whether it runs a build in full. Empty: the owner did not answer.
pub fn hot_classes(slots: Vec<u32>) -> std::collections::HashMap<u32, (bool, bool)> {
    crate::owner::call_within(crate::owner::Class::Job, 5_000, move || {
        // SAFETY: the owner keeps the unit through this call.
        let Some(u) = (unsafe { crate::jit::cur_unit().as_ref() }) else { return Default::default() };
        slots.into_iter().filter(|&id| (id as usize) < u.fns.len()).map(|id| {
            let named = u.hydrate.pool_bridge().is_none() || u.published_slot_key(id).is_some();
            (id, (named && crate::jit::is_marked(u, id), u.pool_verdict(id).is_some_and(|v| v.rank == relax_pool_wire::TierRank::O3Full)))
        }).collect()
    }).unwrap_or_default()
}
pub use names::plain_name as asm_plain;
pub mod natbin;
pub mod patches;
pub mod probes;
pub mod pstream;
pub mod remarks;
pub mod run_view;
pub mod sample;
pub mod snapshot;
pub mod symbols;
/// PE images' PDB public symbols (Windows host frame names)
mod pdb;
pub mod threads;
pub mod tierlog;
pub mod timeline;
pub mod vars;

/// Windows x64: host frames are stepped by their PE unwind info, under cfi's interface
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod pe_unwind;
#[cfg(all(windows, target_arch = "x86_64"))]
pub use pe_unwind as cfi;

#[cfg(not(all(target_arch = "x86_64", any(target_os = "linux", windows))))]
pub mod cfi {
    //! (x86_64 Linux and Windows only: other targets walk host frames by their frame pointers)
    pub fn refresh() {}
}

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use relax_session::sync::Mutex;

/// The inspect thread runs (a socket is listening).
static STARTED: AtomicBool = AtomicBool::new(false);
/// `makepad run --agent`: panics park, events also go to stderr.
pub static AGENT: AtomicBool = AtomicBool::new(false);
/// os id of the inspect threads (not captured: they are the ones asking)
pub static SERVER_TIDS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
pub static APP: Mutex<String> = Mutex::new(String::new());

pub use makepad_remote::{json_str, now_ms, Out, Req};

/// The `watch` service's sink: every event also goes to clients following it over makepad-remote.
pub static WATCH: std::sync::OnceLock<makepad_remote::watch::WatchSink> = std::sync::OnceLock::new();

fn server_thread_enter() {
    SERVER_TIDS.lock().unwrap().push(threads::self_os_id());
    heap::exclude_this_thread();
}

fn server_thread_exit() {
    let me = threads::self_os_id();
    SERVER_TIDS.lock().unwrap().retain(|t| *t != me);
}

/// A test harness's endpoint: there to answer when the run hangs. A test's panic and stale access
/// are the test's (nothing parks), and its output says nothing about the endpoint.
static TEST_RUN: AtomicBool = AtomicBool::new(false);

/// [`start`] for a test run.
pub fn start_for_test(app: &str) {
    TEST_RUN.store(true, Relaxed);
    start(app);
}

/// `why-hung` on stderr: for a wait that should not last, whether or not anyone can attach.
pub fn say_why_hung(what: &str) {
    fn answer(req: &Req, out: &mut Out) {
        hang::why_hung(req, out);
    }
    let _k = crate::zone_alloc::kept();
    let bytes = makepad_remote::cmd::answer(answer, "why-hung");
    eprintln!("relax: {what}: where the threads wait:\n{}", String::from_utf8_lossy(&bytes));
}

/// A retiring domain's outstanding threads, using the same wait registry and
/// stack capture as `why-hung`. No timed probe decides their lifetime.
pub fn say_teardown_threads(domain: u32, pending: &[(String, u64)]) {
    let _kept = crate::zone_alloc::kept();
    let captures = match capture_all(&|t| pending.iter().any(|(_, id)| *id != 0 && *id == t.os_id)) {
        Ok(captures) => captures,
        Err(error) => {
            eprintln!("relax domain: {domain}: teardown stacks unavailable: {error}");
            return;
        }
    };
    let waits = crate::waits::snapshot();
    let threads: Vec<_> = captures.iter().map(|c| c.t.clone()).collect();
    let frames: Vec<_> = captures.iter().map(|c| c.frames.clone()).collect();
    let mut partial = Vec::new();
    let symbols = symbolise_within(&frames, &mut partial, 300);
    for (name, id) in pending {
        let Some(index) = captures.iter().position(|c| *id != 0 && c.t.os_id == *id) else {
            eprintln!("relax domain: {domain}: thread {name}: {}", if *id == 0 { "reserved, not entered yet" } else { "exited during capture" });
            continue;
        };
        let c = &captures[index];
        let blocked = waits.iter().find(|w| w.thread == c.t.handle && w.kind != crate::waits::Kind::None)
            .map(|w| wait_text(w, &threads)).unwrap_or_else(|| c.t.state.to_string());
        eprintln!("relax domain: {domain}: thread {name} ({}): {blocked}", c.t.os_id);
        if let Some(error) = c.err {
            eprintln!("  stack unavailable: {error}");
        }
        for frame in &symbols[index] {
            eprintln!("  {} {}", frame.name, frame.at);
        }
    }
    for note in partial { eprintln!("relax domain: {domain}: {note}"); }
}

/// What the run's command line, `MAKEPAD_REMOTE` and the per-user setting ask of its endpoint: the
/// one rule a native build's app reads too ([`makepad_remote::ask`]), so `makepad run` opens it
/// exactly when the same app built natively would.
pub fn remote_request() -> makepad_remote::ask::Request {
    let args = crate::os::proc::args_bytes().into_iter().map(|a| String::from_utf8_lossy(&a).into_owned());
    makepad_remote::ask::request_for(args, std::env::var("MAKEPAD_REMOTE").ok().as_deref())
}

/// Starts the inspect thread for program `app` (once per process; RELAX_INSPECT=0: off).
pub fn start(app: &str) {
    if std::env::var("RELAX_INSPECT").map_or(false, |v| v == "0") || STARTED.swap(true, Relaxed) {
        return;
    }
    let _k = crate::zone_alloc::kept();
    *APP.lock().unwrap() = app.to_string();
    let pid = std::process::id();
    let log = crate::tui::session_log_path().map(|p| p.display().to_string()).unwrap_or_default();
    // run_dir: the cache this run uses (devhub's JIT cache clear names the apps running on it)
    let run_dir = crate::dirs::relax_dir().display().to_string();
    let extra = format!(",\"session_log\":{},\"run\":{},\"run_dir\":{},\"agent\":{},\"test_run\":{}", json_str(&log), json_str(crate::jit::PROVENANCE), json_str(&run_dir), AGENT.load(Relaxed), TEST_RUN.load(Relaxed));
    // the run's own live log (its path crosses each restart, while this pid does not)
    let extra = format!("{extra},\"live_log\":{}", json_str(&crate::reload::live_log_file()));
    // the parent this run stands behind (Windows, macOS: restart_parent.rs), whose pid stays
    let run_pid = crate::restart_parent::parent_pid();
    let extra = match run_pid {
        Some(parent) => format!("{extra},\"restart_parent\":{parent}"),
        None => extra,
    };
    let endpoint = makepad_remote::Endpoint::new(app);
    endpoint.set_hooks(makepad_remote::Hooks { enter: server_thread_enter, exit: server_thread_exit });
    endpoint.register_cmd(dispatch);
    // SPEC-V: every answer says whether the code it observed has its borrow-check verdict
    endpoint.set_end_fields(|s| s.push_str(if crate::reload::observations_verified() { ",\"verified\":true" } else { ",\"verified\":false" }));
    let _ = WATCH.set(endpoint.register_watch_with(events::remote_watcher_opened, events::remote_watcher_closed));
    // the same events for an observer that is not a watcher (devhub): a parked panic waits
    // for it to decide, but reading the events never arms the detectors a watcher pays for
    endpoint.register("observe", 1, makepad_remote::watch::service_with(endpoint.ring().clone(), events::observer_opened, events::observer_closed));
    hooks::services(&endpoint);
    serve_first_services(&endpoint);
    for (name, version, factory) in HOST_SERVICES.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        endpoint.register(name, *version, factory.clone());
    }
    *ENDPOINT.lock().unwrap_or_else(|e| e.into_inner()) = Some(endpoint.clone());
    let tool = crate::tool_name();
    let sock = match endpoint.listen_unix(&extra) {
        Ok(s) => s,
        Err(e) => {
            // (also when the run is silent: nothing else would say why inspect finds no socket)
            eprintln!("[{tool}-remote] pid={pid} app={app}: {tool} inspect cannot reach this run: {e}");
            return;
        }
    };
    // (a `--silent` run's stderr is the program's: a test reading it sees only the program; on a
    // person's terminal the line shows only for a run launched to be driven, or --verbose, while a
    // log always has it: devhub finds a window manager's client by it)
    let told = remote_request() == makepad_remote::ask::Request::On || crate::run::VERBOSE.load(Relaxed) || !crate::tui::stderr_is_terminal();
    if crate::harness::live::enabled() || told && !TEST_RUN.load(Relaxed) && !crate::run::silent() {
        eprintln!("{}", makepad_remote::startup_line(tool, pid, app, &sock));
        if let Some(run_pid) = run_pid {
            eprintln!("[{tool}-remote] run={run_pid} pid={pid}");
        }
    } else {
        crate::tui::log_only(&makepad_remote::startup_line(tool, pid, app, &sock));
        if let Some(run_pid) = run_pid {
            crate::tui::log_only(&format!("[{tool}-remote] run={run_pid} pid={pid}"));
        }
    }
    events::start();
    timeline::hitch_init();
    flightrec::init();
    if AGENT.load(Relaxed) {
        timeline::set_frame_watch(true);
    }
    heap::start_at_load();
}

fn dispatch(req: &Req, out: &mut Out) {
    let Some(_at_the_run) = crate::run_threads::request(makepad_remote::cmd::asker_pid() == std::process::id()) else {
        // (this process asks itself, from the run that ends: the next run waits for it)
        out.err("the run that asks this has ended");
        return;
    };
    // (a wait of a long command ends when the run does: `gone` says so, and so does the answer)
    out.stop_also(crate::run_threads::ending);
    let _act = activity::begin(req);
    dispatch_command(req, out);
    if crate::run_threads::ending() {
        out.line("{\"run_ended\":true,\"why\":\"the run this answers about ended while it was asked\"}");
    }
    // SPEC-V: the client prints the answer's rows, not its end line (which says `verified` too)
    if !crate::reload::observations_verified() && !matches!(req.cmd.as_str(), "help" | "ping" | "events" | "watch") {
        out.line("{\"verified\":false,\"why\":\"a patched fn runs before its borrow-check verdict; a failed verdict reverts it and the patchreverted event lists the observations it invalidates\"}");
    }
}

/// One request answered by the command router relax-inspect installed ([`register_server`]).
/// Without it, what a hang is diagnosed by still answers: `why-hung` and `jit queue`.
pub fn dispatch_command(req: &Req, out: &mut Out) {
    if let Some(server) = hooks::server() {
        return (server.command)(req, out);
    }
    match (req.cmd.as_str(), req.pos.first().map(String::as_str)) {
        ("why-hung" | "hang", _) => hang::why_hung(req, out),
        ("jit", Some("queue")) => cmd_jit_queue(req, out),
        (c, _) => out.err(&format!("`{c}`: this binary has no inspect commands (it links no relax-inspect)")),
    }
}

/// `jit queue`: running JIT jobs, then the unified queue in admission order.
pub fn cmd_jit_queue(req: &Req, out: &mut Out) {
    out.measured("JIT compile queues", "jit::queue_view: unified queue admission order, heat from tier records", &[]);
    for l in crate::jit::queue_view(req.num("n", 10) as usize) {
        out.line(&l);
    }
}

/// The header of a read of the running code while edits wait for a restart: they are saved and
/// shown as accepted, the process runs the code before them (a layout change measured for hours
/// as if it ran, 11-04).
pub fn stale_line() -> Option<String> {
    let p = crate::reload::restart_pending();
    if p.is_empty() {
        return None;
    }
    let stale = format!(
        "STALE: {} edit{} wait{} for a restart ({}): this answers about the code before {}; `session relaunch` applies {}",
        p.len(),
        if p.len() == 1 { "" } else { "s" },
        if p.len() == 1 { "s" } else { "" },
        p.join("; "),
        if p.len() == 1 { "it" } else { "them" },
        if p.len() == 1 { "it" } else { "them" },
    );
    Some(format!("{{\"stale\":{},\"restart_pending\":{}}}", json_str(&stale), p.len()))
}

/// The front end was busy for an inspect load (modules::InModuleErr::FrontBusy): nothing changed.
pub struct FrontBusy;

/// Inspect's owner work that loads code into the program (eval, static, probes). Inspect holds
/// nothing the owner needs, and the owner never waits on inspect's behalf: `f` runs on the owner
/// as one program-class request (FIFO with the program's own), and a load in it that finds the
/// front end read now answers FrontBusy at once instead of waiting for the readers there (the
/// program's requests would queue behind that wait: an eval during a cold start froze the app).
/// This thread then asks again with a writer announced (preemptible checks give way: announced
/// only once the front was found busy, so background checks run while the load needs nothing of
/// them), until `ms`; the owner serves the program in between.
pub fn owner_loading<T>(ms: u64, mut f: impl FnMut() -> Result<Result<T, FrontBusy>, String>) -> Result<T, String> {
    let t0 = std::time::Instant::now();
    let mut writer: Option<crate::preempt::WriterWaiting> = None;
    let mut busy = 0u32;
    let lease = match crate::domain::current_lease() {
        Some(id) => Some((id, crate::vfs::source().ok_or("lease inspection needs its source view")?)),
        None => None,
    };
    let mut load = || {
        let Some((id, source)) = &lease else { return f() };
        let _view = crate::vfs::bind_source(source.clone());
        crate::domain::with_lease(*id, &mut f).unwrap_or_else(|| Err("lease ended during inspection".into()))
    };
    loop {
        let left = ms.saturating_sub(t0.elapsed().as_millis() as u64);
        match crate::owner::call_within(crate::owner::Class::Program, left, &mut load) {
            None => return Err(format!("the owner did not take the request in {} s ({})", ms / 1000, crate::owner::serving_note())),
            Some(Err(e)) => return Err(e),
            Some(Ok(Ok(t))) => return Ok(t),
            Some(Ok(Err(FrontBusy))) => {
                busy += 1;
                writer.get_or_insert_with(crate::preempt::WriterWaiting::new);
                if t0.elapsed().as_millis() as u64 >= ms {
                    let holders: Vec<String> = crate::jit::front_holders::snapshot().iter().map(|(t, site, _)| format!("{} at {}", crate::os::thread::name(*t), site)).collect();
                    return Err(format!("the compiler's front end stayed busy for {} s ({} tries; read by {}): try again", ms / 1000, busy, if holders.is_empty() { "-".to_string() } else { holders.join(", ") }));
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    }
}

/// Whether `path` ends with the relative `rel` at a path component ('/' and '\\' alike).
pub fn ends_with_rel(path: &str, rel: &str) -> bool {
    let (p, r) = (path.as_bytes(), rel.as_bytes());
    let sep = |c: u8| c == b'/' || c == b'\\';
    let Some(at) = p.len().checked_sub(r.len()) else { return false };
    !r.is_empty() && p[at..].iter().zip(r).all(|(&a, &b)| a == b || (sep(a) && sep(b))) && (at == 0 || sep(p[at - 1]))
}

/// The threads with their stacks, captured now (the inspect threads themselves left out).
pub struct Captured {
    pub t: threads::Thread,
    pub frames: Vec<u64>,
    pub lr: u64,
    pub sp: u64,
    pub err: Option<&'static str>,
    /// why the walk ended at the last frame when that is not the stack's outermost (threads::Raw)
    pub stop: Option<&'static str>,
    /// the return address it could not step into, else 0 (threads::Raw)
    pub stop_at: u64,
}

impl Captured {
    /// Where the walk ended short of the stack's outermost frame and why: "walk stops at <pc>
    /// (<function>+<d> in <image>): <why>", the function named for host code (symbols.rs, the
    /// image's own symbol table: the loader's functions export no name). A report of a walk that
    /// stopped in host code said only its address, which no other box or later build places.
    pub fn stops(&self) -> Option<String> {
        let why = self.stop?;
        let pc = self.frames.last().copied().unwrap_or(0);
        let at = if crate::jit::in_jit_code(pc) {
            String::new()
        } else {
            symbols::host_symbol(pc).map_or_else(String::new, |(name, image, d)| format!(" ({name}+{d:#x} in {image})"))
        };
        let into = match self.stop_at {
            0 => String::new(),
            ra => format!(" ({ra:#x}{})", mapping_of(ra)),
        };
        Some(format!("walk stops at {pc:#x}{at}: {why}{into}"))
    }
}

/// What maps address `a`, for a report of a return address no walk could step into: ", in
/// <file> (<perms>)", ", in an anonymous <perms> mapping", ", in no mapping" (Linux:
/// /proc/self/maps; elsewhere nothing). Reads a file: never while a thread is held.
fn mapping_of(a: u64) -> String {
    #[cfg(target_os = "linux")]
    {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        for line in maps.lines() {
            let mut w = line.split_whitespace();
            let (Some(range), Some(perms)) = (w.next(), w.next()) else { continue };
            let Some((lo, hi)) = range.split_once('-') else { continue };
            let (Ok(lo), Ok(hi)) = (u64::from_str_radix(lo, 16), u64::from_str_radix(hi, 16)) else { continue };
            if !(lo..hi).contains(&a) {
                continue;
            }
            let file = w.nth(3).unwrap_or("");
            return if file.is_empty() { format!(", in an anonymous {perms} mapping") } else { format!(", in {file} ({perms})") };
        }
        ", in no mapping".to_string()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = a;
        String::new()
    }
}

/// The threads `want` picks with their stacks, captured now; Err: another capture holds the lock
/// longer than a capture takes ("busy: prof since 12 s by T.."), reported instead of waiting.
pub fn capture_all(want: &dyn Fn(&threads::Thread) -> bool) -> Result<Vec<Captured>, String> {
    cfi::refresh();
    let mut list = threads::list();
    name_handles(&mut list);
    let skip = SERVER_TIDS.lock().unwrap().clone();
    let mut out = Vec::with_capacity(list.len());
    let mut raw = threads::Raw::new();
    let _g = capture::lock("stacks", 2000)?;
    for t in list {
        if is_inspect_thread(&t, &skip) || !want(&t) {
            continue;
        }
        let r = threads::capture(&t, &mut raw);
        let mut t = t;
        if t.handle == 0 && raw.handle != 0 {
            t.handle = raw.handle;
        }
        out.push(Captured { frames: raw.frames().to_vec(), lr: raw.lr, sp: raw.sp, err: r.err(), stop: raw.stop, stop_at: raw.stop_at, t });
    }
    Ok(out)
}

/// Inspect's own threads (the server threads in `skip` = SERVER_TIDS, and by name): never
/// suspended or signalled by a capture, a profile or a pause. One of them is the caller; another
/// may be suspending threads itself (two that suspend each other never resume).
pub fn is_inspect_thread(t: &threads::Thread, skip: &[u64]) -> bool {
    skip.contains(&t.os_id) || t.name.starts_with("run-inspect") || t.name.starts_with("makepad-remote") || t.os_id == threads::self_os_id()
}

/// One capture at a time (two capturing threads must not suspend each other's targets in
/// between; Linux pause and capture share the handshake slots). A try-lock: the holder (thread,
/// what, since when) is kept so a waiter that gives up says who holds it, and `threads` / `waits`
/// show it.
pub mod capture {
    use std::sync::atomic::{AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release}};
    static HOLDER: AtomicU64 = AtomicU64::new(0);
    static SINCE_NS: AtomicU64 = AtomicU64::new(0);
    static WHAT: AtomicU64 = AtomicU64::new(0);

    pub struct Guard(());
    impl Drop for Guard {
        fn drop(&mut self) {
            WHAT.store(0, Relaxed);
            HOLDER.store(0, Release);
        }
    }

    /// The lock for `what`, waiting at most `wait_ms` (polling 1 ms: holders keep it for one
    /// capture round, milliseconds).
    pub fn lock(what: &'static str, wait_ms: u64) -> Result<Guard, String> {
        let me = super::threads::self_os_id();
        let t0 = std::time::Instant::now();
        super::activity::phase("waiting for the capture lock", HOLDER.load(Relaxed));
        loop {
            if HOLDER.compare_exchange(0, me, AcqRel, Acquire).is_ok() {
                SINCE_NS.store(crate::clock::wall_ns(), Relaxed);
                WHAT.store(super::activity::pack(what), Relaxed);
                super::activity::phase("running", 0);
                return Ok(Guard(()));
            }
            if t0.elapsed().as_millis() as u64 >= wait_ms {
                super::activity::phase("running", 0);
                return Err(format!("busy: {}", holder_note().unwrap_or_else(|| "another capture".into())));
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// "prof since 12.0 s by T123 (makepad-remote-cmd: prof s=30 ...)" while the lock is held.
    pub fn holder_note() -> Option<String> {
        let h = HOLDER.load(Acquire);
        if h == 0 {
            return None;
        }
        let ms = crate::clock::wall_ns().saturating_sub(SINCE_NS.load(Relaxed)) / 1_000_000;
        let doing = super::activity::describe(h).map(|d| format!(": {}", d)).unwrap_or_default();
        Some(format!("capture lock held for {} by {} for {:.1} s{}", super::activity::unpack(WHAT.load(Relaxed)), super::tid_label(h), ms as f64 / 1000.0, doing))
    }
}

/// What each inspect command thread is doing (self-diagnosis: `threads` and `waits` say what a
/// stuck inspect command waits on). Atomics per slot; the command text under a mutex only inspect
/// threads take (they are never suspended).
pub mod activity {
    use std::sync::atomic::{AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release}};
    const SLOTS: usize = 32;
    struct Slot {
        tid: AtomicU64,
        since_ns: AtomicU64,
        phase: AtomicU64,
        phase_ns: AtomicU64,
        detail: AtomicU64,
    }
    static ACTS: [Slot; SLOTS] = [const { Slot { tid: AtomicU64::new(0), since_ns: AtomicU64::new(0), phase: AtomicU64::new(0), phase_ns: AtomicU64::new(0), detail: AtomicU64::new(0) } }; SLOTS];
    static CMDS: super::Mutex<Vec<(u64, String)>> = super::Mutex::new(Vec::new());
    thread_local! {
        static MINE: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    }

    pub(crate) const ADDRESS_MASK: u64 = (1 << 48) - 1;

    pub(crate) fn pack_parts(ptr: u64, s: &str, max_len: usize) -> u64 {
        if s.is_empty() || ptr == 0 || ptr & !ADDRESS_MASK != 0 {
            return 0;
        }
        let mut n = s.len().min(max_len.min(0xffff));
        while n > 0 && !s.is_char_boundary(n) {
            n -= 1;
        }
        if n == 0 {
            return 0;
        }
        ptr | ((n as u64) << 48)
    }

    /// Packs a static string into one word: 48-bit pointer in bits 0..48 and length (clamped to
    /// `max_len` on a UTF-8 char boundary) in bits 48..64. Returns 0 for empty strings or
    /// addresses that exceed 48 bits rather than truncating the pointer.
    pub(crate) fn pack_with_limit(s: &'static str, max_len: usize) -> u64 {
        pack_parts(s.as_ptr() as u64, s, max_len)
    }

    pub(crate) fn unpack_with_mask(w: u64, len_mask: u64) -> &'static str {
        let (p, n) = (w & ADDRESS_MASK, ((w >> 48) & len_mask) as usize);
        if p == 0 || n == 0 {
            return "";
        }
        // SAFETY: `pack_with_limit` only encodes `&'static str` addresses fitting in 48 bits
        // with `n <= s.len()` on a valid UTF-8 char boundary.
        unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(p as *const u8, n)) }
    }

    /// A static string packed in a word: pointer (48 bits) and length (16 bits).
    pub fn pack(s: &'static str) -> u64 {
        pack_with_limit(s, 0xffff)
    }
    pub fn unpack(w: u64) -> &'static str {
        unpack_with_mask(w, 0xffff)
    }

    pub struct Active(usize);
    impl Drop for Active {
        fn drop(&mut self) {
            if self.0 == usize::MAX {
                return;
            }
            let s = &ACTS[self.0];
            let tid = s.tid.load(Relaxed);
            CMDS.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| c.0 != tid);
            let _ = MINE.try_with(|m| m.set(usize::MAX));
            s.tid.store(0, Release);
        }
    }

    /// The calling inspect thread starts answering `req`.
    pub fn begin(req: &super::Req) -> Active {
        let me = super::threads::self_os_id();
        let Some(k) = ACTS.iter().position(|s| s.tid.compare_exchange(0, me, AcqRel, Acquire).is_ok()) else { return Active(usize::MAX) };
        let now = crate::clock::wall_ns();
        let s = &ACTS[k];
        s.since_ns.store(now, Relaxed);
        s.phase.store(pack("running"), Relaxed);
        s.phase_ns.store(now, Relaxed);
        s.detail.store(0, Relaxed);
        let mut line = req.cmd.clone();
        for p in &req.pos {
            line.push(' ');
            line.push_str(p);
        }
        for (k, v) in &req.kv {
            line.push_str(&format!(" {}={}", k, v));
        }
        CMDS.lock().unwrap_or_else(|e| e.into_inner()).push((me, super::short(&line, 120)));
        let _ = MINE.try_with(|m| m.set(k));
        Active(k)
    }

    /// The calling inspect thread's current step (`detail`: the thread it is on, 0: none).
    /// Allocation-free: called around suspends.
    #[inline]
    pub fn phase(p: &'static str, detail: u64) {
        let Ok(k) = MINE.try_with(|m| m.get()) else { return };
        if k == usize::MAX {
            return;
        }
        let s = &ACTS[k];
        s.phase.store(pack(p), Relaxed);
        s.detail.store(detail, Relaxed);
        s.phase_ns.store(crate::clock::wall_ns(), Relaxed);
    }

    /// "prof s=30 threads=main for 12.3 s; now: suspending T45 for 3 ms" for an inspect thread.
    pub fn describe(tid: u64) -> Option<String> {
        let s = ACTS.iter().find(|s| s.tid.load(Acquire) == tid)?;
        let now = crate::clock::wall_ns();
        let cmd = CMDS.try_lock().ok().and_then(|c| c.iter().find(|c| c.0 == tid).map(|c| c.1.clone())).unwrap_or_else(|| "?".into());
        let since = now.saturating_sub(s.since_ns.load(Relaxed)) as f64 / 1e9;
        let ph = unpack(s.phase.load(Relaxed));
        let pms = now.saturating_sub(s.phase_ns.load(Relaxed)) / 1_000_000;
        let d = s.detail.load(Relaxed);
        let on = if d != 0 { format!(" {}", super::tid_label(d)) } else { String::new() };
        let mut t = format!("{} for {:.1} s; now: {}{} for {} ms", cmd, since, ph, on, pms);
        if ph == "waiting for the owner" {
            t.push_str(&format!(" (owner serves {})", crate::owner::serving_note()));
        }
        Some(t)
    }

    /// Every busy inspect thread: (os id, description).
    pub fn all() -> Vec<(u64, String)> {
        ACTS.iter().map(|s| s.tid.load(Acquire)).filter(|&t| t != 0).filter_map(|t| describe(t).map(|d| (t, d))).collect()
    }
}

/// Fills in the pthread handles the OS listing lacks (Linux) for the threads Relax names by handle:
/// main, the owner, and every thread in or named by the wait registry.
pub fn name_handles(list: &mut [threads::Thread]) {
    if list.iter().all(|t| t.handle != 0) {
        return;
    }
    let mut hs: Vec<u64> = vec![crate::jit::MAIN_TID.load(Relaxed), crate::owner::owner_tid()];
    for w in crate::waits::snapshot() {
        hs.push(w.thread);
        if w.kind != crate::waits::Kind::Futex {
            hs.push(w.holder);
        }
    }
    hs.extend(crate::waits::threads());
    hs.sort_unstable();
    hs.dedup();
    for h in hs {
        if let Some(tid) = threads::tid_of_handle(h) {
            if let Some(t) = list.iter_mut().find(|t| t.os_id == tid && t.handle == 0) {
                t.handle = h;
            }
        }
    }
}

/// A symbolised frame.
#[derive(Clone)]
pub struct Frame {
    pub pc: u64,
    /// fn name (JIT: the slot's name; host: the demangled symbol)
    pub name: String,
    /// file:line:col for JIT frames
    pub at: String,
    /// "jit/<tier> <origin>" (and "inlined into <slot>") or the host image's file name
    pub module: String,
    /// JIT frames: the code version as a JSON object (codever::frame_fields); else empty
    pub code: String,
    /// JIT frames: the slot whose code it is (the physical fn)
    pub slot: Option<u32>,
    /// an inlined copy: its logical frames, innermost first, ending with the physical fn at the
    /// call site (fn, file:line:col); empty for a fn's own code
    pub levels: Vec<(String, String)>,
}

/// The ICE and bail reports already take the loader lock and read symbol files in std's native
/// backtrace. This walk may do the same; it only tries Relax's locks and never calls the owner.
pub fn report_stack() -> String {
    use std::fmt::Write;
    let _kept = crate::zone_alloc::kept();
    let mut pcs = Vec::new();
    let stop = threads::capture_self_with(&mut pcs, true);
    let mut text = String::from("the program's stack (Relax's walk, through JIT code):");
    for pc in pcs {
        let look = pc.wrapping_sub(1); // capture_self returns only return addresses
        write!(text, "\n  {pc:#x}").unwrap();
        if crate::jit::in_jit_code(look) {
            if let Some(name) = codever::report_name(unsafe { &*crate::jit::cur_unit() }, look) {
                write!(text, " {name}").unwrap();
            }
        } else if let Some((name, image, _)) = symbols::host_symbol_nowait(look) {
            write!(text, " {name} ({image})").unwrap();
        }
    }
    if let Some(why) = stop { write!(text, "\n  walk stopped: {why}").unwrap(); }
    text
}

/// Names for raw pcs: JIT frames by the unit (one owner Job request; on timeout `slot#id+off`),
/// host frames by the images' symbol tables. `lookup` pcs are return addresses except the first.
pub fn symbolise(frames: &[Vec<u64>], partial: &mut Vec<String>) -> Vec<Vec<Frame>> {
    symbolise_within(frames, partial, 1000)
}

/// `symbolise`, waiting at most `ms` for the owner (why-hung asks briefly: the owner may be the
/// thing that hangs).
pub fn symbolise_within(frames: &[Vec<u64>], partial: &mut Vec<String>, ms: u64) -> Vec<Vec<Frame>> {
    let mut jit_pcs: Vec<u64> = Vec::new();
    for f in frames {
        for (i, &pc) in f.iter().enumerate() {
            let look = if i == 0 { pc } else { pc.wrapping_sub(1) };
            if crate::jit::in_jit_code(look) {
                jit_pcs.push(look);
            }
        }
    }
    jit_pcs.sort_unstable();
    jit_pcs.dedup();
    let names = jit_names(&jit_pcs, partial, ms);
    frames
        .iter()
        .map(|f| {
            f.iter()
                .enumerate()
                .map(|(i, &pc)| {
                    let look = if i == 0 { pc } else { pc.wrapping_sub(1) };
                    if let Ok(k) = jit_pcs.binary_search(&look) {
                        let n = names[k].clone();
                        Frame { pc, name: n.name, at: n.at, module: n.module, code: n.code, slot: n.slot, levels: n.levels }
                    } else {
                        match symbols::host_symbol(look) {
                            Some((name, module, _)) => Frame { pc, name, at: String::new(), module, code: String::new(), slot: None, levels: Vec::new() },
                            None => Frame { pc, name: format!("{:#x}", pc), at: String::new(), module: "?".into(), code: String::new(), slot: None, levels: Vec::new() },
                        }
                    }
                })
                .collect()
        })
        .collect()
}

/// A JIT pc's frame fields.
#[derive(Clone)]
struct JitName {
    name: String,
    at: String,
    module: String,
    code: String,
    slot: Option<u32>,
    levels: Vec<(String, String)>,
}

impl JitName {
    fn of(t: (String, String, String, String), slot: Option<u32>, levels: Vec<(String, String)>) -> JitName {
        JitName { name: t.0, at: t.1, module: t.2, code: t.3, slot, levels }
    }
    fn unknown(pc: u64) -> JitName {
        JitName::of((format!("jit {:#x}", pc), String::new(), "jit".into(), String::new()), None, Vec::new())
    }
}

/// (name, file:line:col, module label, code version JSON) of JIT pcs: the code version (slot,
/// tier, origin, address, installed / replaced / retired) and, for a pc in an inlined copy, the
/// inlined fn's name with "inlined into <slot>" and its logical frames.
fn jit_names(pcs: &[u64], partial: &mut Vec<String>, ms: u64) -> Vec<JitName> {
    let up = crate::jit::current_unit();
    if pcs.is_empty() || up.is_null() {
        return pcs.iter().map(|&pc| JitName::unknown(pc)).collect();
    }
    let pcs_v = pcs.to_vec();
    activity::phase("waiting for the owner", 0);
    let _back = PhaseBack;
    let r = crate::owner::call_within(crate::owner::Class::Job, ms, move || {
        let u = unsafe { &*up };
        let mut res = codever::Resolver::new();
        pcs_v
            .iter()
            .map(|&pc| match codever::describe_pc(u, &mut res, pc) {
                Some(c) => {
                    let levels = c.inlined.as_ref().map(|i| i.stack.iter().map(|(n, _, at)| (n.clone(), at.clone())).collect()).unwrap_or_default();
                    JitName::of(codever::frame_fields(u, &c), Some(c.slot), levels)
                }
                None => match codever::glue_name(u, pc) {
                    Some((name, module)) => JitName::of((name, String::new(), module.into(), String::new()), None, Vec::new()),
                    None => JitName::unknown(pc),
                },
            })
            .collect::<Vec<_>>()
    });
    match r {
        Some(v) => v,
        None => {
            partial.push(format!("jit names: owner busy ({})", crate::owner::serving_note()));
            // the code index is a leaf lock: slot ids and code versions without the owner
            let u = unsafe { &*up };
            pcs.iter()
                .map(|&pc| codever::frame_fields_no_owner(u, pc).map(|t| JitName::of(t, None, Vec::new())).unwrap_or_else(|| JitName::unknown(pc)))
                .collect()
        }
    }
}

/// Sets the phase back to running when a step ends (also on unwind).
struct PhaseBack;
impl Drop for PhaseBack {
    fn drop(&mut self) {
        activity::phase("running", 0);
    }
}

/// A slot's name as source spells it: `std::thread::JoinHandle::join` style paths with the generic
/// arguments (types printed without hashes), closures named by the fn they are in (on the owner).
pub fn display_name(u: &crate::jit::Unit, id: u32, depth: u32) -> String {
    let f = &u.fns[id as usize];
    match f.key() {
        crate::jit::FnKey::Inst(..) => display_key(u, f.key()),
        crate::jit::FnKey::Closure(_, _, p) if depth < 8 && (*p as usize) < u.fns.len() => format!("{{closure}} in {}", display_name(u, *p, depth + 1)),
        // a SPEC-V twin: its base slot's name now (the twin's own copy was taken when it was made, before
        // the base had one: `[unverified]` alone)
        crate::jit::FnKey::Plain(b) if depth < 8 && (*b as usize) < u.fns.len() => format!("{} [unverified]", display_name(u, *b, depth + 1)),
        crate::jit::FnKey::Ctfe(b) if depth < 8 && (*b as usize) < u.fns.len() => format!("ctfe:{}", display_name(u, *b, depth + 1)),
        _ => u.display_name(id).into_owned(),
    }
}

/// An independent key can have a display name before it has a slot.
pub(crate) fn display_key(u: &crate::jit::Unit, key: &crate::jit::FnKey) -> String {
    match key {
        crate::jit::FnKey::Inst(d, args) => {
            let mut s = crate::lower::display_path(&u.prog, *d);
            if !args.is_empty() {
                let a: Vec<String> = args.iter().map(|t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, u.tcx.tys.erase_regions(*t))).collect();
                s.push('<');
                s.push_str(&short(&a.join(", "), 120));
                s.push('>');
            }
            s
        }
        _ => crate::lower::fn_name(u, key),
    }
}

/// Diagnostic path for probe and eval sources. A lease supplies its bytes
/// to the parser in memory and never stages them in the host's temp directory.
pub fn staged_path(name: &str, source: &[u8], lease: Option<crate::domain::DomainId>) -> String {
    if let Some(id) = lease { return format!("<lease-{id}/{name}>"); }
    let dir = std::env::temp_dir().join(format!("relax-probes-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(name);
    let _ = std::fs::write(&path, source);
    path.to_string_lossy().into_owned()
}

/// A frame of Relax's std / core (by its fn path; the line table of generated std glue can point
/// anywhere), not the program's.
pub fn is_std_fn(name: &str) -> bool {
    let n = name.strip_prefix("{closure} in ").unwrap_or(name).trim_start_matches('<');
    ["core::", "std::", "alloc::"].iter().any(|p| n.starts_with(p))
}

/// The program's own JIT frame: not std, not a JIT trampoline, not an unidentified inline level.
pub fn is_program_frame(f: &Frame) -> bool {
    f.module.starts_with("jit") && !is_std_fn(&f.name) && !f.name.starts_with("jit 0x") && !f.name.starts_with("(inlined") && !f.name.starts_with("slot#") && !f.module.starts_with("jit/glue")
}

/// One frame as a short JSON object.
pub fn frame_json(f: &Frame) -> String {
    let code = if f.code.is_empty() { String::new() } else { format!(",\"code\":{}", f.code) };
    if f.at.is_empty() {
        format!("{{\"fn\":{},\"in\":{}{}}}", json_str(&short(&f.name, 140)), json_str(&f.module), code)
    } else {
        format!("{{\"fn\":{},\"at\":{},\"in\":{}{}}}", json_str(&short(&f.name, 140)), json_str(&f.at), json_str(&f.module), code)
    }
}

pub fn short(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut k = n;
    while !s.is_char_boundary(k) {
        k -= 1;
    }
    format!("{}..", &s[..k])
}

/// Short thread ids (`T3`): numbered in the order inspect first saw each thread (the threads alive
/// at the first answer in OS id order, so main is T1), stable for the life of the process. Every
/// answer names threads by them and every `thread=` argument takes them.
static TIDS: Mutex<Vec<u64>> = Mutex::new(Vec::new());

fn tid_index(os_id: u64) -> usize {
    let mut t = TIDS.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(not(all(feature = "makepados", makepad_os)))]
    if t.is_empty() {
        let mut all: Vec<u64> = threads::list().iter().map(|x| x.os_id).collect();
        all.sort_unstable();
        // the process's first thread first (Linux: os id == pid)
        let pid = std::process::id() as u64;
        if let Some(i) = all.iter().position(|&x| x == pid) {
            all.remove(i);
            all.insert(0, pid);
        }
        *t = all;
    }
    match t.iter().position(|&x| x == os_id) {
        Some(i) => i + 1,
        None => {
            t.push(os_id);
            t.len()
        }
    }
}

/// `T<n>` of an OS thread id.
pub fn tid_label(os_id: u64) -> String {
    format!("T{}", tid_index(os_id))
}

/// The OS thread id a `T<n>` names (None: not a thread id inspect gave out).
pub fn tid_of(label: &str) -> Option<u64> {
    let n: usize = label.strip_prefix('T')?.parse().ok()?;
    if TIDS.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
        tid_index(0);
    }
    TIDS.lock().unwrap_or_else(|e| e.into_inner()).get(n.checked_sub(1)?).copied()
}

/// The thread a registry handle names, as a short label.
pub fn thread_label(handle: u64, threads: &[threads::Thread]) -> String {
    if handle == 0 {
        return "?".into();
    }
    match threads.iter().find(|t| t.handle == handle) {
        Some(t) => format!("{} ({})", shown_name(t, threads), tid_label(t.os_id)),
        None => format!("thread {:#x}", handle),
    }
}

/// A thread's name as a report shows it. One nobody named (no name, or on Linux the one it took
/// over from the process's first thread: the binary's, which read like the JIT's own) is the
/// program thread its domain knows it as, when it is one, and `unnamed` otherwise.
pub fn shown_name(t: &threads::Thread, threads: &[threads::Thread]) -> String {
    let first = std::process::id() as u64;
    let unnamed = t.name.is_empty() || t.os_id != first && threads.iter().any(|p| p.os_id == first && p.name == t.name);
    if !unnamed {
        return t.name.clone();
    }
    crate::domain::program_thread_name(t.os_id).unwrap_or_else(|| "unnamed".into())
}

/// The thread whose stack holds the page a mutex holder tag names (Relax std's RawMutex tag:
/// `((sp >> 12) << 1 | 1) & 0x7fff_ffff`).
pub fn holder_of_tag(tag: u64, caps: &[Captured]) -> Option<usize> {
    if tag == 0 {
        return None;
    }
    let page = (tag >> 1) & 0x3fff_ffff;
    caps.iter().position(|c| {
        let (lo, hi) = if c.t.stack.1 != 0 { c.t.stack } else { (c.sp, c.sp + (8 << 20)) };
        lo != 0 && (lo >> 12..=hi >> 12).any(|p| p & 0x3fff_ffff == page)
    })
}

pub fn wait_text(w: &crate::waits::Wait, list: &[threads::Thread]) -> String {
    let ms_n = crate::clock::wall_ns().saturating_sub(w.since_ns) / 1_000_000;
    // "for 812 ms", "for 40.9 s"
    let ms = if ms_n >= 10_000 { format!("{:.1} s", ms_n as f64 / 1000.0) } else { format!("{} ms", ms_n) };
    let kind = crate::waits::KIND_NAMES[w.kind as usize];
    match w.kind {
        crate::waits::Kind::Futex => {
            // a mutex names its holder by a stack page: the thread whose stack holds it
            let page = (w.holder >> 1) & 0x3fff_ffff;
            let held = (w.holder != 0)
                .then(|| list.iter().find(|t| t.stack.0 != 0 && (t.stack.0 >> 12..=t.stack.1 >> 12).any(|p| p & 0x3fff_ffff == page)))
                .flatten()
                .map(|t| format!(" held by {} ({})", if t.name.is_empty() { "-" } else { &t.name }, tid_label(t.os_id)))
                .unwrap_or_default();
            format!("{} {:#x}{} for {}", if w.label.is_empty() { "futex" } else { w.label }, w.object, held, ms)
        }
        crate::waits::Kind::Owner => format!("owner ({} request) for {}; owner serves {}", w.label, ms, crate::owner::serving_note()),
        crate::waits::Kind::Build => format!("build #{} {} held by {} for {}", w.object, w.label, thread_label(w.holder, list), ms),
        crate::waits::Kind::Token => format!("a {} CPU token for {}", w.label, ms),
        crate::waits::Kind::Check => format!("the app check beside main ({}) held by {} for {}", w.label, thread_label(w.holder, list), ms),
        _ => format!("{} held by {} for {}", kind, thread_label(w.holder, list), ms),
    }
}

/// The program's main lane: the thread running the program's `main` (`MAIN_TID`). Under a
/// domain that is not the process's first thread, which then only runs makepad run's / the HAL's
/// event pump; the process thread counts as main only while no program main is known.
pub fn is_program_main(t: &threads::Thread) -> bool {
    let main = crate::jit::MAIN_TID.load(Relaxed);
    if main != 0 { t.handle == main } else { t.os_id == std::process::id() as u64 }
}

pub fn pick_threads(sel: &str) -> Box<dyn Fn(&threads::Thread) -> bool> {
    let sel = sel.to_string();
    Box::new(move |t: &threads::Thread| match sel.as_str() {
        "all" | "" => true,
        "main" => is_program_main(t),
        "owner" => t.handle != 0 && t.handle == crate::owner::owner_tid(),
        s => tid_of(s).is_some_and(|id| id == t.os_id) || t.name.starts_with(s),
    })
}

pub fn cmd_stacks(req: &Req, out: &mut Out) {
    let sel = req.get("thread").or(req.pos.first().map(String::as_str)).unwrap_or("all");
    let depth = req.num("depth", 12) as usize;
    let caps = match capture_all(&*pick_threads(sel)) {
        Ok(c) => c,
        Err(e) => return out.err(&e),
    };
    let mut partial = Vec::new();
    // a thread parked at a stale access waits in its fault handler: its program frames are the
    // ones recorded at the fault (stale.rs)
    let parked: Vec<Option<Vec<u64>>> = caps.iter().map(|c| events::stale_frames_of(c.t.os_id)).collect();
    let frames: Vec<Vec<u64>> = caps.iter().zip(&parked).map(|(c, p)| p.clone().unwrap_or_else(|| c.frames.clone()).into_iter().take(depth.max(1) + 1).collect()).collect();
    let syms = symbolise(&frames, &mut partial);
    out.measured(&format!("stacks of {} thread(s), captured now", caps.len()), "os capture (no owner)", &partial);
    // identical stacks folded
    let mut groups: Vec<(Vec<String>, Vec<usize>)> = Vec::new();
    for (i, s) in syms.iter().enumerate() {
        let key: Vec<String> = s.iter().take(depth).map(frame_json).collect();
        match groups.iter_mut().find(|g| g.0 == key) {
            Some(g) => g.1.push(i),
            None => groups.push((key, vec![i])),
        }
    }
    // a thread parked at a stale access first (what `stale` answers about), then the stacks with
    // JIT code (the program's threads), by the frames shown: a reply cut at its size limit drops
    // runtime threads, not the program's. (Sorted by its live capture, the parked thread -- in its
    // fault handler, no JIT frame -- came after every runtime thread: `stale` answered 10 of its
    // 16 KB before it, and a few busy compile threads more cut it.)
    groups.sort_unstable_by_key(|g| (parked[g.1[0]].is_none(), !frames[g.1[0]].iter().any(|&pc| crate::jit::in_jit_code(pc)), g.1[0]));
    for (key, members) in &groups {
        let names: Vec<String> = members.iter().map(|&i| json_str(&format!("{} ({})", caps[i].t.name, tid_label(caps[i].t.os_id)))).collect();
        let c = &caps[members[0]];
        let mut err = c.err.map(|e| format!(",\"err\":{}", json_str(e))).unwrap_or_default();
        // a walk cut short above the depth shown: where and why it ends there
        if let Some(stops) = c.stops().filter(|_| c.frames.len() <= depth.max(1)) {
            err.push_str(&format!(",\"stops\":{}", json_str(&stops)));
        }
        if c.t.handle != 0 && instrument::stopped(&c.t) {
            err.push_str(&script_stack_field("script", c.t.handle));
        }
        if c.t.state == "uninterruptible" {
            if let Some(k) = threads::kernel_wait(c.t.os_id) {
                err.push_str(&format!(",\"kernel_wait\":{}", json_str(&k)));
            }
        }
        out.line(&format!("{{\"threads\":[{}],\"state\":\"{}\",\"frames\":[{}]{}}}", names.join(","), c.t.state, key.join(","), err));
    }
}

// ------------------------------------------------------------------ Splash VMs

/// The Splash VM registry's summaries (makepad-script, compiled into the makepad binary: its
/// main.rs sets the provider; relax-compiler cannot depend on the script crate).
static VM_PROVIDER: relax_session::sync::Mutex<Option<fn() -> Vec<String>>> = relax_session::sync::Mutex::new(None);

pub fn set_vm_provider(f: fn() -> Vec<String>) {
    *VM_PROVIDER.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
}

/// One JSON object per live Splash VM (empty when the script crate is not in this binary).
pub fn vm_summaries() -> Vec<String> {
    let f = *VM_PROVIDER.lock().unwrap_or_else(|e| e.into_inner());
    f.map(|f| f()).unwrap_or_default()
}

/// The Splash script stack of a thread (makepad-script, set by main.rs): only valid for a thread
/// that is stopped (parked at a panic or breakpoint, or paused).
static SCRIPT_STACK_PROVIDER: relax_session::sync::Mutex<Option<fn(u64, usize) -> Option<Vec<String>>>> = relax_session::sync::Mutex::new(None);

pub fn set_script_stack_provider(f: fn(u64, usize) -> Option<Vec<String>>) {
    *SCRIPT_STACK_PROVIDER.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
}

/// The script frames (innermost first, at most 16) of the VM that the thread with pthread handle
/// `thread` is evaluating; None when it is in no VM. The caller guarantees the thread is stopped.
pub fn script_stack(thread: u64) -> Option<Vec<String>> {
    let f = (*SCRIPT_STACK_PROVIDER.lock().unwrap_or_else(|e| e.into_inner()))?;
    f(thread, 16)
}

/// `,"<key>":[...]` for a stopped thread inside a VM, else an empty string.
pub fn script_stack_field(key: &str, thread: u64) -> String {
    match script_stack(thread) {
        Some(v) if !v.is_empty() => format!(",\"{}\":[{}]", key, v.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",")),
        _ => String::new(),
    }
}

/// A Splash script error (makepad-script's error hook): an agent's `scripterr` event.
pub fn script_error_event(line: &str) {
    events::emit("scripterr", line, &format!("\"error\":{},\"more\":[\"vms\"]", json_str(&short(line, 400))));
}

/// A command answered directly by code linked into the host, without entering an app domain.
pub type HostQuery = fn(&Req, &mut Out) -> bool;

static HOST_PROVIDERS: Mutex<Vec<(&'static str, HostQuery)>> = Mutex::new(Vec::new());

/// Registers a process-lifetime provider (for example the HAL's GPU ledger). The loader calls
/// this before starting inspect or any app; domain teardown only removes program providers.
/// A binary service the host itself serves on the inspect socket (the HAL's `gpuprof` stream),
/// registered before or after the endpoint starts.
pub fn register_host_service(name: &'static str, version: u32, factory: makepad_remote::endpoint::Factory) {
    HOST_SERVICES.lock().unwrap_or_else(|e| e.into_inner()).push((name, version, factory.clone()));
    if let Some(ep) = ENDPOINT.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        ep.register(name, version, factory);
    }
}

static HOST_SERVICES: std::sync::Mutex<Vec<(&'static str, u32, makepad_remote::endpoint::Factory)>> = std::sync::Mutex::new(Vec::new());

pub fn register_host_inspect(name: &'static str, query: HostQuery) {
    let mut providers = HOST_PROVIDERS.lock().unwrap_or_else(|e| e.into_inner());
    providers.retain(|(n, _)| *n != name);
    providers.push((name, query));
}

/// Command tables of host providers (`help` and `schema` list them with the built-in ones).
type CommandTable = &'static [(&'static str, &'static str, &'static str)];
static HOST_COMMANDS: Mutex<Vec<CommandTable>> = Mutex::new(Vec::new());

/// Registers the command table of a host provider for `help` / `schema`.
pub fn register_host_commands(table: CommandTable) {
    let mut t = HOST_COMMANDS.lock().unwrap_or_else(|e| e.into_inner());
    if !t.iter().any(|x| std::ptr::eq(*x, table)) {
        t.push(table);
    }
}

pub fn host_commands() -> Vec<(&'static str, &'static str, &'static str)> {
    HOST_COMMANDS.lock().unwrap_or_else(|e| e.into_inner()).iter().flat_map(|t| t.iter().copied()).collect()
}

/// `makepad inspect file=<path> <cmd> ...` for a file a host provider reads (a frame capture):
/// the provider of `<cmd>` answers with `file=<path>` added; None when no provider has `<cmd>`.
pub fn host_file_query(path: &str, words: &[String]) -> Option<i32> {
    let cmd = words.first()?;
    if !HOST_PROVIDERS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(n, _)| n == cmd) {
        return None;
    }
    let line = format!("{} file={}", words.join(" "), path);
    fn dispatch(req: &Req, out: &mut Out) {
        if !cmd_host_provided(req, out) {
            out.err("no provider answered");
        }
    }
    let bytes = makepad_remote::cmd::answer(dispatch, &line);
    let text = String::from_utf8_lossy(&bytes);
    print!("{text}");
    Some(if text.lines().any(|l| l.starts_with("{\"err\":")) { 1 } else { 0 })
}

/// Answers `req` with the host provider of command `name` (the Splash VM's `sprobe` for a
/// `probe` on a .splash line); false when the host has none or it did not answer.
pub fn host_query(name: &str, req: &Req, out: &mut Out) -> bool {
    if let Some(schema) = makepad_remote::params::script(name, req.pos.first().map(String::as_str).unwrap_or("")) {
        if let Err(e) = req.validate_params(schema) { out.err(&e); return true; }
    }
    let query = HOST_PROVIDERS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(n, _)| *n == name).map(|(_, query)| *query);
    let r = Req { cmd: name.to_string(), pos: req.pos.clone(), kv: req.kv.clone() };
    query.is_some_and(|query| query(&r, out))
}

pub fn cmd_host_provided(req: &Req, out: &mut Out) -> bool {
    let query = HOST_PROVIDERS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(n, _)| *n == req.cmd).map(|(_, query)| *query);
    query.is_some_and(|query| query(req, out))
}

/// A command the running program answers itself: `query(line, sink, ctx)` gets the request as the
/// host received it (one flat JSON object) and writes the reply's JSON lines through `sink` as it
/// produces them (chunks, not lines; called from the inspect thread, the program's code does its
/// own thread hand-over).
pub type ProgramQuery = extern "C" fn(line: *const u8, len: usize, sink: extern "C" fn(*const u8, usize, *mut std::ffi::c_void), ctx: *mut std::ffi::c_void);

static PROVIDERS: relax_session::sync::Mutex<Vec<(String, ProgramQuery, crate::domain::Callback)>> = relax_session::sync::Mutex::new(Vec::new());

/// The program registers the command `name` (makepad-platform's remote commands); a later
/// registration from the same domain replaces its earlier one. Every domain of the process
/// registers the same commands: the process answers with its first domain's (the root: the window
/// manager hosting app domains, or the one app), never with whichever domain started last.
pub extern "C" fn relax_register_inspect(name: *const u8, len: usize, query: ProgramQuery) {
    let _kept = crate::zone_alloc::kept();
    let Some(scope) = crate::domain::callback() else { return };
    let name = unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(name, len)).into_owned() };
    let mut p = PROVIDERS.lock().unwrap_or_else(|e| e.into_inner());
    p.retain(|x| !(x.0 == name && x.2.domain() == scope.domain()));
    p.push((name, query, scope));
}

/// Who sent the command the program answers now on this thread (`cmd_provided` runs it on the
/// endpoint's thread): the agent and the process ([`makepad_remote::cmd::asked_by`]), written into
/// `buf` as far as `cap` bytes reach; its whole length (0: not known). The program's injected
/// input says it with what it reaches (a window's close or caption button).
pub extern "C" fn relax_inspect_asker(buf: *mut u8, cap: usize) -> usize {
    let Some(who) = makepad_remote::cmd::asked_by() else { return 0 };
    let n = who.len().min(cap);
    if n > 0 && !buf.is_null() {
        // SAFETY: the program passes a buffer of `cap` writable bytes
        unsafe { std::ptr::copy_nonoverlapping(who.as_ptr(), buf, n) };
    }
    who.len()
}

/// Whether a program of the process registered command `cmd` (a host provider that stands in for
/// an app command until the app takes it, the host's `quit`, asks).
pub fn program_provides(cmd: &str) -> bool {
    provider(cmd).is_some()
}

/// The names of the commands the program registered, each once.
pub fn program_commands() -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (name, _, _) in PROVIDERS.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

fn provider(cmd: &str) -> Option<(ProgramQuery, crate::domain::Callback)> {
    PROVIDERS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|x| x.0 == cmd).min_by_key(|x| x.2.domain()).map(|x| (x.1, x.2))
}

/// What the sink of [`cmd_provided`] writes into: the reply, cut into lines.
struct ProvidedReply<'a, 'b> {
    out: &'a mut Out<'b>,
    pending: Vec<u8>,
}

pub fn cmd_provided(req: &Req, out: &mut Out) {
    if let Some((query, scope)) = provider(&req.cmd) { answer_program(query, scope, req, out); }
}

/// A routed command must never fall back to another app's registration.
pub fn domain_command(id: u32, req: &Req, out: &mut Out) -> bool {
    let provider = PROVIDERS.lock().unwrap_or_else(|e| e.into_inner()).iter()
        .find(|(cmd, _, scope)| *cmd == req.cmd && scope.domain() == id).map(|p| (p.1, p.2));
    let Some((query, scope)) = provider else { return false };
    answer_program(query, scope, req, out);
    true
}

fn answer_program(query: ProgramQuery, scope: crate::domain::Callback, req: &Req, out: &mut Out) {
    let mut words = vec![req.cmd.clone()];
    words.extend(req.pos.iter().cloned());
    let line = makepad_remote::app::request_line(&words, &req.kv);
    extern "C" fn sink(p: *const u8, len: usize, ctx: *mut std::ffi::c_void) {
        let _kept = crate::zone_alloc::kept();
        let reply = unsafe { &mut *(ctx as *mut ProvidedReply) };
        reply.pending.extend_from_slice(unsafe { std::slice::from_raw_parts(p, len) });
        while let Some(nl) = reply.pending.iter().position(|b| *b == b'\n') {
            let l: Vec<u8> = reply.pending.drain(..=nl).collect();
            reply.out.line(String::from_utf8_lossy(&l[..nl]).as_ref());
        }
    }
    let mut reply = ProvidedReply { out, pending: Vec::new() };
    let Some(()) = scope.call(|| query(line.as_ptr(), line.len(), sink, &mut reply as *mut ProvidedReply as *mut std::ffi::c_void)) else {
        reply.out.err("the app domain is not running (or its run ended while it answered)");
        return;
    };
    if !reply.pending.is_empty() {
        let rest = String::from_utf8_lossy(&reply.pending).into_owned();
        reply.out.line(&rest);
    }
}

/// The reply of the program's own command `cmd` (one it registered), for host commands that add
/// what the program knows to their answer (`why-hung` reads `net`). None: the program has no such
/// command or its domain is not running.
pub fn program_reply(cmd: &str) -> Option<String> {
    let (query, scope) = provider(cmd)?;
    let line = makepad_remote::app::request_line(&[cmd.to_string()], &[]);
    extern "C" fn sink(p: *const u8, len: usize, ctx: *mut std::ffi::c_void) {
        let reply = unsafe { &mut *(ctx as *mut Vec<u8>) };
        reply.extend_from_slice(unsafe { std::slice::from_raw_parts(p, len) });
    }
    let mut reply: Vec<u8> = Vec::new();
    scope.call(|| query(line.as_ptr(), line.len(), sink, &mut reply as *mut Vec<u8> as *mut std::ffi::c_void))?;
    Some(String::from_utf8_lossy(&reply).into_owned())
}

// ------------------------------------------------------------------ program services

/// `sink(ctx, kind, ptr, len)` of a service channel: kind 0 sends `ptr..len` as one message (false:
/// the client is gone), 1 ends the stream, 2 ends it with `ptr..len` as the reason. Services
/// registering DATA may also use 3 to try a send without waiting. The end call is the last.
pub type ServiceSink = extern "C" fn(ctx: *mut std::ffi::c_void, kind: u32, ptr: *const u8, len: usize) -> bool;
/// Starts a producer for one channel (`args` = the OPEN arguments); returns its handle, 0 when
/// refused (after an end call with the reason).
pub type ServiceOpen = extern "C" fn(args: *const u8, len: usize, sink: ServiceSink, ctx: *mut std::ffi::c_void) -> usize;
/// The client closed the channel: the producer for `handle` stops.
pub type ServiceClose = extern "C" fn(handle: usize);
/// One complete inbound DATA message. The bytes are borrowed. False asks the host to retry
/// when the producer's inbox is full, before taking another message and granting more credit.
pub type ServiceData = extern "C" fn(handle: usize, ptr: *const u8, len: usize) -> bool;

#[derive(Clone, Copy)]
struct ServiceCallbacks {
    open: ServiceOpen,
    close: ServiceClose,
    data: Option<ServiceData>,
}

struct ServiceChannel {
    tx: makepad_remote::ChannelTx,
    reason: Mutex<Option<String>>,
}

extern "C" fn service_sink(ctx: *mut std::ffi::c_void, kind: u32, ptr: *const u8, len: usize) -> bool {
    let channel = unsafe { &*(ctx as *const ServiceChannel) };
    let bytes = if len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(ptr, len) } };
    if kind == 0 {
        return channel.tx.send(bytes.to_vec()).is_ok();
    }
    // On a full queue the producer retains its original bytes. A closed channel also
    // signals its producer through the close callback.
    if kind == 3 {
        return channel.tx.try_send(bytes.to_vec()).is_ok();
    }
    // the end: close the channel and give back the program's reference
    let why = String::from_utf8_lossy(bytes).into_owned();
    if kind == 2 {
        *channel.reason.lock().unwrap() = Some(why.clone());
    }
    channel.tx.close(if kind == 2 { makepad_remote::conn::CLOSE_REFUSED } else { makepad_remote::conn::CLOSE_NORMAL }, &why);
    drop(unsafe { std::sync::Arc::from_raw(ctx as *const ServiceChannel) });
    true
}

static ENDPOINT: Mutex<Option<makepad_remote::Endpoint>> = Mutex::new(None);
static SERVICES: Mutex<Vec<(String, u32, ServiceCallbacks, crate::domain::Callback)>> = Mutex::new(Vec::new());
static ACTIVE_SERVICES: Mutex<Vec<std::sync::Arc<ActiveService>>> = Mutex::new(Vec::new());

struct ActiveService {
    scope: crate::domain::Callback,
    callbacks: ServiceCallbacks,
    handle: usize,
    channel: std::sync::Arc<ServiceChannel>,
    // Serialize DATA with domain teardown, which can close from another thread.
    closed: Mutex<bool>,
}

impl ActiveService {
    fn close(&self) {
        self.channel.tx.close(makepad_remote::conn::CLOSE_NORMAL, "app service closed");
        let mut closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        if !*closed {
            *closed = true;
            let _ = self.scope.cleanup(|| (self.callbacks.close)(self.handle));
        }
    }
}

/// The inspect endpoint is host-owned. Retire app handlers and cancel their producers before
/// joining a domain; old endpoint factories reject calls through their incarnation's scope.
pub fn stop_domain(id: u32) {
    PROVIDERS.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| x.2.domain() != id);
    SERVICES.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| x.3.domain() != id);
    // a stopped first domain hands its services to the next one
    if let Some(endpoint) = ENDPOINT.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        serve_first_services(endpoint);
    }
    let channels: Vec<_> = {
        let mut active = ACTIVE_SERVICES.lock().unwrap_or_else(|e| e.into_inner());
        let channels = active.iter().filter(|c| c.scope.domain() == id).cloned().collect();
        active.retain(|c| c.scope.domain() != id);
        channels
    };
    for channel in channels { channel.close(); }
}

fn serve_program_service(endpoint: &makepad_remote::Endpoint, name: &str, version: u32, callbacks: ServiceCallbacks, scope: crate::domain::Callback) {
    let _k = crate::zone_alloc::kept();
    endpoint.register(name, version, program_service(callbacks, scope));
}

/// Select an individual incarnation. A retained factory stops accepting calls at teardown.
pub fn domain_service(id: u32, name: &str) -> Option<makepad_remote::endpoint::Factory> {
    let (_, _, callbacks, scope) = SERVICES.lock().unwrap_or_else(|e| e.into_inner()).iter()
        .find(|(service, version, _, scope)| service == name && *version == 1 && scope.domain() == id).cloned()?;
    Some(program_service(callbacks, scope))
}

fn program_service(callbacks: ServiceCallbacks, scope: crate::domain::Callback) -> makepad_remote::endpoint::Factory {
        std::sync::Arc::new(move |_conn, opened| {
            let channel = std::sync::Arc::new(ServiceChannel { tx: opened.channel.tx(), reason: Mutex::new(None) });
            // one reference for the program (freed by its end call), one kept here
            let for_program = std::sync::Arc::into_raw(channel.clone()) as *mut std::ffi::c_void;
            let active = scope.call(|| {
                let handle = (callbacks.open)(opened.args.as_ptr(), opened.args.len(), service_sink, for_program);
                if handle == 0 { return None; }
                let _kept = crate::zone_alloc::kept();
                let active = std::sync::Arc::new(ActiveService { scope, callbacks, handle, channel: channel.clone(), closed: Mutex::new(false) });
                ACTIVE_SERVICES.lock().unwrap_or_else(|e| e.into_inner()).push(active.clone());
                // Stop can race an open already in flight: it either drains this entry or this
                // check closes it. The callback's registration keeps the domain alive throughout.
                if !scope.running() { active.close(); }
                Some(active)
            });
            if active.is_none() {
                drop(unsafe { std::sync::Arc::from_raw(for_program as *const ServiceChannel) });
            }
            let Some(active) = active.flatten() else {
                let why = channel.reason.lock().unwrap().take().unwrap_or_else(|| "the program refused".into());
                return Err((makepad_remote::conn::CLOSE_REFUSED, why));
            };
            let ch = opened.channel;
            let service = active.clone();
            { let _k = crate::zone_alloc::kept();
            let view = crate::vfs::source();
            if let Err(e) = std::thread::Builder::new().name("run-inspect-service".into()).spawn(move || {
                let _view = view.map(crate::vfs::bind_source);
                'receive: while let Some(ev) = ch.recv() {
                    match ev {
                        makepad_remote::Event::Data(bytes) => {
                            if let Some(data) = callbacks.data {
                                loop {
                                    let closed = service.closed.lock().unwrap_or_else(|e| e.into_inner());
                                    if *closed { break 'receive; }
                                    match scope.call(|| data(service.handle, bytes.as_ptr(), bytes.len())) {
                                        Some(true) => break,
                                        None => break 'receive,
                                        Some(false) => {}
                                    }
                                    drop(closed);
                                    std::thread::sleep(std::time::Duration::from_millis(1));
                                }
                            }
                        }
                        makepad_remote::Event::Closed(..) => break,
                        makepad_remote::Event::Opened(_) => {}
                    }
                }
                service.close();
                ACTIVE_SERVICES.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| !std::sync::Arc::ptr_eq(c, &service));
            }) {
                active.close();
                ACTIVE_SERVICES.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| !std::sync::Arc::ptr_eq(c, &active));
                return Err((makepad_remote::conn::CLOSE_REFUSED, e.to_string()));
            }
            }
            Ok(())
        })
}

/// The program registers the service `name` (makepad-platform: `frames`): the host serves it on
/// its endpoint, each channel a producer the program runs. The same mechanism as
/// [`relax_register_inspect`], for streams.
pub extern "C" fn relax_register_remote_service(name: *const u8, len: usize, version: u32, open: ServiceOpen, close: ServiceClose) {
    register_remote_service(name, len, version, ServiceCallbacks { open, close, data: None });
}

/// Registration with a DATA callback. The original entry point keeps its five-argument ABI.
pub extern "C" fn relax_register_remote_service_data(name: *const u8, len: usize, version: u32, open: ServiceOpen, close: ServiceClose, data: ServiceData) {
    register_remote_service(name, len, version, ServiceCallbacks { open, close, data: Some(data) });
}

fn register_remote_service(name: *const u8, len: usize, version: u32, callbacks: ServiceCallbacks) {
    let _kept = crate::zone_alloc::kept();
    let Some(scope) = crate::domain::callback() else { return };
    let name = unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(name, len)).into_owned() };
    let mut services = SERVICES.lock().unwrap_or_else(|e| e.into_inner());
    services.retain(|x| !(x.0 == name && x.3.domain() == scope.domain()));
    services.push((name.clone(), version, callbacks, scope));
    // like the commands: the first domain's service is the process's; a later domain's waits
    let first = services.iter().filter(|x| x.0 == name).min_by_key(|x| x.3.domain()).is_some_and(|x| x.3 == scope);
    drop(services);
    // the endpoint may be up already; otherwise `start` serves what is registered by then
    if first {
        if let Some(endpoint) = ENDPOINT.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            serve_program_service(endpoint, &name, version, callbacks, scope);
        }
    }
}

/// Each service name served by its first remaining domain (after `start`, or a domain stopped).
fn serve_first_services(endpoint: &makepad_remote::Endpoint) {
    let services = SERVICES.lock().unwrap_or_else(|e| e.into_inner());
    for (i, (name, version, callbacks, scope)) in services.iter().enumerate() {
        let first = services.iter().enumerate().filter(|(_, x)| x.0 == *name).min_by_key(|(_, x)| x.3.domain()).map(|(j, _)| j);
        if first == Some(i) {
            serve_program_service(endpoint, name, *version, *callbacks, *scope);
        }
    }
}

// ------------------------------------------------------------------ program wait entries

thread_local! {
    /// The thread is between `relax_wait_enter` and the wait's end (`wait_left`).
    static IN_WAIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Relax std's sync/raw.rs and sys/posix.rs: a program thread blocks on a futex (kind: 1 mutex, 2
/// condvar, 3 read lock, 4 write lock, 5 park, 6 once; holder: a mutex holder's tag) or joins a
/// thread (kind 7; holder: its pthread handle).
///
/// # Safety
/// Until `relax_wait_leave` (or a `relax_wait_interrupted` that unwinds) the thread must not allocate
/// or free in its program heap, nor leave it: `zone_alloc::domain::before_wait`'s contract.
pub unsafe extern "C" fn relax_wait_enter(kind: u32, addr: usize, holder: usize) {
    // asleep a program thread keeps no CPU token: what it sleeps on (another job, a lock its holder
    // keeps while it waits for a build) may need one
    if !crate::owner::in_fork_child() {
        makepad_cpu_budget::lend();
    }
    let _ = IN_WAIT.try_with(|w| w.set(true));
    if kind == 7 {
        // a join: the holder is the joined thread's pthread handle
        crate::waits::enter(crate::waits::Kind::Join, 0, holder as u64, "join");
        return;
    }
    const LABELS: [&str; 9] = ["futex", "mutex", "condvar", "rwlock read", "rwlock write", "park", "once", "join", "sleep"];
    crate::waits::enter(crate::waits::Kind::Futex, addr as u64, holder as u64, LABELS.get(kind as usize).copied().unwrap_or("futex"));
    // a wait is where a program thread may go quiet: its program heap's current chunks are
    // settled first (the blocks other threads freed into them, their free pages; a pass over
    // its classes, small next to the futex call)
    // SAFETY: last, so that nothing here allocates after it; from the return to `wait_left`, which
    // ends it first, the caller keeps the contract (Relax std only makes the wait's system calls).
    unsafe { crate::zone_alloc::domain::before_wait() };
}

pub extern "C" fn relax_wait_leave() {
    wait_left();
    // a test's watch that expired while it waited: it unwinds from here as a hang
    crate::jit::watchdog_at_wait(|| {});
}

/// Relax std's sys futex_wait: a signal ended the wait's system call (EINTR) and the wait goes
/// on. A test's watch that expired meanwhile (its kick is that signal) leaves the wait here and
/// unwinds it as a hang: a lock no one releases never brings the thread to relax_wait_leave.
pub extern "C" fn relax_wait_interrupted() {
    crate::jit::watchdog_at_wait(wait_left);
}

/// The thread's frames are cut away, by a contained fault, a watchdog's interrupt or the run's end:
/// a wait they were in ends here, since its `relax_wait_leave` never runs. Before anything on the way
/// out allocates or runs program code.
pub(crate) fn wait_abandoned() {
    if IN_WAIT.try_with(|w| w.get()).unwrap_or(false) {
        wait_left();
    }
}

/// A wait's end in the registry, the CPU budget and the program heap.
fn wait_left() {
    // (first: what follows may allocate)
    crate::zone_alloc::domain::after_wait();
    let _ = IN_WAIT.try_with(|w| w.set(false));
    if !crate::owner::in_fork_child() {
        makepad_cpu_budget::take_back();
    }
    crate::waits::leave();
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    codever::reset_statics();
    events::reset_statics();
    experiments::reset_statics();
    flightrec::reset_statics();
    heap::reset_statics();
    instrument::reset_statics();
    pstream::reset_statics();
    remarks::reset_statics();
    tierlog::reset_statics();
    timeline::reset_statics();
    if let Some(server) = hooks::server() {
        (server.reset_statics)();
    }
    reset(&PROVIDERS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SERVICES, Mutex::new(Vec::new()));
    reset(&ACTIVE_SERVICES, Mutex::new(Vec::new()));
}

#[cfg(test)]
mod pack_tests {
    use super::{activity, pstream};

    #[test]
    fn packed_static_str_uses_48_bits_respects_utf8_and_clears_site() {
        // Bit 47 is inside ADDRESS_MASK (required for 48-bit VA Linux AArch64 PIE mappings).
        assert_ne!(activity::ADDRESS_MASK & (1 << 47), 0);
        assert_eq!(activity::ADDRESS_MASK & (1 << 48), 0);

        let sample: &'static str = "relax-pack-roundtrip";
        let packed = activity::pack(sample);
        assert_eq!(activity::unpack(packed), sample);
        assert_eq!(activity::pack(""), 0);
        assert_eq!(activity::unpack(0), "");

        // Multi-byte UTF-8 boundary: "é" is 2 bytes; clamping to 3 bytes backs off to 2 bytes.
        let utf8: &'static str = "éé";
        let clamped = activity::pack_with_limit(utf8, 3);
        assert_eq!(activity::unpack(clamped), "é");
        // Clamping a 2-byte char to 1 byte yields 0 rather than invalid UTF-8.
        assert_eq!(activity::pack_with_limit("é", 1), 0);

        // pstream::pack_str leaves bit 63 (SITE) clear even for strings longer than 0x7fff.
        let long: &'static str = Box::leak("a".repeat(0x8005).into_boxed_str());
        let ps = pstream::pack_str(long);
        assert_eq!(ps & pstream::SITE, 0);
        assert_eq!(pstream::unpack_str(ps).len(), 0x7fff);
        assert_eq!(activity::unpack(ps).len(), 0x7fff);

        // Bit 47 (48-bit Linux AArch64 PIE VA) is preserved verbatim; addresses past 48 bits fail closed to 0.
        let hi47 = (1u64 << 47) | 0x1000;
        assert_eq!(activity::pack_parts(hi47, "abcd", 0xffff), hi47 | (4u64 << 48));
        assert_eq!(activity::pack_parts(1u64 << 48, "abcd", 0xffff), 0);
        assert_eq!(activity::pack_parts(0, "abcd", 0xffff), 0);
    }
}
