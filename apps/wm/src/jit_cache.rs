//! The JIT compile cache of `makepad run` as the phone's settings see it: its size, a request to
//! clear it (honoured by the host at the next process start: nothing is deleted under the
//! running compiler) and a restart into a new process. Only where the WM runs under
//! `makepad run` (RELAX_HOME is set by the host); elsewhere there is no cache to show.
use makepad_wm_api::os_settings::CacheClear;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

static SIZE: Meter = Meter::new();
static OWED: Owed = Owed::new();

/// The measurements the last clear asked for still owes: one when it is over, and one more when the
/// files it left to a running app are gone.
struct Owed(AtomicU8);

impl Owed {
    const NOTHING: u8 = 0;
    const CLEARED: u8 = 1;
    const RECLAIMED: u8 = 2;

    const fn new() -> Self { Self(AtomicU8::new(Self::NOTHING)) }

    fn cleared(&self) { self.0.store(Self::CLEARED, Ordering::Release); }

    /// Whether to measure, with the host at `clear`.
    fn due(&self, clear: Option<&CacheClear>) -> bool {
        match self.0.load(Ordering::Acquire) {
            Self::NOTHING => false,
            Self::RECLAIMED => clear != Some(&CacheClear::Reclaiming),
            _ => clear != Some(&CacheClear::Running),
        }
    }

    /// A measurement began, with the host at `clear`.
    fn measured(&self, clear: Option<&CacheClear>) {
        let rest = if clear == Some(&CacheClear::Reclaiming) { Self::RECLAIMED } else { Self::NOTHING };
        self.0.store(rest, Ordering::Release);
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("RELAX_HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Whether there is a JIT cache here at all.
pub fn available() -> bool {
    home().is_some()
}

fn dir_bytes(dir: &std::path::Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if meta.is_dir() { stack.push(e.path()); } else { total += meta.len(); }
        }
    }
    total
}

/// The cache's size as last measured, on a thread of its own. A measurement that began before the
/// size was forgotten counts for nothing.
struct Meter {
    /// How often the size was forgotten (upper 16 bits), and the size in KiB (`UNKNOWN`: none).
    size: AtomicU64,
    measuring: AtomicBool,
}

impl Meter {
    const UNKNOWN: u64 = (1 << 48) - 1;

    const fn new() -> Self { Self { size: AtomicU64::new(Self::UNKNOWN), measuring: AtomicBool::new(false) } }

    fn kib(&self) -> Option<u64> {
        let kib = self.size.load(Ordering::Acquire) & Self::UNKNOWN;
        (kib != Self::UNKNOWN).then_some(kib)
    }

    fn forget(&self) {
        let _ = self.size.try_update(Ordering::AcqRel, Ordering::Acquire,
            |size| Some(((size >> 48).wrapping_add(1) << 48) | Self::UNKNOWN));
    }

