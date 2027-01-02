//! `makepad run`'s background type check. Type checking on the startup path is demand-driven (a
//! build checks the bodies it needs, the ahead helpers the ones its callers are about to need);
//! every body is still checked (the user's rule, 2026-11-02). After the first present (a headless
//! program: once main runs) one thread and its workers (`BgPool`, at the background CPU class)
//! type-check every body owner of the dependency crates -- first what main reaches (the fns its
//! checked bodies name, wave by wave), then every other owner, crate by crate -- yielding while
//! the program's threads compile, its UI waits or a front writer waits. Results are taken in
//! input order on the one thread, so what it reports and stores does not depend on the workers. An error is reported at once, as a compile error of code that has not run (stderr, the
//! launcher's report, the run's diagnostics), whether that code ever runs or not; the program
//! itself never runs unchecked code (a build checks its body first, jit.rs). A crate whose every
//! body is clean stores its verdict (cache.rs crate_check_key and app_check_key).
//! The run checks the app's bodies and items before main, or beside main with a first-frame gate.
//! Proc-macro crates run in the macro host and the sysroot ships checked. The background check uses
//! Tcx::typeck_unstored, so the program's builds keep only the bodies they use.
//!
//! For `makepad run`, this thread also checks each dependency's items once its skipped files
//! have loaded. Only a clean item verdict is reused, by fingerprint first, then by interface.
//! The load reports its resolution errors independently on every run.
//!
//! `makepad test` runs it too (relax issue 231, item 7), over the registry crates the tests see
//! (their path dependencies have the strict test-deps check, check.rs start_test_deps): a body of
//! one that Relax cannot compile is a Relax gap, said once when found, never the run's exit code,
//! and stored (a Failed verdict) so a warm run checks nothing. A run no present will come to (a
//! test run, a headless program) loads the skipped files itself, one crate at a time: the
//! completion thread waits for a first present. A crate's check stores its progress file by file
//! (`Files`): a run that ends before a crate's verdict leaves the next run only the files not in.

use crate::borrowck::lazy::StoredVerdict;
use crate::check::{audit_dir, AuditReads, CheckAudit, ItemKeys, ReadBarrier};
use crate::jit::{self, FrontShared, Unit};
use crate::program::{DefId, DefKind, Program};
use crate::tcx::Tcx;
use crate::typeck::{Body, Res};
use relax_session::sync::{Condvar, Mutex};
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

/// body owners checked, owners with errors, crates whose verdict was stored, cpu ns, wall ns
/// from its start to its end (0 while it runs), files whose progress was stored, owners not checked
/// for their files' stored progress
pub static STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// The check is under way (started and not ended): it fills the type side for every body owner of
/// the dependency crates, so the settle rebuild waits for its end. Rebuilt before it, the devhub
/// panel's compiler arena grew back from 0.55 to 1.05 GB committed (352 MB live, against 81 MB when
/// the rebuild came after it): signatures and declarations of 63k checked owners.
static RUNNING: AtomicBool = AtomicBool::new(false);

pub fn running() -> bool {
    RUNNING.load(Ordering::Acquire)
}

/// What a run's background check covers.
pub struct Scope {
    /// the program's crate (covered by the app gate)
    pub root: u32,
    /// where `makepad run`'s reachability walk starts
    pub main: Option<DefId>,
    /// a test run's subjects (empty: `makepad run`): only the registry crates they see are checked
    /// here, and the walk starts at their test fns
    pub test_subjects: Vec<u32>,
    /// per program crate: `` `name` version `` of a registry or git package, whose findings are Relax
    /// gaps (cargo builds it)
    pub registry: Vec<Option<String>>,
}

impl Scope {
    fn registry_warning(&self, k: u32, subject: &'static str) -> Option<(&str, &'static str)> {
        self.registry.get(k as usize)?.as_deref().map(|label| (label, subject))
    }
}

/// Starts the background check of unit `up`.
pub fn start(up: *mut Unit, scope: Scope) {
    if std::env::var("RELAX_BG_TYPECK").is_ok_and(|v| v == "0") { return; }
    let upn = up as usize;
    let _k = crate::zone_alloc::kept();
    RUNNING.store(true, Ordering::Release);
    // (typeck recurses deeply on big bodies: the check workers' stack)
    let spawned = crate::run_threads::spawn_sized("run-typeck-bg", 256 << 20, move || {
        let _z = crate::zone_alloc::compiler_thread();
        // ended however it ends (done, the run stopping, a panic); its workers are joined by
        // then (`run`'s BgPool). Its verdicts are written at once (the run monitor, woken)
        struct Ended;
        impl Drop for Ended {
            fn drop(&mut self) {
                crate::run::arm_typeck_bg_flush();
                RUNNING.store(false, Ordering::Release);
                crate::run::wake_monitor();
            }
        }
        let _ended = Ended;
        run(upn as *mut Unit, &scope);
    });
    if spawned.is_err() { RUNNING.store(false, Ordering::Release); }
}

/// The run stops, or quits: a crate's verdict is stored only once all of it is checked, and the
/// next launch checks what this one left
fn stopping() -> bool {
    crate::preempt::is_stopped()
        || crate::owner::exit_tid() != 0
        || crate::jit::QUIT_SEEN.load(Ordering::Relaxed)
        || crate::run_threads::ending()
}

/// On the owner, look up dependency fingerprints. Return the body selection and keys, stored
/// body findings, and the union of body and item misses that can try an interface key.
fn todo_crates(u: &Unit, scope: &Scope, skipped: &[u128], items: &mut ItemPass) -> (Vec<bool>, Vec<Option<u128>>, Vec<(u32, usize)>, Vec<u32>) {
    use crate::vfs::canonical as canon;
    let std_dir = format!("{}/", canon(&crate::std_dir()).trim_end_matches('/'));
    let prog = &u.prog;
    let mut findings = Vec::new();
    let mut misses = Vec::new();
    let (todo, keys) = (0..prog.crates.len() as u32).map(|k| {
        let c = &prog.crates[k as usize];
        if c.proc_macro
            || matches!(prog.syms.str(c.name), "core" | "alloc" | "std" | "proc_macro")
            || canon(c.root_path()).starts_with(&std_dir) {
            return (false, None);
        }
        if k == scope.root || crate::borrowck::event::app_crate(prog, k) { return (false, None); }
        if !scope.test_subjects.is_empty()
            && !(scope.registry.get(k as usize).is_some_and(|r| r.is_some()) && scope.test_subjects.iter().any(|&s| prog.crate_sees(s, k))) {
            return (false, None);
        }
        let Some(c) = &u.cache else {
            if scope.test_subjects.is_empty() { items.pending.insert(k, ItemKeys::default()); }
            return (true, None);
        };
        let c = unsafe { &mut *c.get() };
        if scope.test_subjects.is_empty() {
            if let Some(keys) = ItemKeys::missed(c, k, skipped[k as usize]) { items.pending.insert(k, keys); }
            else { items.stored += 1; }
        }
        let body = match c.crate_check_key(k, skipped[k as usize], 0) {
            Some(key) => match c.borrowck_stored(key) {
                Some(StoredVerdict::Clean) => (false, None),
                Some(StoredVerdict::Failed(errors)) => {
                    findings.push((k, errors.len()));
                    (false, None)
                }
                _ => (true, Some(key)),
            },
            None => (true, None),
        };
        if body.1.is_some() || items.pending.contains_key(&k) { misses.push(k); }
        body
    }).unzip();
    (todo, keys, findings, misses)
}

/// Where a body owner of a crate checked here stands in this run.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Owner {
    Clean,
    Failed,
    /// not checked yet (or it waits on a skipped file)
    Left,
}

/// A crate's check file by file (relax issue 231, item 7): a file whose every body owner this run
/// checked clean stores its progress once (cache.rs file_check_key), so a run that ends before its
/// crate's verdict (a crate of 10k owners is 2.5 s of checking, and a test run does not wait for
/// it) leaves the next one only the files not in yet. The crate's verdict still waits for all of it.
#[derive(Default)]
struct Files {
    /// per file of the crates checked here (the ones loaded so far): its entry's key, and whether
    /// the entry is stored (by an earlier run, or by this one)
    keys: HashMap<u32, (u128, bool)>,
    /// per file with an entry to come: its owners not checked clean yet
    left: HashMap<u32, usize>,
    /// files with an owner that has errors: no entry this run
    bad: HashSet<u32>,
}

impl Files {
    /// Whether the owners of `file` are still to check: not when its entry is stored.
    fn todo(&self, file: u32) -> bool {
        !self.keys.get(&file).is_some_and(|k| k.1)
    }

    /// A pass over the crates' owners (each with its file and where it stands): what each file has
    /// left. The keys of the files it finds complete (every owner checked clean before this pass).
    fn pass(&mut self, owners: impl Iterator<Item = (u32, Owner)>) -> Vec<u128> {
        self.left.clear();
        for (file, at) in owners {
            if !self.todo(file) || !self.keys.contains_key(&file) {
                continue;
            }
            let left = self.left.entry(file).or_insert(0);
            match at {
                Owner::Clean => {}
                Owner::Failed => { self.bad.insert(file); }
                Owner::Left => *left += 1,
            }
        }
        let complete: Vec<u32> = self.left.iter().filter(|(_, n)| **n == 0).map(|(f, _)| *f).collect();
        complete.into_iter().filter_map(|f| self.complete(f)).collect()
    }

    /// The files whose entry is stored: their owners are not checked again (`todo`), as the
    /// workers of a batch see it.
    fn stored(&self) -> HashSet<u32> {
        self.keys.iter().filter(|(_, k)| k.1).map(|(f, _)| *f).collect()
    }

    /// An owner of `file` checked: the file's key when that completes it clean (its entry to store).
    fn checked(&mut self, file: u32, clean: bool) -> Option<u128> {
        if !clean {
            self.bad.insert(file);
            return None;
        }
        let left = self.left.get_mut(&file)?;
        *left = left.saturating_sub(1);
        if *left == 0 { self.complete(file) } else { None }
    }

    /// Its entry, once: not for a file with errors, nor one stored already.
    fn complete(&mut self, file: u32) -> Option<u128> {
        if self.bad.contains(&file) {
            return None;
        }
        let k = self.keys.get_mut(&file)?;
        if k.1 {
            return None;
        }
        k.1 = true;
        Some(k.0)
    }
}

/// The progress keys of the files of `crates` (crate, its check key) not in `known` yet, and
/// whether each one's entry is stored (on the owner: the cache is the owner's).
fn file_keys(u: &Unit, crates: &[(u32, u128)], known: &HashSet<u32>) -> Vec<(u32, u128, bool)> {
    let Some(c) = u.cache.as_ref() else { return Vec::new() };
    let c = unsafe { &mut *c.get() };
    let prog = &u.prog;
    let crates: HashMap<u32, u128> = crates.iter().copied().collect();
    let mut out = Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();
    for m in prog.mods.iter() {
        let Some(&key) = crates.get(&m.krate) else { continue };
        if known.contains(&m.file) || !seen.insert(m.file) {
            continue;
        }
        let Some(path) = prog.file_paths.get(m.file as usize) else { continue };
        let fk = c.file_check_key(key, path);
        out.push((m.file, fk, matches!(c.borrowck_stored(fk), Some(StoredVerdict::Clean))));
    }
    out
}

/// No present will come to this run (a test run, a headless program): the completion thread,
/// which waits for one, loads no skipped file, so this check loads the ones it needs -- unless the
/// run loads none in the background (jit::background_loads): then, as in a windowed run, the check
/// waits for the program or an edit to load them.
fn no_present_coming() -> bool {
    jit::past_startup_headless() && !jit::FIRST_PRESENT.load(Ordering::Acquire) && jit::background_loads()
}

/// The cores the background check leaves the foreground JIT and the UI thread when it checks
/// beside the program's compiles (`admit_with`).
const COSCHED_RESERVE: usize = 2;

/// What `admit_with` reads (atomics only: every worker asks before every definition).
#[derive(Clone, Copy, Debug)]
struct Gates {
    /// no demand compile runs or ran within TIER1_POLL (jit::tier1_workers_ready)
    tier1_ready: bool,
    ui_episode: bool,
    writer_waiting: bool,
    urgent: bool,
    app_check: bool,
    /// `RELAX_BG_COSCHED` (default on)
    cosched: bool,
    first_present: bool,
    /// the background check's workers (`bg_workers`)
    workers: usize,
    /// the JIT's running jobs and demand compiles (jit::active_compile_jobs_approx)
    active: usize,
}

/// How many of the background check's workers may check a definition now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admit {
    /// none: it waits
    Wait,
    /// every one (the program's compiles and the app check are quiet)
    All,
    /// this many at once, each holding a token (BG_RUNNING_TOKENS) for one definition
    Spare(usize),
}

/// The background check's turn (CO-SCHED). None while the UI thread is in a JIT block episode, a
/// front writer waits or urgent work is queued (hard gates, always). All its workers when the
/// program's compiles and the app check are quiet (as without co-scheduling). Beside them, after
/// the first present only (the first frame's compiles have the machine), the cores the JIT's
/// running jobs and COSCHED_RESERVE leave: `spare` workers, one definition per token. The program's
/// compiles never wait on a token.
fn admit_with(g: Gates) -> Admit {
    if g.ui_episode || g.writer_waiting || g.urgent {
        return Admit::Wait;
    }
    if g.tier1_ready && !g.app_check {
        return Admit::All;
    }
    if !g.cosched || !g.first_present {
        return Admit::Wait;
    }
    match g.workers.saturating_sub(g.active.saturating_add(COSCHED_RESERVE)) {
        0 => Admit::Wait,
        n => Admit::Spare(n),
    }
}

