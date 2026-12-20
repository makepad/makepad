#![forbid(unsafe_code)]

//! What the `cts-web` suites (WebAudio WPT, Khronos WebGL 1/2, WebGPU CTS) share: the headless
//! page configuration, a session that drives one page to its harness's completion signal, a pool
//! of worker threads with per-case panic isolation and a wall-clock bound, and the report.
//!
//! Nothing here opens a window. Pages draw through `HalGpuBackend`'s offscreen device (or no GPU),
//! and live WebAudio contexts render into [`SilentAudioSink`], a host output that plays nothing.
//!
//! Time inside a page is virtual: timers and animation frames advance the session clock, at most
//! one frame (16 ms) per loop step, while fetches, decodes and GPU work run in real time. The same
//! clock drives the audio sink, which renders the 48 kHz quanta each step covers. Input a page asks
//! for through `testdriver-vendor.js` is delivered to it between steps. A page with
//! nothing scheduled and no wakeup for [`CtsRunConfig::idle_grace`] counts as stalled.
//!
//! A page's wall-clock deadline interrupts its JavaScript through the session's abort handle, and
//! a worker starts a fresh session after any case that did not finish cleanly (deadline, stall,
//! crash, abort), so no realm, storage or half-loaded document outlives the case that made it.

pub use crate::cts_web_report::{CtsCluster, CtsDirSummary, CtsReport};
use crate::cts_web_devices::FakeDevices;
use crate::cts_web_report::first_line;
use crate::cts_web_server::{CtsServeConfig, CtsServer, CtsTransport};
use crate::testdriver::{self, reply_script, Command, TestDriver};
use makepad_web_gpu_core::{HalBackendMode, HalGpuBackend};
use makepad_web_paint::SoftwareTextMeasurer;
use makepad_web_runtime::{
    AudioAutoplayPolicy, GpuBackend, MediaDevicePolicy, PageSession, PermissionScope, RtcPolicyConfig, RuntimeConfig, RuntimeEvent, WakeFn, WebAudioPolicy,
    WebGpuPolicy, WebRtcPolicy,
};
use makepad_web_types::media::{
    AudioOutputHandle, AudioOutputSlot, AudioRenderSource, MediaCodecSupport, MediaDecodeBackend, MediaDecodeError,
    MediaDecoderSession, VideoHandle,
};
use makepad_web_types::{GpuLimits, PageCommand, PageEvent, Size};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const FRAME: Duration = Duration::from_millis(16);
/// How far virtual time may run ahead of the wall clock: `MAX_SPEEDUP` times it plus the slack.
const MAX_SPEEDUP: u32 = 16;
const VIRTUAL_SLACK: Duration = Duration::from_millis(500);
/// How long the server may owe answers without a break and still hold virtual time to the wall
/// clock: past its longest delay, so that a request it never answers cannot stall the page clock.
const MAX_REQUEST_HOLD: Duration = Duration::from_secs(6);
/// Back-to-back steps of work due now before the driver sleeps between them.
const MAX_DUE_NOW_STEPS: u32 = 256;
/// The virtual time a page that stays due now gets per step.
const DUE_NOW_STEP: Duration = Duration::from_millis(1);
/// How long past its deadline a case's JavaScript may run before the watchdog interrupts it: the
/// driver notices a deadline itself (and its verdict's diagnostic eval runs in this window), so
/// this only catches a script that never yields.
const ABORT_GRACE: Duration = Duration::from_millis(250);
/// What the runtime logs (level 3) when it stopped a script: its budget, or the abort handle.
const SCRIPT_ABORTED: &str = "Script aborted";
/// The longest console line a session keeps (a longer one is cut) and the most console text per
/// navigation: past that the page counts as crashed, so a runaway logger cannot exhaust the runner.
const MAX_CONSOLE_LINE_BYTES: usize = 1 << 20;
const MAX_CONSOLE_BYTES: usize = 256 << 20;
/// The JS op budget a CTS page's scripts and turns get unless the suite or `--ops-budget` says
/// otherwise.
pub const DEFAULT_JS_OPS_BUDGET: u64 = 500_000_000;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

type RenderSlot = Arc<Mutex<Option<Box<dyn AudioRenderSource>>>>;

/// The host output every live `AudioContext` of a session renders into: it plays nothing, and
/// [`CtsSession::drive`] pulls 48 kHz quanta from it as virtual time advances, so `currentTime`
/// moves, analysers see samples and `ended` fires, on the page's own clock. It decodes media only
/// through the host decoders [`with_host_decoders`](Self::with_host_decoders) gives it.
#[derive(Clone, Default)]
pub struct SilentAudioSink {
    slots: Arc<Mutex<Vec<RenderSlot>>>,
    first_attached: Arc<Mutex<Option<Instant>>>,
    decoders: Option<Arc<makepad_web_media_host::HostMediaBackend>>,
}

struct SinkSlot(RenderSlot);

impl AudioOutputSlot for SinkSlot {
    fn set_muted(&self, _muted: bool) {}
    fn release(&self) -> Option<Box<dyn AudioRenderSource>> {
        lock(&self.0).take()
    }
}

impl MediaDecodeBackend for SilentAudioSink {
    fn capabilities(&self) -> MediaCodecSupport {
        self.decoders.as_ref().map_or_else(MediaCodecSupport::default, |d| d.capabilities())
    }
    fn create_session(&self, video: VideoHandle, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
        match &self.decoders {
            Some(d) => d.create_session(video, wake),
            None => Err(MediaDecodeError::UnsupportedCodec("this cts-web session decodes no media".into())),
        }
    }
    fn attach_audio_render(&self, source: Box<dyn AudioRenderSource>) -> Option<AudioOutputHandle> {
        let slot: RenderSlot = Arc::new(Mutex::new(Some(source)));
        lock(&self.slots).push(slot.clone());
        let mut first = lock(&self.first_attached);
        if first.is_none() {
            *first = Some(Instant::now());
        }
        Some(AudioOutputHandle::new(Box::new(SinkSlot(slot))))
    }
}

impl SilentAudioSink {
    /// A sink whose pages play `<video>` through the host's decoders, frames in CPU memory so
    /// `texImage2D(video)` reads them.
    pub fn with_host_decoders() -> Self {
        let options = makepad_web_media_host::HostMediaOptions { prefer_cpu_video: true };
        Self { decoders: Some(Arc::new(makepad_web_media_host::HostMediaBackend::with_options(options))), ..Self::default() }
    }

