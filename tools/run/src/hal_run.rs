//! The permanent window of `makepad run`. Session 0 presents the boot document on
//! any native HAL backend; compilation and app domains are guests.
//! Only ending the run closes the physical window, or a program that turns out to draw nothing.
use crate::boot_progress::{History, Progress};
use makepad_filesystem_watcher::{FileSystemWatcher, WatchRoot};
use makepad_hal::{domain_stop, open_flags, session::HOST, window_state, CmdWriter, Hal, Id, OpenReq};
use makepad_studio_protocol::KeyCode;
use relax_boot::{
    Action, Boot as HostWindow, Document, Environment, Event as BootEvent, Icon, LayerWant,
    RingAiState, RingAiStatus, RingAlert, RingWant,
};
use relax_compiler::{
    diag::Diagnostic,
    domain::{AppSpec, DomainState},
    postframe::Activity,
    run_state::{self, HostUpdate, HostUpdatePhase, Mode, ParkedPanic, Phase, State},
};
use relax_runner::changed_since;
use relax_session::sync::{Condvar, Mutex, MutexGuard};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

struct Run {
    window: Id,
    /// A package run waits for the boot frame at domain launch, once its crate graph is known.
    first: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    spec: Option<AppSpec>,
    domain: u32,
    initial_failed: bool,
    retry: bool,
    /// the window opened before the package's folder was known (an app's start: its source came
    /// after): the package's name, icon and document follow when it is
    unnamed: bool,
}

#[derive(Clone)]
enum Update {
    /// the run-actions worker has answered the ring's click: `restart_asked` says from here on
    Relaunched,
    Compiler(run_state::Event),
    Domain(DomainState),
    /// a run ended in place (`next_run`); `start_screen`: the window went to it for the restart
    NextRun { start_screen: bool },
    /// a build that failed before the app started compiles again (retry)
    Begin,
    /// A failed build or a crash. `true`: the compile thread holds this failure for a fix (a build
    /// that failed before the app started, in a run that follows a relaunch or a restart), so the
    /// pump never ends the run over it, hidden window or not.
    Failure(String, bool),
    /// a run ended in place on its app check's errors (`next_run`): the next waits for a save or
    /// the Restart, whatever the window (a live session never ends for a compile error)
    /// (the folders a fix can be saved in, and when the build that failed began: a save since then is
    /// not lost to the watcher's restart, `changed_since`)
    CheckFailed(String, Vec<PathBuf>, Option<SystemTime>),
    /// A build failed before the app started: the app crates' folders a fix can be saved in, and when
    /// that build began.
    WatchAppDirs(Vec<PathBuf>, Option<SystemTime>),
    Message(String),
    /// The program turned out to draw nothing: its load screen closes, the run goes on.
    Batch,
    /// What an app's start does before its compile (getting its source).
    Status(String),
    /// The app's name and icon, once its package is known (`Run::unnamed`).
    Identity(String, Option<HostIcon>),
    SourcesChanged,
    Document(Document),
    Environment(Environment),
}

enum Work {
    WatchAppDirs(Vec<PathBuf>, Option<SystemTime>),
    Save(PathBuf, String),
    OpenFile {
        file: String,
        line: u32,
        col: u32,
    },
    Resume {
        panic: String,
        choice: String,
        value: String,
    },
    /// The person asked for the restart that waits (the JIT ring's Update ready notice): how,
    /// for the log's line of who asked.
    Relaunch(String),
}

static RUN: Mutex<Option<Run>> = Mutex::new(None);
static RETRY: Condvar = Condvar::new();
static UPDATES: Mutex<VecDeque<Update>> = Mutex::new(VecDeque::new());
static PUMP: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static QUIT: AtomicBool = AtomicBool::new(false);
static PANICS_CHANGED: AtomicBool = AtomicBool::new(false);
static EXIT: AtomicI32 = AtomicI32::new(0);
static ENVIRONMENT: Mutex<Option<Environment>> = Mutex::new(None);
/// The UI thread began a JIT wait since the window last looked (postframe's hook): the window
/// wakes, and shows the UI block on the JIT ring once the waiting is sustained (BLOCK_AFTER).
static UI_WAIT_ARMED: AtomicBool = AtomicBool::new(false);
/// A true UI block: one episode of UI-thread JIT waits this long (postframe::BLOCK_SHOW_NS: one
/// long lazy compile, or a load's thousands of short ones; never a short hiccup). The JIT ring
/// shows only past one.
const BLOCK_AFTER: Duration = Duration::from_nanos(relax_compiler::postframe::BLOCK_SHOW_NS);
/// The load screen's look comes back over the app only for a sustained wait, beyond the ring's
/// earlier notice (a short wait never flashes it).
const WAIT_AFTER: Duration = Duration::from_millis(500);
/// The UI has not been blocked on the JIT for this long (a dozen frames): the warm-up is over.
const READY_QUIET_NS: u64 = 200_000_000;

fn ui_wait_began() {
    if !UI_WAIT_ARMED.swap(true, Ordering::AcqRel) {
        Hal::global().wake_session(HOST);
    }
}

/// The JIT ring shows only past a real wait: a UI block (BLOCK_AFTER), or makepad rebuilding
/// itself; first compiles and background tier-up alone never show it (JITLOOP-B). Once shown it
/// stays while the JIT works, and settles (fades out) once nothing has been built or run for
/// this long (queued builds nobody works on are not work).
const RING_SETTLE_AFTER: Duration = Duration::from_millis(500);
/// the build rate's smoothing (s)
const RATE_TAU: f32 = 0.5;
/// the run looks at the JIT's queues at most this often (the ring eases between looks)
const WATCH_EVERY: Duration = Duration::from_millis(100);
/// how often the run looks at the JIT while the app runs and no ring shows (new work is seen
/// within this; a UI wait wakes it at once)
const RING_LOOK: Duration = Duration::from_millis(500);

/// Whether nobody sees the run window: MAKEPAD_HIDE_WINDOWS (set, any value, as the HAL's
/// `OpenReq::from_env` reads it) keeps it off every screen. Such a run takes no retry from
/// its window: a failure ends it.
fn unseen() -> bool {
    std::env::var_os("MAKEPAD_HIDE_WINDOWS").is_some()
}

/// Whether this run shows the JIT ring: `RELAX_SETTLE_HUD=0` never, `=1` always, else not
/// in hidden or benchmark runs (MAKEPAD_HIDE_WINDOWS, RELAX_O3_PROGRESS,
/// RELAX_BOOT_DUMP).
fn ring_on() -> bool {
    match std::env::var("RELAX_SETTLE_HUD").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => {
            std::env::var("MAKEPAD_HIDE_WINDOWS").as_deref() != Ok("1")
                && std::env::var_os("RELAX_O3_PROGRESS").is_none()
                && std::env::var_os("RELAX_BOOT_DUMP").is_none()
        }
    }
}

/// What the run sees of the JIT for its ring: builds running now and finished since the last
/// look (the work rate), the queues, the UI thread's JIT duty cycle, a true UI block. Busy means
/// something was built or is building, never only that a queue is non-empty. Atomics and two
/// queue locks a look; the app's threads never wait for it.
struct Watch {
    shown: bool,
    busy_since: Option<Instant>,
    /// the last time anything was running or finished
    worked: Option<Instant>,
    /// the last look at the JIT (at most every WATCH_EVERY), what it showed then
    looked: Instant,
    a: Activity,
    /// the queues' builds finished when this busy spell began
    done_from: Option<u64>,
    /// a program thread's first compiles finished since the last look
    demand: bool,
    /// builds finished a second (smoothed), and of the last look's, warm links only
    rate: f32,
    linking: bool,
    duty: f32,
    /// the UI block shows (for the trace)
    blocked: bool,
    trace: bool,
    traced: Option<Instant>,
}

impl Watch {
    fn new(trace: bool) -> Self {
        Self {
            shown: false,
            busy_since: None,
            worked: None,
            looked: Instant::now(),
            a: relax_compiler::postframe::activity(),
            done_from: None,
            demand: false,
            rate: 0.0,
            linking: false,
            duty: 0.0,
            blocked: false,
            trace,
            traced: None,
        }
    }

    /// The ring's wish now (`None`: the JIT is settled). `clock`: the frame dump's clock (ms),
    /// for the trace.
    fn look(&mut self, clock: Option<u128>, restart_asked: bool) -> Option<RingWant> {
        use relax_compiler::postframe::{activity, ui_blocked_ns};
        let now = Instant::now();
        let dt = now.duration_since(self.looked).as_secs_f32();
        if dt >= WATCH_EVERY.as_secs_f32() {
            let a = activity();
            let waited = a.ui_wait_ns.saturating_sub(self.a.ui_wait_ns) as f32 / 1e9;
            self.duty = (waited / dt).clamp(0.0, 1.0);
            let built = a.finished().saturating_sub(self.a.finished());
            self.linking = built > 0 && a.linked > self.a.linked && a.finished() - a.linked == self.a.finished() - self.a.linked;
            self.demand = a.demand() > self.a.demand();
            let k = 1.0 - (-dt / RATE_TAU).exp();
            self.rate += (built as f32 / dt - self.rate) * k;
            if built > 0 || a.running() || self.duty > 0.02 {
                self.worked = Some(now);
            }
            self.a = a;
            self.looked = now;
        }
        let a = self.a;
        let stalled = Duration::from_nanos(ui_blocked_ns());
        let block = stalled >= BLOCK_AFTER;
        // a program thread compiles lazily: the UI thread's JIT duty is up, or other threads'
        // first compiles finished
        let lazy = self.duty > 0.02 || self.demand;
        use relax_compiler::reload::host::{build_progress, status, Phase};
        let rebuild = match status().0 {
            Phase::Building => 1,
            Phase::Restarting => 2,
            Phase::Idle | Phase::Failed => if restart_asked { 2 } else { 0 },
        };
        if block || rebuild != 0 {
            self.worked = Some(now);
        }
        let busy = self.worked.is_some_and(|t| now.duration_since(t) < RING_SETTLE_AFTER);
        if busy {
            self.done_from.get_or_insert(a.queue_done());
            self.busy_since.get_or_insert(now);
            self.shown |= block || rebuild != 0;
        } else {
            self.shown = false;
            self.busy_since = None;
            self.done_from = None;
            self.rate = 0.0;
        }
        if self.trace && block != self.blocked {
            if block {
                eprintln!("relax: jit ring: UI block (the UI waited {:.0} ms on Relax)", stalled.as_secs_f64() * 1000.0);
            } else {
                eprintln!("relax: jit ring: UI block over");
            }
        }
        self.blocked = block;
        // the build of the new JIT is what the arc tells while it runs (cargo says how far; it
        // never reads full before the build's end). Cargo waiting, or not yet saying: no arc.
        let cargo = (rebuild == 1).then(build_progress).map(|p| {
            if p.total > 0 && p.waiting.is_empty() { (p.done as u64, (p.total - p.done.min(p.total)).max(1) as u64) } else { (0, 0) }
        });
        let want = RingWant {
            done: cargo.map_or_else(|| a.queue_done().saturating_sub(self.done_from.unwrap_or(a.queue_done())), |c| c.0),
            pending: cargo.map_or_else(|| a.pending(), |c| c.1),
            ahead: a.ahead,
            o3: a.o3 + a.o3_running,
            lazy,
            block,
            settling: a.settling,
            linking: self.linking,
            rate: self.rate,
            busy: self.busy_since.map_or(Duration::ZERO, |t| now.duration_since(t)),
            rebuild,
            restart_asked,
        };
        // the trace: what the ring was told, at most 4 times a second while it shows
        if self.trace && (self.shown || self.traced.is_some()) && self.traced.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(250)) {
            let at = clock.map_or(String::new(), |ms| format!(" @{ms}"));
            let state = if !self.shown {
                "settled"
            } else if want.ahead > 0 || lazy || block {
                "compiling"
            } else {
                "tier-up"
            };
            eprintln!(
                "relax: jit ring{at}: {state} ({}, ui duty {:.2}){}",
                relax_boot::ring_summary(Some(want), None),
                self.duty,
                if block { " UI BLOCK" } else { "" }
            );
            self.traced = self.shown.then_some(now);
        }
        self.shown.then_some(want)
    }

    /// How soon to look again while the UI thread may be heading into a block (its JIT wait began).
    fn block_wake(&self) -> Option<Duration> {
        use relax_compiler::postframe::{ui_blocked_ns, ui_idle_ns};
        if !UI_WAIT_ARMED.load(Ordering::Acquire) {
            return None;
        }
        // once the UI thread is not waiting the window disarms (the next wait's hook wakes it)
        if ui_idle_ns() >= BLOCK_AFTER.as_nanos() as u64 {
            UI_WAIT_ARMED.store(false, Ordering::Release);
            return None;
        }
        let stalled = Duration::from_nanos(ui_blocked_ns());
        Some(BLOCK_AFTER.saturating_sub(stalled).max(Duration::from_millis(20)))
    }
}

/// The fades' curve.
fn smooth(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// How often `hal_run` stat-polls `<live-edits>` for AI status updates (`0%` idle cost when absent).
const AI_STATUS_POLL: Duration = Duration::from_millis(100);
/// Ignore stale `queued`/`working` AI status files older than 30 minutes.
const AI_WORKING_STALE_MS: u64 = 30 * 60 * 1000;
/// Auto-expire `done` AI status files after 6 seconds so the emerald star fades cleanly to idle.
const AI_DONE_EXPIRE_MS: u64 = 6_000;
/// Auto-expire `failed` AI status files after 8 seconds.
const AI_FAILED_EXPIRE_MS: u64 = 8_000;

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_sep = false;
        } else if ch == '-' || ch == '_' {
            if !out.is_empty() && !last_sep {
                out.push(ch);
                last_sep = true;
            }
        } else if !out.is_empty() && !last_sep {
            out.push('-');
            last_sep = true;
        }
    }
    while out.ends_with(['-', '_']) {
        out.pop();
    }
    if out.is_empty() { "app".into() } else { out }
}

fn main_checkout_root(dir: &Path) -> PathBuf {
    let linked = std::fs::read_to_string(dir.join(".git")).ok().and_then(|text| {
        let gitdir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        let gitdir = if gitdir.is_absolute() { gitdir } else { dir.join(gitdir) };
        let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
        let common = gitdir.join(common.trim());
        std::fs::canonicalize(common).ok()?.parent().map(Path::to_path_buf)
    });
    linked.unwrap_or_else(|| dir.to_path_buf())
}

/// Resolve the shared `<repo_screencap_dir>/live-edits` directory (matching
/// `widgets/core/src/live_annotate.rs::live_edits_dir`), with `MAKEPAD_LIVE_EDITS_DIR` override.
fn live_edits_dir_for(package_dir: &Path) -> PathBuf {
    if let Some(dir) = std::env::var_os("MAKEPAD_LIVE_EDITS_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let home_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let starts = [
        (!package_dir.as_os_str().is_empty()).then(|| package_dir.to_path_buf()),
        std::env::current_exe().ok(),
        std::env::current_dir().ok(),
        std::env::var_os(home_key).map(|h| PathBuf::from(h).join("makepad")),
    ];
    for start in starts.into_iter().flatten() {
        for root in start.ancestors() {
            if root.join("platform/Cargo.toml").is_file() && root.join("widgets/Cargo.toml").is_file() {
                return main_checkout_root(root).join("local").join("screencap").join("live-edits");
            }
        }
    }
    std::env::temp_dir().join("makepad-screencap").join("live-edits")
}

fn file_mtime_ns(meta: &std::fs::Metadata) -> Option<u128> {
    let dur = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(dur.as_nanos())
}

#[derive(Clone, Debug)]
struct ParsedAiStatus {
    state: RingAiState,
    mode: String,
    note: String,
    /// Start timestamp for elapsed duration calculation.
    started_ms: u64,
    /// Freshness & ordering timestamp.
    at_ms: u64,
}

fn json_u64(json: &relax_compiler::json::Json, key: &str) -> Option<u64> {
    let n = json.get(key)?.num();
    (n.is_finite() && n > 0.0).then_some(n.round() as u64)
}

fn ring_ai_state(raw: &str) -> Option<RingAiState> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "queued" | "working" | "cancelling" => Some(RingAiState::Working),
        "done" | "cancelled" | "canceled" => Some(RingAiState::Done),
        "failed" | "error" => Some(RingAiState::Failed),
        _ => None,
    }
}

fn json_text<'a>(json: &'a relax_compiler::json::Json, key: &str) -> Option<&'a str> {
    json.get(key).map(|v| v.str().trim()).filter(|s| !s.is_empty())
}

fn parse_ai_status(json: &relax_compiler::json::Json, mtime_ms: u64) -> Option<ParsedAiStatus> {
    let state = ring_ai_state(json_text(json, "state")?)?;
    let started = json_u64(json, "started_ms");
    let at = json_u64(json, "at_ms");
    let since = json_u64(json, "since_ms");
    Some(ParsedAiStatus {
        state,
        mode: json_text(json, "mode").unwrap_or_default().into(),
        note: json_text(json, "title")
            .or_else(|| json_text(json, "note"))
            .unwrap_or_default()
            .into(),
        started_ms: started.or(at).or(since).unwrap_or(mtime_ms),
        at_ms: at.or(since).or(started).unwrap_or(mtime_ms),
    })
}

fn ai_status_is_fresh(s: &ParsedAiStatus, now_unix_ms: u64) -> bool {
    if s.at_ms == 0 {
        return true;
    }
    let age_ms = now_unix_ms.saturating_sub(s.at_ms);
    match s.state {
        RingAiState::Working => age_ms < AI_WORKING_STALE_MS,
        RingAiState::Done => age_ms < AI_DONE_EXPIRE_MS,
        RingAiState::Failed => age_ms < AI_FAILED_EXPIRE_MS,
    }
}

fn submitted_title(json: &relax_compiler::json::Json) -> Option<&str> {
    json_text(json, "note").or_else(|| json.get("annotations")?.arr().iter().find_map(|a| json_text(a, "comment")))
}

/// Low-overhead stat-polled watcher in the unconfined host runner reading
/// `<live-edits>/app-<slug>.status.json` and recent matching `<id>.status.json`
/// files to feed the JIT circle's glowing AI star state.
struct AiStatusWatch {
    dir: PathBuf,
    slugs: Vec<String>,
    pid: u32,
    last_poll: Option<Instant>,
    last_dir_mtime: Option<u128>,
    files: BTreeMap<PathBuf, WatchedAiFile>,
    claimed: HashSet<String>,
    candidates: Vec<ParsedAiStatus>,
}

struct WatchedAiFile {
    stamp: (Option<u128>, u64),
    json: Option<relax_compiler::json::Json>,
}

