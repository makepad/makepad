//! Builds a web client's bundle on this computer when a browser needs it.
//!
//! One build at a time per builder, on a long-lived thread. What compiles is a
//! [`WasmCompileDriver`]: [`SubprocessDriver`] runs the checkout's Relax host, or cargo and
//! rustc when chosen; [`NoCompiler`] is a host that can only serve bundles made elsewhere.
//! None of them installs anything.
//!
//! What a browser hears of a build is a phase, a count and a crate name that passed
//! [`sanitize_step`]. Compiler output and paths stay in [`BuildState::Failed`]'s `local_error`,
//! which never leaves this computer.

use crate::bundle::{BundleManifest, BundleSpec, NotReadyReason, SourceFingerprintCache, FINGERPRINT_CACHE_FILE};
use crate::compiler::{build_command, Compiler, ToolchainMode};
use crate::pack::{self, PackPhase, PackProfile, PackProgress};
use makepad_strict_json as json;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Report phase changes and the first count immediately, then at most twenty times a second:
/// a bar eases between reports.
pub const BUILD_PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(50);
/// After a failed build, a browser's arrival starts no new one for this long.
pub const BUILD_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
/// After a failed build, sources that changed since may be built this soon: a fix is not kept
/// waiting for the cooldown, and a run of quick saves starts no run of builds.
pub const STALE_RETRY_MIN_GAP: Duration = Duration::from_secs(3);
/// The units of a build whose plan could not be read.
const UNITS_GUESS: u32 = 180;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Relax's discovery before any build has said how far it reaches: a large client's.
const CLOSURE_SEED: u32 = 528_000;
/// How far it reached, beside the bundle.
pub(crate) const CLOSURE_FILE: &str = "relax-closure.count";
const STDERR_TAIL: usize = 64 * 1024;