    pub const SAMPLE_RATE: u32 = 48_000;
    pub const QUANTUM: usize = 128;

    /// Clears the pending attach timestamp at the start of a navigation.
    pub fn reset_attached(&self) {
        *lock(&self.first_attached) = None;
    }

    /// Takes the timestamp when the first live context of this navigation attached.
    pub fn take_first_attached(&self) -> Option<Instant> {
        lock(&self.first_attached).take()
    }

    /// Contexts attached and not yet closed or released.
    pub fn live(&self) -> usize {
        lock(&self.slots).iter().filter(|s| lock(s).is_some()).count()
    }

    /// Renders `quanta` 128-frame quanta of every live context at 48 kHz and drops the output; a
    /// context that answers it closed leaves the sink.
    pub fn render(&self, quanta: u64, host_time_ns: u64) {
        // `<audio>` and `<video>` sound plays through the host's mixer, whose clock is theirs.
        if let Some(host) = &self.decoders {
            for q in 0..quanta {
                let (mut left, mut right) = ([0.0f32; Self::QUANTUM], [0.0f32; Self::QUANTUM]);
                let at = host_time_ns + q * Self::QUANTUM as u64 * 1_000_000_000 / Self::SAMPLE_RATE as u64;
                host.mixer().render(f64::from(Self::SAMPLE_RATE), at, &mut left, &mut right);
            }
        }
        let mut slots = lock(&self.slots);
        slots.retain(|slot| {
            let mut source = lock(slot);
            let Some(s) = source.as_mut() else { return false };
            for q in 0..quanta {
                let (mut left, mut right) = ([0.0f32; Self::QUANTUM], [0.0f32; Self::QUANTUM]);
                let at = host_time_ns + q * Self::QUANTUM as u64 * 1_000_000_000 / Self::SAMPLE_RATE as u64;
                if !s.render_add(Self::SAMPLE_RATE, at, &mut left, &mut right) {
                    *source = None;
                    return false;
                }
            }
            true
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CtsOutcome {
    Pass,
    Fail,
    Skip,
    Timeout,
    Error,
}

impl CtsOutcome {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
            Self::Timeout => "TIMEOUT",
            Self::Error => "ERROR",
        }
    }
}

/// One result inside a page: a testharness subtest, a WebGPU CTS case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtsSubtest {
    pub name: String,
    /// The harness's own word for it (`PASS`, `FAIL`, `pass`, `warn`, `skip`, `exception`, ...).
    pub status: String,
    pub message: Option<String>,
}

/// What a suite decided about one page.
#[derive(Clone, Debug)]
pub struct CtsVerdict {
    pub outcome: CtsOutcome,
    pub detail: String,
    pub subtests: Vec<CtsSubtest>,
}

impl CtsVerdict {
    pub fn new(outcome: CtsOutcome, detail: impl Into<String>) -> Self {
        Self { outcome, detail: detail.into(), subtests: Vec::new() }
    }
}

/// One page to run.
#[derive(Clone, Debug)]
pub struct CtsCase {
    /// Stable id: the test's path (with its variant) or its CTS query.
    pub id: String,
    /// The group it is summarized under (its directory, its CTS file's parent).
    pub dir: String,
    /// Path and query to navigate to on the suite's server.
    pub url_path: String,
    pub skip: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CtsCaseResult {
    pub id: String,
    pub dir: String,
    pub outcome: CtsOutcome,
    pub elapsed_us: u64,
    pub detail: String,
    pub subtests: Vec<CtsSubtest>,
}

/// Which GPU a run's pages get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuMode {
    /// The host's real GPU through an offscreen HAL session (no window).
    Hal,
    /// The HAL's in-process headless backend: no GPU, no raster. For logic only.
    HalHeadless,
    /// No GPU service: WebGL and WebGPU stay off.
    Off,
}

impl GpuMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hal" | "auto" => Some(Self::Hal),
            "headless" => Some(Self::HalHeadless),
            "off" | "none" => Some(Self::Off),
            _ => None,
        }
    }

    /// The GPU service for this mode under the browser's `GpuLimits`, with at most
    /// `contexts_per_origin` live WebGL/WebGPU contexts per origin when given.
    pub fn backend(self, contexts_per_origin: Option<u32>) -> Option<Arc<dyn GpuBackend>> {
        let limits = GpuLimits {
            max_contexts_per_origin: contexts_per_origin.unwrap_or(GpuLimits::DEFAULT.max_contexts_per_origin),
            ..GpuLimits::DEFAULT
        };
        match self {
            Self::Hal => Some(Arc::new(HalGpuBackend::with_mode_and_limits(HalBackendMode::Auto, limits))),
            Self::HalHeadless => Some(Arc::new(HalGpuBackend::with_mode_and_limits(HalBackendMode::Headless, limits))),
            Self::Off => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CtsRunConfig {
    pub threads: usize,
    /// Wall-clock bound on one page, from navigation to verdict.
    pub timeout: Duration,
    /// How long a page with nothing scheduled may wait for a fetch, decode or GPU wakeup.
    pub idle_grace: Duration,
    pub gpu: GpuMode,
    pub viewport: Size,
    /// One line per finished case on stderr.
    pub progress: bool,
    /// `--jit`: pages run their JavaScript and WebAssembly under the runtime's JIT
    /// (`RuntimeConfig::jit_enabled`).
    pub js_jit: bool,
    /// `--ops-budget`: the per-script and per-turn JS op budget; `None` is the suite's default
    /// ([`DEFAULT_JS_OPS_BUDGET`], raised by the WebGPU suite).
    pub js_ops_budget: Option<u64>,
    /// The most microtasks one checkpoint may run before the runtime stops the script; `None`
    /// keeps the runtime's default (raised by the WebGPU suite, whose harness awaits every case
    /// and subcase in one promise chain).
    pub js_microtasks_per_turn: Option<usize>,
    /// The most live WebGL/WebGPU contexts one origin may hold before the oldest is lost; `None`
    /// keeps the browser's `GpuLimits` default (raised by the WebGPU suite, whose cases keep the
    /// devices they request until the case ends, next to the device pool's shared device).
    pub gpu_contexts_per_origin: Option<u32>,
    /// Pages play `<video>` through the host's decoders (the WebGL suite's video uploads).
    pub decode_media: bool,
}

impl Default for CtsRunConfig {
    fn default() -> Self {
        Self {
            threads: std::thread::available_parallelism().map_or(2, |n| n.get()).min(4),
            timeout: Duration::from_secs(30),
            idle_grace: Duration::from_millis(1500),
            gpu: GpuMode::Off,
            viewport: Size::new(800.0, 600.0),
            progress: false,
            js_jit: false,
            js_ops_budget: None,
            js_microtasks_per_turn: None,
            gpu_contexts_per_origin: None,
            decode_media: false,
        }
    }
}

/// The command-line selection every suite takes.
#[derive(Clone, Debug, Default)]
pub struct CtsOptions {
    pub root: PathBuf,
    /// A CTS query (WebGPU) or a path prefix (WebAudio, WebGL) to narrow the run to.
    pub query: Option<String>,
    /// Keeps cases whose id contains this.
    pub filter: Option<String>,
    pub limit: Option<usize>,
    /// WebGL list filtering (`--version`, `--min-version`, `--max-version`, `--fast`).
    pub version: Option<String>,
    pub min_version: Option<String>,
    pub max_version: Option<String>,
    pub fast: bool,
}

impl CtsOptions {
    /// `cases` narrowed by the prefix query, the filter and the limit, in order.
    pub fn select(&self, cases: Vec<CtsCase>) -> Vec<CtsCase> {
        cases.into_iter()
            .filter(|c| self.query.as_deref().is_none_or(|q| c.id.starts_with(q.trim_start_matches('/'))))
            .filter(|c| self.filter.as_deref().is_none_or(|f| c.id.contains(f)))
            .take(self.limit.unwrap_or(usize::MAX))
            .collect()
    }
}

/// The configuration every CTS page runs under: script on, WebGPU/WebGL and WebAudio allowed
/// without prompts, audio allowed to start without a gesture and rendered into `audio`, no
/// WebSocket dial until the session gives its server's transport, and the per-document caps raised
/// to what a conformance suite's module graphs and stress cases need: the per-script and per-turn
/// JS op budget is `run.js_ops_budget` (default [`DEFAULT_JS_OPS_BUDGET`]), the microtask cap
/// per checkpoint `run.js_microtasks_per_turn` (default: the runtime's) and the JIT `run.js_jit`.
pub fn headless_runtime_config(gpu: Option<Arc<dyn GpuBackend>>, wake: Option<WakeFn>, audio: &SilentAudioSink,
    run: &CtsRunConfig) -> RuntimeConfig {
    let ops = run.js_ops_budget.unwrap_or(DEFAULT_JS_OPS_BUDGET);
    let defaults = RuntimeConfig::default();
    RuntimeConfig {
        enable_js: true,
        jit_enabled: run.js_jit,
        wake,
        fetch_workers: 2,
        web_gpu_policy: WebGpuPolicy::AllowAll,
        gpu_backend: gpu,
        web_audio_policy: WebAudioPolicy::AllowAll,
        audio_autoplay: AudioAutoplayPolicy::Allow,
        media_backend: Some(Arc::new(audio.clone())),
        max_websockets: 0,
        // Peer connections of a page reach each other over loopback.
        rtc_config: RtcPolicyConfig {
            enable_webrtc: true,
            webrtc_policy: WebRtcPolicy::AllowAll,
            allow_loopback_ice: true,
            max_peer_connections: 1 << 10,
            ..RtcPolicyConfig::default()
        },
        max_subresources: 1 << 16,
        max_modules_per_document: 1 << 16,
        max_timers: 1 << 16,
        max_dom_nodes: 1 << 24,
        max_workers_per_document: 1 << 10,
        worker_quota: Some(makepad_web_runtime::OriginWorkerQuota::new(1 << 10)),
        max_js_heap_bytes: 1 << 30,
        script_ops_budget: ops,
        turn_ops_budget: ops,
        max_microtasks_per_turn: run.js_microtasks_per_turn.unwrap_or(defaults.max_microtasks_per_turn),
        ..defaults
    }
}

/// How [`CtsSession::drive`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveEnd {
    /// The completion check held.
    Done,
    /// The wall-clock deadline passed first.
    Deadline,
    /// Nothing was scheduled and no wakeup came within the idle grace.
    Stalled,
}

/// Whether `href` (a document's `location.href`) is the page `url_path` names on `origin`: the
/// same path and query, percent-decoded, whatever the fragment.
pub fn same_document(href: &str, origin: &str, url_path: &str) -> bool {
    let want = format!("{origin}/{}", url_path.trim_start_matches('/'));
    let key = |u: &str| crate::cts_web_server::percent_decode(u.split('#').next().unwrap_or(u));
    key(href) == key(&want)
}

/// One page session on one worker thread, reused for the cases the worker takes while they
/// finish cleanly (see [`reusable`](Self::reusable)).
pub struct CtsSession {
    page: PageSession,
    measurer: SoftwareTextMeasurer,
    wake: Receiver<()>,
    /// The origin the current page was loaded from.
    origin: String,
    /// The transport of the page, asked whether a request is on its way.
    network: CtsTransport,
    audio: SilentAudioSink,
    /// Frames of audio owed to the sink (under one quantum), and its clock.
    audio_debt: f64,
    audio_ns: u64,
    abort: Arc<AtomicBool>,
    /// `(level, text)` of every console line since the last navigation; level 3 is an error.
    pub console: Vec<(u8, String)>,
    console_bytes: usize,
    crashed: Option<String>,
    /// Whether the watchdog had fired when the runtime logged that it stopped a script.
    abort_by_watchdog: Option<bool>,
    eval_results: Vec<(u64, bool, String)>,
    next_eval: u64,
    /// `testdriver` action sequences the page logged and that are not delivered yet.
    commands: Vec<String>,
    input: TestDriver,
    devices: Arc<FakeDevices>,
    /// Pages ask before they use `devices`.
    asks: bool,
    /// How [`drive`](Self::drive) last ended since the last navigation.
    pub last_end: Option<DriveEnd>,
    /// What the page still had scheduled when [`drive`](Self::drive) last gave up.
    pub pending_at_end: String,
}

impl CtsSession {
    /// A session for `url_path` and the pages it [`suits`](Self::suits).
    pub fn new(server: &CtsServer, gpu: Option<Arc<dyn GpuBackend>>, run: &CtsRunConfig, url_path: &str) -> Self {
        let (notify, wake) = channel();
        let notify = Mutex::new(notify);
        let wake_fn: WakeFn = Arc::new(move || {
            let _ = lock(&notify).send(());
        });
        let audio = if run.decode_media { SilentAudioSink::with_host_decoders() } else { SilentAudioSink::default() };
        let mut config = headless_runtime_config(gpu, Some(wake_fn), &audio, run);
        let input = TestDriver::new(&mut config);
        let devices = Arc::new(FakeDevices::default());
        config.media_device_host = Some(devices.clone());
        let network = server.transport();
        // A page over plain HTTP cannot ask, and the suites' calls between peers are made there too.
        let asks = network.page_origin(url_path).starts_with("https:");
        if !asks { config.media_device_policy = MediaDevicePolicy::AllowAllForTests; }
        // WebSockets dial the server's loopback listener, as its pages' fetches do.
        config.ws_transport = Some(Arc::new(network.clone()));
        config.max_websockets = 1 << 10;
        // The suite sends messages of 20 MB.
        config.max_ws_message_bytes = 32 << 20;
        let mut page = PageSession::with_transport(run.viewport, config, network.clone());
        page.set_hosted_popups(true);
        Self {
            abort: page.abort_handle(),
            page,
            measurer: SoftwareTextMeasurer::default(),
            wake,
            origin: server.origin(),
            network,
            audio,
            audio_debt: 0.0,
            audio_ns: 0,
            console: Vec::new(),
            console_bytes: 0,
            crashed: None,
            abort_by_watchdog: None,
            eval_results: Vec::new(),
            next_eval: 1,
            commands: Vec::new(),
            input,
            devices,
            asks,
            last_end: None,
            pending_at_end: String::new(),
        }
    }

    /// Forgets every cookie, so one test page's cannot reach the next one's requests.
    pub fn clear_cookies(&mut self) {
        self.input.clear_cookies();
    }

    /// The flag that interrupts this session's JavaScript (any document's) from another thread.
    pub fn abort_handle(&self) -> Arc<AtomicBool> {
        self.abort.clone()
    }

    /// Whether the watchdog interrupted this session's JavaScript (its case ran past the deadline).
    /// A stopped script is judged as the runtime logged it, so a watchdog firing later cannot turn
    /// a spent budget into a timeout.
    pub fn interrupted(&self) -> bool {
        self.abort_by_watchdog.unwrap_or_else(|| self.abort.load(Ordering::Acquire))
    }

    /// The page crashed or the runtime stopped one of its scripts: nothing it does next counts.
    fn halted(&self) -> bool {
        self.crashed.is_some() || self.abort_by_watchdog.is_some()
    }

    /// How [`drive`](Self::drive) ends a halted page: a script the watchdog stopped ran past the
    /// deadline, anything else gave up on its own.
    fn halted_end(&self) -> DriveEnd {
        if self.abort_by_watchdog == Some(true) { DriveEnd::Deadline } else { DriveEnd::Stalled }
    }

    /// Whether the next case may run in this session: the last one finished on time, with no
    /// crash, no interrupted script and no runtime-stopped script.
    pub fn reusable(&self) -> bool {
        self.last_end == Some(DriveEnd::Done) && self.crashed.is_none() && !self.interrupted()
            && self.script_aborted().is_none()
    }

    /// Whether `url_path` runs under this session's configuration.
    pub fn suits(&self, url_path: &str) -> bool {
        self.network.page_origin(url_path).starts_with("https:") == self.asks
    }

    /// The runtime's own report that it stopped a script (execution budget, abort handle): an
    /// error no page listener sees.
    pub fn script_aborted(&self) -> Option<&str> {
        self.console.iter().find(|(level, l)| *level >= 3 && l.starts_with(SCRIPT_ABORTED)).map(|(_, l)| l.as_str())
    }

    /// Whether `href` is the document `url_path` names on this session's origin.
    pub fn is_document(&self, href: &str, url_path: &str) -> bool {
        same_document(href, &self.origin, url_path)
    }

    /// The sink live contexts render into.
    pub fn audio(&self) -> &SilentAudioSink {
        &self.audio
    }

    /// Renders the audio quanta covering `step` into the silent sink without touching `PageClock`.
    fn render_audio_step(&mut self, step: Duration) {
        if self.audio.live() > 0 || self.audio.decoders.is_some() {
            self.audio_debt += step.as_secs_f64() * SilentAudioSink::SAMPLE_RATE as f64;
            let quanta = (self.audio_debt / SilentAudioSink::QUANTUM as f64).floor();
            self.audio_debt -= quanta * SilentAudioSink::QUANTUM as f64;
            self.audio.render(quanta as u64, self.audio_ns);
        }
        self.audio_ns += step.as_nanos() as u64;
    }

    /// Advances virtual time by `step`: the audio sink renders the quanta it covers first, so the
    /// turn that follows sees what they did (`ended`, a new `currentTime`).
    fn advance(&mut self, step: Duration, run_raf: bool) {
        self.render_audio_step(step);
        let ev = self.page.advance_time(step, run_raf, &mut self.measurer);
        self.take(ev);
    }

    fn take(&mut self, events: Vec<RuntimeEvent>) {
        for e in events {
            match e {
                RuntimeEvent::Page(PageEvent::Console { level, message }) => self.log(level, message),
                RuntimeEvent::Page(PageEvent::EvalResult { id, ok, value }) => self.eval_results.push((id, ok, value)),
                RuntimeEvent::Page(PageEvent::Crashed(why)) => self.crashed = Some(why),
                // The user lets a page use the devices it asks for, until it goes.
                RuntimeEvent::MediaPermissionPrompt { request_id, .. } => {
                    let (audio, video) = (PermissionScope::AllowOnce, PermissionScope::AllowOnce);
                    let ev = self.page.handle_command(PageCommand::MediaPermissionDecision { request_id, audio, video }, &mut self.measurer);
                    self.take(ev);
                }
                _ => {}
            }
        }
    }

    fn log(&mut self, level: u8, mut message: String) {
        if message.len() > MAX_CONSOLE_LINE_BYTES {
            message.truncate((0..=MAX_CONSOLE_LINE_BYTES).rev().find(|&i| message.is_char_boundary(i)).unwrap_or(0));
        }
        self.console_bytes += message.len();
        if self.console_bytes > MAX_CONSOLE_BYTES {
            self.crashed.get_or_insert_with(|| format!("console output past {MAX_CONSOLE_BYTES} bytes"));
            return;
        }
        if level >= 3 && self.abort_by_watchdog.is_none() && message.starts_with(SCRIPT_ABORTED) {
            self.abort_by_watchdog = Some(self.abort.load(Ordering::Acquire));
        }
        match message.strip_prefix(testdriver::PREFIX) {
            Some(command) => self.commands.push(command.into()),
            None => self.console.push((level, message)),
        }
    }

    /// Delivers the pending `testdriver` action sequences as real input, tick by tick, and settles
    /// the page's promise for each. Returns the virtual time the ticks took.
    fn dispatch_input(&mut self) -> Duration {
        let mut advanced = Duration::ZERO;
        for command in std::mem::take(&mut self.commands) {
            let Some((id, plan)) = self.input.decode(&command) else { continue };
            let reply = match plan {
                Ok(Command::Input(ticks)) => {
                    for tick in ticks {
                        for input in tick.events {
                            let ev = self.page.handle_command(PageCommand::Input(input), &mut self.measurer);
                            self.take(ev);
                        }
                        self.advance(tick.duration, true);
                        advanced += tick.duration;
                    }
                    reply_script(id, Ok(None))
                }
                Ok(Command::Computed { label, path }) => match self.page.a11y_computed(&path, &mut self.measurer) {
                    Ok((role, name)) => reply_script(id, Ok(Some(if label { &name } else { &role }))),
                    Err(reason) => reply_script(id, Err(reason)),
                },
                Ok(Command::Answer(json)) => reply_script(id, Ok(Some(&json))),
                Ok(Command::Visible(visible)) => {
                    let ev = self.page.set_visibility(visible, &mut self.measurer);
                    self.take(ev);
                    reply_script(id, Ok(None))
                }
                Ok(Command::Permission { name, granted }) => {
                    let decided = match FakeDevices::kind_of(&name) {
                        Some(kind) => { self.devices.decide(kind, granted); Ok(()) }
                        None => self.page.set_permission(&name, granted),
                    };
                    reply_script(id, decided.map(|()| None))
                }
                Err(reason) => reply_script(id, Err(reason)),
            };
            self.eval(&reply);
        }
        advanced
    }

    /// Starts loading `url_path` on this session's origin.
    pub fn navigate(&mut self, url_path: &str) {
        self.console.clear();
        self.console_bytes = 0;
        self.abort_by_watchdog = None;
        self.eval_results.clear();
        self.commands.clear();
        self.input.reset();
        self.page.forget_permissions();
        self.devices.forget_decisions();
        self.crashed = None;
        self.last_end = None;
        self.audio.reset_attached();
        while self.wake.try_recv().is_ok() {}
        self.network.reset_wall_clock();
        self.origin = self.network.page_origin(url_path);
        let url = format!("{}/{}", self.origin, url_path.trim_start_matches('/'));
        let ev = self.page.set_visibility(true, &mut self.measurer);
        self.take(ev);
        let ev = self.page.handle_command(PageCommand::Navigate { url }, &mut self.measurer);
        self.take(ev);
    }

    pub fn is_loading(&self) -> bool {
        self.page.is_loading()
    }

    /// Why the page's script engine gave up, when it did.
    pub fn crashed(&self) -> Option<&str> {
        self.crashed.as_deref()
    }

    /// Runs `source` in the page; its value as a string, `None` when it threw.
    pub fn eval(&mut self, source: &str) -> Option<String> {
        let id = self.next_eval;
        self.next_eval += 1;
        let ev = self.page.handle_command(PageCommand::EvalJs { id, source: source.into() }, &mut self.measurer);
        self.take(ev);
        let at = self.eval_results.iter().position(|(i, ..)| *i == id)?;
        let (_, ok, value) = self.eval_results.remove(at);
        ok.then_some(value)
    }

    /// Console lines starting with `prefix`, the prefix taken off.
    pub fn markers<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.console.iter().filter_map(move |(_, l)| l.strip_prefix(prefix))
    }

    /// Whether a console line logged since `*seen` satisfies `hit`; moves `*seen` past them, so a
    /// completion check costs the new lines only.
    pub fn scan_new(&self, seen: &mut usize, mut hit: impl FnMut(&str) -> bool) -> bool {
        let from = (*seen).min(self.console.len());
        *seen = self.console.len();
        self.console[from..].iter().any(|(_, l)| hit(l))
    }

    /// The first few error-level console lines (uncaught exceptions, `console.error`).
    pub fn console_errors(&self, max: usize) -> Vec<String> {
        self.console.iter().filter(|(level, _)| *level >= 3).map(|(_, l)| l.clone()).take(max).collect()
    }

    /// Runs the page's event loop until `done` holds, the deadline passes or the page stalls. The
    /// deadline is checked before `done` is believed and again after it ran, so a late result
    /// never counts; a crash or a script the runtime stopped ends the run first.
    ///
    /// One clock policy holds from the first byte to the verdict: work due now runs at once,
    /// timers and frames advance virtual time (at most `MAX_SPEEDUP` times the wall clock, plus
    /// `VIRTUAL_SLACK`) also after a wakeup, so real work cannot starve them; with nothing
    /// scheduled, virtual time follows the wall clock while audio plays, and a page that is not
    /// loading and gets no wakeup for `idle_grace` has stalled.
    pub fn drive(&mut self, deadline: Instant, idle_grace: Duration, done: &mut dyn FnMut(&mut CtsSession) -> bool) -> DriveEnd {
        let started = Instant::now();
        let mut virtual_time = Duration::ZERO;
        let mut idle_since: Option<Instant> = None;
        let mut requesting_since: Option<Instant> = None;
        let mut clock_pinned = false;
        // A worker runs on the wall clock, so a page that starts one may not outrun it.
        let mut real_time = false;
        // When virtual time last moved: on the wall clock it makes up for all that passed since,
        // the page's own work included.
        let mut moved = started;
        let mut due_now = 0;
        let mut steps = 0u64;
        self.pending_at_end.clear();
        let end = loop {
            let ev = self.page.poll(&mut self.measurer);
            self.take(ev);
            if !clock_pinned && !self.page.is_loading() {
                if let Some(attached_at) = self.audio.take_first_attached() {
                    self.render_audio_step(attached_at.elapsed());
                }
                let ev = self.page.advance_time(Duration::ZERO, false, &mut self.measurer);
                self.take(ev);
                clock_pinned = true;
                let found = self.eval("Array.prototype.some.call(document.scripts, s => s.text.includes('new Worker(')) ? 'worker' : ''");
                real_time = found.as_deref() == Some("worker");
            }
            if self.halted() {
                break self.halted_end();
            }
            if Instant::now() >= deadline {
                break DriveEnd::Deadline;
            }
            if !self.commands.is_empty() {
                virtual_time += self.dispatch_input();
                idle_since = None;
                continue;
            }
            let finished = done(self);
            if self.halted() {
                break self.halted_end();
            }
            let now = Instant::now();
            if now >= deadline {
                break DriveEnd::Deadline;
            }
            if finished {
                break DriveEnd::Done;
            }
            steps += 1;
            let left = deadline - now;
            let raf = self.page.has_pending_raf();
            let timer = if raf { None } else { self.page.next_wakeup() };
            // Work due now runs at once. A page that is still due after that turn (work that waits
            // on time to pass, such as an idle callback before a timer) gets 1 ms of virtual time per
            // step, so it can never starve its timers; a long streak sleeps 1 ms between steps.
            if timer == Some(Duration::ZERO) {
                let step = if due_now == 0 { Duration::ZERO } else { DUE_NOW_STEP };
                if due_now >= MAX_DUE_NOW_STEPS && self.wake.recv_timeout(DUE_NOW_STEP.min(left)).is_ok() {
                    while self.wake.try_recv().is_ok() {}
                }
                due_now += 1;
                self.advance(step, false);
                virtual_time += step;
                idle_since = None;
                continue;
            }
            due_now = 0;
            // Real-time work (a fetch, a decode, a GPU map) gets a moment before virtual time
            // moves, and virtual time runs at most MAX_SPEEDUP times ahead of the wall clock, so
            // a harness timeout cannot overtake work that is still on its way. While the server
            // owes an answer it runs no faster than the wall clock, so a page's timer and a
            // delayed response keep their order.
            if self.network.in_flight() == 0 {
                requesting_since = None;
            }
            let requesting = self.network.in_flight() > 0 && requesting_since.get_or_insert(now).elapsed() < MAX_REQUEST_HOLD;
            // The net stack expires CORS grants and cached responses against Instant. Once
            // either exists, page timers must not outrun that clock between requests.
            real_time |= self.network.needs_wall_clock();
            let real_time = real_time || self.page.needs_wall_clock();
            let scheduled = raf || timer.is_some();
            let ahead = virtual_time > started.elapsed() * MAX_SPEEDUP + VIRTUAL_SLACK;
            let wait = match (raf, scheduled) {
                (true, _) if !ahead && !requesting => Duration::ZERO,
                (_, true) => Duration::from_millis(1),
                (_, false) => Duration::from_millis(20),
            };
            let waited_from = Instant::now();
            let woke = if wait.is_zero() { self.wake.try_recv().map_err(|_| RecvTimeoutError::Timeout) } else { self.wake.recv_timeout(wait.min(left)) };
            let woke = match woke {
                Ok(()) => {
                    while self.wake.try_recv().is_ok() {}
                    true
                }
                Err(RecvTimeoutError::Timeout) => false,
                Err(RecvTimeoutError::Disconnected) => break DriveEnd::Stalled,
            };
            if scheduled {
                // A wakeup does not skip the step (a page with steady wakeups would never reach its
                // timers); only being ahead of the wall clock does, until real time catches up.
                if !ahead || requesting || real_time {
                    let mut step = timer.map_or(FRAME, |due| due.min(FRAME));
                    if requesting || real_time {
                        step = step.min(moved.elapsed());
                    }
                    moved = Instant::now();
                    self.advance(step, raf);
                    virtual_time += step;
                }
                idle_since = None;
                continue;
            }
            if self.audio.live() > 0 {
                let waited = waited_from.elapsed();
                self.advance(waited, false);
                virtual_time += waited;
            }
            if woke || self.page.is_loading() {
                idle_since = None;
            } else if idle_since.get_or_insert(now).elapsed() >= idle_grace {
                break DriveEnd::Stalled;
            }
        };
        if end != DriveEnd::Done {
            self.pending_at_end = format!("loading {}, raf {}, next wakeup {:?}, {:.1} s virtual in {} steps",
                self.page.is_loading(), self.page.has_pending_raf(), self.page.next_wakeup(), virtual_time.as_secs_f64(), steps);
        }
        self.last_end = Some(end);
        end
    }
}