    /// Hands the measurement to `spawn`. False while an earlier one runs, or when none starts.
    fn measure(&'static self, bytes: impl FnOnce() -> u64 + Send + 'static,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>) -> bool {
        if self.measuring.swap(true, Ordering::AcqRel) { return false; }
        let epoch = self.size.load(Ordering::Acquire) >> 48;
        let started = spawn(Box::new(move || {
            let kib = (bytes() >> 10).min(Self::UNKNOWN - 1);
            let _ = self.size.try_update(Ordering::AcqRel, Ordering::Acquire,
                |size| (size >> 48 == epoch).then_some(epoch << 48 | kib));
            self.measuring.store(false, Ordering::Release);
        }));
        if started.is_err() { self.measuring.store(false, Ordering::Release); }
        started.is_ok()
    }
}

/// The folders the cache is in: MakepadOS keeps its own in the store.
fn folders() -> Vec<PathBuf> {
    if cfg!(makepad_os) {
        return ["/cache/code", "/cache/codedb", "/cache/startup"].map(PathBuf::from).to_vec();
    }
    home().map(|home| home.join("target")).into_iter().collect()
}

/// Measures the cache on a thread of its own (the page shows "measuring…" meanwhile). False while
/// an earlier measurement still runs, or when none can start.
pub fn refresh() -> bool {
    let folders = folders();
    !folders.is_empty() && SIZE.measure(move || folders.iter().map(|dir| dir_bytes(dir)).sum(),
        |scan| std::thread::Builder::new().name("jit-cache-size".into()).spawn(scan).map(drop))
}

/// Measures again once the clear asked for is over (`clear`: where the host says it is), and again
/// once the last of its files is gone.
pub fn measure_after_clear(clear: Option<&CacheClear>) {
    if !OWED.due(clear) { return; }
    // (one that began while files still went is out of date too)
    SIZE.forget();
    if refresh() { OWED.measured(clear); }
}

/// "123.4 MB", or None while it is being measured.
pub fn size_text() -> Option<String> {
    SIZE.kib().map(|kib| format!("{:.1} MB", kib as f64 / 1024.0))
}

/// A clear was asked for and the process has not restarted since.
pub fn clear_pending() -> bool {
    home().is_some_and(|h| h.join("clear-cache").exists())
}

/// The next process starts with an empty cache (cold).
pub fn request_clear() {
    if let Some(home) = home() {
        let _ = std::fs::write(home.join("clear-cache"), b"settings\n");
    }
}

/// A new process boots the WM again (Android: the host restarts the Activity's task).
pub fn restart() {
    #[cfg(target_os = "android")]
    {
        extern "C" {
            fn makepad_run_restart_process();
        }
        unsafe { makepad_run_restart_process() };
    }
}

// ---------------------------------------------------------------------------
// MakepadOS per-app full-O3 JIT cache pre-warming bridge
// ---------------------------------------------------------------------------

use makepad_os_abi::jit_prewarm::{
    parse_prewarm_ipc_json, parse_prewarm_target_spec, PrewarmIpcCommand, PrewarmTargetPlan,
    PREWARM_OP_CANCEL, PREWARM_OP_CLEAR_CACHE, PREWARM_OP_PAUSE, PREWARM_OP_RESUME,
};

#[cfg(makepad_os)]
extern "C" {
    fn mkp_jit_prewarm_request(app_ptr: *const u8, app_len: usize) -> i32;
    fn mkp_jit_prewarm_status(out_buf: *mut u8, out_cap: usize) -> i64;
    fn mkp_jit_prewarm_control(op: u32) -> i32;
}

/// Whether the host exposes MakepadOS's per-app full-O3 JIT cache pre-warm service.
pub const fn prewarm_o3_available() -> bool {
    cfg!(makepad_os)
}

/// Requests background full-O3 cache pre-warming for `all`, `wm`, or comma-separated app ids.
pub fn prewarm_o3_request(spec: &str) -> Result<usize, String> {
    let plan = parse_prewarm_target_spec(spec)?;
    if plan == PrewarmTargetPlan::Disabled {
        return Ok(0);
    }
    #[cfg(makepad_os)]
    {
        // SAFETY: `spec` is valid UTF-8 for `spec.len()` bytes for the duration of the call.
        let rc = unsafe { mkp_jit_prewarm_request(spec.as_ptr(), spec.len()) };
        if rc < 0 {
            Err(format!("prewarm_o3 request failed (errno {})", -rc))
        } else {
            Ok(rc as usize)
        }
    }
    #[cfg(not(makepad_os))]
    {
        let _ = spec;
        Err("prewarm_o3 is only available under the MakepadOS Relax domain".to_string())
    }
}

const EPERM: i64 = 1;
const EAGAIN: i64 = 11;
const ENOMEM: i64 = 12;
const EBUSY: i64 = 16;
const ENODEV: i64 = 19;
const ENOSYS: i64 = 38;

/// The host's report, or the errno it answered with.
fn read_status() -> Result<String, i64> {
    #[cfg(makepad_os)]
    {
        const ENOSPC: i64 = 28;
        let mut cap = 2048usize;
        loop {
            let mut buf = vec![0u8; cap];
            // SAFETY: `buf` is writable for `cap` bytes for the duration of the call.
            let n = unsafe { mkp_jit_prewarm_status(buf.as_mut_ptr(), buf.len()) };
            if n >= 0 {
                buf.truncate(n as usize);
                return Ok(String::from_utf8_lossy(&buf).into_owned());
            }
            if n == -ENOSPC && cap < 65_536 {
                cap *= 2;
                continue;
            }
            return Err(-n);
        }
    }
    #[cfg(not(makepad_os))]
    {
        Err(ENOSYS)
    }
}

/// Reads the live JSON progress snapshot from the MakepadOS O3 pre-warm coordinator.
pub fn prewarm_o3_status() -> Result<String, String> {
    read_status().map_err(|errno| match prewarm_o3_available() {
        true => format!("prewarm_o3 status failed (errno {errno})"),
        false => "prewarm_o3 is only available under the MakepadOS Relax domain".to_string(),
    })
}

/// Controls the MakepadOS O3 pre-warm coordinator (`PREWARM_OP_RESUME`, `_PAUSE`, `_CANCEL`).
pub fn prewarm_o3_control(op: u32) -> Result<(), String> {
    control(op).map_err(|errno| match errno {
        ENOSYS => "prewarm_o3 is only available under the MakepadOS Relax domain".to_string(),
        errno => format!("prewarm_o3 control failed (errno {errno})"),
    })
}

/// Asks the host for `op`, or the errno it answered with.
fn control(op: u32) -> Result<(), i64> {
    #[cfg(makepad_os)]
    {
        // SAFETY: integer-only host control ABI.
        let rc = unsafe { mkp_jit_prewarm_control(op) };
        if rc < 0 { Err(-i64::from(rc)) } else { Ok(()) }
    }
    #[cfg(not(makepad_os))]
    {
        let _ = op;
        Err(ENOSYS)
    }
}

/// Starts clearing the compile cache; the host's report says when it is over. Refused while
/// anything compiles, with nothing deleted.
pub fn clear_cache() -> Result<(), String> {
    control(PREWARM_OP_CLEAR_CACHE).map_err(clear_refusal)?;
    SIZE.forget();
    OWED.cleared();
    Ok(())
}

fn clear_refusal(errno: i64) -> String {
    match errno {
        EBUSY => "Relax is compiling. Wait for it, or cancel the pre-warm, and clear the cache again.".into(),
        EAGAIN => "Relax was busy for a moment. Clear the cache again.".into(),
        ENOMEM => "The Relax cache was not cleared: there was no memory to start.".into(),
        EPERM | ENODEV | ENOSYS => "This desktop cannot clear its Relax cache.".into(),
        errno => format!("The Relax cache was not cleared (errno {errno})."),
    }
}

fn execute_prewarm_command(
    cmd: PrewarmIpcCommand,
    request_fn: impl FnOnce(&str) -> Result<usize, String>,
    status_fn: impl FnOnce() -> Result<String, String>,
    control_fn: impl FnOnce(u32) -> Result<(), String>,
) -> Result<String, String> {
    match cmd {
        PrewarmIpcCommand::Start(spec) => {
            let plan = parse_prewarm_target_spec(&spec)?;
            if plan == PrewarmTargetPlan::Disabled {
                return Ok("{\"queued\":0,\"status\":null}".to_string());
            }
            let queued = request_fn(&spec)?;
            let status = status_fn().unwrap_or_else(|_| "null".to_string());
            Ok(format!("{{\"queued\":{queued},\"status\":{status}}}"))
        }
        PrewarmIpcCommand::Status => status_fn(),
        PrewarmIpcCommand::Pause => {
            control_fn(PREWARM_OP_PAUSE)?;
            Ok(status_fn().unwrap_or_else(|_| "{\"action\":\"pause\"}".to_string()))
        }
        PrewarmIpcCommand::Resume => {
            control_fn(PREWARM_OP_RESUME)?;
            Ok(status_fn().unwrap_or_else(|_| "{\"action\":\"resume\"}".to_string()))
        }
        PrewarmIpcCommand::Cancel => {
            control_fn(PREWARM_OP_CANCEL)?;
            Ok(status_fn().unwrap_or_else(|_| "{\"action\":\"cancel\"}".to_string()))
        }
    }
}

/// Parses and executes a `"prewarm_o3"` custom IPC frame sent by a hosted app or controller.
/// Returns `None` if `json` is not a `"prewarm_o3"` message.
pub fn handle_prewarm_o3_ipc(json: &str) -> Option<Result<String, String>> {
    let cmd = parse_prewarm_ipc_json(json)?;
    Some(execute_prewarm_command(
        cmd,
        prewarm_o3_request,
        prewarm_o3_status,
        prewarm_o3_control,
    ))
}

fn parse_prewarm_tool_args(args_json: &str) -> Result<PrewarmIpcCommand, String> {
    if let Some(cmd) = parse_prewarm_ipc_json(args_json) {
        return Ok(cmd);
    }
    let trimmed = args_json.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Ok(PrewarmIpcCommand::Status);
    }
    if trimmed.starts_with('{') && !trimmed.contains("\"action\"") && !trimmed.contains("\"app\"") {
        return Ok(PrewarmIpcCommand::Status);
    }
    let wrapped = format!("{{\"prewarm_o3\":{trimmed}}}");
    parse_prewarm_ipc_json(&wrapped)
        .ok_or_else(|| format!("invalid prewarm_o3 arguments: {trimmed}"))
}

