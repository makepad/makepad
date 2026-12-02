//! External event-driven Design Preview AI listener (`makepad-design-listener`).
//!
//! Runs outside Makepad Town (spawned by the main orchestrator, never by Town
//! itself), waits reactively on `devhub preview wait` for user feedback or
//! compile errors, drives ONE persistent warm [`DesignWorker`] (`Astra Fast`,
//! `Astra Med`, `Neon Low`, `Neon Med`, `Neon High`), streams coalesced
//! thought/code deltas back into Town's live Stream Drawer via
//! `devhub preview progress`, publishes validated revisions/branches via
//! `devhub preview update`, and emits structured NDJSON lifecycle reports to
//! stdout so the parent orchestrator sees every action taken.

use crate::providers::design_worker::{DesignEngine, DesignEvent, DesignPrompt, DesignWorker};
use makepad_strict_json::{self as json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const DEFAULT_COALESCE_INTERVAL: Duration = Duration::from_millis(75);
const DEFAULT_COALESCE_BYTES: usize = 64;
const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(180);
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 60;
const STATUS_JSON_THROTTLE: Duration = Duration::from_millis(150);
const LIVE_EDITS_POLL_INTERVAL: Duration = Duration::from_millis(150);
const LIVE_EDITS_DIR_ENV: &str = "MAKEPAD_LIVE_EDITS_DIR";
const MAX_COMPILE_HEAL_ATTEMPTS: u8 = 2;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
/// Splash background rule shared by every prototype, edit and heal prompt: a bare `View`
/// paints no background, so its `draw_bg.color` divider lines and fills render invisible.
const SOLID_VIEW_RULE: &str = "NEVER use bare `View{}` with `draw_bg.color` (bare `View` does not paint a background unless `show_bg: true`!). ALWAYS use `SolidView{}` for solid fills & 1px divider lines (`SolidView{ height: 1 width: Fill draw_bg.color: #262e3b }` / `SolidView{ width: 1 height: Fill draw_bg.color: #262e3b }`) and `RoundedView{}` for rounded cards/pills/borders.";

/// Usage banner for `makepad-design-listener`.
pub const USAGE: &str = "\
usage: makepad-design-listener (--preview <ID>... | --all | --watch-live-edits | --watch-designs) [options]

options:
  --preview <ID>        Watch a specific preview ID (repeatable, e.g. --preview P1)
  --all                 Watch previews, Shift+F10 live-edits, and Co-op Designs (all enabled by default)
  --watch-live-edits    Watch Shift+F10 live-edit packages (auto-creates Town prototypes for mode=prototype)
  --no-live-edits       Disable Shift+F10 live-edits watching (even with --all)
  --live-edits-dir <p>  Override live-edits directory (default: <repo>/local/screencap/live-edits)
  --watch-designs       Watch local Co-op Designs (`devhub design wait` edit requests & owner final submissions)
  --no-designs          Disable Co-op Designs watching (even with --all)
  --backend <name>      astra-fast (default) | astra-med | neon-low | neon-med | neon-high
  --makepad <path>      Path to the makepad CLI binary (auto-discovered if omitted)
  --once                Process one actionable turn and exit
  --dry-run-mock        Run offline with a deterministic local mock worker (no LLM/CLI)
  -h, --help            Show this help text";

/// Parsed CLI configuration for [`DesignListener`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerConfig {
    pub previews: Vec<String>,
    pub watch_all: bool,
    pub watch_live_edits: bool,
    pub live_edits_dir: Option<PathBuf>,
    pub watch_designs: bool,
    pub backend: DesignEngine,
    pub makepad_bin: Option<PathBuf>,
    pub once: bool,
    pub dry_run_mock: bool,
    pub turn_timeout: Duration,
    pub coalesce_interval: Duration,
    pub coalesce_bytes: usize,
}

impl Default for ListenerConfig {
    fn default() -> Self {
        Self {
            previews: Vec::new(),
            watch_all: false,
            watch_live_edits: false,
            live_edits_dir: None,
            watch_designs: false,
            backend: DesignEngine::AstraFast,
            makepad_bin: None,
            once: false,
            dry_run_mock: false,
            turn_timeout: DEFAULT_TURN_TIMEOUT,
            coalesce_interval: DEFAULT_COALESCE_INTERVAL,
            coalesce_bytes: DEFAULT_COALESCE_BYTES,
        }
    }
}

/// Result of parsing CLI arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseArgsOutcome {
    Run(ListenerConfig),
    Help,
}

/// Parse `makepad-design-listener` CLI arguments (without argv[0]).
pub fn parse_args<S: AsRef<str>>(args: &[S]) -> Result<ParseArgsOutcome, String> {
    let mut cfg = ListenerConfig::default();
    let mut explicit_live_edits: Option<bool> = None;
    let mut explicit_designs: Option<bool> = None;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_ref();
        match arg {
            "-h" | "--help" => return Ok(ParseArgsOutcome::Help),
            "--all" => {
                cfg.watch_all = true;
                i += 1;
            }
            "--watch-live-edits" => {
                explicit_live_edits = Some(true);
                i += 1;
            }
            "--no-live-edits" => {
                explicit_live_edits = Some(false);
                i += 1;
            }
            "--watch-designs" => {
                explicit_designs = Some(true);
                i += 1;
            }
            "--no-designs" => {
                explicit_designs = Some(false);
                i += 1;
            }
            "--live-edits-dir" => {
                let val = args
                    .get(i + 1)
                    .map(AsRef::as_ref)
                    .filter(|v| !v.is_empty())
                    .ok_or("--live-edits-dir requires a path")?;
                cfg.live_edits_dir = Some(PathBuf::from(val));
                i += 2;
            }
            "--once" => {
                cfg.once = true;
                i += 1;
            }
            "--dry-run-mock" => {
                cfg.dry_run_mock = true;
                i += 1;
            }
            "--preview" => {
                let id = args
                    .get(i + 1)
                    .map(AsRef::as_ref)
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .ok_or("--preview requires a preview ID (e.g. P1)")?;
                if !cfg.previews.iter().any(|existing| existing == id) {
                    cfg.previews.push(id.to_string());
                }
                i += 2;
            }
            "--backend" => {
                let val = args
                    .get(i + 1)
                    .map(AsRef::as_ref)
                    .ok_or("--backend requires a value")?;
                cfg.backend = DesignEngine::from_id(val).ok_or_else(|| {
                    format!(
                        "unknown --backend {val:?} (expected astra-fast, astra-med, neon-low, neon-med, or neon-high)"
                    )
                })?;
                i += 2;
            }
            "--makepad" => {
                let val = args
                    .get(i + 1)
                    .map(AsRef::as_ref)
                    .filter(|v| !v.is_empty())
                    .ok_or("--makepad requires a path")?;
                cfg.makepad_bin = Some(PathBuf::from(val));
                i += 2;
            }
            other => {
                return Err(format!("unknown argument {other:?}\n\n{USAGE}"));
            }
        }
    }
    cfg.watch_live_edits =
        explicit_live_edits.unwrap_or_else(|| cfg.watch_all || cfg.live_edits_dir.is_some());
    cfg.watch_designs = explicit_designs.unwrap_or(cfg.watch_all);
    if cfg.previews.is_empty() && !cfg.watch_all && !cfg.watch_live_edits && !cfg.watch_designs {
        return Err(format!(
            "pass at least one --preview <ID>, --all, --watch-live-edits, or --watch-designs\n\n{USAGE}"
        ));
    }
    Ok(ParseArgsOutcome::Run(cfg))
}

/// Resolve the Shift+F10 live-edits directory, matching
/// `widgets/core/src/live_annotate.rs::live_edits_dir()` and
/// `screen_cap::repo_screencap_dir().join("live-edits")`.
pub fn resolve_live_edits_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir.to_path_buf();
    }
    if let Some(env_dir) = std::env::var_os(LIVE_EDITS_DIR_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(env_dir);
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(|h| PathBuf::from(h).join("makepad"));
    let starts = [std::env::current_exe().ok(), std::env::current_dir().ok(), home];
    for start in starts.into_iter().flatten() {
        for root in start.ancestors() {
            if root.join("platform/Cargo.toml").is_file()
                && root.join("widgets/Cargo.toml").is_file()
            {
                return main_repo_checkout(root)
                    .join("local")
                    .join("screencap")
                    .join("live-edits");
            }
        }
    }
    std::env::temp_dir()
        .join("makepad-screencap")
        .join("live-edits")
}

fn main_repo_checkout(dir: &Path) -> PathBuf {
    let linked = std::fs::read_to_string(dir.join(".git")).ok().and_then(|text| {
        let gitdir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        let gitdir = if gitdir.is_absolute() {
            gitdir
        } else {
            dir.join(gitdir)
        };
        let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
        let common = gitdir.join(common.trim());
        std::fs::canonicalize(common)
            .ok()?
            .parent()
            .map(Path::to_path_buf)
    });
    linked.unwrap_or_else(|| dir.to_path_buf())
}

/// Locate the `makepad` CLI executable when `--makepad` is not explicitly given.
pub fn discover_makepad_bin(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(format!("--makepad binary not found at {}", path.display()));
    }
    let exe_name = if cfg!(windows) { "makepad.exe" } else { "makepad" };
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("target/host").join(exe_name));
        candidates.push(cwd.join("target/release").join(exe_name));
    }
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            candidates.push(dir.join(exe_name));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("host").join(exe_name));
                candidates.push(parent.join("release").join(exe_name));
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            candidates.push(dir.join(exe_name));
        }
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            "makepad binary not found (pass --makepad <path> or place makepad on PATH)".to_string()
        })
}

/// One visual pin or drawn region comment from `devhub preview`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreviewAnnotationInfo {
    pub num: u32,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub widget_path: String,
    pub widget_text: String,
    pub comment: String,
}

impl PreviewAnnotationInfo {
    pub fn from_value(v: &Value) -> Option<Self> {
        let num = u32::try_from(v.get("num")?.as_u64()?).ok()?;
        let as_f64 = |val: &Value| match val {
            Value::F64(f) if f.is_finite() => Some(*f),
            Value::Int(i) => Some(*i as f64),
            _ => None,
        };
        let str_or_empty = |key: &str| {
            v.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        Some(Self {
            num,
            x: as_f64(v.get("x")?)?,
            y: as_f64(v.get("y")?)?,
            w: as_f64(v.get("w")?)?,
            h: as_f64(v.get("h")?)?,
            widget_path: str_or_empty("widget_path"),
            widget_text: str_or_empty("widget_text"),
            comment: str_or_empty("comment"),
        })
    }

    pub fn format_line(&self) -> String {
        let rect = format!(
            "[{},{} {}x{}]",
            self.x.round() as i64,
            self.y.round() as i64,
            self.w.round() as i64,
            self.h.round() as i64,
        );
        let target = match (self.widget_path.is_empty(), self.widget_text.is_empty()) {
            (false, false) => format!(" ({} | {:?})", self.widget_path, self.widget_text),
            (false, true) => format!(" ({})", self.widget_path),
            (true, false) => format!(" ({:?})", self.widget_text),
            (true, true) => String::new(),
        };
        let comment = self.comment.trim();
        if comment.is_empty() {
            format!("#{} {rect}{target}", self.num)
        } else {
            format!("#{} {rect}{target}: {comment}", self.num)
        }
    }
}

/// One revision entry from `PreviewRecord.revisions`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreviewRevisionInfo {
    pub rev: u32,
    pub parent_rev: Option<u32>,
    pub branch: String,
    pub label: String,
}

impl PreviewRevisionInfo {
    pub fn from_value(v: &Value) -> Option<Self> {
        let rev = u32::try_from(v.get("rev")?.as_u64()?).ok()?;
        let parent_rev = v
            .get("parent_rev")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let branch = v
            .get("branch")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or("main")
            .to_string();
        let label = v
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Some(Self {
            rev,
            parent_rev,
            branch,
            label,
        })
    }
}

/// Parsed snapshot of one `devhub preview` JSON record.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreviewSnapshot {
    pub id: String,
    pub rev: u32,
    pub from: String,
    pub title: String,
    pub question: String,
    pub size: Option<(u32, u32)>,
    pub source: String,
    pub compile_ok: Option<bool>,
    pub compile_errors: Vec<String>,
    pub status: String,
    pub verdict_text: Option<String>,
    pub verdict_ms: Option<u64>,
    pub verdict_rev: Option<u32>,
    pub verdict_image: Option<String>,
    pub annotations: Vec<PreviewAnnotationInfo>,
    pub revisions: Vec<PreviewRevisionInfo>,
}

impl PreviewSnapshot {
    pub fn from_value(v: &Value) -> Option<Self> {
        let text = |key: &str| {
            v.get(key)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        };
        let rev = u32::try_from(v.get("rev")?.as_u64()?).ok()?;
        let size = text("size").and_then(|s| parse_size_str(&s));
        let compile_errors = v
            .get("compile_errors")
            .and_then(Value::as_arr)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let annotations = v
            .get("annotations")
            .and_then(Value::as_arr)
            .map(|arr| {
                arr.iter()
                    .filter_map(PreviewAnnotationInfo::from_value)
                    .collect()
            })
            .unwrap_or_default();
        let revisions = v
            .get("revisions")
            .and_then(Value::as_arr)
            .map(|arr| {
                arr.iter()
                    .filter_map(PreviewRevisionInfo::from_value)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            id: v.get("id")?.as_str()?.to_string(),
            rev,
            from: text("from").unwrap_or_default(),
            title: text("title").unwrap_or_default(),
            question: text("question").unwrap_or_default(),
            size,
            source: v
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            compile_ok: v.get("compile_ok").and_then(Value::as_bool),
            compile_errors,
            status: v
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .to_string(),
            verdict_text: text("verdict_text"),
            verdict_ms: v.get("verdict_ms").and_then(Value::as_u64),
            verdict_rev: v
                .get("verdict_rev")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok()),
            verdict_image: text("verdict_image"),
            annotations,
            revisions,
        })
    }

    pub fn parse_json_line(line: &str) -> Result<Self, String> {
        let v = json::parse_depth(line.trim().as_bytes(), json::TOOL_JSON_DEPTH)
            .map_err(|e| format!("invalid preview JSON: {e}"))?;
        if let Some(err) = v.get("err").and_then(Value::as_str) {
            return Err(err.to_string());
        }
        Self::from_value(&v).ok_or_else(|| "missing required preview fields".to_string())
    }

    pub fn effective_verdict_rev(&self) -> u32 {
        self.verdict_rev.unwrap_or(self.rev).max(1)
    }

    pub fn revision(&self, rev: u32) -> Option<&PreviewRevisionInfo> {
        self.revisions.iter().find(|r| r.rev == rev)
    }

    pub fn is_feedback_actionable(&self) -> bool {
        matches!(self.status.as_str(), "feedback" | "rejected")
    }

    pub fn is_compile_error_actionable(&self) -> bool {
        self.status == "pending"
            && self.compile_ok == Some(false)
            && !self.compile_errors.is_empty()
    }
}

fn parse_size_str(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    let w = w.parse::<u32>().ok().filter(|&n| n > 0)?;
    let h = h.parse::<u32>().ok().filter(|&n| n > 0)?;
    Some((w, h))
}

/// Choose `(parent_rev, branch)` for a new revision produced from `snap`.
///
/// - If `verdict_rev == latest_rev` on the current branch -> keeps the current
///   branch with `parent_rev = verdict_rev`.
/// - If `verdict_rev < latest_rev` (the user requested changes from an older
///   revision) -> allocates the first unused `opt-v<verdict_rev>-<n>` branch
///   name with `parent_rev = verdict_rev`.
pub fn choose_branch_and_parent(snap: &PreviewSnapshot) -> (u32, String) {
    let parent_rev = snap.effective_verdict_rev();
    let base_branch = snap
        .revision(parent_rev)
        .map(|r| r.branch.as_str())
        .filter(|b| !b.is_empty())
        .unwrap_or("main");
    if parent_rev >= snap.rev {
        return (parent_rev, base_branch.to_string());
    }
    let mut n = 1u32;
    loop {
        let candidate = format!("opt-v{parent_rev}-{n}");
        if !snap.revisions.iter().any(|r| r.branch == candidate) {
            return (parent_rev, candidate);
        }
        n += 1;
    }
}

/// Guard CLI flag values against `devhub preview`'s `!v.starts_with("--")` rule.
pub fn sanitize_cli_arg_value(value: &str) -> String {
    if value.starts_with("--") {
        format!(" {value}")
    } else {
        value.to_string()
    }
}

/// Shift+F10 live-edit package read from `<live_edits_dir>/<id>.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveEditRequest {
    pub id: String,
    pub app: String,
    pub window_title: String,
    pub source: String,
    /// `"prototype"` (Design prototype in Town) or `"live_edit"` (default).
    pub mode: String,
    pub note: String,
    pub image_png: String,
    pub annotations: Vec<PreviewAnnotationInfo>,
    pub at_ms: u64,
}

impl LiveEditRequest {
    pub fn from_value(v: &Value) -> Option<Self> {
        let id = v
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();
        let opt_str = |key: &str| {
            v.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let mode = v
            .get("mode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("live_edit")
            .to_string();
        let annotations = v
            .get("annotations")
            .and_then(Value::as_arr)
            .map(|arr| {
                arr.iter()
                    .filter_map(PreviewAnnotationInfo::from_value)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            id,
            app: opt_str("app"),
            window_title: opt_str("window_title"),
            source: opt_str("source"),
            mode,
            note: opt_str("note"),
            image_png: opt_str("image_png"),
            annotations,
            at_ms: v.get("at_ms").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    pub fn parse_json(text: &str) -> Result<Self, String> {
        let v = json::parse_depth(text.trim().as_bytes(), json::TOOL_JSON_DEPTH)
            .map_err(|e| format!("invalid live-edit JSON: {e}"))?;
        Self::from_value(&v).ok_or_else(|| "live-edit JSON missing required `id`".to_string())
    }

    pub fn is_prototype(&self) -> bool {
        self.mode.eq_ignore_ascii_case("prototype")
    }
}

/// Returns true iff `file_name` is a Shift+F10 request package (`<id>.json`),
/// skipping `*.status.json`, `app-*.status.json`, dotfiles, and non-JSON files.
pub fn is_live_edit_package_file(file_name: &str) -> bool {
    !file_name.starts_with('.')
        && file_name.ends_with(".json")
        && !file_name.ends_with(".status.json")
}

/// Directory watcher tracking seen `<id>.json` packages so pre-existing files
/// at startup are never reprocessed.
pub struct LiveEditsWatcher {
    dir: PathBuf,
    seen: HashSet<String>,
}

impl LiveEditsWatcher {
    /// Initialize watcher, snapshotting all pre-existing package filenames so
    /// older files already on disk are ignored.
    pub fn new(dir: PathBuf) -> Self {
        let mut seen = HashSet::new();
        for name in list_package_file_names(&dir) {
            seen.insert(name);
        }
        Self { dir, seen }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Scan `dir` for newly arrived `<id>.json` packages since startup / last poll.
    pub fn poll_new(&mut self) -> Vec<(PathBuf, LiveEditRequest)> {
        let mut arrived = Vec::new();
        for name in list_package_file_names(&self.dir) {
            if !self.seen.insert(name.clone()) {
                continue;
            }
            let path = self.dir.join(&name);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(req) = LiveEditRequest::parse_json(&text) {
                arrived.push((path, req));
            }
        }
        arrived
    }
}

fn list_package_file_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if is_live_edit_package_file(name) {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    names
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Atomically write `<dir>/<id>.status.json` for the in-window top-right AI
/// Progress Pill (`widgets/core/src/live_annotate.rs`).
pub fn write_live_edit_status(
    dir: &Path,
    id: &str,
    state: &str,
    mode: &str,
    note: &str,
    started_ms: u64,
    at_ms: u64,
) -> Result<PathBuf, String> {
    static STATUS_SEQ: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("create live-edits dir {}: {e}", dir.display()))?;
    let payload = json::obj(vec![
        ("state", json::s(state)),
        ("mode", json::s(mode)),
        ("note", json::s(note)),
        ("since_ms", Value::Int(started_ms as i64)),
        ("started_ms", Value::Int(started_ms as i64)),
        ("at_ms", Value::Int(at_ms as i64)),
    ])
    .to_json();
    let mut bytes = payload.into_bytes();
    bytes.push(b'\n');

    let dest = dir.join(format!("{id}.status.json"));
    let seq = STATUS_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{id}.status.json.{}.{seq}.tmp", std::process::id()));
    {
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        file.write_all(&bytes)
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        file.sync_data()
            .map_err(|e| format!("sync {}: {e}", tmp.display()))?;
    }
    if let Err(err) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename {} -> {}: {err}", tmp.display(), dest.display()));
    }
    Ok(dest)
}

/// Total byte budget of the real-app reference injected into a prototype prompt.
const APP_CONTEXT_MAX_BYTES: usize = 12 * 1024;
/// Byte budget of the palette part of the real-app reference.
const APP_CONTEXT_THEME_MAX_BYTES: usize = 2560;
/// Byte budget of the one-line shared widget definitions (`mod.widgets.X = ...`).
const APP_CONTEXT_ALIAS_MAX_BYTES: usize = 1536;
/// Byte budget of the `script_mod!` slices for the pinned widgets.
const APP_CONTEXT_WIDGET_MAX_BYTES: usize = 8 * 1024;
/// Byte budget of one `script_mod!` slice.
const APP_CONTEXT_SLICE_MAX_BYTES: usize = 2400;
/// Most `Cargo.toml` files read while locating the app's package.
const APP_CONTEXT_MAX_MANIFESTS: usize = 4096;
/// Most `.rs` files listed under the app's `src/`.
const APP_CONTEXT_MAX_SOURCE_FILES: usize = 800;
/// Larger `.rs` files are skipped.
const APP_CONTEXT_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Most bytes of `.rs` source read while ranking widget files.
const APP_CONTEXT_MAX_SCAN_BYTES: usize = 32 * 1024 * 1024;
/// Most files whose `script_mod!` slices go into the reference.
const APP_CONTEXT_MAX_WIDGET_FILES: usize = 3;

/// The checkout to read app sources from: the one holding the live-edits dir
/// (`<repo>/local/screencap/live-edits`), else the one around the working directory.
fn repo_root_for_live_edits(live_edits_dir: &Path) -> Option<PathBuf> {
    let is_repo = |root: &Path| {
        root.join("platform/Cargo.toml").is_file() && root.join("widgets/Cargo.toml").is_file()
    };
    if let Some(root) = live_edits_dir.ancestors().find(|r| is_repo(r)) {
        return Some(root.to_path_buf());
    }
    let cwd = std::env::current_dir().ok()?;
    cwd.ancestors().find(|r| is_repo(r)).map(Path::to_path_buf)
}

/// One TOML line without its `#` comment (a `#` inside a `"..."` string is kept).
fn toml_strip_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '\\' if in_str && !escaped => {
                escaped = true;
                continue;
            }
            '"' if !escaped => in_str = !in_str,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
        escaped = false;
    }
    line
}

/// The quoted strings of the TOML array `key = [...]` (or `<table>.key = [...]`),
/// which may span lines.
fn toml_string_array(text: &str, key: &str) -> Vec<String> {
    let dotted = format!(".{key}");
    let mut out = Vec::new();
    let mut collecting = false;
    for raw in text.lines() {
        let line = toml_strip_comment(raw);
        let mut rest = line;
        if !collecting {
            let trimmed = line.trim_start();
            let Some(eq) = trimmed.find('=') else {
                continue;
            };
            let lhs = trimmed[..eq].trim();
            if lhs != key && !lhs.ends_with(&dotted) {
                continue;
            }
            let Some(after) = trimmed[eq + 1..].trim_start().strip_prefix('[') else {
                continue;
            };
            rest = after;
            collecting = true;
        }
        loop {
            let quote = rest.find('"');
            let close = rest.find(']');
            match (quote, close) {
                (Some(q), c) if c.is_none_or(|c| q < c) => {
                    let after = &rest[q + 1..];
                    let Some(end) = after.find('"') else {
                        break;
                    };
                    out.push(after[..end].to_string());
                    rest = &after[end + 1..];
                }
                (_, Some(_)) => {
                    collecting = false;
                    break;
                }
                _ => break,
            }
        }
    }
    out
}

/// `name` of a manifest's `[package]` table.
fn toml_package_name(text: &str) -> Option<String> {
    let mut in_package = false;
    for raw in text.lines() {
        let line = toml_strip_comment(raw).trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some(value) = line
            .strip_prefix("name")
            .map(str::trim_start)
            .and_then(|r| r.strip_prefix('='))
        else {
            continue;
        };
        return value
            .trim()
            .strip_prefix('"')
            .and_then(|v| v.split('"').next())
            .map(str::to_string);
    }
    None
}

/// Every `path = "..."` value of a manifest (path dependencies, `[lib]`/`[[bin]]` paths).
fn toml_path_values(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let mut rest = toml_strip_comment(raw);
        while let Some(pos) = rest.find("path") {
            let before_ok = pos == 0 || {
                let b = rest.as_bytes()[pos - 1];
                !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
            };
            let after = &rest[pos + 4..];
            if before_ok {
                if let Some(value) = after
                    .trim_start()
                    .strip_prefix('=')
                    .map(str::trim_start)
                    .and_then(|v| v.strip_prefix('"'))
                {
                    if let Some(end) = value.find('"') {
                        out.push(value[..end].to_string());
                        rest = &value[end + 1..];
                        continue;
                    }
                }
            }
            rest = after;
        }
    }
    out
}

/// `path` with `.` and `..` resolved lexically.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Expand a workspace member entry with `*` segments (one `*` per segment) under `root`.
fn expand_member_glob(root: &Path, pattern: &str, out: &mut Vec<PathBuf>) {
    let mut bases = vec![root.to_path_buf()];
    for seg in pattern.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        let mut next = Vec::new();
        for base in &bases {
            let Some((pre, post)) = seg.split_once('*') else {
                next.push(base.join(seg));
                continue;
            };
            let Ok(entries) = std::fs::read_dir(base) else {
                continue;
            };
            let mut names: Vec<String> = entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|n| {
                    !n.starts_with('.')
                        && n.len() >= pre.len() + post.len()
                        && n.starts_with(pre)
                        && n.ends_with(post)
                })
                .collect();
            names.sort();
            next.extend(names.into_iter().map(|n| base.join(n)));
        }
        next.truncate(APP_CONTEXT_MAX_MANIFESTS);
        bases = next;
    }
    out.extend(bases);
}

/// Package names a live-edit `app` slug may stand for (`makepad-town` <-> `town`).
fn app_package_names(app: &str) -> Vec<String> {
    let app = normalize_package_name(app);
    if app.is_empty() {
        return Vec::new();
    }
    let mut names = vec![app.clone()];
    match app.strip_prefix("makepad-") {
        Some(short) if !short.is_empty() => names.push(short.to_string()),
        Some(_) => {}
        None => names.push(format!("makepad-{app}")),
    }
    names
}

fn normalize_package_name(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('_', "-")
}

/// Directory of the package named like `app`, found from the workspace's members and the
/// path dependencies of its members packages (breadth first, bounded manifest reads).
fn find_app_package_dir(repo_root: &Path, app: &str) -> Option<PathBuf> {
    let names = app_package_names(app);
    if names.is_empty() {
        return None;
    }
    let matches = |text: &str| {
        toml_package_name(text).is_some_and(|n| names.contains(&normalize_package_name(&n)))
    };
    let root_text = std::fs::read_to_string(repo_root.join("Cargo.toml")).ok()?;
    if matches(&root_text) {
        return Some(repo_root.to_path_buf());
    }
    let mut expanded = Vec::new();
    for member in toml_string_array(&root_text, "members") {
        expand_member_glob(repo_root, &member, &mut expanded);
    }
    let mut queue: std::collections::VecDeque<PathBuf> = expanded.into();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    seen.insert(normalize_lexical(repo_root));
    let mut reads = 0usize;
    while let Some(dir) = queue.pop_front() {
        if reads >= APP_CONTEXT_MAX_MANIFESTS {
            break;
        }
        // Check the manifest on the path as written: `apps/*/src/..` only matches with `src/`.
        let Ok(text) = std::fs::read_to_string(dir.join("Cargo.toml")) else {
            continue;
        };
        let dir = normalize_lexical(&dir);
        if !seen.insert(dir.clone()) {
            continue;
        }
        reads += 1;
        if matches(&text) {
            return Some(dir);
        }
        for path in toml_path_values(&text) {
            queue.push_back(dir.join(path));
        }
    }
    None
}