/// `RELAX_BG_COSCHED`, read once a run: 0 unread, 1 off (`0`, `false`, `off`), 2 on (the default).
static COSCHED: AtomicU8 = AtomicU8::new(0);

fn cosched_on() -> bool {
    match COSCHED.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = !std::env::var("RELAX_BG_COSCHED").is_ok_and(|v| matches!(v.trim(), "0" | "false" | "off"));
            COSCHED.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// The background check's workers this run (`bg_workers`, set when its pool is made; 0: not yet).
static BG_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// Workers checking a definition beside the program's compiles (`Admit::Spare`), each holding one
/// token for that definition.
static BG_RUNNING_TOKENS: AtomicI32 = AtomicI32::new(0);

/// One token if fewer than `spare` are taken.
fn take_token(tokens: &AtomicI32, spare: usize) -> bool {
    let cap = spare.min(i32::MAX as usize) as i32;
    tokens.try_update(Ordering::AcqRel, Ordering::Acquire, |t| (t < cap).then_some(t + 1)).is_ok()
}

fn give_token(tokens: &AtomicI32) {
    let _ = tokens.try_update(Ordering::AcqRel, Ordering::Acquire, |t| Some((t - 1).max(0)));
}

/// `admit_with` now.
fn checker_admits() -> Admit {
    let workers = match BG_WORKERS.load(Ordering::Relaxed) {
        0 => bg_workers(),
        n => n,
    };
    admit_with(Gates {
        tier1_ready: jit::tier1_workers_ready(),
        ui_episode: crate::postframe::ui_in_episode(),
        writer_waiting: crate::preempt::writer_waiting(),
        urgent: crate::preempt::urgent(),
        app_check: crate::check::app_check_running(),
        cosched: cosched_on(),
        first_present: jit::FIRST_PRESENT.load(Ordering::Acquire),
        workers,
        active: jit::active_compile_jobs_approx(),
    })
}

/// A turn at a run of definitions (`checker_turn`, held over a chunk's definitions while `holds`):
/// its token, if it took one, goes back when it ends.
#[must_use]
struct Turn {
    token: bool,
}

impl Turn {
    /// Whether the turn goes on to the next definition: what `checker_turn` admits now still
    /// covers it (no UI episode, waiting front writer or urgent work; beside the program's
    /// compiles, a token among the spare cores' count).
    fn holds(&self) -> bool {
        match checker_admits() {
            Admit::All => true,
            Admit::Spare(n) => self.token && BG_RUNNING_TOKENS.load(Ordering::Acquire).max(0) as usize <= n,
            Admit::Wait => false,
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if self.token {
            give_token(&BG_RUNNING_TOKENS);
        }
    }
}

/// `checker_turn`'s waits while it is not admitted: short first (the program's work often ends
/// within milliseconds), then at most 20 ms apart.
const TURN_BACKOFF_MS: [u64; 4] = [2, 4, 8, 20];

/// The program's compiles, UI episodes, front writers and the app check go first, including
/// between individual definitions (beside the program's compiles: a spare core's token, held while
/// `Turn::holds`). None: the run stops.
fn checker_turn() -> Option<Turn> {
    let mut waits = 0usize;
    loop {
        if stopping() { return None; }
        match checker_admits() {
            Admit::All => return Some(Turn { token: false }),
            Admit::Spare(n) if take_token(&BG_RUNNING_TOKENS, n) => return Some(Turn { token: true }),
            _ => {}
        }
        let ms = TURN_BACKOFF_MS[waits.min(TURN_BACKOFF_MS.len() - 1)];
        waits += 1;
        if !crate::run_threads::sleep(std::time::Duration::from_millis(ms)) {
            return None;
        }
    }
}

/// Workers of the background check on a performance core now (`FastCoreGuard`), one per chunk.
static BG_FAST_TOKENS: AtomicI32 = AtomicI32::new(0);

/// How many of the background check's workers may run on a performance core now: none while a
/// real-time thread is live, the UI thread is in a JIT episode or urgent work is queued; else the
/// performance cores the person's work leaves (`fast_room`, 0 on a machine with one kind of core)
/// less one core of headroom and one per running JIT job, so the program's tier-ups take them first.
fn bg_fast_cap(active_jit: usize) -> usize {
    bg_fast_cap_with(makepad_cpu_budget::fast_room() as usize, active_jit, jit::rt_live(), crate::postframe::ui_in_episode(), crate::preempt::urgent())
}

/// `bg_fast_cap` from what it reads.
fn bg_fast_cap_with(fast_room: usize, active_jit: usize, rt_live: bool, ui_episode: bool, urgent: bool) -> usize {
    if rt_live || ui_episode || urgent {
        return 0;
    }
    fast_room.saturating_sub(active_jit.saturating_add(1))
}

/// A chunk's performance core (`BG_FAST_TOKENS`): taken at the chunk's start when `bg_fast_cap`
/// leaves one, the thread's Background work a tier-up's meanwhile (QoS DEFAULT on macOS: a
/// performance core; Linux and Windows keep Background's priority), given back when it drops (the
/// chunk's end, a preemption's pause, a turn that no longer holds) or when the cap falls below the
/// tokens taken (`recheck`, between definitions).
#[must_use]
struct FastCoreGuard(bool);

impl FastCoreGuard {
    fn enter() -> Self {
        Self::enter_with(bg_fast_cap(jit::active_compile_jobs_approx()))
    }

    fn enter_with(cap: usize) -> Self {
        let fast = take_token(&BG_FAST_TOKENS, cap);
        if fast {
            makepad_cpu_budget::set_thread_work(makepad_cpu_budget::WORK_TIER_UP);
        }
        FastCoreGuard(fast)
    }

    /// Between definitions: the core goes back once the cap is below the tokens taken (a JIT job
    /// started, a UI episode, a real-time thread); the chunk goes on at the plain class.
    fn recheck(&mut self) {
        if self.0 && BG_FAST_TOKENS.load(Ordering::Acquire).max(0) as usize > bg_fast_cap(jit::active_compile_jobs_approx()) {
            self.release();
        }
    }

    fn release(&mut self) {
        if std::mem::take(&mut self.0) {
            makepad_cpu_budget::set_thread_work(makepad_cpu_budget::WORK_PLAIN);
            give_token(&BG_FAST_TOKENS);
        }
    }
}

impl Drop for FastCoreGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// A positive `RELAX_JOBS` within the background CPU budget and available RAM
/// (2 GiB a worker: a big body's check peaks near that).
/// 1: the background check's own thread checks, no worker starts.
fn worker_count(env_jobs: Option<usize>, bg_limit: usize, free_ram: u64) -> usize {
    let wanted = env_jobs.filter(|&n| n > 0).unwrap_or(bg_limit);
    (wanted.min(bg_limit) as u64).min(free_ram / (2 << 30)).max(1) as usize
}

fn bg_workers() -> usize {
    let env_jobs = std::env::var("RELAX_JOBS").ok().and_then(|v| v.parse::<usize>().ok());
    let bg_limit = makepad_cpu_budget::background_limit() as usize;
    worker_count(env_jobs, bg_limit, crate::unit_cache::worker_headroom())
}

/// Item definitions a worker claims at once (`run_ordered_chunked`): one turn, one front read.
const ITEM_CHUNK: usize = 64;
/// Body owners a worker claims at once: a body's check is longer than an item's.
const BODY_CHUNK: usize = 16;

/// The reachability walk's tail: past its first 2 waves, a wave of at most this many owners ends
/// it (the flat batch checks the rest).
const WALK_TAIL_WAVE: usize = 4;
/// Past this many waves, once the walk has held `WALK_MAX_OWNERS` owners, it ends too.
const WALK_MAX_WAVES: usize = 8;
const WALK_MAX_OWNERS: usize = 2048;

/// A chunk's work: items `lo..hi`, their results pushed in order. It may stop early (the run
/// stops, or the batch is `aborted`): fewer results than items end the batch there.
type ChunkWork<R> = Arc<dyn Fn(usize, usize, &AtomicBool, &mut Vec<R>) + Send + Sync>;

/// One batch of a `BgPool`: items `0..len`, taken a chunk at a time by its workers.
struct Batch {
    len: usize,
    /// items a worker claims at once (one atomic each)
    chunk: usize,
    next: AtomicUsize,
    /// a worker's chunk panicked, or the coordinator stopped committing: no item is taken more
    aborted: AtomicBool,
    /// the workers' CPU time on it
    cpu_ns: AtomicU64,
    /// checks the chunk that starts at item `lo` and hands its results over; false: it panicked
    run: Arc<dyn Fn(usize, &AtomicBool) -> bool + Send + Sync>,
}

struct PoolState {
    batch: Option<Arc<Batch>>,
    /// the batch's number: every worker takes part in every batch, in order
    gen: u64,
    /// workers not done with batch `gen` yet
    remaining: usize,
    shutdown: bool,
}

struct PoolShared {
    state: Mutex<PoolState>,
    /// a batch is published, or the pool shuts down
    work_cv: Condvar,
    /// a batch's last worker is done with it
    idle_cv: Condvar,
}

/// The background check's workers: started as batches grow (a warm run with nothing to check
/// starts none), at the background CPU class, on threads of their own --
/// never the shared pool's (crate::pool: a Linux thread without CAP_SYS_NICE lowered to the
/// background class cannot be raised again, and the pool's threads run interactive work). Each
/// batch's results are committed on the calling thread in input order, so what the check reports
/// and stores is the same with any number of workers. Joined when dropped: before the check's
/// end clears `RUNNING`, so the settle rebuild never sees one alive.
struct BgPool {
    max_workers: usize,
    shared: Arc<PoolShared>,
    handles: Vec<std::thread::JoinHandle<()>>,
    spawn_refused: bool,
}

/// A batch's results as its workers finish their chunks, taken in input order.
struct OrderedState<R> {
    /// the next chunk the coordinator commits
    want: usize,
    /// per chunk: its results, once its worker is done with it
    ready: Vec<Option<Vec<R>>>,
    /// a chunk's panic: the batch ends
    panicked: Option<String>,
}

struct OrderedOut<R> {
    state: Mutex<OrderedState<R>>,
    cv: Condvar,
}

/// Ends the coordinator's part of a batch: no item is taken more, and every worker is done with
/// it (holding none of its state) before `run_ordered_chunked` returns.
struct BatchGuard<'a> {
    shared: &'a PoolShared,
    batch: &'a Batch,
}

impl Drop for BatchGuard<'_> {
    fn drop(&mut self) {
        self.batch.aborted.store(true, Ordering::Release);
        let st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut st = self.shared.idle_cv.wait_while(st, |s| s.remaining != 0).unwrap_or_else(|p| p.into_inner());
        st.batch = None;
    }
}

impl BgPool {
    fn new(max_workers: usize) -> Self {
        BgPool {
            max_workers,
            shared: Arc::new(PoolShared {
                state: Mutex::new(PoolState { batch: None, gen: 0, remaining: 0, shutdown: false }),
                work_cv: Condvar::new(),
                idle_cv: Condvar::new(),
            }),
            handles: Vec::new(),
            spawn_refused: false,
        }
    }