/// Interrupts page JavaScript that runs past its case's deadline: one thread per pool; each
/// worker arms its session's abort handle for the case it runs and disarms it after.
#[derive(Default)]
struct Watchdog {
    /// The armed `(when, flag)` per worker, and whether the pool is done.
    state: Mutex<(HashMap<usize, (Instant, Arc<AtomicBool>)>, bool)>,
    changed: Condvar,
}

impl Watchdog {
    fn arm(&self, worker: usize, at: Instant, flag: Arc<AtomicBool>) {
        lock(&self.state).0.insert(worker, (at, flag));
        self.changed.notify_one();
    }

    fn disarm(&self, worker: usize) {
        lock(&self.state).0.remove(&worker);
    }

    fn stop(&self) {
        lock(&self.state).1 = true;
        self.changed.notify_one();
    }

    fn run(&self) {
        let mut state = lock(&self.state);
        while !state.1 {
            let now = Instant::now();
            state.0.retain(|_, (at, flag)| {
                let due = *at <= now;
                if due {
                    flag.store(true, Ordering::Release);
                }
                !due
            });
            state = match state.0.values().map(|(at, _)| *at).min() {
                Some(at) => self.changed.wait_timeout(state, at - now).unwrap_or_else(|e| e.into_inner()).0,
                None => self.changed.wait(state).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }
}

/// Runs `cases` on `config.threads` workers, each with its own session on its own one of `servers`
/// (workers share one when there are fewer), and returns their results in the order of `cases`; `run` gets each case's wall-clock deadline. A case that
/// panics gets `Error`. A worker starts a fresh session after a case that did not end
/// [`reusable`](CtsSession::reusable), before one that session does not
/// [suit](CtsSession::suits), and before a case whose URL differs from the last one's only by its
/// fragment (that navigation would stay in the same document).
pub fn run_pool(
    cases: &[CtsCase],
    servers: &[CtsServer],
    config: &CtsRunConfig,
    gpu: Option<Arc<dyn GpuBackend>>,
    run: &(dyn Fn(&mut CtsSession, &CtsCase, Instant) -> CtsVerdict + Sync),
) -> Vec<CtsCaseResult> {
    let cursor = AtomicUsize::new(0);
    let finished = AtomicUsize::new(0);
    let slots: Mutex<Vec<Option<CtsCaseResult>>> = Mutex::new(vec![None; cases.len()]);
    let threads = config.threads.max(1).min(cases.len().max(1));
    let watchdog = Watchdog::default();
    let (cursor, finished, slots, watchdog, gpu) = (&cursor, &finished, &slots, &watchdog, &gpu);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| watchdog.run());
        let workers: Vec<_> = (0..threads).map(|worker| scope.spawn(move || {
            let mut session: Option<CtsSession> = None;
            let mut last_base: Option<&str> = None;
            loop {
                let i = cursor.fetch_add(1, Ordering::Relaxed);
                let Some(case) = cases.get(i) else { break };
                let started = Instant::now();
                let verdict = match &case.skip {
                    Some(reason) => CtsVerdict::new(CtsOutcome::Skip, reason.clone()),
                    None => {
                        let base = case.url_path.split('#').next().unwrap_or("");
                        if last_base == Some(base) || session.as_ref().is_some_and(|s| !s.suits(&case.url_path)) {
                            session = None;
                        }
                        last_base = Some(base);
                        let deadline = started + config.timeout;
                        let caught = catch_unwind(AssertUnwindSafe(|| {
                            let s = session.get_or_insert_with(|| CtsSession::new(&servers[worker % servers.len()], gpu.clone(), config, &case.url_path));
                            watchdog.arm(worker, deadline + ABORT_GRACE, s.abort_handle());
                            run(s, case, deadline)
                        }));
                        watchdog.disarm(worker);
                        match caught {
                            Ok(v) => {
                                if !session.as_ref().is_some_and(CtsSession::reusable) {
                                    session = None;
                                }
                                v
                            }
                            Err(panic) => {
                                // The session may be half-way through a change: start over.
                                session = None;
                                let what = panic.downcast_ref::<&str>().map(|s| s.to_string())
                                    .or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_default();
                                CtsVerdict::new(CtsOutcome::Error, format!("panic: {what}"))
                            }
                        }
                    }
                };
                let result = CtsCaseResult {
                    id: case.id.clone(),
                    dir: case.dir.clone(),
                    outcome: verdict.outcome,
                    elapsed_us: started.elapsed().as_micros() as u64,
                    detail: verdict.detail,
                    subtests: verdict.subtests,
                };
                if config.progress {
                    let n = finished.fetch_add(1, Ordering::Relaxed) + 1;
                    eprintln!("[{n}/{}] {} {} ({} ms) {}", cases.len(), result.outcome.name(), result.id,
                        result.elapsed_us / 1000, first_line(&result.detail, 160));
                }
                lock(slots)[i] = Some(result);
            }
        })).collect();
        for w in workers {
            let _ = w.join();
        }
        watchdog.stop();
        let _ = watcher.join();
    });
    let results = std::mem::take(&mut *lock(slots));
    results.into_iter().flatten().collect()
}