impl WatchedAiFile {
    fn read(path: &Path, stamp: (Option<u128>, u64)) -> Self {
        let json = std::fs::read(path).ok().and_then(|bytes| relax_compiler::json::parse(&bytes).ok());
        Self { stamp, json }
    }
}

impl AiStatusWatch {
    fn new(package: &str, app_title: &str, package_dir: &Path) -> Self {
        Self::in_dir(live_edits_dir_for(package_dir), package, app_title, std::process::id())
    }

    fn in_dir(dir: PathBuf, package: &str, app_title: &str, pid: u32) -> Self {
        let mut watch = Self {
            dir,
            slugs: Vec::new(),
            pid,
            last_poll: None,
            last_dir_mtime: None,
            files: BTreeMap::new(),
            claimed: HashSet::new(),
            candidates: Vec::new(),
        };
        watch.add_app_alias(package);
        watch.add_app_alias(app_title);
        watch
    }

    fn add_app_alias(&mut self, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let slug = sanitize_slug(trimmed);
        if !self.slugs.contains(&slug) {
            self.slugs.push(slug.clone());
            self.last_dir_mtime = None;
            self.last_poll = None;
        }
        if let Some(short) = slug.strip_prefix("makepad-").filter(|s| !s.is_empty()) {
            let short = short.to_string();
            if !self.slugs.contains(&short) {
                self.slugs.push(short.clone());
                self.last_dir_mtime = None;
                self.last_poll = None;
            }
        }
    }

    fn matches_slug(&self, slug: &str) -> bool {
        self.slugs.iter().any(|s| s == slug)
    }

    fn belongs(&self, json: &relax_compiler::json::Json) -> bool {
        json_text(json, "app").is_some_and(|app| self.matches_slug(&sanitize_slug(app)))
            || json_u64(json, "pid") == Some(u64::from(self.pid))
    }

    fn scan_now(&mut self, now: u64) {
        let dir_mtime = std::fs::metadata(&self.dir).ok().and_then(|m| file_mtime_ns(&m));
        if dir_mtime != self.last_dir_mtime {
            self.last_dir_mtime = dir_mtime;
            let mut next = BTreeMap::new();
            for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if let Some(slug) = name.strip_prefix("app-").and_then(|s| s.strip_suffix(".status.json")) {
                    if !self.matches_slug(slug) {
                        continue;
                    }
                } else if !(name.ends_with(".status.json") || name.starts_with("LE-") && name.ends_with(".json")) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else { continue };
                let stamp = (file_mtime_ns(&meta), meta.len());
                let file = self
                    .files
                    .remove(&path)
                    .filter(|old| old.stamp == stamp)
                    .unwrap_or_else(|| WatchedAiFile::read(&path, stamp));
                next.insert(path, file);
            }
            self.files = next;
        } else {
            // A rename updates the directory mtime. Legacy writers can update
            // an existing status in place, so also stat known status files.
            let mut changed = false;
            for (path, file) in &mut self.files {
                if !path.to_string_lossy().ends_with(".status.json") {
                    continue;
                }
                let Ok(meta) = std::fs::metadata(path) else { continue };
                let stamp = (file_mtime_ns(&meta), meta.len());
                if stamp != file.stamp {
                    *file = WatchedAiFile::read(path, stamp);
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
        let mut tasks: BTreeMap<String, ParsedAiStatus> = BTreeMap::new();
        let mut requests = BTreeMap::new();
        let mut summaries = Vec::new();
        let mut legacy_targets = Vec::new();
        let mut claimed = HashSet::new();
        let mut agent_task = |id: &str, status: ParsedAiStatus| {
            if tasks.get(id).is_none_or(|old| status.at_ms >= old.at_ms) {
                tasks.insert(id.into(), status);
            }
        };
        for (path, file) in &self.files {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(json) = file.json.as_ref() else { continue };
            let mtime = (file.stamp.0.unwrap_or(0) / 1_000_000) as u64;
            if let Some(id) = name.strip_suffix(".status.json") {
                if id.starts_with("app-") {
                    let Some(app) = parse_ai_status(json, mtime) else {
                        continue;
                    };
                    let mut has_tasks = false;
                    for task in json.get("tasks").into_iter().flat_map(|v| v.arr()) {
                        let Some(id) = json_text(task, "id") else { continue };
                        let Some(state) = json_text(task, "status").and_then(ring_ai_state) else {
                            continue;
                        };
                        let at_ms = json_u64(task, "at_ms").unwrap_or(app.at_ms);
                        claimed.insert(id.to_string());
                        has_tasks = true;
                        agent_task(
                            id,
                            ParsedAiStatus {
                                state,
                                mode: app.mode.clone(),
                                note: json_text(task, "title").unwrap_or(id).into(),
                                at_ms,
                                started_ms: at_ms,
                            },
                        );
                    }
                    if !has_tasks {
                        let target = json_text(json, "target_id")
                            .or_else(|| json_text(json, "id"))
                            .map(str::to_owned);
                        legacy_targets.push((target, app.at_ms));
                        summaries.push(app);
                    }
                } else {
                    let pkg = self
                        .files
                        .get(&self.dir.join(format!("{id}.json")))
                        .and_then(|f| f.json.as_ref());
                    let owned = if json_text(json, "app").is_some() {
                        self.belongs(json)
                    } else {
                        pkg.is_some_and(|p| self.belongs(p))
                    };
                    if !owned {
                        continue;
                    }
                    if let Some(mut status) = parse_ai_status(json, mtime) {
                        if status.note.is_empty() {
                            status.note = pkg.and_then(submitted_title).unwrap_or(id).into();
                        }
                        if json_text(json, "state") == Some("queued") && json_text(json, "source") == Some("local") {
                            requests.insert(id.to_string(), status);
                        } else {
                            claimed.insert(id.to_string());
                            agent_task(id, status);
                        }
                    } else if json_text(json, "state") == Some("idle") {
                        claimed.insert(id.to_string());
                    }
                }
            } else if self.belongs(json) {
                let Some(id) = json_text(json, "id").filter(|id| name.strip_suffix(".json") == Some(*id)) else {
                    continue;
                };
                let Some(at_ms) = json_u64(json, "at_ms") else { continue };
                requests.insert(
                    id.to_string(),
                    ParsedAiStatus {
                        state: RingAiState::Working,
                        mode: json_text(json, "mode").unwrap_or("live_edit").into(),
                        note: submitted_title(json).unwrap_or(id).into(),
                        at_ms,
                        started_ms: at_ms,
                    },
                );
            }
        }
        // An unstructured summary supersedes its named request, or the only
        // possible pending request at the time of the summary.
        for (target, at_ms) in legacy_targets {
            if target.is_none() && !tasks.is_empty() {
                continue;
            }
            let mut matching = requests.iter().filter(|(id, req)| {
                req.at_ms <= at_ms
                    && ai_status_is_fresh(req, now)
                    && !claimed.contains(*id)
                    && target.as_ref().is_none_or(|t| t == *id)
            });
            if let (Some((id, _)), None) = (matching.next(), matching.next()) {
                claimed.insert(id.clone());
            }
        }
        self.claimed.retain(|id| requests.contains_key(id));
        self.claimed.extend(claimed);
        for (id, status) in requests {
            if !self.claimed.contains(&id) {
                tasks.insert(id, status);
            }
        }
        summaries.extend(tasks.into_values());
        summaries.retain(|s| ai_status_is_fresh(s, now));
        summaries.sort_by_key(|s| s.at_ms);
        self.candidates = summaries;
    }

    fn poll(&mut self, now_instant: Instant, now_unix_ms: u64) -> Option<RingAiStatus> {
        if self.last_poll.is_none_or(|t| now_instant.saturating_duration_since(t) >= AI_STATUS_POLL) {
            self.last_poll = Some(now_instant);
            self.scan_now(now_unix_ms);
        }
        while self.candidates.last().is_some_and(|s| !ai_status_is_fresh(s, now_unix_ms)) {
            self.candidates.pop();
        }
        let parsed = self.candidates.last()?;
        let elapsed_ms = if parsed.started_ms > 0 {
            now_unix_ms.saturating_sub(parsed.started_ms)
        } else {
            0
        };
        Some(RingAiStatus {
            state: parsed.state,
            mode: parsed.mode.clone(),
            note: parsed.note.clone(),
            elapsed: Duration::from_millis(elapsed_ms),
            at_ms: parsed.at_ms,
        })
    }
}

/// The ring dot's tooltip: what `alert` means, the first thing behind it, and what a click does.
fn ring_tip(alert: Option<RingAlert>, data: &State, diagnostics: &[Diagnostic], update_message: Option<&str>) -> Option<String> {
    let first_error = || diagnostics.iter().find(|d| d.severity == relax_compiler::diag::Severity::Error).map(|d| tip_line(&d.message, 70));
    let text = match alert? {
        RingAlert::UpdateReady => {
            let pending = relax_compiler::reload::restart_pending();
            let what = pending.first().map(|p| tip_line(restart_item(p), 70)).or_else(|| update_message.map(|m| tip_line(m, 70)))?;
            let n = pending.len().max(1);
            let more = if n > 1 { format!(" (+{} more)", n - 1) } else { String::new() };
            let keeps = if relax_compiler::reload::restart_keeps_state() { ", the app keeps its state" } else { "" };
            let click = click_says(relax_compiler::reload::host::route(), &relax_compiler::reload::host::build_progress(), keeps);
            // what a click does comes first: a narrow window cuts the end of this line
            let mut click = click.chars();
            let first = click.next().map(|c| c.to_ascii_uppercase()).unwrap_or(' ');
            format!("{first}{} · {n} change{}: {what}{more}", click.as_str(), if n > 1 { "s" } else { "" })
        }
        RingAlert::PatchFailed => match first_error() {
            Some(error) => format!("Live patch not applied, the previous code runs: {error} · click for details"),
            None => "Live patch not applied, the previous code runs · click for details".into(),
        },
        RingAlert::RebuildFailed => {
            let failure = relax_compiler::reload::host::failure();
            let error = failure.lines().map(str::trim).find(|l| l.starts_with("error")).map(|l| tip_line(l, 70));
            match error {
                Some(error) => format!("Building the new Relax Compiler failed, the previous code runs: {error} · click for details"),
                None => format!("Building the new Relax Compiler failed, the previous code runs: {} · click for details", tip_line(&failure, 70)),
            }
        }
        RingAlert::Panic => match &data.parked {
            Some(p) => format!("Paused on a panic: {} · click to see it", tip_line(&p.message, 70)),
            None => "Paused on a panic · click to see it".into(),
        },
        RingAlert::Stale => "Paused on code a live edit replaced · click to see it".into(),
    };
    Some(text)
}

/// What a click on the waiting-change dot does, for its tooltip: a click that starts a build of
/// the JIT never reads as a plain restart.
fn click_says(route: relax_compiler::reload::host::Route, progress: &relax_compiler::reload::host::BuildProgress, keeps: &str) -> String {
    use relax_compiler::reload::host::Route;
    match route {
        Route::Plain => format!("click to restart{keeps}"),
        Route::BuildFirst => format!("Relax changed too: click to build it, then restart{keeps}"),
        Route::Building if progress.total > 0 => format!("the new Relax Compiler is building ({}/{}): click to restart when it's done{keeps}", progress.done, progress.total),
        Route::Building => format!("the new Relax Compiler is building: click to restart when it's done{keeps}"),
        Route::Built => format!("the new Relax Compiler is built: click to restart into it{keeps}"),
        Route::CannotBuild => format!("Relax changed too and can't rebuild while it runs here: click to restart on this Relax Compiler{keeps}; `cargo run` updates it"),
    }
}

/// The ring's tooltip from the click until the restart: what is happening, how far it is, and that
/// nothing is left to click. `keeps`: how the app comes back.
fn restart_says(phase: relax_compiler::reload::host::Phase, secs: u64, progress: &relax_compiler::reload::host::BuildProgress, pinned: bool, keeps: &str) -> String {
    use relax_compiler::reload::host::Phase;
    match phase {
        Phase::Building if !progress.waiting.is_empty() => format!("Waiting for another Relax build · {secs} s · then it builds and restarts{keeps}"),
        Phase::Building if progress.total > 0 => format!("Building the new Relax Compiler: {}/{} · {secs} s · then it restarts{keeps}", progress.done, progress.total),
        Phase::Building => format!("Building the new Relax Compiler · {secs} s · then it restarts{keeps}"),
        Phase::Restarting if pinned => "New Relax Compiler built · the restart waits until the app is unpinned".into(),
        Phase::Restarting => format!("New Relax Compiler built · the app restarts{keeps} at its next safe point (unsaved work holds it)"),
        Phase::Idle | Phase::Failed if pinned => "The restart waits until the app is unpinned".into(),
        Phase::Idle | Phase::Failed => format!("The app restarts{keeps} at its next safe point (unsaved work holds it)"),
    }
}

/// A restart-pending entry without the batch's file list in front (`a.rs, b.rs: <what>`).
fn restart_item(entry: &str) -> &str {
    match entry.split_once(": ") {
        Some((files, what)) if files.split(", ").all(|f| !f.is_empty() && !f.contains(' ')) => what,
        _ => entry,
    }
}

/// One short line of a message for the ring's tooltip: its first line, paths cut to their file
/// names, without the advice after ` -- ` or `; `, at most `max` chars.
fn tip_line(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("");
    let line = line.split(" -- ").next().unwrap_or(line);
    let line = line.split("; ").next().unwrap_or(line);
    let words: Vec<String> = line
        .split(' ')
        .map(|w| match (w.find('/'), w.rfind('/')) {
            (Some(first), Some(last)) => {
                let lead = &w[..first];
                let lead = &lead[..lead.len() - lead.trim_start_matches(|c: char| !c.is_alphanumeric()).len()];
                format!("{lead}{}", &w[last + 1..])
            }
            _ => w.to_string(),
        })
        .collect();
    let line = words.join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// A rebuild of makepad failed (its dot shows in the ring until the next rebuild).
fn rebuild_failed() -> bool {
    use relax_compiler::reload::host::{status, Phase};
    status().0 == Phase::Failed
}

/// Where the window layer over the app is in its sequence.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage {
    /// the app is running (the JIT ring or a sustained-wait card may show)
    Running,
    /// the boot field, the app's first frames going under it
    Boot,
    /// after the first present, until the app is ready
    WarmUp,
    /// ready: the sharp app comes in, the galaxy goes
    Lift,
}

pub fn set_environment(environment: Environment) {
    *ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(environment);
    if state().is_some() {
        post(Update::Environment(environment));
    }
}

fn state() -> MutexGuard<'static, Option<Run>> {
    RUN.lock().unwrap_or_else(|e| e.into_inner())
}

impl Update {
    /// A copy built in the kept heap (the caller is in the kept phase). An update crosses from
    /// the compiler's threads to the window pump, which holds its parts for the whole run: none
    /// of it may live in the compiler arena, whose generation the settle swap destroys.
    fn kept(self) -> Update {
        match self {
            Update::Compiler(run_state::Event::Patch { domain, applied, records }) => Update::Compiler(run_state::Event::Patch {
                domain,
                applied,
                records: records.iter().cloned().collect::<Vec<_>>().into(),
            }),
            other => other.clone(),
        }
    }
}

fn post(update: Update) {
    let _kept = relax_compiler::zone_alloc::kept();
    let update = update.kept();
    UPDATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(update);
    Hal::global().wake_session(HOST);
}

/// The run ends, said once with why: every way it ends names itself here (a quit signal with its
/// sender, the app's exit, a failure no window shows). A run that ended silently left only its
/// app's "the last window closed", read as the person's close (Scope on the Mac, 11-06).
fn end_run(why: &str) {
    if !QUIT.swap(true, Ordering::AcqRel) {
        eprintln!("relax: the run ends: {why}");
    }
}

/// RELAX_QUIT_TRACE=1: each step of the run's end on stderr (thread, ms since the quit
/// began): where a quit that never exits stops.
fn quit_trace(step: &str) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("RELAX_QUIT_TRACE").is_some()) {
        return;
    }
    let ms = T0.get_or_init(Instant::now).elapsed().as_secs_f64() * 1e3;
    eprintln!("relax quit: {step} (+{ms:.0} ms, thread `{}`)", std::thread::current().name().unwrap_or("?"));
}

fn panic_changed() {
    PANICS_CHANGED.store(true, Ordering::Release);
    Hal::global().wake_session(HOST);
}

/// What compiles and starts the program: a run's, and the next run's in this process.
static COMPILE: Mutex<Option<Box<dyn FnMut() -> i32 + Send>>> = Mutex::new(None);
static COMPILE_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// A run's compile thread: it boots and, for an app without the HAL, runs its main.
fn start_compile_thread() {
    // the run it compiles, read before a restart can take that run
    let run = relax_compiler::run_end::run_gen();
    // the handle (thread record, result packet) is joined at the end of the run, after the settle swap
    // may have destroyed the compiler generation this frame runs in: it lives in the kept heap
    let thread = relax_compiler::zone_alloc::kept_with(|| std::thread::Builder::new()
        .name("run-compile".into())
        .stack_size(8 << 20)
        .spawn(move || {
            // this thread boots and, for an app without the HAL, runs its main (what the loader's
            // main thread did). The run enters the compiler phase where it compiles: a launch
            // linked from the pool never does (`relax_compiler::run`).
            let mut compile = COMPILE.lock().unwrap_or_else(|e| e.into_inner()).take().expect("the run's compile");
            compile_runs(&mut compile, run);
            *COMPILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(compile);
        })
        .expect("the compiler thread"));
    *COMPILE_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(thread);
}

/// A run's threads have ended (`relax_compiler::run_end`): the ended app's session goes, with what it
/// held of the GPU and its window back to this host. The window stays.
pub fn end_app() {
    let domain = {
        let mut guard = state();
        let Some(run) = guard.as_mut() else { return };
        std::mem::replace(&mut run.domain, 0)
    };
    if domain != 0 {
        Hal::global().report_domain(domain, makepad_hal::domain_state::EXITED, 0, 100.0, "restart");
    }
}