/// A crate or step name fit for a browser's screen: 1 to 64 of `[A-Za-z0-9_-]`, or nothing.
/// No path, quote or space gets through, so no part of a host path can.
pub fn sanitize_step(name: &str) -> &str {
    let ok = (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok { name } else { "" }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildTrigger {
    /// A browser asked while no bundle was built.
    Visitor,
    /// A browser asked, or the host opened a link, while the bundle is older than its sources:
    /// the bundle is built again, and serves until its replacement commits.
    StaleRebuild,
    /// The host opened a link: build ahead of the visitor.
    LinkOpen,
    /// The app started and found its bundle older than its sources.
    StartupStaleRebuild,
    /// The host pressed Rebuild: no cooldown holds it, and a ready bundle is replaced.
    HostRebuild,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BuildPhase {
    /// 0 to 4: the toolchain and the build plan.
    Preparing,
    /// 5 to 81: the compiler.
    Compiling,
    /// 82 to 87: the module is stripped and checked against the runtime.
    Optimizing,
    /// 88 to 92: runtime, fonts and icons into the archive.
    Packing,
    /// 93 to 99: Brotli and Gzip, then the commit.
    Compressing,
}

impl BuildPhase {
    pub const fn wire_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Compiling => "compiling",
            Self::Optimizing => "optimizing",
            Self::Packing => "packing",
            Self::Compressing => "compressing",
        }
    }

    const fn floor(self) -> u8 {
        match self { Self::Preparing => 0, Self::Compiling => 5, Self::Optimizing => 82, Self::Packing => 88, Self::Compressing => 93 }
    }

    /// The last percent of the phase's own steps; 99 is the commit.
    const fn top(self) -> u8 {
        match self { Self::Preparing => 4, Self::Compiling => 81, Self::Optimizing => 87, Self::Packing => 92, Self::Compressing => 98 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildProgress {
    pub build_id: u64,
    pub phase: BuildPhase,
    /// 0 to 99 while building; it never goes back.
    pub percent: u8,
    pub compiled: u32,
    /// Zero when the current step has no known total.
    pub total: u32,
    /// A crate or step name, or nothing. Never a path.
    pub current: String,
    /// Words fit for a browser's screen.
    pub detail: String,
    pub started_unix_ms: u64,
    pub elapsed_ms: u64,
    /// The build replaces a bundle that is older than its sources.
    pub updating: bool,
}

impl BuildProgress {
    fn begin(build_id: u64, updating: bool) -> Self {
        let mut progress = Self { build_id, phase: BuildPhase::Preparing, percent: 0, compiled: 0, total: 0, current: String::new(),
            detail: String::new(), started_unix_ms: unix_ms(), elapsed_ms: 0, updating };
        progress.detail = progress.words();
        progress
    }

    // Counts belong to a single step (crates, functions, or one optimization round).
    // Only the overall percentage carries forward across steps.
    fn advance(&mut self, step: BuildStep, started: Instant, now: Instant, throttle: &mut ProgressThrottle) -> bool {
        self.phase = step.phase;
        self.percent = self.percent.max(step.percent.clamp(step.phase.floor(), 99));
        let current = sanitize_step(&step.current);
        if current.starts_with("wasm-") && (current != self.current || self.compiled == 0 && step.compiled > 0) {
            throttle.told = None;
        }
        self.compiled = step.compiled;
        self.total = step.total;
        if !current.is_empty() || step.phase != BuildPhase::Compiling { self.current = current.to_owned(); }
        self.elapsed_ms = now.saturating_duration_since(started).as_millis() as u64;
        self.detail = self.words();
        throttle.admits(step.phase, now)
    }

    /// The `progress` object of a status: numbers and names that passed [`sanitize_step`] only.
    pub fn to_value(&self) -> json::Value {
        let int = |n: u64| json::Value::Int(n as i64);
        json::obj(vec![("id", int(self.build_id)), ("phase", json::s(self.phase.wire_str())), ("percent", int(self.percent.min(99).into())),
            ("compiled", int(self.compiled.into())), ("total", int(self.total.into())), ("current", json::s(sanitize_step(&self.current))),
            ("detail", json::s(self.detail.as_str())), ("elapsed_ms", int(self.elapsed_ms)), ("updating", json::Value::Bool(self.updating))])
    }

    /// Fixed phrases and numbers, made from the phase, the step and the counts alone.
    pub fn words(&self) -> String {
        let counted = || format!("{}/{}", self.compiled.min(self.total), self.total);
        match self.phase {
            BuildPhase::Preparing if self.updating => "Updating on the host…".into(),
            BuildPhase::Preparing => "Preparing the build…".into(),
            BuildPhase::Compiling => {
                if let Some(detail) = self.step_words() {
                    return if self.updating { format!("Updating · {detail}") } else { detail }
                }
                match (self.updating, self.total) {
                    (true, 0) => "Updating…".into(),
                    (true, _) => format!("Updating… {}", counted()),
                    (false, 0) => "Compiling WebAssembly…".into(),
                    (false, _) => format!("Compiling WebAssembly… {}", counted()),
                }
            }
            BuildPhase::Optimizing => "Optimizing module…".into(),
            BuildPhase::Packing => "Packing fonts & icons…".into(),
            BuildPhase::Compressing => "Compressing…".into(),
        }
    }

    /// The words for the compiler step in `current`, for an app that says "updating" in its own
    /// way; `None` when it names a crate. A compiler label is never repeated.
    pub fn step_words(&self) -> Option<String> {
        let step = self.current.strip_prefix("wasm-")?;
        let count = |n: u32| {
            let mut digits = n.to_string();
            for i in (1..digits.len()).rev().skip(2).step_by(3) { digits.insert(i, ','); }
            digits
        };
        let done = self.compiled.min(self.total);
        let label = match step {
            "workspace" => "Finding dependencies",
            "crates" if self.total > 0 => return Some(format!("Loading crates ({done} / {})…", self.total)),
            "crates" => "Loading crates",
            "resolve" => "Matching imports",
            "check" => "Checking types",
            "exports" => "Finding web functions",
            "cache" => "Checking cache",
            "edit" => "Recompiling changed functions",
            "reuse" if self.compiled > 0 => return Some(format!("Reusing cached code ({} functions)…", count(self.compiled))),
            "reuse" => "Reusing cached code",
            "compile" if self.compiled > 0 => return Some(format!("Compiling WebAssembly ({} functions)…", count(self.compiled))),
            "compile" => "Compiling WebAssembly",
            "optimize" => "Optimizing functions",
            "save" => "Saving optimized code",
            "assemble" => "Assembling functions",
            "calls" | "cached-calls" if self.compiled > 0 => return Some(format!("Optimizing function calls (round {})…", self.compiled)),
            "calls" | "cached-calls" => "Optimizing function calls",
            "link" if self.total > 0 => return Some(format!("Linking WebAssembly ({} / {})…", count(done), count(self.total))),
            "link" => "Linking WebAssembly",
            "data" => "Preparing module data",
            "write" => "Writing WebAssembly",
            "verify" => "Checking WebAssembly",
            "finish" => "Finishing WebAssembly",
            // The bar beside these words says how far: a round's own share would start over each round.
            _ => {
                let pass = step.strip_prefix("optimize-")?.parse::<u32>().ok()?;
                return Some(format!("Optimizing functions (round {pass})…"))
            }
        };
        Some(format!("{label}…"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildState {
    Idle,
    Building(BuildProgress),
    /// `source_fingerprint`: the sources it was built from, as they were before the build began.
    Ready { build_id: u64, sha256: [u8; 32], finished_unix_ms: u64, source_fingerprint: Option<String> },
    Failed {
        build_id: u64,
        reason: NotReadyReason,
        /// The sources that failed to build. While they stand the cooldown holds; once they
        /// change, a build may start after [`STALE_RETRY_MIN_GAP`].
        failed_fingerprint: Option<String>,
        /// The whole diagnostic, for this computer's own window and log. Never sent to a browser.
        local_error: String,
        failed_at: Instant,
        cooldown_until: Instant,
    },
}

impl BuildState {
    /// Seconds until a browser's arrival may start a build again.
    pub fn retry_after_secs(&self, now: Instant) -> u32 {
        match self {
            Self::Failed { cooldown_until, .. } => cooldown_until.saturating_duration_since(now).as_secs_f32().ceil() as u32,
            _ => 0,
        }
    }
}

#[derive(Clone, Debug)]
pub enum BuildEvent {
    Progress(BuildProgress),
    Finished { build_id: u64, bundle_dir: PathBuf },
    Failed { build_id: u64, reason: NotReadyReason, retry_after_secs: u32, local_error: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreflightResult {
    pub workspace_root: PathBuf,
    pub toolchain: ToolchainMode,
}

/// One step of a running build, from whatever runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildStep {
    pub phase: BuildPhase,
    pub percent: u8,
    pub compiled: u32,
    pub total: u32,
    pub current: String,
}

/// What a Relax build expects of itself before it starts.
#[derive(Clone, Copy, Debug)]
struct RelaxExpect {
    /// An earlier build's output is there: the build is likely short.
    previous_build: bool,
    /// How many functions discovery reaches ([`ClosureEstimate`]).
    closure: u32,
}

/// How many functions Relax's discovery reached in earlier builds: discovery's share of the
/// bar. An average that leans on the newest build, kept beside the bundle.
struct ClosureEstimate {
    file: PathBuf,
    functions: u32,
}

impl ClosureEstimate {
    fn load(cache_dir: &Path) -> Self {
        let file = cache_dir.join(CLOSURE_FILE);
        let functions = std::fs::read_to_string(&file).ok().and_then(|text| text.trim().parse().ok()).filter(|&n| n > 0).unwrap_or(CLOSURE_SEED);
        Self { file, functions }
    }

    fn record(&self, reached: u32) {
        let next = (u64::from(self.functions) + 3 * u64::from(reached)) / 4;
        // Only the bar depends on it: a folder that cannot keep it keeps the old estimate.
        let _ = std::fs::create_dir_all(self.file.parent().unwrap_or(Path::new("."))).and_then(|()| std::fs::write(&self.file, next.to_string()));
    }
}

/// A pack's phases and steps as the build's own, each phase from its floor to its top.
struct PackSteps<'a> {
    tell: &'a mut dyn FnMut(BuildStep),
    phase: BuildPhase,
    compiled: u32,
    total: u32,
}

impl PackProgress for PackSteps<'_> {
    fn phase(&mut self, phase: PackPhase) {
        self.phase = match phase { PackPhase::Optimizing => BuildPhase::Optimizing, PackPhase::Packing => BuildPhase::Packing, PackPhase::Compressing => BuildPhase::Compressing };
        self.step(0, 1);
    }

    fn step(&mut self, done: u64, total: u64) {
        let (floor, top) = (self.phase.floor(), self.phase.top());
        let percent = floor + (u64::from(top - floor) * done.min(total) / total.max(1)) as u8;
        (self.tell)(BuildStep { phase: self.phase, percent, compiled: self.compiled, total: self.total, current: String::new() });
    }
}

impl BuildStep {
    /// Only fixed steps and numbers cross the compiler boundary. Discovery's
    /// estimate is for the bar alone. The count shown is always the real one.
    fn relax_line(&mut self, line: &str, expect: RelaxExpect) -> bool {
        let Some(event) = line.strip_prefix("wasm-aot ") else { return false };
        let Some((percent, current, done, total)) = self.relax_step(event, expect) else { return false };
        self.percent = self.percent.max(percent);
        self.current = current;
        self.compiled = done;
        self.total = total;
        true
    }

    fn relax_step(&self, event: &str, expect: RelaxExpect) -> Option<(u8, String, u32, u32)> {
        let scale = |start: u8, span: u8, done: u32, total: u32| {
            start + (u64::from(done.min(total)) * u64::from(span) / u64::from(total.max(1))) as u8
        };
        let counts = |args: &str| {
            let (n, size) = args.split_once(' ')?;
            let (n, size) = (n.parse::<u32>().ok()?, size.parse::<u32>().ok()?);
            (n <= size && size > 0).then_some((n, size))
        };
        // A previous output predicts a short build, never a cache hit. If
        // validation fails, spread discovery over the remaining range to 55%.
        let (resolve, check, exports, cache) = if expect.previous_build { (19, 25, 30, 35) } else { (7, 8, 9, 10) };
        let (percent, current) = match event {
            "workspace" => (5, "wasm-workspace"),
            "loading" => (6, "wasm-crates"),
            "resolve" => (resolve, "wasm-resolve"),
            "check" => (check, "wasm-check"),
            "exports" => (exports, "wasm-exports"),
            "start" | "cache read" | "cache integrity" | "cache configuration" | "cache key" | "cache inputs" => (cache, "wasm-cache"),
            "cache edit" | "cache references" => (cache + 1, "wasm-edit"),
            "cache inline" => (38, "wasm-reuse"),
            "cache bodies" => (40, "wasm-cached-calls"),
            "cache abi" => (62, "wasm-link"),
            "cache data" => (65, "wasm-data"),
            "cache place" => (66, "wasm-write"),
            "discover" => (cache, "wasm-compile"),
            "closure" | "retire" => (55, "wasm-optimize"),
            "loops" => (72, "wasm-optimize"),
            "optimized" => (72, "wasm-save"),
            "assemble" => (73, "wasm-assemble"),
            "abi" => (77, "wasm-link"),
            "data" => (78, "wasm-data"),
            "place" => (79, "wasm-write"),
            "emit" | "cache emit" => (80, "wasm-verify"),
            "cache publish" => (81, "wasm-finish"),
            _ => {
                let (kind, args) = event.split_once(' ')?;
                return Some(match kind {
                    "functions" => {
                        let n = args.parse::<u32>().ok()?;
                        if n == 0 || self.current == "wasm-compile" && n <= self.compiled { return None }
                        // A closure past the estimate still creeps, short of the end of discovery.
                        (scale(cache, 55 - cache, n, expect.closure.max(n + n / 16)), "wasm-compile".into(), n, 0)
                    }
                    // Older hosts say the count once.
                    "reuse" => match counts(args) {
                        Some((n, size)) => (scale(38, 2, n, size), "wasm-reuse".into(), n, size),
                        None => (39, "wasm-reuse".into(), args.parse().ok()?, 0),
                    },
                    "loops" => {
                        let (n, size) = counts(args)?;
                        (scale(69, 3, n, size), "wasm-optimize".into(), n, size)
                    }
                    "snapshot" => {
                        let (n, size) = counts(args)?;
                        (scale(72, 1, n, size), "wasm-save".into(), n, size)
                    }
                    "assemble" => {
                        let (n, size) = counts(args)?;
                        (scale(73, 1, n, size), "wasm-assemble".into(), n, size)
                    }
                    "crates" => {
                        let (n, size) = counts(args)?;
                        (scale(6, resolve - 6, n, size), "wasm-crates".into(), n, size)
                    }
                    // A round and how far it is; older hosts say the round alone.
                    "calls" => {
                        let (round, (n, size)) = match args.split_once(' ') {
                            Some((round, args)) => (round, counts(args)?),
                            None => (args, (0, 1)),
                        };
                        let round @ 1..=3 = round.parse::<u8>().ok()? else { return None };
                        let r = usize::from(round - 1);
                        if self.current == "wasm-cached-calls" {
                            let bands = [40, 54, 59, 62];
                            (scale(bands[r], bands[r + 1] - bands[r], n, size), "wasm-cached-calls".into(), round.into(), 0)
                        } else {
                            (scale(74 + round - 1, 1, n, size), "wasm-calls".into(), round.into(), 0)
                        }
                    }
                    "link" | "cached-link" => {
                        let (n, size) = counts(args)?;
                        let percent = if kind == "link" { scale(77, 1, n, size) } else { scale(62, 3, n, size) };
                        (percent, "wasm-link".into(), n, size)
                    }
                    "optimize" => {
                        let (pass, args) = args.split_once(' ')?;
                        let pass = pass.parse::<u8>().ok()?;
                        let (n, size) = counts(args)?;
                        // The last 15% of the first round takes about half its time.
                        let split = (u64::from(size) * 85 / 100) as u32;
                        let percent = match pass {
                            1 if n <= split => scale(55, 6, n, split),
                            1 => scale(61, 7, n - split, size - split),
                            // A round past the sixth shares its band: the words go on, the bar holds.
                            2..=u8::MAX => scale(66 + pass.min(6), 1, n, size),
                            _ => return None,
                        };
                        (percent, format!("wasm-optimize-{pass}"), n, size)
                    }
                    // Older hosts report only the number of call sites per round.
                    "inline" if !self.current.starts_with("wasm-optimize-") && args.parse::<u32>().is_ok() =>
                        (64, "wasm-optimize".into(), 0, 0),
                    _ => return None,
                })
            }
        };
        Some((percent, current.into(), 0, 0))
    }
}

/// Lets a running build be stopped: it holds the child process to kill.
#[derive(Default)]
pub struct BuildStop {
    stopped: std::sync::atomic::AtomicBool,
    child: Mutex<Option<Child>>,
}

impl BuildStop {
    pub fn stopped(&self) -> bool { self.stopped.load(std::sync::atomic::Ordering::Acquire) }

    fn stop(&self) {
        self.stopped.store(true, std::sync::atomic::Ordering::Release);
        if let Some(child) = self.child.lock().unwrap().as_mut() { let _ = child.kill(); }
    }
}

/// What checks this computer, then compiles, packs and commits a bundle.
pub trait WasmCompileDriver: Send + Sync + 'static {
    /// The source checkout a build would use, found without starting a process; `None` when
    /// there is none (a packaged app).
    fn workspace(&self) -> Option<PathBuf>;
    fn build_mode(&self, _toolchain: Option<&ToolchainMode>) -> &'static str { "" }
    fn preflight(&self) -> Result<PreflightResult, (NotReadyReason, String)>;
    /// Builds and commits a bundle into `cache_dir`, its manifest stamped with
    /// `source_fingerprint`; returns the archive's SHA-256.
    fn build(&self, plan: &PreflightResult, profile: PackProfile, cache_dir: &Path, source_fingerprint: Option<&str>, stop: &BuildStop,
             step: &mut dyn FnMut(BuildStep)) -> Result<[u8; 32], String>;
}

/// Runs one program for the preflight and returns its standard output, or `None` when it is
/// not there, fails or takes longer than three seconds.
pub type Probe<'a> = &'a dyn Fn(&str, &[&str]) -> Option<String>;

fn run_probe(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                child.stdout.take()?.read_to_string(&mut out).ok()?;
                return status.success().then_some(out)
            }
            Ok(None) if started.elapsed() < PROBE_TIMEOUT => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None
            }
        }
    }
}

/// Check the selected compiler without starting a build or installing anything.
fn preflight_check(workspace: Option<PathBuf>, compiler: Compiler, probe: Probe) -> Result<PreflightResult, (NotReadyReason, String)> {
    let workspace_root = workspace.ok_or((NotReadyReason::NotBuilt, "source workspace not found".to_owned()))?;
    let toolchain = compiler.probe(&workspace_root, probe).map_err(|why| (NotReadyReason::MissingToolchain, why))?;
    Ok(PreflightResult { workspace_root, toolchain })
}

/// Reads cargo's build plan and its JSON messages into counts and a percentage.
#[derive(Debug, Default)]
pub struct CargoProgress {
    package: &'static str,
    pub compiled: u32,
    pub total: u32,
    /// The last crate named, already sanitized.
    pub current: String,
    pub percent: u8,
    /// The linked module, from the client crate's own artifact message.
    pub linked_wasm: Option<PathBuf>,
    pub success: Option<bool>,
}

impl CargoProgress {
    /// The number of units in `cargo build --unit-graph`'s output.
    pub fn units(unit_graph: &[u8]) -> Option<u32> {
        let graph = json::parse(unit_graph).ok()?;
        u32::try_from(graph.get("units")?.as_arr()?.len()).ok().filter(|&units| units != 0)
    }

    pub fn new(package: &'static str, total: Option<u32>) -> Self { Self { package, total: total.unwrap_or(UNITS_GUESS), percent: BuildPhase::Compiling.floor(), ..Self::default() } }

    /// Takes one line of `--message-format=json-render-diagnostics`. Returns whether the
    /// counts moved. A line that is not JSON (a rendered diagnostic) moves nothing.
    pub fn line(&mut self, line: &str) -> bool {
        let Ok(message) = json::parse(line.as_bytes()) else { return false };
        match message.get("reason").and_then(json::Value::as_str) {
            Some("compiler-artifact") => {
                let target = message.get("target");
                let name = target.and_then(|t| t.get("name")).and_then(json::Value::as_str).unwrap_or("");
                let is_bin = target.and_then(|t| t.get("kind")).and_then(json::Value::as_arr)
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str() == Some("bin")));
                if name == self.package && is_bin {
                    self.linked_wasm = message.get("filenames").and_then(json::Value::as_arr).and_then(|files|
                        files.iter().filter_map(json::Value::as_str).find(|file| file.ends_with(".wasm"))).map(PathBuf::from);
                }
                self.count(name, name == self.package && is_bin)
            }
            Some("build-script-executed") => self.count("", false),
            Some("build-finished") => {
                self.success = message.get("success").and_then(json::Value::as_bool);
                false
            }
            _ => false,
        }
    }

    fn count(&mut self, name: &str, last: bool) -> bool {
        self.compiled += 1;
        // A plan that undercounted grows with the build; the bar never reaches its end early.
        self.total = self.total.max(self.compiled + u32::from(!last));
        let name = sanitize_step(name);
        if !name.is_empty() { self.current = name.to_owned(); }
        let scaled = 5 + (u64::from(self.compiled.min(self.total)) * 75 / u64::from(self.total.max(1))) as u8;
        self.percent = self.percent.max(if last { 81 } else { scaled.min(80) });
        true
    }

    pub fn step(&self) -> BuildStep {
        BuildStep { phase: BuildPhase::Compiling, percent: self.percent, compiled: self.compiled, total: self.total, current: self.current.clone() }
    }
}

/// Decides which progress reports are told: the first, every change of phase, and otherwise
/// one each [`BUILD_PROGRESS_MIN_INTERVAL`].
#[derive(Default)]
pub struct ProgressThrottle {
    told: Option<(Instant, BuildPhase)>,
}

impl ProgressThrottle {
    pub fn admits(&mut self, phase: BuildPhase, now: Instant) -> bool {
        let tell = self.told.is_none_or(|(at, last)| last != phase || now.saturating_duration_since(at) >= BUILD_PROGRESS_MIN_INTERVAL);
        if tell { self.told = Some((now, phase)); }
        tell
    }
}

/// Compiles in a process of its own: the checkout's `makepad wasm-aot`, or cargo when rustc is
/// chosen. The selection stays fixed for the lifetime of the builder and its fingerprint cache.
pub struct SubprocessDriver {
    pub spec: &'static BundleSpec,
    /// The source checkout ([`bundle::locate_workspace_root`]).
    pub workspace: Option<PathBuf>,
    pub compiler: Result<Compiler, String>,
    /// Unshared memory: what a browser runs on a plain `http://` page.
    pub single_threaded: bool,
}

impl WasmCompileDriver for SubprocessDriver {
    fn workspace(&self) -> Option<PathBuf> { self.workspace.clone() }

    fn build_mode(&self, toolchain: Option<&ToolchainMode>) -> &'static str {
        let threaded = !self.single_threaded && !matches!(toolchain, Some(ToolchainMode::PrebuiltStd { .. }));
        self.compiler.as_ref().map_or("invalid", |compiler| compiler.mode(threaded))
    }

    fn preflight(&self) -> Result<PreflightResult, (NotReadyReason, String)> {
        let compiler = self.compiler.clone().map_err(|e| (NotReadyReason::MissingToolchain, e))?;
        preflight_check(self.workspace(), compiler, &run_probe)
    }

    fn build(&self, plan: &PreflightResult, profile: PackProfile, cache_dir: &Path, source_fingerprint: Option<&str>, stop: &BuildStop,
             step: &mut dyn FnMut(BuildStep)) -> Result<[u8; 32], String> {
        let spec = self.spec;
        let prepare = |percent| BuildStep { phase: BuildPhase::Preparing, percent, compiled: 0, total: 0, current: String::new() };
        step(prepare(0));
        // Its own target folder: it never waits on the desktop build's lock.
        let mut target_dir = plan.workspace_root.join("target").join(format!("{}-wasm-build", spec.stem));
        if self.single_threaded { target_dir.push("single"); }
        let target = plan.toolchain.target(&plan.workspace_root, &target_dir, !self.single_threaded, profile)?;
        let mode = target.compiler().mode(target.threaded());
        let build = || build_command(spec, &plan.workspace_root, &target_dir, &target);
        let mut command = build();
        step(prepare(2));
        let mut cargo = match target.compiler() {
            Compiler::Relax => {
                command.env("RELAX_WASM_PROGRESS", "1");
                None
            }
            Compiler::Rustc => {
                if !self.single_threaded && !target.threaded() {
                    eprintln!("wasm_builder: building for one thread (install rust-src for multicore workers)");
                }
                let plan_out = build().env("RUSTC_BOOTSTRAP", "1")
                    .args(["--unit-graph", "-Z", "unstable-options"]).stderr(Stdio::null()).output();
                command.arg("--message-format=json-render-diagnostics");
                Some(CargoProgress::new(spec.package, plan_out.ok().filter(|out| out.status.success()).and_then(|out| CargoProgress::units(&out.stdout))))
            }
        };
        let closure = cargo.is_none().then(|| ClosureEstimate::load(cache_dir));
        let expect = RelaxExpect { previous_build: cargo.is_none() && target.linked(spec, &target_dir).is_file(),
            closure: closure.as_ref().map_or(CLOSURE_SEED, |c| c.functions) };
        step(prepare(4));
        let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("starting {mode}: {e}"))?;
        let stdout = child.stdout.take().ok_or("compiler has no output")?;
        let stderr = child.stderr.take().ok_or("compiler has no diagnostics")?;
        // Drain diagnostics as they come so the compiler never blocks on a full pipe. Their
        // tail is kept for this computer's own report.
        let (tail_out, tail_in) = mpsc::channel();
        let drain = std::thread::Builder::new().name("wasm build diagnostics".into()).spawn(move || {
            let mut tail = Vec::new();
            let mut buf = [0u8; 8192];
            let mut stderr = stderr;
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 { break }
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > 2 * STDERR_TAIL { tail.drain(..tail.len() - STDERR_TAIL); }
            }
            let start = tail.len().saturating_sub(STDERR_TAIL);
            let _ = tail_out.send(String::from_utf8_lossy(&tail[start..]).into_owned());
        }).map_err(|e| format!("diagnostics reader: {e}"))?;
        *stop.child.lock().unwrap() = Some(child);
        let mut progress = cargo.as_ref().map_or_else(|| BuildStep {
            phase: BuildPhase::Compiling, percent: BuildPhase::Compiling.floor(), compiled: 0, total: 0, current: "wasm-workspace".into(),
        }, CargoProgress::step);
        step(progress.clone());
        // Discovery's last count is the closure it reached.
        let mut reached = 0;
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(cargo) = &mut cargo {
                if !cargo.line(&line) { continue }
                progress = cargo.step();
            } else if !progress.relax_line(&line, expect) { continue }
            if progress.current == "wasm-compile" { reached = progress.compiled; }
            step(progress.clone());
        }
        let status = stop.child.lock().unwrap().take().map(|mut child| child.wait());
        let _ = drain.join();
        let diagnostics = tail_in.try_recv().unwrap_or_default();
        if stop.stopped() { return Err("the build was stopped".into()) }
        if !matches!(status, Some(Ok(status)) if status.success()) || cargo.as_ref().is_some_and(|p| p.success == Some(false)) {
            return Err(format!("{mode} build failed\n{diagnostics}"))
        }
        if let Some(closure) = closure.filter(|_| reached > 0) { closure.record(reached); }
        let linked = match cargo {
            Some(p) => p.linked_wasm.ok_or("cargo reported no linked wasm module")?,
            None => target.linked(spec, &target_dir),
        };

        let mut pack_steps = PackSteps { tell: &mut *step, phase: BuildPhase::Optimizing, compiled: progress.compiled, total: progress.total };
        let mut bundle = pack::pack_mtwb_from_linked_wasm(spec, &plan.workspace_root, &linked, profile, mode, Some(target.threaded()), &mut pack_steps)?;
        // The sources as they were before compilation started: an edit made during the build is
        // newer than this bundle, and the next ask builds it.
        bundle.manifest.source_fingerprint = source_fingerprint.map(str::to_owned);
        if stop.stopped() { return Err("the build was stopped".into()) }
        step(BuildStep { phase: BuildPhase::Compressing, percent: 99, compiled: progress.compiled, total: progress.total, current: String::new() });
        pack::write_bundle_atomic(spec, cache_dir, &bundle).map_err(|e| format!("committing the bundle: {e}"))?;
        Ok(bundle.manifest.sha256)
    }
}

