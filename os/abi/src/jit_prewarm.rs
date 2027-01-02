#![forbid(unsafe_code)]
//! Architecture-neutral policy, shipped app catalog, worker sizing, and IPC wire helpers for
//! per-app full-O3 Relax JIT cache pre-warming on MakepadOS.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Environment variable that triggers automatic post-boot O3 pre-warming inside `makepad-relax`:
/// `MAKEPAD_OS_PREWARM_O3=all|wm|<app_id>[,<app_id>...]`
pub const ENV_PREWARM_O3: &str = "MAKEPAD_OS_PREWARM_O3";

/// Control operations accepted by `mkp_jit_prewarm_control(op)`.
pub const PREWARM_OP_RESUME: u32 = 0;
pub const PREWARM_OP_PAUSE: u32 = 1;
pub const PREWARM_OP_CANCEL: u32 = 2;
/// Clears the compile cache in the background, `-EBUSY` while anything compiles. The status
/// report's `cache_clear` says how it goes.
pub const PREWARM_OP_CLEAR_CACHE: u32 = 3;

/// Background O3 baseline + run-ahead + explicit pre-warm tuning for a MakepadOS board class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct O3RuntimeTuning {
    pub baseline_workers: usize,
    pub prewarm_workers: usize,
    pub ahead_o3_enabled: bool,
    pub start_delay_ns: u64,
    pub demand_quiet_ns: u64,
    /// Free RAM that speculative background JIT work (O3 prewarm, the baseline sweep, pool
    /// staging) leaves to the foreground.
    pub min_free_ram_bytes: u64,
    pub max_code_bytes: u64,
    pub flush_min_new_entries: u64,
    pub flush_quiet_secs: u64,
    /// Upgrades one pool promotion publishes (at least 1): each is a new pool generation, its
    /// index written and synced once, and also the burst a prewarm walk compiles before it.
    pub pool_batch_entries: usize,
}

/// Time the expensive startup image rebuild from the last actual promotion.
/// A parked profile may remain queued long after the last body changed.
#[derive(Clone, Copy, Debug)]
pub struct O3Checkpoint {
    observed: u64,
    changed_at: u64,
    saved: u64,
    written_at: u64,
}

impl O3Checkpoint {
    pub fn new(total: u64) -> Self {
        Self { observed: total, changed_at: 0, saved: total, written_at: 0 }
    }

    /// Return the unsaved count and whether to also refresh a changed startup image.
    /// During sustained work, checkpoint only the incremental stores.
    pub fn due(&mut self, now: u64, total: u64, pending_image: bool, primary_active: bool,
        tuning: O3RuntimeTuning) -> Option<(u64, bool)> {
        if total != self.observed {
            self.observed = total;
            self.changed_at = now;
        }
        let delta = total.saturating_sub(self.saved);
        let window = tuning.flush_quiet_secs;
        if now.saturating_sub(self.written_at) < window { return None; }
        let quiet = now.saturating_sub(self.changed_at) >= window;
        let image = quiet && !primary_active;
        if delta >= tuning.flush_min_new_entries || (quiet && delta > 0) || (image && pending_image) {
            Some((delta, image))
        } else {
            None
        }
    }

    pub fn written(&mut self, now: u64) {
        self.saved = self.observed;
        self.written_at = now;
    }
}

/// Idle upgrades and explicit walks share the same background allowance. Leave at
/// least two cores free where possible and use at most half a six-core efficiency cluster.
pub const fn multicore_o3_workers(cpu_count: usize) -> usize {
    match cpu_count {
        0..=3 => 1,
        4..=5 => 2,
        _ => 3,
    }
}

impl O3RuntimeTuning {
    /// Scale the lifetime allowance to the machine's available headroom. The
    /// worker still checks live free memory and the code window before installing.
    pub fn baseline_budget(&self, available: u64) -> u64 {
        self.max_code_bytes.min(available.saturating_sub(self.min_free_ram_bytes))
    }