/// A run ended in place (`relax_compiler::run_end`): its compile thread has returned, or waits for
/// the window's retry of a failed build (it returns now: the next run is the retry), and the next
/// run starts in the same window. False: there is no run window to start it in.
pub fn next_run() -> bool {
    end_retry_wait();
    let thread = COMPILE_THREAD.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(thread) = thread {
        let _ = thread.join();
    }
    NEXT_RUN.store(false, Ordering::Release);
    // the run before failed its app check: this one waits for the next save or the Restart (taken
    // under the run's lock: `held` sees the failure or the wait, never neither)
    let since = *BUILD_START.lock().unwrap_or_else(|e| e.into_inner());
    let check_failed = {
        let mut guard = state();
        let check_failed = relax_compiler::run_end::take_check_failure();
        let Some(run) = guard.as_mut() else { return false };
        run.spec = None;
        run.initial_failed = check_failed.is_some();
        run.retry = false;
        check_failed
    };
    if check_failed.is_some() {
        relax_compiler::reload::inputs_wake();
    }
    EXIT.store(0, Ordering::Release);
    PANICS_CHANGED.store(false, Ordering::Release);
    let start_screen = LEAVING.swap(false, Ordering::SeqCst);
    LENT_TO_APP.store(false, Ordering::Release);
    QUIT.store(false, Ordering::Release);
    UPDATES.lock().unwrap_or_else(|e| e.into_inner()).clear();
    post(Update::NextRun { start_screen });
    HELD.store(check_failed.is_some(), Ordering::Release);
    match check_failed {
        Some((why, dirs)) => post(Update::CheckFailed(format!("The app did not compile: {why}. A save or Restart starts it again"), dirs, since)),
        None => post(Update::Begin),
    }
    start_compile_thread();
    true
}

/// The run before failed its app check (`next_run`): the compile thread waits for the next save or
/// the window's Restart before it compiles, as a failed build's does (`wait_for_retry`).
static HELD: AtomicBool = AtomicBool::new(false);

/// The host has no run and waits for a fix (`MainHost::held`): its build failed before the app
/// started, or the run before failed its app check (from that run's end on). The next save,
/// the window's Restart or `session relaunch` starts the next run.
pub fn held() -> bool {
    let guard = state();
    guard.as_ref().is_some_and(|r| r.initial_failed) || relax_compiler::run_end::check_failing()
}

/// A run ended in place, and its compile thread is to return rather than wait for a retry
/// (`next_run`): set from that end until the thread has gone.
static NEXT_RUN: AtomicBool = AtomicBool::new(false);

/// A run ended in place: a failed build's compile thread that waits for the window's retry
/// returns ([`wait_for_retry`]); the next run is the retry.
fn end_retry_wait() {
    {
        let _run = state();
        NEXT_RUN.store(true, Ordering::Release);
    }
    RETRY.notify_all();
}

/// `run`: the run this thread compiles (`run_end::run_gen`).
fn compile_runs(compile: &mut Box<dyn FnMut() -> i32 + Send>, run: u64) {
    // a run that follows a relaunch or a restart (in this process, or in the process it replaced):
    // a client is there to fix its build, and a live session never ends for a compile error
    let later = run != 0 || relax_compiler::run_end::run_input("RELAX_RESTART_T0").is_some();
    if HELD.swap(false, Ordering::AcqRel) {
        if !wait_for_retry(state()) {
            return;
        }
        post(Update::Begin);
    }
    loop {
        relax_compiler::lifeline::clear_panic_at();
        // (when this build began: a save since then is no save the build read, `changed_since`)
        *BUILD_START.lock().unwrap_or_else(|e| e.into_inner()) = Some(SystemTime::now());
        // a panic in the compiler (exit 101): its message and position go on the load
        // screen, not only into a log nobody on the box sees
        let (code, panicked) = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compile())) {
            Ok(code) => (code, None),
            Err(p) => (101, Some(relax_compiler::lifeline::panic_line(&*p))),
        };
        // (a restart took the run under it, or takes it now: `next_run` starts the next one)
        if relax_compiler::run_end::ended_in_place(run) || relax_compiler::run_end::restarting() {
            return;
        }
        // A build error or loader update may have arrived before the crate list.
        if let Err(error) = finish_window() {
            eprintln!("makepad: {error}");
        }
        // (a compiler panic's line: the hook keeps a build's panics quiet, they become its compile
        // error, so a run that ends on one says it here or nowhere)
        let cause = panicked.as_ref().map_or(String::new(), |line| format!(" (the compiler panicked: {line})"));
        let mut guard = state();
        let Some(run) = guard.as_mut() else {
            EXIT.store(code, Ordering::Release);
            end_run(&format!("the program returned {code}{cause} with no run window"));
            makepad_hal::stop_main_loop_with(code);
            return;
        };
        if code == 0 && run.spec.is_some() {
            return;
        }
        if QUIT.load(Ordering::Acquire) {
            return;
        }
        EXIT.store(code, Ordering::Release);
        // an app's start that could not get its source shows why and waits for the Restart
        let source = relax_compiler::run::source_failure();
        if run.window.is_none() || !(relax_compiler::run::live_session() || source.is_some()) || (unseen() && !later && !relax_compiler::run::edits_pushed()) {
            // No native window backend: there is no run UI to retry from. A run that is
            // no live session takes no edit that could fix the build: it ends with the
            // code (a test's child under CARGO_BIN_EXE_* is waited for by its parent).
            // A hidden window (MAKEPAD_HIDE_WINDOWS) shows the failure to nobody and nobody
            // retries from it: the run ends with the code instead of waiting for a retry
            // forever (a hidden Sandbox boot whose provided crates differed sat idle 4.6 h).
            // A hidden live session whose edits a client pushes (`edits_pushed`) waits as a
            // window's does: that client sends the fix and asks for the next run, as for a run
            // that failed its app check (a hidden session started on a tree that did not load
            // ended at its start, 11-21). So does a hidden run that follows a relaunch or a
            // restart (`later`): a client is there to fix it and a live session never ends for a
            // compile error. Only a hidden first boot, which nobody is waiting on, ends.
            end_run(&format!("the program's run ended with {code}{cause} and no window can retry it"));
            Hal::global().wake_session(HOST);
            if PUMP.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                makepad_hal::stop_main_loop_with(code);
            }
            return;
        }
        {
            // With a unit already installed, a retry starts the process again (retry).
            // A typed source mismatch has already posted UpdateReady. It is neither
            // a compiler failure nor a retry of compilation against the stale loader.
            let update_ready = code == 0 && panicked.is_none() && relax_compiler::reload::host::update_message().is_some();
            run.initial_failed = !update_ready && run.spec.is_none();
            let held = run.initial_failed;
            if !update_ready {
                post(Update::Failure(match (&panicked, source) {
                    (Some(line), _) => format!("Compilation failed: the compiler panicked: {line}"),
                    (None, Some(source)) => format!("The app's source could not be had: {source}"),
                    (None, None) => format!("Compilation failed (exit {code})"),
                }, held));
            }
            if run.spec.is_some() {
                return;
            }
            if held {
                post(Update::WatchAppDirs(relax_compiler::run::app_dirs(), *BUILD_START.lock().unwrap_or_else(|e| e.into_inner())));
                // (outside the run's lock: an `inputs` request asks `held` under the watcher's)
                drop(guard);
                relax_compiler::reload::inputs_wake();
                guard = state();
            }
            if !wait_for_retry(guard) {
                return;
            }
            post(Update::Begin);
        }
    }
}

/// A build that failed before the app started waits for the window's retry. True: it compiles
/// again. False: the run goes instead (the window closed, or a restart ended the run and its
/// next run is the retry: `next_run`).
fn wait_for_retry(mut guard: MutexGuard<'static, Option<Run>>) -> bool {
    while !QUIT.load(Ordering::Acquire) && !NEXT_RUN.load(Ordering::Acquire) && !guard.as_ref().is_some_and(|r| r.retry) {
        guard = RETRY.wait(guard).unwrap_or_else(|e| e.into_inner());
    }
    if QUIT.load(Ordering::Acquire) || NEXT_RUN.load(Ordering::Acquire) {
        return false;
    }
    if let Some(run) = guard.as_mut() {
        run.retry = false;
        run.initial_failed = false;
    }
    true
}

/// `quit` before the app answers it. The endpoint (and the startup line naming it) is the host's
/// from the run's start, and the app registers its own commands only once its main runs: a quit
/// sent right after that line, a cold start still compiling, was answered "unknown command" and
/// the app went on (a harness's hub ran on to its kill). Until the app has its `quit`, the host
/// ends the run as a SIGTERM does (quit_signal.rs): the quit write, then the app domain stops
/// with QUIT and the window closes. False once the app registered one: the app's own answers.
/// `quit native=1` asks the system's own quit instead (macOS: AppKit's `terminate:`, the path a
/// logout takes), as the app's endpoint does: a quit held for the sessions then reaches the run
/// that boots, as a logout's does.
fn host_quit(req: &makepad_remote::Req, out: &mut makepad_remote::Out) -> bool {
    if relax_compiler::inspect::program_provides("quit") {
        return false;
    }
    if req.get("native").is_some_and(|v| v != "0") {
        if makepad_hal::ask_native_quit() {
            out.line("{\"ok\":1,\"by\":\"host\",\"native\":1}");
        } else {
            out.err("native=1 needs AppKit's app, which an offscreen run (MAKEPAD_HIDE_WINDOWS on the default backend) does not start: MAKEPAD_HAL_BACKEND=metal keeps hidden AppKit windows");
        }
        return true;
    }
    relax_compiler::run::quit_requested();
    end_run("a remote quit before the app took commands");
    RETRY.notify_all();
    Hal::global().wake_session(HOST);
    out.line("{\"ok\":1,\"by\":\"host\"}");
    true
}

pub fn run(mut compile: Box<dyn FnMut() -> i32 + Send>) -> i32 {
    // Java owns Android's UI loop; this boot thread compiles and runs domain 0.
    if cfg!(target_os = "android") {
        // the APK's boot app is the window manager when the host was built `--privileged`
        let privileged = relax_runner::privileged();
        return makepad_hal::with_caps(makepad_hal::Caps { privileged }, || compile());
    }
    makepad_hal::expect_main_loop();
    *COMPILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(compile);
    // the app is a domain of this host: its platform installs no termination handler, so the
    // host answers SIGINT/SIGTERM/SIGHUP (quit_signal.rs): the cache's quit write, then the run
    // ends as closing its window ends it. Its worker thread (handle, name, result packet, closure)
    // waits for the whole run: it lives in the kept heap, not in the compiler generation the
    // settle swap destroys (it then faulted on its own packet as the signal woke it). Installed
    // before the compile thread starts: the run's endpoint (its discovery file, its startup line)
    // comes up on that thread, so a signal sent on seeing it is always this quit, never the
    // kernel's default end of the process (a harness's SIGTERM in the boot window: status 143,
    // no cleanup)
    relax_compiler::zone_alloc::kept_with(|| crate::quit_signal::install(|signal| {
        let _at_the_run = relax_compiler::run_threads::process_work();
        relax_compiler::run::quit_requested();
        end_run(&signal);
        RETRY.notify_all();
        Hal::global().wake_session(HOST);
    }));
    relax_compiler::inspect::register_host_inspect("quit", host_quit);
    start_compile_thread();
    {
        let _kept = relax_compiler::zone_alloc::kept();
        makepad_hal::run_main_loop();
    }
    quit_trace("the main loop returned");
    end_run("the window system's main loop returned");
    // (a window that never opened ran no pump to say so: a compile being prepared ends here too)
    relax_compiler::run::quitting();
    RETRY.notify_all();
    Hal::global().wake_session(HOST);
    let mut code = None;
    let thread = COMPILE_THREAD.lock().unwrap_or_else(|e| e.into_inner()).take();
    if thread.is_some_and(|thread| thread.join().is_err()) {
        quit_trace("the compile thread panicked");
        code = Some(101);
    }
    let pump = PUMP.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(pump) = pump {
        quit_trace("the compile thread joined");
        if pump.join().is_err() {
            code = code.or(Some(101));
        }
    }
    // Every way the run ends comes here (window close, a signal's quit, a failed boot, no window
    // backend) and the process exits right after: the HAL's driver threads stop and are joined
    // first. exit() runs the driver's exit handlers (NVIDIA's EGL teardown), and a Vulkan worker
    // still in vkQueueSubmit faulted inside it (a SIGSEGV at a SIGTERM mid-frame).
    quit_trace("before_exit");
    Hal::global().before_exit();
    quit_trace("the run ends");
    code.unwrap_or_else(|| EXIT.load(Ordering::Acquire))
}

/// The package's manifest, read once for its document and its identity.
type Manifest = Result<relax_compiler::toml::TomlDocument, String>;

fn manifest(package_dir: &str) -> Manifest {
    let manifest = format!("{package_dir}/Cargo.toml");
    let text =
        relax_compiler::vfs::read_to_string(&manifest).map_err(|e| format!("{manifest}: {e}"))?;
    relax_compiler::toml::parse_toml(&text).map_err(|e| e.to_string())
}

fn document(package_dir: &str, manifest: &Manifest) -> Result<Document, String> {
    let manifest = manifest.as_ref().map_err(String::clone)?;
    let Some(value) = manifest.get_path(&["package", "metadata", "makepad", "bootloader"]) else {
        // the binary's own document: embedded, never the source tree's copy
        return Ok(Document::bundled());
    };
    let relative = value
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("package.metadata.makepad.bootloader must name a Splash document")?;
    let path = PathBuf::from(package_dir).join(relative);
    let source = relax_compiler::vfs::read_to_string(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Document {
        path,
        source: source.into(),
        live: true,
    })
}

/// A bare window has no splash texture. Keep only the first available PNG
/// until it needs one, with the remaining choices in case it cannot decode.
#[derive(Clone)]
enum HostIcon {
    Pixels(Icon),
    Png(Vec<u8>, std::vec::IntoIter<PathBuf>),
}

impl HostIcon {
    fn install(self, host: &mut HostWindow, deferred: Option<&mut Deferred>) {
        if let Some(d) = deferred {
            d.icon = Some(self);
        } else if let Some(icon) = self.decode() {
            host.icon(icon);
        }
    }

    fn decode(self) -> Option<Icon> {
        match self {
            Self::Pixels(icon) => Some(icon),
            Self::Png(bytes, paths) => std::iter::once(bytes)
                .chain(paths.filter_map(|path| relax_compiler::vfs::read(path).ok()))
                .find_map(|png| Icon::decode(&png)),
        }
    }
}