/// The GPU service `mode` asks for and the name of the backend it runs on. `Hal` must not have
/// fallen back to the no-raster `hal-headless` backend: a GPU census on it would score nothing.
pub fn open_gpu(mode: GpuMode, contexts_per_origin: Option<u32>) -> Result<(Option<Arc<dyn GpuBackend>>, String), String> {
    let Some(gpu) = mode.backend(contexts_per_origin) else { return Ok((None, "off".into())) };
    let name = gpu.stats_snapshot().backend_name;
    if mode == GpuMode::Hal && name == "hal-headless" {
        return Err("--gpu hal fell back to the hal-headless backend (no GPU device or MAKEPAD_HAL_BACKEND=headless), \
            which rasterizes nothing; pass --gpu headless to run on it deliberately".into());
    }
    Ok((Some(gpu), name))
}

/// Serves `serve`, runs `cases` on it with the GPU `config` asks for, and scores them. An empty
/// selection is an error: a census that ran nothing must not look like a clean one.
pub fn run_suite(suite: &str, cases: &[CtsCase], serve: CtsServeConfig, config: &CtsRunConfig,
    run: &(dyn Fn(&mut CtsSession, &CtsCase, Instant) -> CtsVerdict + Sync)) -> Result<CtsReport, String> {
    if cases.is_empty() {
        return Err(format!("{suite}: the selection matched no tests"));
    }
    let started = Instant::now();
    let (gpu, backend) = open_gpu(config.gpu, config.gpu_contexts_per_origin)?;
    // A server per worker gives each its own origin, so one page's GPU contexts and memory never
    // count against a page running beside it.
    let workers = config.threads.max(1).min(cases.len());
    let servers = (0..workers).map(|_| CtsServer::start(serve.clone())).collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("cannot start the loopback server: {e}"))?;
    let results = run_pool(cases, &servers, config, gpu, run);
    let mut report = CtsReport::from_results(suite, results, started.elapsed().as_millis() as u64);
    report.backend = backend;
    report.transport = servers[0].transport_name().into();
    Ok(report)
}