/// A host with no Wasm compiler of its own. A bundle made elsewhere is still held against the
/// sources here, so a page can say that it is older than they are.
pub struct NoCompiler {
    pub workspace: Option<PathBuf>,
    /// The mode the bundle was built in ([`Compiler::mode`]): its fingerprint covers it.
    pub mode: &'static str,
    pub why: &'static str,
}

impl WasmCompileDriver for NoCompiler {
    fn workspace(&self) -> Option<PathBuf> { self.workspace.clone() }
    fn build_mode(&self, _: Option<&ToolchainMode>) -> &'static str { self.mode }
    fn preflight(&self) -> Result<PreflightResult, (NotReadyReason, String)> { Err((NotReadyReason::MissingToolchain, self.why.into())) }
    fn build(&self, _: &PreflightResult, _: PackProfile, _: &Path, _: Option<&str>, _: &BuildStop, _: &mut dyn FnMut(BuildStep)) -> Result<[u8; 32], String> {
        Err(self.why.into())
    }
}

fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64 }

struct BuilderInner {
    state: BuildState,
    next_id: u64,
    /// A missing toolchain or source checkout: the answer for the rest of this run.
    sticky: Option<(NotReadyReason, String)>,
    plan: Option<PreflightResult>,
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

enum Job {
    /// A build that was asked for: its state is already `Building`.
    Build { build_id: u64, profile: PackProfile, target_fp: Option<String> },
    /// The app started with a bundle in its cache: build it again if it is older than its sources.
    StartupCheck,
}

struct Shared {
    spec: &'static BundleSpec,
    cache_dir: PathBuf,
    driver: Arc<dyn WasmCompileDriver>,
    wake: Arc<dyn Fn(BuildEvent) + Send + Sync>,
    inner: Mutex<BuilderInner>,
    /// Never held together with `inner`.
    fingerprints: Mutex<SourceFingerprintCache>,
    stop: BuildStop,
}

impl Shared {
    /// The sources' fingerprint by a walk now, for a build about to start.
    fn fingerprint_now(&self, workspace_root: &Path) -> Option<String> {
        let mut cache = self.fingerprints.lock().unwrap();
        let fingerprint = cache.compute_now(workspace_root).ok();
        cache.flush_if_dirty();
        fingerprint
    }
}

pub struct BundleBuilder {
    shared: Arc<Shared>,
    /// Whether a browser's arrival or an opened link may start a build.
    auto: bool,
}

impl BundleBuilder {
    /// `wake` hears every report, on the build thread. Without `auto`, building is left to the
    /// host's own [`BuildTrigger::HostRebuild`].
    pub fn new(spec: &'static BundleSpec, cache_dir: PathBuf, wake: Arc<dyn Fn(BuildEvent) + Send + Sync>, driver: Arc<dyn WasmCompileDriver>, auto: bool) -> Self {
        let inner = BuilderInner { state: BuildState::Idle, next_id: 1, sticky: None, plan: None, jobs: None, thread: None };
        let fingerprints = Mutex::new(SourceFingerprintCache::new(spec, Some(cache_dir.join(FINGERPRINT_CACHE_FILE))).with_build_mode(driver.build_mode(None)));
        Self { shared: Arc::new(Shared { spec, cache_dir, driver, wake, inner: Mutex::new(inner), fingerprints, stop: BuildStop::default() }), auto }
    }