/// Executes a `"prewarm_o3"` WM service/port tool call (`{"app":"browser"}`, `{"action":"status"}`, etc.).
pub fn handle_prewarm_o3_tool(args_json: &str) -> Result<String, String> {
    let cmd = parse_prewarm_tool_args(args_json)?;
    execute_prewarm_command(
        cmd,
        prewarm_o3_request,
        prewarm_o3_status,
        prewarm_o3_control,
    )
}

/// Wraps a `handle_prewarm_o3_ipc` result as a `StudioToApp::Custom` JSON reply frame.
pub fn format_prewarm_ipc_reply(result: Result<String, String>) -> String {
    match result {
        Ok(data_json) => format!("{{\"prewarm_o3_reply\":{{\"ok\":true,\"data\":{data_json}}}}}"),
        Err(err) => {
            let mut escaped = String::with_capacity(err.len() + 8);
            for ch in err.chars() {
                match ch {
                    '"' => escaped.push_str("\\\""),
                    '\\' => escaped.push_str("\\\\"),
                    '\n' => escaped.push_str("\\n"),
                    '\r' => escaped.push_str("\\r"),
                    '\t' => escaped.push_str("\\t"),
                    c if (c as u32) < 0x20 => {
                        escaped.push_str(&format!("\\u{:04x}", c as u32));
                    }
                    c => escaped.push(c),
                }
            }
            format!("{{\"prewarm_o3_reply\":{{\"ok\":false,\"error\":\"{escaped}\"}}}}")
        }
    }
}

// ---------------------------------------------------------------------------
// The JIT's activity, as Control Center and the menu bar show it
// ---------------------------------------------------------------------------

/// Between two looks at the JIT while it compiles or Control Center is open.
pub const JIT_POLL_ACTIVE: f64 = 0.4;
/// Foreground compiles come in bursts: the menu bar's pill outlives a gap this long.
const JIT_PILL_LINGER: f64 = 1.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JitRunState {
    #[default]
    Idle,
    Running,
    Paused,
    Done,
    Failed,
}

/// Whose functions the O3 workers compile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JitTier {
    ActiveApp,
    IdleCatalog,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JitPauseReason {
    User,
    UiBusy,
    ForegroundStartup,
    MemoryPressure,
    StorageHeadroom,
    Other,
}

impl JitPauseReason {
    fn text(self) -> &'static str {
        match self {
            Self::User => "by you",
            Self::UiBusy => "UI busy",
            Self::ForegroundStartup => "an app is starting",
            Self::MemoryPressure => "memory is low",
            Self::StorageHeadroom => "storage is full",
            Self::Other => "waiting",
        }
    }
}

/// The host's report (`mkp_jit_prewarm_status`). What an older host leaves out stays at zero.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JitStatusSnapshot {
    pub state: JitRunState,
    pub active_app: Option<String>,
    pub tier: Option<JitTier>,
    pub pause_reason: Option<JitPauseReason>,
    pub done: u64,
    pub total: u64,
    pub compiled: u64,
    pub percent: Option<f32>,
    pub rate_per_sec: f32,
    pub apps_ready: u64,
    pub apps_total: u64,
    pub last_error: Option<String>,
    /// Functions being compiled right now for code that waits for them.
    pub fg_active_compiles: u64,
    pub fg_active_app: Option<String>,
    pub fg_stall_ms: u64,
    /// The O3 workers the host gives the pre-warm.
    pub workers: u64,
    /// Functions of the active app the last batch linked from the cache instead of compiling.
    pub linked_from_cache: u64,
    /// Apps waiting their turn, and the apps ready at O3, by id.
    pub queued: Vec<String>,
    pub completed: Vec<String>,
}