    /// Grow to the largest batch so far, up to the background budget.
    fn ensure_started(&mut self, len: usize) {
        let wanted = self.max_workers.min(len);
        if self.spawn_refused || self.handles.len() >= wanted { return; }
        // (no batch is out: each worker begins with the next one)
        let gen = self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).gen;
        for i in self.handles.len()..wanted {
            let shared = self.shared.clone();
            match crate::run_threads::spawn_sized(&format!("run-typeck-bg-{i}"), crate::run_threads::COMPILER_STACK, move || bg_worker(shared, gen)) {
                Ok(h) => self.handles.push(h),
                Err(e) => {
                    self.spawn_refused = true;
                    eprintln!("relax: could not start background check worker {i} ({e})");
                    break;
                }
            }
        }
    }

    /// Runs `work` over every item of `0..len`, a chunk of at most `chunk` items per claim, on the
    /// workers (or on this thread, with one worker, one item, or none started) and
    /// `commit(i, result)` on this thread in `0..len` order. A small batch takes smaller chunks, so
    /// every worker has a share. True: every item committed (no `Break`, no chunk that ended early,
    /// no panic). And the workers' CPU ns (0 when it ran here: this thread's own clock has it).
    fn run_ordered_chunked<R: Send + 'static>(
        &mut self,
        len: usize,
        chunk: usize,
        work: ChunkWork<R>,
        mut commit: impl FnMut(usize, R) -> ControlFlow<()>,
    ) -> (bool, u64) {
        if len == 0 { return (true, 0); }
        if self.max_workers > 1 && len > 1 { self.ensure_started(len); }
        if self.max_workers <= 1 || len <= 1 || self.handles.is_empty() {
            let chunk = chunk.max(1);
            let aborted = AtomicBool::new(false);
            let mut lo = 0;
            while lo < len {
                let hi = (lo + chunk).min(len);
                let mut out = Vec::with_capacity(hi - lo);
                if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(lo, hi, &aborted, &mut out))) {
                    eprintln!("relax: the background type check failed: {}", jit::payload_text(&*p));
                    return (false, 0);
                }
                let short = out.len() < hi - lo;
                for (j, r) in out.into_iter().enumerate() {
                    if commit(lo + j, r).is_break() { return (false, 0); }
                }
                if short { return (false, 0); }
                lo = hi;
            }
            return (true, 0);
        }
        // (at least two chunks per worker while the batch has items for them)
        let chunk = chunk.min(len.div_ceil(self.handles.len() * 2)).max(1);
        let n_chunks = len.div_ceil(chunk);
        let out = Arc::new(OrderedOut {
            state: Mutex::new(OrderedState { want: 0, ready: (0..n_chunks).map(|_| None).collect(), panicked: None }),
            cv: Condvar::new(),
        });
        let run: Arc<dyn Fn(usize, &AtomicBool) -> bool + Send + Sync> = {
            let out = out.clone();
            Arc::new(move |lo, aborted| {
                let hi = (lo + chunk).min(len);
                let mut res = Vec::with_capacity(hi - lo);
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(lo, hi, aborted, &mut res)));
                let c = lo / chunk;
                let mut st = out.state.lock().unwrap_or_else(|p| p.into_inner());
                match r {
                    Ok(()) => {
                        st.ready[c] = Some(res);
                        if c == st.want { out.cv.notify_one(); }
                        true
                    }
                    Err(p) => {
                        st.panicked = Some(jit::payload_text(&*p));
                        out.cv.notify_one();
                        false
                    }
                }
            })
        };
        let batch = Arc::new(Batch { len, chunk, next: AtomicUsize::new(0), aborted: AtomicBool::new(false), cpu_ns: AtomicU64::new(0), run });
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            st.gen += 1;
            st.batch = Some(batch.clone());
            st.remaining = self.handles.len();
            self.shared.work_cv.notify_all();
        }
        let guard = BatchGuard { shared: &self.shared, batch: &batch };
        let mut completed = true;
        'chunks: for c in 0..n_chunks {
            let next = {
                let mut st = out.state.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    if let Some(r) = st.ready[c].take() {
                        // (set before the lock goes: the worker that finishes chunk `c + 1` next wakes this)
                        st.want = c + 1;
                        break Ok(r);
                    }
                    if let Some(p) = st.panicked.take() { break Err(p); }
                    st = out.cv.wait(st).unwrap_or_else(|p| p.into_inner());
                }
            };
            match next {
                Ok(results) => {
                    let (lo, hi) = (c * chunk, ((c + 1) * chunk).min(len));
                    let short = results.len() < hi - lo;
                    for (j, r) in results.into_iter().enumerate() {
                        if commit(lo + j, r).is_break() {
                            completed = false;
                            break 'chunks;
                        }
                    }
                    if short {
                        completed = false;
                        break;
                    }
                }
                Err(p) => {
                    eprintln!("relax: the background type check failed: {p}");
                    completed = false;
                    break;
                }
            }
        }
        drop(guard);
        (completed, batch.cpu_ns.load(Ordering::Acquire))
    }
}

impl Drop for BgPool {
    fn drop(&mut self) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            st.shutdown = true;
            self.shared.work_cv.notify_all();
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

/// A `BgPool` worker: every batch after `gen`, in order, until the pool shuts down.
fn bg_worker(shared: Arc<PoolShared>, mut gen: u64) {
    let _z = crate::zone_alloc::compiler_thread();
    crate::waits::mark_jit_thread();
    crate::jit::ensure_altstack();
    makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
    loop {
        let batch = {
            let mut st = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            while st.gen == gen && !st.shutdown {
                st = shared.work_cv.wait(st).unwrap_or_else(|p| p.into_inner());
            }
            if st.gen == gen { return; }
            gen = st.gen;
            st.batch.clone()
        };
        if let Some(batch) = batch {
            let c0 = relax_session::clock::cpu_ns();
            while !batch.aborted.load(Ordering::Acquire) {
                let lo = batch.next.fetch_add(batch.chunk, Ordering::Relaxed);
                if lo >= batch.len { break; }
                if !(batch.run)(lo, &batch.aborted) { batch.aborted.store(true, Ordering::Release); }
            }
            batch.cpu_ns.fetch_add(relax_session::clock::cpu_ns().saturating_sub(c0), Ordering::Release);
        }
        // (the chunks this batch filled go back, emptied ones released, while it waits)
        crate::zone_alloc::compiler_hand_back();
        let mut st = shared.state.lock().unwrap_or_else(|p| p.into_inner());
        st.remaining -= 1;
        if st.remaining == 0 { shared.idle_cv.notify_all(); }
    }
}

#[derive(Default)]
struct ItemPass {
    pending: HashMap<u32, ItemKeys>,
    /// Headless loading gives crates with fewer skipped files priority.
    next_load: Option<u32>,
    checked: usize,
    stored: usize,
    defs: usize,
    errors: usize,
    cpu_ns: u64,
    all_done_ns: Option<u64>,
}

impl ItemPass {
    fn mark_done(&mut self, start: u64) {
        if self.all_done_ns.is_none() && self.pending.is_empty() {
            self.all_done_ns = Some(jit::wall_ns() - start);
        }
    }

    /// Collect definitions of whole, uncached crates in one front read, and check them in one
    /// batch on the pool's workers, smallest crate first (a small crate's verdict comes early):
    /// each definition's item check, then its well-formedness check (`check_item_def_both`). A
    /// chunk of definitions shares a front read, given back between definitions whenever a writer
    /// waits, so a writer can load a file or apply an edit. The results are taken in definition
    /// order, and a crate's verdict once its last definition's result is. False: the run stops.
    /// And the workers' CPU ns.
    fn check_ready(&mut self, f: &Arc<FrontShared>, scope: &Scope, start: u64, pool: &mut BgPool) -> (bool, u64) {
        if self.pending.is_empty() { return (true, 0); }
        if checker_turn().is_none() { return (false, 0); }
        let _mem = crate::memstat::tag(crate::memstat::Tag::ItemPass);
        let cpu0 = relax_session::clock::cpu_ns();
        let mut ready: Vec<_> = {
            let r = jit::front_read("item check crates");
            let (prog, _) = r.of(f);
            let mut skipped = HashMap::<u32, usize>::new();
            for &m in prog.skipped_files.keys() {
                *skipped.entry(prog.mods[m as usize].krate).or_default() += 1;
            }
            self.next_load = self.pending.keys().filter_map(|&k| Some((*skipped.get(&k)?, k))).min().map(|(_, k)| k);
            let mut defs: HashMap<u32, Vec<DefId>> = self.pending.keys().filter(|k| !skipped.contains_key(*k))
                .map(|&k| (k, Vec::new())).collect();
            if !defs.is_empty() {
                for (i, d) in prog.defs.iter().enumerate() {
                    if let Some(v) = defs.get_mut(&d.krate) { v.push(DefId(i as u32)); }
                }
            }
            defs.into_iter().collect()
        };
        ready.sort_unstable_by_key(|(k, defs): &(u32, Vec<DefId>)| (defs.len(), *k));
        if trace::on() {
            for (k, defs) in &ready { trace::crate_items(f, *k, defs.len()); }
        }
        // per crate (its slot in `ready`): what its committed definitions found, and how many are left
        let mut crates: Vec<CrateItems> = ready.iter().map(|(k, defs)| CrateItems::new(*k, defs.len())).collect();
        let defs: Arc<[(u32, DefId)]> = ready.iter().enumerate()
            .flat_map(|(slot, (_, defs))| defs.iter().map(move |&d| (slot as u32, d))).collect();
        drop(ready);
        // a crate with no definition is done already
        for c in crates.iter_mut().filter(|c| c.left == 0) {
            self.commit_crate(f, scope, start, c);
        }
        // per crate: an item error or checker panic was found (the workers skip its other
        // definitions' well-formedness checks)
        let has_err: Arc<[AtomicBool]> = (0..crates.len()).map(|_| AtomicBool::new(false)).collect();
        let work: ChunkWork<ItemResult> = {
            let (f, defs) = (f.clone(), defs.clone());
            Arc::new(move |lo, hi, aborted, out| {
                let _mem = crate::memstat::tag(crate::memstat::Tag::ItemPass);
                let mut held = None;
                check_chunk(&f, "item check def", "item", lo, hi, aborted, out, |j| defs[j].1, |prog, tcx, j| {
                    let (slot, d) = defs[j];
                    check_item_def_both(prog, tcx, d, &has_err[slot as usize], &mut held)
                })
            })
        };
        let (done, worker_cpu) = pool.run_ordered_chunked(defs.len(), ITEM_CHUNK, work, |i, r| {
            let c = &mut crates[defs[i].0 as usize];
            if let Some((path, message, ice_loc)) = c.add(r) {
                report_checker_panic_with(&path, &message, &ice_loc);
                self.errors += 1;
            }
            if c.left == 0 { self.commit_crate(f, scope, start, c); }
            ControlFlow::Continue(())
        });
        self.cpu_ns += relax_session::clock::cpu_ns() - cpu0 + worker_cpu;
        (done, worker_cpu)
    }

    /// Crate `c`'s every definition is committed: its errors reported, its clean verdict stored.
    fn commit_crate(&mut self, f: &FrontShared, scope: &Scope, start: u64, c: &mut CrateItems) {
        let (mut errors, ice, wf_panics) = c.verdict();
        for (path, message, ice_loc) in wf_panics {
            report_checker_panic_with(&path, &message, &ice_loc);
            self.errors += 1;
        }
        errors.sort_by_cached_key(|e| crate::check::error_position(e));
        errors.dedup();
        let k = c.krate;
        report(&errors, scope.registry_warning(k, "an item"));
        self.errors += errors.len();
        self.defs += c.defs;
        self.checked += 1;
        let keys = self.pending.remove(&k).unwrap();
        if errors.is_empty() && !ice && !stopping() && crate::reload::program_edits() == 0 {
            let r = jit::front_read("dependency item verdict");
            for key in keys.keys(r.of(f).0, k) { crate::borrowck::lazy::push_verdict_key(key, StoredVerdict::Clean); }
        }
        self.mark_done(start);
    }
}

/// One item check's outcome on a definition.
#[derive(Debug, PartialEq)]
enum ItemOutcome {
    Errors(Vec<String>),
    /// the checker failed on it (reported by the coordinator, in definition order); the panic's
    /// position is taken on the worker that caught it
    Panic { path: String, message: String, ice_loc: String },
}

impl ItemOutcome {
    fn clean(&self) -> bool {
        matches!(self, ItemOutcome::Errors(e) if e.is_empty())
    }
}

/// A definition's item checks, as its worker hands them over: its item check's outcome, and its
/// well-formedness check's (None: not run, its crate has an item error or checker panic).
#[derive(Debug)]
struct ItemResult {
    item: ItemOutcome,
    wf: Option<ItemOutcome>,
}

/// A crate's item checks as its definitions' results are committed (in definition order): what
/// the two passes over it found -- its item checks', then (when those found no error and no
/// checker panic) its well-formedness checks'.
struct CrateItems {
    krate: u32,
    defs: usize,
    /// its definitions not committed yet
    left: usize,
    item_errors: Vec<String>,
    item_ice: bool,
    wf_errors: Vec<String>,
    /// the well-formedness checks' panics (path, message, position): reported only when the item
    /// checks found nothing, as that pass ran only then
    wf_panics: Vec<(String, String, String)>,
}

impl CrateItems {
    fn new(krate: u32, defs: usize) -> Self {
        CrateItems { krate, defs, left: defs, item_errors: Vec::new(), item_ice: false, wf_errors: Vec::new(), wf_panics: Vec::new() }
    }

    /// A definition's result. Its item check's panic: reported now (definition order, as the item
    /// pass reported it).
    fn add(&mut self, r: ItemResult) -> Option<(String, String, String)> {
        self.left = self.left.saturating_sub(1);
        let now = match r.item {
            ItemOutcome::Errors(e) => {
                self.item_errors.extend(e);
                None
            }
            ItemOutcome::Panic { path, message, ice_loc } => {
                self.item_ice = true;
                Some((path, message, ice_loc))
            }
        };
        match r.wf {
            None => {}
            Some(ItemOutcome::Errors(e)) => self.wf_errors.extend(e),
            Some(ItemOutcome::Panic { path, message, ice_loc }) => self.wf_panics.push((path, message, ice_loc)),
        }
        now
    }