    /// The fingerprint a bundle must carry to be current, or `None` when no bundle is ever
    /// held against its sources: building is left to the host, or there is no source checkout
    /// (a packaged app). Then a bundle that is there serves as it is.
    ///
    /// A walk of the sources costs one `stat` a file (about 2 ms), at most once each
    /// [`bundle::FINGERPRINT_RECHECK_MIN_INTERVAL`]; the first walk with no
    /// cache file reads every file once.
    pub fn expected_fingerprint(&self) -> Option<String> {
        if !self.auto { return None }
        let root = self.shared.driver.workspace()?;
        let mut cache = self.shared.fingerprints.lock().unwrap();
        let fingerprint = cache.current(&root).ok();
        cache.flush_if_dirty();
        fingerprint
    }

    /// The next [`Self::expected_fingerprint`] walks the sources, as it does once the recheck
    /// interval has passed.
    pub fn recheck_sources(&self) { self.shared.fingerprints.lock().unwrap().expire_recent(); }

    /// At the app's start: when the cache holds a bundle, has the build thread hold it
    /// against the sources and build it again if it is older. The check runs on that thread,
    /// preflight and first walk included; the caller waits for nothing. Without a bundle in
    /// the cache, a source checkout or the host's leave to build, it does nothing at all.
    pub fn startup_stale_check(&self) {
        if !self.auto || !self.shared.cache_dir.join(self.shared.spec.meta_file()).is_file() || self.shared.driver.workspace().is_none() { return }
        let mut inner = self.shared.inner.lock().unwrap();
        if matches!(inner.state, BuildState::Idle) && self.start_thread(&mut inner).is_ok() {
            let _ = inner.jobs.as_ref().unwrap().send(Job::StartupCheck);
        }
    }