/// `.rs` files under `dir` in path order, skipping hidden, `target` and `tests` dirs.
fn collect_app_rs_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 || out.len() >= APP_CONTEXT_MAX_SOURCE_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<(PathBuf, bool)> = entries
        .flatten()
        .filter_map(|e| Some((e.path(), e.file_type().ok()?.is_dir())))
        .collect();
    items.sort();
    for (path, is_dir) in items {
        if out.len() >= APP_CONTEXT_MAX_SOURCE_FILES {
            return;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || name == "target" || name == "tests" || name == "tests.rs" {
            continue;
        }
        if is_dir {
            collect_app_rs_files(&path, depth + 1, out);
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

fn read_bounded_source(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > APP_CONTEXT_MAX_FILE_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn is_theme_file_name(name: &str) -> bool {
    matches!(
        name,
        "theme.rs" | "themes.rs" | "palette.rs" | "colors.rs" | "colours.rs" | "style.rs" | "styles.rs"
    )
}

/// Palette entries of a theme source: `name: #hex` (Splash) and `name: "hex"` (Rust palette
/// tables), first definition of a name wins. Per-state draw colors (`color`, `color_*`,
/// `border_color*`) are not palette entries.
fn extract_palette_pairs(text: &str, out: &mut Vec<(String, String)>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        let at_word = i == 0 || !(is_splash_ident_continue(bytes[i - 1]) || bytes[i - 1] == b'.');
        if !(at_word && is_splash_ident_start(b)) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_splash_ident_continue(bytes[i]) {
            i += 1;
        }
        let name = &text[start..i];
        let colon = skip_horiz_ws(bytes, i);
        if bytes.get(colon) != Some(&b':') || bytes.get(colon + 1) == Some(&b':') {
            continue;
        }
        let val = skip_horiz_ws(bytes, colon + 1);
        let (hex_start, quoted) = match bytes.get(val) {
            Some(b'#') => (val + 1, false),
            Some(b'"') => (val + 1, true),
            _ => continue,
        };
        let mut hex_end = hex_start;
        while hex_end < bytes.len() && bytes[hex_end].is_ascii_hexdigit() {
            hex_end += 1;
        }
        let len = hex_end - hex_start;
        let well_formed = if quoted {
            matches!(len, 6 | 8) && bytes.get(hex_end) == Some(&b'"')
        } else {
            matches!(len, 3 | 4 | 6 | 8)
                && !bytes.get(hex_end).is_some_and(|b| is_splash_ident_continue(*b))
        };
        let state_color =
            name == "color" || name.starts_with("color_") || name.starts_with("border_color");
        if well_formed && !state_color && !out.iter().any(|(n, _)| n == name) {
            out.push((
                name.to_string(),
                format!("#{}", text[hex_start..hex_end].to_ascii_lowercase()),
            ));
        }
        i = hex_end;
    }
}

/// `text` with every `palette.<name>` naming a known palette entry replaced by its hex color.
fn resolve_palette_refs(text: &str, palette: &[(String, String)]) -> String {
    if palette.is_empty() || !text.contains("palette.") {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(rel) = text[search..].find("palette.") {
        let pos = search + rel;
        let name_start = pos + "palette.".len();
        let mut name_end = name_start;
        while name_end < bytes.len() && is_splash_ident_continue(bytes[name_end]) {
            name_end += 1;
        }
        let at_word = pos == 0 || !(is_splash_ident_continue(bytes[pos - 1]) || bytes[pos - 1] == b'.');
        let hex = palette
            .iter()
            .find(|(n, _)| n.as_str() == &text[name_start..name_end])
            .map(|(_, h)| h);
        if let (true, Some(hex)) = (at_word, hex) {
            out.push_str(&text[cursor..pos]);
            out.push_str(hex);
            cursor = name_end;
        }
        search = name_end.max(pos + 1);
    }
    out.push_str(&text[cursor..]);
    out
}

/// Meaningful widget ids of the annotations' `widget_path`s, deepest segment first.
fn annotation_widget_ids(annotations: &[PreviewAnnotationInfo]) -> Vec<String> {
    const SKIP: [&str; 4] = ["main_window", "body", "window", "root"];
    let mut ids: Vec<String> = Vec::new();
    for ann in annotations {
        for seg in ann.widget_path.split('.').rev() {
            let ident: String = seg
                .trim()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let usable = ident.len() >= 2
                && ident.as_bytes()[0].is_ascii_alphabetic()
                && !SKIP.contains(&ident.as_str());
            if usable && !ids.contains(&ident) {
                ids.push(ident);
                if ids.len() >= 12 {
                    return ids;
                }
            }
        }
    }
    ids
}

/// Byte offsets of `id :=` definitions in `text`.
fn find_widget_defs(text: &str, id: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut defs = Vec::new();
    for (pos, _) in text.match_indices(id) {
        let end = pos + id.len();
        let at_word = pos == 0 || !(is_splash_ident_continue(bytes[pos - 1]) || bytes[pos - 1] == b'.');
        if !at_word || bytes.get(end).is_some_and(|b| is_splash_ident_continue(*b)) {
            continue;
        }
        let op = skip_horiz_ws(bytes, end);
        if bytes.get(op) == Some(&b':') && bytes.get(op + 1) == Some(&b'=') {
            defs.push(pos);
        }
    }
    defs
}

/// Offset of the `}` closing the `{` at `open`, skipping strings and comments.
fn matching_close_brace(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Line-aligned span `[start, end)` of the widget defined at `def` (`id := Type{ ... }`).
fn widget_def_span(text: &str, def: usize) -> Option<(usize, usize)> {
    let start = text[..def].rfind('\n').map_or(0, |p| p + 1);
    let open = def + text[def..].find('{')?;
    // The `{` must open this widget's body: nothing but the type path before it on its line.
    if text[def..open].contains('\n') || text[def..open].contains('}') {
        return None;
    }
    let close = matching_close_brace(text, open)?;
    let end = text[close..].find('\n').map_or(text.len(), |p| close + p);
    Some((start, end))
}

/// `text` without the indentation all its non-blank lines share, cut at a line boundary to
/// at most `max` bytes (a cut slice ends with a `// ...` line).
fn compact_slice(text: &str, max: usize) -> (String, bool) {
    let indent = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    let mut truncated = false;
    for line in text.lines() {
        let line = line.get(indent..).unwrap_or_else(|| line.trim_start());
        if out.len() + line.len() + 1 > max {
            truncated = true;
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    if truncated {
        out.push_str("// ... (truncated)\n");
    }
    (out, truncated)
}

/// Append `text` to `out` only while `out` stays within `max` bytes.
fn push_within(out: &mut String, text: &str, max: usize) -> bool {
    if out.len() + text.len() > max {
        return false;
    }
    out.push_str(text);
    true
}

/// A compact, bounded reference of the real app behind a `Shift+F10 -> prototype` request:
/// its palette, its one-line shared widget definitions, and the `script_mod!` slices
/// defining the pinned widgets, so the prototype reuses the app's exact colors, divider
/// lines, sizes and hierarchy. Pure local file reads (at most
/// [`APP_CONTEXT_MAX_BYTES`] of output); `None` when the app's package or anything
/// useful in it is not found.
pub fn gather_app_splash_context(
    repo_root: &Path,
    app: &str,
    annotations: &[PreviewAnnotationInfo],
) -> Option<String> {
    use std::fmt::Write;
    let pkg_dir = find_app_package_dir(repo_root, app)?;
    let mut files = Vec::new();
    collect_app_rs_files(&pkg_dir.join("src"), 0, &mut files);
    if files.is_empty() {
        return None;
    }
    let rel = |p: &Path| {
        p.strip_prefix(repo_root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    };

    // 1. Palette and one-line shared widget definitions from the theme files (shallowest first).
    let mut theme_files: Vec<&PathBuf> = files
        .iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(is_theme_file_name))
        .collect();
    theme_files.sort_by_key(|p| p.components().count());
    let mut palette: Vec<(String, String)> = Vec::new();
    let mut alias_lines: Vec<String> = Vec::new();
    let mut theme_sources: Vec<String> = Vec::new();
    for path in theme_files.iter().take(4) {
        let Some(text) = read_bounded_source(path) else {
            continue;
        };
        let before = palette.len();
        extract_palette_pairs(&text, &mut palette);
        if palette.len() > before {
            theme_sources.push(rel(path));
        }
        for line in text.lines().map(str::trim) {
            let balanced = line.matches('{').count() == line.matches('}').count();
            if line.starts_with("mod.widgets.") && line.contains('=') && balanced && line.len() <= 200 {
                alias_lines.push(line.to_string());
            }
        }
    }

    let mut theme = String::new();
    if !palette.is_empty() {
        let _ = writeln!(
            theme,
            "### Palette (`{}`; the app's `palette.<name>`, use these exact hex colors)",
            theme_sources.join("`, `")
        );
        let mut line = String::new();
        for (name, hex) in &palette {
            let entry = format!("{name}: {hex}");
            if !line.is_empty() && line.len() + entry.len() + 2 > 100 {
                line.push('\n');
                if !push_within(&mut theme, &line, APP_CONTEXT_THEME_MAX_BYTES) {
                    line.clear();
                    break;
                }
                line.clear();
            }
            if !line.is_empty() {
                line.push_str("  ");
            }
            line.push_str(&entry);
        }
        if !line.is_empty() {
            line.push('\n');
            push_within(&mut theme, &line, APP_CONTEXT_THEME_MAX_BYTES);
        }
    }

    let mut aliases = String::new();
    if !alias_lines.is_empty() {
        aliases.push_str("### Shared app widgets (rebuild from core widgets; palette resolved)\n```splash\n");
        let fence_end = "```\n";
        for line in &alias_lines {
            let line = format!("{}\n", resolve_palette_refs(line, &palette));
            if aliases.len() + line.len() + fence_end.len() > APP_CONTEXT_ALIAS_MAX_BYTES {
                break;
            }
            aliases.push_str(&line);
        }
        aliases.push_str(fence_end);
    }

    // 2. Rank `script_mod!` files by the pinned widget ids they define (deeper ids weigh more).
    let ids = annotation_widget_ids(annotations);
    let mut ranked: Vec<(usize, usize, String)> = Vec::new();
    let mut scanned = 0usize;
    if !ids.is_empty() {
        for (idx, path) in files.iter().enumerate() {
            if scanned >= APP_CONTEXT_MAX_SCAN_BYTES {
                break;
            }
            let Some(text) = read_bounded_source(path) else {
                continue;
            };
            scanned += text.len();
            if !text.contains("script_mod!") {
                continue;
            }
            let score: usize = ids
                .iter()
                .enumerate()
                .filter(|(_, id)| !find_widget_defs(&text, id).is_empty())
                .map(|(k, _)| ids.len() - k)
                .sum();
            if score > 0 {
                ranked.push((score, idx, text));
            }
        }
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    ranked.truncate(APP_CONTEXT_MAX_WIDGET_FILES);

    // 3. One slice per pinned id: the widget's whole definition, deepest first; a slice inside
    //    an earlier one is skipped, an untruncated parent replaces the slices it contains.
    let head = format!("App package: `{}` (`{}`)\n", app.trim(), rel(&pkg_dir));
    let widget_budget = APP_CONTEXT_WIDGET_MAX_BYTES
        .min(APP_CONTEXT_MAX_BYTES.saturating_sub(head.len() + theme.len() + aliases.len()));
    let mut widgets = String::new();
    for (_, idx, text) in &ranked {
        let mut slices: Vec<(usize, usize, bool, &str)> = Vec::new();
        for id in &ids {
            let Some((start, end)) = find_widget_defs(text, id)
                .into_iter()
                .find_map(|def| widget_def_span(text, def))
            else {
                continue;
            };
            let truncated = end - start > APP_CONTEXT_SLICE_MAX_BYTES;
            if slices.iter().any(|s| s.0 <= start && end <= s.1 && !s.2) {
                continue;
            }
            let contains_earlier = slices.iter().any(|s| start <= s.0 && s.1 <= end);
            if contains_earlier {
                if truncated {
                    continue;
                }
                slices.retain(|s| !(start <= s.0 && s.1 <= end));
            }
            slices.push((start, end, truncated, id.as_str()));
        }
        slices.sort_by_key(|s| s.0);
        for (start, end, _, id) in slices {
            let resolved = resolve_palette_refs(&text[start..end], &palette);
            let header = format!("### `{}` (`{id}`)\n```splash\n", rel(&files[*idx]));
            // Room for the fence and a `// ... (truncated)` line.
            let room = widget_budget.saturating_sub(widgets.len() + header.len() + 4 + 20);
            if room < 200 {
                break;
            }
            let (body, _) = compact_slice(&resolved, room.min(APP_CONTEXT_SLICE_MAX_BYTES));
            if body.trim().is_empty() || body.starts_with("// ...") {
                continue;
            }
            widgets.push_str(&header);
            widgets.push_str(&body);
            widgets.push_str("```\n");
        }
    }

    if theme.is_empty() && aliases.is_empty() && widgets.is_empty() {
        return None;
    }
    let mut out = head;
    for part in [&theme, &aliases, &widgets] {
        if !part.is_empty() {
            push_within(&mut out, part, APP_CONTEXT_MAX_BYTES);
        }
    }
    Some(out)
}

/// Build the Splash prototype creation prompt for a `Shift+F10 -> Design prototype`
/// request (`mode == "prototype"`).
pub fn build_new_prototype_prompt(req: &LiveEditRequest, has_image: bool) -> String {
    build_new_prototype_prompt_with_size(req, has_image, None)
}

/// Build the Splash prototype creation prompt with an optional target viewport size.
pub fn build_new_prototype_prompt_with_size(
    req: &LiveEditRequest,
    has_image: bool,
    target_size: Option<(u32, u32)>,
) -> String {
    build_new_prototype_prompt_with_app_context(req, has_image, target_size, None)
}

/// Build the Splash prototype creation prompt, with the real app's palette and
/// `script_mod!` slices ([`gather_app_splash_context`]) as a reference section when given.
pub fn build_new_prototype_prompt_with_app_context(
    req: &LiveEditRequest,
    has_image: bool,
    target_size: Option<(u32, u32)>,
    app_context: Option<&str>,
) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let app_label = if req.app.is_empty() { "Makepad app" } else { req.app.as_str() };
    let _ = writeln!(
        out,
        "You are designing a brand-new standalone Makepad Splash UI prototype requested via Shift+F10 from `{app_label}`."
    );
    if !req.window_title.is_empty() {
        let _ = writeln!(out, "Window title: {:?}", req.window_title);
    }
    if let Some((w, h)) = target_size {
        let _ = writeln!(out, "Target viewport: {w}x{h} layout points.");
    }
    out.push_str("\nUser request:\n");
    if !req.note.trim().is_empty() {
        let _ = writeln!(out, "- Note: {}", req.note.trim());
    }
    if !req.annotations.is_empty() {
        out.push_str("- Numbered annotations placed on the app window:\n");
        for ann in &req.annotations {
            let _ = writeln!(out, "  {}", ann.format_line());
        }
    }
    if has_image {
        out.push_str(
            "- An annotated PNG screenshot of the app window is attached. Inspect every numbered pin/region closely.\n",
        );
    }
    let app_context = app_context.map(str::trim).filter(|c| !c.is_empty());
    if let Some(context) = app_context {
        out.push_str(
            "\n## Real App Splash & Theme Reference (use exact colors, divider lines, and structure)\n\
             This is the running app's own Splash source and palette (`palette.<name>` already resolved to hex). \
             Reproduce its exact `#rrggbb` colors, 1px divider lines, paddings, spacing, font sizes and widget hierarchy. \
             App-specific widgets (e.g. `PanelLine`, custom buttons and inputs) do not exist in the preview sandbox: \
             rebuild each from core widgets (`SolidView`, `RoundedView`, `Label`, `ButtonFlat`, `TextInput`) with the same colors and sizes.\n\n",
        );
        out.push_str(context);
        if !context.ends_with('\n') {
            out.push('\n');
        }
    }
    let theme_rule = if app_context.is_some() {
        "Start with `use mod.widgets.*` and use the exact palette from the Real App Splash & Theme Reference above (valid `#rrggbb` / `#rrggbbaa` hex colors)."
    } else {
        "Start with `use mod.widgets.*` and a clean dark theme matching Town/Fab (`#16181d` / `#1f232b` surfaces, crisp light text, valid `#rrggbb` / `#rrggbbaa` hex colors)."
    };
    let root_height_example = target_size
        .map(|(_, h)| format!("height: {h}"))
        .unwrap_or_else(|| "height: 720".to_string());
    let _ = write!(
        out,
        "\nMakepad Splash rules (strict):\n\
         - Output ONE valid, self-contained Makepad Splash mockup ready to render in Town's preview sandbox.\n\
         - {theme_rule}\n\
         - ROOT `View` RULE (CRITICAL): The outermost root `View{{}}` MUST have an explicit finite height — either `height: Fit` OR a fixed pixel height matching the requested viewport (e.g. `{root_height_example}`). NEVER put `height: Fill` on the outermost root `View{{}}`, because inside Town's `ScrollYView` a root `height: Fill` collapses to `Wx0` and renders completely empty!\n\
         - `RoundedView` border radius: ALWAYS use `draw_bg.border_radius: <f64>` (or `draw_bg +: {{ border_radius: 8.0 }}`), NEVER `draw_bg.radius`!\n\
         - Backgrounds: {SOLID_VIEW_RULE}\n\
         - `Label` wrapping: ALWAYS use `flow: Right{{wrap: true}}` on `Label` for wrapped text, NEVER `draw_text.wrap: Words`!\n\
         - `Align` / `Inset` / `PanelButton`: use `align: Align{{x: 0.5 y: 0.5}}` or `align: Center` (and `align: Align{{y: 0.5}}` on horizontal `flow: Right` rows so buttons, labels, and pills align cleanly), and ALWAYS set `margin: Inset{{}}` on `ButtonFlat` / `PanelButton` inside horizontal rows so they do not shift vertically.\n\
         - Use only real Makepad core widgets (`View`, `SolidView`, `RoundedView`, `Label`, `Button`, `ButtonFlat`, `PanelButton`, `TextInput`, `CheckBox`, `DropDown`, `ScrollYView`, `Splitter`); never invent widgets or unknown properties; keep all braces balanced.\n\
         - Do not call any tools or shell commands; answer purely in your reply text.\n\n\
         Output contract:\n\
         1. `TITLE: <short 3-6 word prototype title>`\n\
         2. `QUESTION: <1 concise review question>`\n\
         3. `PLAN: <1 crisp sentence describing the prototype>`\n\
         4. A single fenced ```splash ... ``` block containing the complete self-contained Splash mockup.\n"
    );
    out
}

/// Extracted new prototype payload from a model reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedPrototype {
    pub title: Option<String>,
    pub question: Option<String>,
    pub plan: Option<String>,
    pub source: String,
}

/// Extract and structurally validate a standalone Splash prototype reply.
pub fn extract_and_validate_prototype(reply: &str) -> Result<ExtractedPrototype, String> {
    let title = extract_prefixed_line(reply, "TITLE:");
    let question = extract_prefixed_line(reply, "QUESTION:");
    let plan = extract_prefixed_line(reply, "PLAN:");
    let source = if let Some(fenced) = extract_fenced_splash(reply) {
        fenced
    } else {
        reply
            .lines()
            .filter(|line| {
                let t = line.trim();
                !t.starts_with("TITLE:")
                    && !t.starts_with("QUESTION:")
                    && !t.starts_with("PLAN:")
                    && !t.starts_with("SUMMARY:")
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string()
    };
    validate_splash_source(&source)?;
    Ok(ExtractedPrototype {
        title,
        question,
        plan,
        source,
    })
}

fn default_prototype_size(png_bytes: Option<&[u8]>) -> (u32, u32) {
    if let Some(bytes) = png_bytes {
        if bytes.len() >= 24 && bytes.starts_with(PNG_MAGIC) {
            let mut w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let mut h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            if w > 0 && h > 0 {
                if w > 1400 || h > 950 {
                    w /= 2;
                    h /= 2;
                }
                return (w.clamp(640, 1280), h.clamp(420, 860));
            }
        }
    }
    (900, 600)
}

/// Build the Splash UI iteration prompt for a user feedback / rejection turn.
pub fn build_iteration_prompt(
    snap: &PreviewSnapshot,
    base_rev: u32,
    base_source: &str,
    has_image: bool,
) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "You are iterating live on a Makepad Splash UI design preview ({} v{}, title: {:?}).",
        snap.id, base_rev, snap.title
    );
    if !snap.question.is_empty() {
        let _ = writeln!(out, "Design goal: {}", snap.question);
    }
    if let Some((w, h)) = snap.size {
        let _ = writeln!(out, "Target viewport: {w}x{h} layout points.");
    }
    let root_height_example = snap
        .size
        .map(|(_, h)| format!("height: {h}"))
        .unwrap_or_else(|| "height: 720".to_string());
    let _ = write!(
        out,
        "\nMakepad Splash rules (strict):\n\
         - Output valid Makepad Splash syntax matching the existing preview's widget structure and imports.\n\
         - ROOT `View` RULE (CRITICAL): The outermost root `View{{}}` MUST have an explicit finite height — either `height: Fit` OR a fixed pixel height matching the requested viewport (e.g. `{root_height_example}`). NEVER put `height: Fill` on the outermost root `View{{}}`, because inside Town's `ScrollYView` a root `height: Fill` collapses to `Wx0`!\n\
         - `RoundedView` border radius: ALWAYS use `draw_bg.border_radius: <f64>` (or `draw_bg +: {{ border_radius: 8.0 }}`), NEVER `draw_bg.radius`!\n\
         - Backgrounds: {SOLID_VIEW_RULE}\n\
         - `Label` wrapping: ALWAYS use `flow: Right{{wrap: true}}` on `Label` for wrapped text, NEVER `draw_text.wrap: Words`!\n\
         - `Align` / `Inset` / `PanelButton` / colors: use `align: Align{{x: 0.5 y: 0.5}}` or `align: Center` (and `align: Align{{y: 0.5}}` on horizontal `flow: Right` rows so buttons, labels, and badges align cleanly), include `margin: Inset{{}}` on `ButtonFlat` / `PanelButton` inside horizontal rows so they do not shift vertically, and use valid `#rrggbb` / `#rrggbbaa` hex colors.\n\
         - Preserve explicit root pixel dimensions matching the target viewport when present.\n\
         - Never invent nonexistent widget types or properties; keep all braces balanced.\n\
         - Do not call any tools or shell commands; answer purely in your reply text.\n\n\
         Output contract (SURGICAL DIFFS — NEVER REWRITE THE WHOLE FILE):\n\
         1. First line: `PLAN: <1 crisp sentence describing the exact edits>`\n\
         2. One or more tight `<<<SEARCH / === / >>>` patch hunks changing ONLY the lines needed:\n\
            <<<SEARCH\n\
            exact lines copied verbatim from the base source (enough surrounding context to be unique)\n\
            ===\n\
            replacement lines\n\
            >>>\n\
            - Every `<<<SEARCH` block MUST include 3-5 unique surrounding lines (never a generic single line like `height: Fill` or `flow: Down`) so it matches exactly once.\n\
            - NEVER rewrite unchanged sections of the `.splash` file! Only output the minimal hunks needed.\n\
            - Only fall back to a full ```splash ... ``` block if the user explicitly asks for a ground-up redesign of the entire screen.\n\
         3. Final line: `SUMMARY: <3-6 word timeline label>`\n"
    );
    out.push_str("\nUser feedback:\n");
    let _ = writeln!(out, "- Verdict: {}", snap.status);
    if let Some(text) = snap.verdict_text.as_deref().filter(|t| !t.trim().is_empty()) {
        let _ = writeln!(out, "- Comment: {}", text.trim());
    }
    if !snap.annotations.is_empty() {
        out.push_str("- Annotated pins on the preview:\n");
        for ann in &snap.annotations {
            let _ = writeln!(out, "  {}", ann.format_line());
        }
    }
    if has_image {
        out.push_str(
            "- An annotated PNG screenshot of this preview is attached. Inspect every numbered pin/region before editing.\n",
        );
    }
    let _ = writeln!(out, "\nBase Splash source (v{base_rev}):\n```splash\n{base_source}\n```");
    out
}

/// Build a compact incremental follow-up prompt when continuing directly from
/// the revision just published on the same warm session (omitting the full base
/// `.splash` source already cached in conversation history).
pub fn build_followup_iteration_prompt(
    snap: &PreviewSnapshot,
    base_rev: u32,
    has_image: bool,
) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Follow-up edit on {} v{} (continuing from your previous revision on the same preview, title: {:?}).",
        snap.id, base_rev, snap.title
    );
    if let Some((w, h)) = snap.size {
        let _ = writeln!(out, "Target viewport: {w}x{h} layout points.");
    }
    out.push_str("\nNew user feedback:\n");
    let _ = writeln!(out, "- Verdict: {}", snap.status);
    if let Some(text) = snap.verdict_text.as_deref().filter(|t| !t.trim().is_empty()) {
        let _ = writeln!(out, "- Comment: {}", text.trim());
    }
    if !snap.annotations.is_empty() {
        out.push_str("- Annotated pins on the preview:\n");
        for ann in &snap.annotations {
            let _ = writeln!(out, "  {}", ann.format_line());
        }
    }
    if has_image {
        out.push_str(
            "- An annotated PNG screenshot of this preview is attached. Inspect every numbered pin/region before editing.\n",
        );
    }
    let _ = write!(
        out,
        "\nEdit ONLY the changed lines against the current v{base_rev} Splash source already in this thread:\n\
         1. First line: `PLAN: <1 crisp sentence describing the exact edits>`\n\
         2. Minimal `<<<SEARCH / === / >>>` patch hunks copied verbatim from v{base_rev}:\n\
            - Every `<<<SEARCH` block MUST include 3-5 unique surrounding lines (never a generic single line like `height: Fill` or `flow: Down`) so it matches exactly once.\n\
            - Keep an explicit finite height on the outermost root `View{{}}` (`height: Fit` or fixed pixels, NEVER `height: Fill`), use `draw_bg.border_radius: <f64>` (NEVER `draw_bg.radius`), `flow: Right{{wrap: true}}` on `Label` (NEVER `draw_text.wrap: Words`), `align: Align{{x: 0.5 y: 0.5}}` / `Center` / `Align{{y: 0.5}}` on `flow: Right` rows, `margin: Inset{{}}` on `ButtonFlat` / `PanelButton` in rows, valid `#rrggbb`/`#rrggbbaa` hex colors, balanced braces, no tools.\n\
            - Backgrounds: {SOLID_VIEW_RULE}\n\
         3. Final line: `SUMMARY: <3-6 word timeline label>`\n"
    );
    out
}

/// Build a focused self-heal prompt when Town reports a Splash compile error.
pub fn build_compile_heal_prompt(
    snap: &PreviewSnapshot,
    base_source: &str,
) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "The latest Splash revision ({} v{}) failed to compile in Makepad Town.",
        snap.id, snap.rev
    );
    out.push_str("Compile errors:\n");
    for err in &snap.compile_errors {
        let _ = writeln!(out, "- {err}");
    }
    out.push_str(
        "\nFix ONLY the compile errors using minimal `<<<SEARCH / === / >>>` patch hunks (do NOT rewrite unchanged lines):\n\
         <<<SEARCH\n\
         exact failing lines from the source (include 3-5 unique surrounding lines)\n\
         ===\n\
         fixed lines\n\
         >>>\n\
         - Every `<<<SEARCH` block MUST include 3-5 unique surrounding lines (never a generic single line like `height: Fill` or `flow: Down`) so it matches exactly once.\n\
         - Splash rules: outermost root `View{}` MUST have an explicit finite height (`height: Fit` or fixed pixels, NEVER `height: Fill`); use `draw_bg.border_radius: <f64>` (NEVER `draw_bg.radius`); use `flow: Right{wrap: true}` on `Label` (NEVER `draw_text.wrap: Words`); use `align: Align{x: 0.5 y: 0.5}` / `Center`, `margin: Inset{}`, and valid `#rrggbb`/`#rrggbbaa` hex colors.\n",
    );
    let _ = writeln!(out, "- Backgrounds: {SOLID_VIEW_RULE}");
    out.push_str("Followed by `SUMMARY: Fix Splash compile error`.\n");
    let _ = writeln!(out, "\nCurrent Splash source (v{}):\n```splash\n{base_source}\n```", snap.rev);
    out
}

/// Returns `true` when an extraction error came from a failed/ambiguous/malformed
/// `<<<SEARCH / === / >>>` surgical patch hunk and should trigger a focused
/// disambiguation retry rather than failing immediately.
fn is_retryable_search_patch_error(err: &str) -> bool {
    err.contains("ambiguous <<<SEARCH")
        || err.contains("not found in base Splash source")
        || err.contains("did not match base Splash source")
        || err.contains("malformed <<<SEARCH")
        || err.contains("empty <<<SEARCH")
}

/// Returns `true` when a `<<<SEARCH` hunk matched multiple locations in the file.
fn is_ambiguous_search_error(err: &str) -> bool {
    err.contains("ambiguous <<<SEARCH")
}

/// Build a focused 1-shot retry prompt asking ONLY for disambiguated
/// `<<<SEARCH / === / >>>` hunks (never asking for a full-file rewrite on the
/// first surgical patch miss!).
pub fn build_search_retry_prompt(
    base_rev: u32,
    patch_err: &str,
    full_source_body: Option<&str>,
) -> String {
    if is_ambiguous_search_error(patch_err) {
        return format!(
            "Your previous <<<SEARCH patch failed to apply ({patch_err}).\n\
             Do NOT rewrite the whole file or output a ```splash block. \
             Reply ONLY with disambiguated <<<SEARCH / === / >>> patch hunk(s) against v{base_rev} \
             where EVERY <<<SEARCH block includes 3-5 unique surrounding lines (never a generic single line like `height: Fill` or `flow: Down`) so each matches exactly once, \
             followed by `SUMMARY: <3-6 word timeline label>`."
        );
    }
    if let Some(full_prompt_body) = full_source_body {
        format!(
            "Your previous incremental <<<SEARCH patch failed to apply ({patch_err}). \
             Do NOT rewrite the whole file or output a ```splash block. \
             Here is the exact current v{base_rev} source — emit ONLY disambiguated <<<SEARCH / === / >>> hunks \
             with 3-5 unique surrounding lines copied verbatim so each hunk matches exactly once.\n\n{full_prompt_body}"
        )
    } else {
        format!(
            "Your previous <<<SEARCH patch failed to apply ({patch_err}).\n\
             Do NOT rewrite the whole file or output a ```splash block. \
             Copy 3-5 exact verbatim surrounding lines from the v{base_rev} Splash source above into \
             disambiguated <<<SEARCH / === / >>> patch hunk(s) so each matches exactly once, \
             followed by `SUMMARY: <3-6 word timeline label>`."
        )
    }
}

/// Build the final fallback prompt ONLY after surgical `<<<SEARCH` hunks have
/// failed twice in a row.
fn build_full_file_fallback_prompt(
    base_rev: u32,
    second_err: &str,
    base_source: &str,
    include_base_source: bool,
) -> String {
    if include_base_source {
        format!(
            "Your second <<<SEARCH patch also failed to apply ({second_err}).\n\
             Output the complete updated v{base_rev} Splash file inside a single fenced ```splash ... ``` block \
             (keep an explicit finite height on the outermost root `View{{}}`, `draw_bg.border_radius`, `flow: Right{{wrap: true}}` on `Label`, `SolidView{{}}` (never bare `View{{}}`) for `draw_bg.color` fills and 1px divider lines, and balanced braces), \
             followed by `SUMMARY: <3-6 word timeline label>`.\n\n\
             Current Splash source (v{base_rev}):\n```splash\n{base_source}\n```"
        )
    } else {
        format!(
            "Your second <<<SEARCH patch also failed to apply ({second_err}).\n\
             Output the complete updated v{base_rev} Splash file inside a single fenced ```splash ... ``` block \
             (keep an explicit finite height on the outermost root `View{{}}`, `draw_bg.border_radius`, `flow: Right{{wrap: true}}` on `Label`, `SolidView{{}}` (never bare `View{{}}`) for `draw_bg.color` fills and 1px divider lines, and balanced braces), \
             followed by `SUMMARY: <3-6 word timeline label>`."
        )
    }
}

/// Extracted update payload from a model reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedSplash {
    pub source: String,
    pub summary: Option<String>,
    pub plan: Option<String>,
}

/// Extract updated `.splash` source (supporting both ` ```splash ... ``` `
/// fenced full-file replies and `<<<SEARCH / === / >>>` surgical patch hunks)
/// and run structural validation.
pub fn extract_and_validate_splash(
    reply: &str,
    base_source: &str,
) -> Result<ExtractedSplash, String> {
    extract_and_validate_splash_with_mode(reply, base_source, true)
}

fn extract_and_validate_splash_with_mode(
    reply: &str,
    base_source: &str,
    allow_fenced_fallback_on_patch_err: bool,
) -> Result<ExtractedSplash, String> {
    let plan = extract_prefixed_line(reply, "PLAN:");
    let summary = extract_prefixed_line(reply, "SUMMARY:");

    let source = if reply.contains("<<<SEARCH") {
        match apply_search_replace_blocks(base_source, reply) {
            Ok(patched) => patched,
            Err(patch_err) => {
                if allow_fenced_fallback_on_patch_err {
                    match extract_fenced_splash(reply) {
                        Some(fenced) => fenced,
                        None => return Err(patch_err),
                    }
                } else {
                    return Err(patch_err);
                }
            }
        }
    } else if let Some(fenced) = extract_fenced_splash(reply) {
        fenced
    } else {
        strip_metadata_lines(reply)
    };

    validate_splash_source(&source)?;
    Ok(ExtractedSplash {
        source,
        summary,
        plan,
    })
}

fn extract_prefixed_line(reply: &str, prefix: &str) -> Option<String> {
    let mut in_fence = false;
    let mut found = None;
    for line in reply.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let value = rest.trim();
                if !value.is_empty() {
                    found = Some(value.to_string());
                }
            }
        }
    }
    found
}

fn extract_fenced_splash(reply: &str) -> Option<String> {
    let mut splash_blocks: Vec<String> = Vec::new();
    let mut any_blocks: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut is_splash_lang = false;
    let mut buf = String::new();

    for line in reply.lines() {
        let trimmed = line.trim();
        if !in_fence {
            if let Some(lang) = trimmed.strip_prefix("```") {
                in_fence = true;
                let lang = lang.trim().to_ascii_lowercase();
                is_splash_lang = lang == "splash" || lang == "makepad" || lang == "dsl";
                buf.clear();
            }
        } else if trimmed == "```" || trimmed.starts_with("```") {
            let content = buf.trim_end().to_string();
            if !content.trim().is_empty() {
                if is_splash_lang {
                    splash_blocks.push(content.clone());
                }
                any_blocks.push(content);
            }
            in_fence = false;
            is_splash_lang = false;
            buf.clear();
        } else {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(line);
        }
    }

    splash_blocks.pop().or_else(|| any_blocks.pop())
}

fn strip_metadata_lines(reply: &str) -> String {
    let lines: Vec<&str> = reply
        .lines()
        .filter(|line| {
            let t = line.trim();
            !t.starts_with("PLAN:") && !t.starts_with("SUMMARY:")
        })
        .collect();
    lines.join("\n").trim().to_string()
}

fn search_snippet(search: &str) -> String {
    let first = search
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_else(|| search.trim());
    truncate_chars(first, 48)
}

enum TrimmedMatchResult {
    Matched(String),
    Ambiguous(usize),
    NotFound,
}

fn apply_search_replace_blocks(base_source: &str, reply: &str) -> Result<String, String> {
    let mut working = base_source.to_string();
    let mut applied = 0usize;
    let mut hunk_num = 0usize;
    let mut rest = reply;
    while let Some(start) = rest.find("<<<SEARCH") {
        hunk_num += 1;
        let after_marker = &rest[start + "<<<SEARCH".len()..];
        let after_nl = after_marker
            .strip_prefix("\r\n")
            .or_else(|| after_marker.strip_prefix('\n'))
            .ok_or("malformed <<<SEARCH block: missing newline after marker")?;
        let sep_idx = find_marker_line(after_nl, "===")
            .ok_or("malformed <<<SEARCH block: missing === separator")?;
        let search = trim_trailing_newline(&after_nl[..sep_idx]);
        let after_sep_line = skip_line(&after_nl[sep_idx..]);
        let end_idx = find_marker_line(after_sep_line, ">>>")
            .ok_or("malformed <<<SEARCH block: missing >>> terminator")?;
        let replace = trim_trailing_newline(&after_sep_line[..end_idx]);
        rest = skip_line(&after_sep_line[end_idx..]);

        if search.is_empty() {
            return Err(format!("empty <<<SEARCH block #{hunk_num} cannot be applied"));
        }
        let snippet = search_snippet(search);
        if let Some(pos) = working.find(search) {
            let count = working.matches(search).count();
            if count > 1 {
                return Err(format!(
                    "ambiguous <<<SEARCH block #{hunk_num} matched {count} locations ({snippet:?}) — add 3-5 unique surrounding lines"
                ));
            }
            let mut next = String::with_capacity(working.len() + replace.len());
            next.push_str(&working[..pos]);
            next.push_str(replace);
            next.push_str(&working[pos + search.len()..]);
            working = next;
            applied += 1;
        } else {
            match apply_trimmed_line_match(&working, search, replace) {
                TrimmedMatchResult::Matched(patched) => {
                    working = patched;
                    applied += 1;
                }
                TrimmedMatchResult::Ambiguous(count) => {
                    return Err(format!(
                        "ambiguous <<<SEARCH block #{hunk_num} matched {count} locations ({snippet:?}) — add 3-5 unique surrounding lines"
                    ));
                }
                TrimmedMatchResult::NotFound => {
                    return Err(format!(
                        "<<<SEARCH block #{hunk_num} not found in base Splash source ({snippet:?}) — copy 3-5 exact verbatim surrounding lines"
                    ));
                }
            }
        }
    }
    if applied == 0 {
        return Err("no <<<SEARCH patch blocks found".to_string());
    }
    Ok(working)
}

fn find_marker_line(text: &str, marker: &str) -> Option<usize> {
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        if line.trim() == marker {
            return Some(offset);
        }
        offset += line.len();
    }
    if text[offset..].trim() == marker {
        return Some(offset);
    }
    None
}

fn skip_line(text: &str) -> &str {
    match text.find('\n') {
        Some(idx) => &text[idx + 1..],
        None => "",
    }
}

fn trim_trailing_newline(text: &str) -> &str {
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text)
}

fn apply_trimmed_line_match(source: &str, search: &str, replace: &str) -> TrimmedMatchResult {
    let src_lines: Vec<&str> = source.lines().collect();
    let pat_lines: Vec<&str> = search.lines().map(str::trim).collect();
    if pat_lines.is_empty() || pat_lines.len() > src_lines.len() {
        return TrimmedMatchResult::NotFound;
    }
    let mut matches = Vec::new();
    for start in 0..=(src_lines.len() - pat_lines.len()) {
        if (0..pat_lines.len()).all(|j| src_lines[start + j].trim() == pat_lines[j]) {
            matches.push(start);
        }
    }
    if matches.is_empty() {
        return TrimmedMatchResult::NotFound;
    }
    if matches.len() > 1 {
        return TrimmedMatchResult::Ambiguous(matches.len());
    }
    let idx = matches[0];
    let mut out = Vec::with_capacity(src_lines.len() + replace.lines().count());
    out.extend_from_slice(&src_lines[..idx]);
    out.extend(replace.lines());
    out.extend_from_slice(&src_lines[idx + pat_lines.len()..]);
    let mut joined = out.join("\n");
    if source.ends_with('\n') {
        joined.push('\n');
    }
    TrimmedMatchResult::Matched(joined)
}

/// Structural sanity validation on a candidate `.splash` source.
pub fn validate_splash_source(source: &str) -> Result<(), String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("extracted Splash source is empty".to_string());
    }
    if trimmed.contains("```") {
        return Err("extracted Splash source still contains markdown fence markers".to_string());
    }
    if trimmed.contains("<<<SEARCH") || trimmed.contains("\n>>>\n") {
        return Err("extracted Splash source still contains patch markers".to_string());
    }

    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<u8> = Vec::new();
    let mut saw_brace = false;
    let mut in_string = false;
    let mut in_line_comment = false;
    let mut block_comment_depth = 0u32;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if block_comment_depth > 0 {
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_comment_depth += 1;
                i += 2;
                continue;
            }
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_string {
            if b == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_comment_depth = 1;
            i += 2;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => {
                saw_brace = true;
                stack.push(b'}');
            }
            b'(' => stack.push(b')'),
            b'[' => stack.push(b']'),
            b'}' | b')' | b']' => match stack.pop() {
                Some(expected) if expected == b => {}
                Some(expected) => {
                    return Err(format!(
                        "mismatched delimiter: expected '{}', found '{}'",
                        expected as char, b as char
                    ));
                }
                None => {
                    return Err(format!("unexpected closing delimiter '{}'", b as char));
                }
            },
            _ => {}
        }
        i += 1;
    }

    if in_string {
        return Err("unterminated string literal in Splash source".to_string());
    }
    if block_comment_depth > 0 {
        return Err("unterminated block comment in Splash source".to_string());
    }
    if let Some(expected) = stack.pop() {
        return Err(format!("unbalanced delimiter: missing closing '{}'", expected as char));
    }
    if !saw_brace {
        return Err("Splash source has no widget/object block (`{ ... }`)".to_string());
    }
    Ok(())
}

/// Result of deterministic static pre-push Splash sanitization & validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SanitizedSplash {
    pub source: String,
    pub fixes: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
enum TopTokKind {
    Ident,
    PlusColon,
    Punct(u8),
    Other,
}

#[derive(Clone, Copy, Debug)]
struct TopToken {
    kind: TopTokKind,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, Debug)]
struct SplashBraceBlock {
    open: usize,
    close: usize,
    depth: usize,
    is_standalone: bool,
}

#[derive(Clone, Debug)]
struct SplashTextEdit {
    start: usize,
    end: usize,
    replacement: String,
}

#[inline]
fn is_splash_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_splash_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn skip_horiz_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    i
}

#[inline]
fn skip_any_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn match_splash_ident_at(bytes: &[u8], pos: usize, ident: &[u8]) -> Option<usize> {
    let end = pos.checked_add(ident.len())?;
    if end > bytes.len() || &bytes[pos..end] != ident {
        return None;
    }
    if end < bytes.len() && is_splash_ident_continue(bytes[end]) {
        return None;
    }
    Some(end)
}

fn is_standalone_top_block(source: &str, top_tokens: &[TopToken]) -> bool {
    let mut idx = top_tokens.len();
    let mut skipped_widget_prefix = false;
    if idx > 0 && matches!(top_tokens[idx - 1].kind, TopTokKind::PlusColon) {
        idx -= 1;
        skipped_widget_prefix = true;
    }
    if idx > 0 && matches!(top_tokens[idx - 1].kind, TopTokKind::Ident) {
        idx -= 1;
        skipped_widget_prefix = true;
        while idx >= 2
            && matches!(top_tokens[idx - 1].kind, TopTokKind::Punct(b'.'))
            && matches!(top_tokens[idx - 2].kind, TopTokKind::Ident)
        {
            idx -= 2;
        }
    }
    if idx == 0 {
        return true;
    }
    match top_tokens[idx - 1].kind {
        TopTokKind::Punct(b'=') => false,
        TopTokKind::Punct(b')') => skipped_widget_prefix,
        TopTokKind::Ident => {
            let word = &source[top_tokens[idx - 1].start..top_tokens[idx - 1].end];
            !matches!(word, "fn" | "if" | "else" | "for" | "while" | "match" | "loop")
        }
        _ => true,
    }
}