fn identity(package: &str, package_dir: &str, manifest: &Manifest) -> (String, Option<HostIcon>) {
    let metadata = |path: &[&str]| {
        manifest
            .as_ref()
            .ok()?
            .get_path(path)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let name = metadata(&["package", "metadata", "makepad", "android", "label"])
        .or_else(|| metadata(&["package", "metadata", "makepad", "name"]))
        .or_else(|| metadata(&["package", "metadata", "makepad", "desktop", "name"]))
        .unwrap_or_else(|| package.to_owned());
    if std::env::var_os("MAKEPAD_NO_ICON").is_some() {
        return (name, None);
    }
    let root = PathBuf::from(package_dir);
    let mut paths = Vec::new();
    for path in [
        &["package", "metadata", "makepad", "icon"][..],
        &["package", "metadata", "makepad", "desktop", "icon"][..],
    ] {
        if let Some(path) = metadata(path) {
            paths.push(root.join(path));
        }
    }
    // The Android packager's launcher resources, then its existing desktop PNG
    // overrides/resources. A missing/unsupported icon never blocks boot.
    for density in ["xxxhdpi", "xxhdpi", "xhdpi", "hdpi", "mdpi"] {
        paths.push(root.join(format!(
            "resources/android/res/mipmap-{density}/ic_launcher.png"
        )));
    }
    for size in [256, 512, 128, 64, 1024, 32] {
        if let Some(path) = std::env::var_os(format!("MAKEPAD_APP_ICON_{size}")) {
            paths.push(PathBuf::from(path));
        }
        paths.push(root.join(format!("resources/icon_{size}.png")));
    }
    let mut paths = paths.into_iter();
    let bytes = paths.find_map(|path| relax_compiler::vfs::read(path).ok());
    let mut icon = bytes.map(|png| HostIcon::Png(png, paths));
    if !relax_compiler::run::is_warm_boot() {
        icon = icon.and_then(HostIcon::decode).map(HostIcon::Pixels);
    }
    (name, icon)
}

/// The HAL hosts domains, including programs that only use its codecs. The same metadata
/// that arms Relax's first-frame watch determines whether to make a load screen. The
/// resolved crate directories become available after build scripts, before loading crates.
fn presents() -> Option<bool> {
    // a launch linked from the pool: its seal says it, before any crate folder is known
    if let Some(presents) = relax_compiler::run::presents_hint() {
        return Some(presents);
    }
    let crates = relax_compiler::run::crate_dirs();
    (!crates.is_empty()).then(|| crates.iter().any(|(_, dir)| relax_compiler::unitgraph::presents(dir)))
}

/// Called after graph resolution, before build scripts or application sources; for an app's
/// start (`relax_compiler::run::cmd_run_app`) before its source too, with no `package_dir`: the
/// window then has the launch's title, and the package's own name, icon and document come with
/// the call after its graph.
pub fn open(package: &str, package_dir: &str) -> Result<(), String> {
    // JNI captures the Activity before compilation; the app opens the device when ready.
    if cfg!(target_os = "android") {
        return Ok(());
    }
    // the program's value alone: a compile that read it (`option_env!`), here or in the precompile
    // this run starts, would differ from one made before the window opened
    if !package.is_empty() {
        relax_compiler::zone_alloc::kept_with(|| relax_compiler::progenv::set_run_env(&[("MAKEPAD_APP_PACKAGE".into(), package.into())]));
    }
    if let Some(run) = state().as_mut() {
        if run.unnamed && !package_dir.is_empty() {
            run.unnamed = false;
            let _kept = relax_compiler::zone_alloc::kept();
            let manifest = manifest(package_dir);
            let (app, icon) = identity(package, package_dir, &manifest);
            post(Update::Identity(app, icon));
            match document(package_dir, &manifest) {
                Ok(document) if document.live => post(Update::Document(document)),
                Ok(_) => {}
                Err(e) => post(Update::Message(e)),
            }
        }
        return Ok(());
    }
    let _kept = relax_compiler::zone_alloc::kept();
    let hal = Hal::global();
    // launched for an agent (the one rule, makepad_remote::ask): no focus taken; an ordinary
    // launch with the endpoint on (MAKEPAD_REMOTE=local, the per-user setting) takes it as usual
    let remote = relax_compiler::inspect::remote_request() == makepad_remote::ask::Request::On;
    let flags = open_flags::RETAIN_WINDOWS
        | open_flags::HIDDEN_UNTIL_PRESENT
        | if remote { open_flags::NO_FOCUS } else { 0 };
    // Inside a makepad window manager the run is one of its windows: it is named by the app.
    #[cfg(target_os = "linux")]
    makepad_hal::wm_socket::set_client_name(package);
    // MAKEPAD_HAL_DPI: the scale of a hidden window, as for every app's (a hidden run's pixel
    // proof at a HiDPI screen's scale)
    let dpi_hint = std::env::var("MAKEPAD_HAL_DPI").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let opening = relax_compiler::clock::ms_since_process_start();
    let info = hal.open_host(&OpenReq::from_env(0, flags, dpi_hint));
    let device = relax_compiler::clock::ms_since_process_start();
    if info.backend == makepad_hal::backend_id::NONE {
        return Err("could not open the host HAL session".into());
    }
    let key = package
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ *b as u64).wrapping_mul(0x100000001b3)
        });
    let state_path = relax_compiler::dirs::relax_dir()
        .join("windows")
        .join(format!("{key:016x}.geom"));
    let remembered = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|s| {
            let values: Vec<f32> = s
                .split_whitespace()
                .map(str::parse)
                .collect::<Result<_, _>>()
                .ok()?;
            let g: [f32; 4] = values.try_into().ok()?;
            (g.iter().all(|v| v.is_finite()) && g[2] > 0.0 && g[3] > 0.0).then_some(g)
        });
    let geometry = remembered.unwrap_or([f32::NAN, f32::NAN, 1280.0, 800.0]);
    // `MAKEPAD_WINDOW=WxH@scale` sizes the app's first window, which adopts this one: it is made
    // at that size from the start, exactly, and the size is not kept for the next run
    let launch = launch_window(info.dpi);
    let geometry = launch.unwrap_or(geometry);
    // the window is remembered for the user's next run: not a launch size, nor a hidden run's
    // window, which nobody sized (a command-line app's hidden 320x200 opened the user's next run
    // at that size)
    let remember = launch.is_none() && !unseen();
    let progress = Progress::new(History::of_app(key));
    let unnamed = package_dir.is_empty();
    let manifest = if unnamed { Err(String::new()) } else { manifest(package_dir) };
    let document = if unnamed {
        Document::bundled()
    } else {
        document(package_dir, &manifest).unwrap_or_else(|e| {
            post(Update::Message(e));
            Document::bundled()
        })
    };
    let (ready, first) = std::sync::mpsc::sync_channel(1);
    *state() = Some(Run {
        window: Id::NONE,
        first: Some(first),
        spec: None,
        domain: 0,
        initial_failed: false,
        retry: false,
        unnamed,
    });
    run_state::set_observer(|event| {
        crate::sources::observe(&event);
        post(Update::Compiler(event));
    });
    relax_compiler::inspect::events::set_run_state_observer(panic_changed);
    let (app, icon) = if unnamed {
        (std::env::var("MAKEPAD_APP_TITLE").ok().filter(|t| !t.is_empty()).unwrap_or_else(|| package.to_owned()), None)
    } else {
        identity(package, package_dir, &manifest)
    };
    let initial = State {
        app,
        domain: "Compiling".into(),
        ..State::default()
    };
    let package_name = package.to_owned();
    let package_dir = PathBuf::from(package_dir);
    let watched_document = document.clone();
    *PUMP.lock().unwrap_or_else(|e| e.into_inner()) = Some(
        std::thread::Builder::new()
            .name("run-window".into())
            .stack_size(8 << 20)
            .spawn(move || {
                struct StopLoop;
                impl Drop for StopLoop {
                    fn drop(&mut self) {
                        quit_trace("the window pump ends: stop_main_loop");
                        end_run("the run window's thread ended");
                        // the run's code: a held quit (macOS) ends the process with it, not with 0
                        makepad_hal::stop_main_loop_with(EXIT.load(Ordering::Acquire));
                    }
                }
                let _stop = StopLoop;
                let _kept = relax_compiler::zone_alloc::kept();
                let mut host = HostWindow::new(info, initial.clone(), geometry);
                // Compiler events wake this session. Keep serving the HAL until the graph
                // arrives, or a build that couldn't produce it needs a diagnostic window.
                let show = loop {
                    if unnamed { break true; }
                    let finished = state().as_ref().is_none_or(|r| r.first.is_none());
                    if let Some(show) = presents() { break show; }
                    if finished { break !unseen(); }
                    if QUIT.load(Ordering::Acquire) || !host.turn(u64::MAX, false) {
                        return;
                    }
                };
                // A launch linked from the pool: the app presents within a few frames. Its window
                // opens bare, and the views come when the host has something of its own to show
                // (`Deferred`). A probed, dumped or restarted start shows them from its first frame.
                let bare = show
                    && !unnamed
                    && !host.dumping()
                    && relax_compiler::run::is_warm_boot()
                    && std::env::var_os("RELAX_BOOT_PROBE").is_none()
                    && relax_compiler::run_end::run_input("RELAX_RESTART_T0").is_none();
                let mut deferred = None;
                if bare {
                    host.open_window_bare(info, launch.is_some(), remembered.is_some());
                    deferred = host.window().map(|_| Deferred { info, document, icon: None, since: Instant::now(), started: None });
                    if std::env::var_os("RELAX_JIT_OBS").is_some() {
                        eprintln!("relax pool: host at ms opening={opening:.1} device={device:.1} window={:.1}",
                            relax_compiler::clock::ms_since_process_start());
                    }
                } else if show {
                    if let Err(error) = host.open_window(info, document, launch.is_some(), remembered.is_some()) {
                        let _ = ready.try_send(Err(error));
                        return;
                    }
                }
                relax_compiler::inspect::events::run_state_available(host.window().is_some() && !unseen());
                let environment = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or_default();
                host.environment(environment);
                if let Some(icon) = icon {
                    icon.install(&mut host, deferred.as_mut());
                }
                if remember && show {
                    let _ = GEOMETRY.set(state_path.clone());
                }
                pump(
                    host,
                    initial,
                    progress,
                    (remember && show).then_some(state_path),
                    package_name,
                    package_dir,
                    watched_document,
                    ready,
                    deferred,
                );
            })
            .map_err(|e| e.to_string())?,
    );
    if unnamed {
        finish_window()?;
    }
    Ok(())
}

/// Only the compiler waits. A launch record opens immediately, before it fetches source.
/// A package build can finish (or fail) before its progress has woken the window thread.
fn finish_window() -> Result<(), String> {
    let first = state().as_mut().and_then(|r| r.first.take());
    if let Some(first) = first {
        Hal::global().wake_session(HOST);
        first.recv().map_err(|e| e.to_string())??;
    }
    Ok(())
}

/// The boot window's geometry for `MAKEPAD_WINDOW=WxH@scale` (a replay's `RELAX_REPLAY_WINDOW`
/// first, as the app reads them): the native size that gives the app's
/// window a `W`x`H` layout at `scale` on a display running at `dpi` (the app's `--window` does the
/// same for a native launch: `makepad_platform::remote::app_clock::LaunchWindow::native_size`).
fn launch_window(dpi: f32) -> Option<[f32; 4]> {
    let value = std::env::var("RELAX_REPLAY_WINDOW").or_else(|_| std::env::var("MAKEPAD_WINDOW")).ok()?;
    let (size, scale) = value.split_once('@')?;
    let (w, h) = size.split_once('x')?;
    let [w, h, scale] = [w, h, scale].map(|v| v.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0));
    let dpi = if dpi.is_finite() && dpi > 0.0 { dpi } else { 1.0 };
    let scale = scale?;
    Some([f32::NAN, f32::NAN, w? * scale / dpi, h? * scale / dpi])
}

pub fn start(spec: AppSpec) -> Result<(), String> {
    // A window opened before the graph (an app launch or a retry) may have nothing
    // to hand off to. Platform programs have their own quiet-main watch (batch).
    let already_open = state().as_ref().is_some_and(|r| r.first.is_none() && !r.window.is_none());
    if already_open && presents() == Some(false) {
        batch();
    }
    finish_window()?;
    let _kept = relax_compiler::zone_alloc::kept();
    // the spec is built by the boot in the compiler phase; the run state keeps it for the whole run
    let spec = spec.clone();
    if QUIT.load(Ordering::Acquire) {
        return Err("run closed during compilation".into());
    }
    let launch =
        Hal::global().with_world(|w| w.start_domain(HOST, 0, spec.package.clone(), String::new()));
    {
        let mut state = state();
        let r = state.as_mut().ok_or("no host window")?;
        r.domain = launch.domain;
        r.spec = Some(spec);
    }
    relax_compiler::run::set_app_domain(launch.domain);
    crate::hal_host::start(launch)
}

/// The program went quiet without starting an app (`MainHost::batch`).
pub fn batch() {
    post(Update::Batch);
}

/// What an app's start does before its compile (`MainHost::status`).
pub fn status(text: &str) {
    post(Update::Status(text.to_string()));
}

pub fn spec(id: u32) -> Option<AppSpec> {
    state()
        .as_ref()
        .filter(|r| r.domain == id)
        .and_then(|r| r.spec.clone())
}

/// Where the run window's geometry is remembered (the app's next run, and a restart, opens there);
/// unset for a launch size (`MAKEPAD_WINDOW`) and a hidden run.
static GEOMETRY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// The restart itself has begun: the window goes to the start screen.
static LEAVING: AtomicBool = AtomicBool::new(false);
/// The app has the window (the pump's `lent_to_app`). False before its first frame and between
/// runs: the window then shows the boot field or a halted view of the run's own, never the app.
static LENT_TO_APP: AtomicBool = AtomicBool::new(false);
/// The window shows the start screen (or cannot): the restart goes on.
static LEFT: (std::sync::Mutex<bool>, std::sync::Condvar) = (std::sync::Mutex::new(false), std::sync::Condvar::new());
/// The app's content fades to the start screen in this time, and in from it.
const VEIL_IN: Duration = Duration::from_millis(250);
const VEIL_OUT: Duration = Duration::from_millis(500);
/// A restarted run whose window went to the start screen before the restart: "1".
const RESTART_SCREEN: &str = "RELAX_RESTART_SCREEN";

/// The restart itself begins (on the thread that restarts, the run's end still to do): the app's
/// content fades to the start screen in the same window; this returns when it covers the app. A
/// window that cannot show it (none yet, a panel over it, its loop gone) never holds up the restart.
pub fn restart_begins() {
    // (an edit's restart keeps the app's last frame on the window until the new one replaces it;
    // a run that failed its app check leaves none up looking alive)
    if !(relax_compiler::reload::relaunch_asked() || relax_compiler::run_end::check_failing()) || state().is_none() {
        return;
    }
    *LEFT.0.lock().unwrap_or_else(|e| e.into_inner()) = false;
    LEAVING.store(true, Ordering::SeqCst);
    Hal::global().wake_session(HOST);
    // no app content to cover (a click in the update view before the app started, a failed
    // boot's restart): the window shows the run's own screen already, and the next run goes on
    // from the start screen all the same (LEAVING). Nothing to wait for.
    if !LENT_TO_APP.load(Ordering::Acquire) {
        return;
    }
    let left = LEFT.0.lock().unwrap_or_else(|e| e.into_inner());
    let _ = LEFT.1.wait_timeout_while(left, VEIL_IN * 3, |left| !*left);
}

/// The loader's own update for the run's window, from `reload::host`'s state alone (locks, no
/// file or process: it is read on the UI thread each turn). `clicked`: the restart was asked
/// for and the worker has yet to start its build.
fn host_update_snapshot(clicked: bool) -> HostUpdate {
    use relax_compiler::reload::host;
    let (phase, since, cannot_build, confined) = host::ui_phase();
    let progress = host::build_progress();
    let building = HostUpdate {
        phase: HostUpdatePhase::Building,
        done: progress.done,
        total: progress.total,
        building: progress.building,
        waiting: progress.waiting,
        elapsed_secs: since.as_secs(),
        detail: String::new(),
    };
    match phase {
        host::Phase::Building => building,
        _ if cannot_build || confined => {
            let reason = host::cannot_build_reason();
            let by_hand = relax_compiler::srchash::rebuild_command(&relax_compiler::srchash::args_lossy());
            let detail = if reason.is_empty() {
                format!("This Relax Compiler cannot rebuild itself · rebuild it by hand: {by_hand}")
            } else {
                format!("This Relax Compiler cannot rebuild itself ({reason}) · rebuild it by hand: {by_hand}")
            };
            HostUpdate { phase: HostUpdatePhase::CannotBuild, detail, ..HostUpdate::default() }
        }
        host::Phase::Idle if clicked => HostUpdate { elapsed_secs: 0, ..building },
        host::Phase::Restarting => HostUpdate { phase: HostUpdatePhase::Restarting, elapsed_secs: since.as_secs(), ..HostUpdate::default() },
        host::Phase::Failed => {
            let detail = host::failure().lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string();
            HostUpdate { phase: HostUpdatePhase::Failed, detail, ..HostUpdate::default() }
        }
        host::Phase::Idle => HostUpdate::default(),
    }
}

/// The rect the run remembers for its window: the one it has while restored. A fullscreen,
/// maximised or minimised window's rect is the screen's, not the person's place.
fn remembered_rect(geom: [f32; 4], state: u32) -> Option<[f32; 4]> {
    (state == window_state::RESTORE && geom.iter().all(|v| v.is_finite()) && geom[2] > 0.0 && geom[3] > 0.0)
        .then_some(geom)
}

/// Right before the exec restart (relax_compiler::reload::set_before_exec): the restarted run
/// opens its window exactly where this one is -- the geometry is written now, not once it held
/// still; a window that is not restored leaves the windowed rect saved before -- and keeps the
/// window manager's window (Linux) or its place in the window stacking and the focus (macOS,
/// makepad_hal::restack_handover). Returns the environment for the new image. (Windows: the
/// restarted run is a new process, which only opens its window there.)
#[cfg(any(unix, windows))]
pub fn prepare_exec() -> Vec<(String, String)> {
    let window = state().as_ref().map(|r| r.window).filter(|w| !w.is_none());
    if let (Some(window), Some(path)) = (window, GEOMETRY.get()) {
        let geom = Hal::global().with_world(|w| {
            w.session(HOST)
                .and_then(|s| s.windows.get(HOST, window).ok())
                .and_then(|w| remembered_rect(w.val.geom, w.val.state))
        });
        if let Some(g) = geom {
            if let Err(e) = crate::boot_progress::save(path, &format!("{} {} {} {}\n", g[0], g[1], g[2], g[3])) {
                eprintln!("makepad: cannot remember {}: {e}", path.display());
            }
        }
    }
    #[allow(unused_mut)]
    let mut env = Vec::new();
    #[cfg(target_os = "linux")]
    env.extend(makepad_hal::wm_prepare_exec());
    #[cfg(target_os = "macos")]
    env.extend(makepad_hal::restack_handover());
    // the window went to the start screen, or never left it for an app: the new run goes on from
    // it (it has no app frame to keep up while it compiles)
    let start_screen = LEAVING.load(Ordering::SeqCst) || !LENT_TO_APP.load(Ordering::Acquire);
    env.push((RESTART_SCREEN.to_string(), if start_screen { "1" } else { "0" }.to_string()));
    env
}

/// The exec after [`prepare_exec`] failed: the window manager's connection is this process's again.
#[cfg(any(unix, windows))]
pub fn undo_exec() {
    #[cfg(target_os = "linux")]
    makepad_hal::wm_undo_exec();
    // the app stays: the window goes back to it
    LEAVING.store(false, Ordering::SeqCst);
    Hal::global().wake_session(HOST);
}

pub fn observe(id: u32, next: &DomainState) {
    crate::sources::observe_domain(id, next);
    if state().as_ref().is_some_and(|r| r.domain == id) {
        if matches!(next, DomainState::Running) && relax_compiler::run::is_warm_boot()
            && std::env::var_os("RELAX_JIT_OBS").is_some() {
            eprintln!("relax pool: host at ms domain={:.1}", relax_compiler::clock::ms_since_process_start());
        }
        post(Update::Domain(next.clone()));
    }
}

/// A click on the ring's dot, for the log's line of who asked for the restart: how long the dot
/// had shown and that the press began on it (the only press the dot takes), and whether the remote
/// endpoint fed it rather than a person (`input::MOD_INJECTED`).
fn dot_click(injected: bool, shown: Duration) -> String {
    let by = if injected { "a click the remote endpoint injected on the ring's dot (Update ready), no person's" } else { "a click on the ring's dot (Update ready)" };
    format!("{by}, pressed on the dot itself {:.1} s after it showed", shown.as_secs_f64())
}

/// The run window's Restart: a build that failed before the app started compiles again; a crashed
/// app's next run starts; a running app restarts as `session relaunch` does (with its state when
/// it restarts itself).
fn retry(crashed: bool, keyed: bool) -> Result<(), String> {
    if retry_failed_build()? {
        return Ok(());
    }
    if crashed {
        return relax_compiler::reload::restart_run("restart after the app crashed");
    }
    relax_compiler::reload::relaunch_pending(if keyed { "the R key in the run window" } else { "a click on the run window's Restart" }, false).map(|_| ())
}

/// A build that failed before the app started compiles again (true: no app runs, nothing of it to
/// keep). False: the app started. Err: it has not started yet.
fn retry_failed_build() -> Result<bool, String> {
    let mut guard = state();
    let r = guard.as_mut().ok_or("no run window")?;
    if r.initial_failed {
        // (its boot is due from here: a restart asked meanwhile waits for it)
        relax_compiler::run::boot_begins();
        r.retry = true;
        RETRY.notify_one();
        return Ok(true);
    }
    if r.domain == 0 {
        return Err("the app has not started yet".into());
    }
    Ok(false)
}

/// What a change of the sources did while the window shows a failure.
#[derive(Debug, PartialEq, Eq)]
enum AfterFailure {
    /// the build that failed before the app started compiles again
    Rebuild,
    /// the app crashed: its next run is offered (Restart), not started
    Offered,
}

/// The sources changed while the window shows a failure. A build that failed before the app
/// started compiles again. A crashed app waits for the person's Restart (the window's, the WM's
/// toast, `session relaunch`): offered, never started on its own -- a landing changes the sources
/// as a save does.
fn sources_changed_after_failure() -> Result<AfterFailure, String> {
    if retry_failed_build()? {
        return Ok(AfterFailure::Rebuild);
    }
    relax_compiler::reload::offer_restart_after_crash();
    Ok(AfterFailure::Offered)
}

/// When the build of the run going now began (`compile_runs`), and of the run that ended in place
/// until the next one's begins: a failure holds the host with it, and a save after it is one that
/// build did not read.
static BUILD_START: Mutex<Option<SystemTime>> = Mutex::new(None);