    /// Derives background O3 baseline, run-ahead, and pre-warm budgets purely from host hardware
    /// capabilities (`cpu_count`, `total_ram_bytes`, and whether persistent cache storage is
    /// constrained).
    pub const fn for_machine(
        cpu_count: usize,
        total_ram_bytes: u64,
        constrained_storage: bool,
    ) -> Self {
        // The free-RAM reserve is a sixteenth of the machine, never less than 256 MiB, on every
        // board class. A foreground app demand-faults its heap and a window grows its display
        // surfaces faster than a background compile reaches its next yield point, so a fixed
        // floor alone is too thin beside a large display.
        let sixteenth = total_ram_bytes / 16;
        let min_free_ram_bytes = if sixteenth > (256u64 << 20) { sixteenth } else { 256u64 << 20 };
        if constrained_storage || total_ram_bytes <= (4u64 << 30) {
            return Self {
                baseline_workers: 1,
                prewarm_workers: 1,
                ahead_o3_enabled: false,
                start_delay_ns: 5_000_000_000,
                demand_quiet_ns: 1_000_000_000,
                min_free_ram_bytes,
                // A 4 GiB board reports what its firmware leaves of it.
                max_code_bytes: if total_ram_bytes >= (3u64 << 30) { 64u64 << 20 } else { 32u64 << 20 },
                flush_min_new_entries: 32,
                flush_quiet_secs: 15,
                pool_batch_entries: 2048,
            };
        }
        let workers = multicore_o3_workers(cpu_count);
        let max_code_bytes = if total_ram_bytes >= (16u64 << 30) {
            256u64 << 20
        } else if total_ram_bytes >= (8u64 << 30) {
            128u64 << 20
        } else {
            64u64 << 20
        };
        Self {
            baseline_workers: workers,
            prewarm_workers: workers,
            ahead_o3_enabled: true,
            start_delay_ns: 1_500_000_000,
            demand_quiet_ns: 250_000_000,
            min_free_ram_bytes,
            max_code_bytes,
            flush_min_new_entries: 16,
            flush_quiet_secs: 8,
            pool_batch_entries: 4096,
        }
    }
}

/// Static catalog entry for a shipped MakepadOS application eligible for full-O3 cache pre-warming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrewarmAppSpec {
    pub app_id: &'static str,
    pub package_name: &'static str,
    pub manifest_path: &'static str,
    pub aliases: &'static [&'static str],
    pub cargo_features: &'static [&'static str],
    pub is_primary_wm: bool,
}

impl PrewarmAppSpec {
    /// Resolve the same graph for a foreground launch and a cache warmup. The features an app lists
    /// are all it gets: MakepadOS leaves out development defaults such as `tweaker`.
    pub fn cargo_flags(&self) -> Vec<String> {
        let mut flags = Vec::new();
        if !self.cargo_features.is_empty() {
            flags.push("--no-default-features".into());
            flags.push("--features".into());
            flags.push(self.cargo_features.join(","));
        }
        flags
    }
}