/// Collect all `{ ... }` blocks in source order, skipping strings and comments,
/// and classifying top-level (`depth == 1`) standalone widget expressions.
fn collect_splash_brace_blocks(source: &str) -> Vec<SplashBraceBlock> {
    let bytes = source.as_bytes();
    let mut blocks: Vec<SplashBraceBlock> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut top_tokens: Vec<TopToken> = Vec::new();
    let mut i = 0usize;
    let mut in_string = false;
    let mut in_line_comment = false;
    let mut block_comment_depth = 0u32;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if block_comment_depth > 0 {
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_comment_depth += 1;
                i += 2;
                continue;
            }
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_string {
            if b == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == b'"' {
                in_string = false;
                if stack.is_empty() {
                    top_tokens.push(TopToken {
                        kind: TopTokKind::Other,
                        start: i,
                        end: i + 1,
                    });
                }
            }
            i += 1;
            continue;
        }

        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_comment_depth = 1;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }

        if b == b'{' {
            let depth = stack.len() + 1;
            let is_standalone = depth == 1 && is_standalone_top_block(source, &top_tokens);
            let idx = blocks.len();
            blocks.push(SplashBraceBlock {
                open: i,
                close: bytes.len(),
                depth,
                is_standalone,
            });
            stack.push(idx);
            i += 1;
            continue;
        }
        if b == b'}' {
            if let Some(idx) = stack.pop() {
                blocks[idx].close = i;
                if stack.is_empty() {
                    top_tokens.push(TopToken {
                        kind: TopTokKind::Punct(b'}'),
                        start: i,
                        end: i + 1,
                    });
                }
            }
            i += 1;
            continue;
        }

        if stack.is_empty() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
                continue;
            }
            if is_splash_ident_start(b) {
                let start = i;
                i += 1;
                while i < bytes.len() && is_splash_ident_continue(bytes[i]) {
                    i += 1;
                }
                top_tokens.push(TopToken {
                    kind: TopTokKind::Ident,
                    start,
                    end: i,
                });
                continue;
            }
            if b == b'+' && bytes.get(i + 1) == Some(&b':') {
                top_tokens.push(TopToken {
                    kind: TopTokKind::PlusColon,
                    start: i,
                    end: i + 2,
                });
                i += 2;
                continue;
            }
            if (b == b'=' && matches!(bytes.get(i + 1), Some(b'=' | b'>')))
                || (matches!(b, b'!' | b'<' | b'>') && bytes.get(i + 1) == Some(&b'='))
                || (b == b':' && bytes.get(i + 1) == Some(&b':'))
            {
                top_tokens.push(TopToken {
                    kind: TopTokKind::Other,
                    start: i,
                    end: i + 2,
                });
                i += 2;
                continue;
            }
            if matches!(b, b'=' | b'.' | b':' | b')' | b'(' | b';') {
                top_tokens.push(TopToken {
                    kind: TopTokKind::Punct(b),
                    start: i,
                    end: i + 1,
                });
                i += 1;
                continue;
            }
            let start = i;
            if b == b'#' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                    i += 1;
                }
            } else {
                i += 1;
            }
            top_tokens.push(TopToken {
                kind: TopTokKind::Other,
                start,
                end: i,
            });
            continue;
        }

        i += 1;
    }

    blocks
}

/// Check whether `block` already defines a direct `flow:` property at its own
/// immediate depth (ignoring nested child blocks, strings, and comments).
fn block_has_direct_flow(source: &str, block: &SplashBraceBlock) -> bool {
    let bytes = source.as_bytes();
    let mut i = block.open + 1;
    let end = block.close.min(bytes.len());
    let mut nested_depth = 0usize;
    let mut in_string = false;
    let mut in_line_comment = false;
    let mut block_comment_depth = 0u32;

    while i < end {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if block_comment_depth > 0 {
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_comment_depth += 1;
                i += 2;
                continue;
            }
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_string {
            if b == b'\\' {
                i = (i + 2).min(end);
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_comment_depth = 1;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        match b {
            b'{' | b'(' | b'[' => {
                nested_depth += 1;
                i += 1;
                continue;
            }
            b'}' | b')' | b']' => {
                nested_depth = nested_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }

        if nested_depth == 0
            && b == b'f'
            && (i == 0 || (!is_splash_ident_continue(bytes[i - 1]) && bytes[i - 1] != b'.'))
        {
            if let Some(after_flow) = match_splash_ident_at(bytes, i, b"flow") {
                let colon_pos = skip_horiz_ws(bytes, after_flow);
                if colon_pos < end
                    && bytes[colon_pos] == b':'
                    && bytes.get(colon_pos + 1) != Some(&b':')
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Compute a clean removal span for an invalid property `bytes[start..end]`
/// when stripping it (removing the entire line if it sits alone on its line,
/// or removing inline whitespace cleanly so no double spaces remain).
fn compute_strip_property_span(bytes: &[u8], start: usize, end: usize) -> (usize, usize) {
    let mut prop_end = end;
    let ws_after = skip_horiz_ws(bytes, prop_end);
    if ws_after < bytes.len() && bytes[ws_after] == b',' {
        prop_end = ws_after + 1;
    }

    let mut line_start = start;
    while line_start > 0 && bytes[line_start - 1] != b'\n' {
        line_start -= 1;
    }
    let only_ws_before = bytes[line_start..start]
        .iter()
        .all(|b| matches!(b, b' ' | b'\t'));

    let after_trailing_ws = skip_horiz_ws(bytes, prop_end);
    let line_end_after_nl = if after_trailing_ws == bytes.len() {
        Some(after_trailing_ws)
    } else if bytes[after_trailing_ws] == b'\n' {
        Some(after_trailing_ws + 1)
    } else if bytes[after_trailing_ws] == b'\r' && bytes.get(after_trailing_ws + 1) == Some(&b'\n')
    {
        Some(after_trailing_ws + 2)
    } else {
        None
    };

    if only_ws_before {
        if let Some(end_nl) = line_end_after_nl {
            return (line_start, end_nl);
        }
    }

    if after_trailing_ws > prop_end
        && after_trailing_ws < bytes.len()
        && !matches!(bytes[after_trailing_ws], b'\n' | b'\r')
    {
        return (start, after_trailing_ws);
    }

    let mut trim_start = start;
    while trim_start > line_start && matches!(bytes[trim_start - 1], b' ' | b'\t') {
        trim_start -= 1;
    }
    if trim_start < start && trim_start > line_start {
        return (trim_start, prop_end);
    }

    (start, prop_end)
}

/// Index of the block opening at byte `open` (blocks are in source order of their `{`).
fn block_index_at(blocks: &[SplashBraceBlock], open: usize) -> Option<usize> {
    blocks.binary_search_by_key(&open, |b| b.open).ok()
}

/// Dotted paths of the properties `block` sets at its own depth, with a nested property
/// block flattened into its parent's path (`draw_bg +: {color: ..}` and `draw_bg: {color: ..}`
/// both give `draw_bg.color`). Strings, comments and child widgets are skipped.
fn block_direct_property_paths(
    source: &str,
    blocks: &[SplashBraceBlock],
    block: &SplashBraceBlock,
) -> Vec<String> {
    let bytes = source.as_bytes();
    let end = block.close.min(bytes.len());
    let mut paths = Vec::new();
    let mut i = block.open + 1;
    let mut nested_depth = 0usize;
    let mut in_string = false;
    let mut in_line_comment = false;
    let mut block_comment_depth = 0u32;

    while i < end {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if block_comment_depth > 0 {
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_comment_depth += 1;
                i += 2;
                continue;
            }
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_string {
            if b == b'\\' {
                i = (i + 2).min(end);
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_comment_depth = 1;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        match b {
            b'{' | b'(' | b'[' => {
                nested_depth += 1;
                i += 1;
                continue;
            }
            b'}' | b')' | b']' => {
                nested_depth = nested_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }

        let at_word = i == 0 || !(is_splash_ident_continue(bytes[i - 1]) || bytes[i - 1] == b'.');
        if nested_depth != 0 || !at_word || !is_splash_ident_start(b) {
            i += 1;
            continue;
        }
        // Dotted property path: `ident(.ident)*`.
        let path_start = i;
        let mut path_end = i;
        loop {
            while path_end < end && is_splash_ident_continue(bytes[path_end]) {
                path_end += 1;
            }
            let dot = skip_horiz_ws(bytes, path_end);
            let next = skip_horiz_ws(bytes, dot + 1);
            if dot < end && bytes[dot] == b'.' && next < end && is_splash_ident_start(bytes[next]) {
                path_end = next;
                continue;
            }
            break;
        }
        let op = skip_horiz_ws(bytes, path_end);
        let after_op = if bytes.get(op) == Some(&b'+') && bytes.get(op + 1) == Some(&b':') {
            Some(op + 2)
        } else if bytes.get(op) == Some(&b':') && !matches!(bytes.get(op + 1), Some(b':' | b'=')) {
            Some(op + 1)
        } else {
            None
        };
        let Some(after_op) = after_op else {
            i = path_end;
            continue;
        };
        let path: String = source[path_start..path_end]
            .chars()
            .filter(|c| !matches!(c, ' ' | '\t'))
            .collect();
        let value = skip_any_ws(bytes, after_op);
        if bytes.get(value) == Some(&b'{') {
            if let Some(nested) = block_index_at(blocks, value) {
                for sub in block_direct_property_paths(source, blocks, &blocks[nested]) {
                    paths.push(format!("{path}.{sub}"));
                }
            }
        }
        paths.push(path);
        i = value;
    }
    paths
}

/// Span of a bare `View` type name directly before the block opening at `open`
/// (`View{`, `name := View {`), never `SolidView`, `RoundedView` or `mod.widgets.View`.
fn bare_view_type_span(bytes: &[u8], open: usize) -> Option<(usize, usize)> {
    let mut end = open;
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && is_splash_ident_continue(bytes[start - 1]) {
        start -= 1;
    }
    if &bytes[start..end] != b"View" || (start > 0 && bytes[start - 1] == b'.') {
        return None;
    }
    Some((start, end))
}

/// Fast deterministic static pre-push Splash sanitizer & structural validator.
///
/// Auto-fixes applied right before publishing (`preview add`, `preview update`,
/// or `design push`), while passing already-valid Splash through byte-identical:
/// 1. Root-level `height: Fill` on the outermost standalone root widget block
///    is rewritten to `height: <h>` (from `target_size`) or `height: Fit` (when
///    `target_size` is `None`), leaving all nested child `height: Fill` blocks
///    untouched so previews never collapse to `Wx0` inside Town's `ScrollYView`.
/// 2. `draw_bg.radius:` is rewritten to `draw_bg.border_radius:`.
/// 3. Invalid `draw_text.wrap: Words` (or `Word`) is replaced with
///    `flow: Right{wrap: true}` — or stripped cleanly if the enclosing widget
///    block already defines `flow:`.
/// 4. A bare `View{}` that sets `draw_bg.color` (also `draw_bg +: {color: ..}`) without
///    `show_bg` paints nothing, so its type is rewritten to `SolidView` — or to
///    `RoundedView` when it sets any other `draw_bg` property (`border_radius`,
///    `border_size`, ...), which `SolidView` lacks.
pub fn sanitize_or_validate_splash(
    source: &str,
    target_size: Option<(u32, u32)>,
) -> Result<SanitizedSplash, String> {
    validate_splash_source(source)?;

    let bytes = source.as_bytes();
    let blocks = collect_splash_brace_blocks(source);
    let mut edits: Vec<SplashTextEdit> = Vec::new();
    let mut fixes: Vec<String> = Vec::new();

    // 1. Rewrite direct root-level `height: Fill` on the outermost standalone
    //    root widget block so Town's ScrollYView never collapses the preview to Wx0.
    if let Some(root) = blocks.iter().rfind(|b| b.depth == 1 && b.is_standalone) {
        let target_height = match target_size {
            Some((_, h)) if h > 0 => h.to_string(),
            _ => "Fit".to_string(),
        };
        let mut i = root.open + 1;
        let end = root.close.min(bytes.len());
        let mut nested_depth = 0usize;
        let mut in_string = false;
        let mut in_line_comment = false;
        let mut block_comment_depth = 0u32;
        let mut root_height_fixes = 0usize;

        while i < end {
            let b = bytes[i];
            if in_line_comment {
                if b == b'\n' {
                    in_line_comment = false;
                }
                i += 1;
                continue;
            }
            if block_comment_depth > 0 {
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    block_comment_depth += 1;
                    i += 2;
                    continue;
                }
                if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    block_comment_depth -= 1;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if in_string {
                if b == b'\\' {
                    i = (i + 2).min(end);
                    continue;
                }
                if b == b'"' {
                    in_string = false;
                }
                i += 1;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_comment_depth = 1;
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = true;
                i += 1;
                continue;
            }
            match b {
                b'{' | b'(' | b'[' => {
                    nested_depth += 1;
                    i += 1;
                    continue;
                }
                b'}' | b')' | b']' => {
                    nested_depth = nested_depth.saturating_sub(1);
                    i += 1;
                    continue;
                }
                _ => {}
            }

            if nested_depth == 0
                && b == b'h'
                && (i == 0 || (!is_splash_ident_continue(bytes[i - 1]) && bytes[i - 1] != b'.'))
            {
                if let Some(after_height) = match_splash_ident_at(bytes, i, b"height") {
                    let colon_pos = skip_horiz_ws(bytes, after_height);
                    if colon_pos < end
                        && bytes[colon_pos] == b':'
                        && bytes.get(colon_pos + 1) != Some(&b':')
                    {
                        let val_start = skip_any_ws(bytes, colon_pos + 1);
                        if let Some(val_end) = match_splash_ident_at(bytes, val_start, b"Fill") {
                            let after_val = skip_horiz_ws(bytes, val_end);
                            if !matches!(bytes.get(after_val), Some(b'(' | b'{')) {
                                edits.push(SplashTextEdit {
                                    start: val_start,
                                    end: val_end,
                                    replacement: target_height.clone(),
                                });
                                root_height_fixes += 1;
                                i = val_end;
                                continue;
                            }
                        }
                    }
                }
            }
            i += 1;
        }

        if root_height_fixes > 0 {
            fixes.push(format!("rewrote root height: Fill -> height: {target_height}"));
        }
    }

    // 2 & 3. Auto-fix `draw_bg.radius:` -> `draw_bg.border_radius:` and invalid
    //        `draw_text.wrap: Words` -> `flow: Right{wrap: true}` (or strip if
    //        the enclosing block already defines `flow:`).
    let mut block_stack: Vec<usize> = Vec::new();
    let mut next_block_idx = 0usize;
    let mut inserted_flow_blocks: HashSet<usize> = HashSet::new();
    let mut radius_fixes = 0usize;
    let mut wrap_replaced = 0usize;
    let mut wrap_stripped = 0usize;

    let mut i = 0usize;
    let mut in_string = false;
    let mut in_line_comment = false;
    let mut block_comment_depth = 0u32;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if block_comment_depth > 0 {
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_comment_depth += 1;
                i += 2;
                continue;
            }
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_string {
            if b == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_comment_depth = 1;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'{' {
            if next_block_idx < blocks.len() && blocks[next_block_idx].open == i {
                block_stack.push(next_block_idx);
                next_block_idx += 1;
            }
            i += 1;
            continue;
        }
        if b == b'}' {
            block_stack.pop();
            i += 1;
            continue;
        }

        if b == b'd' && (i == 0 || !is_splash_ident_continue(bytes[i - 1])) {
            // Match `draw_bg.radius:` -> `draw_bg.border_radius:`
            if let Some(after_bg) = match_splash_ident_at(bytes, i, b"draw_bg") {
                let dot_pos = skip_horiz_ws(bytes, after_bg);
                if bytes.get(dot_pos) == Some(&b'.') {
                    let radius_start = skip_horiz_ws(bytes, dot_pos + 1);
                    if let Some(radius_end) = match_splash_ident_at(bytes, radius_start, b"radius") {
                        let colon_pos = skip_horiz_ws(bytes, radius_end);
                        if bytes.get(colon_pos) == Some(&b':')
                            && bytes.get(colon_pos + 1) != Some(&b':')
                        {
                            edits.push(SplashTextEdit {
                                start: radius_start,
                                end: radius_end,
                                replacement: "border_radius".to_string(),
                            });
                            radius_fixes += 1;
                            i = colon_pos + 1;
                            continue;
                        }
                    }
                }
            }

            // Match `draw_text.wrap: Words` (or `Word`)
            if let Some(after_dt) = match_splash_ident_at(bytes, i, b"draw_text") {
                let dot_pos = skip_horiz_ws(bytes, after_dt);
                if bytes.get(dot_pos) == Some(&b'.') {
                    let wrap_start = skip_horiz_ws(bytes, dot_pos + 1);
                    if let Some(wrap_end) = match_splash_ident_at(bytes, wrap_start, b"wrap") {
                        let colon_pos = skip_horiz_ws(bytes, wrap_end);
                        if bytes.get(colon_pos) == Some(&b':')
                            && bytes.get(colon_pos + 1) != Some(&b':')
                        {
                            let val_start = skip_horiz_ws(bytes, colon_pos + 1);
                            let val_end = match_splash_ident_at(bytes, val_start, b"Words")
                                .or_else(|| match_splash_ident_at(bytes, val_start, b"Word"));
                            if let Some(val_end) = val_end {
                                let enclosing = block_stack.last().copied();
                                let already_has_flow = enclosing.is_some_and(|bidx| {
                                    inserted_flow_blocks.contains(&bidx)
                                        || block_has_direct_flow(source, &blocks[bidx])
                                });
                                if !already_has_flow {
                                    if let Some(bidx) = enclosing {
                                        inserted_flow_blocks.insert(bidx);
                                    }
                                    edits.push(SplashTextEdit {
                                        start: i,
                                        end: val_end,
                                        replacement: "flow: Right{wrap: true}".to_string(),
                                    });
                                    wrap_replaced += 1;
                                } else {
                                    let (strip_start, strip_end) =
                                        compute_strip_property_span(bytes, i, val_end);
                                    edits.push(SplashTextEdit {
                                        start: strip_start,
                                        end: strip_end,
                                        replacement: String::new(),
                                    });
                                    wrap_stripped += 1;
                                }
                                i = val_end;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        i += 1;
    }

    if radius_fixes > 0 {
        fixes.push(if radius_fixes == 1 {
            "rewrote draw_bg.radius -> draw_bg.border_radius".to_string()
        } else {
            format!("rewrote draw_bg.radius -> draw_bg.border_radius ({radius_fixes} occurrences)")
        });
    }
    if wrap_replaced > 0 {
        fixes.push(if wrap_replaced == 1 {
            "rewrote draw_text.wrap: Words -> flow: Right{wrap: true}".to_string()
        } else {
            format!(
                "rewrote draw_text.wrap: Words -> flow: Right{{wrap: true}} ({wrap_replaced} occurrences)"
            )
        });
    }
    if wrap_stripped > 0 {
        fixes.push(if wrap_stripped == 1 {
            "stripped redundant draw_text.wrap: Words (flow already present)".to_string()
        } else {
            format!(
                "stripped redundant draw_text.wrap: Words ({wrap_stripped} occurrences; flow already present)"
            )
        });
    }

    // 4. Bare `View{}` with `draw_bg.color` and no `show_bg` -> `SolidView` / `RoundedView`.
    let mut solid_fixes = 0usize;
    let mut rounded_fixes = 0usize;
    for block in &blocks {
        let Some((start, end)) = bare_view_type_span(bytes, block.open) else {
            continue;
        };
        let paths = block_direct_property_paths(source, &blocks, block);
        if paths.iter().any(|p| p == "show_bg") || !paths.iter().any(|p| p == "draw_bg.color") {
            continue;
        }
        let rounded = paths
            .iter()
            .any(|p| p.starts_with("draw_bg.") && p != "draw_bg.color");
        edits.push(SplashTextEdit {
            start,
            end,
            replacement: if rounded { "RoundedView" } else { "SolidView" }.to_string(),
        });
        if rounded {
            rounded_fixes += 1;
        } else {
            solid_fixes += 1;
        }
    }
    for (count, target) in [(solid_fixes, "SolidView"), (rounded_fixes, "RoundedView")] {
        match count {
            0 => {}
            1 => fixes.push(format!("rewrote bare View with draw_bg.color -> {target}")),
            n => fixes.push(format!(
                "rewrote bare View with draw_bg.color -> {target} ({n} occurrences)"
            )),
        }
    }

    if edits.is_empty() {
        return Ok(SanitizedSplash {
            source: source.to_string(),
            fixes,
        });
    }

    edits.sort_by_key(|e| (e.start, e.end));
    let mut out = String::with_capacity(source.len() + 64);
    let mut cursor = 0usize;
    for edit in &edits {
        if edit.start < cursor {
            continue;
        }
        out.push_str(&source[cursor..edit.start]);
        out.push_str(&edit.replacement);
        cursor = edit.end;
    }
    out.push_str(&source[cursor..]);

    validate_splash_source(&out)?;
    Ok(SanitizedSplash { source: out, fixes })
}

/// One human-readable progress milestone parsed live from streamed `TextDelta`s
/// for Town's compact Revising strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressMilestone {
    pub step: String,
    pub note: String,
}

/// Incremental line-oriented parser over streamed `TextDelta` chunks that
/// detects `PLAN: <sentence>` and `<<<SEARCH` hunk starts across arbitrary
/// chunk boundaries without ever flashing raw Splash code into the Revising strip.
#[derive(Default)]
pub struct StreamMilestoneParser {
    line_buf: String,
    in_fence: bool,
    plan_short: Option<String>,
    hunk_count: usize,
}

impl StreamMilestoneParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hunk_count(&self) -> usize {
        self.hunk_count
    }

    pub fn plan(&self) -> Option<&str> {
        self.plan_short.as_deref()
    }

    pub fn push_delta(&mut self, delta: &str) -> Vec<ProgressMilestone> {
        let mut out = Vec::new();
        self.line_buf.push_str(delta);
        while let Some(nl) = self.line_buf.find('\n') {
            let line = self.line_buf[..nl].trim_end_matches('\r').to_string();
            self.line_buf.drain(..=nl);
            if let Some(m) = self.process_line(&line) {
                out.push(m);
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<ProgressMilestone> {
        let mut out = Vec::new();
        if !self.line_buf.is_empty() {
            let line = std::mem::take(&mut self.line_buf);
            if let Some(m) = self.process_line(line.trim_end_matches('\r')) {
                out.push(m);
            }
        }
        out
    }

    fn process_line(&mut self, line: &str) -> Option<ProgressMilestone> {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            self.in_fence = !self.in_fence;
            return None;
        }
        if !self.in_fence && self.plan_short.is_none() {
            if let Some(rest) = trimmed.strip_prefix("PLAN:") {
                let plan = truncate_chars(rest.trim(), 96);
                if !plan.is_empty() {
                    self.plan_short = Some(plan.clone());
                    return Some(ProgressMilestone {
                        step: "planning".to_string(),
                        note: plan,
                    });
                }
            }
        }
        if trimmed == "<<<SEARCH" {
            self.hunk_count += 1;
            let note = match self.plan_short.as_deref() {
                Some(plan) => format!(
                    "{} · Patching edit #{}...",
                    truncate_chars(plan, 64),
                    self.hunk_count
                ),
                None => format!("Patching edit #{}...", self.hunk_count),
            };
            return Some(ProgressMilestone {
                step: "editing".to_string(),
                note,
            });
        }
        None
    }
}

/// Coalesced delta batch ready to send to `devhub preview progress`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressBatch {
    pub thought_delta: Option<String>,
    pub stream_delta: Option<String>,
}

/// Throttles/coalesces high-frequency streaming deltas so `devhub preview progress`
/// updates stay smooth (~12 Hz) without spawning a subprocess per token.
pub struct ProgressCoalescer {
    min_interval: Duration,
    byte_threshold: usize,
    pending_thought: String,
    pending_stream: String,
    last_flush: Option<Instant>,
}

impl ProgressCoalescer {
    pub fn new(min_interval: Duration, byte_threshold: usize) -> Self {
        Self {
            min_interval,
            byte_threshold: byte_threshold.max(1),
            pending_thought: String::new(),
            pending_stream: String::new(),
            last_flush: None,
        }
    }

    pub fn push_thought(&mut self, delta: &str) {
        self.pending_thought.push_str(delta);
    }

    pub fn push_stream(&mut self, delta: &str) {
        self.pending_stream.push_str(delta);
    }

    pub fn is_empty(&self) -> bool {
        self.pending_thought.is_empty() && self.pending_stream.is_empty()
    }

    pub fn should_flush(&self, now: Instant) -> bool {
        if self.is_empty() {
            return false;
        }
        let Some(last) = self.last_flush else {
            return true;
        };
        let buffered = self.pending_thought.len() + self.pending_stream.len();
        buffered >= self.byte_threshold || now.saturating_duration_since(last) >= self.min_interval
    }

    pub fn take_ready(&mut self, now: Instant) -> Option<ProgressBatch> {
        if !self.should_flush(now) {
            return None;
        }
        self.force_flush(now)
    }

    pub fn force_flush(&mut self, now: Instant) -> Option<ProgressBatch> {
        if self.is_empty() {
            return None;
        }
        self.last_flush = Some(now);
        let thought_delta = (!self.pending_thought.is_empty())
            .then(|| std::mem::take(&mut self.pending_thought));
        let stream_delta = (!self.pending_stream.is_empty())
            .then(|| std::mem::take(&mut self.pending_stream));
        Some(ProgressBatch {
            thought_delta,
            stream_delta,
        })
    }
}

/// Progress update payload sent via [`PreviewBridge::progress`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgressUpdate {
    pub note: Option<String>,
    pub step: Option<String>,
    pub thought_delta: Option<String>,
    pub stream_delta: Option<String>,
    pub clear: bool,
}

/// Creation payload sent via [`PreviewBridge::add`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddRequest {
    pub from: String,
    pub title: String,
    pub question: String,
    pub size: Option<(u32, u32)>,
    pub source: String,
}

/// Update payload sent via [`PreviewBridge::update`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateRequest {
    pub id: String,
    pub source: String,
    pub parent_rev: u32,
    pub branch: String,
    pub label: String,
    pub prompt: String,
}

/// Injectable interface over `devhub preview` CLI operations.
pub trait PreviewBridge: Send + Sync {
    fn list(&self) -> Result<Vec<PreviewSnapshot>, String>;
    fn show(&self, id: &str) -> Result<PreviewSnapshot, String>;
    fn wait(&self, id: &str, timeout_secs: Option<u64>) -> Result<PreviewSnapshot, String>;
    fn rev_source(&self, id: &str, rev: u32) -> Result<String, String>;
    fn progress(&self, id: &str, update: &ProgressUpdate) -> Result<(), String>;
    fn add(&self, req: &AddRequest) -> Result<String, String>;
    fn update(&self, req: &UpdateRequest) -> Result<u32, String>;
}

/// Production [`PreviewBridge`] invoking `<makepad> devhub preview ...`.
pub struct CliPreviewBridge {
    makepad_bin: PathBuf,
    temp_seq: AtomicU64,
}

impl CliPreviewBridge {
    pub fn new(makepad_bin: PathBuf) -> Self {
        Self {
            makepad_bin,
            temp_seq: AtomicU64::new(0),
        }
    }

    fn run_preview(&self, args: &[String]) -> Result<String, String> {
        let output = Command::new(&self.makepad_bin)
            .arg("devhub")
            .arg("preview")
            .args(args)
            .output()
            .map_err(|e| format!("failed to run {} devhub preview: {e}", self.makepad_bin.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let msg = if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            };
            return Err(if msg.is_empty() {
                format!("devhub preview exited with {}", output.status)
            } else {
                msg
            });
        }
        Ok(stdout)
    }
}

impl PreviewBridge for CliPreviewBridge {
    fn list(&self) -> Result<Vec<PreviewSnapshot>, String> {
        let out = self.run_preview(&["list".into(), "--json".into()])?;
        let mut recs = Vec::new();
        for line in out.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            recs.push(PreviewSnapshot::parse_json_line(trimmed)?);
        }
        Ok(recs)
    }

    fn show(&self, id: &str) -> Result<PreviewSnapshot, String> {
        let out = self.run_preview(&["show".into(), id.into(), "--json".into()])?;
        let line = out
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| format!("empty response from preview show {id}"))?;
        PreviewSnapshot::parse_json_line(line)
    }

    fn wait(&self, id: &str, timeout_secs: Option<u64>) -> Result<PreviewSnapshot, String> {
        let mut args = vec!["wait".to_string(), id.to_string(), "--json".to_string()];
        if let Some(secs) = timeout_secs {
            args.push("--timeout".into());
            args.push(secs.to_string());
        }
        let out = self.run_preview(&args)?;
        let line = out
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| format!("empty response from preview wait {id}"))?;
        PreviewSnapshot::parse_json_line(line)
    }

    fn rev_source(&self, id: &str, rev: u32) -> Result<String, String> {
        let out = self.run_preview(&[
            "rev-source".into(),
            id.into(),
            rev.to_string(),
            "--json".into(),
        ])?;
        let line = out
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| format!("empty response from preview rev-source {id} {rev}"))?;
        let v = json::parse_depth(line.trim().as_bytes(), json::TOOL_JSON_DEPTH)
            .map_err(|e| format!("invalid rev-source JSON: {e}"))?;
        if let Some(err) = v.get("err").and_then(Value::as_str) {
            return Err(err.to_string());
        }
        v.get("source")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "rev-source JSON missing source field".to_string())
    }

    fn progress(&self, id: &str, update: &ProgressUpdate) -> Result<(), String> {
        let mut args = vec!["progress".to_string(), id.to_string()];
        if update.clear {
            args.push("--clear".into());
        } else {
            if let Some(note) = update.note.as_deref().filter(|t| !t.trim().is_empty()) {
                args.push("--note".into());
                args.push(sanitize_cli_arg_value(note.trim()));
            }
            if let Some(step) = update.step.as_deref().filter(|t| !t.trim().is_empty()) {
                args.push("--step".into());
                args.push(sanitize_cli_arg_value(step.trim()));
            }
            if let Some(td) = update.thought_delta.as_deref().filter(|t| !t.is_empty()) {
                args.push("--thought-delta".into());
                args.push(sanitize_cli_arg_value(td));
            }
            if let Some(sd) = update.stream_delta.as_deref().filter(|t| !t.is_empty()) {
                args.push("--stream-delta".into());
                args.push(sanitize_cli_arg_value(sd));
            }
        }
        if args.len() == 2 {
            return Ok(());
        }
        self.run_preview(&args)?;
        Ok(())
    }

    fn add(&self, req: &AddRequest) -> Result<String, String> {
        let dir = std::env::temp_dir().join("makepad-design-listener");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create temp dir {}: {e}", dir.display()))?;
        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!("add-{}-{seq}.splash", std::process::id()));
        std::fs::write(&tmp, &req.source)
            .map_err(|e| format!("cannot write temp splash {}: {e}", tmp.display()))?;

        let mut args = vec![
            "add".to_string(),
            "--from".to_string(),
            sanitize_cli_arg_value(&req.from),
            "--title".to_string(),
            sanitize_cli_arg_value(&req.title),
        ];
        if !req.question.trim().is_empty() {
            args.push("--question".into());
            args.push(sanitize_cli_arg_value(req.question.trim()));
        }
        if let Some((w, h)) = req.size {
            args.push("--size".into());
            args.push(format!("{w}x{h}"));
        }
        args.push(tmp.to_string_lossy().into_owned());

        let result = self.run_preview(&args);
        let _ = std::fs::remove_file(&tmp);
        let out = result?;
        out.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "devhub preview add returned empty id".to_string())
    }

    fn update(&self, req: &UpdateRequest) -> Result<u32, String> {
        let dir = std::env::temp_dir().join("makepad-design-listener");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create temp dir {}: {e}", dir.display()))?;
        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!("update-{}-{}-{seq}.splash", req.id, std::process::id()));
        std::fs::write(&tmp, &req.source)
            .map_err(|e| format!("cannot write temp splash {}: {e}", tmp.display()))?;

        let mut args = vec![
            "update".to_string(),
            req.id.clone(),
            "--parent".to_string(),
            req.parent_rev.to_string(),
            "--branch".to_string(),
            sanitize_cli_arg_value(&req.branch),
        ];
        if !req.label.trim().is_empty() {
            args.push("--label".into());
            args.push(sanitize_cli_arg_value(req.label.trim()));
        }
        if !req.prompt.trim().is_empty() {
            args.push("--prompt".into());
            args.push(sanitize_cli_arg_value(req.prompt.trim()));
        }
        args.push(tmp.to_string_lossy().into_owned());

        let result = self.run_preview(&args);
        let _ = std::fs::remove_file(&tmp);
        let out = result?;
        parse_update_rev(&out, req.parent_rev + 1)
    }
}

fn parse_update_rev(stdout: &str, fallback: u32) -> Result<u32, String> {
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if let Some(pos) = parts.iter().position(|p| *p == "rev") {
            if let Some(rev) = parts.get(pos + 1).and_then(|n| n.parse::<u32>().ok()) {
                return Ok(rev);
            }
        }
    }
    Ok(fallback)
}

/// One local Co-op Design edit job parsed from `devhub design wait/show --json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesignJobInfo {
    /// `DE-<n>` (or `DR-<n>`).
    pub job_id: String,
    pub town_id: String,
    pub design_id: String,
    pub base_rev_id: String,
    pub base_rev_num: u32,
    pub target_branch: String,
    pub title: String,
    pub question: String,
    pub prompt: String,
    pub local_seat: String,
    pub engine_hint: Option<String>,
    pub size: Option<(u32, u32)>,
    pub annotations: Vec<PreviewAnnotationInfo>,
    pub base_source_file: Option<String>,
    pub inline_source: Option<String>,
    pub image_png: Option<String>,
    pub status: String,
    pub created_ms: u64,
}

impl DesignJobInfo {
    pub fn from_value(v: &Value) -> Option<Self> {
        let text = |key: &str| {
            v.get(key)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        };
        let job_id = text("job_id").or_else(|| text("req_id"))?;
        let annotations = v
            .get("annotations")
            .and_then(Value::as_arr)
            .map(|arr| {
                arr.iter()
                    .filter_map(PreviewAnnotationInfo::from_value)
                    .collect()
            })
            .unwrap_or_default();
        let size = text("size").and_then(|s| parse_size_str(&s));
        Some(Self {
            job_id,
            town_id: text("town_id").unwrap_or_default(),
            design_id: text("design_id").unwrap_or_default(),
            base_rev_id: text("base_rev_id").unwrap_or_default(),
            base_rev_num: v
                .get("base_rev_num")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1),
            target_branch: text("target_branch")
                .or_else(|| text("branch"))
                .unwrap_or_else(|| "main".to_string()),
            title: text("title").unwrap_or_default(),
            question: text("question").unwrap_or_default(),
            prompt: text("prompt").or_else(|| text("note")).unwrap_or_default(),
            local_seat: text("local_seat").unwrap_or_default(),
            engine_hint: text("engine_hint"),
            size,
            annotations,
            base_source_file: text("base_source_file"),
            inline_source: v
                .get("source")
                .and_then(Value::as_str)
                .filter(|s| s.contains('{'))
                .map(str::to_string),
            image_png: text("image_png"),
            status: text("status").unwrap_or_else(|| "queued".to_string()),
            created_ms: v.get("created_ms").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    /// Build a [`PreviewSnapshot`] view so Co-op Designs reuse the exact same
    /// Splash prompt builders and feedback summarizer as `devhub preview`.
    pub fn to_prompt_snapshot(&self) -> PreviewSnapshot {
        PreviewSnapshot {
            id: self.design_id.clone(),
            rev: self.base_rev_num.max(1),
            from: self.local_seat.clone(),
            title: self.title.clone(),
            question: self.question.clone(),
            size: self.size,
            source: String::new(),
            compile_ok: None,
            compile_errors: Vec::new(),
            status: "feedback".to_string(),
            verdict_text: (!self.prompt.trim().is_empty()).then(|| self.prompt.clone()),
            verdict_ms: Some(self.created_ms),
            verdict_rev: Some(self.base_rev_num.max(1)),
            verdict_image: self.image_png.clone(),
            annotations: self.annotations.clone(),
            revisions: vec![PreviewRevisionInfo {
                rev: self.base_rev_num.max(1),
                parent_rev: None,
                branch: self.target_branch.clone(),
                label: self.title.clone(),
            }],
        }
    }
}

/// Owner-approved final Co-op Design submission (`DF-<n>`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DesignFinalInfo {
    pub submit_id: String,
    pub town_id: String,
    pub design_id: String,
    pub rev_id: String,
    pub rev_num: u32,
    pub branch: String,
    pub rev_author: String,
    pub owner_seat: String,
    pub local_seat: String,
    pub title: String,
    pub note: String,
    pub source_file: Option<String>,
    pub image_png: Option<String>,
    pub linked_preview_id: Option<String>,
    pub at_ms: u64,
}

impl DesignFinalInfo {
    pub fn from_value(v: &Value) -> Option<Self> {
        let text = |key: &str| {
            v.get(key)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        };
        let submit_id = text("submit_id").or_else(|| text("final_id"))?;
        Some(Self {
            submit_id,
            town_id: text("town_id").unwrap_or_default(),
            design_id: text("design_id").unwrap_or_default(),
            rev_id: text("rev_id").unwrap_or_default(),
            rev_num: v
                .get("rev_num")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0),
            branch: text("branch").unwrap_or_else(|| "main".to_string()),
            rev_author: text("rev_author").unwrap_or_default(),
            owner_seat: text("owner_seat").unwrap_or_default(),
            local_seat: text("local_seat").unwrap_or_default(),
            title: text("title").unwrap_or_default(),
            note: text("note").unwrap_or_default(),
            source_file: text("source_file").or_else(|| text("source_path")),
            image_png: text("image_png"),
            linked_preview_id: text("linked_preview_id"),
            at_ms: v.get("at_ms").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

/// One item returned by `devhub design wait/list/show --json`.
#[derive(Clone, Debug, PartialEq)]
pub enum DesignWaitItem {
    Edit(DesignJobInfo),
    Final(DesignFinalInfo),
}

impl DesignWaitItem {
    pub fn parse_json_line(line: &str) -> Result<Self, String> {
        let v = json::parse_depth(line.trim().as_bytes(), json::TOOL_JSON_DEPTH)
            .map_err(|e| format!("invalid design JSON: {e}"))?;
        if let Some(err) = v.get("err").and_then(Value::as_str) {
            return Err(err.to_string());
        }
        let kind = v.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "edit" | "job" => {
                let obj = v.get("job").unwrap_or(&v);
                DesignJobInfo::from_value(obj)
                    .map(DesignWaitItem::Edit)
                    .ok_or_else(|| "design edit JSON missing job_id".to_string())
            }
            "final" => {
                let obj = v.get("final").unwrap_or(&v);
                DesignFinalInfo::from_value(obj)
                    .map(DesignWaitItem::Final)
                    .ok_or_else(|| "design final JSON missing submit_id".to_string())
            }
            _ => Err(format!("unknown design wait item kind {kind:?}")),
        }
    }
}

/// Push payload sent via [`DesignBridge::push`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesignPushRequest {
    pub job_id: String,
    pub source: String,
    pub label: String,
    pub engine: String,
    pub size: Option<(u32, u32)>,
}

/// Injectable interface over `devhub design` CLI operations.
pub trait DesignBridge: Send + Sync {
    fn list(&self) -> Result<Vec<DesignWaitItem>, String>;
    fn show(&self, id: &str) -> Result<DesignWaitItem, String>;
    fn wait(
        &self,
        kind: &str,
        since_id: Option<&str>,
        timeout_secs: Option<u64>,
    ) -> Result<DesignWaitItem, String>;
    fn progress(&self, job_id: &str, update: &ProgressUpdate) -> Result<(), String>;
    fn push(&self, req: &DesignPushRequest) -> Result<String, String>;
    fn fail(&self, job_id: &str, error: &str) -> Result<(), String>;
}

/// Production [`DesignBridge`] invoking `<makepad> devhub design ...`.
pub struct CliDesignBridge {
    makepad_bin: PathBuf,
    temp_seq: AtomicU64,
}

impl CliDesignBridge {
    pub fn new(makepad_bin: PathBuf) -> Self {
        Self {
            makepad_bin,
            temp_seq: AtomicU64::new(0),
        }
    }

    fn run_design(&self, args: &[String]) -> Result<String, String> {
        let output = Command::new(&self.makepad_bin)
            .arg("devhub")
            .arg("design")
            .args(args)
            .output()
            .map_err(|e| {
                format!(
                    "failed to run {} devhub design: {e}",
                    self.makepad_bin.display()
                )
            })?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let msg = if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            };
            return Err(if msg.is_empty() {
                format!("devhub design exited with {}", output.status)
            } else {
                msg
            });
        }
        Ok(stdout)
    }
}

impl DesignBridge for CliDesignBridge {
    fn list(&self) -> Result<Vec<DesignWaitItem>, String> {
        let out = self.run_design(&["list".into(), "--json".into()])?;
        let mut items = Vec::new();
        for line in out.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(item) = DesignWaitItem::parse_json_line(trimmed) {
                items.push(item);
            }
        }
        Ok(items)
    }

    fn show(&self, id: &str) -> Result<DesignWaitItem, String> {
        let out = self.run_design(&["show".into(), id.into(), "--json".into()])?;
        let line = out
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| format!("empty response from design show {id}"))?;
        DesignWaitItem::parse_json_line(line)
    }

    fn wait(
        &self,
        kind: &str,
        since_id: Option<&str>,
        timeout_secs: Option<u64>,
    ) -> Result<DesignWaitItem, String> {
        let mut args = vec![
            "wait".to_string(),
            "--kind".to_string(),
            kind.to_string(),
            "--json".to_string(),
        ];
        if let Some(since) = since_id.filter(|s| !s.trim().is_empty()) {
            args.push("--since".into());
            args.push(since.to_string());
        }
        if let Some(secs) = timeout_secs {
            args.push("--timeout".into());
            args.push(secs.to_string());
        }
        let out = self.run_design(&args)?;
        let line = out
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| "empty response from design wait".to_string())?;
        DesignWaitItem::parse_json_line(line)
    }

    fn progress(&self, job_id: &str, update: &ProgressUpdate) -> Result<(), String> {
        let mut args = vec!["progress".to_string(), job_id.to_string()];
        if update.clear {
            args.push("--clear".into());
        } else {
            if let Some(note) = update.note.as_deref().filter(|t| !t.trim().is_empty()) {
                args.push("--note".into());
                args.push(sanitize_cli_arg_value(note.trim()));
            }
            if let Some(step) = update.step.as_deref().filter(|t| !t.trim().is_empty()) {
                args.push("--step".into());
                args.push(sanitize_cli_arg_value(step.trim()));
            }
            if let Some(td) = update.thought_delta.as_deref().filter(|t| !t.is_empty()) {
                args.push("--thought-delta".into());
                args.push(sanitize_cli_arg_value(td));
            }
            if let Some(sd) = update.stream_delta.as_deref().filter(|t| !t.is_empty()) {
                args.push("--stream-delta".into());
                args.push(sanitize_cli_arg_value(sd));
            }
        }
        if args.len() == 2 {
            return Ok(());
        }
        self.run_design(&args)?;
        Ok(())
    }

    fn push(&self, req: &DesignPushRequest) -> Result<String, String> {
        let dir = std::env::temp_dir().join("makepad-design-listener");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create temp dir {}: {e}", dir.display()))?;
        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!("push-{}-{}-{seq}.splash", req.job_id, std::process::id()));
        std::fs::write(&tmp, &req.source)
            .map_err(|e| format!("cannot write temp splash {}: {e}", tmp.display()))?;

        let mut args = vec![
            "push".to_string(),
            req.job_id.clone(),
            tmp.to_string_lossy().into_owned(),
            "--json".to_string(),
        ];
        if !req.label.trim().is_empty() {
            args.push("--label".into());
            args.push(sanitize_cli_arg_value(req.label.trim()));
        }
        if !req.engine.trim().is_empty() {
            args.push("--engine".into());
            args.push(sanitize_cli_arg_value(req.engine.trim()));
        }
        if let Some((w, h)) = req.size {
            args.push("--size".into());
            args.push(format!("{w}x{h}"));
        }

        let result = self.run_design(&args);
        let _ = std::fs::remove_file(&tmp);
        let out = result?;
        if let Some(line) = out.lines().find(|l| !l.trim().is_empty()) {
            if let Ok(v) = json::parse_depth(line.trim().as_bytes(), json::TOOL_JSON_DEPTH) {
                if let Some(pid) = v.get("push_id").and_then(Value::as_str) {
                    return Ok(pid.to_string());
                }
            }
        }
        Ok(format!("DP-{}", req.job_id))
    }

    fn fail(&self, job_id: &str, error: &str) -> Result<(), String> {
        let trimmed = error.trim();
        let safe = if trimmed.is_empty() {
            "design edit failed".to_string()
        } else if trimmed.starts_with('-') {
            format!("error: {trimmed}")
        } else {
            trimmed.to_string()
        };
        self.run_design(&["fail".into(), job_id.into(), safe])?;
        Ok(())
    }
}