/// The source watcher's roots: the package, the live document's folder outside it, and after a
/// failed app check the folders of the app's other crates (`run_end::take_check_failure`), so a fix
/// saved in any of them starts the next run. A folder inside another root is that root's.
fn watch_roots(package_dir: &Path, document_path: &Path, app_dirs: Vec<PathBuf>) -> Vec<WatchRoot> {
    let mut roots = Vec::new();
    if package_dir.is_dir() {
        roots.push(WatchRoot {
            mount: "run".into(),
            path: package_dir.into(),
        });
    }
    if let Some(parent) = document_path
        .parent()
        .filter(|p| p.is_dir() && !document_path.starts_with(package_dir))
    {
        roots.push(WatchRoot {
            mount: "boot".into(),
            path: parent.into(),
        });
    }
    for (i, path) in app_dirs.into_iter().enumerate() {
        if roots.iter().any(|r| path.starts_with(&r.path)) || !path.is_dir() {
            continue;
        }
        roots.retain(|r| !r.path.starts_with(&path));
        roots.push(WatchRoot { mount: format!("app-{i}"), path });
    }
    roots
}

/// The run's source watcher, on a thread of its own: FSEvents can take seconds to start or stop
/// a stream while fseventsd is busy, and the quit waits for the action worker (its pending
/// saves), never for this thread, which ends with the process.
fn watch_sources(requests: std::sync::mpsc::Receiver<(Vec<PathBuf>, Option<SystemTime>)>, package_dir: PathBuf, document: Document) {
    let _kept = relax_compiler::zone_alloc::kept();
    // only a package's own document is watched (the bundled one is the binary's)
    let document_path = if document.live { document.path } else { PathBuf::new() };
    let contents = std::sync::Arc::new(Mutex::new(document.source));
    let start_watcher = |dirs| {
        let roots = watch_roots(&package_dir, &document_path, dirs);
        if roots.is_empty() { return None; }
        let document_path = document_path.clone();
        let contents = contents.clone();
        FileSystemWatcher::start(roots, move |event| {
            // Watch roots catch atomic saves and backend rescan notifications too.
            if !document_path.as_os_str().is_empty() && (event.path == document_path || event.path.is_dir()) {
                match relax_compiler::vfs::read_to_string(&document_path) {
                    Ok(source) => {
                        let source: std::sync::Arc<str> = source.into();
                        let mut old = contents.lock().unwrap_or_else(|e| e.into_inner());
                        if *old != source {
                            *old = source.clone();
                            drop(old);
                            post(Update::Document(Document {
                                path: document_path.clone(),
                                source,
                                live: true,
                            }));
                        }
                    }
                    Err(error) => post(Update::Message(format!(
                        "{}: {error}",
                        document_path.display()
                    ))),
                }
            }
            if event.path.is_dir()
                || matches!(
                    event.path.extension().and_then(|e| e.to_str()),
                    Some("rs" | "toml")
                )
            {
                post(Update::SourcesChanged);
            }
        })
        .map_err(|e| eprintln!("makepad: run source watcher: {e}"))
        .ok()
    };
    let mut _watcher = start_watcher(Vec::new());
    for (dirs, since) in requests {
        // set_roots emits a rescan for each directory, which would retry without a save.
        let roots = watch_roots(&package_dir, &document_path, dirs.clone());
        if let Some(next) = start_watcher(dirs) {
            _watcher = Some(next);
            // a save between the failed build's read of its sources and this watcher is
            // nobody's: the old watcher never covered the app's other crates. One walk
            // of the roots (this thread's, never the UI's) finds it, and the retry path
            // takes it from there. The save the build did read may be found too: that
            // costs one retry, which fails the same way, holds again with a newer
            // `since` and finds nothing newer.
            if since.is_some_and(|since| changed_since(&roots, since)) {
                post(Update::SourcesChanged);
            }
        }
    }
}

fn work(rx: std::sync::mpsc::Receiver<Work>, package_dir: PathBuf, document: Document) {
    let _kept = relax_compiler::zone_alloc::kept();
    let (watch, requests) = std::sync::mpsc::channel();
    if let Err(e) = std::thread::Builder::new()
        .name("run-source-watch".into())
        .spawn(move || watch_sources(requests, package_dir, document))
    {
        eprintln!("makepad: run source watcher: {e}");
    }
    let mut editor = crate::boot_editor::Editor::new();
    loop {
        for error in editor.poll() {
            post(Update::Message(error));
        }
        // the Studio connection is polled every 100 ms while there is one; without it the
        // worker sleeps until there is work
        let work = if editor.has_network() {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(work) => work,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(work) => work,
                Err(_) => break,
            }
        };
        match work {
            Work::WatchAppDirs(dirs, since) => {
                let _ = watch.send((dirs, since));
            }
            Work::Save(path, text) => {
                if let Err(e) = crate::boot_progress::save(&path, &text) {
                    eprintln!("makepad: cannot remember {}: {e}", path.display());
                }
            }
            // the waiting edits stay noted until a run loads them (`domain_loaded`, or the new
            // process): the app may postpone the restart (unsaved work), a rebuild may come first
            Work::Relaunch(who) => {
                if let Err(e) = relax_compiler::reload::relaunch_pending(&who, false) {
                    if who == crate::sources::RELAUNCH_REASON { crate::sources::restart_failed(&e); }
                    post(Update::Message(e));
                }
                post(Update::Relaunched);
            }
            Work::OpenFile { file, line, col } => {
                if let Err(error) = editor.open_file(file, line, col) {
                    post(Update::Message(error));
                }
            }
            Work::Resume {
                panic,
                choice,
                value,
            } if choice == "restart-state" => {
                let _ = value;
                // the parked thread stays parked; the app restarts with its state at its safe
                // point (its UI thread is free) and the old run's parked threads go with it
                if let Err(e) = relax_compiler::reload::restart_with_state(format!("a restart after the panic {panic}")) {
                    post(Update::Message(e));
                }
                panic_changed();
            }
            Work::Resume {
                panic,
                choice,
                value,
            } => {
                // Reuse inspect's validation and its domain-restart / restartable-fn logic.
                let reply = makepad_remote::cmd::answer(
                    relax_compiler::inspect::events::cmd_resume,
                    &format!("resume {panic} {choice} {value}"),
                );
                for line in reply.split(|b| *b == b'\n') {
                    if let Ok(json) = relax_compiler::json::parse(line) {
                        if let Some(error) = json.get("err") {
                            post(Update::Message(error.str().into()));
                        }
                    }
                }
                panic_changed();
            }
        }
    }
}

fn parked(domain: u32) -> Option<Option<ParkedPanic>> {
    for event in relax_compiler::inspect::events::parked_events(domain)? {
        let Ok(json) = relax_compiler::json::parse(event.as_bytes()) else {
            continue;
        };
        let Some(id) = json.get("id") else { continue };
        let id = id.str().to_string();
        let offered: Vec<String> = json
            .get("more")
            .map(|j| j.arr())
            .unwrap_or(&[])
            .iter()
            .filter_map(|j| {
                let mut words = j.str().split_whitespace();
                (words.next() == Some("resume") && words.next() == Some(id.as_str()))
                    .then(|| words.next().map(str::to_string))
                    .flatten()
            })
            .collect();
        let thread = json.get("thread").map_or("", |j| j.str()).to_string();
        return Some(Some(ParkedPanic {
            id,
            message: json.get("message").map_or("", |j| j.str()).into(),
            location: json.get("location").map_or("", |j| j.str()).into(),
            choices: view_choices(&offered, thread == "main"),
            keeps_state: thread != "main" && relax_compiler::reload::restart_keeps_state(),
            thread,
            stale: json.get("kind").is_some_and(|k| k.str() == "stale access"),
        }));
    }
    Some(None)
}

/// The choices the paused view offers, first the one it leads with. A retry reruns the frame
/// that panicked; on another thread than the UI's the work it belonged to (a job, a pool task)
/// is not waiting for it, so a worker's panic leads with a restart and the unwind (the thread's
/// own catch boundary runs the app's failure path) and offers no retry.
fn view_choices(offered: &[String], main: bool) -> Vec<String> {
    let order: &[&str] = if main { &["retry", "restart", "panic", "return", "stop"] } else { &["restart", "panic", "return", "stop"] };
    order.iter().filter(|c| offered.iter().any(|o| o == *c)).map(|c| c.to_string()).collect()
}

impl Work {
    /// What the work is, for the log.
    fn kind(&self) -> String {
        match self {
            Work::WatchAppDirs(..) => "a source watcher update".into(),
            Work::Save(path, _) => format!("a save of {}", path.display()),
            Work::OpenFile { .. } => "an open-file request".into(),
            Work::Resume { .. } => "a resume".into(),
            Work::Relaunch(_) => "a restart".into(),
        }
    }
}

fn enqueue(queue: &mut VecDeque<Work>, work: Work) {
    // Geometry/timings are snapshots; a pending write of the same path can take
    // the newer value. User actions retain their order and are never dropped.
    match &work {
        Work::Save(path, text) => {
            for pending in queue.iter_mut().rev() {
                match pending {
                    Work::Save(old_path, old_text) if old_path == path => {
                        old_text.clone_from(text);
                        return;
                    }
                    _ => {}
                }
            }
        }
        Work::Resume { .. } | Work::OpenFile { .. } | Work::Relaunch(_) | Work::WatchAppDirs(..) => {}
    }
    queue.push_back(work);
}

/// What became of the run's window when the run let it go ([`close_run_window`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WindowGone {
    Closed,
    /// a WM's tile, which cannot close without ending the process
    Tile,
    /// lent to the app, which draws in it: the app's window now
    Apps,
}

/// The run's window goes and the run stays (`Boot::close_window`), for `why`, said in the log:
/// from here on the run is one without a window: nobody answers a parked panic from it, and a
/// failure ends the run. A WM's tile stays, and so does a window lent to the app: only the app
/// or the person closes the window the app draws in. (A program the run took for a batch program
/// lost the window it drew in, and with its last window it ended: Scope, 28-109 s after each
/// start, 11-06.)
fn close_run_window(host: &mut HostWindow, why: &str) -> WindowGone {
    let lent = host.window().is_some_and(|window| {
        Hal::global().with_world(|w| w.session(HOST).and_then(|s| s.windows.get(HOST, window).ok()).is_some_and(|e| e.lent_to != 0))
    });
    if lent {
        eprintln!("relax: the run's window stays ({why}): the app draws in it");
        return WindowGone::Apps;
    }
    if !host.close_window() {
        host.hide_window(true);
        return WindowGone::Tile;
    }
    eprintln!("relax: the run's window closes: {why}");
    relax_compiler::inspect::events::run_state_available(false);
    if let Some(r) = state().as_mut() {
        r.window = Id::NONE;
    }
    WindowGone::Closed
}

/// What a window opened bare still lacks (`HostWindow::open_renderer`), and since when.
struct Deferred {
    info: makepad_hal::HalInfo,
    document: Document,
    icon: Option<HostIcon>,
    since: Instant,
    /// when the linked app's domain started running: the link has handed off
    started: Option<Instant>,
}

impl Deferred {
    /// Until the app's first present (`booting`) the window stays bare: its views compile the
    /// load screen's shaders under the HAL's lock, which the link's hand-off and the app's first
    /// frame then wait on (Metal: 0.6-0.8 s). They come for a stall only: a frontend load the app
    /// waits on (`loading`), or a link or an app start past its bound.
    fn document_due(&self, booting: bool, loading: bool) -> bool {
        if !booting {
            return self.document.live;
        }
        loading || match self.started {
            None => self.since.elapsed() >= WARM_LINK_STALL,
            Some(at) => at.elapsed() >= WARM_START_STALL,
        }
    }

    /// Upload the host program when it first has a view to show. A restart
    /// that uses the badge layer waits for the program's shaders to be ready.
    fn open(self, host: &mut HostWindow) -> bool {
        if let Err(error) = host.open_renderer(self.info, self.document) {
            eprintln!("relax: the run window's views: {error}");
            return false;
        }
        if let Some(icon) = self.icon { icon.install(host, None); }
        self.info.flags & makepad_hal::info_flags::WINDOW_BADGES != 0
    }
}

/// How long a linked launch's link has, from its bare window, before the load screen comes.
const WARM_LINK_STALL: Duration = Duration::from_millis(1000);
/// How long a linked app has, from its domain's start, for its first present before the load
/// screen comes.
const WARM_START_STALL: Duration = Duration::from_millis(1000);

/// The app waits on a frontend load (a restore for a cold miss): seconds, the load screen's.
fn frontend_loading() -> bool {
    relax_compiler::postframe::hydrate_status()
        .is_some_and(|s| s.urgent || s.state == relax_compiler::jit::HydrateState::Hydrating)
}