/// Shipped MakepadOS applications whose sources can live under `/src` (`MKPGIT01` / `MKPGIT02`).
pub const SHIPPED_PREWARM_APPS: &[PrewarmAppSpec] = &[
    PrewarmAppSpec {
        app_id: "makepad-wm",
        package_name: "makepad-app-wm",
        manifest_path: "/src/apps/wm/Cargo.toml",
        aliases: &["wm", "makepad-app-wm"],
        cargo_features: &[],
        is_primary_wm: true,
    },
    PrewarmAppSpec {
        app_id: "makepad-dso",
        package_name: "makepad-dso",
        // Packed via commercial.pack and mounted at /src/apps/commercial (see AppTarget::rigol_dso).
        manifest_path: "/src/apps/commercial/dso/Cargo.toml",
        aliases: &["dso"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "browser",
        package_name: "makepad-app-browser",
        manifest_path: "/src/apps/browser/Cargo.toml",
        aliases: &["makepad-app-browser"],
        cargo_features: &["web-3d", "audio", "rtc", "jit"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "code",
        package_name: "makepad-app-code",
        manifest_path: "/src/apps/apps/code/Cargo.toml",
        aliases: &["makepad-app-code"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "codedb",
        package_name: "makepad-app-codedb",
        manifest_path: "/src/apps/codedb/Cargo.toml",
        aliases: &["makepad-app-codedb"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "msh",
        package_name: "makepad-app-msh",
        manifest_path: "/src/apps/apps/msh/Cargo.toml",
        aliases: &["makepad-app-msh"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "settings",
        package_name: "makepad-app-settings",
        manifest_path: "/src/apps/settings/Cargo.toml",
        aliases: &["makepad-app-settings"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "terminal",
        package_name: "makepad-app-terminal",
        manifest_path: "/src/apps/apps/terminal/Cargo.toml",
        aliases: &["makepad-app-terminal"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "files",
        package_name: "makepad-app-files",
        manifest_path: "/src/apps/apps/files/Cargo.toml",
        aliases: &["makepad-app-files"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "notes",
        package_name: "makepad-app-notes",
        manifest_path: "/src/apps/apps/notes/Cargo.toml",
        aliases: &["makepad-app-notes"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "write",
        package_name: "makepad-app-write",
        manifest_path: "/src/apps/apps/write/Cargo.toml",
        aliases: &["makepad-app-write"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "task",
        package_name: "makepad-app-task",
        manifest_path: "/src/apps/apps/task/Cargo.toml",
        aliases: &["makepad-app-task"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "mixer",
        package_name: "makepad-app-mixer",
        manifest_path: "/src/apps/apps/mixer/Cargo.toml",
        aliases: &["makepad-app-mixer"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "amp",
        package_name: "makepad-app-amp",
        manifest_path: "/src/apps/apps/amp/Cargo.toml",
        aliases: &["makepad-app-amp"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "sheets",
        package_name: "makepad-app-sheets",
        manifest_path: "/src/apps/apps/sheets/Cargo.toml",
        aliases: &["makepad-app-sheets"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "photos",
        package_name: "makepad-app-photos",
        manifest_path: "/src/apps/apps/photos/Cargo.toml",
        aliases: &["makepad-app-photos"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "calculator",
        package_name: "makepad-app-calculator",
        manifest_path: "/src/apps/apps/calculator/Cargo.toml",
        aliases: &["makepad-app-calculator"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "clock",
        package_name: "makepad-app-clock",
        manifest_path: "/src/apps/apps/clock/Cargo.toml",
        aliases: &["makepad-app-clock"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "weather",
        package_name: "makepad-app-weather",
        manifest_path: "/src/apps/apps/weather/Cargo.toml",
        aliases: &["makepad-app-weather"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "video",
        package_name: "makepad-app-video",
        manifest_path: "/src/apps/apps/video/Cargo.toml",
        aliases: &["makepad-app-video"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "score",
        package_name: "makepad-app-score",
        manifest_path: "/src/apps/apps/score/Cargo.toml",
        aliases: &["makepad-app-score"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "looper",
        package_name: "makepad-app-looper",
        manifest_path: "/src/apps/apps/looper/Cargo.toml",
        aliases: &["makepad-app-looper"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "image",
        package_name: "makepad-app-image",
        manifest_path: "/src/apps/apps/image/Cargo.toml",
        aliases: &["makepad-app-image"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "pdf",
        package_name: "makepad-app-pdf",
        manifest_path: "/src/apps/apps/pdf/Cargo.toml",
        aliases: &["makepad-app-pdf"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "aichat",
        package_name: "makepad-app-aichat",
        manifest_path: "/src/apps/aichat/Cargo.toml",
        aliases: &["makepad-app-aichat"],
        cargo_features: &["engine", "gen"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "mail",
        package_name: "makepad-app-mail",
        manifest_path: "/src/apps/apps/mail/Cargo.toml",
        aliases: &["makepad-app-mail"],
        cargo_features: &["standalone"],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "aihub",
        package_name: "makepad-app-aihub",
        manifest_path: "/src/apps/aihub/Cargo.toml",
        aliases: &["makepad-app-aihub"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "devhub",
        package_name: "makepad-app-devhub",
        manifest_path: "/src/apps/devhub/Cargo.toml",
        aliases: &["makepad-app-devhub"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "makepados-installer",
        package_name: "makepad-app-makepados-installer",
        manifest_path: "/src/apps/makepados_installer/Cargo.toml",
        aliases: &["makepad-app-makepados-installer"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "arch-installer",
        package_name: "makepad-arch-installer",
        manifest_path: "/src/tools/arch_installer/Cargo.toml",
        aliases: &["makepad-arch-installer"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "splash",
        package_name: "makepad-example-splash",
        manifest_path: "/src/examples/splash/Cargo.toml",
        aliases: &["makepad-example-splash"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "counter",
        package_name: "makepad-example-counter",
        manifest_path: "/src/examples/counter/Cargo.toml",
        aliases: &["makepad-example-counter"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "splash-live",
        package_name: "makepad-example-splash-live",
        manifest_path: "/src/examples/splash_live/Cargo.toml",
        aliases: &["makepad-example-splash-live"],
        cargo_features: &[],
        is_primary_wm: false,
    },
    PrewarmAppSpec {
        app_id: "box3d",
        package_name: "makepad-example-box3d",
        manifest_path: "/src/examples/box3d/Cargo.toml",
        aliases: &["makepad-example-box3d"],
        cargo_features: &[],
        is_primary_wm: false,
    },
];

/// Looks up a shipped app specification by canonical `app_id`, Cargo `package_name`, or alias
/// (case-insensitive ASCII).
pub fn find_prewarm_app(name: &str) -> Option<&'static PrewarmAppSpec> {
    let needle = name.trim();
    if needle.is_empty() {
        return None;
    }
    SHIPPED_PREWARM_APPS.iter().find(|spec| {
        spec.app_id.eq_ignore_ascii_case(needle)
            || spec.package_name.eq_ignore_ascii_case(needle)
            || spec.aliases.iter().any(|a| a.eq_ignore_ascii_case(needle))
    })
}

/// Parsed target specification from `MAKEPAD_OS_PREWARM_O3` or `"prewarm_o3"` IPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrewarmTargetPlan {
    Disabled,
    All,
    Apps(Vec<&'static PrewarmAppSpec>),
}

/// Resume only the interrupted primary walk. Keep the extra domains out of
/// memory on constrained machines and on single-app images.
pub fn boot_prewarm_spec<'a>(
    requested: Option<&'a str>, refreshed: bool, pending: bool, primary: &'a str, tuning: O3RuntimeTuning,
) -> Option<&'a str> {
    if requested.is_some() || !(refreshed || pending) {
        return requested;
    }
    let app = find_prewarm_app(primary)?;
    Some(if refreshed && app.is_primary_wm && tuning.ahead_o3_enabled { "all" } else { app.app_id })
}

/// Mark a fresh image before publishing it, so even a reset before the worker
/// starts can resume the primary package without loading other domains.
pub fn plans_primary_walk(requested: Option<&str>, primary: &str, tuning: O3RuntimeTuning) -> bool {
    let Some(app) = find_prewarm_app(primary) else { return false };
    let Some(spec) = boot_prewarm_spec(requested, true, false, primary, tuning) else { return false };
    match parse_prewarm_target_spec(spec) {
        Ok(PrewarmTargetPlan::All) => true,
        Ok(PrewarmTargetPlan::Apps(apps)) => apps.contains(&app),
        _ => false,
    }
}

/// Parses `all`, `wm`, `off`/`0`, or comma-separated app ids/package names.
/// Returns `Err` naming the first unrecognized token.
pub fn parse_prewarm_target_spec(raw: &str) -> Result<PrewarmTargetPlan, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("false")
    {
        return Ok(PrewarmTargetPlan::Disabled);
    }
    if trimmed.eq_ignore_ascii_case("all") || trimmed == "*" {
        return Ok(PrewarmTargetPlan::All);
    }
    let mut apps = Vec::new();
    for token in trimmed.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if token.eq_ignore_ascii_case("all") || token == "*" {
            return Ok(PrewarmTargetPlan::All);
        }
        let Some(spec) = find_prewarm_app(token) else {
            return Err(format!("unknown MakepadOS prewarm app `{token}`"));
        };
        if !apps.iter().any(|existing: &&PrewarmAppSpec| existing.app_id == spec.app_id) {
            apps.push(spec);
        }
    }
    if apps.is_empty() {
        Ok(PrewarmTargetPlan::Disabled)
    } else {
        Ok(PrewarmTargetPlan::Apps(apps))
    }
}

/// Resolves a [`PrewarmTargetPlan`] against a caller-supplied existence predicate (e.g.
/// `|manifest_path| Path::new(manifest_path).is_file()`).
pub fn resolve_prewarm_apps(
    plan: &PrewarmTargetPlan,
    manifest_exists: impl Fn(&str) -> bool,
) -> Vec<&'static PrewarmAppSpec> {
    match plan {
        PrewarmTargetPlan::Disabled => Vec::new(),
        PrewarmTargetPlan::All => SHIPPED_PREWARM_APPS
            .iter()
            .filter(|spec| manifest_exists(spec.manifest_path))
            .collect(),
        PrewarmTargetPlan::Apps(list) => list
            .iter()
            .copied()
            .filter(|spec| manifest_exists(spec.manifest_path))
            .collect(),
    }
}

/// Current lifecycle state of the background O3 pre-warm coordinator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrewarmState {
    #[default]
    Idle,
    Running,
    Paused,
    Done,
    Failed,
}

impl PrewarmState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

/// Live progress and completion report for a single app or the coordinator's active job.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrewarmStatusSnapshot {
    pub state: PrewarmState,
    pub app: String,
    pub done: u64,
    pub total: u64,
    pub already_compiled: u64,
    pub linked_from_cache: u64,
    pub compiled_o3: u64,
    pub compiled_fallback: u64,
    pub elapsed_ms: u64,
    pub paused: bool,
    pub workers: usize,
    pub queued: Vec<String>,
    pub completed: Vec<String>,
    pub last_error: Option<String>,
}

fn push_json_escaped(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_json_str_array(out: &mut String, items: &[String]) {
    out.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_escaped(out, item);
    }
    out.push(']');
}

impl PrewarmStatusSnapshot {
    /// Report durable coverage through the existing counters. A cold compile-only
    /// slot is optional. A missing startup root still counts against completion.
    pub fn set_pool_coverage(&mut self, o3: u64, selected: u64, missing_roots: u64) {
        self.done = o3;
        self.total = selected.saturating_add(missing_roots);
    }

    /// Serializes a compact single-line JSON snapshot suitable for `mkp_jit_prewarm_status` and
    /// WM `"prewarm_o3"` IPC replies.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(256);
        out.push_str("{\"state\":");
        push_json_escaped(&mut out, self.state.as_str());
        out.push_str(",\"app\":");
        push_json_escaped(&mut out, &self.app);
        out.push_str(&format!(
            ",\"done\":{},\"total\":{},\"already_compiled\":{},\"linked_from_cache\":{},\"compiled_o3\":{},\"compiled_fallback\":{},\"elapsed_ms\":{},\"paused\":{},\"workers\":{},\"queued\":",
            self.done,
            self.total,
            self.already_compiled,
            self.linked_from_cache,
            self.compiled_o3,
            self.compiled_fallback,
            self.elapsed_ms,
            self.paused,
            self.workers
        ));
        push_json_str_array(&mut out, &self.queued);
        out.push_str(",\"completed\":");
        push_json_str_array(&mut out, &self.completed);
        out.push_str(",\"last_error\":");
        match &self.last_error {
            Some(err) => push_json_escaped(&mut out, err),
            None => out.push_str("null"),
        }
        out.push('}');
        out
    }
}

/// Parsed WM `"prewarm_o3"` IPC command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrewarmIpcCommand {
    Start(String),
    Status,
    Pause,
    Resume,
    Cancel,
}

fn extract_json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let idx = json.find(&needle)?;
    let rest = json[idx + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

/// Parses a `"prewarm_o3"` JSON message accepted by the WM IPC bridge:
/// - `{"prewarm_o3":"browser"}` / `{"prewarm_o3":"all"}` / `{"prewarm_o3":"wm"}`
/// - `{"prewarm_o3":"status"}` / `"pause"` / `"resume"` / `"cancel"`
/// - `{"prewarm_o3":{"action":"start","app":"browser"}}`
/// - `{"prewarm_o3":{"action":"status"}}`
pub fn parse_prewarm_ipc_json(json: &str) -> Option<PrewarmIpcCommand> {
    if !json.contains("\"prewarm_o3\"") {
        return None;
    }
    let idx = json.find("\"prewarm_o3\"")?;
    let rest = json[idx + "\"prewarm_o3\"".len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    if rest.starts_with('"') {
        let value = extract_json_string_field(json, "prewarm_o3")?;
        return Some(match value.trim().to_ascii_lowercase().as_str() {
            "status" => PrewarmIpcCommand::Status,
            "pause" => PrewarmIpcCommand::Pause,
            "resume" => PrewarmIpcCommand::Resume,
            "cancel" => PrewarmIpcCommand::Cancel,
            _ => PrewarmIpcCommand::Start(value),
        });
    }
    if rest.starts_with('{') {
        let action = extract_json_string_field(rest, "action").unwrap_or_else(|| "start".to_string());
        return match action.trim().to_ascii_lowercase().as_str() {
            "status" => Some(PrewarmIpcCommand::Status),
            "pause" => Some(PrewarmIpcCommand::Pause),
            "resume" => Some(PrewarmIpcCommand::Resume),
            "cancel" => Some(PrewarmIpcCommand::Cancel),
            "start" => {
                let app = extract_json_string_field(rest, "app").unwrap_or_else(|| "all".to_string());
                Some(PrewarmIpcCommand::Start(app))
            }
            _ => None,
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn files_uses_the_standalone_window_without_the_desktop_model() {
        for pkg in ["makepad-app-files", "makepad-app-msh", "makepad-app-settings", "makepad-app-codedb"] {
            let spec = find_prewarm_app(pkg).unwrap();
            assert_eq!(spec.cargo_flags(), ["--no-default-features", "--features", "standalone"], "{pkg}");
        }
        assert!(find_prewarm_app("terminal").unwrap().cargo_flags().is_empty());
        // Every default of these but the design overlay.
        for (pkg, features) in [("browser", "web-3d,audio,rtc,jit"), ("aichat", "engine,gen")] {
            assert_eq!(find_prewarm_app(pkg).unwrap().cargo_flags(), ["--no-default-features", "--features", features]);
        }
    }

    #[test]
    fn checkpoints_coalesce_promotions_and_keep_the_final_image_pending() {
        let t = O3RuntimeTuning::for_machine(6, 4 << 30, true);
        let mut c = O3Checkpoint::new(12);
        assert_eq!(c.due(4, 200, false, false, t), None);
        assert_eq!(c.due(16, 300, false, false, t), Some((288, false)));
        // A failed write does not advance the checkpoint.
        assert_eq!(c.due(20, 320, false, false, t), Some((308, false)));
        c.written(24);
        assert_eq!(c.due(39, 321, true, false, t), None);
        assert_eq!(c.due(54, 321, true, true, t), Some((1, false)));
        c.written(55);
        assert_eq!(c.due(70, 321, true, true, t), None);
        assert_eq!(c.due(70, 321, true, false, t), Some((0, true)));
        c.written(71);
        assert_eq!(c.due(90, 321, false, false, t), None);
    }

    #[test]
    fn baseline_budget_respects_both_headroom_and_code_limit() {
        let t = O3RuntimeTuning::for_machine(10, 16 << 30, false);
        assert!(t.baseline_budget(16 << 30) <= t.max_code_bytes);
        assert_eq!(t.baseline_budget(16 << 30), 256 << 20);
        assert_eq!(t.baseline_budget(t.min_free_ram_bytes + (7 << 20)), 7 << 20);
        assert_eq!(t.baseline_budget(t.min_free_ram_bytes), 0);
    }

    #[test]
    fn machine_tuning_scales_by_cores_ram_and_storage() {
        let high = O3RuntimeTuning::for_machine(10, 16u64 << 30, false);
        assert_eq!(high.baseline_workers, 3);
        assert_eq!(high.prewarm_workers, 3);
        assert!(high.ahead_o3_enabled);
        assert_eq!(high.start_delay_ns, 1_500_000_000);
        assert_eq!(high.demand_quiet_ns, 250_000_000);
        assert_eq!(high.min_free_ram_bytes, 1 << 30);
        assert_eq!(high.max_code_bytes, 256 << 20);
        assert_eq!(high.pool_batch_entries, 4096);

        // Both pools use the same cap, including on larger machines.
        assert_eq!(multicore_o3_workers(1), 1);
        assert_eq!(multicore_o3_workers(2), 1);
        assert_eq!(multicore_o3_workers(3), 1);
        assert_eq!(multicore_o3_workers(4), 2);
        assert_eq!(multicore_o3_workers(6), 3);
        assert_eq!(multicore_o3_workers(8), 3);
        assert_eq!(multicore_o3_workers(16), 3);
        assert_eq!(multicore_o3_workers(32), 3);
        let workstation = O3RuntimeTuning::for_machine(32, 64u64 << 30, false);
        assert_eq!((workstation.baseline_workers, workstation.prewarm_workers), (3, 3));
        assert_eq!(O3RuntimeTuning::for_machine(4, 8u64 << 30, false).baseline_workers, 2);

        let mid = O3RuntimeTuning::for_machine(8, 8u64 << 30, false);
        assert_eq!(mid.max_code_bytes, 128 << 20);
        assert_eq!(mid.min_free_ram_bytes, 512 << 20);

        // Constrained machines keep one worker and the small initial budget, however many cores.
        for (low, reserve) in [
            (O3RuntimeTuning::for_machine(6, 4u64 << 30, false), 256 << 20),
            (O3RuntimeTuning::for_machine(32, 4u64 << 30, false), 256 << 20),
            (O3RuntimeTuning::for_machine(10, 16u64 << 30, true), 1 << 30),
        ] {
            assert_eq!(low.baseline_workers, 1);
            assert_eq!(low.prewarm_workers, 1);
            assert!(!low.ahead_o3_enabled);
            assert_eq!(low.start_delay_ns, 5_000_000_000);
            assert_eq!(low.demand_quiet_ns, 1_000_000_000);
            assert_eq!(low.min_free_ram_bytes, reserve);
            assert_eq!(low.max_code_bytes, 64 << 20);
            // a promotion is one pool generation: thousands of upgrades, never one per flush
            assert_eq!(low.pool_batch_entries, 2048);
            assert_eq!(low.baseline_budget(0), 0);
            assert_eq!(low.baseline_budget(reserve + (256 << 20)), 64 << 20);
        }
        assert_eq!(O3RuntimeTuning::for_machine(4, 2u64 << 30, false).max_code_bytes, 32 << 20);
    }

    #[test]
    fn ram_reserve_is_a_sixteenth_of_the_machine_and_never_under_256_mib() {
        const MIB: u64 = 1 << 20;
        let reserve = |ram: u64, constrained| O3RuntimeTuning::for_machine(8, ram, constrained).min_free_ram_bytes;
        // Small and constrained boards keep the floor; the sixteenth takes over above 4 GiB.
        assert_eq!(reserve(2 << 30, false), 256 * MIB);
        assert_eq!(reserve(4 << 30, false), 256 * MIB);
        assert_eq!(reserve(6 << 30, false), 384 * MIB);
        assert_eq!(reserve(8 << 30, false), 512 * MIB);
        assert_eq!(reserve(16 << 30, false), 1024 * MIB);
        assert_eq!(reserve(64 << 30, false), 4096 * MIB);
        assert_eq!(reserve(16 << 30, true), 1024 * MIB, "constrained storage does not shrink the RAM reserve");
        // A 16 GB board with 16 KiB pages (about 14 GiB usable): a 512 MiB floor left nothing for
        // a 4K foreground.
        let board = 893_398 * (16 << 10);
        assert_eq!(reserve(board, false), board / 16);
        assert!(board / 16 > 870 * MIB);
    }

    #[test]
    fn refresh_prewarms_only_the_hosted_apps_and_respects_overrides() {
        let host = O3RuntimeTuning::for_machine(8, 16 << 30, false);
        let small = O3RuntimeTuning::for_machine(4, 4 << 30, true);
        assert_eq!(boot_prewarm_spec(None, false, false, "wm", host), None);
        assert_eq!(boot_prewarm_spec(None, true, false, "wm", host), Some("all"));
        assert_eq!(boot_prewarm_spec(None, true, false, "wm", small), Some("makepad-wm"));
        assert_eq!(boot_prewarm_spec(None, true, false, "makepad-dso", host), Some("makepad-dso"));
        assert_eq!(boot_prewarm_spec(None, true, false, "makepad-dso", small), Some("makepad-dso"));
        assert_eq!(boot_prewarm_spec(None, true, false, "unknown", host), None);
        assert_eq!(boot_prewarm_spec(None, false, true, "wm", host), Some("makepad-wm"));
        assert_eq!(boot_prewarm_spec(None, false, true, "makepad-dso", small), Some("makepad-dso"));
        assert!(plans_primary_walk(None, "makepad-dso", small));
        assert!(plans_primary_walk(None, "wm", host));
        assert!(plans_primary_walk(Some("terminal,wm"), "makepad-wm", host));
        assert!(!plans_primary_walk(Some("terminal"), "makepad-wm", host));
        assert!(!plans_primary_walk(Some("off"), "makepad-dso", small));
        assert!(!plans_primary_walk(None, "unknown", host));
        for request in ["", "off", "terminal", "all"] {
            assert_eq!(boot_prewarm_spec(Some(request), false, true, "wm", host), Some(request));
            assert_eq!(boot_prewarm_spec(Some(request), true, false, "wm", host), Some(request));
            assert_eq!(boot_prewarm_spec(Some(request), false, false, "wm", small), Some(request));
        }
    }

    #[test]
    fn parses_env_specs_and_resolves_shipped_apps() {
        assert_eq!(parse_prewarm_target_spec("").unwrap(), PrewarmTargetPlan::Disabled);
        assert_eq!(parse_prewarm_target_spec("off").unwrap(), PrewarmTargetPlan::Disabled);
        assert_eq!(parse_prewarm_target_spec("all").unwrap(), PrewarmTargetPlan::All);

        let list = parse_prewarm_target_spec("wm, browser, makepad-app-code, terminal, wm").unwrap();
        let PrewarmTargetPlan::Apps(apps) = list else { panic!("expected Apps") };
        let ids: Vec<&str> = apps.iter().map(|a| a.app_id).collect();
        assert_eq!(ids, vec!["makepad-wm", "browser", "code", "terminal"]);

        assert!(parse_prewarm_target_spec("nonexistent_app_xyz").is_err());

        let present = resolve_prewarm_apps(&PrewarmTargetPlan::All, |p| {
            p == "/src/apps/wm/Cargo.toml" || p == "/src/apps/browser/Cargo.toml"
        });
        assert_eq!(
            present.iter().map(|a| a.app_id).collect::<Vec<_>>(),
            vec!["makepad-wm", "browser"]
        );
        let dso = resolve_prewarm_apps(&PrewarmTargetPlan::All, |p| p == "/src/apps/commercial/dso/Cargo.toml");
        assert_eq!(dso, vec![find_prewarm_app("dso").unwrap()]);
        let terminal = resolve_prewarm_apps(&PrewarmTargetPlan::All, |p| p == "/src/apps/apps/terminal/Cargo.toml");
        assert_eq!(terminal, vec![find_prewarm_app("terminal").unwrap()]);
    }

    #[test]
    fn parses_prewarm_ipc_commands_and_serializes_progress_json() {
        assert_eq!(
            parse_prewarm_ipc_json(r#"{"prewarm_o3":"browser"}"#),
            Some(PrewarmIpcCommand::Start("browser".into()))
        );
        assert_eq!(
            parse_prewarm_ipc_json(r#"{"prewarm_o3":"all"}"#),
            Some(PrewarmIpcCommand::Start("all".into()))
        );
        assert_eq!(
            parse_prewarm_ipc_json(r#"{"prewarm_o3":"status"}"#),
            Some(PrewarmIpcCommand::Status)
        );
        assert_eq!(
            parse_prewarm_ipc_json(r#"{"prewarm_o3":{"action":"start","app":"code"}}"#),
            Some(PrewarmIpcCommand::Start("code".into()))
        );
        assert_eq!(
            parse_prewarm_ipc_json(r#"{"prewarm_o3":{"action":"pause"}}"#),
            Some(PrewarmIpcCommand::Pause)
        );
        assert_eq!(
            parse_prewarm_ipc_json(r#"{"prewarm_o3":{"action":"resume"}}"#),
            Some(PrewarmIpcCommand::Resume)
        );
        assert_eq!(
            parse_prewarm_ipc_json(r#"{"prewarm_o3":{"action":"cancel"}}"#),
            Some(PrewarmIpcCommand::Cancel)
        );
        assert_eq!(parse_prewarm_ipc_json(r#"{"wm":{"Close":null}}"#), None);

        let snap = PrewarmStatusSnapshot {
            state: PrewarmState::Running,
            app: "browser".into(),
            done: 120,
            total: 400,
            already_compiled: 20,
            linked_from_cache: 10,
            compiled_o3: 88,
            compiled_fallback: 2,
            elapsed_ms: 650,
            paused: false,
            workers: 6,
            queued: vec!["code".into(), "terminal".into()],
            completed: vec!["makepad-wm".into()],
            last_error: None,
        };
        let json = snap.to_json();
        assert!(json.contains("\"state\":\"running\""));
        assert!(json.contains("\"app\":\"browser\""));
        assert!(json.contains("\"done\":120,\"total\":400"));
        assert!(json.contains("\"compiled_o3\":88"));
        assert!(json.contains("\"linked_from_cache\":10"));
        assert!(json.contains("\"elapsed_ms\":650"));
        assert!(json.contains("\"queued\":[\"code\",\"terminal\"]"));
        assert!(json.contains("\"completed\":[\"makepad-wm\"]"));
        assert!(json.contains("\"last_error\":null"));
    }
}