fn is_missing_design_service_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("no command")
        || lower.contains("unknown service")
        || lower.contains("no service")
        || lower.contains("unknown command")
}

/// Abstract warm design session implemented by [`DesignWorker`] and offline mocks.
pub trait DesignSession {
    fn engine(&self) -> DesignEngine;
    fn reset_session(&self);
    fn send_prompt(&self, turn: u64, prompt: DesignPrompt);
    fn cancel(&self);
    fn try_recv(&self) -> Option<(u64, DesignEvent)>;
}

impl DesignSession for DesignWorker {
    fn engine(&self) -> DesignEngine {
        DesignWorker::engine(self)
    }

    fn reset_session(&self) {
        DesignWorker::reset_session(self);
    }

    fn send_prompt(&self, turn: u64, prompt: DesignPrompt) {
        DesignWorker::send_prompt(self, turn, prompt);
    }

    fn cancel(&self) {
        DesignWorker::cancel(self);
    }

    fn try_recv(&self) -> Option<(u64, DesignEvent)> {
        DesignWorker::try_recv(self)
    }
}

/// Deterministic offline mock session for `--dry-run-mock`.
pub struct DryRunMockSession {
    engine: DesignEngine,
    events: std::sync::Mutex<std::collections::VecDeque<(u64, DesignEvent)>>,
    session_seq: AtomicU64,
}

impl DryRunMockSession {
    pub fn new(engine: DesignEngine) -> Self {
        let mut q = std::collections::VecDeque::new();
        q.push_back((
            0,
            DesignEvent::Ready {
                engine,
                session_id: "dry-run-1".to_string(),
                supports_image: true,
            },
        ));
        Self {
            engine,
            events: std::sync::Mutex::new(q),
            session_seq: AtomicU64::new(1),
        }
    }
}

impl DesignSession for DryRunMockSession {
    fn engine(&self) -> DesignEngine {
        self.engine
    }

    fn reset_session(&self) {
        let n = self.session_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut q = self.events.lock().unwrap();
        q.push_back((
            0,
            DesignEvent::Ready {
                engine: self.engine,
                session_id: format!("dry-run-{n}"),
                supports_image: true,
            },
        ));
    }

    fn send_prompt(&self, turn: u64, prompt: DesignPrompt) {
        let base = extract_fenced_splash(&prompt.text)
            .unwrap_or_else(|| "View{width: 400, height: 240, align: Align{y: 0.5}}".to_string());
        let thought = "Dry-run mock inspecting feedback and Splash tree.".to_string();
        let reply = format!(
            "PLAN: Dry-run mock pass preserving valid Splash.\n```splash\n{base}\n```\nSUMMARY: Dry-run preview update"
        );
        let mut q = self.events.lock().unwrap();
        q.push_back((turn, DesignEvent::ThoughtDelta(thought.clone())));
        q.push_back((turn, DesignEvent::TextDelta(reply.clone())));
        q.push_back((
            turn,
            DesignEvent::Usage {
                input_tokens: 100,
                output_tokens: 40,
                cached_tokens: 0,
            },
        ));
        q.push_back((turn, DesignEvent::TurnDone { text: reply, thought }));
    }

    fn cancel(&self) {}

    fn try_recv(&self) -> Option<(u64, DesignEvent)> {
        self.events.lock().unwrap().pop_front()
    }
}

/// Sink for structured NDJSON lifecycle events reported back to main.
pub trait ReportSink {
    fn emit(&mut self, event: &Value, human_summary: &str);
}

/// Default reporter writing NDJSON to stdout and crisp summaries to stderr.
pub struct StdoutReportSink;

impl ReportSink for StdoutReportSink {
    fn emit(&mut self, event: &Value, human_summary: &str) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", event.to_json());
        let _ = stdout.flush();
        if !human_summary.is_empty() {
            eprintln!("[design-listener] {human_summary}");
        }
    }
}

/// Outcome of handling one preview snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandleOutcome {
    Skipped,
    Approved { rev: u32 },
    Updated { parent_rev: u32, new_rev: u32, branch: String },
    Failed(String),
}

/// Outcome of handling one `Shift+F10` live-edit package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveEditOutcome {
    PrototypeCreated { preview_id: String, title: String },
    LiveEditQueued { id: String },
    Failed(String),
}

/// Outcome of handling one Co-op Design item (`DE-<n>` edit or `DF-<n>` final).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesignHandleOutcome {
    Skipped,
    Pushed { job_id: String, push_id: String },
    FinalSubmitted { submit_id: String },
    Failed(String),
}

#[derive(Clone, Copy)]
enum ProgressTarget<'a> {
    Preview(&'a str),
    Design(&'a str),
}

impl<'a> ProgressTarget<'a> {
    fn id(self) -> &'a str {
        match self {
            Self::Preview(id) | Self::Design(id) => id,
        }
    }
}