    /// Once every definition is committed: the crate's errors (unsorted), whether a checker panic
    /// leaves it without a verdict, and the well-formedness panics to report before its errors.
    /// The item checks' findings alone when they found any (the well-formedness pass never ran
    /// then, whichever definitions' workers ran it before the crate's first error was known).
    fn verdict(&mut self) -> (Vec<String>, bool, Vec<(String, String, String)>) {
        if !self.item_errors.is_empty() || self.item_ice {
            self.wf_errors.clear();
            self.wf_panics.clear();
            return (std::mem::take(&mut self.item_errors), self.item_ice, Vec::new());
        }
        let panics = std::mem::take(&mut self.wf_panics);
        (std::mem::take(&mut self.wf_errors), !panics.is_empty(), panics)
    }
}

/// What a definition's check gives `check_chunk`.
enum Step<R> {
    Done(R),
    /// preempted (a front writer waits, urgent work is queued, the owner was busy): checked again
    /// after a pause, the chunk's turn, core and front read given back meanwhile
    Again,
}

/// Checks items `lo..hi` of a batch on a pool worker: `check(prog, tcx, j)` for each in order,
/// its result pushed to `out`. One turn, one performance core (`FastCoreGuard`) and one front read
/// cover a run of them; between two, a stop, an aborted batch or a turn that no longer holds (a
/// UI episode, a waiting front writer, urgent work, the program's compiles) gives all three back,
/// and the chunk goes on at the same item at its next turn. It ends early (fewer results) when
/// the run stops or the batch is aborted. `def_of(j)` and `what`: item `j` for the trace.
#[allow(clippy::too_many_arguments)]
fn check_chunk<R>(
    f: &FrontShared,
    site: &'static str,
    what: &'static str,
    lo: usize,
    hi: usize,
    aborted: &AtomicBool,
    out: &mut Vec<R>,
    def_of: impl Fn(usize) -> DefId,
    mut check: impl FnMut(&Program, &Tcx, usize) -> Step<R>,
) {
    let mut j = lo;
    // the current item's trace entry, from its first try to its result (its retries count)
    let mut traced: Option<trace::Checking> = None;
    let mut long: Vec<trace::Long> = Vec::new();
    while j < hi && !aborted.load(Ordering::Acquire) {
        let Some(turn) = checker_turn() else { break };
        let mut fast = FastCoreGuard::enter();
        let r = jit::front_read(site);
        let (prog, tcx) = r.of(f);
        let (first, mut again) = (j, false);
        while j < hi {
            if j > first {
                if stopping() || aborted.load(Ordering::Acquire) || !turn.holds() { break; }
                fast.recheck();
            }
            if traced.is_none() { traced = Some(trace::Checking::begin(f, def_of(j), what)); }
            match check(prog, tcx, j) {
                Step::Done(res) => {
                    out.push(res);
                    j += 1;
                    long.extend(traced.take().and_then(trace::Checking::finish));
                }
                Step::Again => {
                    again = true;
                    break;
                }
            }
        }
        // (the read first: a waiting writer goes before this thread's next turn)
        drop(r);
        drop(fast);
        drop(turn);
        for l in long.drain(..) { l.say(f); }
        if again && !crate::run_threads::sleep(std::time::Duration::from_millis(5)) { break; }
    }
}

/// RELAX_BG_TRACE=1: where the background check spends its time and memory, on stderr. Each
/// crate whose items it starts (its definition count and the process's resident memory), and by
/// path any definition 2 s after its check began: again at 4, 8, 16 s .. while it runs, and once
/// when it ends. The time is the wall time since the check began (its yields to the program's
/// compiles, and its retries after a preemption, count). A check that never returns is named
/// too: a thread of the trace's own watches it. A trace, never a limit: nothing is stopped or
/// skipped.
mod trace {
    use super::{jit, DefId, FrontShared};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    const LONG: Duration = Duration::from_secs(2);

    pub(super) fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("RELAX_BG_TRACE").is_some_and(|v| !v.is_empty() && v != "0"))
    }

    /// each definition being checked (one per worker): its trace id, which check, since when
    static NOW: relax_session::sync::Mutex<Vec<(u64, DefId, &'static str, Instant)>> = relax_session::sync::Mutex::new(Vec::new());
    /// the next `Checking`'s id
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    /// A run that ends in place leaves no definition being checked (`NOW`; `on`'s flag is the
    /// environment's, read once: process_statics.tsv).
    pub(super) unsafe fn reset_statics() {
        relax_session::reset_static(&NOW, relax_session::sync::Mutex::new(Vec::new()));
        relax_session::reset_static(&NEXT_ID, AtomicU64::new(1));
    }

    fn resident_mb() -> u64 {
        crate::memstat::resident() >> 20
    }

    fn path(f: &FrontShared, d: DefId) -> String {
        let r = jit::front_read("background check trace");
        let (prog, _) = r.of(f);
        if (d.0 as usize) < prog.defs.len() { prog.def_path(d) } else { format!("{d:?} (retired by an edit)") }
    }

    pub(super) fn crate_items(f: &FrontShared, k: u32, defs: usize) {
        let name = {
            let r = jit::front_read("background check trace");
            let (prog, _) = r.of(f);
            prog.syms.str(prog.crates[k as usize].name).to_owned()
        };
        eprintln!("relax bg trace: the items of `{name}`: {defs} definitions, resident {} MB", resident_mb());
    }

    /// One of the trace's current definitions while it lives.
    pub(super) struct Checking<'f>(Option<(&'f FrontShared, u64, DefId, &'static str, Instant)>);

    impl<'f> Checking<'f> {
        pub(super) fn begin(f: &'f FrontShared, d: DefId, what: &'static str) -> Self {
            if !on() { return Checking(None); }
            let t = Instant::now();
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            {
                let _k = crate::zone_alloc::kept();
                NOW.lock().unwrap_or_else(|p| p.into_inner()).push((id, d, what, t));
            }
            Checking(Some((f, id, d, what, t)))
        }
    }

    /// A definition whose check ran `LONG` or more: its line, said once no front read is held
    /// (`say`: its path takes one).
    pub(super) struct Long(DefId, &'static str, Duration);

    impl Long {
        pub(super) fn say(self, f: &FrontShared) {
            let Long(d, what, ran) = self;
            eprintln!("relax bg trace: the {what} check of `{}` ended {:.1} s after it began, resident {} MB", path(f, d), ran.as_secs_f64(), resident_mb());
        }
    }

    impl Checking<'_> {
        /// Its check ended: no more one of the current definitions. Its `Long`, to say once the
        /// chunk's front read is given back.
        pub(super) fn finish(mut self) -> Option<Long> {
            let (_, id, d, what, t) = self.0.take()?;
            NOW.lock().unwrap_or_else(|p| p.into_inner()).retain(|e| e.0 != id);
            let ran = t.elapsed();
            (ran >= LONG).then_some(Long(d, what, ran))
        }
    }

    impl Drop for Checking<'_> {
        fn drop(&mut self) {
            let Some((f, id, d, what, t)) = self.0 else { return };
            NOW.lock().unwrap_or_else(|p| p.into_inner()).retain(|e| e.0 != id);
            let ran = t.elapsed();
            if ran >= LONG {
                Long(d, what, ran).say(f);
            }
        }
    }

    /// Names each definition still being checked at 2 s, 4 s, 8 s ..: one thread, until the
    /// background check ends.
    pub(super) fn watch(f: std::sync::Arc<FrontShared>) {
        let _ = crate::run_threads::spawn("run-typeck-bg-trace", move || {
            // per definition being checked (its trace id): when it is named next
            let mut seen: HashMap<u64, Duration> = HashMap::new();
            while crate::run_threads::sleep(Duration::from_millis(500)) && super::running() {
                let now: Vec<(u64, DefId, &'static str, Instant)> = NOW.lock().unwrap_or_else(|p| p.into_inner()).clone();
                seen.retain(|id, _| now.iter().any(|e| e.0 == *id));
                for (id, d, what, t) in now {
                    let next = seen.entry(id).or_insert(LONG);
                    let ran = t.elapsed();
                    if ran >= *next {
                        eprintln!("relax bg trace: still in the {what} check of `{}`, {:.0} s since it began, resident {} MB", path(&f, d), ran.as_secs_f64(), resident_mb());
                        *next *= 2;
                    }
                }
            }
        });
    }
}

/// One run of item check `check` on `d` (under its chunk's front read). None: it was preempted (a
/// front writer, urgent work, a busy owner) and runs again after a pause.
fn run_item_check(prog: &Program, tcx: &Tcx, d: DefId, check: fn(&Program, &Tcx, DefId) -> crate::check::ItemErrors) -> Option<ItemOutcome> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _p = crate::preempt::Preemptible::on();
        let _y = crate::preempt::Yields::on();
        crate::preempt::point();
        check(prog, tcx, d)
    })) {
        Ok(errors) => Some(ItemOutcome::Errors(errors.messages())),
        Err(p) if crate::preempt::is_preempted(&*p) || p.is::<crate::preempt::OwnerBusy>() => None,
        Err(p) => {
            if let Some(fatal) = p.downcast_ref::<relax_types::infer::diagnostics::FatalError>() {
                return Some(ItemOutcome::Errors(vec![fatal.0.clone()]));
            }
            Some(ItemOutcome::Panic { path: prog.def_path(d), message: jit::payload_text(&*p), ice_loc: jit::take_ice_location() })
        }
    }
}

/// A definition's item checks (on a pool worker, under its chunk's front read): its item check,
/// then its well-formedness check -- not once its crate is known to have an item error or a
/// checker panic (`crate_has_err`, set here). That is a hint only: `CrateItems::verdict` drops
/// the well-formedness results of such a crate whatever ran, as the two passes never ran that
/// check, so what is reported does not depend on the workers' order. `held`: the item check's
/// outcome kept while the well-formedness check waits out a preemption.
fn check_item_def_both(prog: &Program, tcx: &Tcx, d: DefId, crate_has_err: &AtomicBool, held: &mut Option<ItemOutcome>) -> Step<ItemResult> {
    // A live edit can retire a definition between front reads.
    if d.0 as usize >= prog.defs.len() {
        return Step::Done(ItemResult { item: held.take().unwrap_or(ItemOutcome::Errors(Vec::new())), wf: None });
    }
    let item = match held.take() {
        Some(item) => item,
        None => match run_item_check(prog, tcx, d, crate::check::def_item_errors) {
            Some(item) => item,
            None => return Step::Again,
        },
    };
    if !item.clean() {
        crate_has_err.store(true, Ordering::Relaxed);
        return Step::Done(ItemResult { item, wf: None });
    }
    if crate_has_err.load(Ordering::Relaxed) {
        return Step::Done(ItemResult { item, wf: None });
    }
    match run_item_check(prog, tcx, d, crate::check::def_wf_errors) {
        Some(wf) => Step::Done(ItemResult { item, wf: Some(wf) }),
        None => {
            *held = Some(item);
            Step::Again
        }
    }
}