impl JitStatusSnapshot {
    pub fn parse(json: &str) -> Option<Self> {
        use makepad_strict_json::Value;
        let report = makepad_strict_json::parse(json.as_bytes()).ok()?;
        let number = |key: &str| match report.get(key) {
            Some(Value::Int(n)) => Some(*n as f64),
            Some(Value::F64(n)) if n.is_finite() => Some(*n),
            _ => None,
        };
        let count = |key: &str| number(key).map(|n| n.max(0.0) as u64);
        let text = |key: &str| report.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let names = |key: &str| report.get(key).and_then(Value::as_arr).map_or_else(Vec::new, |items| {
            items.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).collect()
        });
        let state = match text("state")? {
            "running" => JitRunState::Running,
            "paused" => JitRunState::Paused,
            "done" => JitRunState::Done,
            "failed" => JitRunState::Failed,
            _ => JitRunState::Idle,
        };
        let pause_reason = text("pause_reason").map(|reason| match reason {
            "user_paused" => JitPauseReason::User,
            "ui_busy" => JitPauseReason::UiBusy,
            "foreground_startup" => JitPauseReason::ForegroundStartup,
            "memory_pressure" => JitPauseReason::MemoryPressure,
            "storage_headroom" => JitPauseReason::StorageHeadroom,
            _ => JitPauseReason::Other,
        });
        let (done, total) = (count("done").unwrap_or(0), count("total").unwrap_or(0));
        let percent = number("percent")
            .or_else(|| (total > 0).then(|| done as f64 * 100.0 / total as f64))
            .map(|p| p.clamp(0.0, 100.0) as f32);
        Some(Self {
            state,
            active_app: text("active_app").or_else(|| text("app")).map(str::to_string),
            tier: text("tier").and_then(|tier| match tier {
                "active_app" => Some(JitTier::ActiveApp),
                "idle_catalog" => Some(JitTier::IdleCatalog),
                _ => None,
            }),
            pause_reason,
            done,
            total,
            compiled: count("compiled").or_else(|| count("compiled_o3")).unwrap_or(0),
            percent,
            rate_per_sec: number("rate_per_sec").unwrap_or(0.0).max(0.0) as f32,
            apps_ready: count("apps_ready").unwrap_or(0),
            apps_total: count("apps_total").unwrap_or(0),
            last_error: text("last_error").map(str::to_string),
            fg_active_compiles: count("fg_active_compiles").unwrap_or(0),
            fg_active_app: text("fg_active_app").map(str::to_string),
            fg_stall_ms: count("fg_stall_ms").unwrap_or(0),
            workers: count("workers").unwrap_or(0),
            linked_from_cache: count("linked_from_cache").unwrap_or(0),
            queued: names("queued"),
            completed: names("completed"),
        })
    }

    /// The O3 workers are compiling, not merely asked to.
    pub fn o3_running(&self) -> bool {
        self.state == JitRunState::Running && self.pause_reason.is_none()
    }

    /// Work waits: paused by the host or by you, with an app still to compile.
    pub fn paused(&self) -> bool {
        !self.o3_running() && (self.state == JitRunState::Paused || self.pause_reason.is_some())
    }

    fn compiling(&self) -> bool {
        self.fg_active_compiles > 0 || self.o3_running()
    }

    /// Every selected app is ready at O3.
    pub fn all_ready(&self) -> bool {
        self.state == JitRunState::Done || (self.apps_total > 0 && self.apps_ready >= self.apps_total)
    }

    /// The pre-warm in one line: whose functions, how far, what the cache gave and who works.
    fn o3_summary(&self, head: &str) -> String {
        let mut parts = vec![match self.active_app.as_deref() {
            Some(app) => format!("{head} {app}"),
            None => head.to_string(),
        }];
        if self.total > 0 {
            let percent = self.percent.map(|p| format!(" ({}%)", p as u8)).unwrap_or_default();
            parts.push(format!("{}/{} fn{percent}", grouped(self.done), grouped(self.total)));
        }
        if self.compiled > 0 { parts.push(format!("{} compiled", grouped(self.compiled))); }
        if self.linked_from_cache > 0 { parts.push(format!("{} from cache", grouped(self.linked_from_cache))); }
        if self.rate_per_sec >= 0.5 { parts.push(format!("{:.0} fn/s", self.rate_per_sec)); }
        match self.workers {
            0 => {}
            1 => parts.push("1 worker".into()),
            n => parts.push(format!("{n} workers")),
        }
        parts.join(" \u{b7} ")
    }

    /// What the menu bar says. Code that waits for the JIT goes before the background's O3.
    pub fn badge(&self) -> JitBadge {
        if self.fg_active_compiles > 0 {
            let app = self.fg_active_app.as_deref();
            let mut tooltip = format!("{} waits for Relax", app.unwrap_or("An app"));
            if self.fg_stall_ms >= 100 { tooltip.push_str(&format!(" ({:.1} s)", self.fg_stall_ms as f64 / 1000.0)); }
            return JitBadge { tone: JitTone::Busy, text: format!("Relax {}", app.unwrap_or("O1")), percent: None, tooltip };
        }
        let text = self.active_app.as_deref().map_or_else(|| "O3".to_string(), |app| format!("O3 {app}"));
        let percent = self.percent.map(|p| p as u8);
        if self.o3_running() {
            let head = match self.tier {
                Some(JitTier::IdleCatalog) => "Relax O3 for apps not open:",
                _ => "Relax O3:",
            };
            return JitBadge { tone: JitTone::Busy, text, percent, tooltip: self.o3_summary(head) };
        }
        if self.paused() {
            let reason = self.pause_reason.map_or("waiting", JitPauseReason::text);
            let tooltip = self.o3_summary(&format!("Relax O3 paused ({reason}):"));
            // A pause of the host's own comes and goes with the UI: the pill keeps its words and
            // width through it, so the bar does not jump. Yours says so.
            return match self.pause_reason {
                Some(JitPauseReason::User) => JitBadge { tone: JitTone::Paused, text: "O3 paused".into(), percent: None, tooltip },
                _ => JitBadge { tone: JitTone::Paused, text, percent, tooltip },
            };
        }
        let (tone, tooltip) = if self.state == JitRunState::Failed {
            (JitTone::Failed, format!("Relax O3 stopped: {}", self.last_error.as_deref().unwrap_or("an error")))
        } else if self.all_ready() {
            (JitTone::Idle, "Relax Compiler: all active apps ready".to_string())
        } else if self.apps_total > 0 {
            (JitTone::Idle, format!("Relax Compiler: idle \u{b7} {}/{} apps warm", self.apps_ready, self.apps_total))
        } else {
            (JitTone::Idle, "Relax Compiler: idle".to_string())
        };
        JitBadge { tone, text: String::new(), percent: None, tooltip }
    }
}

/// `1240` as `1,240`.
pub(crate) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 { out.push(','); }
        out.push(c);
    }
    out
}

/// How the menu bar shows the JIT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JitTone {
    /// Compiling now: the pill in the accent, filled as far as the work is.
    Busy,
    /// Work waits: the same pill, quiet.
    Paused,
    /// Nothing to do: the chip alone, like the icons beside it.
    #[default]
    Idle,
    /// The pre-warm stopped on an error: the chip in orange.
    Failed,
    /// No pre-warm answers here: the chip at the bar's unavailable alpha.
    Unavailable,
}

/// The menu bar's JIT item.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JitBadge {
    pub tone: JitTone,
    /// The pill's words; the chip alone has none.
    pub text: String,
    /// How far the work is: whole percents, so the bar redraws once for each.
    pub percent: Option<u8>,
    pub tooltip: String,
}

impl JitBadge {
    /// Where no pre-warm answers: `reason` says why.
    fn unavailable(reason: &str) -> Self {
        Self { tone: JitTone::Unavailable, text: String::new(), percent: None, tooltip: format!("Relax Compiler: {reason}") }
    }

    /// Something compiles: the WM looks at the JIT more often.
    pub fn active(&self) -> bool {
        self.tone == JitTone::Busy
    }

    /// What the settings' "when active" shows: the JIT compiling, work waiting, or a stop.
    pub fn worth_showing(&self) -> bool {
        matches!(self.tone, JitTone::Busy | JitTone::Paused | JitTone::Failed)
    }

    /// A pill with words, or the chip alone.
    pub fn pill(&self) -> bool {
        !self.text.is_empty()
    }

    /// How far the work is, from 0 to 1.
    pub fn progress(&self) -> Option<f32> {
        self.percent.map(|p| p as f32 / 100.0)
    }

    pub fn label(&self) -> String {
        match self.percent {
            Some(percent) => format!("{} {percent}%", self.text),
            None => self.text.clone(),
        }
    }

    /// The text that gives the pill its width: it keeps it while the digits change.
    pub fn widest(&self) -> String {
        match self.percent {
            Some(_) => format!("{} 100%", self.text),
            None => self.text.clone(),
        }
    }
}

/// An app the JIT is starting, as its domain last reported.
#[derive(Clone, Debug, PartialEq)]
pub struct JitLaunch {
    pub app: String,
    /// The host's words for where the launch is (`resolve`, `load`, `link`, `JIT compiling…`).
    pub phase: String,
    /// How far, from 0 to 1, while it compiles; a running app waiting for the JIT has none.
    pub progress: Option<f32>,
}

impl JitLaunch {
    /// A domain compiling: its `percent` (0 to 100) and the host's words.
    pub fn compiling(app: &str, percent: f32, message: &str) -> Self {
        let phase = if message.is_empty() { "compiling" } else { message };
        Self { app: app.to_string(), phase: phase.to_string(), progress: Some((percent / 100.0).clamp(0.0, 1.0)) }
    }