enum LoopEvent {
    PreviewReady(PreviewSnapshot),
    PreviewWaitErr(String, String),
    LiveEdit(PathBuf, LiveEditRequest),
    DesignItem(DesignWaitItem),
    DesignWaitWarn(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProcessedVerdict {
    verdict_rev: u32,
    verdict_ms: Option<u64>,
    status: String,
}

struct StreamTurnResult {
    reply_text: String,
    ttft_ms: Option<u64>,
    usage: (u64, u64, u64),
    hunk_count: usize,
}

type SessionFactory = Box<dyn FnMut(DesignEngine) -> Result<Box<dyn DesignSession>, String>>;

/// Stateful external Design Preview listener owning one warm [`DesignSession`].
pub struct DesignListener {
    config: ListenerConfig,
    bridge: Arc<dyn PreviewBridge>,
    design_bridge: Option<Arc<dyn DesignBridge>>,
    make_session: SessionFactory,
    reporter: Box<dyn ReportSink>,
    session: Option<Box<dyn DesignSession>>,
    session_ready: bool,
    active_preview_id: Option<String>,
    last_published_rev: HashMap<String, u32>,
    last_design_pushed_rev: HashMap<(String, String), u32>,
    processed_verdicts: HashMap<String, ProcessedVerdict>,
    processed_design_ids: HashSet<String>,
    approved_reported: HashMap<String, u32>,
    compile_heals: HashMap<String, (u32, u8)>,
    turn_seq: u64,
}

impl DesignListener {
    pub fn new(
        config: ListenerConfig,
        bridge: Arc<dyn PreviewBridge>,
        make_session: SessionFactory,
        reporter: Box<dyn ReportSink>,
    ) -> Self {
        Self {
            config,
            bridge,
            design_bridge: None,
            make_session,
            reporter,
            session: None,
            session_ready: false,
            active_preview_id: None,
            last_published_rev: HashMap::new(),
            last_design_pushed_rev: HashMap::new(),
            processed_verdicts: HashMap::new(),
            processed_design_ids: HashSet::new(),
            approved_reported: HashMap::new(),
            compile_heals: HashMap::new(),
            turn_seq: 0,
        }
    }

    /// Attach a [`DesignBridge`] for `--watch-designs` Co-op Design handling.
    pub fn with_design_bridge(mut self, bridge: Arc<dyn DesignBridge>) -> Self {
        self.design_bridge = Some(bridge);
        self
    }

    /// Emit the initial `started` lifecycle event.
    pub fn emit_started(&mut self) {
        let targets = Value::Arr(self.config.previews.iter().map(json::s).collect());
        let live_dir = self
            .config
            .watch_live_edits
            .then(|| resolve_live_edits_dir(self.config.live_edits_dir.as_deref()));
        let ev = json::obj(vec![
            ("event", json::s("started")),
            ("backend", json::s(self.config.backend.id())),
            ("targets", targets),
            ("watch_all", Value::Bool(self.config.watch_all)),
            ("watch_live_edits", Value::Bool(self.config.watch_live_edits)),
            ("watch_designs", Value::Bool(self.config.watch_designs)),
            (
                "live_edits_dir",
                live_dir
                    .as_ref()
                    .map_or(Value::Null, |p| json::s(p.to_string_lossy().into_owned())),
            ),
            ("once", Value::Bool(self.config.once)),
            ("dry_run", Value::Bool(self.config.dry_run_mock)),
        ]);
        let mut scopes = Vec::new();
        if self.config.watch_all {
            scopes.push("all previews".to_string());
        } else if !self.config.previews.is_empty() {
            scopes.push(self.config.previews.join(", "));
        }
        if let Some(dir) = &live_dir {
            scopes.push(format!("live-edits({})", dir.display()));
        }
        if self.config.watch_designs {
            scopes.push("coop-designs".to_string());
        }
        let scope = if scopes.is_empty() {
            "none".to_string()
        } else {
            scopes.join(" + ")
        };
        self.reporter.emit(
            &ev,
            &format!("started ({}) watching {scope}", self.config.backend.label()),
        );
    }

    /// Pre-warm the persistent [`DesignSession`] at startup so the first
    /// user feedback turn pays zero process-spawn / handshake cold start.
    /// Any transient failure is logged as a non-fatal warning and retried
    /// lazily on the first turn.
    pub fn prewarm(&mut self) {
        if self.session.is_some() && self.session_ready {
            return;
        }
        let t0 = Instant::now();
        let worker = match (self.make_session)(self.config.backend) {
            Ok(w) => w,
            Err(err) => {
                self.emit_prewarm_warning(&err, t0.elapsed().as_millis() as u64);
                return;
            }
        };
        self.session = Some(worker);
        self.session_ready = false;
        self.active_preview_id = None;
        match self.wait_for_ready() {
            Ok(()) => {
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                let ev = json::obj(vec![
                    ("event", json::s("prewarmed")),
                    ("backend", json::s(self.config.backend.id())),
                    ("elapsed_ms", Value::Int(elapsed_ms as i64)),
                ]);
                self.reporter.emit(
                    &ev,
                    &format!(
                        "pre-warmed {} session in {elapsed_ms} ms",
                        self.config.backend.label()
                    ),
                );
            }
            Err(err) => {
                self.emit_prewarm_warning(&err, t0.elapsed().as_millis() as u64);
            }
        }
    }

    fn emit_prewarm_warning(&mut self, err: &str, elapsed_ms: u64) {
        let ev = json::obj(vec![
            ("event", json::s("prewarm_warning")),
            ("backend", json::s(self.config.backend.id())),
            ("message", json::s(err)),
            ("elapsed_ms", Value::Int(elapsed_ms as i64)),
        ]);
        self.reporter.emit(
            &ev,
            &format!(
                "pre-warm warning ({}, {elapsed_ms} ms; will retry lazily on first turn): {err}",
                self.config.backend.label()
            ),
        );
    }

    /// Run the reactive event-driven loop until `--once` completes or `stop` is signaled.
    pub fn run(&mut self, stop: Arc<AtomicBool>) -> Result<(), String> {
        self.emit_started();
        self.prewarm();
        if !self.config.watch_all
            && !self.config.watch_live_edits
            && !self.config.watch_designs
            && self.config.previews.len() == 1
        {
            let id = self.config.previews[0].clone();
            return self.run_single_preview(&id, &stop);
        }
        self.run_multi_preview(&stop)
    }

    fn run_single_preview(&mut self, id: &str, stop: &AtomicBool) -> Result<(), String> {
        while !stop.load(Ordering::Relaxed) {
            let snap = match self.bridge.wait(id, Some(DEFAULT_WAIT_TIMEOUT_SECS)) {
                Ok(snap) => snap,
                Err(err) if err.contains("timed out") => continue,
                Err(err) => {
                    self.emit_error(id, "wait", &err, 0);
                    if self.config.once {
                        return Err(err);
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            match self.handle_snapshot(&snap) {
                HandleOutcome::Updated { .. } => {
                    if self.config.once {
                        return Ok(());
                    }
                }
                HandleOutcome::Approved { .. } => {
                    if self.config.once {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
                HandleOutcome::Skipped => {
                    std::thread::sleep(Duration::from_secs(1));
                }
                HandleOutcome::Failed(err) => {
                    if self.config.once {
                        return Err(err);
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }
        Ok(())
    }

    fn run_multi_preview(&mut self, stop: &Arc<AtomicBool>) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<LoopEvent>();
        let mut active_waiters: HashSet<String> = HashSet::new();

        let spawn_waiter = |id: String,
                            bridge: Arc<dyn PreviewBridge>,
                            tx: mpsc::Sender<LoopEvent>,
                            stop: Arc<AtomicBool>| {
            std::thread::Builder::new()
                .name(format!("preview-wait-{id}"))
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match bridge.wait(&id, Some(DEFAULT_WAIT_TIMEOUT_SECS)) {
                            Ok(snap) => {
                                let _ = tx.send(LoopEvent::PreviewReady(snap));
                                return;
                            }
                            Err(err) if err.contains("timed out") => continue,
                            Err(err) => {
                                let _ = tx.send(LoopEvent::PreviewWaitErr(id, err));
                                return;
                            }
                        }
                    }
                })
                .ok();
        };

        let bridge_for_waiters = Arc::clone(&self.bridge);
        let rearm_ids = |targets: Vec<String>, active: &mut HashSet<String>| {
            for id in targets {
                if active.insert(id.clone()) {
                    spawn_waiter(
                        id,
                        Arc::clone(&bridge_for_waiters),
                        tx.clone(),
                        Arc::clone(stop),
                    );
                }
            }
        };

        let live_edits_dir = self
            .config
            .watch_live_edits
            .then(|| resolve_live_edits_dir(self.config.live_edits_dir.as_deref()));

        if let Some(dir) = live_edits_dir.clone() {
            let tx_live = tx.clone();
            let stop_live = Arc::clone(stop);
            std::thread::Builder::new()
                .name("live-edits-watch".into())
                .spawn(move || {
                    let mut watcher = LiveEditsWatcher::new(dir);
                    while !stop_live.load(Ordering::Relaxed) {
                        for (path, req) in watcher.poll_new() {
                            if tx_live.send(LoopEvent::LiveEdit(path, req)).is_err() {
                                return;
                            }
                        }
                        std::thread::sleep(LIVE_EDITS_POLL_INTERVAL);
                    }
                })
                .ok();
        }

        if self.config.watch_designs {
            if let Some(design_bridge) = self.design_bridge.clone() {
                // Separate Condvar waiters for `edit` and `final` so `--since DE-<n>`
                // and `--since DF-<n>` cursors never collide or spin on historical finals.
                let tx_edit = tx.clone();
                let stop_edit = Arc::clone(stop);
                let db_edit = Arc::clone(&design_bridge);
                std::thread::Builder::new()
                    .name("design-wait-edit".into())
                    .spawn(move || {
                        let mut last_de: Option<String> = None;
                        let mut warned_missing = false;
                        while !stop_edit.load(Ordering::Relaxed) {
                            match db_edit.wait(
                                "edit",
                                last_de.as_deref(),
                                Some(DEFAULT_WAIT_TIMEOUT_SECS),
                            ) {
                                Ok(item) => {
                                    warned_missing = false;
                                    if let DesignWaitItem::Edit(ref job) = item {
                                        last_de = Some(job.job_id.clone());
                                    }
                                    if tx_edit.send(LoopEvent::DesignItem(item)).is_err() {
                                        return;
                                    }
                                }
                                Err(err) if err.contains("timed out") => continue,
                                Err(err) if is_missing_design_service_error(&err) => {
                                    if !warned_missing {
                                        warned_missing = true;
                                        let _ = tx_edit.send(LoopEvent::DesignWaitWarn(err));
                                    }
                                    std::thread::sleep(Duration::from_secs(5));
                                }
                                Err(err) => {
                                    let _ = tx_edit.send(LoopEvent::DesignWaitWarn(err));
                                    std::thread::sleep(Duration::from_secs(2));
                                }
                            }
                        }
                    })
                    .ok();

                let tx_final = tx.clone();
                let stop_final = Arc::clone(stop);
                let db_final = Arc::clone(&design_bridge);
                std::thread::Builder::new()
                    .name("design-wait-final".into())
                    .spawn(move || {
                        // Snapshot existing final IDs so historical finals aren't re-emitted on startup.
                        let mut last_df: Option<String> = db_final.list().ok().and_then(|items| {
                            items
                                .into_iter()
                                .filter_map(|it| match it {
                                    DesignWaitItem::Final(f) => Some(f.submit_id),
                                    DesignWaitItem::Edit(_) => None,
                                })
                                .max_by_key(|id| {
                                    id.strip_prefix("DF-")
                                        .and_then(|n| n.parse::<u64>().ok())
                                        .unwrap_or(0)
                                })
                        });
                        while !stop_final.load(Ordering::Relaxed) {
                            match db_final.wait(
                                "final",
                                last_df.as_deref(),
                                Some(DEFAULT_WAIT_TIMEOUT_SECS),
                            ) {
                                Ok(item) => {
                                    if let DesignWaitItem::Final(ref fin) = item {
                                        last_df = Some(fin.submit_id.clone());
                                    }
                                    if tx_final.send(LoopEvent::DesignItem(item)).is_err() {
                                        return;
                                    }
                                }
                                Err(err) if err.contains("timed out") => continue,
                                Err(err) if is_missing_design_service_error(&err) => {
                                    std::thread::sleep(Duration::from_secs(5));
                                }
                                Err(_) => {
                                    std::thread::sleep(Duration::from_secs(2));
                                }
                            }
                        }
                    })
                    .ok();
            }
        }

        if self.config.watch_all {
            if let Ok(list) = self.bridge.list() {
                let ids = list.into_iter().map(|r| r.id).collect();
                rearm_ids(ids, &mut active_waiters);
            }
        } else {
            rearm_ids(self.config.previews.clone(), &mut active_waiters);
        }

        let mut last_discovery = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            if self.config.watch_all && last_discovery.elapsed() >= Duration::from_secs(2) {
                last_discovery = Instant::now();
                if let Ok(list) = self.bridge.list() {
                    let ids = list.into_iter().map(|r| r.id).collect();
                    rearm_ids(ids, &mut active_waiters);
                }
            }
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(LoopEvent::PreviewReady(snap)) => {
                    let id = snap.id.clone();
                    active_waiters.remove(&id);
                    let outcome = self.handle_snapshot(&snap);
                    match outcome {
                        HandleOutcome::Updated { .. } => {
                            if self.config.once {
                                stop.store(true, Ordering::Relaxed);
                                return Ok(());
                            }
                            rearm_ids(vec![id], &mut active_waiters);
                        }
                        HandleOutcome::Approved { .. } => {
                            if self.config.once {
                                stop.store(true, Ordering::Relaxed);
                                return Ok(());
                            }
                            std::thread::sleep(Duration::from_millis(500));
                            rearm_ids(vec![id], &mut active_waiters);
                        }
                        HandleOutcome::Skipped => {
                            std::thread::sleep(Duration::from_millis(500));
                            rearm_ids(vec![id], &mut active_waiters);
                        }
                        HandleOutcome::Failed(err) => {
                            if self.config.once {
                                stop.store(true, Ordering::Relaxed);
                                return Err(err);
                            }
                            std::thread::sleep(Duration::from_secs(1));
                            rearm_ids(vec![id], &mut active_waiters);
                        }
                    }
                }
                Ok(LoopEvent::PreviewWaitErr(id, err)) => {
                    active_waiters.remove(&id);
                    self.emit_error(&id, "wait", &err, 0);
                    if self.config.once {
                        stop.store(true, Ordering::Relaxed);
                        return Err(err);
                    }
                    if !err.contains("was removed") && !err.contains("no preview") {
                        std::thread::sleep(Duration::from_secs(1));
                        rearm_ids(vec![id], &mut active_waiters);
                    }
                }
                Ok(LoopEvent::LiveEdit(_path, req)) => {
                    let dir = live_edits_dir
                        .as_deref()
                        .unwrap_or_else(|| Path::new("."));
                    match self.handle_live_edit_request(dir, &req) {
                        LiveEditOutcome::PrototypeCreated { preview_id, .. } => {
                            if self.config.once {
                                stop.store(true, Ordering::Relaxed);
                                return Ok(());
                            }
                            if self.config.watch_all {
                                rearm_ids(vec![preview_id], &mut active_waiters);
                            }
                        }
                        LiveEditOutcome::LiveEditQueued { .. } => {
                            if self.config.once {
                                stop.store(true, Ordering::Relaxed);
                                return Ok(());
                            }
                        }
                        LiveEditOutcome::Failed(err) => {
                            if self.config.once {
                                stop.store(true, Ordering::Relaxed);
                                return Err(err);
                            }
                        }
                    }
                }
                Ok(LoopEvent::DesignItem(item)) => match self.handle_design_item(&item) {
                    DesignHandleOutcome::Pushed { .. }
                    | DesignHandleOutcome::FinalSubmitted { .. } => {
                        if self.config.once {
                            stop.store(true, Ordering::Relaxed);
                            return Ok(());
                        }
                    }
                    DesignHandleOutcome::Skipped => {}
                    DesignHandleOutcome::Failed(err) => {
                        if self.config.once {
                            stop.store(true, Ordering::Relaxed);
                            return Err(err);
                        }
                    }
                },
                Ok(LoopEvent::DesignWaitWarn(err)) => {
                    let ev = json::obj(vec![
                        ("event", json::s("design_wait_warning")),
                        ("backend", json::s(self.config.backend.id())),
                        ("message", json::s(&err)),
                    ]);
                    self.reporter
                        .emit(&ev, &format!("coop-designs wait warning (backing off): {err}"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }

    /// Handle one Co-op Design event (`DE-<n>` edit job or `DF-<n>` final submission).
    pub fn handle_design_item(&mut self, item: &DesignWaitItem) -> DesignHandleOutcome {
        match item {
            DesignWaitItem::Edit(job) => self.handle_design_edit(job),
            DesignWaitItem::Final(fin) => self.handle_design_final(fin),
        }
    }

    fn handle_design_final(&mut self, fin: &DesignFinalInfo) -> DesignHandleOutcome {
        if !self.processed_design_ids.insert(fin.submit_id.clone()) {
            return DesignHandleOutcome::Skipped;
        }
        let opt_val = |o: &Option<String>| o.as_deref().map_or(Value::Null, json::s);
        let ev = json::obj(vec![
            ("event", json::s("design_final_submitted")),
            ("final_id", json::s(&fin.submit_id)),
            ("design_id", json::s(&fin.design_id)),
            ("town_id", json::s(&fin.town_id)),
            ("rev_id", json::s(&fin.rev_id)),
            ("rev_num", Value::Int(fin.rev_num as i64)),
            ("branch", json::s(&fin.branch)),
            ("title", json::s(&fin.title)),
            ("source_path", opt_val(&fin.source_file)),
            ("image_png", opt_val(&fin.image_png)),
            ("note", json::s(&fin.note)),
            ("owner_seat", json::s(&fin.owner_seat)),
            ("local_seat", json::s(&fin.local_seat)),
            ("linked_preview_id", opt_val(&fin.linked_preview_id)),
            ("at_ms", Value::Int(fin.at_ms as i64)),
        ]);
        self.reporter.emit(
            &ev,
            &format!(
                "design final {} submitted for {} v{} ({}) by owner {}",
                fin.submit_id, fin.design_id, fin.rev_num, fin.branch, fin.owner_seat
            ),
        );
        DesignHandleOutcome::FinalSubmitted {
            submit_id: fin.submit_id.clone(),
        }
    }

    fn handle_design_edit(&mut self, job: &DesignJobInfo) -> DesignHandleOutcome {
        if !self.processed_design_ids.insert(job.job_id.clone()) {
            return DesignHandleOutcome::Skipped;
        }
        let Some(design_bridge) = self.design_bridge.clone() else {
            let err = "DesignBridge is not configured".to_string();
            self.emit_design_error(&job.job_id, &job.design_id, "bridge", &err, 0);
            return DesignHandleOutcome::Failed(err);
        };

        let t0 = Instant::now();
        let snap = job.to_prompt_snapshot();
        let base_rev = job.base_rev_num.max(1);
        let feedback_summary = summarize_feedback(&snap);
        let image_png = load_verdict_image(job.image_png.as_deref());

        let fb_event = json::obj(vec![
            ("event", json::s("feedback_received")),
            ("req_id", json::s(&job.job_id)),
            ("design_id", json::s(&job.design_id)),
            ("town_id", json::s(&job.town_id)),
            ("backend", json::s(self.config.backend.id())),
            ("verdict_rev", Value::Int(base_rev as i64)),
            ("branch", json::s(&job.target_branch)),
            ("annotations", Value::Int(job.annotations.len() as i64)),
            ("has_image", Value::Bool(image_png.is_some())),
            ("feedback", json::s(&feedback_summary)),
        ]);
        self.reporter.emit(
            &fb_event,
            &format!(
                "design {} ({} v{} {}, pins={}, img={}): {feedback_summary}",
                job.job_id,
                job.design_id,
                base_rev,
                job.target_branch,
                job.annotations.len(),
                image_png.is_some()
            ),
        );

        let _ = design_bridge.progress(
            &job.job_id,
            &ProgressUpdate {
                note: Some(format!(
                    "Analyzing feedback ({})...",
                    self.config.backend.label()
                )),
                step: Some("thinking".to_string()),
                ..ProgressUpdate::default()
            },
        );

        let base_source = match load_design_base_source(job) {
            Ok(src) => src,
            Err(err) => {
                self.fail_design_job(&design_bridge, job, "fetch_source", &err, t0);
                return DesignHandleOutcome::Failed(err);
            }
        };

        let session_key = format!("design:{}:{}", job.design_id, job.target_branch);
        let design_key = (job.design_id.clone(), job.target_branch.clone());
        let incremental = self.session.is_some()
            && self.active_preview_id.as_deref() == Some(session_key.as_str())
            && self.last_design_pushed_rev.get(&design_key) == Some(&base_rev);

        let has_image = image_png.is_some();
        let prompt_text = if incremental {
            build_followup_iteration_prompt(&snap, base_rev, has_image)
        } else {
            build_iteration_prompt(&snap, base_rev, &base_source, has_image)
        };
        let fallback_full_prompt = incremental.then(|| {
            build_iteration_prompt(&snap, base_rev, &base_source, has_image)
        });
        let retry_image = fallback_full_prompt
            .as_ref()
            .and_then(|_| image_png.clone());

        if let Err(err) = self.ensure_session_ready_for_key(&session_key, incremental) {
            self.fail_design_job(&design_bridge, job, "worker_start", &err, t0);
            return DesignHandleOutcome::Failed(err);
        }

        let target = ProgressTarget::Design(&job.job_id);
        let prompt = DesignPrompt {
            text: prompt_text,
            image_png,
        };
        let first_attempt = match self.stream_single_turn(target, prompt, t0) {
            Ok(attempt) => attempt,
            Err(err) => {
                self.fail_design_job(&design_bridge, job, "stream", &err, t0);
                return DesignHandleOutcome::Failed(err);
            }
        };
        let mut ttft_ms = first_attempt.ttft_ms;
        let mut usage = first_attempt.usage;
        let mut hunk_count = first_attempt.hunk_count;

        let applying_note = if hunk_count > 0 {
            format!("Applying {hunk_count} surgical edit(s)...")
        } else {
            "Applying Splash update...".to_string()
        };
        let _ = design_bridge.progress(
            &job.job_id,
            &ProgressUpdate {
                note: Some(applying_note),
                step: Some("applying".to_string()),
                ..ProgressUpdate::default()
            },
        );

        let extracted = match extract_and_validate_splash_with_mode(
            &first_attempt.reply_text,
            &base_source,
            false,
        ) {
            Ok(extracted) => extracted,
            Err(first_err) => {
                let retryable_patch = is_retryable_search_patch_error(&first_err);
                if retryable_patch || fallback_full_prompt.is_some() {
                    let ambiguous = is_ambiguous_search_error(&first_err);
                    let sent_full_on_retry = !ambiguous && fallback_full_prompt.is_some();
                    let retry_ev = json::obj(vec![
                        ("event", json::s("retry")),
                        ("req_id", json::s(&job.job_id)),
                        ("design_id", json::s(&job.design_id)),
                        ("backend", json::s(self.config.backend.id())),
                        ("reason", json::s(&first_err)),
                    ]);
                    self.reporter.emit(
                        &retry_ev,
                        &format!(
                            "design {} surgical patch failed ({first_err}); retrying with disambiguated <<<SEARCH hunk",
                            job.job_id
                        ),
                    );
                    let retry_progress_note = if sent_full_on_retry {
                        "Refreshing full context and retrying..."
                    } else {
                        "Disambiguating surgical patch..."
                    };
                    let _ = design_bridge.progress(
                        &job.job_id,
                        &ProgressUpdate {
                            note: Some(retry_progress_note.to_string()),
                            step: Some("thinking".to_string()),
                            ..ProgressUpdate::default()
                        },
                    );
                    let retry_prompt = DesignPrompt {
                        text: build_search_retry_prompt(
                            base_rev,
                            &first_err,
                            fallback_full_prompt.as_deref(),
                        ),
                        image_png: if sent_full_on_retry { retry_image } else { None },
                    };
                    let retry_attempt = match self.stream_single_turn(target, retry_prompt, t0) {
                        Ok(attempt) => attempt,
                        Err(err) => {
                            self.fail_design_job(&design_bridge, job, "stream", &err, t0);
                            return DesignHandleOutcome::Failed(err);
                        }
                    };
                    if ttft_ms.is_none() {
                        ttft_ms = retry_attempt.ttft_ms;
                    }
                    usage = (
                        usage.0.saturating_add(retry_attempt.usage.0),
                        usage.1.saturating_add(retry_attempt.usage.1),
                        usage.2.saturating_add(retry_attempt.usage.2),
                    );
                    hunk_count = retry_attempt.hunk_count;
                    let retry_applying_note = if hunk_count > 0 {
                        format!("Applying {hunk_count} surgical edit(s)...")
                    } else {
                        "Applying Splash update...".to_string()
                    };
                    let _ = design_bridge.progress(
                        &job.job_id,
                        &ProgressUpdate {
                            note: Some(retry_applying_note),
                            step: Some("applying".to_string()),
                            ..ProgressUpdate::default()
                        },
                    );
                    match extract_and_validate_splash_with_mode(
                        &retry_attempt.reply_text,
                        &base_source,
                        false,
                    ) {
                        Ok(extracted) => extracted,
                        Err(second_err) => {
                            if let Ok(ex) = extract_and_validate_splash_with_mode(
                                &retry_attempt.reply_text,
                                &base_source,
                                true,
                            ) {
                                ex
                            } else if retryable_patch
                                && is_retryable_search_patch_error(&second_err)
                            {
                                let fb_ev = json::obj(vec![
                                    ("event", json::s("retry")),
                                    ("req_id", json::s(&job.job_id)),
                                    ("design_id", json::s(&job.design_id)),
                                    ("backend", json::s(self.config.backend.id())),
                                    ("reason", json::s(&second_err)),
                                ]);
                                self.reporter.emit(
                                    &fb_ev,
                                    &format!(
                                        "design {} surgical patch failed twice ({second_err}); falling back to full Splash block",
                                        job.job_id
                                    ),
                                );
                                let _ = design_bridge.progress(
                                    &job.job_id,
                                    &ProgressUpdate {
                                        note: Some(
                                            "Surgical patch failed twice; requesting full Splash..."
                                                .to_string(),
                                        ),
                                        step: Some("thinking".to_string()),
                                        ..ProgressUpdate::default()
                                    },
                                );
                                let need_base =
                                    fallback_full_prompt.is_some() && !sent_full_on_retry;
                                let fallback_prompt = DesignPrompt {
                                    text: build_full_file_fallback_prompt(
                                        base_rev,
                                        &second_err,
                                        &base_source,
                                        need_base,
                                    ),
                                    image_png: None,
                                };
                                let fallback_attempt =
                                    match self.stream_single_turn(target, fallback_prompt, t0) {
                                        Ok(attempt) => attempt,
                                        Err(err) => {
                                            self.fail_design_job(
                                                &design_bridge,
                                                job,
                                                "stream",
                                                &err,
                                                t0,
                                            );
                                            return DesignHandleOutcome::Failed(err);
                                        }
                                    };
                                if ttft_ms.is_none() {
                                    ttft_ms = fallback_attempt.ttft_ms;
                                }
                                usage = (
                                    usage.0.saturating_add(fallback_attempt.usage.0),
                                    usage.1.saturating_add(fallback_attempt.usage.1),
                                    usage.2.saturating_add(fallback_attempt.usage.2),
                                );
                                let _ = design_bridge.progress(
                                    &job.job_id,
                                    &ProgressUpdate {
                                        note: Some("Applying Splash update...".to_string()),
                                        step: Some("applying".to_string()),
                                        ..ProgressUpdate::default()
                                    },
                                );
                                match extract_and_validate_splash(
                                    &fallback_attempt.reply_text,
                                    &base_source,
                                ) {
                                    Ok(extracted) => extracted,
                                    Err(fallback_err) => {
                                        self.fail_design_job(
                                            &design_bridge,
                                            job,
                                            "extract_validate",
                                            &fallback_err,
                                            t0,
                                        );
                                        return DesignHandleOutcome::Failed(fallback_err);
                                    }
                                }
                            } else {
                                self.fail_design_job(
                                    &design_bridge,
                                    job,
                                    "extract_validate",
                                    &second_err,
                                    t0,
                                );
                                return DesignHandleOutcome::Failed(second_err);
                            }
                        }
                    }
                } else {
                    self.fail_design_job(
                        &design_bridge,
                        job,
                        "extract_validate",
                        &first_err,
                        t0,
                    );
                    return DesignHandleOutcome::Failed(first_err);
                }
            }
        };

        let sanitized = match sanitize_or_validate_splash(&extracted.source, job.size) {
            Ok(s) => s,
            Err(err) => {
                self.fail_design_job(&design_bridge, job, "sanitize_validate", &err, t0);
                return DesignHandleOutcome::Failed(err);
            }
        };
        if !sanitized.fixes.is_empty() {
            let summary = sanitized.fixes.join("; ");
            eprintln!(
                "[design-listener] sanitized design {} ({}) before design push: {summary}",
                job.job_id, job.design_id
            );
            let ev = json::obj(vec![
                ("event", json::s("splash_sanitized")),
                ("req_id", json::s(&job.job_id)),
                ("design_id", json::s(&job.design_id)),
                ("stage", json::s("design_push")),
                (
                    "fixes",
                    Value::Arr(sanitized.fixes.iter().map(|f| json::s(f)).collect()),
                ),
            ]);
            self.reporter.emit(
                &ev,
                &format!(
                    "sanitized design {} ({}) before design push: {summary}",
                    job.job_id, job.design_id
                ),
            );
        }

        let label = extracted
            .summary
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| truncate_chars(&feedback_summary, 48));
        let label = if label.is_empty() {
            format!("Updated via {}", self.config.backend.label())
        } else {
            label
        };

        let push_req = DesignPushRequest {
            job_id: job.job_id.clone(),
            source: sanitized.source,
            label: label.clone(),
            engine: self.config.backend.label().to_string(),
            size: job.size,
        };
        let push_id = match design_bridge.push(&push_req) {
            Ok(pid) => pid,
            Err(err) => {
                self.fail_design_job(&design_bridge, job, "design_push", &err, t0);
                return DesignHandleOutcome::Failed(err);
            }
        };

        // Remember the next expected base_rev_num so Turn 2+ on this same
        // (design_id, branch) skips re-sending the full base Splash source!
        self.active_preview_id = Some(session_key);
        self.last_design_pushed_rev.insert(design_key, base_rev + 1);

        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let summary_text = extracted
            .plan
            .as_deref()
            .or(extracted.summary.as_deref())
            .unwrap_or(&label);
        let ev = json::obj(vec![
            ("event", json::s("design_pushed")),
            ("req_id", json::s(&job.job_id)),
            ("push_id", json::s(&push_id)),
            ("design_id", json::s(&job.design_id)),
            ("town_id", json::s(&job.town_id)),
            ("branch", json::s(&job.target_branch)),
            ("base_rev_num", Value::Int(base_rev as i64)),
            ("label", json::s(&label)),
            ("backend", json::s(self.config.backend.id())),
            ("engine", json::s(self.config.backend.label())),
            ("elapsed_ms", Value::Int(elapsed_ms as i64)),
            (
                "ttft_ms",
                ttft_ms.map_or(Value::Null, |ms| Value::Int(ms as i64)),
            ),
            ("input_tokens", Value::Int(usage.0 as i64)),
            ("output_tokens", Value::Int(usage.1 as i64)),
            ("cached_tokens", Value::Int(usage.2 as i64)),
            ("summary", json::s(summary_text)),
        ]);
        self.reporter.emit(
            &ev,
            &format!(
                "design {} -> {} ({} {}) in {elapsed_ms} ms (ttft={} ms, {}): {summary_text}",
                job.job_id,
                push_id,
                job.design_id,
                job.target_branch,
                ttft_ms.map_or_else(|| "-".to_string(), |ms| ms.to_string()),
                self.config.backend.label()
            ),
        );

        DesignHandleOutcome::Pushed {
            job_id: job.job_id.clone(),
            push_id,
        }
    }

    fn fail_design_job(
        &mut self,
        design_bridge: &Arc<dyn DesignBridge>,
        job: &DesignJobInfo,
        stage: &str,
        err: &str,
        t0: Instant,
    ) {
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let _ = design_bridge.fail(&job.job_id, err);
        self.emit_design_error(&job.job_id, &job.design_id, stage, err, elapsed_ms);
    }

    fn emit_design_error(
        &mut self,
        req_id: &str,
        design_id: &str,
        stage: &str,
        err: &str,
        elapsed_ms: u64,
    ) {
        let ev = json::obj(vec![
            ("event", json::s("error")),
            ("req_id", json::s(req_id)),
            ("design_id", json::s(design_id)),
            ("backend", json::s(self.config.backend.id())),
            ("stage", json::s(stage)),
            ("message", json::s(err)),
            ("elapsed_ms", Value::Int(elapsed_ms as i64)),
        ]);
        self.reporter.emit(
            &ev,
            &format!("design {req_id} error [{stage}] ({elapsed_ms} ms): {err}"),
        );
    }

    fn ensure_session_ready_for_key(
        &mut self,
        session_key: &str,
        continuing_tip: bool,
    ) -> Result<(), String> {
        if self.session.is_none() {
            let worker = (self.make_session)(self.config.backend)?;
            self.session = Some(worker);
            self.session_ready = false;
            self.active_preview_id = Some(session_key.to_string());
            self.wait_for_ready()?;
            return Ok(());
        }
        if !self.session_ready {
            self.wait_for_ready()?;
        }
        if self.active_preview_id.is_none() {
            self.active_preview_id = Some(session_key.to_string());
            return Ok(());
        }
        if !continuing_tip {
            if let Some(session) = self.session.as_ref() {
                session.reset_session();
            }
            self.session_ready = false;
            self.active_preview_id = Some(session_key.to_string());
            self.wait_for_ready()?;
        }
        Ok(())
    }

    /// Handle one newly arrived `Shift+F10` live-edit package.
    ///
    /// - `mode == "prototype"`: drives the warm [`DesignSession`] to design a
    ///   standalone Splash prototype, streams atomic status updates into
    ///   `<live_edits_dir>/<id>.status.json`, publishes via `devhub preview add`,
    ///   and emits `"prototype_created"`.
    /// - `mode == "live_edit"` (default): never edits repo files or touches
    ///   `<id>.status.json`; emits `"live_edit_queued"` for main's coding agents.
    pub fn handle_live_edit_request(
        &mut self,
        live_edits_dir: &Path,
        req: &LiveEditRequest,
    ) -> LiveEditOutcome {
        if !req.is_prototype() {
            let anns = Value::Arr(
                req.annotations
                    .iter()
                    .map(|a| {
                        json::obj(vec![
                            ("num", Value::Int(a.num as i64)),
                            ("x", Value::F64(a.x)),
                            ("y", Value::F64(a.y)),
                            ("w", Value::F64(a.w)),
                            ("h", Value::F64(a.h)),
                            ("widget_path", json::s(&a.widget_path)),
                            ("widget_text", json::s(&a.widget_text)),
                            ("comment", json::s(&a.comment)),
                        ])
                    })
                    .collect(),
            );
            let ev = json::obj(vec![
                ("event", json::s("live_edit_queued")),
                ("id", json::s(&req.id)),
                ("app", json::s(&req.app)),
                ("window_title", json::s(&req.window_title)),
                ("source", json::s(&req.source)),
                ("mode", json::s(&req.mode)),
                ("note", json::s(&req.note)),
                ("annotations", anns),
                ("image_png", json::s(&req.image_png)),
                ("at_ms", Value::Int(req.at_ms as i64)),
            ]);
            self.reporter.emit(
                &ev,
                &format!(
                    "live_edit {} queued from {} (pins={}): {}",
                    req.id,
                    if req.app.is_empty() { "app" } else { req.app.as_str() },
                    req.annotations.len(),
                    truncate_chars(&req.note, 80)
                ),
            );
            return LiveEditOutcome::LiveEditQueued { id: req.id.clone() };
        }

        let t0 = Instant::now();
        let started_ms = unix_now_ms();
        let _ = write_live_edit_status(
            live_edits_dir,
            &req.id,
            "working",
            "prototype",
            &format!("Designing prototype ({})...", self.config.backend.label()),
            started_ms,
            started_ms,
        );

        let image_png = load_verdict_image(Some(req.image_png.as_str()));
        let size = default_prototype_size(image_png.as_deref());
        let app_context = repo_root_for_live_edits(live_edits_dir)
            .and_then(|root| gather_app_splash_context(&root, &req.app, &req.annotations));
        let prompt = DesignPrompt {
            text: build_new_prototype_prompt_with_app_context(
                req,
                image_png.is_some(),
                Some(size),
                app_context.as_deref(),
            ),
            image_png,
        };

        if let Err(err) = self.ensure_fresh_session_for_prototype() {
            self.fail_live_edit_prototype(live_edits_dir, &req.id, "worker_start", &err, started_ms, t0);
            return LiveEditOutcome::Failed(err);
        }

        let stream_res = match self.stream_prototype_turn(live_edits_dir, &req.id, started_ms, prompt, t0) {
            Ok(res) => res,
            Err(err) => {
                self.fail_live_edit_prototype(live_edits_dir, &req.id, "stream", &err, started_ms, t0);
                return LiveEditOutcome::Failed(err);
            }
        };

        let _ = write_live_edit_status(
            live_edits_dir,
            &req.id,
            "working",
            "prototype",
            "Publishing to Town...",
            started_ms,
            unix_now_ms(),
        );

        let extracted = match extract_and_validate_prototype(&stream_res.reply_text) {
            Ok(ex) => ex,
            Err(err) => {
                self.fail_live_edit_prototype(
                    live_edits_dir,
                    &req.id,
                    "extract_validate",
                    &err,
                    started_ms,
                    t0,
                );
                return LiveEditOutcome::Failed(err);
            }
        };

        let sanitized = match sanitize_or_validate_splash(&extracted.source, Some(size)) {
            Ok(s) => s,
            Err(err) => {
                self.fail_live_edit_prototype(
                    live_edits_dir,
                    &req.id,
                    "sanitize_validate",
                    &err,
                    started_ms,
                    t0,
                );
                return LiveEditOutcome::Failed(err);
            }
        };
        if !sanitized.fixes.is_empty() {
            let summary = sanitized.fixes.join("; ");
            eprintln!(
                "[design-listener] sanitized prototype {} before preview add: {summary}",
                req.id
            );
            let ev = json::obj(vec![
                ("event", json::s("splash_sanitized")),
                ("live_edit_id", json::s(&req.id)),
                ("stage", json::s("preview_add")),
                (
                    "fixes",
                    Value::Arr(sanitized.fixes.iter().map(|f| json::s(f)).collect()),
                ),
            ]);
            self.reporter.emit(
                &ev,
                &format!(
                    "sanitized prototype {} before preview add: {summary}",
                    req.id
                ),
            );
        }

        let title = extracted
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| {
                let fallback = truncate_chars(&req.note, 48);
                if fallback.is_empty() {
                    format!("{} Prototype", if req.app.is_empty() { "UI" } else { req.app.as_str() })
                } else {
                    fallback
                }
            });
        let question = extracted
            .question
            .clone()
            .filter(|q| !q.trim().is_empty())
            .unwrap_or_else(|| "Do you approve of this prototype?".to_string());

        let add_req = AddRequest {
            from: self.config.backend.id().to_string(),
            title: title.clone(),
            question: question.clone(),
            size: Some(size),
            source: sanitized.source,
        };
        let preview_id = match self.bridge.add(&add_req) {
            Ok(id) => id,
            Err(err) => {
                self.fail_live_edit_prototype(
                    live_edits_dir,
                    &req.id,
                    "preview_add",
                    &err,
                    started_ms,
                    t0,
                );
                return LiveEditOutcome::Failed(err);
            }
        };

        // Bind the warm session to the newly created preview v1 so immediate
        // follow-up feedback in Town uses incremental Turn-2+ prompting!
        self.active_preview_id = Some(preview_id.clone());
        self.last_published_rev.insert(preview_id.clone(), 1);

        let done_note = format!("Prototype {preview_id} ready in Town");
        let _ = write_live_edit_status(
            live_edits_dir,
            &req.id,
            "done",
            "prototype",
            &done_note,
            started_ms,
            unix_now_ms(),
        );

        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let summary_text = extracted.plan.as_deref().unwrap_or(&title);
        let ev = json::obj(vec![
            ("event", json::s("prototype_created")),
            ("live_edit_id", json::s(&req.id)),
            ("preview_id", json::s(&preview_id)),
            ("backend", json::s(self.config.backend.id())),
            ("app", json::s(&req.app)),
            ("title", json::s(&title)),
            ("question", json::s(&question)),
            ("elapsed_ms", Value::Int(elapsed_ms as i64)),
            (
                "ttft_ms",
                stream_res
                    .ttft_ms
                    .map_or(Value::Null, |ms| Value::Int(ms as i64)),
            ),
            ("input_tokens", Value::Int(stream_res.usage.0 as i64)),
            ("output_tokens", Value::Int(stream_res.usage.1 as i64)),
            ("cached_tokens", Value::Int(stream_res.usage.2 as i64)),
            ("summary", json::s(summary_text)),
        ]);
        self.reporter.emit(
            &ev,
            &format!(
                "prototype {} -> {} ({:?}) in {elapsed_ms} ms (ttft={} ms, {})",
                req.id,
                preview_id,
                title,
                stream_res
                    .ttft_ms
                    .map_or_else(|| "-".to_string(), |ms| ms.to_string()),
                self.config.backend.label()
            ),
        );

        LiveEditOutcome::PrototypeCreated { preview_id, title }
    }

    fn ensure_fresh_session_for_prototype(&mut self) -> Result<(), String> {
        if self.session.is_none() {
            let worker = (self.make_session)(self.config.backend)?;
            self.session = Some(worker);
            self.session_ready = false;
            self.active_preview_id = None;
            self.wait_for_ready()?;
            return Ok(());
        }
        if !self.session_ready {
            self.wait_for_ready()?;
        }
        if self.active_preview_id.is_some() {
            if let Some(session) = self.session.as_ref() {
                session.reset_session();
            }
            self.session_ready = false;
            self.active_preview_id = None;
            self.wait_for_ready()?;
        }
        Ok(())
    }

    fn stream_prototype_turn(
        &mut self,
        live_edits_dir: &Path,
        live_edit_id: &str,
        started_ms: u64,
        prompt: DesignPrompt,
        t0: Instant,
    ) -> Result<StreamTurnResult, String> {
        self.turn_seq += 1;
        let turn = self.turn_seq;
        {
            let session = self.session.as_ref().expect("ensured ready above");
            session.send_prompt(turn, prompt);
        }

        let mut milestones = StreamMilestoneParser::new();
        let mut ttft_ms: Option<u64> = None;
        let mut usage = (0u64, 0u64, 0u64);
        let mut last_status_write = Instant::now();
        let mut pending_note: Option<String> = None;
        let mut entered_code = false;
        let mut raw_acc = String::new();
        let deadline = Instant::now() + self.config.turn_timeout;

        let reply_text = loop {
            let now = Instant::now();
            if now >= deadline {
                if let Some(session) = self.session.as_ref() {
                    session.cancel();
                }
                return Err(format!(
                    "{} timed out after {}s",
                    self.config.backend.label(),
                    self.config.turn_timeout.as_secs()
                ));
            }

            let next = self.session.as_ref().and_then(|s| s.try_recv());
            match next {
                Some((ev_turn, DesignEvent::ThoughtDelta(_))) if ev_turn == turn => {
                    if ttft_ms.is_none() {
                        ttft_ms = Some(t0.elapsed().as_millis() as u64);
                    }
                }
                Some((ev_turn, DesignEvent::TextDelta(delta))) if ev_turn == turn => {
                    if ttft_ms.is_none() {
                        ttft_ms = Some(t0.elapsed().as_millis() as u64);
                    }
                    raw_acc.push_str(&delta);
                    for m in milestones.push_delta(&delta) {
                        if m.step == "planning" {
                            pending_note = Some(m.note);
                        }
                    }
                    if !entered_code && raw_acc.contains("```") {
                        entered_code = true;
                        let note = match milestones.plan() {
                            Some(plan) => {
                                format!("{} · Generating prototype...", truncate_chars(plan, 64))
                            }
                            None => "Generating prototype...".to_string(),
                        };
                        pending_note = Some(note);
                    }
                    if pending_note.is_some()
                        && now.saturating_duration_since(last_status_write) >= STATUS_JSON_THROTTLE
                    {
                        if let Some(note) = pending_note.take() {
                            let _ = write_live_edit_status(
                                live_edits_dir,
                                live_edit_id,
                                "working",
                                "prototype",
                                &note,
                                started_ms,
                                unix_now_ms(),
                            );
                            last_status_write = now;
                        }
                    }
                }
                Some((
                    ev_turn,
                    DesignEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                    },
                )) if ev_turn == turn || ev_turn == 0 => {
                    usage = (input_tokens, output_tokens, cached_tokens);
                }
                Some((ev_turn, DesignEvent::TurnDone { text, .. })) if ev_turn == turn => {
                    if let Some(note) = pending_note.take() {
                        let _ = write_live_edit_status(
                            live_edits_dir,
                            live_edit_id,
                            "working",
                            "prototype",
                            &note,
                            started_ms,
                            unix_now_ms(),
                        );
                    }
                    break text;
                }
                Some((ev_turn, DesignEvent::Cancelled)) if ev_turn == turn => {
                    return Err("prototype turn cancelled".to_string());
                }
                Some((ev_turn, DesignEvent::Error(err))) if ev_turn == turn || ev_turn == 0 => {
                    self.session = None;
                    self.session_ready = false;
                    return Err(err);
                }
                Some(_) => {}
                None => {
                    if pending_note.is_some()
                        && now.saturating_duration_since(last_status_write) >= STATUS_JSON_THROTTLE
                    {
                        if let Some(note) = pending_note.take() {
                            let _ = write_live_edit_status(
                                live_edits_dir,
                                live_edit_id,
                                "working",
                                "prototype",
                                &note,
                                started_ms,
                                unix_now_ms(),
                            );
                            last_status_write = now;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };

        Ok(StreamTurnResult {
            reply_text,
            ttft_ms,
            usage,
            hunk_count: 0,
        })
    }

    fn fail_live_edit_prototype(
        &mut self,
        live_edits_dir: &Path,
        live_edit_id: &str,
        stage: &str,
        err: &str,
        started_ms: u64,
        t0: Instant,
    ) {
        let _ = write_live_edit_status(
            live_edits_dir,
            live_edit_id,
            "error",
            "prototype",
            &format!("Failed: {}", truncate_chars(err, 96)),
            started_ms,
            unix_now_ms(),
        );
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let ev = json::obj(vec![
            ("event", json::s("error")),
            ("live_edit_id", json::s(live_edit_id)),
            ("preview_id", json::s("")),
            ("backend", json::s(self.config.backend.id())),
            ("stage", json::s(stage)),
            ("message", json::s(err)),
            ("elapsed_ms", Value::Int(elapsed_ms as i64)),
        ]);
        self.reporter.emit(
            &ev,
            &format!("prototype {live_edit_id} error [{stage}] ({elapsed_ms} ms): {err}"),
        );
    }

    /// Process a single [`PreviewSnapshot`] returned by `wait` or `show`.
    pub fn handle_snapshot(&mut self, snap: &PreviewSnapshot) -> HandleOutcome {
        if snap.status == "approved" {
            let rev = snap.effective_verdict_rev();
            if self.approved_reported.get(&snap.id) != Some(&rev) {
                self.approved_reported.insert(snap.id.clone(), rev);
                self.compile_heals.remove(&snap.id);
                let ev = json::obj(vec![
                    ("event", json::s("approved")),
                    ("preview_id", json::s(&snap.id)),
                    ("rev", Value::Int(rev as i64)),
                ]);
                self.reporter
                    .emit(&ev, &format!("{} v{rev} approved by user", snap.id));
            }
            return HandleOutcome::Approved { rev };
        }

        if snap.is_feedback_actionable() {
            let key = ProcessedVerdict {
                verdict_rev: snap.effective_verdict_rev(),
                verdict_ms: snap.verdict_ms,
                status: snap.status.clone(),
            };
            if self.processed_verdicts.get(&snap.id) == Some(&key) {
                return HandleOutcome::Skipped;
            }
            self.processed_verdicts.insert(snap.id.clone(), key);
            self.compile_heals.remove(&snap.id);
            return self.process_feedback_turn(snap);
        }

        if snap.is_compile_error_actionable() {
            let attempts = self
                .compile_heals
                .get(&snap.id)
                .filter(|(rev, _)| *rev == snap.rev)
                .map(|(_, count)| *count)
                .unwrap_or(0);
            if attempts >= MAX_COMPILE_HEAL_ATTEMPTS {
                return HandleOutcome::Skipped;
            }
            self.compile_heals
                .insert(snap.id.clone(), (snap.rev, attempts + 1));
            return self.process_compile_heal_turn(snap);
        }

        HandleOutcome::Skipped
    }

    fn process_feedback_turn(&mut self, snap: &PreviewSnapshot) -> HandleOutcome {
        let t0 = Instant::now();
        let (parent_rev, branch) = choose_branch_and_parent(snap);
        let feedback_summary = summarize_feedback(snap);
        let image_png = load_verdict_image(snap.verdict_image.as_deref());

        let fb_event = json::obj(vec![
            ("event", json::s("feedback_received")),
            ("preview_id", json::s(&snap.id)),
            ("backend", json::s(self.config.backend.id())),
            ("verdict_rev", Value::Int(parent_rev as i64)),
            ("latest_rev", Value::Int(snap.rev as i64)),
            ("branch", json::s(&branch)),
            ("status", json::s(&snap.status)),
            ("annotations", Value::Int(snap.annotations.len() as i64)),
            ("has_image", Value::Bool(image_png.is_some())),
            ("feedback", json::s(&feedback_summary)),
        ]);
        self.reporter.emit(
            &fb_event,
            &format!(
                "{} v{} {} (branch={branch}, pins={}, img={}): {feedback_summary}",
                snap.id,
                parent_rev,
                snap.status,
                snap.annotations.len(),
                image_png.is_some()
            ),
        );

        let base_source = match self.fetch_base_source(&snap.id, parent_rev, &snap.source) {
            Ok(src) => src,
            Err(err) => {
                self.report_failure(&snap.id, "fetch_source", &err, t0);
                return HandleOutcome::Failed(err);
            }
        };

        let incremental = self.is_continuing_tip(&snap.id, parent_rev);
        let has_image = image_png.is_some();
        let prompt_text = if incremental {
            build_followup_iteration_prompt(snap, parent_rev, has_image)
        } else {
            build_iteration_prompt(snap, parent_rev, &base_source, has_image)
        };
        let fallback_full_prompt = incremental.then(|| {
            build_iteration_prompt(snap, parent_rev, &base_source, has_image)
        });
        let prompt = DesignPrompt {
            text: prompt_text,
            image_png,
        };
        self.execute_turn(
            &snap.id,
            parent_rev,
            &branch,
            snap.size,
            &base_source,
            &feedback_summary,
            prompt,
            fallback_full_prompt,
            t0,
        )
    }

    fn process_compile_heal_turn(&mut self, snap: &PreviewSnapshot) -> HandleOutcome {
        let t0 = Instant::now();
        let parent_rev = snap.rev;
        let branch = snap
            .revision(parent_rev)
            .map(|r| r.branch.clone())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| "main".to_string());
        let err_preview = snap
            .compile_errors
            .first()
            .cloned()
            .unwrap_or_else(|| "compile error".to_string());
        let fb_event = json::obj(vec![
            ("event", json::s("feedback_received")),
            ("preview_id", json::s(&snap.id)),
            ("backend", json::s(self.config.backend.id())),
            ("verdict_rev", Value::Int(parent_rev as i64)),
            ("latest_rev", Value::Int(snap.rev as i64)),
            ("branch", json::s(&branch)),
            ("status", json::s("compile_error")),
            ("annotations", Value::Int(0)),
            ("has_image", Value::Bool(false)),
            ("feedback", json::s(&err_preview)),
        ]);
        self.reporter.emit(
            &fb_event,
            &format!("{} v{parent_rev} compile error self-heal: {err_preview}", snap.id),
        );

        let base_source = match self.fetch_base_source(&snap.id, parent_rev, &snap.source) {
            Ok(src) => src,
            Err(err) => {
                self.report_failure(&snap.id, "fetch_source", &err, t0);
                return HandleOutcome::Failed(err);
            }
        };
        let prompt = DesignPrompt {
            text: build_compile_heal_prompt(snap, &base_source),
            image_png: None,
        };
        self.execute_turn(
            &snap.id,
            parent_rev,
            &branch,
            snap.size,
            &base_source,
            &format!("Fix compile error: {err_preview}"),
            prompt,
            None,
            t0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_turn(
        &mut self,
        preview_id: &str,
        parent_rev: u32,
        branch: &str,
        target_size: Option<(u32, u32)>,
        base_source: &str,
        feedback_summary: &str,
        prompt: DesignPrompt,
        fallback_full_prompt: Option<String>,
        t0: Instant,
    ) -> HandleOutcome {
        let _ = self.bridge.progress(
            preview_id,
            &ProgressUpdate {
                note: Some(format!("Analyzing feedback ({})...", self.config.backend.label())),
                step: Some("thinking".to_string()),
                ..ProgressUpdate::default()
            },
        );

        if let Err(err) = self.ensure_session_ready(preview_id, parent_rev) {
            self.report_failure(preview_id, "worker_start", &err, t0);
            return HandleOutcome::Failed(err);
        }

        let retry_image = fallback_full_prompt
            .as_ref()
            .and_then(|_| prompt.image_png.clone());

        let first_attempt = match self.stream_single_turn(ProgressTarget::Preview(preview_id), prompt, t0) {
            Ok(attempt) => attempt,
            Err(err) => {
                self.report_failure(preview_id, "stream", &err, t0);
                return HandleOutcome::Failed(err);
            }
        };
        let mut ttft_ms = first_attempt.ttft_ms;
        let mut usage = first_attempt.usage;
        let mut hunk_count = first_attempt.hunk_count;

        let applying_note = if hunk_count > 0 {
            format!("Applying {hunk_count} surgical edit(s)...")
        } else {
            "Applying Splash update...".to_string()
        };
        let _ = self.bridge.progress(
            preview_id,
            &ProgressUpdate {
                note: Some(applying_note),
                step: Some("applying".to_string()),
                ..ProgressUpdate::default()
            },
        );

        let extracted = match extract_and_validate_splash_with_mode(
            &first_attempt.reply_text,
            base_source,
            false,
        ) {
            Ok(extracted) => extracted,
            Err(first_err) => {
                let retryable_patch = is_retryable_search_patch_error(&first_err);
                if retryable_patch || fallback_full_prompt.is_some() {
                    let ambiguous = is_ambiguous_search_error(&first_err);
                    let sent_full_on_retry = !ambiguous && fallback_full_prompt.is_some();
                    let retry_ev = json::obj(vec![
                        ("event", json::s("retry")),
                        ("preview_id", json::s(preview_id)),
                        ("backend", json::s(self.config.backend.id())),
                        ("reason", json::s(&first_err)),
                    ]);
                    self.reporter.emit(
                        &retry_ev,
                        &format!(
                            "{preview_id} surgical patch failed ({first_err}); retrying with disambiguated <<<SEARCH hunk"
                        ),
                    );
                    let retry_progress_note = if sent_full_on_retry {
                        "Refreshing full context and retrying..."
                    } else {
                        "Disambiguating surgical patch..."
                    };
                    let _ = self.bridge.progress(
                        preview_id,
                        &ProgressUpdate {
                            note: Some(retry_progress_note.to_string()),
                            step: Some("thinking".to_string()),
                            ..ProgressUpdate::default()
                        },
                    );
                    let retry_prompt = DesignPrompt {
                        text: build_search_retry_prompt(
                            parent_rev,
                            &first_err,
                            fallback_full_prompt.as_deref(),
                        ),
                        image_png: if sent_full_on_retry { retry_image } else { None },
                    };
                    let retry_attempt = match self.stream_single_turn(ProgressTarget::Preview(preview_id), retry_prompt, t0) {
                        Ok(attempt) => attempt,
                        Err(err) => {
                            self.report_failure(preview_id, "stream", &err, t0);
                            return HandleOutcome::Failed(err);
                        }
                    };
                    if ttft_ms.is_none() {
                        ttft_ms = retry_attempt.ttft_ms;
                    }
                    usage = (
                        usage.0.saturating_add(retry_attempt.usage.0),
                        usage.1.saturating_add(retry_attempt.usage.1),
                        usage.2.saturating_add(retry_attempt.usage.2),
                    );
                    hunk_count = retry_attempt.hunk_count;
                    let retry_applying_note = if hunk_count > 0 {
                        format!("Applying {hunk_count} surgical edit(s)...")
                    } else {
                        "Applying Splash update...".to_string()
                    };
                    let _ = self.bridge.progress(
                        preview_id,
                        &ProgressUpdate {
                            note: Some(retry_applying_note),
                            step: Some("applying".to_string()),
                            ..ProgressUpdate::default()
                        },
                    );
                    match extract_and_validate_splash_with_mode(
                        &retry_attempt.reply_text,
                        base_source,
                        false,
                    ) {
                        Ok(extracted) => extracted,
                        Err(second_err) => {
                            if let Ok(ex) = extract_and_validate_splash_with_mode(
                                &retry_attempt.reply_text,
                                base_source,
                                true,
                            ) {
                                ex
                            } else if retryable_patch
                                && is_retryable_search_patch_error(&second_err)
                            {
                                let fb_ev = json::obj(vec![
                                    ("event", json::s("retry")),
                                    ("preview_id", json::s(preview_id)),
                                    ("backend", json::s(self.config.backend.id())),
                                    ("reason", json::s(&second_err)),
                                ]);
                                self.reporter.emit(
                                    &fb_ev,
                                    &format!(
                                        "{preview_id} surgical patch failed twice ({second_err}); falling back to full Splash block"
                                    ),
                                );
                                let _ = self.bridge.progress(
                                    preview_id,
                                    &ProgressUpdate {
                                        note: Some(
                                            "Surgical patch failed twice; requesting full Splash..."
                                                .to_string(),
                                        ),
                                        step: Some("thinking".to_string()),
                                        ..ProgressUpdate::default()
                                    },
                                );
                                let need_base =
                                    fallback_full_prompt.is_some() && !sent_full_on_retry;
                                let fallback_prompt = DesignPrompt {
                                    text: build_full_file_fallback_prompt(
                                        parent_rev,
                                        &second_err,
                                        base_source,
                                        need_base,
                                    ),
                                    image_png: None,
                                };
                                let fallback_attempt = match self.stream_single_turn(
                                    ProgressTarget::Preview(preview_id),
                                    fallback_prompt,
                                    t0,
                                ) {
                                    Ok(attempt) => attempt,
                                    Err(err) => {
                                        self.report_failure(preview_id, "stream", &err, t0);
                                        return HandleOutcome::Failed(err);
                                    }
                                };
                                if ttft_ms.is_none() {
                                    ttft_ms = fallback_attempt.ttft_ms;
                                }
                                usage = (
                                    usage.0.saturating_add(fallback_attempt.usage.0),
                                    usage.1.saturating_add(fallback_attempt.usage.1),
                                    usage.2.saturating_add(fallback_attempt.usage.2),
                                );
                                let _ = self.bridge.progress(
                                    preview_id,
                                    &ProgressUpdate {
                                        note: Some("Applying Splash update...".to_string()),
                                        step: Some("applying".to_string()),
                                        ..ProgressUpdate::default()
                                    },
                                );
                                match extract_and_validate_splash(
                                    &fallback_attempt.reply_text,
                                    base_source,
                                ) {
                                    Ok(extracted) => extracted,
                                    Err(fallback_err) => {
                                        self.report_failure(
                                            preview_id,
                                            "extract_validate",
                                            &fallback_err,
                                            t0,
                                        );
                                        return HandleOutcome::Failed(fallback_err);
                                    }
                                }
                            } else {
                                self.report_failure(preview_id, "extract_validate", &second_err, t0);
                                return HandleOutcome::Failed(second_err);
                            }
                        }
                    }
                } else {
                    self.report_failure(preview_id, "extract_validate", &first_err, t0);
                    return HandleOutcome::Failed(first_err);
                }
            }
        };

        let sanitized = match sanitize_or_validate_splash(&extracted.source, target_size) {
            Ok(s) => s,
            Err(err) => {
                self.report_failure(preview_id, "sanitize_validate", &err, t0);
                return HandleOutcome::Failed(err);
            }
        };
        if !sanitized.fixes.is_empty() {
            let summary = sanitized.fixes.join("; ");
            eprintln!(
                "[design-listener] sanitized {preview_id} before preview update: {summary}"
            );
            let ev = json::obj(vec![
                ("event", json::s("splash_sanitized")),
                ("preview_id", json::s(preview_id)),
                ("stage", json::s("preview_update")),
                (
                    "fixes",
                    Value::Arr(sanitized.fixes.iter().map(|f| json::s(f)).collect()),
                ),
            ]);
            self.reporter.emit(
                &ev,
                &format!("sanitized {preview_id} before preview update: {summary}"),
            );
        }

        let label = extracted
            .summary
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| truncate_chars(feedback_summary, 48));
        let label = if label.is_empty() {
            format!("Updated via {}", self.config.backend.label())
        } else {
            label
        };

        let update_req = UpdateRequest {
            id: preview_id.to_string(),
            source: sanitized.source,
            parent_rev,
            branch: branch.to_string(),
            label: label.clone(),
            prompt: truncate_chars(feedback_summary, 160),
        };
        let new_rev = match self.bridge.update(&update_req) {
            Ok(rev) => rev,
            Err(err) => {
                self.report_failure(preview_id, "preview_update", &err, t0);
                return HandleOutcome::Failed(err);
            }
        };

        self.active_preview_id = Some(preview_id.to_string());
        self.last_published_rev.insert(preview_id.to_string(), new_rev);

        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let summary_text = extracted
            .plan
            .as_deref()
            .or(extracted.summary.as_deref())
            .unwrap_or(&label);
        let ev = json::obj(vec![
            ("event", json::s("updated")),
            ("preview_id", json::s(preview_id)),
            ("backend", json::s(self.config.backend.id())),
            ("parent_rev", Value::Int(parent_rev as i64)),
            ("new_rev", Value::Int(new_rev as i64)),
            ("branch", json::s(branch)),
            ("label", json::s(&label)),
            ("elapsed_ms", Value::Int(elapsed_ms as i64)),
            (
                "ttft_ms",
                ttft_ms.map_or(Value::Null, |ms| Value::Int(ms as i64)),
            ),
            ("input_tokens", Value::Int(usage.0 as i64)),
            ("output_tokens", Value::Int(usage.1 as i64)),
            ("cached_tokens", Value::Int(usage.2 as i64)),
            ("summary", json::s(summary_text)),
        ]);
        self.reporter.emit(
            &ev,
            &format!(
                "{preview_id} v{parent_rev} -> v{new_rev} ({branch}) in {elapsed_ms} ms (ttft={} ms, {}): {summary_text}",
                ttft_ms.map_or_else(|| "-".to_string(), |ms| ms.to_string()),
                self.config.backend.label()
            ),
        );

        HandleOutcome::Updated {
            parent_rev,
            new_rev,
            branch: branch.to_string(),
        }
    }

    fn stream_single_turn(
        &mut self,
        target: ProgressTarget<'_>,
        prompt: DesignPrompt,
        t0: Instant,
    ) -> Result<StreamTurnResult, String> {
        self.turn_seq += 1;
        let turn = self.turn_seq;
        {
            let session = self.session.as_ref().expect("ensured ready above");
            session.send_prompt(turn, prompt);
        }

        let mut coalescer =
            ProgressCoalescer::new(self.config.coalesce_interval, self.config.coalesce_bytes);
        let mut milestones = StreamMilestoneParser::new();
        let mut ttft_ms: Option<u64> = None;
        let mut streaming_reported = false;
        let mut thought_bytes = 0usize;
        let mut stream_bytes = 0usize;
        let mut usage = (0u64, 0u64, 0u64);
        let deadline = Instant::now() + self.config.turn_timeout;

        let reply_text = loop {
            let now = Instant::now();
            if now >= deadline {
                if let Some(session) = self.session.as_ref() {
                    session.cancel();
                }
                return Err(format!(
                    "{} timed out after {}s",
                    self.config.backend.label(),
                    self.config.turn_timeout.as_secs()
                ));
            }

            let next = self.session.as_ref().and_then(|s| s.try_recv());
            match next {
                Some((ev_turn, DesignEvent::ThoughtDelta(delta))) if ev_turn == turn => {
                    if ttft_ms.is_none() {
                        ttft_ms = Some(t0.elapsed().as_millis() as u64);
                    }
                    thought_bytes += delta.len();
                    coalescer.push_thought(&delta);
                    if let Some(batch) = coalescer.take_ready(Instant::now()) {
                        self.flush_batch(
                            target,
                            batch,
                            None,
                            &mut streaming_reported,
                            ttft_ms,
                            thought_bytes,
                            stream_bytes,
                        );
                    }
                }
                Some((ev_turn, DesignEvent::TextDelta(delta))) if ev_turn == turn => {
                    if ttft_ms.is_none() {
                        ttft_ms = Some(t0.elapsed().as_millis() as u64);
                    }
                    stream_bytes += delta.len();
                    coalescer.push_stream(&delta);
                    let parsed_milestones = milestones.push_delta(&delta);
                    if !parsed_milestones.is_empty() {
                        let flush_now = Instant::now();
                        for (idx, milestone) in parsed_milestones.into_iter().enumerate() {
                            let batch = if idx == 0 {
                                coalescer.force_flush(flush_now).unwrap_or(ProgressBatch {
                                    thought_delta: None,
                                    stream_delta: None,
                                })
                            } else {
                                ProgressBatch {
                                    thought_delta: None,
                                    stream_delta: None,
                                }
                            };
                            self.flush_batch(
                                target,
                                batch,
                                Some(milestone),
                                &mut streaming_reported,
                                ttft_ms,
                                thought_bytes,
                                stream_bytes,
                            );
                        }
                    } else if let Some(batch) = coalescer.take_ready(Instant::now()) {
                        self.flush_batch(
                            target,
                            batch,
                            None,
                            &mut streaming_reported,
                            ttft_ms,
                            thought_bytes,
                            stream_bytes,
                        );
                    }
                }
                Some((
                    ev_turn,
                    DesignEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                    },
                )) if ev_turn == turn || ev_turn == 0 => {
                    usage = (input_tokens, output_tokens, cached_tokens);
                }
                Some((ev_turn, DesignEvent::TurnDone { text, .. })) if ev_turn == turn => {
                    let flush_now = Instant::now();
                    let tail_milestones = milestones.finish();
                    if !tail_milestones.is_empty() {
                        for (idx, milestone) in tail_milestones.into_iter().enumerate() {
                            let batch = if idx == 0 {
                                coalescer.force_flush(flush_now).unwrap_or(ProgressBatch {
                                    thought_delta: None,
                                    stream_delta: None,
                                })
                            } else {
                                ProgressBatch {
                                    thought_delta: None,
                                    stream_delta: None,
                                }
                            };
                            self.flush_batch(
                                target,
                                batch,
                                Some(milestone),
                                &mut streaming_reported,
                                ttft_ms,
                                thought_bytes,
                                stream_bytes,
                            );
                        }
                    } else if let Some(batch) = coalescer.force_flush(flush_now) {
                        self.flush_batch(
                            target,
                            batch,
                            None,
                            &mut streaming_reported,
                            ttft_ms,
                            thought_bytes,
                            stream_bytes,
                        );
                    }
                    break text;
                }
                Some((ev_turn, DesignEvent::Cancelled)) if ev_turn == turn => {
                    return Err("turn cancelled".to_string());
                }
                Some((ev_turn, DesignEvent::Error(err))) if ev_turn == turn || ev_turn == 0 => {
                    self.session = None;
                    self.session_ready = false;
                    return Err(err);
                }
                Some(_) => {}
                None => {
                    if let Some(batch) = coalescer.take_ready(now) {
                        self.flush_batch(
                            target,
                            batch,
                            None,
                            &mut streaming_reported,
                            ttft_ms,
                            thought_bytes,
                            stream_bytes,
                        );
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };

        Ok(StreamTurnResult {
            reply_text,
            ttft_ms,
            usage,
            hunk_count: milestones.hunk_count(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn flush_batch(
        &mut self,
        target: ProgressTarget<'_>,
        batch: ProgressBatch,
        milestone: Option<ProgressMilestone>,
        streaming_reported: &mut bool,
        ttft_ms: Option<u64>,
        thought_bytes: usize,
        stream_bytes: usize,
    ) {
        let (note, step) = match milestone {
            Some(m) => (Some(m.note), Some(m.step)),
            None => (None, None),
        };
        if note.is_some()
            || step.is_some()
            || batch.thought_delta.is_some()
            || batch.stream_delta.is_some()
        {
            let update = ProgressUpdate {
                note,
                step,
                thought_delta: batch.thought_delta,
                stream_delta: batch.stream_delta,
                clear: false,
            };
            match target {
                ProgressTarget::Preview(id) => {
                    let _ = self.bridge.progress(id, &update);
                }
                ProgressTarget::Design(job_id) => {
                    if let Some(db) = self.design_bridge.as_ref() {
                        let _ = db.progress(job_id, &update);
                    }
                }
            }
        }
        if !*streaming_reported {
            *streaming_reported = true;
            let id = target.id();
            let id_key = match target {
                ProgressTarget::Preview(_) => "preview_id",
                ProgressTarget::Design(_) => "req_id",
            };
            let ev = json::obj(vec![
                ("event", json::s("streaming")),
                (id_key, json::s(id)),
                ("backend", json::s(self.config.backend.id())),
                (
                    "ttft_ms",
                    ttft_ms.map_or(Value::Null, |ms| Value::Int(ms as i64)),
                ),
                ("thought_bytes", Value::Int(thought_bytes as i64)),
                ("stream_bytes", Value::Int(stream_bytes as i64)),
            ]);
            self.reporter.emit(
                &ev,
                &format!(
                    "{id} streaming ({}, ttft={} ms)",
                    self.config.backend.label(),
                    ttft_ms.map_or_else(|| "-".to_string(), |ms| ms.to_string())
                ),
            );
        }
    }

    fn is_continuing_tip(&self, preview_id: &str, parent_rev: u32) -> bool {
        self.session.is_some()
            && self.active_preview_id.as_deref() == Some(preview_id)
            && self.last_published_rev.get(preview_id) == Some(&parent_rev)
    }

    fn fetch_base_source(
        &self,
        id: &str,
        rev: u32,
        fallback_source: &str,
    ) -> Result<String, String> {
        if let Ok(src) = self.bridge.rev_source(id, rev) {
            if !src.trim().is_empty() {
                return Ok(src);
            }
        }
        if !fallback_source.trim().is_empty() {
            return Ok(fallback_source.to_string());
        }
        let full = self.bridge.show(id)?;
        if !full.source.trim().is_empty() {
            return Ok(full.source);
        }
        Err(format!("could not load Splash source for {id} v{rev}"))
    }

    fn ensure_session_ready(&mut self, preview_id: &str, parent_rev: u32) -> Result<(), String> {
        let continuing_tip = self.is_continuing_tip(preview_id, parent_rev);

        if self.session.is_none() {
            let worker = (self.make_session)(self.config.backend)?;
            self.session = Some(worker);
            self.session_ready = false;
            self.active_preview_id = Some(preview_id.to_string());
            self.wait_for_ready()?;
            return Ok(());
        }

        if !self.session_ready {
            self.wait_for_ready()?;
        }

        // A freshly pre-warmed session has `active_preview_id == None`: claim it
        // directly with zero `reset_session` overhead on Turn 1.
        if self.active_preview_id.is_none() {
            self.active_preview_id = Some(preview_id.to_string());
            return Ok(());
        }

        // Reuse the SAME warm child process: reset session when switching
        // previews or branching from an earlier revision.
        if !continuing_tip {
            if let Some(session) = self.session.as_ref() {
                session.reset_session();
            }
            self.session_ready = false;
            self.active_preview_id = Some(preview_id.to_string());
            self.wait_for_ready()?;
        }
        Ok(())
    }

    fn wait_for_ready(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let next = self.session.as_ref().and_then(|s| s.try_recv());
            match next {
                Some((_, DesignEvent::Ready { .. })) => {
                    self.session_ready = true;
                    return Ok(());
                }
                Some((_, DesignEvent::Error(err))) => {
                    self.session = None;
                    self.session_ready = false;
                    return Err(err);
                }
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        self.session = None;
        self.session_ready = false;
        Err(format!(
            "timed out waiting for {} session to initialize",
            self.config.backend.label()
        ))
    }

    fn report_failure(&mut self, preview_id: &str, stage: &str, err: &str, t0: Instant) {
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let _ = self.bridge.progress(
            preview_id,
            &ProgressUpdate {
                note: Some(format!("Failed: {}", truncate_chars(err, 120))),
                step: Some("error".to_string()),
                ..ProgressUpdate::default()
            },
        );
        self.emit_error(preview_id, stage, err, elapsed_ms);
    }

    fn emit_error(&mut self, preview_id: &str, stage: &str, err: &str, elapsed_ms: u64) {
        let ev = json::obj(vec![
            ("event", json::s("error")),
            ("preview_id", json::s(preview_id)),
            ("backend", json::s(self.config.backend.id())),
            ("stage", json::s(stage)),
            ("message", json::s(err)),
            ("elapsed_ms", Value::Int(elapsed_ms as i64)),
        ]);
        self.reporter.emit(
            &ev,
            &format!("{preview_id} error [{stage}] ({elapsed_ms} ms): {err}"),
        );
    }
}

fn summarize_feedback(snap: &PreviewSnapshot) -> String {
    if let Some(text) = snap.verdict_text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        return text.to_string();
    }
    if let Some(first) = snap.annotations.first() {
        let comment = first.comment.trim();
        if !comment.is_empty() {
            return if snap.annotations.len() > 1 {
                format!("{comment} (+{} pins)", snap.annotations.len() - 1)
            } else {
                comment.to_string()
            };
        }
        return format!("{} annotated pin(s)", snap.annotations.len());
    }
    format!("Address {} feedback", snap.status)
}

fn load_verdict_image(path: Option<&str>) -> Option<Vec<u8>> {
    let path = path.map(str::trim).filter(|p| !p.is_empty())?;
    let bytes = std::fs::read(path).ok()?;
    bytes.starts_with(PNG_MAGIC).then_some(bytes)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let single_line: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = String::new();
    for (idx, ch) in single_line.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn load_design_base_source(job: &DesignJobInfo) -> Result<String, String> {
    if let Some(path) = job
        .base_source_file
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        match std::fs::read_to_string(path) {
            Ok(src) if !src.trim().is_empty() => return Ok(src),
            Ok(_) => {}
            Err(err) => {
                if let Some(inline) = job.inline_source.as_deref().filter(|s| !s.trim().is_empty())
                {
                    return Ok(inline.to_string());
                }
                return Err(format!("cannot read base_source_file {path}: {err}"));
            }
        }
    }
    if let Some(inline) = job.inline_source.as_deref().filter(|s| !s.trim().is_empty()) {
        return Ok(inline.to_string());
    }
    Err(format!(
        "design job {} has no readable base_source_file",
        job.job_id
    ))
}

/// CLI entry point used by `src/bin/design_listener.rs`.
pub fn run_cli<S: AsRef<str>>(args: &[S]) -> Result<(), String> {
    let config = match parse_args(args)? {
        ParseArgsOutcome::Help => {
            println!("{USAGE}");
            return Ok(());
        }
        ParseArgsOutcome::Run(cfg) => cfg,
    };
    let makepad_bin = discover_makepad_bin(config.makepad_bin.as_deref())?;
    let bridge: Arc<dyn PreviewBridge> = Arc::new(CliPreviewBridge::new(makepad_bin.clone()));
    let design_bridge: Arc<dyn DesignBridge> = Arc::new(CliDesignBridge::new(makepad_bin));
    let dry_run = config.dry_run_mock;
    let factory: SessionFactory = if dry_run {
        Box::new(|engine| Ok(Box::new(DryRunMockSession::new(engine))))
    } else {
        Box::new(|engine| Ok(Box::new(DesignWorker::start(engine)?)))
    };
    let stop = Arc::new(AtomicBool::new(false));
    let mut listener = DesignListener::new(config, bridge, factory, Box::new(StdoutReportSink))
        .with_design_bridge(design_bridge);
    listener.run(stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn cli_arg_parsing_handles_preview_all_backend_once_and_dry_run() {
        assert_eq!(parse_args(&["--help"]).unwrap(), ParseArgsOutcome::Help);
        assert!(parse_args::<&str>(&[]).is_err(), "must require --preview or --all");

        let ParseArgsOutcome::Run(cfg) = parse_args(&[
            "--preview",
            "P1",
            "--preview",
            "P2",
            "--preview",
            "P1",
            "--backend",
            "neon-high",
            "--makepad",
            "/tmp/makepad",
            "--once",
            "--dry-run-mock",
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cfg.previews, vec!["P1", "P2"]);
        assert!(!cfg.watch_all);
        assert_eq!(cfg.backend, DesignEngine::NeonHigh);
        assert_eq!(cfg.makepad_bin, Some(PathBuf::from("/tmp/makepad")));
        assert!(cfg.once);
        assert!(cfg.dry_run_mock);

        let ParseArgsOutcome::Run(all_cfg) = parse_args(&["--all"]).unwrap() else {
            panic!("expected Run");
        };
        assert!(all_cfg.watch_all);
        assert!(all_cfg.watch_live_edits, "--all enables live-edits watch by default");
        assert!(all_cfg.watch_designs, "--all enables Co-op Designs watch by default");
        assert_eq!(all_cfg.backend, DesignEngine::AstraFast);

        let ParseArgsOutcome::Run(no_live_cfg) =
            parse_args(&["--all", "--no-live-edits", "--no-designs"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert!(no_live_cfg.watch_all);
        assert!(!no_live_cfg.watch_live_edits);
        assert!(!no_live_cfg.watch_designs);

        let ParseArgsOutcome::Run(designs_only) = parse_args(&["--watch-designs"]).unwrap() else {
            panic!("expected Run");
        };
        assert!(designs_only.watch_designs);
        assert!(!designs_only.watch_all);
        assert!(!designs_only.watch_live_edits);

        let ParseArgsOutcome::Run(live_only) =
            parse_args(&["--watch-live-edits", "--live-edits-dir", "/tmp/live-edits"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert!(live_only.watch_live_edits);
        assert_eq!(live_only.live_edits_dir, Some(PathBuf::from("/tmp/live-edits")));

        assert!(parse_args(&["--all", "--backend", "nope"]).is_err());
        assert!(parse_args(&["--preview"]).is_err());
        assert!(parse_args(&["--live-edits-dir"]).is_err());
    }

    #[test]
    fn prompt_construction_includes_source_feedback_annotations_and_splash_rules() {
        let snap = PreviewSnapshot {
            id: "P7".into(),
            rev: 2,
            title: "Toolbar Layout".into(),
            question: "Do the toolbar controls align cleanly?".into(),
            size: Some((720, 420)),
            status: "feedback".into(),
            verdict_text: Some("Align the Apply button with the dropdown".into()),
            annotations: vec![PreviewAnnotationInfo {
                num: 1,
                x: 42.0,
                y: 16.0,
                w: 88.0,
                h: 28.0,
                widget_path: "toolbar.apply_btn".into(),
                widget_text: "Apply".into(),
                comment: "Sits 4px too high".into(),
            }],
            ..PreviewSnapshot::default()
        };
        let prompt = build_iteration_prompt(&snap, 2, "View{ flow: Right }", true);
        assert!(prompt.contains("P7 v2"));
        assert!(prompt.contains("720x420"));
        assert!(prompt.contains("Align{y: 0.5}"));
        assert!(prompt.contains("ButtonFlat"));
        assert!(prompt.contains("<<<SEARCH"));
        assert!(prompt.contains("margin: Inset{}"));
        assert!(prompt.contains("#1 [42,16 88x28] (toolbar.apply_btn | \"Apply\"): Sits 4px too high"));
        assert!(prompt.contains("annotated PNG screenshot"));
        assert!(prompt.contains("```splash\nView{ flow: Right }\n```"));

        let mut broken = snap.clone();
        broken.compile_errors = vec!["unknown field `bad_prop`".into()];
        let heal = build_compile_heal_prompt(&broken, "View{ bad_prop: 1 }");
        assert!(heal.contains("unknown field `bad_prop`"));
        assert!(heal.contains("View{ bad_prop: 1 }"));
    }

    #[test]
    fn extract_and_validate_splash_handles_fenced_patches_and_rejects_broken_braces() {
        let reply = "PLAN: Align the header row vertically.\n```splash\nView{\n    flow: Right\n    align: Align{y: 0.5}\n    label: Label{text: \"Don't break } braces // or comments\"}\n    // trailing comment with {\n    /* block comment with } */\n}\n```\nSUMMARY: Align header row";
        let extracted = extract_and_validate_splash(reply, "View{}").unwrap();
        assert_eq!(extracted.plan.as_deref(), Some("Align the header row vertically."));
        assert_eq!(extracted.summary.as_deref(), Some("Align header row"));
        assert!(extracted.source.contains("align: Align{y: 0.5}"));

        // Surgical <<<SEARCH / === / >>> patch support.
        let base = "View{\n    flow: Right\n    spacing: 4\n}\n";
        let patch_reply = "PLAN: Increase spacing.\n<<<SEARCH\n    spacing: 4\n===\n    align: Align{y: 0.5}\n    spacing: 12\n>>>\nSUMMARY: Increase row spacing";
        let patched = extract_and_validate_splash(patch_reply, base).unwrap();
        assert_eq!(patched.summary.as_deref(), Some("Increase row spacing"));
        assert!(patched.source.contains("spacing: 12"));
        assert!(patched.source.contains("align: Align{y: 0.5}"));

        // Unbalanced braces, empty content, and prose-only replies must fail cleanly.
        assert!(extract_and_validate_splash("```splash\nView{ flow: Right\n```", base).is_err());
        assert!(extract_and_validate_splash("```splash\nView{ flow: Right }}\n```", base).is_err());
        assert!(extract_and_validate_splash("Just prose with no splash.", base).is_err());
        assert!(validate_splash_source("").is_err());
        assert!(validate_splash_source("View{ text: \"unterminated }").is_err());
    }

    #[test]
    fn branch_selection_keeps_tip_branch_and_forks_off_head_revisions() {
        let mut snap = PreviewSnapshot {
            id: "P1".into(),
            rev: 3,
            revisions: vec![
                PreviewRevisionInfo {
                    rev: 1,
                    parent_rev: None,
                    branch: "main".into(),
                    label: "Initial".into(),
                },
                PreviewRevisionInfo {
                    rev: 2,
                    parent_rev: Some(1),
                    branch: "main".into(),
                    label: "v2".into(),
                },
                PreviewRevisionInfo {
                    rev: 3,
                    parent_rev: Some(2),
                    branch: "main".into(),
                    label: "v3".into(),
                },
            ],
            ..PreviewSnapshot::default()
        };

        // Tip on main -> stays on main.
        snap.verdict_rev = Some(3);
        assert_eq!(choose_branch_and_parent(&snap), (3, "main".to_string()));

        // Off-head rev 1 -> forks opt-v1-1.
        snap.verdict_rev = Some(1);
        assert_eq!(choose_branch_and_parent(&snap), (1, "opt-v1-1".to_string()));

        // Once opt-v1-1 exists at rev 4:
        snap.rev = 4;
        snap.revisions.push(PreviewRevisionInfo {
            rev: 4,
            parent_rev: Some(1),
            branch: "opt-v1-1".into(),
            label: "alt".into(),
        });
        // Continuing from tip of opt-v1-1 stays on opt-v1-1.
        snap.verdict_rev = Some(4);
        assert_eq!(choose_branch_and_parent(&snap), (4, "opt-v1-1".to_string()));
        // Forking from v1 a second time allocates opt-v1-2.
        snap.verdict_rev = Some(1);
        assert_eq!(choose_branch_and_parent(&snap), (1, "opt-v1-2".to_string()));
    }

    #[test]
    fn progress_coalescer_batches_deltas_and_sanitizes_dash_prefixes() {
        let t0 = Instant::now();
        let mut c = ProgressCoalescer::new(Duration::from_millis(80), 64);

        // First delta flushes immediately for zero-lag TTFT feedback.
        c.push_thought("Checking ");
        assert_eq!(
            c.take_ready(t0),
            Some(ProgressBatch {
                thought_delta: Some("Checking ".into()),
                stream_delta: None,
            })
        );

        // Small deltas within 80 ms coalesce instead of spamming subprocesses.
        c.push_thought("row ");
        c.push_stream("View{");
        assert_eq!(c.take_ready(t0 + Duration::from_millis(20)), None);

        // Reaching >= 64 bytes flushes immediately.
        let big = "a".repeat(64);
        c.push_stream(&big);
        let batch = c.take_ready(t0 + Duration::from_millis(30)).unwrap();
        assert_eq!(batch.thought_delta.as_deref(), Some("row "));
        assert_eq!(batch.stream_delta.as_deref(), Some(format!("View{{{big}").as_str()));

        // Small tail flushes once min_interval elapses.
        c.push_stream("}");
        assert_eq!(c.take_ready(t0 + Duration::from_millis(60)), None);
        assert_eq!(
            c.take_ready(t0 + Duration::from_millis(120)),
            Some(ProgressBatch {
                thought_delta: None,
                stream_delta: Some("}".into()),
            })
        );

        // CLI `--` prefix guard prevents devhub preview arg-parse rejection.
        assert_eq!(sanitize_cli_arg_value("---"), " ---");
        assert_eq!(sanitize_cli_arg_value("--size"), " --size");
        assert_eq!(sanitize_cli_arg_value("normal text"), "normal text");
    }

    struct MockBridgeState {
        sources: HashMap<(String, u32), String>,
        progress_calls: Vec<(String, ProgressUpdate)>,
        add_calls: Vec<AddRequest>,
        update_calls: Vec<UpdateRequest>,
        next_rev: u32,
        next_preview_num: u32,
    }

    struct MockPreviewBridge {
        state: Mutex<MockBridgeState>,
    }

    impl MockPreviewBridge {
        fn new(initial_source: &str) -> Self {
            let mut sources = HashMap::new();
            sources.insert(("P1".to_string(), 1), initial_source.to_string());
            Self {
                state: Mutex::new(MockBridgeState {
                    sources,
                    progress_calls: Vec::new(),
                    add_calls: Vec::new(),
                    update_calls: Vec::new(),
                    next_rev: 2,
                    next_preview_num: 3,
                }),
            }
        }
    }

    impl PreviewBridge for MockPreviewBridge {
        fn list(&self) -> Result<Vec<PreviewSnapshot>, String> {
            Ok(Vec::new())
        }

        fn show(&self, id: &str) -> Result<PreviewSnapshot, String> {
            let st = self.state.lock().unwrap();
            let src = st.sources.get(&(id.to_string(), 1)).cloned().unwrap_or_default();
            Ok(PreviewSnapshot {
                id: id.to_string(),
                rev: 1,
                source: src,
                ..PreviewSnapshot::default()
            })
        }

        fn wait(&self, id: &str, _timeout_secs: Option<u64>) -> Result<PreviewSnapshot, String> {
            self.show(id)
        }

        fn rev_source(&self, id: &str, rev: u32) -> Result<String, String> {
            let st = self.state.lock().unwrap();
            st.sources
                .get(&(id.to_string(), rev))
                .cloned()
                .ok_or_else(|| format!("missing {id} v{rev}"))
        }

        fn progress(&self, id: &str, update: &ProgressUpdate) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            st.progress_calls.push((id.to_string(), update.clone()));
            Ok(())
        }

        fn add(&self, req: &AddRequest) -> Result<String, String> {
            let mut st = self.state.lock().unwrap();
            let id = format!("P{}", st.next_preview_num);
            st.next_preview_num += 1;
            st.sources.insert((id.clone(), 1), req.source.clone());
            st.add_calls.push(req.clone());
            Ok(id)
        }

        fn update(&self, req: &UpdateRequest) -> Result<u32, String> {
            let mut st = self.state.lock().unwrap();
            let rev = st.next_rev;
            st.next_rev += 1;
            st.sources.insert((req.id.clone(), rev), req.source.clone());
            st.update_calls.push(req.clone());
            Ok(rev)
        }
    }

    struct VecReportSink {
        events: Arc<Mutex<Vec<Value>>>,
    }

    impl ReportSink for VecReportSink {
        fn emit(&mut self, event: &Value, _human_summary: &str) {
            self.events.lock().unwrap().push(event.clone());
        }
    }

    #[cfg(unix)]
    #[test]
    fn end_to_end_mock_stdio_worker_streams_coalesced_progress_updates_preview_and_emits_reports() {
        use crate::providers::cli::turn_dir;
        use crate::providers::codex_app::{CodexAppWorker, CodexEffort};

        let dir = turn_dir("design-listener-e2e");
        let png_path = dir.join("annotated.png");
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\nfake-annotated-shot").unwrap();

        let script_path = dir.join("mock_codex_listener.sh");
        let script = r#"#!/bin/sh
seq=0
tseq=0
tid=""
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$req_id"
            ;;
        *'"method":"thread/start"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            seq=$((seq + 1))
            tid="thr-$$-$seq"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"%s"}}}\n' "$req_id" "$tid"
            ;;
        *'"method":"turn/start"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            tseq=$((tseq + 1))
            turn_id="turn-$tseq"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"turn":{"id":"%s","status":"inProgress","items":[]}}}\n' "$req_id" "$turn_id"
            case "$line" in
                *BROKEN_REPLY*)
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m1","delta":"```splash\\nView{ broken\\n```"}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    ;;
                *FORK_FROM_V1*)
                    printf '{"jsonrpc":"2.0","method":"item/reasoning/summaryTextDelta","params":{"threadId":"%s","turnId":"%s","itemId":"r1","summaryIndex":0,"delta":"Branching from v1 on pid=%s"}}\n' "$tid" "$turn_id" "$$"
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m1","delta":"PLAN: Compact alt branch.\\n```splash\\nView{ flow: Right, align: Align{y: 0.5}, spacing: 6, tag: \\"pid-%s-seq-%s\\" }\\n```\\nSUMMARY: Compact alt spacing"}}\n' "$tid" "$turn_id" "$$" "$seq"
                    printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    ;;
                *)
                    prest=${line#*\"localImage\",\"path\":\"}
                    img_path=${prest%%\"*}
                    if [ -z "$img_path" ] || [ ! -s "$img_path" ]; then
                        printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"failed","error":{"message":"expected staged PNG"}}}}\n' "$tid" "$turn_id"
                        continue
                    fi
                    printf '{"jsonrpc":"2.0","method":"item/reasoning/summaryTextDelta","params":{"threadId":"%s","turnId":"%s","itemId":"r1","summaryIndex":0,"delta":"Inspecting pin #1 on pid=%s. "}}\n' "$tid" "$turn_id" "$$"
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m1","delta":"PLAN: Align toolbar row.\\n```splash\\nView{ flow: Right, align: Align{y: 0.5}, "}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m1","delta":"tag: \\"pid-%s-seq-%s\\" }\\n```\\nSUMMARY: Align toolbar row"}}\n' "$tid" "$turn_id" "$$" "$seq"
                    printf '{"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"threadId":"%s","turnId":"%s","tokenUsage":{"last":{"inputTokens":300,"cachedInputTokens":150,"outputTokens":80,"reasoningOutputTokens":12,"totalTokens":380},"total":{"inputTokens":300,"cachedInputTokens":150,"outputTokens":80,"reasoningOutputTokens":12,"totalTokens":380}}}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    ;;
            esac
            ;;
    esac
done
"#;
        std::fs::write(&script_path, script).unwrap();

        let bridge = Arc::new(MockPreviewBridge::new("View{ flow: Right }"));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let spawn_count = Arc::new(AtomicU64::new(0));
        let spawn_count_clone = Arc::clone(&spawn_count);
        let script_clone = script_path.clone();
        let dir_clone = dir.clone();

        let cfg = ListenerConfig {
            previews: vec!["P1".into()],
            backend: DesignEngine::AstraFast,
            coalesce_interval: Duration::from_millis(50),
            coalesce_bytes: 64,
            ..ListenerConfig::default()
        };

        let mut listener = DesignListener::new(
            cfg,
            bridge.clone(),
            Box::new(move |engine| {
                spawn_count_clone.fetch_add(1, Ordering::Relaxed);
                let codex = CodexAppWorker::start_with_command(
                    PathBuf::from("/bin/sh"),
                    vec![script_clone.to_string_lossy().into_owned()],
                    dir_clone.clone(),
                    engine.codex_effort().unwrap_or(CodexEffort::Low),
                )?;
                Ok(Box::new(DesignWorker::from_codex(engine, codex)))
            }),
            Box::new(VecReportSink {
                events: Arc::clone(&reports),
            }),
        );
        listener.emit_started();

        // Turn 1: tip feedback on v1 with annotated PNG.
        let snap1 = PreviewSnapshot {
            id: "P1".into(),
            rev: 1,
            title: "Toolbar".into(),
            status: "feedback".into(),
            verdict_text: Some("Align the toolbar row".into()),
            verdict_ms: Some(1001),
            verdict_rev: Some(1),
            verdict_image: Some(png_path.to_string_lossy().into_owned()),
            revisions: vec![PreviewRevisionInfo {
                rev: 1,
                parent_rev: None,
                branch: "main".into(),
                label: "Initial".into(),
            }],
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&snap1),
            HandleOutcome::Updated {
                parent_rev: 1,
                new_rev: 2,
                branch: "main".into(),
            }
        );

        // Duplicate feedback with identical (verdict_rev, verdict_ms, status) is skipped.
        assert_eq!(listener.handle_snapshot(&snap1), HandleOutcome::Skipped);

        // Turn 2: off-head feedback on v1 while latest rev is v2 -> forks opt-v1-1 on SAME warm PID!
        let snap2 = PreviewSnapshot {
            id: "P1".into(),
            rev: 2,
            title: "Toolbar".into(),
            status: "feedback".into(),
            verdict_text: Some("FORK_FROM_V1 tighter spacing".into()),
            verdict_ms: Some(2002),
            verdict_rev: Some(1),
            revisions: vec![
                PreviewRevisionInfo {
                    rev: 1,
                    parent_rev: None,
                    branch: "main".into(),
                    label: "Initial".into(),
                },
                PreviewRevisionInfo {
                    rev: 2,
                    parent_rev: Some(1),
                    branch: "main".into(),
                    label: "Align toolbar row".into(),
                },
            ],
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&snap2),
            HandleOutcome::Updated {
                parent_rev: 1,
                new_rev: 3,
                branch: "opt-v1-1".into(),
            }
        );

        // Turn 3: invalid unbalanced Splash reply fails cleanly without publishing broken preview.
        let snap3 = PreviewSnapshot {
            id: "P1".into(),
            rev: 3,
            title: "Toolbar".into(),
            status: "rejected".into(),
            verdict_text: Some("BROKEN_REPLY test".into()),
            verdict_ms: Some(3003),
            verdict_rev: Some(3),
            revisions: vec![
                PreviewRevisionInfo {
                    rev: 1,
                    parent_rev: None,
                    branch: "main".into(),
                    label: "Initial".into(),
                },
                PreviewRevisionInfo {
                    rev: 2,
                    parent_rev: Some(1),
                    branch: "main".into(),
                    label: "Align toolbar row".into(),
                },
                PreviewRevisionInfo {
                    rev: 3,
                    parent_rev: Some(1),
                    branch: "opt-v1-1".into(),
                    label: "Compact alt spacing".into(),
                },
            ],
            ..PreviewSnapshot::default()
        };
        assert!(matches!(listener.handle_snapshot(&snap3), HandleOutcome::Failed(_)));

        // Exactly ONE child process was spawned across all 3 turns (reset_session reused it!).
        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);

        let st = bridge.state.lock().unwrap();
        assert_eq!(st.update_calls.len(), 2, "broken turn must not call preview update");
        assert_eq!(st.update_calls[0].parent_rev, 1);
        assert_eq!(st.update_calls[0].branch, "main");
        assert_eq!(st.update_calls[0].label, "Align toolbar row");
        assert_eq!(st.update_calls[1].parent_rev, 1);
        assert_eq!(st.update_calls[1].branch, "opt-v1-1");
        assert_eq!(st.update_calls[1].label, "Compact alt spacing");
        // Verify both updates came from the same child PID (tag contains pid-<PID>-seq-1 and pid-<PID>-seq-2).
        let pid1 = st.update_calls[0]
            .source
            .split("pid-")
            .nth(1)
            .and_then(|s| s.split("-seq-").next())
            .expect("pid in update 1");
        let pid2 = st.update_calls[1]
            .source
            .split("pid-")
            .nth(1)
            .and_then(|s| s.split("-seq-").next())
            .expect("pid in update 2");
        assert_eq!(pid1, pid2, "reset_session must reuse the exact same warm child PID");
        assert!(st.update_calls[1].source.contains("-seq-2"), "reset_session must open thread seq 2");

        // Verify progress calls included analyzing note, planning milestone, streamed thought/code deltas, and failure note.
        assert!(st
            .progress_calls
            .iter()
            .any(|(_, p)| p.note.as_deref() == Some("Analyzing feedback (Astra Fast)...")
                && p.step.as_deref() == Some("thinking")));
        assert!(st
            .progress_calls
            .iter()
            .any(|(_, p)| p.note.as_deref() == Some("Align toolbar row.")
                && p.step.as_deref() == Some("planning")));
        assert!(st
            .progress_calls
            .iter()
            .any(|(_, p)| p.thought_delta.is_some()));
        assert!(st
            .progress_calls
            .iter()
            .any(|(_, p)| p.stream_delta.is_some()));
        assert!(st
            .progress_calls
            .iter()
            .any(|(_, p)| p.note.as_deref().is_some_and(|n| n.starts_with("Failed:"))));

        // Verify structured NDJSON events reported back to main.
        let evs = reports.lock().unwrap();
        let kinds: Vec<&str> = evs
            .iter()
            .filter_map(|v| v.get("event").and_then(Value::as_str))
            .collect();
        assert!(kinds.contains(&"started"), "{kinds:?}");
        assert!(kinds.contains(&"feedback_received"), "{kinds:?}");
        assert!(kinds.contains(&"streaming"), "{kinds:?}");
        assert!(kinds.contains(&"updated"), "{kinds:?}");
        assert!(kinds.contains(&"error"), "{kinds:?}");
        let updated1 = evs
            .iter()
            .find(|v| {
                v.get("event").and_then(Value::as_str) == Some("updated")
                    && v.get("new_rev").and_then(Value::as_u64) == Some(2)
            })
            .expect("updated event for rev 2");
        assert_eq!(updated1.get("input_tokens").and_then(Value::as_u64), Some(300));
        assert_eq!(updated1.get("output_tokens").and_then(Value::as_u64), Some(80));
        assert_eq!(updated1.get("cached_tokens").and_then(Value::as_u64), Some(150));
        assert_eq!(updated1.get("branch").and_then(Value::as_str), Some("main"));

        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct ScriptedSessionState {
        prompts: Vec<String>,
        resets: usize,
        replies: std::collections::VecDeque<Vec<DesignEvent>>,
        events: std::collections::VecDeque<(u64, DesignEvent)>,
    }

    struct ScriptedSession {
        engine: DesignEngine,
        state: Arc<Mutex<ScriptedSessionState>>,
    }

    impl ScriptedSession {
        fn new(
            engine: DesignEngine,
            replies: Vec<Vec<DesignEvent>>,
        ) -> (Self, Arc<Mutex<ScriptedSessionState>>) {
            let mut events = std::collections::VecDeque::new();
            events.push_back((
                0,
                DesignEvent::Ready {
                    engine,
                    session_id: "scripted-1".to_string(),
                    supports_image: true,
                },
            ));
            let state = Arc::new(Mutex::new(ScriptedSessionState {
                prompts: Vec::new(),
                resets: 0,
                replies: replies.into(),
                events,
            }));
            (
                Self {
                    engine,
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    impl DesignSession for ScriptedSession {
        fn engine(&self) -> DesignEngine {
            self.engine
        }

        fn reset_session(&self) {
            let mut st = self.state.lock().unwrap();
            st.resets += 1;
            let n = st.resets + 1;
            st.events.push_back((
                0,
                DesignEvent::Ready {
                    engine: self.engine,
                    session_id: format!("scripted-{n}"),
                    supports_image: true,
                },
            ));
        }

        fn send_prompt(&self, turn: u64, prompt: DesignPrompt) {
            let mut st = self.state.lock().unwrap();
            st.prompts.push(prompt.text);
            if let Some(scripted) = st.replies.pop_front() {
                for ev in scripted {
                    st.events.push_back((turn, ev));
                }
            }
        }

        fn cancel(&self) {}

        fn try_recv(&self) -> Option<(u64, DesignEvent)> {
            self.state.lock().unwrap().events.pop_front()
        }
    }

    #[test]
    fn prewarm_reuses_startup_session_on_first_turn_and_falls_back_on_error() {
        let base = "View{\n    spacing: 4\n}\n";
        let bridge = Arc::new(MockPreviewBridge::new(base));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let spawn_count = Arc::new(AtomicU64::new(0));
        let spawn_count_clone = Arc::clone(&spawn_count);

        let reply_text = "PLAN: Increase spacing.\n<<<SEARCH\n    spacing: 4\n===\n    spacing: 12\n>>>\nSUMMARY: Wider spacing".to_string();
        let (session, session_state) = ScriptedSession::new(
            DesignEngine::AstraFast,
            vec![vec![
                DesignEvent::TextDelta(reply_text.clone()),
                DesignEvent::TurnDone {
                    text: reply_text.clone(),
                    thought: String::new(),
                },
            ]],
        );
        let mut boxed_session: Option<Box<dyn DesignSession>> = Some(Box::new(session));

        let mut listener = DesignListener::new(
            ListenerConfig {
                previews: vec!["P1".into()],
                backend: DesignEngine::AstraFast,
                ..ListenerConfig::default()
            },
            bridge.clone(),
            Box::new(move |_| {
                spawn_count_clone.fetch_add(1, Ordering::Relaxed);
                Ok(boxed_session.take().expect("single prewarmed spawn"))
            }),
            Box::new(VecReportSink {
                events: Arc::clone(&reports),
            }),
        );

        // Pre-warm at startup spawns once and emits `prewarmed`.
        listener.prewarm();
        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);
        assert!(reports
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("prewarmed")));

        // Turn 1 reuses the pre-warmed session directly with 0 respawns and 0 resets.
        let snap1 = PreviewSnapshot {
            id: "P1".into(),
            rev: 1,
            title: "Spacing".into(),
            status: "feedback".into(),
            verdict_text: Some("Make spacing wider".into()),
            verdict_ms: Some(100),
            verdict_rev: Some(1),
            revisions: vec![PreviewRevisionInfo {
                rev: 1,
                parent_rev: None,
                branch: "main".into(),
                label: "Initial".into(),
            }],
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&snap1),
            HandleOutcome::Updated {
                parent_rev: 1,
                new_rev: 2,
                branch: "main".into(),
            }
        );
        assert_eq!(spawn_count.load(Ordering::Relaxed), 1, "Turn 1 must reuse prewarmed worker");
        assert_eq!(
            session_state.lock().unwrap().resets,
            0,
            "Turn 1 on freshly prewarmed worker must not call reset_session"
        );

        // Transient pre-warm failure emits `prewarm_warning` and lazily spawns on Turn 1.
        let bridge2 = Arc::new(MockPreviewBridge::new(base));
        let reports2 = Arc::new(Mutex::new(Vec::new()));
        let attempts = Arc::new(AtomicU64::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let (fallback_session, _) = ScriptedSession::new(
            DesignEngine::AstraFast,
            vec![vec![
                DesignEvent::TextDelta(reply_text.clone()),
                DesignEvent::TurnDone {
                    text: reply_text,
                    thought: String::new(),
                },
            ]],
        );
        let mut fallback_slot: Option<Box<dyn DesignSession>> = Some(Box::new(fallback_session));
        let mut listener2 = DesignListener::new(
            ListenerConfig {
                previews: vec!["P1".into()],
                backend: DesignEngine::AstraFast,
                ..ListenerConfig::default()
            },
            bridge2,
            Box::new(move |_| {
                let n = attempts_clone.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    Err("temporary startup error".to_string())
                } else {
                    Ok(fallback_slot.take().expect("lazy fallback spawn"))
                }
            }),
            Box::new(VecReportSink {
                events: Arc::clone(&reports2),
            }),
        );
        listener2.prewarm();
        assert!(reports2
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("prewarm_warning")));
        assert_eq!(
            listener2.handle_snapshot(&snap1),
            HandleOutcome::Updated {
                parent_rev: 1,
                new_rev: 2,
                branch: "main".into(),
            }
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn incremental_followup_prompt_omits_base_source_and_retries_once_with_full_source_on_hunk_miss() {
        let base_v1 = "View{\n    // UNIQUE_SENTINEL_UNCHANGED_BLOCK\n    spacing: 4\n    padding: 8\n}\n";
        let snap_hint = PreviewSnapshot {
            id: "P1".into(),
            rev: 2,
            title: "Compact Bar".into(),
            size: Some((600, 300)),
            status: "feedback".into(),
            verdict_text: Some("Increase padding to 16".into()),
            ..PreviewSnapshot::default()
        };
        let followup = build_followup_iteration_prompt(&snap_hint, 2, true);
        assert!(followup.contains("P1 v2"));
        assert!(followup.contains("Increase padding to 16"));
        assert!(followup.contains("<<<SEARCH"));
        assert!(followup.contains("annotated PNG screenshot"));
        assert!(!followup.contains("Base Splash source"));
        assert!(!followup.contains("UNIQUE_SENTINEL_UNCHANGED_BLOCK"));

        let bridge = Arc::new(MockPreviewBridge::new(base_v1));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let spawn_count = Arc::new(AtomicU64::new(0));
        let spawn_count_clone = Arc::clone(&spawn_count);

        let reply_t1 = "PLAN: Set spacing to 12.\n<<<SEARCH\n    spacing: 4\n===\n    spacing: 12\n>>>\nSUMMARY: Spacing 12".to_string();
        let reply_t2 = "PLAN: Set padding to 16.\n<<<SEARCH\n    padding: 8\n===\n    padding: 16\n>>>\nSUMMARY: Padding 16".to_string();
        let reply_t3_miss = "PLAN: Drift hunk.\n<<<SEARCH\n    nonexistent_field: 999\n===\n    padding: 24\n>>>\nSUMMARY: Drift".to_string();
        let reply_t3_retry = "PLAN: Set padding to 24.\n<<<SEARCH\n    padding: 16\n===\n    padding: 24\n>>>\nSUMMARY: Padding 24".to_string();

        let (session, session_state) = ScriptedSession::new(
            DesignEngine::AstraFast,
            vec![
                vec![
                    DesignEvent::TextDelta(reply_t1.clone()),
                    DesignEvent::Usage { input_tokens: 1000, output_tokens: 40, cached_tokens: 0 },
                    DesignEvent::TurnDone { text: reply_t1, thought: String::new() },
                ],
                vec![
                    DesignEvent::TextDelta(reply_t2.clone()),
                    DesignEvent::Usage { input_tokens: 120, output_tokens: 35, cached_tokens: 100 },
                    DesignEvent::TurnDone { text: reply_t2, thought: String::new() },
                ],
                vec![
                    DesignEvent::TextDelta(reply_t3_miss.clone()),
                    DesignEvent::Usage { input_tokens: 110, output_tokens: 30, cached_tokens: 100 },
                    DesignEvent::TurnDone { text: reply_t3_miss, thought: String::new() },
                ],
                vec![
                    DesignEvent::TextDelta(reply_t3_retry.clone()),
                    DesignEvent::Usage { input_tokens: 950, output_tokens: 35, cached_tokens: 100 },
                    DesignEvent::TurnDone { text: reply_t3_retry, thought: String::new() },
                ],
            ],
        );
        let mut slot: Option<Box<dyn DesignSession>> = Some(Box::new(session));
        let mut listener = DesignListener::new(
            ListenerConfig {
                previews: vec!["P1".into()],
                backend: DesignEngine::AstraFast,
                ..ListenerConfig::default()
            },
            bridge.clone(),
            Box::new(move |_| {
                spawn_count_clone.fetch_add(1, Ordering::Relaxed);
                Ok(slot.take().expect("single warm worker"))
            }),
            Box::new(VecReportSink {
                events: Arc::clone(&reports),
            }),
        );

        let rev_list = |n: u32| -> Vec<PreviewRevisionInfo> {
            (1..=n)
                .map(|r| PreviewRevisionInfo {
                    rev: r,
                    parent_rev: (r > 1).then_some(r - 1),
                    branch: "main".into(),
                    label: format!("v{r}"),
                })
                .collect()
        };

        // Turn 1: cold base prompt includes full Base Splash source.
        let s1 = PreviewSnapshot {
            id: "P1".into(),
            rev: 1,
            status: "feedback".into(),
            verdict_text: Some("Set spacing to 12".into()),
            verdict_ms: Some(1),
            verdict_rev: Some(1),
            revisions: rev_list(1),
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&s1),
            HandleOutcome::Updated { parent_rev: 1, new_rev: 2, branch: "main".into() }
        );

        // Turn 2: continuing tip v2 sends compact follow-up prompt WITHOUT full base source!
        let s2 = PreviewSnapshot {
            id: "P1".into(),
            rev: 2,
            status: "feedback".into(),
            verdict_text: Some("Set padding to 16".into()),
            verdict_ms: Some(2),
            verdict_rev: Some(2),
            revisions: rev_list(2),
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&s2),
            HandleOutcome::Updated { parent_rev: 2, new_rev: 3, branch: "main".into() }
        );

        // Turn 3: continuing tip v3 misses hunk once -> auto-retries ONCE with full source -> succeeds!
        let s3 = PreviewSnapshot {
            id: "P1".into(),
            rev: 3,
            status: "feedback".into(),
            verdict_text: Some("Set padding to 24".into()),
            verdict_ms: Some(3),
            verdict_rev: Some(3),
            revisions: rev_list(3),
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&s3),
            HandleOutcome::Updated { parent_rev: 3, new_rev: 4, branch: "main".into() }
        );

        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);
        let prompts = session_state.lock().unwrap().prompts.clone();
        assert_eq!(prompts.len(), 4, "3 turns + 1 automatic full-source retry");
        assert!(prompts[0].contains("UNIQUE_SENTINEL_UNCHANGED_BLOCK"), "Turn 1 must send full source");
        assert!(!prompts[1].contains("UNIQUE_SENTINEL_UNCHANGED_BLOCK"), "Turn 2 incremental prompt must omit full source");
        assert!(!prompts[2].contains("UNIQUE_SENTINEL_UNCHANGED_BLOCK"), "Turn 3 first attempt must be incremental");
        assert!(prompts[3].contains("UNIQUE_SENTINEL_UNCHANGED_BLOCK"), "Turn 3 auto-retry must include full source");
        assert!(prompts[3].contains("failed to apply"), "Turn 3 retry should explain the missed hunk");

        let st = bridge.state.lock().unwrap();
        assert_eq!(st.update_calls.len(), 3);
        assert!(st.update_calls[2].source.contains("padding: 24"));
        assert!(st
            .progress_calls
            .iter()
            .any(|(_, p)| p.note.as_deref() == Some("Refreshing full context and retrying...")));
        assert!(reports
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("retry")));
    }

    #[test]
    fn stream_milestone_parser_emits_human_readable_plan_hunk_and_applying_progress() {
        // 1. Pure parser across arbitrary chunk splits and fenced-code immunity.
        let mut parser = StreamMilestoneParser::new();
        assert!(parser.push_delta("PLA").is_empty());
        assert_eq!(
            parser.push_delta("N: Tighten sidebar tabs\n"),
            vec![ProgressMilestone {
                step: "planning".into(),
                note: "Tighten sidebar tabs".into(),
            }]
        );
        assert!(parser.push_delta("<<<SEA").is_empty());
        assert_eq!(
            parser.push_delta("RCH\n    gap: 8\n===\n    gap: 4\n>>>\n"),
            vec![ProgressMilestone {
                step: "editing".into(),
                note: "Tighten sidebar tabs · Patching edit #1...".into(),
            }]
        );
        assert_eq!(
            parser.push_delta("<<<SEARCH\n    pad: 12\n===\n    pad: 6\n>>>\nSUMMARY: Compact tabs\n"),
            vec![ProgressMilestone {
                step: "editing".into(),
                note: "Tighten sidebar tabs · Patching edit #2...".into(),
            }]
        );
        assert_eq!(parser.hunk_count(), 2);

        // Long PLAN lines are cleanly truncated to <= 96 chars (+ ellipsis).
        let mut long_parser = StreamMilestoneParser::new();
        let long_plan = format!("PLAN: {}\n", "x".repeat(140));
        let ms = long_parser.push_delta(&long_plan);
        assert_eq!(ms.len(), 1);
        assert!(ms[0].note.chars().count() <= 97);

        // 2. End-to-end progress milestone sequence through DesignListener.
        let base = "View{\n    gap: 8\n    pad: 12\n}\n";
        let bridge = Arc::new(MockPreviewBridge::new(base));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let full_reply = "PLAN: Tighten sidebar tabs\n<<<SEARCH\n    gap: 8\n===\n    gap: 4\n>>>\n<<<SEARCH\n    pad: 12\n===\n    pad: 6\n>>>\nSUMMARY: Compact tabs";
        let (session, _) = ScriptedSession::new(
            DesignEngine::AstraFast,
            vec![vec![
                DesignEvent::ThoughtDelta("Reviewing layout pins.".into()),
                DesignEvent::TextDelta("PLAN: Tighten sidebar tabs\n".into()),
                DesignEvent::TextDelta("<<<SEARCH\n    gap: 8\n===\n    gap: 4\n>>>\n".into()),
                DesignEvent::TextDelta("<<<SEARCH\n    pad: 12\n===\n    pad: 6\n>>>\n".into()),
                DesignEvent::TextDelta("SUMMARY: Compact tabs\n".into()),
                DesignEvent::TurnDone {
                    text: full_reply.into(),
                    thought: "Reviewing layout pins.".into(),
                },
            ]],
        );
        let mut slot: Option<Box<dyn DesignSession>> = Some(Box::new(session));
        let mut listener = DesignListener::new(
            ListenerConfig {
                previews: vec!["P1".into()],
                backend: DesignEngine::AstraFast,
                ..ListenerConfig::default()
            },
            bridge.clone(),
            Box::new(move |_| Ok(slot.take().unwrap())),
            Box::new(VecReportSink { events: reports }),
        );
        let snap = PreviewSnapshot {
            id: "P1".into(),
            rev: 1,
            status: "feedback".into(),
            verdict_text: Some("Tighten sidebar".into()),
            verdict_ms: Some(555),
            verdict_rev: Some(1),
            revisions: vec![PreviewRevisionInfo {
                rev: 1,
                parent_rev: None,
                branch: "main".into(),
                label: "Initial".into(),
            }],
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&snap),
            HandleOutcome::Updated { parent_rev: 1, new_rev: 2, branch: "main".into() }
        );

        let st = bridge.state.lock().unwrap();
        let noted: Vec<(&str, &str)> = st
            .progress_calls
            .iter()
            .filter_map(|(_, p)| Some((p.step.as_deref()?, p.note.as_deref()?)))
            .collect();
        assert_eq!(
            noted,
            vec![
                ("thinking", "Analyzing feedback (Astra Fast)..."),
                ("planning", "Tighten sidebar tabs"),
                ("editing", "Tighten sidebar tabs · Patching edit #1..."),
                ("editing", "Tighten sidebar tabs · Patching edit #2..."),
                ("applying", "Applying 2 surgical edit(s)..."),
            ]
        );
        // Delta-only flushes preserve existing Revising strip note/step (note: None, step: None).
        assert!(st
            .progress_calls
            .iter()
            .any(|(_, p)| p.note.is_none() && p.step.is_none() && (p.thought_delta.is_some() || p.stream_delta.is_some())));
    }

    #[test]
    fn live_edits_watcher_ignores_preexisting_files_and_detects_new_packages() {
        use crate::providers::cli::turn_dir;

        let dir = turn_dir("live-edits-watcher-test");
        std::fs::write(
            dir.join("LE-old.json"),
            r#"{"id":"LE-old","app":"town","mode":"prototype","note":"stale"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("LE-old.status.json"),
            r#"{"state":"done","note":"old"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("app-town.status.json"),
            r#"{"state":"working","note":"busy"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".hidden.json"),
            r#"{"id":"LE-hidden","mode":"prototype"}"#,
        )
        .unwrap();

        let mut watcher = LiveEditsWatcher::new(dir.clone());
        assert!(
            watcher.poll_new().is_empty(),
            "pre-existing files, status.json files, and dotfiles must be ignored at startup"
        );

        // New status & temp files must also be ignored; only LE-new.json arrives.
        std::fs::write(dir.join("LE-new.status.json"), r#"{"state":"working"}"#).unwrap();
        std::fs::write(dir.join(".LE-new.json.tmp"), r#"{"id":"LE-tmp"}"#).unwrap();
        std::fs::write(
            dir.join("LE-new.json"),
            r#"{"id":"LE-new","app":"makepad-town","window_title":"Town","mode":"prototype","note":"Design a compact inspector","annotations":[{"num":1,"x":10,"y":20,"w":120,"h":40,"widget_path":"sidebar","widget_text":"Inspector","comment":"Make tabs tighter"}],"at_ms":12345}"#,
        )
        .unwrap();

        let found = watcher.poll_new();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.id, "LE-new");
        assert!(found[0].1.is_prototype());
        assert_eq!(found[0].1.annotations.len(), 1);
        assert!(watcher.poll_new().is_empty(), "same package must not fire twice");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_edit_direct_mode_emits_queued_event_without_preview_add_or_status_write() {
        use crate::providers::cli::turn_dir;

        let dir = turn_dir("live-edit-direct-mode");
        let bridge = Arc::new(MockPreviewBridge::new("View{}"));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let spawn_count = Arc::new(AtomicU64::new(0));
        let spawn_count_clone = Arc::clone(&spawn_count);

        let mut listener = DesignListener::new(
            ListenerConfig {
                watch_live_edits: true,
                live_edits_dir: Some(dir.clone()),
                backend: DesignEngine::AstraFast,
                ..ListenerConfig::default()
            },
            bridge.clone(),
            Box::new(move |_| {
                spawn_count_clone.fetch_add(1, Ordering::Relaxed);
                panic!("live_edit mode must not spawn DesignWorker")
            }),
            Box::new(VecReportSink {
                events: Arc::clone(&reports),
            }),
        );

        // Both explicit mode="live_edit" and omitted mode default to live_edit_queued.
        let req = LiveEditRequest::parse_json(
            r#"{"id":"LE-600","app":"makepad-fab","window_title":"Fab","note":"Fix button padding","image_png":"/tmp/le600.png","annotations":[{"num":1,"x":4,"y":8,"w":40,"h":20,"widget_path":"btn","widget_text":"Run","comment":"tight"}],"at_ms":9001}"#,
        )
        .unwrap();
        assert_eq!(req.mode, "live_edit");
        assert_eq!(
            listener.handle_live_edit_request(&dir, &req),
            LiveEditOutcome::LiveEditQueued {
                id: "LE-600".into(),
            }
        );

        assert_eq!(spawn_count.load(Ordering::Relaxed), 0);
        assert!(bridge.state.lock().unwrap().add_calls.is_empty());
        assert!(
            !dir.join("LE-600.status.json").exists(),
            "live_edit mode must not create or clobber <id>.status.json"
        );
        let evs = reports.lock().unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(
            evs[0].get("event").and_then(Value::as_str),
            Some("live_edit_queued")
        );
        assert_eq!(evs[0].get("id").and_then(Value::as_str), Some("LE-600"));
        assert_eq!(evs[0].get("app").and_then(Value::as_str), Some("makepad-fab"));
        assert_eq!(
            evs[0].get("note").and_then(Value::as_str),
            Some("Fix button padding")
        );
        assert_eq!(
            evs[0].get("image_png").and_then(Value::as_str),
            Some("/tmp/le600.png")
        );
        assert_eq!(
            evs[0].get("annotations").and_then(Value::as_arr).map(<[Value]>::len),
            Some(1)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn live_edit_prototype_mode_updates_status_json_creates_preview_and_emits_report() {
        use crate::providers::cli::turn_dir;
        use crate::providers::codex_app::{CodexAppWorker, CodexEffort};

        let dir = turn_dir("live-edit-prototype-e2e");
        let png_path = dir.join("LE-501.png");
        // Valid 8-byte PNG header + IHDR chunk (960x640).
        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(PNG_MAGIC);
        fake_png.extend_from_slice(&13u32.to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&960u32.to_be_bytes());
        fake_png.extend_from_slice(&640u32.to_be_bytes());
        fake_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        std::fs::write(&png_path, &fake_png).unwrap();

        let script_path = dir.join("mock_codex_proto.sh");
        let script = r#"#!/bin/sh
seq=0
tseq=0
tid=""
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$req_id"
            ;;
        *'"method":"thread/start"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            seq=$((seq + 1))
            tid="thr-$$-$seq"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"%s"}}}\n' "$req_id" "$tid"
            ;;
        *'"method":"turn/start"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            tseq=$((tseq + 1))
            turn_id="turn-$tseq"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"turn":{"id":"%s","status":"inProgress","items":[]}}}\n' "$req_id" "$turn_id"
            case "$line" in
                *FOLLOWUP_ON_P3*)
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m2","delta":"PLAN: Tighten row gap.\\n<<<SEARCH\\n    spacing: 8\\n===\\n    spacing: 4\\n>>>\\nSUMMARY: Tighter gap"}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    ;;
                *)
                    prest=${line#*\"localImage\",\"path\":\"}
                    img_path=${prest%%\"*}
                    if [ -z "$img_path" ] || [ ! -s "$img_path" ]; then
                        printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"failed","error":{"message":"missing prototype PNG"}}}}\n' "$tid" "$turn_id"
                        continue
                    fi
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m1","delta":"TITLE: Compact Inspector Drawer\\nQUESTION: Does this drawer layout fit cleanly?\\nPLAN: Build a dark inspector drawer with aligned tabs.\\n```splash\\nuse mod.widgets.*\\nView{\\n    flow: Right\\n    align: Align{y: 0.5}\\n    spacing: 8\\n    tag: \\"proto-pid-%s-seq-%s\\"\\n}\\n```\\n"}}\n' "$tid" "$turn_id" "$$" "$seq"
                    printf '{"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"threadId":"%s","turnId":"%s","tokenUsage":{"last":{"inputTokens":410,"cachedInputTokens":100,"outputTokens":95,"reasoningOutputTokens":15,"totalTokens":505},"total":{"inputTokens":410,"cachedInputTokens":100,"outputTokens":95,"reasoningOutputTokens":15,"totalTokens":505}}}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    ;;
            esac
            ;;
    esac
done
"#;
        std::fs::write(&script_path, script).unwrap();

        let bridge = Arc::new(MockPreviewBridge::new("View{}"));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let spawn_count = Arc::new(AtomicU64::new(0));
        let spawn_count_clone = Arc::clone(&spawn_count);
        let script_clone = script_path.clone();
        let dir_clone = dir.clone();

        let mut listener = DesignListener::new(
            ListenerConfig {
                watch_all: true,
                watch_live_edits: true,
                live_edits_dir: Some(dir.clone()),
                backend: DesignEngine::AstraFast,
                ..ListenerConfig::default()
            },
            bridge.clone(),
            Box::new(move |engine| {
                spawn_count_clone.fetch_add(1, Ordering::Relaxed);
                let codex = CodexAppWorker::start_with_command(
                    PathBuf::from("/bin/sh"),
                    vec![script_clone.to_string_lossy().into_owned()],
                    dir_clone.clone(),
                    engine.codex_effort().unwrap_or(CodexEffort::Low),
                )?;
                Ok(Box::new(DesignWorker::from_codex(engine, codex)))
            }),
            Box::new(VecReportSink {
                events: Arc::clone(&reports),
            }),
        );
        listener.prewarm();

        let req = LiveEditRequest {
            id: "LE-501".into(),
            app: "makepad-town".into(),
            window_title: "Makepad Town".into(),
            source: "shift_f10".into(),
            mode: "prototype".into(),
            note: "Design a compact inspector drawer".into(),
            image_png: png_path.to_string_lossy().into_owned(),
            annotations: vec![PreviewAnnotationInfo {
                num: 1,
                x: 20.0,
                y: 30.0,
                w: 180.0,
                h: 60.0,
                widget_path: "inspector.header".into(),
                widget_text: "Inspector".into(),
                comment: "Make header compact".into(),
            }],
            at_ms: 1700000000000,
        };

        assert_eq!(
            listener.handle_live_edit_request(&dir, &req),
            LiveEditOutcome::PrototypeCreated {
                preview_id: "P3".into(),
                title: "Compact Inspector Drawer".into(),
            }
        );

        // Verify atomic LE-501.status.json reached `done` with exact pill message.
        let status_text = std::fs::read_to_string(dir.join("LE-501.status.json")).unwrap();
        let status_v = json::parse_depth(status_text.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
        assert_eq!(status_v.get("state").and_then(Value::as_str), Some("done"));
        assert_eq!(status_v.get("mode").and_then(Value::as_str), Some("prototype"));
        assert_eq!(
            status_v.get("note").and_then(Value::as_str),
            Some("Prototype P3 ready in Town")
        );
        assert!(status_v.get("started_ms").and_then(Value::as_u64).unwrap_or(0) > 0);
        assert!(status_v.get("at_ms").and_then(Value::as_u64).unwrap_or(0) > 0);

        // Verify `devhub preview add` received expected title, question, size, and Splash source.
        {
            let st = bridge.state.lock().unwrap();
            assert_eq!(st.add_calls.len(), 1);
            assert_eq!(st.add_calls[0].from, "astra-fast");
            assert_eq!(st.add_calls[0].title, "Compact Inspector Drawer");
            assert_eq!(
                st.add_calls[0].question,
                "Does this drawer layout fit cleanly?"
            );
            assert_eq!(st.add_calls[0].size, Some((960, 640)));
            assert!(st.add_calls[0].source.contains("align: Align{y: 0.5}"));
        }

        // Verify NDJSON `prototype_created` event reported back to main.
        {
            let evs = reports.lock().unwrap();
            let created = evs
                .iter()
                .find(|v| v.get("event").and_then(Value::as_str) == Some("prototype_created"))
                .expect("prototype_created NDJSON event");
            assert_eq!(
                created.get("live_edit_id").and_then(Value::as_str),
                Some("LE-501")
            );
            assert_eq!(created.get("preview_id").and_then(Value::as_str), Some("P3"));
            assert_eq!(
                created.get("app").and_then(Value::as_str),
                Some("makepad-town")
            );
            assert_eq!(
                created.get("title").and_then(Value::as_str),
                Some("Compact Inspector Drawer")
            );
            assert_eq!(
                created.get("input_tokens").and_then(Value::as_u64),
                Some(410)
            );
            assert_eq!(
                created.get("output_tokens").and_then(Value::as_u64),
                Some(95)
            );
        }

        // Immediate follow-up feedback on P3 v1 reuses the exact same warm thread (0 respawns!).
        let followup_snap = PreviewSnapshot {
            id: "P3".into(),
            rev: 1,
            title: "Compact Inspector Drawer".into(),
            status: "feedback".into(),
            verdict_text: Some("FOLLOWUP_ON_P3 tighten gap".into()),
            verdict_ms: Some(9999),
            verdict_rev: Some(1),
            revisions: vec![PreviewRevisionInfo {
                rev: 1,
                parent_rev: None,
                branch: "main".into(),
                label: "Initial".into(),
            }],
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&followup_snap),
            HandleOutcome::Updated {
                parent_rev: 1,
                new_rev: 2,
                branch: "main".into(),
            }
        );
        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);
        assert!(bridge.state.lock().unwrap().update_calls[0]
            .source
            .contains("spacing: 4"));

        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct MockDesignBridgeState {
        progress_calls: Vec<(String, ProgressUpdate)>,
        push_calls: Vec<DesignPushRequest>,
        fail_calls: Vec<(String, String)>,
        next_push_num: u32,
    }

    struct MockDesignBridge {
        state: Mutex<MockDesignBridgeState>,
    }

    impl MockDesignBridge {
        fn new() -> Self {
            Self {
                state: Mutex::new(MockDesignBridgeState {
                    progress_calls: Vec::new(),
                    push_calls: Vec::new(),
                    fail_calls: Vec::new(),
                    next_push_num: 1,
                }),
            }
        }
    }

    impl DesignBridge for MockDesignBridge {
        fn list(&self) -> Result<Vec<DesignWaitItem>, String> {
            Ok(Vec::new())
        }

        fn show(&self, id: &str) -> Result<DesignWaitItem, String> {
            Err(format!("no design item {id}"))
        }

        fn wait(
            &self,
            _kind: &str,
            _since_id: Option<&str>,
            _timeout_secs: Option<u64>,
        ) -> Result<DesignWaitItem, String> {
            Err("design wait timed out".to_string())
        }

        fn progress(&self, job_id: &str, update: &ProgressUpdate) -> Result<(), String> {
            self.state
                .lock()
                .unwrap()
                .progress_calls
                .push((job_id.to_string(), update.clone()));
            Ok(())
        }

        fn push(&self, req: &DesignPushRequest) -> Result<String, String> {
            let mut st = self.state.lock().unwrap();
            let pid = format!("DP-{}", st.next_push_num);
            st.next_push_num += 1;
            st.push_calls.push(req.clone());
            Ok(pid)
        }

        fn fail(&self, job_id: &str, error: &str) -> Result<(), String> {
            self.state
                .lock()
                .unwrap()
                .fail_calls
                .push((job_id.to_string(), error.to_string()));
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn coop_design_edit_turn_streams_milestones_pushes_patch_and_passes_final_through() {
        use crate::providers::cli::turn_dir;
        use crate::providers::codex_app::{CodexAppWorker, CodexEffort};

        let dir = turn_dir("coop-design-e2e");
        let base_v1_path = dir.join("DE-1-base.splash");
        let base_v1 = "View{\n    // COOP_SENTINEL_BLOCK\n    flow: Right\n    spacing: 8\n    padding: 12\n}\n";
        std::fs::write(&base_v1_path, base_v1).unwrap();

        let png_path = dir.join("DE-1.png");
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\ncoop-annotated-shot").unwrap();

        let script_path = dir.join("mock_codex_coop.sh");
        let script = r#"#!/bin/sh
seq=0
tseq=0
tid=""
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$req_id"
            ;;
        *'"method":"thread/start"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            seq=$((seq + 1))
            tid="thr-$$-$seq"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"%s"}}}\n' "$req_id" "$tid"
            ;;
        *'"method":"turn/start"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            tseq=$((tseq + 1))
            turn_id="turn-$tseq"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"turn":{"id":"%s","status":"inProgress","items":[]}}}\n' "$req_id" "$turn_id"
            case "$line" in
                *COOP_TURN2*)
                    case "$line" in
                        *COOP_SENTINEL_BLOCK*)
                            printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"failed","error":{"message":"turn 2 should omit full base source"}}}}\n' "$tid" "$turn_id"
                            continue
                            ;;
                    esac
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m2","delta":"PLAN: Increase padding to 20.\\n<<<SEARCH\\n    padding: 12\\n===\\n    padding: 20\\n>>>\\nSUMMARY: Padding 20"}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    ;;
                *)
                    prest=${line#*\"localImage\",\"path\":\"}
                    img_path=${prest%%\"*}
                    if [ -z "$img_path" ] || [ ! -s "$img_path" ]; then
                        printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"failed","error":{"message":"missing coop PNG"}}}}\n' "$tid" "$turn_id"
                        continue
                    fi
                    printf '{"jsonrpc":"2.0","method":"item/reasoning/summaryTextDelta","params":{"threadId":"%s","turnId":"%s","itemId":"r1","summaryIndex":0,"delta":"Inspecting coop pin #1."}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m1","delta":"PLAN: Align row and tighten spacing.\\n<<<SEARCH\\n    flow: Right\\n    spacing: 8\\n===\\n    flow: Right\\n    align: Align{y: 0.5}\\n    spacing: 4\\n>>>\\nSUMMARY: Align row spacing"}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"threadId":"%s","turnId":"%s","tokenUsage":{"last":{"inputTokens":260,"cachedInputTokens":110,"outputTokens":55,"reasoningOutputTokens":10,"totalTokens":315},"total":{"inputTokens":260,"cachedInputTokens":110,"outputTokens":55,"reasoningOutputTokens":10,"totalTokens":315}}}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    ;;
            esac
            ;;
    esac