fn run(up: *mut Unit, scope: &Scope) {
    use crate::borrowck::lazy::{push_verdict_key, StoredVerdict};
    while !jit::past_startup() {
        if stopping() { return; }
        if !crate::run_threads::sleep(std::time::Duration::from_millis(50)) { return; }
    }
    makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
    let (t0, w0) = (relax_session::clock::cpu_ns(), jit::wall_ns());
    let f = unsafe { (*up).front.clone() };
    if trace::on() { trace::watch(f.clone()); }
    // the checks' workers (none yet: started by the first batch of more than one item), joined
    // before this check ends however it ends
    let workers = bg_workers();
    BG_WORKERS.store(workers, Ordering::Relaxed);
    let mut pool = BgPool::new(workers);
    // the workers' CPU time (this thread's own is its clock's)
    let mut worker_cpu = 0u64;
    // the crates' skipped files read here, the keys made on the owner (the cache is the owner's)
    let n = { let r = jit::front_read("typeck bg crates"); r.of(&f).0.crates.len() as u32 };
    let skipped_text: Vec<u128> = (0..n).map(crate::check::skipped_text_hash).collect();
    let upn = up as usize;
    let mut items = ItemPass::default();
    let (mut todo, mut keys, mut stored_findings, misses) = crate::owner::call(crate::owner::Class::Publish, || {
        todo_crates(unsafe { &*(upn as *const Unit) }, scope, &skipped_text, &mut items)
    });
    let mut fp_keys = Vec::new();
    let mut audit = audit_dir().map(CheckAudit::new);
    if !misses.is_empty() {
        let inputs = {
            let r = jit::front_read("typeck bg keys");
            let body_crates: Vec<_> = misses.iter().copied().filter(|&k| keys[k as usize].is_some()).collect();
            crate::check::iface_inputs_with_skipped(r.of(&f).0, &misses, &body_crates, &skipped_text)
        };
        // Snapshot which files already have cached digests so `own_items` never digests files
        // synchronously on the owner thread (blocking `main` during startup compiles).
        let mut have_digest: Vec<bool> = crate::owner::call(crate::owner::Class::Publish, || {
            let u = unsafe { &*(upn as *const Unit) };
            let Some(c) = u.cache.as_ref() else { return Vec::new() };
            let cache = unsafe { &*c.get() };
            cache.digest_presence()
        });
        let mut next = 0;
        let mut precomputed: crate::fxhash::HashMap<usize, std::sync::Arc<crate::cache::FileDigest>> = Default::default();
        while next < misses.len() {
            if stopping() || crate::reload::program_edits() != 0 { break; }
            precomputed.clear();
            // Compute missing FileDigests for the next pending item-check crate off the owner.
            let mut batch_end = next;
            let mut want_files: Vec<usize> = Vec::new();
            {
                let r = jit::front_read("typeck bg digests");
                let prog = r.of(&f).0;
                if have_digest.len() < prog.files.len() { have_digest.resize(prog.files.len(), false); }
                while batch_end < misses.len() {
                    let k = misses[batch_end];
                    if items.pending.contains_key(&k) {
                        for (fi, &krate) in prog.file_crate.iter().enumerate() {
                            if krate == k && fi < prog.files.len() && !have_digest[fi] {
                                want_files.push(fi);
                            }
                        }
                    }
                    batch_end += 1;
                    if !want_files.is_empty() || batch_end - next >= 8 { break; }
                }
                if !want_files.is_empty() {
                    let built = crate::cache::file_digests_of(prog, &want_files);
                    for fi in want_files {
                        if let Some(d) = built.get(fi).and_then(|d| d.as_ref()) {
                            precomputed.insert(fi, d.clone());
                            have_digest[fi] = true;
                        }
                    }
                }
            }
            if stopping() || crate::reload::program_edits() != 0 { break; }
            let start = next;
            let limit = batch_end;
            crate::owner::call(crate::owner::Class::Publish, || {
                // An edit can change the cache's interfaces between owner calls.
                if crate::reload::program_edits() != 0 { return; }
                let u = unsafe { &*(upn as *const Unit) };
                let Some(c) = u.cache.as_ref() else { return };
                let cache = unsafe { &mut *c.get() };
                if start == 0 { fp_keys = std::mem::replace(&mut keys, vec![None; todo.len()]); }
                // Yield between crates while preserving the original index into inputs.
                while next < limit && (next == start || !crate::owner::request_waiting()) {
                    let i = next;
                    let k = misses[i];
                    next += 1;
                    if let Some(item) = items.pending.get_mut(&k) {
                        if item.iface_hit_with(cache, u, k, &inputs, i, &precomputed) {
                            if let Some(fp) = item.fp { push_verdict_key(fp, StoredVerdict::Clean); }
                            items.pending.remove(&k);
                            items.stored += 1;
                        }
                    }
                    if fp_keys[k as usize].is_none() { continue; }
                    let key = cache.app_check_key(k, inputs.own[k as usize], inputs.skipped[&k], inputs.deps(i));
                    match key.and_then(|key| cache.borrowck_stored(key)) {
                        Some(verdict @ (StoredVerdict::Clean | StoredVerdict::Failed(_))) => {
                            if let (Some(audit), Some(key), StoredVerdict::Clean) = (&mut audit, key, &verdict) {
                                audit.hit(k, key);
                                keys[k as usize] = Some(key);
                                continue;
                            }
                            todo[k as usize] = false;
                            if let StoredVerdict::Failed(errors) = &verdict { stored_findings.push((k, errors.len())); }
                            if let Some(fp_key) = fp_keys[k as usize] { push_verdict_key(fp_key, verdict); }
                        }
                        _ => keys[k as usize] = key,
                    }
                }
            });
            if next == start { break; }
        }
    }
    *STORED_FINDINGS.lock().unwrap_or_else(|p| p.into_inner()) = stored_findings;
    items.mark_done(w0);
    let (ok, cpu) = items.check_ready(&f, scope, w0, &mut pool);
    worker_cpu += cpu;
    if !ok { return; }
    // the files' progress: the keys of the files loaded so far (more as skipped files load)
    let crate_keys: Vec<(u32, u128)> = keys.iter().enumerate().filter_map(|(k, key)| key.filter(|_| todo[k]).map(|key| (k as u32, key))).collect();
    let mut files = Files::default();
    let refresh = |files: &mut Files| {
        if crate_keys.is_empty() { return; }
        let known: HashSet<u32> = files.keys.keys().copied().collect();
        let ck = &crate_keys;
        let new = crate::owner::call(crate::owner::Class::Publish, || file_keys(unsafe { &*(upn as *const Unit) }, ck, &known));
        files.keys.extend(new.into_iter().map(|(file, key, stored)| (file, (key, stored))));
    };
    refresh(&mut files);
    // what every body check of this run sees (the crates checked here are fixed by now)
    let todo_shared: Arc<[bool]> = todo.clone().into();
    let audit_reads = audit.as_ref().map(|a| a.reads.clone());
    let body_ctx = |files: &Files, collect_named: bool| Arc::new(BodyCtx {
        f: f.clone(),
        todo: todo_shared.clone(),
        stored_files: files.stored(),
        audit_reads: audit_reads.clone(),
        collect_named,
    });
    // owners checked clean, and with errors (a file of one gets no entry)
    let mut clean: HashSet<DefId> = HashSet::new();
    let mut failed_owners: HashSet<DefId> = HashSet::new();
    let mut seen: HashSet<DefId> = HashSet::new();
    // per crate with errors: their text (stored with its verdict); `ice`: a checker panic's crate
    // (a Relax bug: no verdict stored, checked again next run)
    let mut failed: HashMap<u32, Vec<String>> = HashMap::new();
    let mut ice: HashSet<u32> = HashSet::new();
    let mut stored: HashSet<u32> = HashSet::new();
    // what main (a test run: its test fns) reaches, wave by wave: the fns each wave's checked
    // bodies name (named_fns' order) are the next wave
    let mut frontier: Vec<DefId> = if !todo.contains(&true) {
        Vec::new()
    } else if scope.test_subjects.is_empty() {
        scope.main.into_iter().collect()
    } else {
        let r = jit::front_read("typeck bg tests");
        crate::harness::test_fns(r.of(&f).0, &scope.test_subjects)
    };
    frontier.retain(|d| seen.insert(*d));
    // (no file's progress changes during the walk: one context for its every wave)
    let walk_ctx = (!frontier.is_empty()).then(|| body_ctx(&files, true));
    // waves walked, and the owners they held
    let (mut depth, mut walked) = (0usize, 0usize);
    while let (Some(cx), false) = (&walk_ctx, frontier.is_empty()) {
        // the walk's thin tail (a few owners a wave, past its first waves; or past wave 8 once it
        // has checked 2048) goes to the flat batch below, whose every worker has work: a wave of 3
        // holds the other workers up behind its slowest body. Its owners are not seen yet there.
        if (depth > 2 && frontier.len() <= WALK_TAIL_WAVE) || (depth >= WALK_MAX_WAVES && walked >= WALK_MAX_OWNERS) {
            for d in frontier.drain(..) { seen.remove(&d); }
            break;
        }
        let wave: Arc<[DefId]> = std::mem::take(&mut frontier).into();
        depth += 1;
        walked += wave.len();
        let work = {
            let wave = wave.clone();
            body_work(cx.clone(), move |j| wave[j])
        };
        let mut next: Vec<DefId> = Vec::new();
        let (done, cpu) = pool.run_ordered_chunked(wave.len(), BODY_CHUNK, work, |i, out| {
            let d = wave[i];
            match out {
                BodyOutcome::Done { named, audit: digest } => {
                    clean.insert(d);
                    record_digest(audit.as_mut(), d, digest);
                    next.extend(named.into_iter().filter(|callee| seen.insert(*callee)));
                }
                BodyOutcome::Errors { krate, errors, audit: digest } => {
                    failed_owners.insert(d);
                    record_digest(audit.as_mut(), d, digest);
                    report(&errors, scope.registry_warning(krate, "a body"));
                    failed.entry(krate).or_default().extend(errors);
                }
                BodyOutcome::Ice { krate, path, message, ice_loc } => {
                    failed_owners.insert(d);
                    ice.insert(krate);
                    let e = report_checker_panic_with(&path, &message, &ice_loc);
                    if let Some(audit) = audit.as_mut() { audit.incomplete(krate, e); }
                }
                BodyOutcome::Later { .. } => { seen.remove(&d); }
            }
            ControlFlow::Continue(())
        });
        worker_cpu += cpu;
        if !done { return; }
        frontier = next;
    }
    // every other owner, smallest crate first (a short run completes whole crates); the files the
    // lazy selection skipped are loaded meanwhile (by the completion thread, or here when no
    // present will come): their owners are checked as they appear
    let todo_list: Vec<u32> = (0..todo.len() as u32).filter(|&k| todo[k as usize]).collect();
    // crates given up on: they wait on files no load brings (no verdict stored)
    let mut given_up: HashSet<u32> = HashSet::new();
    // a file's progress goes to the cache with the borrow checker's verdicts (not once a live
    // edit's versions are in the tables: the bodies checked were not all the boot's)
    let store_file = |key: u128| {
        if crate::reload::program_edits() == 0 {
            push_verdict_key(key, StoredVerdict::Clean);
            STATS[5].fetch_add(1, Ordering::Relaxed);
        }
    };
    let verdict_keys = CrateKeys { fp_keys: &fp_keys, keys: &keys };
    while !todo_list.is_empty() {
        let (ok, cpu) = items.check_ready(&f, scope, w0, &mut pool);
        worker_cpu += cpu;
        if !ok { return; }
        refresh(&mut files);
        let (owners, skipped) = {
            let r = jit::front_read("typeck bg owners");
            let (prog, _) = r.of(&f);
            let all: Vec<Vec<DefId>> = body_owners_grouped(prog, &todo, &todo_list);
            let at = |d: &DefId| if clean.contains(d) { Owner::Clean } else if failed_owners.contains(d) { Owner::Failed } else { Owner::Left };
            for key in files.pass(all.iter().flatten().map(|d| (prog.def(*d).file, at(d)))) {
                store_file(key);
            }
            let mut per_crate: Vec<Vec<(DefId, u32, u32)>> = all.into_iter()
                .map(|o| o.into_iter().filter(|d| !seen.contains(d)).map(|d| (d, prog.def(d).file, prog.def(d).krate)).collect()).collect();
            per_crate.sort_by_key(|o| o.len());
            let owners: Vec<(DefId, u32, u32)> = per_crate.into_iter().flatten().collect();
            // the skipped files of the crates checked here (another crate's do not hold this check up)
            let skipped: HashSet<u32> = prog.skipped_files.keys().map(|&m| prog.mods[m as usize].krate).filter(|&k| todo.get(k as usize).copied().unwrap_or(false)).collect();
            (owners, skipped)
        };
        // an earlier run checked every owner of its file clean (the file's progress entry): not
        // checked again, and no worker's turn
        let mut batch: Vec<(DefId, u32, u32)> = Vec::with_capacity(owners.len());
        for (d, file, k) in owners {
            if audit.is_none() && !files.todo(file) {
                seen.insert(d);
                clean.insert(d);
                STATS[6].fetch_add(1, Ordering::Relaxed);
                continue;
            }
            batch.push((d, file, k));
        }
        // per crate: its owners in this batch not committed yet (at 0 its verdict is stored at
        // once, before the batch's bigger crates are done)
        let mut crate_left: HashMap<u32, usize> = HashMap::new();
        for &(_, _, k) in &batch { *crate_left.entry(k).or_default() += 1; }
        let mut pending: HashSet<u32> = HashSet::new();
        let batch: Arc<[(DefId, u32, u32)]> = batch.into();
        let work = {
            let batch = batch.clone();
            body_work(body_ctx(&files, false), move |j| batch[j].0)
        };
        let (done, cpu) = pool.run_ordered_chunked(batch.len(), BODY_CHUNK, work, |i, out| {
            let (d, file, k) = batch[i];
            seen.insert(d);
            match out {
                BodyOutcome::Done { audit: digest, .. } => {
                    clean.insert(d);
                    record_digest(audit.as_mut(), d, digest);
                    if let Some(key) = files.checked(file, true) { store_file(key); }
                }
                BodyOutcome::Errors { krate, errors, audit: digest } => {
                    failed_owners.insert(d);
                    record_digest(audit.as_mut(), d, digest);
                    report(&errors, scope.registry_warning(krate, "a body"));
                    failed.entry(krate).or_default().extend(errors);
                    files.checked(file, false);
                }
                BodyOutcome::Ice { krate, path, message, ice_loc } => {
                    failed_owners.insert(d);
                    ice.insert(krate);
                    let e = report_checker_panic_with(&path, &message, &ice_loc);
                    if let Some(audit) = audit.as_mut() { audit.incomplete(krate, e); }
                    files.checked(file, false);
                }
                BodyOutcome::Later { krate } => {
                    seen.remove(&d);
                    pending.insert(krate);
                }
            }
            if let Some(left) = crate_left.get_mut(&k) {
                *left -= 1;
                if *left == 0 {
                    let blocked = ice.contains(&k) || given_up.contains(&k) || skipped.contains(&k) || pending.contains(&k);
                    try_store_crate_verdict(k, blocked, &f, &failed, &mut stored, audit.as_mut(), &verdict_keys);
                }
            }
            ControlFlow::Continue(())
        });
        worker_cpu += cpu;
        if !done { return; }
        // a crate whose every body is loaded and checked clean: its verdict goes to the cache with
        // the borrow checker's (the run's next cache write); a crate with no owner in this batch
        // here (the others stored theirs as their last owner was committed)
        for &k in &todo_list {
            let blocked = ice.contains(&k) || given_up.contains(&k) || skipped.contains(&k) || pending.contains(&k);
            try_store_crate_verdict(k, blocked, &f, &failed, &mut stored, audit.as_mut(), &verdict_keys);
        }
        if skipped.is_empty() && pending.is_empty() { break; }
        if no_present_coming() {
            // load what the check waits on, one crate at a time, behind the program's compiles: a
            // crate's own skipped files, then (a body that names an item of a skipped file of
            // another crate) the skipped files of the crates it depends on
            let next = {
                let r = jit::front_read("typeck bg load");
                let (prog, _) = r.of(&f);
                let all: HashSet<u32> = prog.skipped_files.keys().map(|&m| prog.mods[m as usize].krate).collect();
                items.next_load.or_else(|| skipped.iter().copied().min()).or_else(|| {
                    let mut wanted: Vec<u32> = pending.iter().flat_map(|&k| crate::check::dependency_closure(prog, k)).filter(|k| all.contains(k)).collect();
                    wanted.sort_unstable();
                    wanted.first().copied()
                })
            };
            match next {
                Some(k) => {
                    let Some(_turn) = checker_turn() else { return };
                    unsafe { jit::load_skipped_of(up, &[k]) };
                }
                // no file left to load for them: they wait on nothing that will come
                None => {
                    given_up.extend(pending.iter().copied());
                    break;
                }
            }
            continue;
        }
        // files remain skipped: wait for the completion thread to load more
        loop {
            if stopping() { return; }
            if !crate::run_threads::sleep(std::time::Duration::from_millis(200)) { return; }
            let r = jit::front_read("typeck bg skipped");
            let (prog, _) = r.of(&f);
            let mut now: HashSet<u32> = prog.skipped_files.keys().map(|&m| prog.mods[m as usize].krate).collect();
            if items.pending.keys().any(|k| !now.contains(k)) { break; }
            now.retain(|&k| todo.get(k as usize).copied().unwrap_or(false));
            if now != skipped || no_present_coming() { break; }
        }
    }
    if let Some(audit) = &mut audit {
        // An ICE, an unresolved load or an edit leaves the crate without a verdict. Keep the
        // previous snapshot and account for the incomplete check in the replay's summary.
        let remaining: Vec<_> = {
            let r = jit::front_read("typeck bg audit end");
            let (prog, _) = r.of(&f);
            audit.collect_reads(prog);
            todo_list.iter().copied().filter(|k| !stored.contains(k))
                .map(|k| (k, prog.syms.str(prog.crates[k as usize].name).to_owned())).collect()
        };
        for (k, name) in remaining {
            if !ice.contains(&k) {
                let why = if given_up.contains(&k) { "a body still needs a skipped file" } else { "the program was edited" };
                audit.incomplete(k, format!("check incomplete: {why}"));
            }
            audit.verdict(k, &name, std::iter::empty(), failed.get(&k).into_iter().flatten().map(String::as_str));
        }
    }
    while !items.pending.is_empty() {
        let (ok, cpu) = items.check_ready(&f, scope, w0, &mut pool);
        worker_cpu += cpu;
        if !ok { return; }
        if let Some(k) = items.next_load {
            if no_present_coming() {
                let Some(_turn) = checker_turn() else { return };
                unsafe { jit::load_skipped_of(up, &[k]) };
            } else if !crate::run_threads::sleep(std::time::Duration::from_millis(200)) {
                return;
            }
        }
    }
    // the workers end (their arena chunks handed back) before the line and RUNNING's end
    drop(pool);
    finish(t0, w0, worker_cpu, audit.as_ref(), &items)
}