    fn start_thread(&self, inner: &mut BuilderInner) -> std::io::Result<()> {
        if inner.jobs.is_some() { return Ok(()) }
        let (jobs, queue) = mpsc::channel();
        let shared = self.shared.clone();
        inner.thread = Some(std::thread::Builder::new().name("wasm build".into()).spawn(move || run(shared, queue))?);
        inner.jobs = Some(jobs);
        Ok(())
    }

    pub fn spec(&self) -> &'static BundleSpec { self.shared.spec }

    pub fn cache_dir(&self) -> &Path { &self.shared.cache_dir }

    pub fn snapshot(&self) -> BuildState { self.shared.inner.lock().unwrap().state.clone() }

    /// Starts a build unless one runs, and returns the state a caller acts on.
    /// - While one runs, that build's state: every caller follows the one build.
    /// - After a failure, within its cooldown, the failure: only the host's Rebuild starts anew.
    /// - A ready bundle stands unless the host asks for a rebuild.
    /// - With building left to the host, or a toolchain known to be missing, nothing starts.
    pub fn ensure_building(&self, trigger: BuildTrigger, profile: PackProfile) -> BuildState {
        self.ensure_building_for_fingerprint(trigger, profile, None)
    }

    /// [`Self::ensure_building`] for sources with the fingerprint `target_fp`:
    /// - a ready bundle built from other sources is built again;
    /// - a failure of these same sources holds its whole cooldown, however often a browser asks;
    /// - a failure of other sources (the host changed a file since) gives way once
    ///   [`STALE_RETRY_MIN_GAP`] has passed, so a fix is built without waiting out the cooldown.
    pub fn ensure_building_for_fingerprint(&self, trigger: BuildTrigger, profile: PackProfile, target_fp: Option<String>) -> BuildState {
        self.ensure_at(trigger, profile, target_fp, Instant::now())
    }