    /// A running domain whose code waits for the JIT (the host's `jit-busy` words).
    pub fn waiting(app: &str, detail: &str) -> Self {
        let phase = detail.trim_start_matches([':', ' ']);
        let phase = if phase.is_empty() { "Relax compiling\u{2026}" } else { phase };
        Self { app: app.to_string(), phase: phase.to_string(), progress: None }
    }

    /// The menu bar's pill for this launch, with `more` others under way.
    fn badge(&self, more: usize) -> JitBadge {
        let mut tooltip = format!("Starting {}: {}", self.app, self.phase);
        if more > 0 { tooltip.push_str(&format!(" (+{more} more)")); }
        let percent = self.progress.map(|p| (p * 100.0) as u8);
        JitBadge { tone: JitTone::Busy, text: format!("Relax {}", self.app), percent, tooltip }
    }
}

/// What a pre-warm button asks of the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrewarmAction {
    Start,
    Pause,
    Resume,
    Cancel,
}

impl PrewarmAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Start => "Pre-warm",
            Self::Pause => "Pause",
            Self::Resume => "Resume",
            Self::Cancel => "Cancel",
        }
    }

    /// The host op it is: a start asks for every app.
    fn request(self) -> PrewarmRequest {
        match self {
            Self::Start => PrewarmRequest::Start("all"),
            Self::Pause => PrewarmRequest::Control(PREWARM_OP_PAUSE),
            Self::Resume => PrewarmRequest::Control(PREWARM_OP_RESUME),
            Self::Cancel => PrewarmRequest::Control(PREWARM_OP_CANCEL),
        }
    }

    pub fn run(self) -> Result<(), String> {
        match self.request() {
            PrewarmRequest::Start(spec) => prewarm_o3_request(spec).map(|_| ()),
            PrewarmRequest::Control(op) => prewarm_o3_control(op),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrewarmRequest {
    Start(&'static str),
    Control(u32),
}

/// Control Center's `Relax O3` card.
#[derive(Clone, Debug, PartialEq)]
pub enum PrewarmCardState {
    Available {
        running: bool,
        paused: bool,
        label: String,
        /// What goes behind the label in brackets; empty without any.
        detail: String,
        /// How far the app being compiled is, from 0 to 1.
        progress: Option<f32>,
        action: PrewarmAction,
    },
    Unavailable {
        reason: String,
    },
}

impl PrewarmCardState {
    /// From the host's JSON, or from the words that say why there is none.
    pub fn from_report(report: Option<&str>) -> Self {
        match report {
            None => Self::Unavailable { reason: "Pre-warm runs on MakepadOS".into() },
            Some(report) => JitStatusSnapshot::parse(report)
                .map_or_else(|| Self::Unavailable { reason: report.to_string() }, |status| Self::from_status(&status)),
        }
    }

    pub fn from_status(status: &JitStatusSnapshot) -> Self {
        let running = status.o3_running();
        let paused = status.paused();
        let app = status.active_app.as_deref();
        let percent = status.percent.map(|p| format!("{}%", p as u8));
        let (label, detail) = if running {
            let label = match (app, &percent) {
                (Some(app), Some(percent)) => format!("{app} · {percent}"),
                (Some(app), None) => app.to_string(),
                (None, Some(percent)) => percent.clone(),
                (None, None) => "Starting".to_string(),
            };
            let mut detail = String::new();
            if status.total > 0 { detail = format!("{}/{}", grouped(status.done), grouped(status.total)); }
            if status.rate_per_sec >= 0.5 {
                if !detail.is_empty() { detail.push_str(" · "); }
                detail.push_str(&format!("{:.0} fn/s", status.rate_per_sec));
            }
            (label, detail)
        } else if paused {
            ("Paused".to_string(), status.pause_reason.map(|r| r.text().to_string()).unwrap_or_default())
        } else if status.state == JitRunState::Failed {
            ("Stopped".to_string(), status.last_error.clone().unwrap_or_default())
        } else if status.all_ready() {
            ("All active apps ready".to_string(), String::new())
        } else if status.apps_total > 0 {
            (format!("Idle · {}/{} apps warm", status.apps_ready, status.apps_total), String::new())
        } else {
            ("Idle".to_string(), String::new())
        };
        // A pause of the host's own ends by itself: there the button can only hold it.
        let action = match (running, paused, status.pause_reason) {
            (_, true, None | Some(JitPauseReason::User)) => PrewarmAction::Resume,
            (true, ..) | (_, true, _) => PrewarmAction::Pause,
            _ => PrewarmAction::Start,
        };
        let progress = status.percent.filter(|_| running || paused).map(|p| p / 100.0);
        Self::Available { running, paused, label, detail, progress, action }
    }

    /// The card's one line under its title.
    pub fn status_line(&self) -> String {
        match self {
            Self::Available { label, detail, .. } if detail.is_empty() => label.clone(),
            Self::Available { label, detail, .. } => format!("{label} ({detail})"),
            Self::Unavailable { reason } => reason.clone(),
        }
    }

    /// What its button does; an unavailable card has none.
    pub fn action(&self) -> Option<PrewarmAction> {
        match self {
            Self::Available { action, .. } => Some(*action),
            Self::Unavailable { .. } => None,
        }
    }
}

/// The last look at the JIT and when to look again. It stays with the WM, which polls it from
/// its timers: each look copies one short report. The apps the JIT is starting come from their
/// domains' reports instead.
#[derive(Default)]
pub struct JitPoll {
    /// The host's JSON, or why there is none.
    report: Option<String>,
    status: Option<JitStatusSnapshot>,
    badge: Option<JitBadge>,
    /// The apps the JIT is starting, by domain, in the order they began.
    launches: Vec<(u32, JitLaunch)>,
    /// When the JIT was last seen compiling.
    compiled_at: f64,
    /// The next look, while there is something to follow; otherwise the WM's own tick looks.
    pub timer: makepad_widgets::Timer,
}

impl JitPoll {
    pub fn look(&mut self, now: f64) {
        self.take(read_status(), now);
    }

    fn take(&mut self, answer: Result<String, i64>, now: f64) {
        match answer {
            Ok(json) => {
                self.status = JitStatusSnapshot::parse(&json);
                self.report = Some(if self.status.is_some() { json } else { "Its report cannot be read".into() });
            }
            // the coordinator is busy: the last report stands
            Err(EAGAIN) if self.report.is_some() => {}
            Err(errno) => {
                self.status = None;
                self.report = Some(match errno {
                    EPERM => "Not allowed here".into(),
                    EAGAIN => "Relax is busy".into(),
                    ENODEV => "Pre-warm is not running".into(),
                    errno => format!("Pre-warm does not answer (error {errno})"),
                });
            }
        }
        self.settle(now, false);
    }

    /// A domain's launch began, moved on or ended. True when the launches changed.
    pub fn set_launch(&mut self, domain: u32, launch: Option<JitLaunch>, now: f64) -> bool {
        let at = self.launches.iter().position(|(d, _)| *d == domain);
        match (at, launch) {
            (Some(i), Some(launch)) if self.launches[i].1 == launch => return false,
            (Some(i), Some(launch)) => self.launches[i].1 = launch,
            (None, Some(launch)) => self.launches.push((domain, launch)),
            (Some(i), None) => { self.launches.remove(i); }
            (None, None) => return false,
        }
        // no look may come to end an ended launch's linger (no pre-warm to poll): it ends now
        self.settle(now, true);
        true
    }

    /// The badge follows what was last seen; a short gap between two compiles keeps the old one.
    fn settle(&mut self, now: f64, at_once: bool) {
        let compiling = self.compiling();
        if compiling { self.compiled_at = now; }
        if at_once || compiling || now - self.compiled_at >= JIT_PILL_LINGER || self.status.is_none() {
            self.badge = self.compose();
        }
    }

    /// An app waiting for the JIT's compiles goes first, then a launch, then the pre-warm; a
    /// host that answers with an error still shows, dimmed, so its panel can say why.
    fn compose(&self) -> Option<JitBadge> {
        let waits = self.status.as_ref().is_some_and(|s| s.fg_active_compiles > 0);
        if let (Some((_, launch)), false) = (self.launches.first(), waits) {
            return Some(launch.badge(self.launches.len() - 1));
        }
        match (&self.status, &self.report) {
            (Some(status), _) => Some(status.badge()),
            (None, Some(reason)) => Some(JitBadge::unavailable(reason)),
            (None, None) => None,
        }
    }

    pub fn report(&self) -> Option<&str> {
        self.report.as_deref()
    }

    pub fn badge(&self) -> Option<&JitBadge> {
        self.badge.as_ref()
    }

    pub fn launches(&self) -> impl Iterator<Item = &JitLaunch> {
        self.launches.iter().map(|(_, launch)| launch)
    }

    fn compiling(&self) -> bool {
        !self.launches.is_empty() || self.status.as_ref().is_some_and(JitStatusSnapshot::compiling)
    }

    /// The pill is up, or has just lost its reason to be.
    pub fn active(&self) -> bool {
        self.compiling() || self.badge.as_ref().is_some_and(JitBadge::active)
    }
}

#[cfg(test)]
mod prewarm_tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn ipc_and_tool_dispatch_covers_start_status_and_controls() {
        assert!(handle_prewarm_o3_ipc(r#"{"wm":{"Close":null}}"#).is_none());

        let log = RefCell::new(Vec::<String>::new());
        let run = |cmd: PrewarmIpcCommand| {
            execute_prewarm_command(
                cmd,
                |spec| {
                    log.borrow_mut().push(format!("req:{spec}"));
                    Ok(2)
                },
                || Ok("{\"state\":\"running\",\"done\":10,\"total\":20}".to_string()),
                |op| {
                    log.borrow_mut().push(format!("ctl:{op}"));
                    Ok(())
                },
            )
        };

        let start = run(parse_prewarm_tool_args(r#"{"app":"browser,code"}"#).unwrap()).unwrap();
        assert!(start.contains("\"queued\":2"));
        assert!(start.contains("\"done\":10,\"total\":20"));

        let status = run(parse_prewarm_tool_args("{}").unwrap()).unwrap();
        assert!(status.contains("\"state\":\"running\""));

        let paused = run(parse_prewarm_tool_args(r#"{"action":"pause"}"#).unwrap()).unwrap();
        assert!(paused.contains("\"state\":\"running\""));
        let _ = run(parse_prewarm_tool_args(r#"{"action":"resume"}"#).unwrap()).unwrap();
        let _ = run(parse_prewarm_tool_args(r#"{"action":"cancel"}"#).unwrap()).unwrap();

        assert_eq!(
            *log.borrow(),
            vec![
                "req:browser,code".to_string(),
                format!("ctl:{PREWARM_OP_PAUSE}"),
                format!("ctl:{PREWARM_OP_RESUME}"),
                format!("ctl:{PREWARM_OP_CANCEL}"),
            ]
        );

        // Unknown app ids are rejected before hitting the host ABI.
        let bad = run(parse_prewarm_tool_args(r#"{"app":"does_not_exist"}"#).unwrap());
        assert!(bad.is_err());

        // Reply framing preserves valid JSON for both Ok and Err outcomes.
        let ok_frame = format_prewarm_ipc_reply(Ok("{\"state\":\"idle\"}".to_string()));
        assert_eq!(
            ok_frame,
            "{\"prewarm_o3_reply\":{\"ok\":true,\"data\":{\"state\":\"idle\"}}}"
        );
        let err_frame = format_prewarm_ipc_reply(Err("bad \"app\"".to_string()));
        assert_eq!(
            err_frame,
            "{\"prewarm_o3_reply\":{\"ok\":false,\"error\":\"bad \\\"app\\\"\"}}"
        );
    }

    fn status(json: &str) -> JitStatusSnapshot {
        JitStatusSnapshot::parse(json).unwrap()
    }

    fn card(json: &str) -> PrewarmCardState {
        PrewarmCardState::from_report(Some(json))
    }

    const RICH: &str = r#"{"state":"running","active_app":"msh","tier":"active_app","pause_reason":null,"done":1240,"total":2950,"compiled":1100,
        "percent":42.4,"rate_per_sec":38.2,"apps_ready":3,"apps_total":12,"fg_active_compiles":0,"fg_active_app":null,"fg_stall_ms":0}"#;

    #[test]
    fn the_report_is_read_from_hosts_old_and_new() {
        let rich = status(RICH);
        assert_eq!((rich.state, rich.active_app.as_deref(), rich.tier), (JitRunState::Running, Some("msh"), Some(JitTier::ActiveApp)));
        assert_eq!((rich.done, rich.total, rich.compiled, rich.apps_ready, rich.apps_total), (1240, 2950, 1100, 3, 12));
        assert_eq!((rich.percent, rich.rate_per_sec, rich.pause_reason), (Some(42.4), 38.2, None));

        let old = status(r#"{"state":"paused","app":"code","done":7,"total":12,"already_compiled":2,"linked_from_cache":3,"compiled_o3":2,
            "paused":true,"workers":4,"queued":["msh"],"completed":[],"last_error":null,"pause_reason":"ui_busy","apps_ready":1,"apps_total":4}"#);
        assert_eq!((old.state, old.active_app.as_deref(), old.pause_reason), (JitRunState::Paused, Some("code"), Some(JitPauseReason::UiBusy)));
        assert_eq!((old.compiled, old.percent.map(|p| p as u8), old.fg_active_compiles, old.tier), (2, Some(58), 0, None));

        assert_eq!(status(r#"{"state":"idle","app":"","total":0}"#), JitStatusSnapshot::default());
        for bad in ["", "null", "{}", "not json"] { assert_eq!(JitStatusSnapshot::parse(bad), None, "{bad}"); }
    }

    #[test]
    fn the_card_says_what_the_prewarm_does_and_offers_what_helps() {
        let shown = |json: &str| {
            let card = card(json);
            let PrewarmCardState::Available { running, paused, .. } = card else { panic!("{card:?}") };
            (running, paused, card.status_line(), card.action().unwrap().label())
        };
        let line = |text: &str| text.to_string();
        assert_eq!(shown(RICH), (true, false, line("msh · 42% (1,240/2,950 · 38 fn/s)"), "Pause"));
        assert_eq!(shown(r#"{"state":"paused","pause_reason":"ui_busy","app":"msh"}"#), (false, true, line("Paused (UI busy)"), "Pause"));
        assert_eq!(shown(r#"{"state":"running","pause_reason":"memory_pressure"}"#), (false, true, line("Paused (memory is low)"), "Pause"));
        assert_eq!(shown(r#"{"state":"paused","pause_reason":"user_paused"}"#), (false, true, line("Paused (by you)"), "Resume"));
        assert_eq!(shown(r#"{"state":"idle","apps_ready":3,"apps_total":12}"#), (false, false, line("Idle · 3/12 apps warm"), "Pre-warm"));
        assert_eq!(shown(r#"{"state":"done","apps_ready":3,"apps_total":12}"#), (false, false, line("All active apps ready"), "Pre-warm"));
        assert_eq!(shown(r#"{"state":"failed","last_error":"no store"}"#), (false, false, line("Stopped (no store)"), "Pre-warm"));
        // an app waiting for its own O1 compiles is not the pre-warm at work
        assert_eq!(shown(r#"{"state":"idle","apps_ready":1,"apps_total":2,"fg_active_compiles":4}"#).0, false);

        for report in [None, Some("Pre-warm is not running"), Some("{}")] {
            let card = PrewarmCardState::from_report(report);
            assert!(matches!(card, PrewarmCardState::Unavailable { .. }) && card.action().is_none(), "{card:?}");
        }
    }

    #[test]
    fn the_pill_puts_waiting_code_first_and_outlives_short_gaps() {
        let badge = |json: &str| status(json).badge();
        let o3 = badge(RICH);
        assert_eq!((o3.active(), o3.label().as_str(), o3.widest().as_str()), (true, "O3 msh 42%", "O3 msh 100%"));
        assert_eq!(badge(r#"{"state":"running","percent":64}"#).label(), "O3 64%");
        assert_eq!(badge(r#"{"state":"running","app":"msh","percent":64,"fg_active_compiles":2}"#).label(), "Relax O1");
        let waits = badge(r#"{"state":"paused","pause_reason":"ui_busy","fg_active_compiles":2,"fg_active_app":"msh","fg_stall_ms":1240}"#);
        assert_eq!((waits.label().as_str(), waits.tooltip.as_str()), ("Relax msh", "msh waits for Relax (1.2 s)"));
        assert!(!badge(r#"{"state":"paused","pause_reason":"ui_busy"}"#).active());

        let mut poll = JitPoll::default();
        let idle = || Ok(r#"{"state":"idle"}"#.to_string());
        poll.take(idle(), 10.0);
        assert!(!poll.active());
        poll.take(Ok(RICH.into()), 11.0);
        poll.take(Err(EAGAIN), 11.4);
        assert!(poll.active() && poll.report() == Some(RICH), "a busy host leaves the last report");
        poll.take(idle(), 11.8);
        assert!(poll.active() && poll.badge() == Some(&o3), "a gap between two compiles");
        poll.take(idle(), 12.9);
        assert!(!poll.active() && !poll.badge().unwrap().active());
        poll.take(Err(ENODEV), 13.0);
        let gone = poll.badge().unwrap();
        assert_eq!((gone.tone, gone.pill(), gone.tooltip.as_str()), (JitTone::Unavailable, false, "Relax Compiler: Pre-warm is not running"));
        assert_eq!(PrewarmCardState::from_report(poll.report()), PrewarmCardState::Unavailable { reason: "Pre-warm is not running".into() });
    }

    /// The report as the host writes it: the ABI's snapshot, then what the coordinator adds.
    fn host_report(state: makepad_os_abi::jit_prewarm::PrewarmState, pause: &str, last_error: Option<&str>) -> String {
        use makepad_os_abi::jit_prewarm::{PrewarmState, PrewarmStatusSnapshot};
        let walk = matches!(state, PrewarmState::Running | PrewarmState::Paused);
        let mut json = PrewarmStatusSnapshot {
            state,
            app: if walk { "browser".into() } else { String::new() },
            done: if walk { 1240 } else { 0 },
            total: if walk { 2950 } else { 0 },
            already_compiled: 1240,
            linked_from_cache: 312,
            compiled_o3: 96,
            compiled_fallback: 0,
            elapsed_ms: 48_210,
            paused: state == PrewarmState::Paused,
            workers: 4,
            queued: if walk { vec!["code".into(), "msh".into()] } else { Vec::new() },
            completed: vec!["makepad-wm".into(), "settings".into()],
            last_error: last_error.map(str::to_string),
        }
        .to_json();
        json.pop();
        let ready = if state == PrewarmState::Done { 5 } else { 2 };
        json.push_str(&format!(r#","pause_reason":{pause},"apps_ready":{ready},"apps_total":5}}"#));
        json
    }

    #[test]
    fn the_hosts_report_reads_as_the_bar_shows_it() {
        use makepad_os_abi::jit_prewarm::PrewarmState as S;
        let seen = |state, pause, error| {
            let status = status(&host_report(state, pause, error));
            let badge = status.badge();
            (badge.tone, badge.label(), badge.active(), badge.progress(), badge.tooltip)
        };
        let walk = "browser \u{b7} 1,240/2,950 fn (42%) \u{b7} 96 compiled \u{b7} 312 from cache \u{b7} 4 workers";
        assert_eq!(seen(S::Running, "null", None),
            (JitTone::Busy, "O3 browser 42%".to_string(), true, Some(0.42), format!("Relax O3: {walk}")));
        assert_eq!(seen(S::Running, r#""ui_busy""#, None),
            (JitTone::Paused, "O3 browser 42%".to_string(), false, Some(0.42), format!("Relax O3 paused (UI busy): {walk}")));
        assert_eq!(seen(S::Paused, r#""user_paused""#, None),
            (JitTone::Paused, "O3 paused".to_string(), false, None, format!("Relax O3 paused (by you): {walk}")));
        assert_eq!(seen(S::Idle, "null", None),
            (JitTone::Idle, String::new(), false, None, "Relax Compiler: idle \u{b7} 2/5 apps warm".to_string()));
        assert_eq!(seen(S::Done, "null", None),
            (JitTone::Idle, String::new(), false, None, "Relax Compiler: all active apps ready".to_string()));
        assert_eq!(seen(S::Failed, "null", Some("no store")),
            (JitTone::Failed, String::new(), false, None, "Relax O3 stopped: no store".to_string()));

        let running = status(&host_report(S::Running, "null", None));
        assert_eq!((running.workers, running.linked_from_cache, running.compiled), (4, 312, 96));
        assert_eq!((running.queued.as_slice(), running.completed.as_slice()), (&["code".to_string(), "msh".to_string()][..], &["makepad-wm".to_string(), "settings".to_string()][..]));
        // the bar's "when active": work and stops show, an idle JIT and a missing host do not
        for (state, pause, shown) in [(S::Running, "null", true), (S::Running, r#""ui_busy""#, true), (S::Failed, "null", true), (S::Idle, "null", false), (S::Done, "null", false)] {
            assert_eq!(status(&host_report(state, pause, Some("no store"))).badge().worth_showing(), shown, "{state:?} {pause}");
        }
        assert!(!JitBadge::unavailable("Pre-warm is not running").worth_showing());
    }

    #[test]
    fn an_app_starting_keeps_the_jit_busy_while_the_prewarm_idles() {
        let terminal = || JitLaunch::compiling("Terminal", 42.5, "load");
        let mut poll = JitPoll::default();
        poll.take(Ok(host_report(makepad_os_abi::jit_prewarm::PrewarmState::Idle, "null", None)), 1.0);
        assert!(!poll.active() && poll.badge().is_some_and(|b| b.tone == JitTone::Idle));

        assert!(poll.set_launch(7, Some(terminal()), 1.1));
        assert!(!poll.set_launch(7, Some(terminal()), 1.15), "the same report again changes nothing");
        let busy = poll.badge().unwrap();
        assert!(poll.active() && busy.active());
        assert_eq!((busy.label().as_str(), busy.tooltip.as_str(), busy.progress()), ("Relax Terminal 42%", "Starting Terminal: load", Some(0.42)));

        assert!(poll.set_launch(8, Some(JitLaunch::waiting("Notes", ": ")), 1.2));
        assert_eq!(poll.badge().unwrap().tooltip, "Starting Terminal: load (+1 more)");
        assert!(poll.set_launch(7, None, 1.3));
        let notes = poll.badge().unwrap();
        assert_eq!((notes.label().as_str(), notes.tooltip.as_str()), ("Relax Notes", "Starting Notes: Relax compiling\u{2026}"));
        assert_eq!(poll.launches().map(|l| l.app.as_str()).collect::<Vec<_>>(), ["Notes"]);
        assert!(poll.set_launch(8, None, 1.4));
        assert!(!poll.active() && poll.badge().is_some_and(|b| b.tone == JitTone::Idle), "an ended launch leaves the pill at once");
        assert!(!poll.set_launch(8, None, 1.5));

        // a desktop without a pre-warm (no report): the item comes with the launch and goes with it
        let mut desk = JitPoll::default();
        desk.set_launch(3, Some(JitLaunch::compiling("Files", 120.0, "")), 0.0);
        assert_eq!(desk.badge().map(|b| (b.label(), b.tooltip.clone())), Some(("Relax Files 100%".to_string(), "Starting Files: compiling".to_string())));
        desk.set_launch(3, None, 0.1);
        assert!(desk.badge().is_none() && !desk.active());
    }

    #[test]
    fn a_refused_clear_says_what_to_do() {
        assert!(clear_refusal(EBUSY).contains("cancel the pre-warm"));
        for other in [EAGAIN, ENOMEM, 5] { assert!(!clear_refusal(other).contains("compiling"), "{other}"); }
        assert!(clear_refusal(ENODEV).contains("cannot clear"));
        if !prewarm_o3_available() {
            assert_eq!(clear_cache(), Err(clear_refusal(ENOSYS)));
            assert!(!OWED.due(Some(&CacheClear::Done)), "a refused clear measures nothing");
        }
    }

    #[test]
    fn a_clear_is_measured_when_it_is_over_and_when_its_last_files_are_gone() {
        use CacheClear::*;
        let owed = Owed::new();
        // Each report the page sees, and whether it measures then.
        let measures = |reports: &[CacheClear]| reports.iter().map(|at| {
            let due = owed.due(Some(at));
            if due { owed.measured(Some(at)); }
            due
        }).collect::<Vec<_>>();
        assert_eq!(measures(&[Ready, Reclaiming, Done]), [false; 3], "nothing was cleared");
        owed.cleared();
        assert_eq!(measures(&[Running, Reclaiming, Reclaiming, Done, Done]), [false, true, false, true, false]);
        owed.cleared();
        assert_eq!(measures(&[Running, Done, Done]), [false, true, false]);
        owed.cleared();
        assert_eq!(measures(&[Reclaiming, Ready, Ready]), [true, true, false], "a pre-warm took over");
    }

    #[test]
    fn a_measurement_from_before_a_clear_counts_for_nothing() {
        static METER: Meter = Meter::new();
        let mut scan = None;
        assert!(!METER.measure(|| 1 << 20, |_| Err(std::io::ErrorKind::OutOfMemory.into())));
        assert!(METER.measure(|| 8 << 20, |s| { scan = Some(s); Ok(()) }), "a failed start leaves nothing measuring");
        assert!(!METER.measure(|| 0, |_| panic!("one at a time")));
        METER.forget();
        scan.take().unwrap()();
        assert_eq!(METER.kib(), None, "the old total");
        assert!(METER.measure(|| 2 << 20, |s| { s(); Ok(()) }));
        assert_eq!(METER.kib(), Some(2048));
        METER.forget();
        assert_eq!(METER.kib(), None);
    }

    #[test]
    fn each_prewarm_button_asks_the_host_its_own_op() {
        let asks = [PrewarmAction::Start, PrewarmAction::Pause, PrewarmAction::Resume, PrewarmAction::Cancel]
            .map(|action| (action.label(), action.request()));
        assert_eq!(asks, [
            ("Pre-warm", PrewarmRequest::Start("all")),
            ("Pause", PrewarmRequest::Control(PREWARM_OP_PAUSE)),
            ("Resume", PrewarmRequest::Control(PREWARM_OP_RESUME)),
            ("Cancel", PrewarmRequest::Control(PREWARM_OP_CANCEL)),
        ]);
    }
}