/// The body owners of crates `todo_list` (`todo[k]` set), one list per crate in `todo_list`'s
/// order, each in definition order: `todo_list.iter().map(|&k| check::body_owners(prog, &[k]))`
/// in one walk of the definitions (O(D + owners); a walk per crate was O(K x D)).
fn body_owners_grouped(prog: &Program, todo: &[bool], todo_list: &[u32]) -> Vec<Vec<DefId>> {
    let mut pos_of_crate = vec![usize::MAX; prog.crates.len().max(todo.len())];
    for (i, &k) in todo_list.iter().enumerate() {
        if todo.get(k as usize).copied().unwrap_or(false) {
            pos_of_crate[k as usize] = i;
        }
    }
    let mut out: Vec<Vec<DefId>> = vec![Vec::new(); todo_list.len()];
    for i in 0..prog.defs.len() {
        let Some(&p) = pos_of_crate.get(prog.defs[i].krate as usize) else { continue };
        if p == usize::MAX {
            continue;
        }
        if let Some(b) = crate::borrowck::body::CheckedBody::item(prog, DefId(i as u32)) {
            out[p].push(b.owner);
        }
    }
    out
}

/// A crate's verdict keys (the fingerprint key, and the key the check was made under).
struct CrateKeys<'a> {
    fp_keys: &'a [Option<u128>],
    keys: &'a [Option<u128>],
}

/// Crate `k`'s verdict, once its every body is loaded and checked (`blocked`: a checker panic, a
/// body that waits on a skipped file, or skipped files of its own): it goes to the cache with
/// the borrow checker's (the run's next cache write). Not once a live edit's versions are in the
/// tables (a refused or undone one's too): the bodies checked were not all the boot's, which the
/// keys name. A crate with errors stores them (a Failed verdict: a warm run checks it no more
/// and says nothing early; a call of the body reports it, jit.rs install_error).
fn try_store_crate_verdict(k: u32, blocked: bool, f: &FrontShared, failed: &HashMap<u32, Vec<String>>, stored: &mut HashSet<u32>, audit: Option<&mut CheckAudit>, keys: &CrateKeys) {
    use crate::borrowck::lazy::push_verdict_key;
    if blocked || crate::reload::program_edits() != 0 || !stored.insert(k) { return; }
    let verdict = match failed.get(&k) {
        Some(errors) => StoredVerdict::Failed(errors.clone()),
        None => StoredVerdict::Clean,
    };
    if let Some(audit) = audit {
        let name = {
            let r = jit::front_read("typeck bg audit");
            let (prog, _) = r.of(f);
            audit.collect_reads(prog);
            prog.syms.str(prog.crates[k as usize].name).to_owned()
        };
        let crate_keys = keys.fp_keys.get(k as usize).copied().flatten().into_iter().chain(keys.keys[k as usize]);
        let errors = failed.get(&k).into_iter().flatten().map(String::as_str);
        if !audit.verdict(k, &name, crate_keys, errors) && matches!(verdict, StoredVerdict::Clean) { return; }
    }
    if let Some(&Some(fp_key)) = keys.fp_keys.get(k as usize) { push_verdict_key(fp_key, verdict.clone()); }
    if let Some(key) = keys.keys[k as usize] { push_verdict_key(key, verdict); }
    STATS[2].fetch_add(1, Ordering::Relaxed);
}

/// A body's audit digest made on its worker, recorded in definition order (RELAX_CHECK_AUDIT).
fn record_digest(audit: Option<&mut CheckAudit>, d: DefId, digest: Option<(u32, Result<(String, u128), String>)>) {
    if let (Some(audit), Some((krate, result))) = (audit, digest) {
        audit.record_digest(krate, d, result);
    }
}

/// The crates a warm run skipped for their stored Failed verdicts, with their error counts
/// (`--verbose`'s done line).
static STORED_FINDINGS: relax_session::sync::Mutex<Vec<(u32, usize)>> = relax_session::sync::Mutex::new(Vec::new());

fn finish(t0: u64, w0: u64, worker_cpu: u64, audit: Option<&CheckAudit>, items: &ItemPass) {
    if let Some(audit) = audit { audit.summary(" (background)"); }
    STATS[3].store(relax_session::clock::cpu_ns() - t0 + worker_cpu, Ordering::Relaxed);
    STATS[4].store((jit::wall_ns() - w0).max(1), Ordering::Relaxed);
    if crate::run::VERBOSE.load(Ordering::Relaxed) {
        let findings = STORED_FINDINGS.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let stored = if findings.is_empty() { String::new() } else {
            format!(", stored findings of {} crate{} ({} errors) not checked again", findings.len(), if findings.len() == 1 { "" } else { "s" }, findings.iter().map(|f| f.1).sum::<usize>())
        };
        let (files, skipped) = (STATS[5].load(Ordering::Relaxed), STATS[6].load(Ordering::Relaxed));
        let files = if files == 0 && skipped == 0 { String::new() } else {
            format!(", {} files' progress stored, {} owners not checked for their files' stored progress", files, skipped)
        };
        let item_stats = if items.checked == 0 && items.stored == 0 { String::new() } else {
            format!("; dependency item checks: {} crates checked ({} stored), {} defs, {} error{}, cpu {:.0} ms; done at {:.1} s",
                items.checked, items.stored, items.defs, items.errors, if items.errors == 1 { "" } else { "s" }, items.cpu_ns as f64 / 1e6,
                items.all_done_ns.unwrap_or_default() as f64 / 1e9)
        };
        eprintln!("relax: background type check done: {} body owners checked, {} with errors, {} crates' verdicts stored{}{}, cpu {:.0} ms over {:.1} s{}",
            STATS[0].load(Ordering::Relaxed), STATS[1].load(Ordering::Relaxed), STATS[2].load(Ordering::Relaxed), stored, files,
            STATS[3].load(Ordering::Relaxed) as f64 / 1e6, STATS[4].load(Ordering::Relaxed) as f64 / 1e9, item_stats);
    }
}

/// What every body check of one batch reads besides its owner (moved to its workers).
struct BodyCtx {
    f: Arc<FrontShared>,
    /// per crate: checked here
    todo: Arc<[bool]>,
    /// files whose progress entry is stored (Files::stored): their owners are not checked again
    stored_files: HashSet<u32>,
    /// RELAX_CHECK_AUDIT: the reads each body's check makes, and its digest
    audit_reads: Option<Arc<AuditReads>>,
    /// the reachability walk: the fns each clean body names
    collect_named: bool,
}

/// A body owner's check, as its worker hands it over. Each carries what its crate's verdict and
/// the audit need; the body itself stays on the worker.
enum BodyOutcome {
    /// clean (or no body owner, or one of a file whose progress is stored, or of a crate not
    /// checked here): the fns its body names (the walk only), its audit digest
    Done { named: Vec<DefId>, audit: Option<(u32, Result<(String, u128), String>)> },
    /// it has errors
    Errors { krate: u32, errors: Vec<String>, audit: Option<(u32, Result<(String, u128), String>)> },
    /// the checker failed on it: a makepad run bug, reported like a build's internal error, and
    /// the crate's verdict is not stored
    Ice { krate: u32, path: String, message: String, ice_loc: String },
    /// it waits on a file the lazy selection skipped: checked again once that is loaded
    Later { krate: u32 },
}

/// The body checks of a batch whose item `j` is owner `def_of(j)`, a chunk at a time
/// (`check_chunk`).
fn body_work(cx: Arc<BodyCtx>, def_of: impl Fn(usize) -> DefId + Send + Sync + 'static) -> ChunkWork<BodyOutcome> {
    Arc::new(move |lo, hi, aborted, out| {
        check_chunk(&cx.f, "typeck bg", "body", lo, hi, aborted, out, &def_of, |prog, tcx, j| check_body_in(&cx, prog, tcx, def_of(j)))
    })
}

/// Type-checks body owner `d` of a crate this check covers (on a pool worker, under its chunk's
/// front read); a body of any other crate is only read when a build checked it already (the walk
/// goes on through it). Its errors are reported by the coordinator, in order.
fn check_body_in(cx: &BodyCtx, prog: &Program, tcx: &Tcx, d: DefId) -> Step<BodyOutcome> {
    if d.0 as usize >= prog.defs.len() || crate::borrowck::body::CheckedBody::item(prog, d).is_none() {
        return Step::Done(BodyOutcome::Done { named: Vec::new(), audit: None });
    }
    let krate = prog.def(d).krate;
    if !cx.todo.get(krate as usize).copied().unwrap_or(false) {
        let named = if cx.collect_named {
            tcx.typeck_peek(prog, d).filter(|b| b.errors.is_empty()).map(|b| named_fns(prog, &b)).unwrap_or_default()
        } else { Vec::new() };
        return Step::Done(BodyOutcome::Done { named, audit: None });
    }
    // an earlier run checked every owner of its file clean (the file's progress entry)
    if cx.audit_reads.is_none() && cx.stored_files.contains(&prog.def(d).file) {
        STATS[6].fetch_add(1, Ordering::Relaxed);
        return Step::Done(BodyOutcome::Done { named: Vec::new(), audit: None });
    }
    let body = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _reads = cx.audit_reads.as_deref().map(|reads| ReadBarrier::begin(prog, d, reads));
        let _p = crate::preempt::Preemptible::on();
        let _y = crate::preempt::Yields::on();
        crate::preempt::point();
        tcx.typeck_unstored(prog, d)
    }));
    let body = match body {
        Ok(b) => b,
        // a front writer waits (a load, a patch), urgent work is queued, or the owner was busy
        // with an earlier request: checked again after it
        Err(p) if crate::preempt::is_preempted(&*p) || p.is::<crate::preempt::OwnerBusy>() => return Step::Again,
        Err(p) if p.is::<crate::preempt::NeedsLoad>() && !prog.skipped_files.is_empty() => return Step::Done(BodyOutcome::Later { krate }),
        Err(p) => {
            let path = prog.def_path(d);
            STATS[1].fetch_add(1, Ordering::Relaxed);
            return Step::Done(BodyOutcome::Ice { krate, path, message: jit::payload_text(&*p), ice_loc: jit::take_ice_location() });
        }
    };
    STATS[0].fetch_add(1, Ordering::Relaxed);
    // a name in a file the lazy selection skipped: checked again once it is loaded
    if !body.errors.is_empty() && !body.deferred_misses.is_empty() && !prog.skipped_files.is_empty() { return Step::Done(BodyOutcome::Later { krate }); }
    let audit = cx.audit_reads.is_some().then(|| (krate, crate::check::digest_body(prog, tcx, d, &body)));
    if body.errors.is_empty() {
        let named = if cx.collect_named { named_fns(prog, &body) } else { Vec::new() };
        return Step::Done(BodyOutcome::Done { named, audit });
    }
    STATS[1].fetch_add(1, Ordering::Relaxed);
    Step::Done(BodyOutcome::Errors { krate, errors: body.errors.to_vec(), audit })
}