    fn ensure_at(&self, trigger: BuildTrigger, profile: PackProfile, target_fp: Option<String>, now: Instant) -> BuildState {
        let mut inner = self.shared.inner.lock().unwrap();
        let rebuild = trigger == BuildTrigger::HostRebuild;
        match &inner.state {
            BuildState::Building(_) => return inner.state.clone(),
            BuildState::Failed { cooldown_until, failed_at, failed_fingerprint, .. } if !rebuild => {
                let changed = target_fp.is_some() && target_fp != *failed_fingerprint && now >= *failed_at + STALE_RETRY_MIN_GAP;
                if now < *cooldown_until && !changed { return inner.state.clone() }
            }
            BuildState::Ready { source_fingerprint, .. } if !rebuild => {
                if target_fp.is_none() || target_fp == *source_fingerprint { return inner.state.clone() }
            }
            _ => {}
        }
        if !rebuild {
            if !self.auto { return BuildState::Idle }
            if let Some((reason, local_error)) = inner.sticky.clone() {
                // Told again without asking again: no process is started for it.
                inner.state = BuildState::Failed { build_id: 0, reason, failed_fingerprint: target_fp, local_error, failed_at: now,
                    cooldown_until: now + BUILD_FAILURE_COOLDOWN };
                return inner.state.clone()
            }
        } else {
            inner.sticky = None;
            inner.plan = None;
        }
        if self.shared.stop.stopped() { return inner.state.clone() }
        let build_id = inner.next_id;
        inner.next_id += 1;
        if let Err(e) = self.start_thread(&mut inner) {
            inner.state = BuildState::Failed { build_id, reason: NotReadyReason::BuildFailed, failed_fingerprint: target_fp,
                local_error: format!("build thread: {e}"), failed_at: now, cooldown_until: now + BUILD_FAILURE_COOLDOWN };
            return inner.state.clone()
        }
        let updating = matches!(trigger, BuildTrigger::StaleRebuild | BuildTrigger::StartupStaleRebuild);
        inner.state = BuildState::Building(BuildProgress::begin(build_id, updating));
        let _ = inner.jobs.as_ref().unwrap().send(Job::Build { build_id, profile, target_fp });
        inner.state.clone()
    }