/// The directory part of a `/`-separated path (`""` for a bare name).
pub fn dir_of(path: &str) -> String {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    path.rsplit_once('/').map_or(String::new(), |(d, _)| d.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cts_web_server::{content_type, CtsServeConfig, VirtualFiles};

    #[test]
    fn pool_drives_timers_isolates_panics_and_bounds_stalls() {
        let mut files = VirtualFiles::new();
        let page = |body: &str| (format!("<!doctype html><body><script>{body}</script>").into_bytes(), content_type("x.html").to_owned());
        files.insert("t/timer.html".into(), page("setTimeout(function(){ console.log('DONE:true'); }, 1000);"));
        files.insert("t/stall.html".into(), page("console.log('waiting forever');"));
        let server = CtsServer::start(CtsServeConfig { files, ..Default::default() }).unwrap();
        let case = |p: &str, skip: Option<&str>| CtsCase { id: p.into(), dir: dir_of(p), url_path: p.into(), skip: skip.map(Into::into) };
        let cases = [case("t/timer.html", None), case("t/stall.html", None), case("t/panic.html", None), case("t/skip.html", Some("not here"))];
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(10), idle_grace: Duration::from_millis(100), ..Default::default() };
        let started = Instant::now();
        let results = run_pool(&cases, std::slice::from_ref(&server), &config, None, &|s, case, deadline| {
            if case.id.contains("panic") {
                panic!("boom");
            }
            s.navigate(&case.url_path);
            let end = s.drive(deadline, config.idle_grace, &mut |s| s.markers("DONE:").next().is_some());
            match (end, s.markers("DONE:").next()) {
                (DriveEnd::Done, Some("true")) => CtsVerdict::new(CtsOutcome::Pass, ""),
                (end, m) => CtsVerdict::new(CtsOutcome::Timeout, format!("{end:?} {m:?}")),
            }
        });
        let outcomes: Vec<_> = results.iter().map(|r| r.outcome).collect();
        assert_eq!(outcomes, [CtsOutcome::Pass, CtsOutcome::Timeout, CtsOutcome::Error, CtsOutcome::Skip], "{results:?}");
        assert!(results[1].detail.starts_with("Stalled"), "an idle page stalls instead of waiting out the deadline");
        assert_eq!(results[2].detail, "panic: boom");
        assert!(started.elapsed() < Duration::from_secs(5), "a 1 s timer runs on virtual time");
    }

    /// Runs `pages` (path → script) on one worker; each case logs `DONE:<value>`.
    fn run_pages(pages: &[(&str, &str)], order: &[&str], config: &CtsRunConfig, late: Option<&str>) -> Vec<CtsCaseResult> {
        let mut files = VirtualFiles::new();
        for (p, body) in pages {
            files.insert((*p).into(), (format!("<!doctype html><body><script>{body}</script>").into_bytes(), content_type("x.html").to_owned()));
        }
        let server = CtsServer::start(CtsServeConfig { files, ..Default::default() }).unwrap();
        let cases: Vec<CtsCase> = order.iter().map(|p| CtsCase { id: (*p).into(), dir: dir_of(p), url_path: (*p).into(), skip: None }).collect();
        run_pool(&cases, std::slice::from_ref(&server), config, None, &|s, case, deadline| {
            // The `late` case's completion check takes until after its (short) deadline.
            let late = late.is_some_and(|l| case.id == l);
            let deadline = if late { Instant::now() + Duration::from_millis(300) } else { deadline };
            s.navigate(&case.url_path);
            let end = s.drive(deadline, config.idle_grace, &mut |s| {
                let seen = s.markers("DONE:").next().is_some();
                if late && seen {
                    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                }
                seen
            });
            let m = s.markers("DONE:").next().unwrap_or("-").to_owned();
            let aborted = s.abort_handle().load(Ordering::Acquire);
            CtsVerdict::new(if end == DriveEnd::Done { CtsOutcome::Pass } else { CtsOutcome::Timeout }, format!("{end:?} {m} aborted={aborted}"))
        })
    }

    #[test]
    fn sessions_retire_after_unclean_ends_and_fragment_only_moves() {
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(10), idle_grace: Duration::from_millis(100), ..Default::default() };
        let pages = [
            ("t/stall.html", "localStorage.setItem('x', 'stale');"),
            ("t/read.html", "console.log('DONE:' + localStorage.getItem('x'));"),
            ("t/frag.html", "console.log('DONE:' + location.hash);"),
            ("t/late.html", "console.log('DONE:early');"),
        ];
        let order = ["t/stall.html", "t/read.html", "t/frag.html#a", "t/frag.html#b", "t/late.html"];
        let r = run_pages(&pages, &order, &config, Some("t/late.html"));
        let details: Vec<&str> = r.iter().map(|r| r.detail.as_str()).collect();
        assert_eq!(details, ["Stalled - aborted=false", "Done null aborted=false", "Done #a aborted=false", "Done #b aborted=false",
            "Deadline early aborted=false"],
            "a stalled session is retired (its storage with it), a fragment-only move gets a fresh document, and a \
             completion seen after the deadline does not count");
        assert!(same_document("http://localhost:1/a%20b.html?q=1#x", "http://localhost:1", "a b.html?q=1"));
        assert!(!same_document("http://localhost:1/a.html", "http://localhost:1", "b.html"));
        assert!(!same_document("http://localhost:1/a.html?q=2", "http://localhost:1", "a.html?q=1"));
    }

    #[test]
    fn watchdog_interrupts_runaway_script_past_its_deadline() {
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_millis(200), idle_grace: Duration::from_millis(100), ..Default::default() };
        let started = Instant::now();
        let r = run_pages(&[("t/spin.html", "while (true) {}")], &["t/spin.html"], &config, None);
        assert_eq!(r[0].detail, "Deadline - aborted=true", "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(5), "the abort handle stops the loop about ABORT_GRACE after the deadline");
    }

    #[test]
    fn a_page_on_the_wall_clock_keeps_up_with_it_between_frames() {
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(3), idle_grace: Duration::from_millis(100), ..Default::default() };
        let page = "/* A page with a new Worker() runs on the wall clock. */ const from = performance.now();\
            (function frame() { if (performance.now() - from < 100) requestAnimationFrame(frame); else console.log('DONE:shown'); })();";
        let started = Instant::now();
        let r = run_pages(&[("t/frames.html", page)], &["t/frames.html"], &config, None);
        assert_eq!(r[0].detail, "Done shown aborted=false", "{r:?}");
        assert!(started.elapsed() >= Duration::from_millis(80), "nor does it run ahead");
    }

    #[test]
    fn silent_audio_sink_runs_live_contexts_on_the_page_clock() {
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(10), idle_grace: Duration::from_secs(1), ..Default::default() };
        let pages = [
            ("t/time.html", "const c = new AudioContext(); setTimeout(() => console.log('DONE:' + c.state + ' ' + c.currentTime.toFixed(2)), 500);"),
            ("t/ended.html", "const c = new AudioContext(); const s = new ConstantSourceNode(c); s.connect(c.destination);\
                s.onended = () => console.log('DONE:ended'); s.start(); s.stop(c.currentTime + 0.1);"),
            ("t/ws.html", "const ws = new WebSocket('ws://localhost:9/'); ws.onopen = () => console.log('DONE:open'); ws.onerror = () => console.log('DONE:refused');"),
        ];
        let r = run_pages(&pages, &["t/time.html", "t/ended.html", "t/ws.html"], &config, None);
        let time: Option<f64> = r[0].detail.strip_prefix("Done running ").and_then(|t| t.split(' ').next()?.parse().ok());
        assert!(time.is_some_and(|t| (0.4..=0.55).contains(&t)), "currentTime follows the page's virtual time: {r:?}");
        assert_eq!([r[1].detail.as_str(), r[2].detail.as_str()], ["Done ended aborted=false", "Done refused aborted=false"],
            "ended fires with nothing else scheduled, and no WebSocket leaves the server");
    }
}