pub(crate) fn report_checker_panic(path: &str, message: &str) -> String {
    report_checker_panic_with(path, message, &jit::take_ice_location())
}

/// `report_checker_panic` with the panic's position taken on the thread that caught it.
fn report_checker_panic_with(path: &str, message: &str, ice_loc: &str) -> String {
    crate::hot_failure::checker_panic(path, message);
    let e = format!("internal compiler error while checking {path}: {message} -- Relax bug, report it{ice_loc}");
    report(std::slice::from_ref(&e), None);
    e
}

/// Body and item errors: compile errors of code that has not run (it may never run), each once in the
/// process (a call of the body may have reported it already, run.rs first_report). A registry
/// crate's (`registry`: its `` `name` version ``) are a Relax gap: cargo builds that crate, so the
/// run says so and they are warnings, never an error the run's exit counts.
fn report(errors: &[String], registry: Option<(&str, &str)>) {
    let new: Vec<&String> = errors.iter().filter(|e| crate::run::first_report(0, e)).collect();
    if new.is_empty() { return; }
    if let Some((label, subject)) = registry {
        eprintln!("relax: {label}: {subject} Relax cannot compile (if cargo builds it, a Relax gap: report it)");
    }
    for e in new {
        if crate::run_state::observed() {
            let mut d = crate::diag::from_legacy(e, "typeck");
            if registry.is_some() { d.severity = crate::diag::Severity::Warning; }
            crate::run_state::diagnostic(crate::run::app_domain(), d);
        }
        crate::run::report(if registry.is_some() { "warning" } else { "error" }, e);
        eprintln!("{}", e);
    }
}

/// The fns a checked body names: its paths, then its method calls, then its operators.
fn named_fns(prog: &Program, b: &Body) -> Vec<DefId> {
    let mut out: Vec<DefId> = b.res.values().filter_map(|r| match r {
        Res::Def(d) if matches!(prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) => Some(*d),
        _ => None,
    }).collect();
    out.extend(b.methods.values().chain(b.binops.values()).map(|m| m.def));
    out
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&STATS, [const { AtomicU64::new(0) }; 7]);
    reset(&RUNNING, AtomicBool::new(false));
    reset(&COSCHED, AtomicU8::new(0));
    reset(&BG_WORKERS, AtomicUsize::new(0));
    reset(&BG_RUNNING_TOKENS, AtomicI32::new(0));
    reset(&BG_FAST_TOKENS, AtomicI32::new(0));
    reset(&STORED_FINDINGS, relax_session::sync::Mutex::new(Vec::new()));
    trace::reset_statics();
}

#[cfg(test)]
mod tests {
    use super::{admit_with, bg_fast_cap_with, body_owners_grouped, check_item_def_both, give_token, take_token, worker_count, Admit, BgPool, ChunkWork, CrateItems, FastCoreGuard, Files, Gates, ItemOutcome, ItemResult, Owner, Step, BG_FAST_TOKENS};
    use crate::program::DefId;
    use std::ops::ControlFlow;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn worker_count_respects_env_budget_and_ram() {
        assert_eq!(worker_count(Some(1), 15, 64 << 30), 1, "RELAX_JOBS=1: the check's own thread");
        assert_eq!(worker_count(Some(4), 15, 64 << 30), 4, "RELAX_JOBS=4");
        assert_eq!(worker_count(Some(99), 15, 64 << 30), 15, "the background budget still applies");
        assert_eq!(worker_count(Some(0), 15, 64 << 30), 15, "RELAX_JOBS=0 is no setting");
        assert_eq!(worker_count(None, 15, 64 << 30), 15, "the background budget");
        assert_eq!(worker_count(None, 11, 16 << 30), 8, "16 GiB of RAM");
        assert_eq!(worker_count(None, 7, 8 << 30), 4, "8 GiB of RAM");
        assert_eq!(worker_count(None, 0, 32 << 30), 1, "no background budget: one");
        assert_eq!(worker_count(None, 48, 96 << 30), 48, "a wide grant with room to use it");
        assert_eq!(worker_count(Some(32), 48, 40 << 30), 20, "available RAM limits an explicit request");
        assert_eq!(worker_count(None, 48, 0), 1, "the coordinator can still make progress");
    }

    /// The check takes its turn only while none of the program's work waits (`RELAX_BG_COSCHED=0`:
    /// as it always did). Co-scheduled, after the first present only, it checks beside the
    /// program's compiles on the cores they and COSCHED_RESERVE leave, a token per definition; a UI
    /// episode, a waiting front writer or urgent work stops every worker, whatever cores are free.
    #[test]
    fn typeck_bg_cosched_yields_on_ui_writer_and_urgent() {
        let quiet = Gates { tier1_ready: true, ui_episode: false, writer_waiting: false, urgent: false, app_check: false, cosched: false, first_present: true, workers: 8, active: 0 };
        // without co-scheduling: the whole rule
        assert_eq!(admit_with(quiet), Admit::All, "nothing in the way");
        assert_eq!(admit_with(Gates { tier1_ready: false, ..quiet }), Admit::Wait, "demand compiles run");
        assert_eq!(admit_with(Gates { ui_episode: true, ..quiet }), Admit::Wait, "a UI JIT episode");
        assert_eq!(admit_with(Gates { writer_waiting: true, ..quiet }), Admit::Wait, "a front writer waits");
        assert_eq!(admit_with(Gates { urgent: true, ..quiet }), Admit::Wait, "urgent work is queued");
        assert_eq!(admit_with(Gates { app_check: true, ..quiet }), Admit::Wait, "the app check runs");
        // co-scheduled
        let busy = Gates { tier1_ready: false, cosched: true, active: 3, ..quiet };
        assert_eq!(admit_with(Gates { cosched: true, ..quiet }), Admit::All, "quiet: every worker, as before");
        assert_eq!(admit_with(busy), Admit::Spare(3), "beside 3 compile jobs and the 2 reserved cores: 3 of 8 workers");
        assert_eq!(admit_with(Gates { tier1_ready: true, app_check: true, ..busy }), Admit::Spare(3), "beside the app check too");
        assert_eq!(admit_with(Gates { first_present: false, ..busy }), Admit::Wait, "before the first present: none (the first frame's compiles)");
        assert_eq!(admit_with(Gates { active: 6, ..busy }), Admit::Wait, "no core spare: none");
        assert_eq!(admit_with(Gates { workers: 2, active: 0, ..busy }), Admit::Wait, "a small machine's reserve: none");
        for hard in [Gates { ui_episode: true, ..busy }, Gates { writer_waiting: true, ..busy }, Gates { urgent: true, ..busy }] {
            assert_eq!(admit_with(Gates { active: 0, workers: 16, ..hard }), Admit::Wait, "a hard gate stops every worker: {hard:?}");
        }
        // the tokens: at most `spare` at once, one back at each definition's end
        let tokens = AtomicI32::new(0);
        assert!(take_token(&tokens, 2) && take_token(&tokens, 2), "two spare cores: two workers");
        assert!(!take_token(&tokens, 2), "a third waits");
        assert!(!take_token(&tokens, 1), "and fewer spare cores take none");
        give_token(&tokens);
        assert!(take_token(&tokens, 2), "a definition's end lets the next one in");
        give_token(&tokens);
        give_token(&tokens);
        give_token(&tokens);
        assert_eq!(tokens.load(Ordering::Relaxed), 0, "never below none");
    }

    /// One walk of the definitions gives what a walk per crate gave (crate_list's order, each in
    /// definition order), crates not in the list left out.
    #[test]
    fn typeck_bg_body_owners_grouped_matches_per_crate_body_owners() {
        let session = Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&session);
        let sources = [
            ("grouped_a", "#![no_std] pub fn a() {} pub struct S; impl S { pub fn m(&self) -> u32 { 1 } } pub const C: u32 = 1 + 2;"),
            ("grouped_b", "#![no_std] pub fn b() -> u32 { let f = || 1u32; f() } pub static T: u8 = 3;"),
            ("grouped_c", "#![no_std] pub fn c() {} pub fn d() { c() }"),
        ];
        let mut crates = Vec::new();
        for (tag, src) in sources {
            let path = std::env::temp_dir().join(format!("relax-{tag}-{}.rs", std::process::id()));
            std::fs::write(&path, src).unwrap();
            crates.push(prog.load_crate(tag, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap());
            std::fs::remove_file(&path).unwrap();
        }
        let n = prog.crates.len();
        for wanted in [vec![crates[0], crates[2]], crates.clone(), vec![crates[1]]] {
            let mut todo = vec![false; n];
            for &k in &wanted { todo[k as usize] = true; }
            let todo_list: Vec<u32> = (0..todo.len() as u32).filter(|&k| todo[k as usize]).collect();
            let legacy: Vec<Vec<DefId>> = todo_list.iter().map(|&k| crate::check::body_owners(&prog, &[k])).collect();
            assert!(legacy.iter().all(|o| !o.is_empty()), "each crate has body owners: {legacy:?}");
            assert_eq!(body_owners_grouped(&prog, &todo, &todo_list), legacy, "crates {todo_list:?}");
        }
    }