    /// A bundle this builder made is gone from its folder: the next ask may build again.
    pub fn forget_ready(&self) {
        let mut inner = self.shared.inner.lock().unwrap();
        if matches!(inner.state, BuildState::Ready { .. }) { inner.state = BuildState::Idle; }
    }

    /// Stops a running build, reaps its process and ends the thread. The app calls it at exit.
    pub fn shutdown(&self) {
        self.shared.stop.stop();
        let thread = {
            let mut inner = self.shared.inner.lock().unwrap();
            inner.jobs = None;
            inner.thread.take()
        };
        if let Some(thread) = thread { let _ = thread.join(); }
        pack::remove_stale_stage_files(self.shared.spec, &self.shared.cache_dir);
    }
}

impl Drop for BundleBuilder {
    fn drop(&mut self) { self.shutdown(); }
}

fn run(shared: Arc<Shared>, queue: mpsc::Receiver<Job>) {
    while let Ok(job) = queue.recv() {
        if shared.stop.stopped() { return }
        let preflight = || {
            let plan = shared.inner.lock().unwrap().plan.clone();
            if let Some(plan) = plan { return Ok(plan) }
            let plan = shared.driver.preflight()?;
            // A prebuilt rustc std can only supply the single-threaded bundle.
            shared.fingerprints.lock().unwrap().set_build_mode(shared.driver.build_mode(Some(&plan.toolchain)));
            shared.inner.lock().unwrap().plan = Some(plan.clone());
            Ok::<_, (NotReadyReason, String)>(plan)
        };
        let (build_id, profile, target_fp) = match job {
            Job::Build { build_id, profile, target_fp } => (build_id, profile, target_fp),
            Job::StartupCheck => {
                // Nobody waits for this: whatever is missing is found again when a browser asks.
                let Ok(plan) = preflight() else { continue };
                let Some(expected) = shared.fingerprint_now(&plan.workspace_root) else { continue };
                let built = std::fs::read(shared.cache_dir.join(shared.spec.meta_file())).ok().and_then(|meta| BundleManifest::from_json(shared.spec, &meta));
                // No whole bundle, or a current one: nothing to replace.
                if built.is_none_or(|manifest| manifest.source_fingerprint.as_deref() == Some(expected.as_str())) { continue }
                let mut inner = shared.inner.lock().unwrap();
                // A browser or the host asked meanwhile: that build is the one.
                if !matches!(inner.state, BuildState::Idle) { continue }
                let build_id = inner.next_id;
                inner.next_id += 1;
                let progress = BuildProgress::begin(build_id, true);
                inner.state = BuildState::Building(progress.clone());
                drop(inner);
                (shared.wake)(BuildEvent::Progress(progress));
                (build_id, PackProfile::OnDemand, Some(expected))
            }
        };
        let started = Instant::now();
        let fail = |reason: NotReadyReason, local_error: String, sticky: bool, failed_fingerprint: Option<String>| {
            let now = Instant::now();
            let mut inner = shared.inner.lock().unwrap();
            if sticky { inner.sticky = Some((reason, local_error.clone())); }
            inner.state = BuildState::Failed { build_id, reason, failed_fingerprint, local_error: local_error.clone(), failed_at: now,
                cooldown_until: now + BUILD_FAILURE_COOLDOWN };
            drop(inner);
            eprintln!("wasm build {build_id}: {}: {local_error}", reason.wire_str());
            (shared.wake)(BuildEvent::Failed { build_id, reason, retry_after_secs: BUILD_FAILURE_COOLDOWN.as_secs() as u32, local_error });
        };
        let mut throttle = ProgressThrottle::default();
        let mut step = |step: BuildStep| {
            let now = Instant::now();
            let mut inner = shared.inner.lock().unwrap();
            let BuildState::Building(progress) = &mut inner.state else { return };
            if progress.build_id != build_id || step.phase < progress.phase { return }
            let told = progress.advance(step, started, now, &mut throttle).then(|| progress.clone());
            drop(inner);
            if let Some(progress) = told { (shared.wake)(BuildEvent::Progress(progress)); }
        };
        // The toolchain probe and the walk of the sources can take seconds: the bar moves first.
        step(BuildStep { phase: BuildPhase::Preparing, percent: 1, compiled: 0, total: 0, current: String::new() });
        let plan = match preflight() {
            Ok(plan) => plan,
            // What is not installed, or not checked out, will not appear while the app runs.
            Err((reason, local)) => { fail(reason, local, matches!(reason, NotReadyReason::MissingToolchain | NotReadyReason::NotBuilt), target_fp); continue }
        };
        // The sources as they are before the build starts. An edit made while it runs gives the
        // next ask another fingerprint, and that ask builds it: no edit is lost.
        let pre_build_fp = shared.fingerprint_now(&plan.workspace_root).or(target_fp);
        match shared.driver.build(&plan, profile, &shared.cache_dir, pre_build_fp.as_deref(), &shared.stop, &mut step) {
            Ok(sha256) => {
                shared.inner.lock().unwrap().state = BuildState::Ready { build_id, sha256, finished_unix_ms: unix_ms(), source_fingerprint: pre_build_fp };
                (shared.wake)(BuildEvent::Finished { build_id, bundle_dir: shared.cache_dir.clone() });
            }
            Err(_) if shared.stop.stopped() => return,
            Err(local) => fail(NotReadyReason::BuildFailed, local, false, pre_build_fp),
        }
    }
}

#[cfg(test)]
#[path = "builder_tests.rs"]
mod tests;