fn pump(
    mut host: HostWindow,
    mut data: State,
    mut progress: Progress,
    geometry_path: Option<PathBuf>,
    package_name: String,
    package_dir: PathBuf,
    document: Document,
    ready: std::sync::mpsc::SyncSender<Result<(), String>>,
    mut deferred: Option<Deferred>,
) {
    let hal = Hal::global();
    let mut has_window = host.window().is_some();
    let unseen = unseen();
    let mut probe = crate::boot_probe::Probe::from_env(has_window);
    if probe.is_some() {
        host.measure_input();
    }
    // A run after a restart (a restart in this process keeps the window: `Update::NextRun`; a process
    // restarted into a rebuilt makepad, reload_host) draws nothing of its own while it compiles: the
    // app's last frame stays until the new one replaces it, with no flash of another picture. A
    // failure, a parked thread or an offered update still shows. So its compile does not wait for
    // the window's first present (there is none before the app's): the window is open now. A restart
    // the person asked for went to the start screen first (`restart_begins`): that run shows it
    // from its first frame, as a first start does.
    let restart_t0 = relax_compiler::run_end::run_input("RELAX_RESTART_T0").is_some();
    let mut restarted = restart_t0 && std::env::var_os(RESTART_SCREEN).is_none_or(|v| v != "1");
    if !restarted && restart_t0 {
        host.continues_start_screen();
    }
    // (a bare window draws nothing either: the app's start does not wait for a present of it)
    let mut ready = if has_window && !restarted && deferred.is_none() {
        Some(ready)
    } else {
        let _ = ready.try_send(Ok(()));
        None
    };
    // The bare window can already be lent while the host prepares its own actions.
    let mut ai_watch = AiStatusWatch::new(&package_name, &data.app, &package_dir);
    let (send, recv) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::Builder::new()
        .name("run-run-actions".into())
        .spawn(move || work(recv, package_dir, document))
        .expect("run action worker");
    let mut work_pending = VecDeque::new();
    let mut work_full = false;
    let mut selected = 0usize;
    let mut input = crate::boot_input::Input::default();
    let mut return_entry: Option<(String, String)> = None;
    // A linked launch opens this window alongside the linker, before the cache
    // is confirmed warm. A miss goes through the normal compiler phases.
    if relax_compiler::run::is_warm_boot() {
        progress.phase(Phase::Link);
        data.phase = Phase::Link;
    }
    let mut failed = false;
    let mut patch_notice: Option<String> = None;
    let mut action_failed = false;
    let mut update_ready = false;
    // the update view's Restart was taken and the worker has yet to start the build
    let mut update_clicked = false;
    // a cold boot rebuilds the loader by itself: the boot field stays, saying how far it is
    let mut boot_updating = false;
    LENT_TO_APP.store(false, Ordering::Release);
    let mut overlay_dismissed = false;
    let mut active = true;
    let mut diagnostics = Vec::new();
    let mut diagnostic_keys = HashSet::new();
    let mut diagnostics_dirty = true;
    let mut document_errors = Vec::new();
    let mut saved_geometry = None;
    // the geometry last seen and since when: saved once it has held still (not every frame of
    // a drag, a resize or a window animation, which kept the action worker full)
    let mut settling_geometry: Option<([f32; 4], Instant)> = None;
    let mut next_frame = Instant::now();
    let mut dirty = true;
    let mut stage = Stage::Running;
    // the ring's dot was clicked: it answers at once, before the worker has taken the request
    let mut ring_clicked = false;
    // when the app began to fade to the start screen, and in from it
    let mut leave_at: Option<Instant> = None;
    let mut arrive_at: Option<Instant> = None;
    let mut opening_badges = false;
    let mut dot_noted = None;
    let ring = ring_on();
    // A dump-only preview: after the running app's first half second, show a UI wait's look
    // for three seconds and fade it out. No synthetic JIT wait or input change. Works hidden
    // even with the ring disabled: RELAX_WAIT_PREVIEW=1.
    let wait_preview = host.dumping() && std::env::var_os("RELAX_WAIT_PREVIEW").is_some();
    let mut wait_preview_at: Option<Instant> = None;
    // the run's inspect view (the halted view over the app without a stop): opened by
    // `makepad inspect <app> session view open` (the JIT ring is display only)
    let mut inspect_open = false;
    // what the view over the app showed last (its `session view` answer and the log line)
    let mut view_shown: Option<String> = None;
    // a WM's tile hidden for a tray app (`Boot::hide_window`): back once it has something to show
    let mut window_hidden = false;
    relax_compiler::inspect::run_view::set_wake(|| Hal::global().wake_session(HOST));
    let mut warm_up_at: Option<Instant> = None;
    // a sustained UI wait's look over the app came on at (the log says how long it stayed)
    let mut wait_at: Option<Instant> = None;
    // RELAX_POSTFRAME_LOG (the responsiveness trace): the JIT ring's UI blocks too
    let mut watch = Watch::new(std::env::var_os("RELAX_POSTFRAME_LOG").is_some());
    relax_compiler::postframe::on_ui_wait(ui_wait_began);
    // (it is at the run's state except while it waits for the window)
    let mut gate = Some(relax_compiler::run_threads::process_work());
    loop {
        let (domain, window, initial_failed) = {
            let guard = state();
            let r = guard.as_ref().expect("host run");
            (r.domain, r.window, r.initial_failed)
        };
        if (unseen || !has_window) && relax_compiler::hot_failure::has_error() {
            EXIT.store(makepad_remote::hot::JIT_ERROR_EXIT, Ordering::Release);
            end_run("a Relax error that no window shows");
        }
        if let Some(probe) = &mut probe {
            probe.turn(active, &data);
        }
        if QUIT.load(Ordering::Acquire) {
            break;
        }
        let mut batch = false;
        let updates = std::mem::take(&mut *UPDATES.lock().unwrap_or_else(|e| e.into_inner()));
        for update in updates {
            dirty = true;
            match update {
                Update::NextRun { start_screen } => {
                    restarted = !start_screen;
                    if start_screen {
                        host.continues_start_screen();
                    }
                    ring_clicked = false;
                    leave_at = None;
                    arrive_at = None;
                    inspect_open = false;
                    view_shown = None;
                    LENT_TO_APP.store(false, Ordering::Release);
                }
                Update::Begin => {
                    stage = Stage::Running;
                    progress.reset();
                    data.phase = Phase::Resolve;
                    data.done = None;
                    data.total = None;
                    data.current.clear();
                    data.warm = false;
                    data.checked_bodies = 0;
                    data.elapsed = 0.0;
                    data.completed_weight = 0.0;
                    data.phase_elapsed = 0.0;
                    data.parked = None;
                    data.domain = "Compiling".into();
                    diagnostics.clear();
                    diagnostic_keys.clear();
                    diagnostics_dirty = true;
                    failed = false;
                    patch_notice = None;
                    action_failed = false;
                    update_ready = false;
                    update_clicked = false;
                    boot_updating = false;
                    overlay_dismissed = false;
                    active = true;
                }
                Update::Failure(message, holds) if !has_window || (unseen && !holds && !relax_compiler::run::edits_pushed()) => {
                    if relax_compiler::hot_failure::recovering() {
                        relax_compiler::hot_failure::restart_failed(&message);
                        continue;
                    }
                    // No window shows this failure and nobody can retry from it (a backend without
                    // a shader dialect: headless, a plain program; or a hidden window, which nobody
                    // sees (MAKEPAD_HIDE_WINDOWS)): the run ends with it. A program that panicked
                    // in main used to leave the process running until it was killed. A build the
                    // compile thread holds for a fix (`holds`: a hidden run after a relaunch or a
                    // restart, whose client sends the fix) is not ended here; a crash still is.
                    eprintln!("makepad: {message}");
                    let code = relax_compiler::hot_failure::verdict(101).code();
                    let _ = EXIT.compare_exchange(0, code, Ordering::AcqRel, Ordering::Acquire);
                    end_run("its failure (above) has no window to show it");
                }
                Update::Failure(message, _) => {
                    // a hidden live session whose edits a client pushes, or that a relaunch started, holds here as a window does,
                    // for that client's fix and its `session relaunch`; the client reads the log
                    if unseen {
                        eprintln!("makepad: {message}");
                    }
                    diagnostics.push(Diagnostic::new("run", "", 0, 0, message));
                    diagnostics_dirty = true;
                    failed = true;
                    active = false;
                    data.domain = "Boot failed".into();
                }
                // the errors themselves came as the check's diagnostics; no previous code runs
                Update::CheckFailed(message, dirs, since) => {
                    enqueue(&mut work_pending, Work::WatchAppDirs(dirs, since));
                    diagnostics.push(Diagnostic::new("run", "", 0, 0, message));
                    diagnostics_dirty = true;
                    failed = true;
                    active = false;
                    patch_notice = None;
                    data.domain = "Boot failed".into();
                }
                Update::WatchAppDirs(dirs, since) => {
                    if !dirs.is_empty() {
                        enqueue(&mut work_pending, Work::WatchAppDirs(dirs, since));
                    }
                }
                Update::Relaunched => {
                    ring_clicked = false;
                    // (the worker took the click: the build's own phase says the rest)
                    update_clicked = false;
                }
                Update::Message(message) => {
                    diagnostics.push(Diagnostic::new("run", "", 0, 0, message));
                    diagnostics_dirty = true;
                    overlay_dismissed = false;
                    action_failed = true;
                }
                Update::Batch => batch = true,
                Update::Document(document) => match &mut deferred {
                    Some(d) => d.document = document,
                    None => host.reload(document),
                },
                Update::Status(text) => {
                    data.domain = text;
                    data.current.clear();
                }
                Update::Identity(app, icon) => {
                    ai_watch.add_app_alias(&app);
                    data.app = app;
                    if let Some(icon) = icon {
                        icon.install(&mut host, deferred.as_mut());
                    }
                }
                Update::Environment(environment) => host.environment(environment),
                Update::SourcesChanged if failed => match sources_changed_after_failure() {
                    Ok(AfterFailure::Rebuild) => failed = false,
                    Ok(AfterFailure::Offered) => data.domain = "Boot failed · sources changed: Restart".into(),
                    Err(e) => post(Update::Message(e)),
                },
                Update::SourcesChanged => {}
                Update::Domain(next) => match next {
                    DomainState::Compiling(name) => {
                        let phase = match name.as_str() {
                            "loading crates" | "load" => Phase::Parse,
                            "collect" | "checking tests" => Phase::Typecheck,
                            "link" => Phase::Link,
                            "main" => Phase::Codegen,
                            _ => Phase::Resolve,
                        };
                        progress.phase(phase);
                        data.phase = phase;
                        data.done = None;
                        data.total = None;
                        data.current.clear();
                        data.domain = "Compiling".into();
                    }
                    DomainState::Running if !has_window || window_hidden => {
                        active = false;
                        data.domain = "Running".into();
                    }
                    DomainState::Running => {
                        if let Some(d) = &mut deferred {
                            d.started.get_or_insert_with(Instant::now);
                        }
                        data.domain = "Starting".into();
                        progress.phase(Phase::FirstFrame);
                        data.phase = Phase::FirstFrame;
                        data.done = None;
                        data.total = None;
                    }
                    // main returned or the program called exit: the process ends with its code,
                    // as a rustc build's does (a program that runs another as a child waits for
                    // that code); a crash is what the run window stays up for
                    DomainState::Exited(code) => {
                        EXIT.store(code, Ordering::Release);
                        end_run(&format!("the app exited ({code})"));
                    }
                    // a run that is no live session takes no fix: it ends as a rustc build's
                    // panic does (101), with the message on stderr
                    DomainState::Crashed(message) if !relax_compiler::run::live_session() => {
                        eprintln!("makepad: {message}");
                        EXIT.store(relax_compiler::hot_failure::verdict(101).code(), Ordering::Release);
                        end_run("the app crashed (above), and no live session restarts it");
                    }
                    DomainState::Crashed(message) => post(Update::Failure(message, false)),
                    DomainState::Stopped => {}
                },
                Update::Compiler(event) => match event {
                    run_state::Event::UpdateReady { domain: id, message }
                        if id.is_none() || id == Some(domain) =>
                    {
                        active = false;
                        update_ready = true;
                        // (a boot's own update that could not go on: the update view says why)
                        boot_updating = false;
                        overlay_dismissed = false;
                        data.domain = message;
                        data.current.clear();
                        if let Some(r) = state().as_mut() {
                            r.initial_failed = false;
                        }
                    }
                    // the build's phase or cargo's progress changed: this turn reads it again
                    run_state::Event::HostUpdate => {}
                    // the boot field stays up and turning while the loader builds itself
                    run_state::Event::BootUpdating { message } => {
                        active = true;
                        update_ready = false;
                        boot_updating = true;
                        data.domain = message;
                        data.current.clear();
                        if let Some(r) = state().as_mut() {
                            r.initial_failed = false;
                        }
                    }
                    run_state::Event::Progress {
                        domain: id,
                        phase,
                        done,
                        total,
                        item,
                    } if id.is_none() || id == Some(domain) => {
                        progress.phase(phase);
                        progress.counts(phase, total);
                        data.phase = phase;
                        data.done = done;
                        data.total = total;
                        data.current = item;
                    }
                    run_state::Event::Warm { domain: None, warm } =>
                    {
                        data.warm = warm
                    }
                    run_state::Event::Diagnostic { domain: id, record }
                        if id.is_none() || id == Some(domain) =>
                    {
                        if diagnostic_keys.insert(record.to_json()) {
                            if !active && record.severity == relax_compiler::diag::Severity::Error {
                                patch_notice = Some(format!("{}: {}", relax_boot::ring_summary(None, Some(RingAlert::PatchFailed)), record.message));
                                if !update_ready { data.domain = "Patch not applied · previous code is running".into(); }
                            }
                            diagnostics.push(record);
                            diagnostics_dirty = true;
                        }
                    }
                    run_state::Event::Patch {
                        domain: id,
                        applied,
                        records,
                    } if id.is_none() || id == Some(domain) => {
                        patch_notice = (!applied).then(|| format!("{}: {}", relax_boot::ring_summary(None, Some(RingAlert::PatchFailed)), records.iter().map(|r| r.message.as_str()).collect::<Vec<_>>().join("; ")));
                        action_failed = false;
                        if !active && !update_ready {
                            data.domain = if applied {
                                "Running"
                            } else {
                                "Patch not applied · previous code is running"
                            }
                            .into();
                        }
                        diagnostic_keys = records.iter().map(Diagnostic::to_json).collect();
                        diagnostics = records.to_vec();
                        diagnostics_dirty = true;
                    }
                    _ => {}
                },
            }
        }
        if QUIT.load(Ordering::Acquire) {
            break;
        }
        if PANICS_CHANGED.swap(false, Ordering::AcqRel) {
            if let Some(parked) = parked(domain) {
                if data.parked.as_ref().map(|p| &p.id) != parked.as_ref().map(|p| &p.id) {
                    if parked.is_some() {
                        overlay_dismissed = false;
                    }
                }
                data.parked = parked;
                dirty = true;
            } else {
                PANICS_CHANGED.store(true, Ordering::Release);
            }
        }
        if return_entry
            .as_ref()
            .is_some_and(|(id, _)| data.parked.as_ref().map(|p| &p.id) != Some(id))
        {
            return_entry = None;
            host.input(None);
        }
        let physical = hal.with_world(|w| {
            w.session(HOST)
                .and_then(|s| s.windows.get(HOST, window).ok())
                .map(|w| {
                    (
                        w.val.geom,
                        w.val.state,
                        w.val.borrower_frame,
                        w.val.presentations,
                        w.val.borrower_presented,
                        w.lent_to,
                        // a layer the HAL composes that has not taken the app's newest frame
                        w.val.overlay.as_ref().is_some_and(|o| o.composed && o.fresh && !o.layer.is_none()),
                    )
                })
        });
        let mut may_present = true;
        let mut app_frame = false;
        let mut app_frames = 0;
        let mut layer_behind = false;
        let mut lent_to_app = false;
        let first_present = active;
        if let Some((geom, geom_state, borrower_frame, presentations, borrower_presented, lent, behind)) = physical {
            app_frames = presentations;
            layer_behind = behind;
            lent_to_app = lent == domain && domain != 0;
            LENT_TO_APP.store(lent_to_app, Ordering::Release);
            host.lent(lent != 0);
            app_frame = borrower_frame && lent == domain && domain != 0;
            may_present = !borrower_frame || lent == 0;
            if let Some(geom) = remembered_rect(geom, geom_state) {
                if settling_geometry.is_none_or(|(g, _)| g != geom) {
                    settling_geometry = Some((geom, Instant::now()));
                }
                let settled = settling_geometry.is_some_and(|(_, since)| since.elapsed() >= Duration::from_millis(500));
                if let Some(path) = geometry_path.as_ref().filter(|_| settled && saved_geometry != Some(geom)) {
                    saved_geometry = Some(geom);
                    enqueue(
                        &mut work_pending,
                        Work::Save(
                            path.clone(),
                            format!("{} {} {} {}\n", geom[0], geom[1], geom[2], geom[3]),
                        ),
                    );
                }
            } else {
                settling_geometry = None;
            }
            if presentations > 0 {
                if let Some(ready) = ready.take() {
                    relax_compiler::run::boot_window_waits(None);
                    let _ = ready.try_send(Ok(()));
                }
            }
            if active
                && borrower_frame
                && lent == domain
                && domain != 0
                && borrower_presented
                && presentations > 0
            {
                active = false;
                failed = false;
                data.domain = "Running".into();
                EXIT.store(0, Ordering::Release);
                let (path, contents) = progress.finish(data.warm);
                enqueue(&mut work_pending, Work::Save(path, contents));
                dirty = true;
            }
        }
        // A quiet main without an app, or a tray app's own first present, ends the
        // load screen. A slow app alone never does. Closing a WM tile would end the
        // process, so it hides until the app takes it or a new start needs it.
        let unclaimed = active && !lent_to_app && has_window;
        let presented = if unclaimed && domain != 0 { relax_compiler::domain::presented_ago(domain) } else { None };
        if unclaimed && (batch || presented.is_some()) {
            let why = if presented.is_some() {
                "the app showed itself without it (a tray app)"
            } else {
                "a batch program draws no frame"
            };
            let gone = close_run_window(&mut host, why);
            if gone != WindowGone::Apps {
                window_hidden = gone == WindowGone::Tile;
                has_window = host.window().is_some();
                active = false;
                failed = false;
                stage = Stage::Running;
                data.domain = "Running".into();
                EXIT.store(0, Ordering::Release);
                dirty = true;
                if let Some(ago) = presented {
                    let (path, contents) = progress.finish(data.warm);
                    enqueue(&mut work_pending, Work::Save(path, contents));
                    let gone = if window_hidden { "hides (a WM's tile)" } else { "closes" };
                    eprintln!(
                        "relax: the app showed itself without the run's window (a tray app), {:.0} ms ago: the load screen {gone}",
                        ago.as_secs_f64() * 1000.0
                    );
                }
            }
        }
        // the hidden tile comes back with something to show: the app's window (the app took it),
        // a failure, or a new start
        if window_hidden && (lent_to_app || failed || active) {
            host.hide_window(false);
            window_hidden = false;
        }
        // the view over an app whose UI thread is parked stays: nothing else answers its window
        let ui_parked = data.parked.as_ref().is_some_and(|p| p.thread == "main");
        match relax_compiler::inspect::run_view::take() {
            Some(true) => {
                inspect_open = true;
                overlay_dismissed = false;
                dirty = true;
            }
            Some(false) if ui_parked => {}
            Some(false) => {
                overlay_dismissed = true;
                if std::mem::take(&mut inspect_open) && data.domain.starts_with("Relax · ") {
                    data.domain = "Running".into();
                }
                dirty = true;
            }
            None => {}
        }
        // A refused patch is a ring notice: it never covers the running app.
        let overlay = has_window
            && app_frame
            && !overlay_dismissed
            && (action_failed
                || failed
                || update_ready
                || inspect_open
                || !document_errors.is_empty()
                || data.parked.is_some());
        // what the view over the app shows and why: `session view`, and a line when it changes
        let why = overlay.then(|| {
            if data.parked.as_ref().is_some_and(|p| p.stale) {
                "paused on invalidated code"
            } else if data.parked.is_some() {
                "paused on a panic"
            } else if failed {
                "the app stopped"
            } else if update_ready {
                "Relax itself changed"
            } else if action_failed {
                "a run action failed"
            } else if !document_errors.is_empty() {
                "the boot document has errors"
            } else {
                "the inspect view (session view open)"
            }
        });
        // what the paused view offers (the choices in its order) and how it is drawn: over the
        // app's dimmed last frame in its own window (a window layer) or as the opaque panel
        let paused = data.parked.as_ref().map_or(String::new(), |p| {
            let choices: Vec<String> = p.choices.iter().map(|c| format!("\"{c}\"")).collect();
            format!(
                ",\"thread\":{},\"choices\":[{}],\"keeps_state\":{}",
                makepad_remote::json_str(&p.thread),
                choices.join(","),
                p.keeps_state
            )
        });
        let drawn = if !overlay { "null" } else if host.layers() { "\"layer\"" } else { "\"panel\"" };
        // the run's window: on the screen, hidden (a WM's tile for a tray app) or closed
        let window_is = if !has_window { "closed" } else if window_hidden { "hidden" } else { "open" };
        let shown = format!(
            "\"over_app\":{},\"why\":{},\"dismissed\":{},\"drawn\":{}{},\"pid\":{},\"patch_failed\":{},\"patch_notice\":{},\"window\":\"{window_is}\"",
            overlay,
            why.map_or("null".to_string(), |w| format!("\"{w}\"")),
            overlay_dismissed,
            drawn,
            paused,
            std::process::id(),
            patch_notice.is_some(),
            patch_notice.as_deref().map_or_else(|| "null".into(), makepad_remote::json_str)
        );
        if view_shown.as_deref() != Some(shown.as_str()) {
            let was_over = view_shown.as_deref().is_some_and(|v| v.starts_with("\"over_app\":true"));
            if why.is_some() && !was_over {
                // in front of the app's other windows (a window left over from a restart in place
                // stood over it on macOS: the view was seen only once that window closed)
                host.raise();
            }
            match why {
                Some(why) if ui_parked => eprintln!("relax: the run's view is over the app: {why}; its UI thread is parked, so the view stays until a choice is made"),
                Some(why) => eprintln!(
                    "relax: the run's view is over the app: {why}; Esc or `makepad inspect {} session view dismiss` dismisses it",
                    std::process::id()
                ),
                None if was_over => eprintln!("relax: the run's view is off the app"),
                None => {}
            }
            relax_compiler::inspect::run_view::publish(shown.clone());
            view_shown = Some(shown);
        }
        let mode = if update_ready { Mode::Update } else if overlay { Mode::Overlay } else { Mode::Boot };
        if data.mode != mode {
            data.mode = mode;
            dirty = true;
        }
        // A bare window stays quiet like a restarted one, for this turn too. A
        // quick app never needs the bundled splash. Validate a package's own
        // live document even then, so errors still reach the run's view.
        let quiet = restarted || deferred.is_some();
        let leaving = LEAVING.load(Ordering::SeqCst);
        if let Some(d) = deferred.take_if(|d| {
            overlay
                || failed
                || update_ready
                || leaving
                || data.parked.is_some()
                || !relax_compiler::run::is_warm_boot()
                || d.document_due(active, active && frontend_loading())
        }) {
            opening_badges = d.open(&mut host);
        }
        let visible = overlay
            || (has_window
                && may_present
                && (failed
                    || update_ready
                    || data.parked.is_some()
                    || (active && !quiet)));
        // the window layer: the boot field the app's first frames go under, the warm-up
        // after its first present (until the JIT's readiness signal). An opaque overlay, a failure
        // or a stop takes it away. A later sustained UI wait brings the warm-up look back, below.
        // the boot stage begins before the app has the window, once the field has presented
        // (its first frame then never reaches the window before the layer)
        let layers = host.layers() && !overlay && !failed && !update_ready && data.parked.is_none();
        if !layers || (stage != Stage::Boot && !lent_to_app) {
            stage = Stage::Running;
        }
        stage = match stage {
            Stage::Running if layers && active && visible && host.field_mode() && app_frames > 0 => {
                Stage::Boot
            }
            // compile errors in the boot window show its halted view, not the field
            Stage::Boot if active && !host.field_mode() => Stage::Running,
            Stage::Boot if !active && first_present => {
                warm_up_at = Some(Instant::now());
                Stage::WarmUp
            }
            Stage::WarmUp if relax_compiler::postframe::ready(READY_QUIET_NS) => {
                if let Some(at) = warm_up_at.take() {
                    eprintln!(
                        "relax: warm-up {:.0} ms after the first present ({})",
                        at.elapsed().as_secs_f64() * 1000.0,
                        if data.warm { "warm" } else { "cold" }
                    );
                }
                Stage::Lift
            }
            Stage::Lift if host.layer_done() => Stage::Running,
            stage => stage,
        };
        // the restart itself: the window goes to the start screen, in its badge layer
        opening_badges &= !host.badges();
        let leaving = leaving && (!opening_badges || overlay || !lent_to_app || !has_window);
        if leaving {
            stage = Stage::Running;
            if leave_at.is_none() {
                host.start_screen_anew();
            }
        } else {
            leave_at = None;
        }
        // a backend without window layers: the start screen in the badge layer from the moment
        // the app has the window, so its first frames land under it; the first present fades in
        // (a window layer does this itself: `Stage`)
        let veil_holds = !host.layers() && host.badges() && lent_to_app && active && !quiet && !overlay && !failed && host.field_mode();
        if first_present && !active && !quiet && !host.layers() && host.badges() && lent_to_app {
            arrive_at = Some(Instant::now());
        }
        let veil = if leaving {
            let t = leave_at.get_or_insert_with(Instant::now).elapsed().as_secs_f32() / VEIL_IN.as_secs_f32();
            (lent_to_app && !overlay).then(|| smooth(t))
        } else if veil_holds {
            Some(1.0)
        } else if let Some(t) = arrive_at.map(|at| at.elapsed().as_secs_f32() / VEIL_OUT.as_secs_f32()) {
            if t >= 1.0 || overlay || failed { arrive_at = None; None } else { Some(1.0 - smooth(t)) }
        } else {
            None
        };
        let mut wake_in = None;
        let want = match stage {
            Stage::Boot => Some(LayerWant::Boot),
            Stage::WarmUp => {
                let (done, queued) = relax_compiler::postframe::ahead_progress();
                Some(LayerWant::WarmUp { done, queued })
            }
            Stage::Lift => Some(LayerWant::Ready),
            Stage::Running => None,
        };
        // the view over a paused app: in the app's own window, over its dimmed last frame, where
        // the backend composes window layers (else the opaque panel `overlay` asks for)
        let mut want = if overlay && host.layers() { Some(LayerWant::Paused) } else { want };
        // the JIT ring while the app runs: the JIT's work in flight, a UI block, what the program
        // is stopped on (while it is)
        let running = stage == Stage::Running && lent_to_app && !active && !failed && veil.is_none() && !leaving;
        let update_message = relax_compiler::reload::host::update_message();
        // the person asked for the restart: the ring says how far it is, no dot offers it again
        let mut restart_asked = ring_clicked || relax_compiler::reload::host::restart_asked();
        let offered = !restart_asked && (update_message.is_some() || !relax_compiler::reload::restart_pending().is_empty());
        // a source update's restart asks the app as the Restart click does: a call it is in postpones it
        if crate::sources::take_restart(restart_asked, offered, update_message.is_some()) {
            enqueue(&mut work_pending, Work::Relaunch(crate::sources::RELAUNCH_REASON.into()));
            ring_clicked = true;
            restart_asked = true;
        }
        let alert = data
            .parked
            .as_ref()
            .map(|p| if p.stale { RingAlert::Stale } else { RingAlert::Panic })
            .or_else(|| rebuild_failed().then_some(RingAlert::RebuildFailed))
            .or_else(|| (!restart_asked && offered).then_some(RingAlert::UpdateReady))
            .or_else(|| (!restart_asked && patch_notice.is_some()).then_some(RingAlert::PatchFailed));
        let ring_detail = match alert {
            Some(RingAlert::UpdateReady) => update_message.as_deref(),
            Some(RingAlert::PatchFailed) => patch_notice.as_deref(),
            _ => None,
        };
        // Until the first view, only the backend's capabilities are known.
        // Keep listening to the same ring and wait signals while parked bare.
        let capabilities = deferred.as_ref().map_or(0, |d| d.info.flags);
        let check_ring = running && ring && (host.badges() || capabilities & makepad_hal::info_flags::WINDOW_BADGES != 0);
        let ai_status = if check_ring {
            ai_watch.poll(Instant::now(), unix_now_ms())
        } else {
            None
        };
        // the dot's tooltip: what it means and what a click on it does (only while it shows)
        let ring_tip = (running && ring).then(|| match alert {
            Some(_) => ring_tip(alert, &data, &diagnostics, update_message.as_deref()),
            None => restart_asked.then(|| {
                use relax_compiler::reload::host;
                let (phase, since) = host::status();
                // (clicked, the worker yet to start the build)
                let phase = if ring_clicked && host::route() == host::Route::BuildFirst { host::Phase::Building } else { phase };
                let keeps = if relax_compiler::reload::restart_keeps_state() { " with its state" } else { "" };
                restart_says(phase, since.as_secs(), &host::build_progress(), host::restart_pinned(), keeps)
            }),
        }).flatten().map(|base| match &ai_status {
            Some(ai) => relax_boot::ring_append_ai(&base, ai),
            None => base,
        });
        // The existing wait hook is the only idle check. No wait work (layout or drawing) until
        // it is armed. An app present (or an episode gap without a wait) ends the episode, and
        // with it the wait's look.
        let can_wait = running && (layers || capabilities & makepad_hal::info_flags::WINDOW_LAYERS != 0)
            && !update_ready && patch_notice.is_none() && !action_failed
            && document_errors.is_empty() && !matches!(alert, Some(RingAlert::RebuildFailed | RingAlert::UpdateReady));
        // ui_blocked_ns is the episode's: a load's thousands of short waits count as one wait
        // until the UI thread has been free for an episode gap (it drew a frame), so the look
        // holds through the gaps between them instead of flickering
        let waiting = can_wait && UI_WAIT_ARMED.load(Ordering::Acquire)
            && relax_compiler::postframe::ui_blocked_ns() > WAIT_AFTER.as_nanos() as u64;
        if waiting {
            if let Some(d) = deferred.take() { opening_badges = d.open(&mut host); }
            want = Some(LayerWant::Waiting);
        }
        if waiting != wait_at.is_some() {
            match wait_at.take() {
                Some(at) => {
                    // (a view that takes the window, an alert, a failure: the look gives way to it)
                    let why = if can_wait { "the UI is free again: the load screen fades out" } else { "the load screen gives way to the run's view" };
                    eprintln!("relax: after {:.0} ms {why}", at.elapsed().as_secs_f64() * 1000.0);
                }
                None => {
                    wait_at = Some(Instant::now());
                    eprintln!("relax: the UI waits on Relax ({:.0} ms): the load screen fades in", relax_compiler::postframe::ui_blocked_ns() as f64 / 1e6);
                }
            }
        }
        if can_wait {
            if wait_preview {
                let elapsed = wait_preview_at.get_or_insert_with(Instant::now).elapsed();
                if elapsed >= WAIT_AFTER && elapsed < Duration::from_millis(3500) {
                    want = Some(LayerWant::Waiting);
                } else if elapsed < WAIT_AFTER {
                    wake_in = Some(WAIT_AFTER - elapsed);
                }
            }
            if let Some(wait) = watch.block_wake() {
                wake_in = Some(wake_in.map_or(wait, |w: Duration| w.min(wait)));
            }
        }
        host.layer(want, app_frames, layer_behind);
        let veiled = host.veil(veil);
        if let Some(wait) = veiled {
            wake_in = Some(wake_in.map_or(wait, |w: Duration| w.min(wait)));
        }
        if leaving && (veiled.is_none() || veil.is_some_and(|opacity| opacity >= 1.0)) {
            *LEFT.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            LEFT.1.notify_all();
        }
        if check_ring {
            let want = watch.look(host.dump_ms(), restart_asked).filter(|_| data.parked.is_none());
            if want.is_some() || alert.is_some() || ai_status.is_some() {
                if let Some(d) = deferred.take() { opening_badges = d.open(&mut host); }
            }
            if inspect_open {
                let summary = ring_detail.map(str::to_owned)
                    .unwrap_or_else(|| format!("Relax · {}", relax_boot::ring_summary(want, alert)));
                if data.domain != summary && data.parked.is_none() && data.diagnostics.is_empty() {
                    data.domain = summary;
                    dirty = true;
                }
            }
            let shown = host.ring_with_ai(want, alert, ai_status, ring_tip.as_deref());
            for wait in [shown, watch.block_wake(), Some(AI_STATUS_POLL)].into_iter().flatten() {
                wake_in = Some(wake_in.map_or(wait, |w: Duration| w.min(wait)));
            }
        } else if let Some(wait) = host.ring_with_ai(None, None, None, None) {
            // a ring or AI star fading out
            wake_in = Some(wake_in.map_or(wait, |w: Duration| w.min(wait)));
        }
        if running && host.dumping() {
            host.dump_app();
            wake_in = Some(wake_in.map_or(RING_LOOK, |w: Duration| w.min(RING_LOOK)));
        }
        let dot = host.ring_place();
        if dot != dot_noted {
            dot_noted = dot;
            relax_compiler::reload::host::note_dot(dot);
        }
        let layered = host.layer_on();
        // the field's bar, percentage and elapsed time move with every frame
        if active || first_present || stage == Stage::WarmUp {
            progress.tick(&mut data);
            dirty = true;
        }
        if diagnostics_dirty {
            let records = diagnostics.iter().cloned();
            let records = records.chain(document_errors.iter().cloned());
            // root causes first, a folded group's members together (the boot window's list order;
            // the selection, Copy and Open index the same list)
            let mut records = records.collect::<Vec<_>>();
            relax_boot::order_diagnostics(&mut records);
            data.diagnostics = records.into();
            diagnostics_dirty = false;
            dirty = true;
        }
        let count = data.diagnostics.len() + usize::from(data.parked.is_some());
        let next = selected.min(count.saturating_sub(1));
        if next != selected {
            selected = next;
            host.select(selected);
        }
        // the loader's own update, as the update view and the boot field say it: state reads
        // only, each turn; a second's tick while it builds (cargo is quiet while it links)
        if update_ready || boot_updating {
            let next = Some(host_update_snapshot(update_clicked || boot_updating));
            if data.host_update != next {
                data.host_update = next;
                dirty = true;
            }
            let hu = data.host_update.as_ref().expect("set above");
            if matches!(hu.phase, HostUpdatePhase::Building | HostUpdatePhase::Restarting) {
                const TICK: Duration = Duration::from_secs(1);
                wake_in = Some(wake_in.map_or(TICK, |w: Duration| w.min(TICK)));
            }
            if boot_updating {
                // the field follows cargo's units
                let (done, total) = (Some(hu.done as u64), (hu.total > 0).then_some(hu.total as u64));
                if (data.done, data.total) != (done, total) {
                    data.done = done;
                    data.total = total;
                    dirty = true;
                }
            }
            if update_clicked && relax_compiler::reload::host::status().0 != relax_compiler::reload::host::Phase::Idle {
                update_clicked = false;
            }
        } else if data.host_update.take().is_some() {
            dirty = true;
        }
        if dirty {
            data.can_retry = !update_ready && (initial_failed || (failed && domain != 0));
            data.can_restart = update_ready || domain != 0;
            host.update(data.clone());
            dirty = false;
        }
        let hold = !visible && !layered && host.hold();
        host.offscreen(hold);
        // paced by the display (the window is lent): the frames draw on its beats, which the
        // boot asks for and which wake this loop; else on the clock below
        let paced = host.paced();
        let frames = visible || hold || layered;
        let draw = frames && (paced || Instant::now() >= next_frame);
        if let Some(wait) = host.frame_wait().filter(|_| frames) {
            wake_in = Some(wake_in.map_or(wait, |w: Duration| w.min(wait)));
        }
        let timeout = if frames && !paced {
            next_frame
                .saturating_duration_since(Instant::now())
                .as_nanos() as u64
        } else if let Some(wake_in) = wake_in {
            wake_in.as_nanos() as u64
        } else if (has_window && active)
            || !work_pending.is_empty()
            || PANICS_CHANGED.load(Ordering::Acquire)
        {
            16_666_667
        } else {
            u64::MAX
        };
        drop(gate.take());
        let alive = host.turn(timeout, draw);
        gate = Some(relax_compiler::run_threads::process_work());
        if window.is_none() {
            if let Some(window) = host.window() {
                if let Some(r) = state().as_mut() {
                    r.window = window;
                }
            }
        }
        if let Some(probe) = &mut probe {
            if let Some(window) = host.window() {
                probe.window(window);
            }
            probe.parts(host.turn_parts());
            if host.turn_drew() {
                probe.frame(&data);
            }
            probe.latencies(host.take_latencies(), &data);
        }
        if !alive {
            end_run("the run window ended (above)");
            break;
        }
        // until this window's first present: what it waits for (a frame drawn and not presented
        // yet: the window system's); the run says it while its start waits for the window
        if ready.is_some() {
            relax_compiler::run::boot_window_waits(Some(
                host.first_frame_waits().unwrap_or("its frame is drawn; the window system has presented none"),
            ));
        }
        if draw && !paced {
            // frames on a fixed 60 Hz schedule: the time a turn takes is not added to every
            // interval; a turn that fell behind starts the schedule again from now
            let period = Duration::from_nanos(host.frame_period_ns());
            let now = Instant::now();
            next_frame += period;
            if next_frame <= now {
                next_frame = now + period;
            }
        }
        if !visible {
            input.cancel(&mut host);
        }
        let mut close = false;
        for event in host.events() {
            // (the log names a restart's key apart from a click)
            let keyed = matches!(event, BootEvent::KeyDown(_));
            let action = match event {
                // a click on the ring's dot acts on what it shows
                BootEvent::RingPressed { injected, shown } => {
                    match alert {
                        // the restart a waiting change asks for (the paused view's Restart):
                        // with the app's state where it restarts with it, never without the click
                        Some(RingAlert::UpdateReady) => {
                            enqueue(&mut work_pending, Work::Relaunch(dot_click(injected, shown)));
                            // the dot answers now: the circle in the next frame, which is the
                            // next pass of this loop
                            ring_clicked = true;
                        }
                        // the inspect view, its first error selected
                        Some(RingAlert::RebuildFailed | RingAlert::PatchFailed) => {
                            inspect_open = true;
                            overlay_dismissed = false;
                            let first = data.diagnostics.iter().position(|d| d.severity == relax_compiler::diag::Severity::Error);
                            if let Some(index) = first {
                                selected = index;
                                host.select(selected);
                            }
                            dirty = true;
                        }
                        // the paused view
                        Some(RingAlert::Stale | RingAlert::Panic) => {
                            overlay_dismissed = false;
                            dirty = true;
                        }
                        None => {}
                    }
                    None
                }
                BootEvent::DocumentErrors(errors) => {
                    if !errors.is_empty() {
                        overlay_dismissed = false;
                    }
                    document_errors = errors;
                    diagnostics_dirty = true;
                    None
                }
                BootEvent::Text(text) if visible && return_entry.is_some() => {
                    if let Some((_, value)) = &mut return_entry {
                        value.push_str(&text.replace(['\r', '\n'], " "));
                        host.input(Some(value.clone()));
                    }
                    None
                }
                BootEvent::Input(raw, payload) if visible => raw
                    .decode(&payload)
                    .and_then(|event| input.event(&mut host, event)),
                BootEvent::KeyDown(raw) if visible => {
                    let Some(makepad_hal::HalEvent::KeyDown {
                        key, repeat, mods, ..
                    }) = raw.decode(&[])
                    else {
                        continue;
                    };
                    let key = KeyCode::from_index(key);
                    if return_entry.is_some() {
                        match key {
                            KeyCode::Escape => Some(Action::Cancel),
                            KeyCode::Backspace => {
                                if let Some((_, value)) = &mut return_entry {
                                    value.pop();
                                    host.input(Some(value.clone()));
                                }
                                None
                            }
                            KeyCode::ReturnKey | KeyCode::NumpadEnter if !repeat => {
                                Some(Action::Submit)
                            }
                            _ => None,
                        }
                    } else if mods
                        & (makepad_hal::input::MOD_CONTROL
                            | makepad_hal::input::MOD_ALT
                            | makepad_hal::input::MOD_LOGO)
                        != 0
                    {
                        None
                    } else {
                        match key {
                            KeyCode::Escape if !repeat => Some(Action::Dismiss),
                            KeyCode::KeyR if !repeat => Some(Action::Restart),
                            KeyCode::KeyC if !repeat => Some(Action::Copy),
                            KeyCode::KeyE if !repeat => Some(Action::Open),
                            KeyCode::ArrowUp => {
                                selected = selected.saturating_sub(1);
                                host.select(selected);
                                None
                            }
                            KeyCode::ArrowDown => {
                                let count =
                                    data.diagnostics.len() + usize::from(data.parked.is_some());
                                selected = (selected + 1).min(count.saturating_sub(1));
                                host.select(selected);
                                None
                            }
                            KeyCode::PageUp => {
                                host.scroll(-1.0);
                                None
                            }
                            KeyCode::PageDown => {
                                host.scroll(1.0);
                                None
                            }
                            key if !repeat => {
                                let index = match key {
                                    KeyCode::Key1 => Some(0),
                                    KeyCode::Key2 => Some(1),
                                    KeyCode::Key3 => Some(2),
                                    KeyCode::Key4 => Some(3),
                                    KeyCode::Key5 => Some(4),
                                    KeyCode::Key6 => Some(5),
                                    KeyCode::Key7 => Some(6),
                                    KeyCode::Key8 => Some(7),
                                    KeyCode::Key9 => Some(8),
                                    _ => None,
                                };
                                index.map(Action::Resume)
                            }
                            _ => None,
                        }
                    }
                }
                _ => None,
            };
            // Both input paths use these checks and the existing action worker.
            match action {
                Some(Action::Restart) if update_ready => {
                    // a build on its way, or one this process cannot make: nothing to ask twice
                    let busy = matches!(
                        data.host_update.as_ref().map(|h| h.phase),
                        Some(HostUpdatePhase::Building | HostUpdatePhase::Restarting | HostUpdatePhase::CannotBuild)
                    );
                    if !busy {
                        update_clicked = true;
                        dirty = true;
                        enqueue(&mut work_pending, Work::Relaunch(if keyed { "the R key in the update view" } else { "a click on the update view's Restart" }.into()));
                    }
                }
                Some(Action::Restart) if data.can_retry || data.can_restart => match retry(failed, keyed) {
                    Ok(()) => failed = false,
                    Err(error) => post(Update::Message(error)),
                },
                Some(Action::Copy) => {
                    let text = data
                        .diagnostics
                        .get(selected)
                        .map(relax_boot::diagnostic_text)
                        .or_else(|| {
                            data.parked
                                .as_ref()
                                .map(|p| format!("{} {}\n{}", p.id, p.location, p.message))
                        });
                    if let Some(text) = text {
                        let mut cmd = CmdWriter::new(HOST);
                        cmd.clip_set(&makepad_hal::clipboard::ClipboardData { text, ..Default::default() }.pack());
                        hal.submit(&cmd.buf());
                    }
                }
                Some(Action::Open) => {
                    if let Some(d) = data
                        .diagnostics
                        .get(selected)
                        .filter(|d| !d.file.is_empty())
                    {
                        enqueue(
                            &mut work_pending,
                            Work::OpenFile {
                                file: d.file.clone(),
                                line: d.line,
                                col: d.col,
                            },
                        );
                    }
                }
                Some(Action::Dismiss) if overlay && !data.parked.as_ref().is_some_and(|p| p.thread == "main") => {
                    overlay_dismissed = true;
                    if std::mem::take(&mut inspect_open) && data.domain.starts_with("Relax · ") {
                        data.domain = "Running".into();
                    }
                    dirty = true;
                }
                Some(Action::Select(index))
                    if index < data.diagnostics.len() + usize::from(data.parked.is_some()) =>
                {
                    selected = index;
                    host.choose(selected);
                }
                Some(Action::Close) => close = true,
                Some(action @ (Action::Minimize | Action::Maximize)) => host.window_control(action),
                Some(Action::Cancel) if return_entry.is_some() => {
                    return_entry = None;
                    host.input(None);
                }
                Some(Action::Submit) if return_entry.is_some() => {
                    let (panic, value) = return_entry.take().unwrap();
                    enqueue(
                        &mut work_pending,
                        Work::Resume {
                            panic,
                            choice: "return".into(),
                            value,
                        },
                    );
                    host.input(None);
                }
                Some(Action::Resume(index)) if return_entry.is_none() => {
                    if let Some(panic) = &data.parked {
                        if let Some(choice) = panic.choices.get(index) {
                            if choice == "return" {
                                return_entry = Some((panic.id.clone(), String::new()));
                                host.input(Some(String::new()));
                            } else {
                                let choice = if choice == "restart" && panic.keeps_state { "restart-state".to_string() } else { choice.clone() };
                                enqueue(
                                    &mut work_pending,
                                    Work::Resume {
                                        panic: panic.id.clone(),
                                        choice,
                                        value: String::new(),
                                    },
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if close {
            end_run("the boot window's close button");
            break;
        }
        while let Some(work) = work_pending.pop_front() {
            match send.try_send(work) {
                Ok(()) => {
                    work_full = false;
                }
                Err(std::sync::mpsc::TrySendError::Full(work)) => {
                    if !work_full {
                        eprintln!(
                            "makepad: run action worker busy; retaining {} for a later frame",
                            work.kind()
                        );
                        work_full = true;
                    }
                    work_pending.push_front(work);
                    break;
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(work)) => {
                    work_pending.push_front(work);
                    EXIT.store(101, Ordering::Release);
                    end_run("the run's action worker stopped");
                    break;
                }
            }
        }
    }
    if let Some(probe) = &mut probe {
        probe.finish();
    }
    quit_trace("the window pump quits");
    relax_compiler::run::quitting();
    relax_compiler::inspect::events::run_state_available(false);
    RETRY.notify_all();
    if let Some(ready) = ready {
        let _ = ready.try_send(Err("run closed before its first frame".into()));
    }
    let (domain, window) = state()
        .as_ref()
        .map_or((0, Id::NONE), |r| (r.domain, r.window));
    let mut cmd = CmdWriter::new(HOST);
    if domain != 0 {
        cmd.domain_stop(domain, domain_stop::QUIT);
    }
    if !window.is_none() {
        cmd.window_close(window);
    }
    hal.submit(&cmd.buf());
    // The HAL runs the app's stop on a thread of its own (Hal::run_host_calls) and nobody waited
    // for it: the process exited while the app's threads still ran JIT code and drew, its heap
    // was being torn down and its HAL session freed (crashes at every quit). The run ends after
    // the stop: the app quit, its registered threads and TLS ended, its heap gone.
    // Waited for here, while the main loop still serves the window system.
    if domain != 0 {
        quit_trace("waiting for the app's stop");
        if let Err(e) = relax_compiler::domain::stop(domain, relax_compiler::domain::Stop::Quit) {
            eprintln!("makepad: stopping the app at quit: {e}");
        }
    }
    // The UI has stopped: finish pending persistence/actions before ending this run.
    for work in work_pending {
        let _ = send.send(work);
    }
    drop(send);
    quit_trace("the app stopped; joining the action worker");
    for compile in makepad_script_compute::boundary::kernels_compiling() {
        quit_trace(&format!("still compiling at the app's stop: {compile}"));
    }
    if worker.join().is_err() {
        eprintln!("makepad: run action worker panicked");
    }
}

#[test]
fn a_quick_app_skips_the_bundled_splash_but_still_checks_its_own_document() {
    let mut views = Deferred {
        info: Default::default(),
        document: Document::bundled(),
        icon: None,
        since: Instant::now(),
        started: None,
    };
    assert!(!views.document_due(true, false), "a warm link in progress keeps the window bare");
    assert!(views.document_due(true, true), "a frontend load the app waits on needs the splash at once");
    views.since = Instant::now() - WARM_LINK_STALL;
    assert!(views.document_due(true, false), "a stalled link needs the splash");
    views.started = Some(Instant::now());
    assert!(!views.document_due(true, false), "the app's start after the hand-off keeps the window bare");
    views.started = Some(Instant::now() - WARM_START_STALL);
    assert!(views.document_due(true, false), "a late first present needs the splash");
    assert!(!views.document_due(false, false), "the stall bounds no longer apply after present");
    views.document.live = true;
    assert!(views.document_due(false, false), "the app's live document can report diagnostics");
}

#[test]
fn a_deferred_icon_tries_the_next_candidate_after_a_bad_png() {
    let fallback = Path::new(env!("CARGO_MANIFEST_DIR")).join("android_host/resources/android/res/mipmap-mdpi/ic_launcher.png");
    let icon = HostIcon::Png(b"invalid".to_vec(), vec![fallback].into_iter());
    assert!(icon.decode().is_some());
}

#[cfg(test)]
mod remembered_rect_tests {
    use super::{remembered_rect, window_state};

    #[test]
    fn the_run_remembers_only_a_restored_windows_rect() {
        let rect = [10.0, 20.0, 800.0, 600.0];
        assert_eq!(remembered_rect(rect, window_state::RESTORE), Some(rect), "restored window");
        assert_eq!(remembered_rect(rect, window_state::FULLSCREEN), None, "fullscreen window");
        assert_eq!(remembered_rect(rect, window_state::MAXIMIZE), None, "maximised window");
        assert_eq!(remembered_rect(rect, window_state::MINIMIZE), None, "minimised window");
        assert_eq!(remembered_rect([f32::NAN, 20.0, 800.0, 600.0], window_state::RESTORE), None, "restored with NaN x");
        assert_eq!(remembered_rect([10.0, 20.0, 0.0, 600.0], window_state::RESTORE), None, "restored with zero width");
    }
}

#[cfg(test)]
mod ring_tip_tests {
    use super::{click_says, dot_click, restart_says};
    use relax_compiler::reload::host::{BuildProgress, Phase, Route};

    /// A restart from the ring's dot says how long the dot had shown, that the press began on
    /// it, and whether a person or the remote endpoint pressed it.
    #[test]
    fn a_click_on_the_dot_says_how_long_it_showed_and_whose_it_was() {
        let shown = std::time::Duration::from_millis(2400);
        assert_eq!(dot_click(false, shown), "a click on the ring's dot (Update ready), pressed on the dot itself 2.4 s after it showed");
        assert_eq!(dot_click(true, shown), "a click the remote endpoint injected on the ring's dot (Update ready), no person's, pressed on the dot itself 2.4 s after it showed");
    }

    #[test]
    fn a_click_that_builds_the_jit_never_reads_as_a_plain_restart() {
        let none = BuildProgress::default();
        assert_eq!(click_says(Route::Plain, &none, ", the app keeps its state"), "click to restart, the app keeps its state");
        for route in [Route::BuildFirst, Route::Building, Route::Built, Route::CannotBuild] {
            assert!(click_says(route, &none, "").contains("Relax"), "{route:?}");
        }
        assert!(click_says(Route::CannotBuild, &none, "").contains("this Relax Compiler"));
    }

    #[test]
    fn from_the_click_the_tooltip_says_what_cargo_says() {
        let at = |done, total, building: &str, waiting: &str| BuildProgress { done, total, building: building.into(), waiting: waiting.into() };
        let says = |p: &BuildProgress| restart_says(Phase::Building, 12, p, false, " with its state");
        assert_eq!(says(&BuildProgress::default()), "Building the new Relax Compiler · 12 s · then it restarts with its state");
        assert_eq!(says(&at(301, 790, "relax-compiler", "")), "Building the new Relax Compiler: 301/790 · 12 s · then it restarts with its state");
        assert!(says(&at(0, 0, "", "build directory")).starts_with("Waiting for another Relax build"));
        assert!(restart_says(Phase::Restarting, 0, &BuildProgress::default(), true, "").contains("unpinned"));
    }

    #[test]
    fn ai_status_watch_reads_app_and_edit_files_handles_corrupt_stale_and_done_expiry() {
        use super::{AiStatusWatch, AI_DONE_EXPIRE_MS, AI_WORKING_STALE_MS};
        use relax_boot::RingAiState;
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!(
            "makepad-halrun-aistatus-{}-{}",
            std::process::id(),
            super::unix_now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let now_ms: u64 = 1_796_300_000_000;
        let t0 = Instant::now();
        let pid = 4242u32;

        // 1. Missing directory -> None cleanly (0% idle cost).
        let mut watch = AiStatusWatch::in_dir(dir.clone(), "makepad-sample", "Sample", pid);
        assert!(watch.poll(t0, now_ms).is_none());

        std::fs::create_dir_all(&dir).unwrap();

        // 2. Corrupt JSON is skipped gracefully without panic.
        let app_file = dir.join("app-makepad-sample.status.json");
        std::fs::write(&app_file, b"{not valid json").unwrap();
        assert!(watch.poll(t0 + Duration::from_secs(1), now_ms).is_none());

        // 3. Stale working file (> 30 min old) is ignored.
        std::fs::write(
            &app_file,
            format!(
                r#"{{"state":"working","mode":"implement","note":"Very old","at_ms":{}}}"#,
                now_ms - AI_WORKING_STALE_MS - 1_000
            ),
        )
        .unwrap();
        assert!(watch.poll(t0 + Duration::from_secs(2), now_ms).is_none());

        // 4. Fresh `app-<slug>.status.json` (including optional `"details"` array) is picked up with elapsed duration from `at_ms`.
        std::fs::write(
            &app_file,
            format!(
                r#"{{"state":"working","mode":"implement","note":"Boards thumbnails","details":["lane1 \u00b7 testing","lane2 \u00b7 editing"],"at_ms":{}}}"#,
                now_ms - 12_000
            ),
        )
        .unwrap();
        let st = watch.poll(t0 + Duration::from_secs(3), now_ms).expect("fresh app status");
        assert_eq!(st.state, RingAiState::Working);
        assert_eq!(st.mode, "implement");
        assert_eq!(st.note, "Boards thumbnails");
        assert_eq!(st.elapsed, Duration::from_secs(12));

        // 5. Newer per-edit `<id>.status.json` matching this app's pid/app supersedes `app-<slug>`.
        std::fs::write(
            dir.join("LE-900.json"),
            format!(r#"{{"id":"LE-900","app":"makepad-sample","pid":{pid}}}"#),
        )
        .unwrap();
        std::fs::write(
            dir.join("LE-900.status.json"),
            format!(
                r#"{{"state":"queued","mode":"prototype","note":"Compact header","at_ms":{}}}"#,
                now_ms - 2_000
            ),
        )
        .unwrap();
        let st2 = watch.poll(t0 + Duration::from_secs(4), now_ms).expect("newer per-edit status");
        assert_eq!(st2.state, RingAiState::Working);
        assert_eq!(st2.mode, "prototype");
        assert_eq!(st2.note, "Compact header");
        assert_eq!(st2.elapsed, Duration::from_secs(2));

        // 6. Another app's `<id>.status.json` is ignored even if newer.
        std::fs::write(
            dir.join("LE-901.json"),
            r#"{"id":"LE-901","app":"other-app","pid":99999}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("LE-901.status.json"),
            format!(
                r#"{{"state":"working","mode":"live_edit","note":"Other app","at_ms":{}}}"#,
                now_ms - 100
            ),
        )
        .unwrap();
        let st3 = watch.poll(t0 + Duration::from_secs(5), now_ms).expect("still our app");
        assert_eq!(st3.note, "Compact header");

        // 7. `done` state shows while fresh and auto-expires cleanly after AI_DONE_EXPIRE_MS.
        let _ = std::fs::remove_file(dir.join("LE-900.status.json"));
        std::fs::write(
            &app_file,
            format!(
                r#"{{"state":"done","mode":"implement","note":"Updated live","at_ms":{}}}"#,
                now_ms
            ),
        )
        .unwrap();
        let done = watch.poll(t0 + Duration::from_secs(6), now_ms + 2_000).expect("fresh done");
        assert_eq!(done.state, RingAiState::Done);
        assert_eq!(done.note, "Updated live");
        assert!(
            watch
                .poll(t0 + Duration::from_secs(7), now_ms + AI_DONE_EXPIRE_MS + 100)
                .is_none(),
            "expired done status must drop cleanly"
        );

        // 8. `idle` state clears cleanly.
        std::fs::write(&app_file, format!(r#"{{"state":"idle","at_ms":{}}}"#, now_ms + 10_000))
            .unwrap();
        assert!(watch.poll(t0 + Duration::from_secs(8), now_ms + 10_000).is_none());

        // A request alone lights the star at the next 100 ms poll. An agent may
        // take it over through the app's task array with the same timestamp.
        let submitted = now_ms + 10_100;
        let tick = t0 + Duration::from_millis(8_100);
        std::fs::write(dir.join("LE-902.json"), format!(
            r#"{{"id":"LE-902","app":"sample","note":"","annotations":[{{"comment":"Align the handle"}}],"at_ms":{submitted}}}"#
        )).unwrap();
        let queued = watch.poll(tick, submitted).unwrap();
        assert!(relax_boot::ring_ai_tip(&queued).contains("Align the handle"));
        std::fs::write(&app_file, format!(
            r#"{{"state":"working","note":"Generic summary","tasks":[{{"id":"LE-902","title":"Adjust handle padding","status":"working","at_ms":{submitted}}}],"at_ms":{submitted}}}"#
        )).unwrap();
        let working = watch.poll(tick + Duration::from_millis(100), submitted + 100).unwrap();
        assert!(relax_boot::ring_ai_tip(&working).contains("Adjust handle padding"));
        std::fs::write(dir.join("LE-902.status.json"), format!(
            r#"{{"state":"done","note":"Updated handle","at_ms":{}}}"#, submitted + 200
        )).unwrap();
        assert_eq!(watch.poll(tick + Duration::from_millis(200), submitted + 200).unwrap().state, RingAiState::Done);
        assert!(watch.poll(tick + Duration::from_secs(8), submitted + 8_000).is_none(),
            "a completed request cannot reappear as queued when its done badge expires");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod crash_offer_tests {
    use super::{end_retry_wait, sources_changed_after_failure, state, wait_for_retry, AfterFailure, Run, NEXT_RUN};
    use makepad_hal::Id;
    use std::sync::atomic::Ordering;

    /// The run state is the process's: one of these tests at a time sets it.
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A crashed app's sources change (the person's save, or a landing in the checkout): its next
    /// run is offered and waits for the person's Restart, it is not started (a landing restarted a
    /// crashed app on its own). A build that failed before the app started compiles again.
    #[test]
    fn a_crashed_apps_changed_sources_wait_for_its_restart() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("relax-crash-offer-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let log = home.join("live.jsonl");
        std::env::set_var("RELAX_LIVE_LOG", &log);
        let run = |domain, initial_failed| Some(Run { window: Id::NONE, first: None, spec: None, domain, initial_failed, retry: false, unnamed: false });
        *state() = run(7, false);
        for _ in 0..2 {
            assert_eq!(sources_changed_after_failure(), Ok(AfterFailure::Offered));
        }
        let why = relax_compiler::reload::CRASHED_SOURCES_CHANGED;
        assert!(relax_compiler::reload::restart_pending().iter().any(|p| p == why), "the restart is offered: {:?}", relax_compiler::reload::restart_pending());
        assert!(!state().as_ref().unwrap().retry, "nothing starts");
        let offers = std::fs::read_to_string(&log).unwrap_or_default().matches("\"event\":\"restart_offered\"").count();
        assert_eq!(offers, 1, "offered once (the WM's toast): every save after it says it again");
        *state() = run(0, true);
        let app = home.join("app");
        let dep = home.join("dep");
        let other_dep = home.join("dep-extra");
        let boot = home.join("boot");
        let dirs = vec![app.join("inner"), dep.join("nested"), other_dep.clone(), dep.clone(), dep.clone(), boot.join("inner")];
        for dir in &dirs {
            std::fs::create_dir_all(dir).unwrap();
        }
        let roots = super::watch_roots(&app, &boot.join("document"), dirs);
        let paths: std::collections::HashSet<_> = roots.iter().map(|r| r.path.clone()).collect();
        assert_eq!(paths, [app, boot, dep, other_dep].into_iter().collect(), "one recursive root per uncovered folder");
        let mounts: std::collections::HashSet<_> = roots.iter().map(|r| &r.mount).collect();
        assert_eq!(mounts.len(), paths.len(), "each root has its own mount");
        assert_eq!(roots.len(), paths.len(), "no folder watched twice");
        assert_eq!(sources_changed_after_failure(), Ok(AfterFailure::Rebuild));
        assert!(state().as_ref().unwrap().retry, "the failed build compiles again");
        *state() = run(0, false);
        assert!(sources_changed_after_failure().is_err(), "no app has started");
        *state() = None;
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A build that failed before the app started waits for the window's retry, and a restart that
    /// ends the run meanwhile (a `session relaunch`) ends that wait: its compile thread returns, so
    /// the restart's next run starts instead of waiting for that thread forever.
    #[test]
    fn a_restart_ends_a_failed_builds_wait_for_its_retry() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let run = |retry| Some(Run { window: Id::NONE, first: None, spec: None, domain: 0, initial_failed: true, retry, unnamed: false });
        *state() = run(true);
        assert!(wait_for_retry(state()), "the window's retry compiles again");
        assert!(state().as_ref().is_some_and(|r| !r.retry && !r.initial_failed), "the retry is taken");
        *state() = run(false);
        let waiting = std::thread::spawn(|| wait_for_retry(state()));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!waiting.is_finished(), "it waits for the retry");
        end_retry_wait();
        assert!(!waiting.join().unwrap(), "the restart's next run is the retry: the build does not compile again in this thread");
        NEXT_RUN.store(false, Ordering::Release);
        *state() = None;
    }
}