    /// Each item of `0..len` on its own, a chunk's results pushed in order.
    fn per_item<R: Send + 'static>(f: impl Fn(usize) -> R + Send + Sync + 'static) -> ChunkWork<R> {
        Arc::new(move |lo, hi, _aborted, out| out.extend((lo..hi).map(&f)))
    }

    /// A worker on a performance core leaves one of them free and one per running JIT job, and
    /// takes none while a real-time thread is live, the UI is in a JIT episode or urgent work waits;
    /// the guard holds one token until it drops (its thread's class is the budget crate's
    /// `set_thread_work`, an op the JIT routes to the host's copy).
    #[test]
    fn bg_fast_cap_reserves_for_active_jit_and_yields_on_ui_and_rt() {
        assert_eq!(bg_fast_cap_with(8, 0, false, false, false), 7, "one performance core of headroom");
        assert_eq!(bg_fast_cap_with(8, 3, false, false, false), 4, "and one per running JIT job");
        assert_eq!(bg_fast_cap_with(8, 7, false, false, false), 0, "the JIT's jobs fill the room");
        assert_eq!(bg_fast_cap_with(8, usize::MAX, false, false, false), 0, "never below none");
        assert_eq!(bg_fast_cap_with(0, 0, false, false, false), 0, "one kind of core: none");
        for (rt, ui, urgent) in [(true, false, false), (false, true, false), (false, false, true)] {
            assert_eq!(bg_fast_cap_with(16, 0, rt, ui, urgent), 0, "real-time {rt}, UI episode {ui}, urgent {urgent}: none");
        }
        let first = FastCoreGuard::enter_with(1);
        assert!(first.0, "a free performance core is taken");
        let second = FastCoreGuard::enter_with(1);
        assert!(!second.0, "the cap is taken: the next chunk runs at the plain class");
        drop(second);
        assert_eq!(BG_FAST_TOKENS.load(Ordering::Relaxed), 1, "a guard without a core gives none back");
        drop(first);
        assert_eq!(BG_FAST_TOKENS.load(Ordering::Relaxed), 0, "the chunk's end gives its core back");
        assert!(!FastCoreGuard::enter_with(0).0, "no room: no core");
    }

    /// Chunks run on several workers at once, one claim each, and their items are committed in
    /// input order whatever order the chunks finish in (the first finishes last); a small batch
    /// takes smaller chunks so every worker has a share; a chunk that ends early (the run stops in
    /// it) ends the batch after its last result; the same workers run the next batch whole.
    #[test]
    fn bg_pool_chunked_commits_in_exact_input_order_and_handles_abort() {
        let mut pool = BgPool::new(4);
        let (active, most, claims) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let work: ChunkWork<usize> = {
            let (active, most, claims) = (active.clone(), most.clone(), claims.clone());
            Arc::new(move |lo, hi, _aborted, out| {
                claims.fetch_add(1, Ordering::SeqCst);
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(if lo == 0 { 30 } else { 2 }));
                active.fetch_sub(1, Ordering::SeqCst);
                out.extend((lo..hi).map(|i| i * 10));
            })
        };
        let mut order = Vec::new();
        let (done, _) = pool.run_ordered_chunked(200, 8, work, |i, r| {
            assert_eq!(r, i * 10, "item {i}'s own result");
            order.push(i);
            ControlFlow::Continue(())
        });
        assert!(done, "every item committed");
        assert_eq!(order, (0..200).collect::<Vec<_>>(), "committed in input order");
        assert_eq!(claims.load(Ordering::SeqCst), 25, "one claim per chunk of 8");
        assert!(most.load(Ordering::SeqCst) >= 2, "chunks ran on several workers at once");
        // a small batch: chunks of one, on several workers
        let (active, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let small = {
            let (active, most) = (active.clone(), most.clone());
            per_item(move |i| {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(10));
                active.fetch_sub(1, Ordering::SeqCst);
                i
            })
        };
        let mut order = Vec::new();
        let (done, _) = pool.run_ordered_chunked(6, 64, small, |i, _| {
            order.push(i);
            ControlFlow::Continue(())
        });
        assert!(done && order == (0..6).collect::<Vec<_>>(), "a small batch, whole and in order");
        assert!(most.load(Ordering::SeqCst) >= 2, "a batch smaller than a chunk still runs on several workers");
        // the run stops at item 77, inside a chunk: its earlier items are committed, no later one
        let stops: ChunkWork<usize> = Arc::new(|lo, hi, _aborted, out| out.extend((lo..hi).take_while(|&i| i < 77)));
        let mut committed = Vec::new();
        let (done, _) = pool.run_ordered_chunked(200, 8, stops, |i, r| {
            assert_eq!(r, i);
            committed.push(i);
            ControlFlow::Continue(())
        });
        assert!(!done, "a batch whose chunk ended early is not complete");
        assert_eq!(committed, (0..77).collect::<Vec<_>>(), "committed up to the stop, in order");
        // and the same workers take the next batch whole
        let workers = pool.handles.len();
        let mut again = Vec::new();
        let (done, _) = pool.run_ordered_chunked(100, 16, per_item(|i| i + 1), |i, r| {
            assert_eq!(r, i + 1);
            again.push(i);
            ControlFlow::Continue(())
        });
        assert!(done && again == (0..100).collect::<Vec<_>>(), "the next batch runs whole, in order");
        assert_eq!(pool.handles.len(), workers, "on the same workers");
    }

    /// A commit that stops the batch ends it at once (no chunk is taken more, the workers finish
    /// the ones they hold, seeing the batch aborted between items), and the same workers run the
    /// next batch.
    #[test]
    fn bg_pool_aborts_cleanly_on_break_and_reuses_workers() {
        let mut pool = BgPool::new(4);
        let ran = Arc::new(AtomicUsize::new(0));
        let slow: ChunkWork<usize> = {
            let ran = ran.clone();
            Arc::new(move |lo, hi, aborted, out| {
                for i in lo..hi {
                    if aborted.load(Ordering::Acquire) { return; }
                    ran.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    out.push(i);
                }
            })
        };
        let mut committed = Vec::new();
        let (done, _) = pool.run_ordered_chunked(200, 4, slow, |i, _| {
            committed.push(i);
            if i == 5 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        });
        assert!(!done, "a stopped batch is not complete");
        assert_eq!(committed, (0..6).collect::<Vec<_>>(), "nothing is committed after the stop");
        let after_stop = ran.load(Ordering::SeqCst);
        assert!(after_stop < 200, "the stop ended the batch early: {after_stop} of 200 items ran");
        let workers = pool.handles.len();
        let mut again = Vec::new();
        let (done, _) = pool.run_ordered_chunked(50, 4, per_item(|i| i + 1), |i, r| {
            again.push(r - 1);
            assert_eq!(r, i + 1);
            ControlFlow::Continue(())
        });
        assert!(done && again == (0..50).collect::<Vec<_>>(), "the next batch runs whole, in order");
        assert_eq!(pool.handles.len(), workers, "on the same workers");
        assert_eq!(ran.load(Ordering::SeqCst), after_stop, "no item of the stopped batch ran after it");
        drop(pool);
    }

    #[test]
    fn bg_pool_grows_only_as_batches_need_workers() {
        let mut pool = BgPool::new(4);
        for (len, workers) in [(1, 0), (2, 2), (3, 3), (9, 4), (2, 4)] {
            let mut committed = Vec::new();
            let (done, _) = pool.run_ordered_chunked(len, 4, per_item(|i| i), |_, r| {
                committed.push(r);
                ControlFlow::Continue(())
            });
            assert!(done);
            assert_eq!(committed, (0..len).collect::<Vec<_>>());
            assert_eq!(pool.handles.len(), workers);
        }
    }

    /// One worker: every chunk runs on the calling thread, in order, and no worker starts; a chunk
    /// that ends early ends the batch there too.
    #[test]
    fn bg_pool_inline_mode_spawns_zero_workers() {
        let mut pool = BgPool::new(1);
        let caller = std::thread::current().id();
        let mut order = Vec::new();
        let (done, cpu) = pool.run_ordered_chunked(16, 4, per_item(|_| std::thread::current().id()), |i, on| {
            assert_eq!(on, caller, "item {i} ran on the calling thread");
            order.push(i);
            ControlFlow::Continue(())
        });
        assert!(done && order == (0..16).collect::<Vec<_>>(), "every item, in order");
        assert_eq!(cpu, 0, "no worker CPU time (the caller's clock has it)");
        assert!(pool.handles.is_empty() && !pool.spawn_refused, "no worker start attempted");
        let mut committed = Vec::new();
        let stops: ChunkWork<usize> = Arc::new(|lo, hi, _aborted, out| out.extend((lo..hi).take_while(|&i| i < 9)));
        let (done, _) = pool.run_ordered_chunked(16, 4, stops, |i, _| {
            committed.push(i);
            ControlFlow::Continue(())
        });
        assert!(!done && committed == (0..9).collect::<Vec<_>>(), "a chunk that ends early ends the batch");
    }

    /// The fused item pass (each definition's item check, then its well-formedness check unless
    /// its crate is known to have item errors) finds what the two passes found -- the item checks'
    /// errors when there are any, else the well-formedness checks' -- and the same verdict, in
    /// whatever order the workers run the definitions: a later definition's item error, found
    /// first, skips an earlier one's well-formedness check, and one found last drops the
    /// well-formedness errors already found. Checker panics count as the two passes counted them.
    #[test]
    fn item_pass_fused_matches_two_pass_errors_and_verdicts() {
        // The preemption latch is shared by all background checks in a process.
        isolated_test!(item_pass_fused_matches_two_pass_errors_and_verdicts);
        use crate::check::{def_item_errors, def_wf_errors};
        let sources = [
            ("fused_clean", "#![no_std] pub trait Mark {} pub struct Yes; impl Mark for Yes {} pub struct Needs<T: Mark>(pub T); pub fn f(_: Needs<Yes>) {}"),
            ("fused_wf", "#![no_std] pub trait Mark {} pub struct Needs<T: Mark>(pub T); pub struct No; pub fn g(_: Needs<No>) {}"),
            ("fused_item", "#![no_std] pub trait Mark {} pub struct Needs<T: Mark>(pub T); pub struct No; pub fn g(_: Needs<No>) {} pub trait Plain {} pub struct S; unsafe impl Plain for S {}"),
        ];
        let load = |tag: &str, src: &str| {
            let session = Arc::new(crate::Session::default());
            let mut prog = crate::program::Program::new(&session);
            let path = std::env::temp_dir().join(format!("relax-{tag}-{}.rs", std::process::id()));
            std::fs::write(&path, src).unwrap();
            let k = prog.load_crate(tag, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            std::fs::remove_file(&path).unwrap();
            prog.crates[k as usize].validate = true;
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            let defs: Vec<DefId> = (0..prog.defs.len() as u32).map(DefId).filter(|d| prog.def(*d).krate == k).collect();
            (prog, tcx, k, defs)
        };
        let sorted = |mut e: Vec<String>| {
            e.sort_by_cached_key(|e| crate::check::error_position(e));
            e.dedup();
            e
        };
        let mut kinds = Vec::new();
        for (tag, src) in sources {
            // the two passes
            let (prog, tcx, _, defs) = load(tag, src);
            let items: Vec<String> = defs.iter().flat_map(|&d| def_item_errors(&prog, &tcx, d).messages()).collect();
            let wf: Vec<String> = defs.iter().flat_map(|&d| def_wf_errors(&prog, &tcx, d).messages()).collect();
            let expected = sorted(if items.is_empty() { wf.clone() } else { items.clone() });
            kinds.push((tag, !items.is_empty(), !wf.is_empty()));
            // fused, its definitions run first to last and last to first
            for reverse in [false, true] {
                let (prog, tcx, k, defs) = load(tag, src);
                let has_err = AtomicBool::new(false);
                let mut results: Vec<Option<ItemResult>> = defs.iter().map(|_| None).collect();
                let mut run: Vec<usize> = (0..defs.len()).collect();
                if reverse { run.reverse(); }
                for i in run {
                    let mut held = None;
                    match check_item_def_both(&prog, &tcx, defs[i], &has_err, &mut held) {
                        Step::Done(r) => results[i] = Some(r),
                        Step::Again => panic!("{tag}: no preemption in a test"),
                    }
                }
                let mut c = CrateItems::new(k, defs.len());
                for r in results {
                    assert_eq!(c.add(r.unwrap()), None, "{tag}: no checker panic");
                }
                assert_eq!(c.left, 0, "{tag}: every definition committed");
                let (errors, ice, panics) = c.verdict();
                assert!(!ice && panics.is_empty(), "{tag}: no checker panic");
                assert_eq!(sorted(errors), expected, "{tag} (reverse {reverse}): the two passes' errors");
            }
        }
        assert_eq!(kinds, [("fused_clean", false, false), ("fused_wf", false, true), ("fused_item", true, true)],
            "each case has what it tests: clean, only well-formedness errors, item errors beside them");
        // an item panic leaves its crate without a verdict and drops its well-formedness findings;
        // a well-formedness panic counts only in a crate without item errors
        let panic = || ItemOutcome::Panic { path: "p".into(), message: "m".into(), ice_loc: String::new() };
        let mut c = CrateItems::new(0, 2);
        c.add(ItemResult { item: ItemOutcome::Errors(Vec::new()), wf: Some(ItemOutcome::Errors(vec!["wf".into()])) });
        assert!(c.add(ItemResult { item: panic(), wf: None }).is_some(), "an item panic is reported at its commit");
        assert_eq!(c.verdict(), (Vec::new(), true, Vec::new()), "an item panic: no verdict, no well-formedness findings");
        let mut c = CrateItems::new(0, 2);
        c.add(ItemResult { item: ItemOutcome::Errors(Vec::new()), wf: Some(panic()) });
        c.add(ItemResult { item: ItemOutcome::Errors(vec!["item".into()]), wf: None });
        assert_eq!(c.verdict(), (vec!["item".to_string()], false, Vec::new()), "beside an item error a well-formedness panic never ran");
        let mut c = CrateItems::new(0, 1);
        c.add(ItemResult { item: ItemOutcome::Errors(Vec::new()), wf: Some(panic()) });
        assert_eq!(c.verdict(), (Vec::new(), true, vec![("p".into(), "m".into(), String::new())]), "a clean crate's well-formedness panic: reported, no verdict");
    }

    /// A file's progress (relax issue 231, item 7): stored once its every owner is checked clean,
    /// never for a file with errors, never twice; a stored file's owners are not checked again; a
    /// file whose owners were all checked before a pass completes at that pass; and the key names
    /// both the crate's key and the file.
    #[test]
    fn a_files_progress_is_stored_once_when_its_every_owner_is_clean() {
        let (a, b, c) = (1u32, 2u32, 3u32);
        let key = |k: u128, path: &str| crate::cache::file_check_key(k, path);
        let mut files = Files::default();
        files.keys.insert(a, (key(7, "src/a.rs"), false));
        files.keys.insert(b, (key(7, "src/b.rs"), false));
        files.keys.insert(c, (key(7, "src/c.rs"), true));
        assert!(files.todo(a) && files.todo(b), "a file with no stored progress is checked");
        assert!(!files.todo(c), "a file whose progress is stored is not checked again");
        // a: two owners left; b: one checked clean before the pass (the reachability walk), one left
        let none = files.pass([(a, Owner::Left), (a, Owner::Left), (b, Owner::Clean), (b, Owner::Left), (c, Owner::Left)].into_iter());
        assert!(none.is_empty(), "no file is complete before its owners are checked: {none:?}");
        assert_eq!(files.checked(a, true), None, "a file with an owner left is not complete");
        assert_eq!(files.checked(a, true), Some(key(7, "src/a.rs")), "a file's last clean owner completes it");
        assert_eq!(files.checked(a, true), None, "a file's progress is stored once");
        assert_eq!(files.checked(b, false), None, "an owner with errors stores nothing");
        assert_eq!(files.pass([(b, Owner::Failed), (b, Owner::Clean)].into_iter()), Vec::<u128>::new(), "a file with errors never completes");
        // a file whose owners were all checked clean before the pass comes back from it
        let d = 4u32;
        files.keys.insert(d, (key(7, "src/d.rs"), false));
        assert_eq!(files.pass([(d, Owner::Clean), (d, Owner::Clean)].into_iter()), vec![key(7, "src/d.rs")], "a file complete before the pass completes at it");
        assert!(!files.todo(d), "a completed file is not checked again in this run either");
        assert_ne!(key(7, "src/a.rs"), key(8, "src/a.rs"), "another crate key (an edit, another Relax build) is another entry");
        assert_ne!(key(7, "src/a.rs"), key(7, "src/b.rs"), "each file has its own entry");
    }
}