done
"#;
        std::fs::write(&script_path, script).unwrap();

        let preview_bridge = Arc::new(MockPreviewBridge::new("View{}"));
        let design_bridge = Arc::new(MockDesignBridge::new());
        let reports = Arc::new(Mutex::new(Vec::new()));
        let spawn_count = Arc::new(AtomicU64::new(0));
        let spawn_count_clone = Arc::clone(&spawn_count);
        let script_clone = script_path.clone();
        let dir_clone = dir.clone();

        let mut listener = DesignListener::new(
            ListenerConfig {
                watch_designs: true,
                backend: DesignEngine::AstraFast,
                ..ListenerConfig::default()
            },
            preview_bridge,
            Box::new(move |engine| {
                spawn_count_clone.fetch_add(1, Ordering::Relaxed);
                let codex = CodexAppWorker::start_with_command(
                    PathBuf::from("/bin/sh"),
                    vec![script_clone.to_string_lossy().into_owned()],
                    dir_clone.clone(),
                    engine.codex_effort().unwrap_or(CodexEffort::Low),
                )?;
                Ok(Box::new(DesignWorker::from_codex(engine, codex)))
            }),
            Box::new(VecReportSink {
                events: Arc::clone(&reports),
            }),
        )
        .with_design_bridge(design_bridge.clone());
        listener.prewarm();

        // Turn 1: Co-op Design edit job DE-1 (parsed from exact devhub design wait JSON format).
        let wait_json = json::obj(vec![
            ("kind", json::s("edit")),
            (
                "job",
                json::obj(vec![
                    ("job_id", json::s("DE-1")),
                    ("town_id", json::s("town-aa")),
                    ("design_id", json::s("design-bb")),
                    ("base_rev_id", json::s("rev-1")),
                    ("base_rev_num", Value::Int(1)),
                    ("target_branch", json::s("bob/alt-1")),
                    ("title", json::s("Header Bar")),
                    ("prompt", json::s("Align row and tighten spacing")),
                    ("local_seat", json::s("seat-bob")),
                    ("size", json::s("640x360")),
                    (
                        "base_source_file",
                        json::s(base_v1_path.to_string_lossy().into_owned()),
                    ),
                    (
                        "image_png",
                        json::s(png_path.to_string_lossy().into_owned()),
                    ),
                    ("status", json::s("queued")),
                    ("created_ms", Value::Int(1000)),
                ]),
            ),
        ])
        .to_json();
        let item1 = DesignWaitItem::parse_json_line(&wait_json).unwrap();
        assert_eq!(
            listener.handle_design_item(&item1),
            DesignHandleOutcome::Pushed {
                job_id: "DE-1".into(),
                push_id: "DP-1".into(),
            }
        );

        // Duplicate DE-1 is skipped cleanly.
        assert_eq!(
            listener.handle_design_item(&item1),
            DesignHandleOutcome::Skipped
        );

        // Turn 2: continuing tip DE-2 on same (design-bb, bob/alt-1) at base_rev_num=2
        // reuses the same warm thread incrementally (no full base source resent, 0 respawns!).
        let base_v2_path = dir.join("DE-2-base.splash");
        let pushed_v1 = design_bridge.state.lock().unwrap().push_calls[0].source.clone();
        std::fs::write(&base_v2_path, &pushed_v1).unwrap();
        let item2 = DesignWaitItem::Edit(DesignJobInfo {
            job_id: "DE-2".into(),
            town_id: "town-aa".into(),
            design_id: "design-bb".into(),
            base_rev_id: "rev-2".into(),
            base_rev_num: 2,
            target_branch: "bob/alt-1".into(),
            title: "Header Bar".into(),
            prompt: "COOP_TURN2 increase padding".into(),
            local_seat: "seat-bob".into(),
            size: Some((640, 360)),
            base_source_file: Some(base_v2_path.to_string_lossy().into_owned()),
            status: "queued".into(),
            ..DesignJobInfo::default()
        });
        assert_eq!(
            listener.handle_design_item(&item2),
            DesignHandleOutcome::Pushed {
                job_id: "DE-2".into(),
                push_id: "DP-2".into(),
            }
        );

        // Owner final submission DF-1 passes through as NDJSON without calling push or fail.
        let final_json = json::obj(vec![
            ("kind", json::s("final")),
            (
                "final",
                json::obj(vec![
                    ("submit_id", json::s("DF-1")),
                    ("town_id", json::s("town-aa")),
                    ("design_id", json::s("design-bb")),
                    ("rev_id", json::s("rev-3")),
                    ("rev_num", Value::Int(3)),
                    ("branch", json::s("bob/alt-1")),
                    ("owner_seat", json::s("seat-alice")),
                    ("local_seat", json::s("seat-alice")),
                    ("title", json::s("Header Bar")),
                    ("note", json::s("Ship this to Rust")),
                    ("source_file", json::s("/tmp/DF-1.splash")),
                    ("image_png", json::s("/tmp/DF-1.png")),
                    ("at_ms", Value::Int(5555)),
                ]),
            ),
        ])
        .to_json();
        let final_item = DesignWaitItem::parse_json_line(&final_json).unwrap();
        assert_eq!(
            listener.handle_design_item(&final_item),
            DesignHandleOutcome::FinalSubmitted {
                submit_id: "DF-1".into(),
            }
        );
        // Duplicate DF-1 is skipped cleanly.
        assert_eq!(
            listener.handle_design_item(&final_item),
            DesignHandleOutcome::Skipped
        );

        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);

        {
            let st = design_bridge.state.lock().unwrap();
            assert!(st.fail_calls.is_empty());
            assert_eq!(st.push_calls.len(), 2);
            assert_eq!(st.push_calls[0].job_id, "DE-1");
            assert_eq!(st.push_calls[0].label, "Align row spacing");
            assert_eq!(st.push_calls[0].engine, "Astra Fast");
            assert_eq!(st.push_calls[0].size, Some((640, 360)));
            assert!(st.push_calls[0].source.contains("align: Align{y: 0.5}"));
            assert!(st.push_calls[1].source.contains("padding: 20"));

            let de1_notes: Vec<(&str, &str)> = st
                .progress_calls
                .iter()
                .filter(|(id, _)| id == "DE-1")
                .filter_map(|(_, p)| Some((p.step.as_deref()?, p.note.as_deref()?)))
                .collect();
            assert_eq!(
                de1_notes,
                vec![
                    ("thinking", "Analyzing feedback (Astra Fast)..."),
                    ("planning", "Align row and tighten spacing."),
                    ("editing", "Align row and tighten spacing. · Patching edit #1..."),
                    ("applying", "Applying 1 surgical edit(s)..."),
                ]
            );
        }

        let evs = reports.lock().unwrap();
        let pushed1 = evs
            .iter()
            .find(|v| {
                v.get("event").and_then(Value::as_str) == Some("design_pushed")
                    && v.get("req_id").and_then(Value::as_str) == Some("DE-1")
            })
            .expect("design_pushed NDJSON event");
        assert_eq!(pushed1.get("push_id").and_then(Value::as_str), Some("DP-1"));
        assert_eq!(pushed1.get("branch").and_then(Value::as_str), Some("bob/alt-1"));
        assert_eq!(pushed1.get("input_tokens").and_then(Value::as_u64), Some(260));
        assert_eq!(pushed1.get("output_tokens").and_then(Value::as_u64), Some(55));

        let final_ev = evs
            .iter()
            .find(|v| v.get("event").and_then(Value::as_str) == Some("design_final_submitted"))
            .expect("design_final_submitted NDJSON event");
        assert_eq!(final_ev.get("final_id").and_then(Value::as_str), Some("DF-1"));
        assert_eq!(final_ev.get("design_id").and_then(Value::as_str), Some("design-bb"));
        assert_eq!(final_ev.get("town_id").and_then(Value::as_str), Some("town-aa"));
        assert_eq!(final_ev.get("rev_id").and_then(Value::as_str), Some("rev-3"));
        assert_eq!(final_ev.get("source_path").and_then(Value::as_str), Some("/tmp/DF-1.splash"));
        assert_eq!(final_ev.get("owner_seat").and_then(Value::as_str), Some("seat-alice"));

        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn coop_design_malformed_splash_calls_design_fail_and_emits_error() {
        let preview_bridge = Arc::new(MockPreviewBridge::new("View{}"));
        let design_bridge = Arc::new(MockDesignBridge::new());
        let reports = Arc::new(Mutex::new(Vec::new()));

        let broken = "```splash\nView{ broken\n```".to_string();
        let (session, _) = ScriptedSession::new(
            DesignEngine::AstraFast,
            vec![vec![
                DesignEvent::TextDelta(broken.clone()),
                DesignEvent::TurnDone {
                    text: broken,
                    thought: String::new(),
                },
            ]],
        );
        let mut slot: Option<Box<dyn DesignSession>> = Some(Box::new(session));

        let mut listener = DesignListener::new(
            ListenerConfig {
                watch_designs: true,
                backend: DesignEngine::AstraFast,
                ..ListenerConfig::default()
            },
            preview_bridge,
            Box::new(move |_| Ok(slot.take().unwrap())),
            Box::new(VecReportSink {
                events: Arc::clone(&reports),
            }),
        )
        .with_design_bridge(design_bridge.clone());

        let item = DesignWaitItem::Edit(DesignJobInfo {
            job_id: "DE-9".into(),
            town_id: "town-aa".into(),
            design_id: "design-zz".into(),
            base_rev_id: "rev-1".into(),
            base_rev_num: 1,
            target_branch: "main".into(),
            title: "Broken Test".into(),
            prompt: "Do something".into(),
            inline_source: Some("View{ spacing: 4 }".into()),
            status: "queued".into(),
            ..DesignJobInfo::default()
        });
        assert!(matches!(
            listener.handle_design_item(&item),
            DesignHandleOutcome::Failed(_)
        ));

        let st = design_bridge.state.lock().unwrap();
        assert!(st.push_calls.is_empty(), "broken splash must never call design push");
        assert_eq!(st.fail_calls.len(), 1);
        assert_eq!(st.fail_calls[0].0, "DE-9");
        assert!(
            st.fail_calls[0].1.contains("unbalanced delimiter"),
            "{:?}",
            st.fail_calls[0]
        );
        assert!(reports
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("error")
                && v.get("req_id").and_then(Value::as_str) == Some("DE-9")));
    }

    #[test]
    fn sanitize_or_validate_splash_rewrites_root_height_fill_preserving_children() {
        let input = "\
use mod.widgets.*

let CARD_PAD = helper(1)
let HelperRow = View{
    width: Fill
    height: Fill
}

View{
    // height: Fill inside comment must stay untouched
    width: Fill
    height: Fill
    flow: Down
    body: View{
        width: Fill
        height: Fill
        sidebar: RoundedView{
            width: 240
            height: Fill
            note: Label{ text: \"height: Fill inside string\" }
        }
    }
}
";
        // With explicit target viewport size -> rewrites ONLY root height: Fill -> height: 720.
        let fixed = sanitize_or_validate_splash(input, Some((1066, 720))).unwrap();
        assert_eq!(
            fixed.fixes,
            vec!["rewrote root height: Fill -> height: 720".to_string()]
        );
        assert!(fixed.source.contains("View{\n    // height: Fill inside comment must stay untouched\n    width: Fill\n    height: 720\n    flow: Down"));
        assert!(fixed.source.contains("let HelperRow = View{\n    width: Fill\n    height: Fill\n}"));
        assert!(fixed.source.contains("body: View{\n        width: Fill\n        height: Fill"));
        assert!(fixed.source.contains("sidebar: RoundedView{\n            width: 240\n            height: Fill"));
        assert!(fixed.source.contains("text: \"height: Fill inside string\""));

        // With no target viewport size -> rewrites ONLY root height: Fill -> height: Fit.
        let fit = sanitize_or_validate_splash(input, None).unwrap();
        assert_eq!(
            fit.fixes,
            vec!["rewrote root height: Fill -> height: Fit".to_string()]
        );
        assert!(fit.source.contains("width: Fill\n    height: Fit\n    flow: Down"));
        assert!(fit.source.contains("body: View{\n        width: Fill\n        height: Fill"));
        assert!(fit.source.contains("sidebar: RoundedView{\n            width: 240\n            height: Fill"));

        // Compact single-line root with inner child `height: Fill`.
        let inline = "View{ width: Fill height: Fill child: View{ width: Fill height: Fill } }";
        let inline_fixed = sanitize_or_validate_splash(inline, Some((900, 600))).unwrap();
        assert_eq!(
            inline_fixed.source,
            "View{ width: Fill height: 600 child: View{ width: Fill height: Fill } }"
        );
    }

    #[test]
    fn sanitize_or_validate_splash_fixes_draw_bg_radius_and_draw_text_wrap() {
        let input = "\
use mod.widgets.*

View{
    width: Fill
    height: Fit
    card: RoundedView{
        width: Fill
        height: Fit
        draw_bg.radius: 8
        // draw_bg.radius: 99 in comment stays untouched
        title: Label{
            width: Fill
            draw_text.wrap: Words
            text: \"draw_bg.radius: 4 and draw_text.wrap: Words\"
        }
        already_wrapped_before: Label{
            width: Fill
            flow: Right{wrap: true}
            draw_text.wrap: Words
            text: \"Already has flow before\"
        }
        already_wrapped_after: Label{
            width: Fill
            draw_text.wrap: Words
            flow: Right{wrap: true}
            text: \"Already has flow after\"
        }
        inline_wrapped: Label{ flow: Right{wrap: true} draw_text.wrap: Words text: \"Inline\" }
    }
}
";
        let res = sanitize_or_validate_splash(input, Some((1066, 720))).unwrap();
        assert!(
            res.fixes.iter().any(|f| f.contains("draw_bg.radius -> draw_bg.border_radius")),
            "{:?}",
            res.fixes
        );
        assert!(
            res.fixes.iter().any(|f| f.contains("draw_text.wrap: Words -> flow: Right{wrap: true}")),
            "{:?}",
            res.fixes
        );
        assert!(
            res.fixes.iter().any(|f| f.contains("stripped redundant draw_text.wrap: Words")),
            "{:?}",
            res.fixes
        );
        assert!(res.source.contains("draw_bg.border_radius: 8"));
        assert!(res.source.contains("// draw_bg.radius: 99 in comment stays untouched"));
        assert!(res.source.contains("text: \"draw_bg.radius: 4 and draw_text.wrap: Words\""));
        assert!(res.source.contains("title: Label{\n            width: Fill\n            flow: Right{wrap: true}\n            text:"));
        assert!(res.source.contains("already_wrapped_before: Label{\n            width: Fill\n            flow: Right{wrap: true}\n            text: \"Already has flow before\""));
        assert!(res.source.contains("already_wrapped_after: Label{\n            width: Fill\n            flow: Right{wrap: true}\n            text: \"Already has flow after\""));
        assert!(res.source.contains("inline_wrapped: Label{ flow: Right{wrap: true} text: \"Inline\" }"));
        // Only the string literal should still mention `draw_text.wrap: Words`.
        assert_eq!(res.source.matches("draw_text.wrap: Words").count(), 1);
        assert_eq!(res.source.matches("flow: Right{wrap: true}").count(), 4);
    }

    #[test]
    fn sanitize_or_validate_splash_leaves_valid_splash_byte_identical() {
        let valid = "\
use mod.widgets.*

let SURFACE = #1f232b

View{
    width: Fill
    height: 720
    flow: Down
    spacing: 12
    padding: 16
    card: RoundedView{
        width: Fill
        height: Fill
        draw_bg.color: SURFACE
        draw_bg.border_radius: 8.0
        header: View{
            width: Fill
            height: Fit
            flow: Right
            align: Align{y: 0.5}
            title: Label{
                width: Fill
                flow: Right{wrap: true}
                text: \"Valid Splash stays byte-identical\"
            }
            btn: ButtonFlat{
                margin: Inset{}
                text: \"Apply\"
            }
        }
    }
}
";
        let res = sanitize_or_validate_splash(valid, Some((1066, 720))).unwrap();
        assert!(res.fixes.is_empty(), "expected no fixes, got {:?}", res.fixes);
        assert_eq!(res.source, valid);
    }

    #[test]
    fn prompts_enforce_root_height_splash_properties_and_search_context() {
        let live_req = LiveEditRequest {
            id: "LE-42".into(),
            mode: "prototype".into(),
            app: "town".into(),
            window_title: "Town".into(),
            note: "Design compact inspector".into(),
            ..LiveEditRequest::default()
        };
        let proto_prompt = build_new_prototype_prompt_with_size(&live_req, true, Some((1066, 720)));
        assert!(proto_prompt.contains("1066x720"));
        assert!(proto_prompt.contains("height: Fit"));
        assert!(proto_prompt.contains("height: 720"));
        assert!(proto_prompt.contains("NEVER"));
        assert!(proto_prompt.contains("height: Fill"));
        assert!(proto_prompt.contains("draw_bg.border_radius"));
        assert!(proto_prompt.contains("draw_bg.radius"));
        assert!(proto_prompt.contains("flow: Right{wrap: true}"));
        assert!(proto_prompt.contains("draw_text.wrap: Words"));
        assert!(proto_prompt.contains("Align{x: 0.5 y: 0.5}"));
        assert!(proto_prompt.contains("margin: Inset{}"));
        assert!(proto_prompt.contains("#rrggbb"));

        let snap = PreviewSnapshot {
            id: "P4".into(),
            rev: 2,
            title: "Inspector".into(),
            size: Some((1066, 720)),
            status: "feedback".into(),
            verdict_text: Some("Tighten header".into()),
            compile_errors: vec!["unknown property".into()],
            ..PreviewSnapshot::default()
        };
        let iter_prompt = build_iteration_prompt(&snap, 2, "View{ height: 720 }", false);
        assert!(iter_prompt.contains("ROOT `View` RULE"));
        assert!(iter_prompt.contains("draw_bg.border_radius"));
        assert!(iter_prompt.contains("flow: Right{wrap: true}"));
        assert!(iter_prompt.contains("3-5 unique surrounding lines"));
        assert!(iter_prompt.contains("never a generic single line like `height: Fill` or `flow: Down`"));

        let followup_prompt = build_followup_iteration_prompt(&snap, 2, false);
        assert!(followup_prompt.contains("3-5 unique surrounding lines"));
        assert!(followup_prompt.contains("draw_bg.border_radius"));
        assert!(followup_prompt.contains("flow: Right{wrap: true}"));
        assert!(!followup_prompt.contains("Base Splash source"));

        let heal_prompt = build_compile_heal_prompt(&snap, "View{ height: 720 }");
        assert!(heal_prompt.contains("3-5 unique surrounding lines"));
        assert!(heal_prompt.contains("draw_bg.border_radius"));
        assert!(heal_prompt.contains("flow: Right{wrap: true}"));
    }

    #[test]
    fn ambiguous_search_retries_with_disambiguated_hunk_and_only_accepts_full_file_after_two_failures() {
        // 6 occurrences of `height: Fill`: 1 on root + 5 on inner panes.
        let base = "\
use mod.widgets.*

View{
    width: Fill
    height: Fill
    flow: Down
    pane1: RoundedView{
        width: Fill
        height: Fill
        draw_bg.color: #1f232b
    }
    pane2: View{
        width: Fill
        height: Fill
        lbl: Label{
            width: Fill
            text: \"Pane 2\"
        }
    }
    pane3: View{ width: Fill height: Fill }
    pane4: View{ width: Fill height: Fill }
    pane5: View{ width: Fill height: Fill }
}
";

        // 1. Direct check on error text: must report exact match count (6) and context guidance.
        let ambiguous_reply = "PLAN: Change pane1.\n<<<SEARCH\nheight: Fill\n===\nheight: 300\n>>>\nSUMMARY: Resize pane1";
        let err = extract_and_validate_splash(ambiguous_reply, base).unwrap_err();
        assert!(err.contains("ambiguous <<<SEARCH"), "{err}");
        assert!(err.contains("matched 6 locations"), "{err}");
        assert!(err.contains("add 3-5 unique surrounding lines"), "{err}");

        // 2. Scenario A: Ambiguous Attempt 1 -> 1-shot disambiguated <<<SEARCH retry succeeds on Attempt 2
        //    WITHOUT requesting a full-file rewrite, AND sanitizer catches root height: Fill,
        //    draw_bg.radius, and draw_text.wrap: Words before preview update!
        let disambiguated_reply = "\
PLAN: Style pane1 and wrap pane2 label.
<<<SEARCH
    pane1: RoundedView{
        width: Fill
        height: Fill
        draw_bg.color: #1f232b
    }
===
    pane1: RoundedView{
        width: Fill
        height: Fill
        draw_bg.color: #252b36
        draw_bg.radius: 8
    }
>>>
<<<SEARCH
        lbl: Label{
            width: Fill
            text: \"Pane 2\"
        }
===
        lbl: Label{
            width: Fill
            draw_text.wrap: Words
            text: \"Pane 2 updated\"
        }
>>>
SUMMARY: Style pane1 and wrap label";

        // Scenario B: Attempt 1 ambiguous -> Attempt 2 STILL ambiguous -> ONLY after 2 failures
        // does Attempt 3 ask for and accept a full ```splash``` block!
        let second_ambiguous_reply = "PLAN: Still too short.\n<<<SEARCH\nwidth: Fill\n===\nwidth: 900\n>>>\nSUMMARY: Too short";
        let full_fallback_reply = "PLAN: Full update.\n```splash\nuse mod.widgets.*\nView{\n    width: Fill\n    height: 720\n    flow: Down\n    done: Label{ text: \"Fallback OK\" }\n}\n```\nSUMMARY: Full fallback";

        let bridge = Arc::new(MockPreviewBridge::new(base));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let (session, session_state) = ScriptedSession::new(
            DesignEngine::AstraFast,
            vec![
                // Scenario A Attempt 1 (ambiguous)
                vec![
                    DesignEvent::TextDelta(ambiguous_reply.to_string()),
                    DesignEvent::TurnDone {
                        text: ambiguous_reply.to_string(),
                        thought: String::new(),
                    },
                ],
                // Scenario A Attempt 2 (disambiguated <<<SEARCH succeeds!)
                vec![
                    DesignEvent::TextDelta(disambiguated_reply.to_string()),
                    DesignEvent::TurnDone {
                        text: disambiguated_reply.to_string(),
                        thought: String::new(),
                    },
                ],
                // Scenario B Attempt 1 (ambiguous)
                vec![
                    DesignEvent::TextDelta(ambiguous_reply.to_string()),
                    DesignEvent::TurnDone {
                        text: ambiguous_reply.to_string(),
                        thought: String::new(),
                    },
                ],
                // Scenario B Attempt 2 (still ambiguous -> 2nd failure!)
                vec![
                    DesignEvent::TextDelta(second_ambiguous_reply.to_string()),
                    DesignEvent::TurnDone {
                        text: second_ambiguous_reply.to_string(),
                        thought: String::new(),
                    },
                ],
                // Scenario B Attempt 3 (full-file fallback after 2 failures!)
                vec![
                    DesignEvent::TextDelta(full_fallback_reply.to_string()),
                    DesignEvent::TurnDone {
                        text: full_fallback_reply.to_string(),
                        thought: String::new(),
                    },
                ],
            ],
        );
        let mut slot: Option<Box<dyn DesignSession>> = Some(Box::new(session));
        let mut listener = DesignListener::new(
            ListenerConfig {
                previews: vec!["P1".into()],
                backend: DesignEngine::AstraFast,
                ..ListenerConfig::default()
            },
            bridge.clone(),
            Box::new(move |_| Ok(slot.take().expect("single warm worker"))),
            Box::new(VecReportSink {
                events: Arc::clone(&reports),
            }),
        );

        let snap1 = PreviewSnapshot {
            id: "P1".into(),
            rev: 1,
            size: Some((1066, 720)),
            status: "feedback".into(),
            verdict_text: Some("Style pane1 and wrap pane2".into()),
            verdict_ms: Some(10),
            verdict_rev: Some(1),
            revisions: vec![PreviewRevisionInfo {
                rev: 1,
                parent_rev: None,
                branch: "main".into(),
                label: "v1".into(),
            }],
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&snap1),
            HandleOutcome::Updated {
                parent_rev: 1,
                new_rev: 2,
                branch: "main".into(),
            }
        );

        // Scenario B on v2 (now 5 child `height: Fill` left -> still ambiguous twice -> falls back on Attempt 3!)
        let snap2 = PreviewSnapshot {
            id: "P1".into(),
            rev: 2,
            size: Some((1066, 720)),
            status: "feedback".into(),
            verdict_text: Some("Replace layout".into()),
            verdict_ms: Some(20),
            verdict_rev: Some(2),
            revisions: vec![
                PreviewRevisionInfo {
                    rev: 1,
                    parent_rev: None,
                    branch: "main".into(),
                    label: "v1".into(),
                },
                PreviewRevisionInfo {
                    rev: 2,
                    parent_rev: Some(1),
                    branch: "main".into(),
                    label: "v2".into(),
                },
            ],
            ..PreviewSnapshot::default()
        };
        assert_eq!(
            listener.handle_snapshot(&snap2),
            HandleOutcome::Updated {
                parent_rev: 2,
                new_rev: 3,
                branch: "main".into(),
            }
        );

        let prompts = session_state.lock().unwrap().prompts.clone();
        assert_eq!(prompts.len(), 5, "Scenario A (2 prompts) + Scenario B (3 prompts)");

        // Scenario A Attempt 2 retry prompt: quotes exact error & forbids full-file rewrite!
        assert!(prompts[1].contains("matched 6 locations"), "{}", prompts[1]);
        assert!(prompts[1].contains("Do NOT rewrite the whole file"), "{}", prompts[1]);
        assert!(prompts[1].contains("3-5 unique surrounding lines"), "{}", prompts[1]);
        assert!(!prompts[1].contains("Base Splash source"), "{}", prompts[1]);

        // Scenario B Attempt 2 forbids full-file; Attempt 3 (after 2 failures) asks for full Splash!
        assert!(prompts[3].contains("Do NOT rewrite the whole file"), "{}", prompts[3]);
        assert!(prompts[4].contains("second <<<SEARCH patch also failed"), "{}", prompts[4]);
        assert!(prompts[4].contains("complete updated"), "{}", prompts[4]);

        let st = bridge.state.lock().unwrap();
        assert_eq!(st.update_calls.len(), 2);
        // Scenario A published source was sanitized before preview update!
        let v2_src = &st.update_calls[0].source;
        assert!(v2_src.contains("View{\n    width: Fill\n    height: 720\n    flow: Down"), "{v2_src}");
        assert_eq!(v2_src.matches("height: Fill").count(), 5, "all 5 child height: Fill must remain untouched: {v2_src}");
        assert!(v2_src.contains("draw_bg.border_radius: 8"), "{v2_src}");
        assert!(!v2_src.contains("draw_bg.radius:"), "{v2_src}");
        assert!(v2_src.contains("flow: Right{wrap: true}"), "{v2_src}");
        assert!(!v2_src.contains("draw_text.wrap: Words"), "{v2_src}");

        // Scenario B published fallback cleanly!
        assert!(st.update_calls[1].source.contains("Fallback OK"));

        // Diagnostic event emitted when sanitizer applied fixes.
        assert!(reports
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("splash_sanitized")));
    }

    #[test]
    fn sanitize_or_validate_splash_rewrites_bare_view_with_draw_bg_color() {
        // A lone hairline: bare `View` with only `draw_bg.color` -> `SolidView`.
        let res = sanitize_or_validate_splash("View{ height: 1 width: Fill draw_bg.color: #262e3b }", None).unwrap();
        assert_eq!(res.source, "SolidView{ height: 1 width: Fill draw_bg.color: #262e3b }");
        assert_eq!(res.fixes, vec!["rewrote bare View with draw_bg.color -> SolidView".to_string()]);

        // Any other `draw_bg` property (radius, border) -> `RoundedView`.
        let res = sanitize_or_validate_splash("View{ draw_bg.color: #111 draw_bg.border_radius: 6.0 }", None).unwrap();
        assert_eq!(res.source, "RoundedView{ draw_bg.color: #111 draw_bg.border_radius: 6.0 }");
        assert_eq!(res.fixes, vec!["rewrote bare View with draw_bg.color -> RoundedView".to_string()]);

        let input = r#"use mod.widgets.*

View{
    width: Fill
    height: 720
    flow: Down
    divider := View{ height: 1 width: Fill draw_bg.color: #262e3b }
    rail := View { width: 1 height: Fill draw_bg +: {color: #262e3b} }
    card := View{ draw_bg.color: #111 draw_bg.border_radius: 6.0 }
    pill := View{ draw_bg +: {color: #222 border_size: 1.0} }
    shown := View{ show_bg: true draw_bg.color: #333 }
    hidden := View{ show_bg: false draw_bg.color: #333 }
    solid := SolidView{ height: 1 width: Fill draw_bg.color: #262e3b }
    rounded := RoundedView{ draw_bg.color: #444 draw_bg.border_radius: 4.0 }
    plain := View{ flow: Down }
    child_color := View{ inner := SolidView{ draw_bg.color: #555 } }
    // View{ draw_bg.color: #666 } in a comment stays
    label := Label{ text: "View{ draw_bg.color: #777 }" }
}
"#;
        let res = sanitize_or_validate_splash(input, Some((1066, 720))).unwrap();
        let expected = input
            .replace("divider := View{", "divider := SolidView{")
            .replace("rail := View {", "rail := SolidView {")
            .replace("card := View{", "card := RoundedView{")
            .replace("pill := View{", "pill := RoundedView{");
        assert_eq!(res.source, expected);
        assert_eq!(
            res.fixes,
            vec![
                "rewrote bare View with draw_bg.color -> SolidView (2 occurrences)".to_string(),
                "rewrote bare View with draw_bg.color -> RoundedView (2 occurrences)".to_string(),
            ]
        );

        // Already-valid Splash stays byte-identical.
        for valid in [
            "View{ show_bg: true height: 1 width: Fill draw_bg.color: #262e3b }",
            "SolidView{ height: 1 width: Fill draw_bg.color: #262e3b }",
            "View{ flow: Down }",
            "use mod.widgets.*\n\nView{\n    height: Fit\n    shown := View{ show_bg: true draw_bg.color: #333 }\n    solid := SolidView{ height: 1 width: Fill draw_bg.color: #262e3b }\n    plain := View{ flow: Down }\n}\n",
        ] {
            let res = sanitize_or_validate_splash(valid, Some((900, 600))).unwrap();
            assert!(res.fixes.is_empty(), "{valid}: {:?}", res.fixes);
            assert_eq!(res.source, valid);
        }

        // Every prompt carries the rule.
        let snap = PreviewSnapshot {
            id: "P9".into(),
            rev: 2,
            compile_errors: vec!["unknown property".into()],
            ..PreviewSnapshot::default()
        };
        let live_req = LiveEditRequest {
            id: "LE-9".into(),
            mode: "prototype".into(),
            ..LiveEditRequest::default()
        };
        for prompt in [
            build_new_prototype_prompt(&live_req, false),
            build_iteration_prompt(&snap, 2, "View{ height: 720 }", false),
            build_followup_iteration_prompt(&snap, 2, false),
            build_compile_heal_prompt(&snap, "View{ height: 720 }"),
        ] {
            assert!(prompt.contains(SOLID_VIEW_RULE), "{prompt}");
        }
    }

    #[test]
    fn gather_app_splash_context_extracts_theme_and_widget_script_mod() {
        use crate::providers::cli::turn_dir;

        let root = turn_dir("design-app-context");
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("Cargo.toml", "[workspace]\nmembers = [\n    \"libs/other\", # a comment\n    \"apps/*\",\n]\n");
        write("libs/other/Cargo.toml", "[package]\nname = \"other\"\n");
        write("apps/demo/Cargo.toml", "[package]\nname = \"makepad-demo\"\nversion = \"0.1.0\"\n");
        write(
            "apps/demo/src/theme.rs",
            r#"pub const PALETTE_DARK: Palette = Palette {
    bg: "16191e",
    line: "2c333e",
    text: "eef1f6",
};
pub const PALETTE_LIGHT: Palette = Palette {
    bg: "ffffff",
};
script_mod! {
    mod.widgets.PanelLine = SolidView{width: Fill height: 1 draw_bg.color: palette.line}
    mod.widgets.Ghost = ButtonFlat{draw_text +: {color: #fff}}
}
"#,
        );
        write(
            "apps/demo/src/ui.rs",
            r#"script_mod! {
    mod.widgets.DemoApp = View{
        header_row := View{
            height: 32 flow: Right
            draw_bg.color: palette.bg
            title := Label{text: "Pane" draw_text +: {color: palette.text}}
        }
        PanelLine{}
        unrelated_footer := View{ height: 20 }
    }
}
"#,
        );
        write("apps/demo/src/plain.rs", "// header_row := View{ not a script_mod file }\n");

        let annotations = vec![PreviewAnnotationInfo {
            num: 1,
            widget_path: "-.main_window.body.header_row.title".into(),
            ..PreviewAnnotationInfo::default()
        }];
        let ctx = gather_app_splash_context(&root, "demo", &annotations).expect("context");
        assert!(ctx.len() <= APP_CONTEXT_MAX_BYTES, "{}", ctx.len());
        assert!(ctx.contains("App package: `demo` (`apps/demo`)"), "{ctx}");
        // Palette: first definition of each name, as `#rrggbb`.
        assert!(ctx.contains("bg: #16191e  line: #2c333e  text: #eef1f6"), "{ctx}");
        assert!(!ctx.contains("#ffffff"), "{ctx}");
        assert!(!ctx.contains("color: #fff\n"), "{ctx}");
        // Shared one-line widgets, palette resolved.
        assert!(
            ctx.contains("mod.widgets.PanelLine = SolidView{width: Fill height: 1 draw_bg.color: #2c333e}"),
            "{ctx}"
        );
        // The pinned widget's whole definition from the `script_mod!` file, palette resolved;
        // the deeper `title` slice is folded into its `header_row` parent.
        assert!(ctx.contains("### `apps/demo/src/ui.rs` (`header_row`)"), "{ctx}");
        assert!(
            ctx.contains("header_row := View{\n    height: 32 flow: Right\n    draw_bg.color: #16191e\n    title := Label{text: \"Pane\" draw_text +: {color: #eef1f6}}\n}\n"),
            "{ctx}"
        );
        assert_eq!(ctx.matches("title := Label").count(), 1, "{ctx}");
        assert!(!ctx.contains("unrelated_footer"), "{ctx}");
        assert!(!ctx.contains("plain.rs"), "{ctx}");

        // The prompt carries it as the reference section.
        let req = LiveEditRequest {
            id: "LE-7".into(),
            app: "demo".into(),
            mode: "prototype".into(),
            annotations: annotations.clone(),
            ..LiveEditRequest::default()
        };
        let prompt = build_new_prototype_prompt_with_app_context(&req, false, Some((900, 600)), Some(&ctx));
        assert!(prompt.contains("## Real App Splash & Theme Reference (use exact colors, divider lines, and structure)"));
        assert!(prompt.contains("draw_bg.color: #16191e"));
        assert!(!build_new_prototype_prompt_with_size(&req, false, Some((900, 600))).contains("Real App Splash"));

        // Unknown app, missing repo: no context.
        assert_eq!(gather_app_splash_context(&root, "missing-app", &annotations), None);
        assert_eq!(gather_app_splash_context(&root.join("nope"), "demo", &annotations), None);
        // `makepad-` prefix variants resolve to the same package.
        assert!(gather_app_splash_context(&root, "makepad-demo", &annotations).is_some());

        let _ = std::fs::remove_dir_all(&root);
    }
}
