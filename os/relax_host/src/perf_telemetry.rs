//! UI and acquisition publish atomic samples. The GPU worker alone owns the rolling window.
use makepad_hal::session::RecentTimes;
use makepad_os_core::jit_hud::{
    cause_name, classify_spike, HudBarSample, HudLiveMetrics, JitHudInput, SpikeInputs, HUD_BARS,
    CAUSE_ACQ, CAUSE_GPU, CAUSE_JIT_UI, CAUSE_OK, CAUSE_SCHED, CAUSE_UI, CAUSE_UNKNOWN, CAUSE_VOP,
    SPIKE_THRESHOLD_NS,
};
use makepad_hal::{Hal, StateHold};
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

const RING_CAP: usize = 128;
const UI_BUDGET_NS: u64 = 14_000_000;
const SUMMARY_INTERVAL_NS: u64 = 1_000_000_000;
const MAX_SPIKES_PER_SEC: u64 = 4;
const MAX_LOG_QUEUE: usize = 16;
const BIG: u32 = 1 << 16;

struct AsyncPerfLog {
    q: Mutex<VecDeque<String>>,
    cv: Condvar,
}

impl AsyncPerfLog {
    fn new() -> Self {
        Self { q: Mutex::new(VecDeque::with_capacity(MAX_LOG_QUEUE)), cv: Condvar::new() }
    }

    // Drop the newest line when full. The consumer releases this lock before writing to UART.
    fn push(&self, line: String) -> bool {
        let mut q = self.q.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= MAX_LOG_QUEUE {
            return false;
        }
        q.push_back(line);
        self.cv.notify_one();
        true
    }

    fn pop_blocking(&self) -> String {
        let mut q = self.q.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(line) = q.pop_front() {
                return line;
            }
            q = self.cv.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
}

static PERF_LOG: OnceLock<Arc<AsyncPerfLog>> = OnceLock::new();

fn global_perf_log() -> &'static Arc<AsyncPerfLog> {
    PERF_LOG.get_or_init(|| {
        let log = Arc::new(AsyncPerfLog::new());
        let worker = Arc::clone(&log);
        let _ = std::thread::Builder::new().name("perf-log".to_string()).spawn(move || {
            // MakepadOS maps nice 10 to the background class on the A53 cores.
            #[cfg(all(target_os = "linux", target_arch = "aarch64", not(test)))]
            unsafe {
                extern "C" { fn setpriority(which: i32, who: u32, prio: i32) -> i32; }
                let _ = setpriority(0, 0, 10);
            }
            loop {
                let line = worker.pop_blocking();
                println!("{line}");
            }
        });
        log
    })
}

#[derive(Clone, Copy, Default)]
pub struct FrameRecord {
    pub frame_us: u32,
    pub cause: u8,
}

#[derive(Clone, Copy, Default)]
pub struct RelaxLiveSnapshot {
    pub ui_wait_ns_total: u64,
    pub owner_wait_ns_total: u64,
    pub fns: u32,
    pub direct_installs: u64,
    pub o2: u64,
    pub o3: u64,
    pub o3b_done: u64,
    pub o3b_eligible: u64,
    /// how long the frame's session has waited for the HAL's state, in all
    pub hal_wait_ns_total: u64,
    pub hal_session: u32,
    /// the longest hold of the HAL's state since it was last asked
    pub hal_hold: Option<fn() -> Option<StateHold>>,
}
impl From<&JitHudInput> for RelaxLiveSnapshot {
    fn from(j: &JitHudInput) -> Self {
        Self {
            ui_wait_ns_total: j.ui_wait_ns_total, owner_wait_ns_total: j.owner_wait_ns_total,
            #[cfg(feature = "relax")]
            direct_installs: relax_compiler::jit::pool_link::direct_installs(),
            #[cfg(not(feature = "relax"))]
            direct_installs: 0,
            fns: j.display_fns(), o2: j.o2_done, o3: j.o3_done,
            o3b_done: j.o3b_done, o3b_eligible: j.o3b_eligible,
            hal_wait_ns_total: 0, hal_session: 0, hal_hold: None,
        }
    }
}

#[derive(Default)]
pub struct PerfWindowSummary {
    pub fps: u16,
    pub p50_us: u32,
    pub p95_us: u32,
    pub p99_us: u32,
    pub acq_hz: u16,
    pub forced_pct: u32,
}
#[derive(Default)]
struct Window {
    start_ns: u64,
    frames: u64,
    max_ns: u64,
    ui_ns: u64,
    gpu_ns: u64,
    vop_ns: u64,
    jit_ns: u64,
    hal_ns: u64,
    max_hal_ns: u64,
    little: u64,
    spikes: u64,
    acq_start: [u64; 2],
}
struct RingState {
    records: [FrameRecord; RING_CAP],
    next: usize,
    len: usize,
    sort_us: [u32; RING_CAP],
    /// GPU time of the window's frames.
    gpu: RecentTimes,
    last_present: Option<u64>,
    last_jit: RelaxLiveSnapshot,
    last_turn_seq: u64,
    last_ui_cpu_ns: u64,
    core: Option<u32>,
    window: Window,
    summary: PerfWindowSummary,
}
impl RingState {
    fn new() -> Self {
        Self { records:[FrameRecord::default();RING_CAP], next:0, len:0, sort_us:[0;RING_CAP], gpu:RecentTimes::default(),
            last_present:None, last_jit:RelaxLiveSnapshot::default(), last_turn_seq:0,
            last_ui_cpu_ns:0, core:None,
            window:Window::default(), summary:PerfWindowSummary::default() }
    }
    fn push(&mut self, r: FrameRecord) {
        self.records[self.next] = r;
        self.next = (self.next+1)%RING_CAP;
        self.len = (self.len+1).min(RING_CAP);
    }
    fn summarize(&mut self, elapsed: u64, acq: [u64;2]) {
        let w = &self.window;
        let n = w.frames.min(RING_CAP as u64) as usize;
        for i in 0..n { self.sort_us[i] = self.records[(self.next+RING_CAP-n+i)%RING_CAP].frame_us; }
        let sorted = &mut self.sort_us[..n];
        sorted.sort_unstable();
        let pct = |p:usize| sorted[(n*p).div_ceil(100)-1];
        let normal = acq[0].wrapping_sub(w.acq_start[0]);
        let forced = acq[1].wrapping_sub(w.acq_start[1]);
        let total = normal.saturating_add(forced);
        self.summary = PerfWindowSummary { fps:rate(w.frames,elapsed), p50_us:pct(50), p95_us:pct(95),
            p99_us:pct(99), acq_hz:rate(total,elapsed),
            forced_pct:(forced.saturating_mul(100)/total.max(1)) as u32 };
    }
}

fn rate(n: u64, elapsed: u64) -> u16 {
    ((u128::from(n)*1_000_000_000 + u128::from(elapsed)/2)/u128::from(elapsed.max(1))).min(u128::from(u16::MAX)) as u16
}

fn dominant_cause(s: &SpikeInputs) -> u8 {
    // Keep the HUD's noise floor and fallback when no measured stage explains the frame.
    // Acquisition age is not time spent blocking the frame.
    let cause = classify_spike(s);
    if matches!(cause, CAUSE_OK | CAUSE_UNKNOWN | CAUSE_ACQ) { return cause; }
    // The waits overlap. Their counters span presents, while CPU covers the
    // last completed turn. Only subtract them to estimate unaccounted time.
    let jit = s.jit_ui_wait_ns.max(s.owner_wait_ns);
    let turn = s.ui_turn_ns.saturating_sub(jit);
    let ui = if s.ui_cpu_ns == 0 { turn } else { s.ui_cpu_ns };
    let mut best = (0, cause);
    for (ns, stage) in [(jit, CAUSE_JIT_UI), (turn.saturating_sub(ui), CAUSE_SCHED), (s.gpu_ns, CAUSE_GPU),
        (s.vop_wait_ns, CAUSE_VOP), (ui, CAUSE_UI)] {
        if ns > best.0 { best = (ns, stage); }
    }
    best.1
}

struct Ms(u64);
impl fmt::Display for Ms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tenths = self.0.saturating_add(50_000)/100_000;
        write!(f,"{}.{}",tenths/10,tenths%10)
    }
}
/// The longest hold of the HAL's state and the call that took it.
struct Hold(Option<StateHold>);
impl fmt::Display for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(hold) = self.0 else { return f.write_str("none") };
        let file = hold.site.file();
        write!(f,"{}ms@{}:{}",Ms(hold.ns),file.rsplit(['/','\\']).next().unwrap_or(file),hold.site.line())
    }
}
struct Core(Option<u32>);
impl fmt::Display for Core {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(word) => write!(f,"{}({})",if word & BIG != 0 { "A72" } else { "A53" },word & 0xffff),
            None => f.write_str("unknown"),
        }
    }
}

#[derive(Default)]
struct UiTurns {
    // The single UI producer owns these between begin/end.
    begun: AtomicBool, start_ns: AtomicU64, start_cpu_ns: AtomicU64, start_word: AtomicU32,
    // Snapshot the completed turn in one attempt. A concurrent publish is sampled next frame.
    seq: AtomicU64, turn_ns: AtomicU64, cpu_ns: AtomicU64, core: AtomicU32,
}
pub struct LiveTelemetry {
    ui: UiTurns,
    acq: [AtomicU64;2],
    last_acq_ns: AtomicU64,
    jit_enabled: AtomicBool,
    touch_active: AtomicBool,
    recent_slow_frames: AtomicU32,
    ring: Mutex<RingState>,
}
impl Default for LiveTelemetry {
    fn default() -> Self { Self::new() }
}
impl LiveTelemetry {
    pub fn new() -> Self {
        Self { ui: UiTurns::default(), acq:Default::default(), last_acq_ns:AtomicU64::new(0),
            jit_enabled:AtomicBool::new(false), touch_active: AtomicBool::new(false),
            recent_slow_frames: AtomicU32::new(0), ring:Mutex::new(RingState::new()) }
    }
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn note_ui_turn_begin(&self, now_ns:u64, cpu_word:u32, thread_cpu_ns:u64) {
        // Every pump step stamps a begin, including nested glyph waits. Only the
        // app's window submission supplies an end, so these stamps do not pair.
        if self.ui.begun.load(Ordering::Relaxed) { return; }
        self.ui.start_ns.store(now_ns,Ordering::Relaxed);
        self.ui.start_cpu_ns.store(thread_cpu_ns,Ordering::Relaxed);
        self.ui.start_word.store(cpu_word,Ordering::Relaxed);
        self.ui.begun.store(true,Ordering::Relaxed);
    }
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn note_ui_turn_end(&self, now_ns:u64, cpu_word:u32, thread_cpu_ns:u64) {
        if !self.ui.begun.swap(false,Ordering::Relaxed) { return; }
        let ns = now_ns.saturating_sub(self.ui.start_ns.load(Ordering::Relaxed));
        let cpu = thread_cpu_ns.saturating_sub(self.ui.start_cpu_ns.load(Ordering::Relaxed));
        let start = self.ui.start_word.load(Ordering::Relaxed);
        let observed = if start & BIG == 0 { start } else { cpu_word };
        self.ui.seq.fetch_add(1,Ordering::SeqCst);
        self.ui.turn_ns.store(ns,Ordering::SeqCst);
        self.ui.cpu_ns.store(cpu,Ordering::SeqCst);
        self.ui.core.store(observed,Ordering::SeqCst);
        self.ui.seq.fetch_add(1,Ordering::SeqCst);
    }
    /// UI turns finished so far; it stands still while the UI thread is stuck inside one.
    pub fn ui_turns_done(&self) -> u64 { self.ui.seq.load(Ordering::SeqCst) / 2 }
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn note_acq_frame(&self, now_ns:u64, forced:bool) {
        self.last_acq_ns.store(now_ns,Ordering::Relaxed);
        self.acq[usize::from(forced)].fetch_add(1,Ordering::Relaxed);
    }
    pub fn record_gpu_frame_collect(&self, frame_seq:u64, present_ns:u64, gpu_ns:u64, vop_wait_ns:u64,
        jit:&RelaxLiveSnapshot, free_mib_probe:Option<fn()->u32>) -> (Option<String>,Option<String>) {
        let mut r = self.ring.lock().unwrap();
        let acq = self.acq.each_ref().map(|n| n.load(Ordering::Relaxed));
        let previous = r.last_jit;
        r.last_jit = *jit;
        let prev_ns = r.last_present.replace(present_ns);
        let mut s = SpikeInputs { gpu_ns,vop_wait_ns, ..Default::default() };
        let seq = self.ui.seq.load(Ordering::SeqCst);
        if seq != r.last_turn_seq && seq & 1 == 0 {
            let turn = self.ui.turn_ns.load(Ordering::SeqCst);
            let cpu = self.ui.cpu_ns.load(Ordering::SeqCst);
            let core = self.ui.core.load(Ordering::SeqCst);
            if self.ui.seq.load(Ordering::SeqCst) == seq {
                r.last_turn_seq = seq;
                r.core = Some(core);
                s.ui_turn_ns = turn;
                s.ui_cpu_ns = cpu;
                s.ui_on_little = core & BIG == 0;
            }
        }
        let Some(prev_ns) = prev_ns else {
            r.window = Window { start_ns:present_ns, acq_start:acq, ..Default::default() };
            return (None,None);
        };
        s.frame_ns = present_ns.saturating_sub(prev_ns);
        // A steady GPU-bound or 60Hz-paced frame whose UI CPU work fits within
        // the budget leaves headroom on background cores for pool maintenance.
        let gpu_paced = s.gpu_ns >= UI_BUDGET_NS
            && s.ui_turn_ns <= s.gpu_ns
            && s.frame_ns.saturating_sub(s.gpu_ns) <= UI_BUDGET_NS;
        let ui_cpu_ok = if s.ui_turn_ns != 0 {
            r.last_ui_cpu_ns = s.ui_cpu_ns;
            s.ui_cpu_ns <= UI_BUDGET_NS
        } else {
            r.last_turn_seq != 0 && s.gpu_ns > 0 && r.last_ui_cpu_ns <= UI_BUDGET_NS
        };
        let vsync_paced = s.frame_ns <= 18_000_000 && ui_cpu_ok;
        let slow = u32::from(s.frame_ns > UI_BUDGET_NS && !gpu_paced && !vsync_paced);
        let prev = self.recent_slow_frames.load(Ordering::Relaxed);
        self.recent_slow_frames.store(((prev << 1) | slow) & 0b111, Ordering::Relaxed);
        s.jit_ui_wait_ns = jit.ui_wait_ns_total.saturating_sub(previous.ui_wait_ns_total);
        s.owner_wait_ns = jit.owner_wait_ns_total.saturating_sub(previous.owner_wait_ns_total);
        // (after another session's frame there is no earlier total to compare with)
        let hal_ns = if jit.hal_session == previous.hal_session {
            jit.hal_wait_ns_total.saturating_sub(previous.hal_wait_ns_total)
        } else { 0 };
        if acq != [0,0] { s.acq_gap_ns = present_ns.saturating_sub(self.last_acq_ns.load(Ordering::Relaxed)); }
        let cause = dominant_cause(&s);
        r.push(FrameRecord { frame_us:(s.frame_ns/1000).min(u64::from(u32::MAX)) as u32,cause });
        r.gpu.push(gpu_ns);
        let core = Core(r.core);
        let w = &mut r.window;
        w.frames += 1;
        w.max_ns = w.max_ns.max(s.frame_ns);
        w.ui_ns = w.ui_ns.saturating_add(s.ui_turn_ns);
        w.gpu_ns = w.gpu_ns.saturating_add(gpu_ns);
        w.vop_ns = w.vop_ns.saturating_add(vop_wait_ns);
        w.jit_ns = w.jit_ns.saturating_add(s.jit_ui_wait_ns);
        w.hal_ns = w.hal_ns.saturating_add(hal_ns);
        w.max_hal_ns = w.max_hal_ns.max(hal_ns);
        w.little += u64::from(s.ui_on_little);
        let mut spike = None;
        if s.frame_ns > SPIKE_THRESHOLD_NS {
            w.spikes += 1;
            if w.spikes <= MAX_SPIKES_PER_SEC {
                let wait = if cause != CAUSE_JIT_UI { "" } else if s.owner_wait_ns > s.jit_ui_wait_ns {
                    " wait=own_w"
                } else { " wait=jit_w" };
                spike = Some(format!("[perf-spike] f={frame_seq} dt={}ms cause={}{wait} ui={}ms(cpu={}ms) gpu={}ms vop={}ms jit_w={}ms own_w={}ms hal_w={}ms core={core} acq_gap={}ms fns={} dem={} o3={}",
                    Ms(s.frame_ns),cause_name(cause),Ms(s.ui_turn_ns),Ms(s.ui_cpu_ns),Ms(gpu_ns),Ms(vop_wait_ns),
                    Ms(s.jit_ui_wait_ns),Ms(s.owner_wait_ns),Ms(hal_ns),Ms(s.acq_gap_ns),jit.fns,jit.direct_installs.saturating_sub(previous.direct_installs),jit.o3));
            }
        }
        let elapsed = present_ns.saturating_sub(w.start_ns);
        if elapsed < SUMMARY_INTERVAL_NS { return (spike,None); }
        r.summarize(elapsed,acq);
        let gpu_p95 = std::mem::take(&mut r.gpu).percentile_ns(95).unwrap_or(0);
        let w = std::mem::replace(&mut r.window,Window { start_ns:present_ns,acq_start:acq,..Default::default() });
        let p = &r.summary;
        let ram = free_mib_probe.map_or(0,|probe| probe());
        let summary = format!("[perf] t={}.{}s fps={} p50={}ms p95={}ms p99={}ms max={}ms ui={}ms gpu={}ms(p95={}ms) vop={}ms jit_w={}ms hal_w={}ms(max={}ms) hold={} core={core} a53={} acq={}Hz(f={}%) fns={} o2={} o3={} o3b={}/{} ram={ram}MiB spikes={}",
            present_ns/1_000_000_000,present_ns/100_000_000%10,p.fps,Ms(u64::from(p.p50_us)*1000),Ms(u64::from(p.p95_us)*1000),
            Ms(u64::from(p.p99_us)*1000),Ms(w.max_ns),Ms(w.ui_ns/w.frames),Ms(w.gpu_ns/w.frames),Ms(gpu_p95),Ms(w.vop_ns/w.frames),
            Ms(w.jit_ns/w.frames),Ms(w.hal_ns/w.frames),Ms(w.max_hal_ns),Hold(jit.hal_hold.and_then(|take| take())),w.little,p.acq_hz,p.forced_pct,jit.fns,jit.o2,jit.o3,jit.o3b_done,jit.o3b_eligible,w.spikes);
        (spike,Some(summary))
    }
    pub fn hud_metrics(&self, now_ns:u64, jit_enabled:bool) -> HudLiveMetrics {
        let r = self.ring.lock().unwrap();
        let fresh = r.last_present.is_some_and(|t| now_ns.saturating_sub(t) < SUMMARY_INTERVAL_NS);
        let acq_valid = self.acq.iter().any(|v| v.load(Ordering::Relaxed) != 0);
        let acq_fresh = now_ns.saturating_sub(self.last_acq_ns.load(Ordering::Relaxed)) < SUMMARY_INTERVAL_NS;
        let mut m = HudLiveMetrics { fps:if fresh { r.summary.fps } else { 0 },
            p95_ms_x10:(r.summary.p95_us.saturating_add(50)/100).min(u32::from(u16::MAX)) as u16,
            acq_hz:if acq_fresh { r.summary.acq_hz } else { 0 }, acq_valid,
            ui_on_big:r.core.is_some_and(|w| w & BIG != 0),ui_core_valid:r.core.is_some(),
            ui_core_id:(r.core.unwrap_or(0) & 0xffff).min(255) as u8,jit_enabled,..Default::default() };
        let n = r.len.min(HUD_BARS);
        for (i,dst) in m.bars[HUD_BARS-n..].iter_mut().enumerate() {
            let b = r.records[(r.next+RING_CAP-n+i)%RING_CAP];
            *dst = HudBarSample { frame_us:b.frame_us, cause:b.cause };
        }
        m
    }
}
pub fn global_telemetry() -> &'static LiveTelemetry {
    static TELEMETRY:OnceLock<LiveTelemetry> = OnceLock::new();
    TELEMETRY.get_or_init(LiveTelemetry::new)
}
pub fn note_touch_active(active: bool) {
    global_telemetry().touch_active.store(active, Ordering::Release);
}

pub fn is_touch_active() -> bool {
    global_telemetry().touch_active.load(Ordering::Acquire)
}

pub fn is_ui_busy() -> bool {
    let telemetry = global_telemetry();
    telemetry.touch_active.load(Ordering::Acquire)
        || telemetry.recent_slow_frames.load(Ordering::Relaxed) == 0b111
}

pub fn set_jit_enabled(enabled:bool) { global_telemetry().jit_enabled.store(enabled,Ordering::Relaxed); }
pub fn note_ui_turn_begin(now_ns:u64,cpu_word:u32,thread_cpu_ns:u64) {
    global_telemetry().note_ui_turn_begin(now_ns,cpu_word,thread_cpu_ns);
}
pub fn note_ui_turn_end(now_ns:u64,cpu_word:u32,thread_cpu_ns:u64) {
    global_telemetry().note_ui_turn_end(now_ns,cpu_word,thread_cpu_ns);
}
pub fn note_acq_frame(now_ns:u64,forced:bool) { global_telemetry().note_acq_frame(now_ns,forced); }
pub fn ui_turns_done() -> u64 { global_telemetry().ui_turns_done() }
pub fn hud_metrics(now_ns:u64) -> HudLiveMetrics {
    let t = global_telemetry();
    t.hud_metrics(now_ns,t.jit_enabled.load(Ordering::Relaxed))
}
/// A frame of `session` reached the display.
pub fn record_gpu_frame(session:u32,frame_seq:u64,present_ns:u64,gpu_ns:u64,vop_wait_ns:u64,jit:&JitHudInput,free_mib_probe:Option<fn()->u32>) {
    // The log worker owns the lines and the queue it drains.
    #[cfg(feature = "relax")]
    let _kept = relax_compiler::zone_alloc::kept();
    let mut live = RelaxLiveSnapshot::from(jit);
    live.hal_wait_ns_total = Hal::global().session_view(session).map_or(0, |s| s.live.wait_ns());
    live.hal_session = session;
    live.hal_hold = Some(|| Hal::global().take_longest_hold());
    let (spike,summary) = global_telemetry().record_gpu_frame_collect(frame_seq,present_ns,gpu_ns,vop_wait_ns,&live,free_mib_probe);
    if spike.is_some() || summary.is_some() {
        let log = global_perf_log();
        if let Some(line) = spike { let _ = log.push(line); }
        if let Some(line) = summary { let _ = log.push(line); }
    }
}

/// Frames a [`FrameLatencyRing`] remembers.
pub const FRAME_LATENCY_SLOTS: usize = 512;
const SAMPLE_WORDS: usize = 11;

/// One compositor frame. All stamps share one monotonic clock; 0 means "not observed".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameLatencySample {
    pub frame_seq: u64,
    /// Oldest input event in this frame, as stamped by its interrupt. 0: no input.
    pub t_irq_ns: u64,
    pub t_deliver_ns: u64,
    pub t_begin_ns: u64,
    pub t_submit_ns: u64,
    pub t_gpu_done_ns: u64,
    /// The display latched the frame. 0 on a path with no latch feedback.
    pub t_flip_ns: u64,
    pub gpu_ns: u64,
    pub target_frame_ns: u64,
    pub ai_active: bool,
    pub ai_yields: u32,
}

impl FrameLatencySample {
    fn words(&self) -> [u64; SAMPLE_WORDS] {
        [self.frame_seq, self.t_irq_ns, self.t_deliver_ns, self.t_begin_ns, self.t_submit_ns,
            self.t_gpu_done_ns, self.t_flip_ns, self.gpu_ns, self.target_frame_ns,
            u64::from(self.ai_active), u64::from(self.ai_yields)]
    }

    fn from_words(w: [u64; SAMPLE_WORDS]) -> Self {
        Self { frame_seq: w[0], t_irq_ns: w[1], t_deliver_ns: w[2], t_begin_ns: w[3], t_submit_ns: w[4],
            t_gpu_done_ns: w[5], t_flip_ns: w[6], gpu_ns: w[7], target_frame_ns: w[8],
            ai_active: w[9] != 0, ai_yields: w[10] as u32 }
    }
}

/// Nearest-rank percentiles. All zero when nothing was measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Percentiles {
    pub p50: u64,
    pub p95: u64,
    pub p99: u64,
    pub max: u64,
}

impl Percentiles {
    fn of(values: &mut [u64]) -> Self {
        values.sort_unstable();
        let n = values.len();
        if n == 0 { return Self::default() }
        let at = |p: usize| values[(n * p).div_ceil(100) - 1];
        Self { p50: at(50), p95: at(95), p99: at(99), max: values[n - 1] }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LatencySummary {
    pub frames: u32,
    /// Frames that carried an input stamp.
    pub input_frames: u32,
    /// Interrupt to display latch, over input frames with an observed latch.
    pub motion_to_photon_ns: Percentiles,
    pub input_to_submit_ns: Percentiles,
    /// Between consecutive frames of one run: an idle gap before a frame is left out.
    pub frame_interval_ns: Percentiles,
    pub gpu_ns: Percentiles,
    pub missed_vblanks: u64,
    pub ai_yield_total: u64,
    pub ai_active_frames: u32,
}

/// `tag` is 0 (never written), `2n+1` while frame `n` is being written and `2n+2` after.
struct LatencySlot {
    tag: AtomicU64,
    words: [AtomicU64; SAMPLE_WORDS],
}

/// The last [`FRAME_LATENCY_SLOTS`] frames. Atomics only: recording never waits or allocates.
/// Input stamps are handed over from one compositor thread.
pub struct FrameLatencyRing {
    head: AtomicU64,
    input_irq_ns: AtomicU64,
    input_deliver_ns: AtomicU64,
    slots: [LatencySlot; FRAME_LATENCY_SLOTS],
}

impl Default for FrameLatencyRing {
    fn default() -> Self { Self::new() }
}

impl FrameLatencyRing {
    pub const fn new() -> Self {
        Self {
            head: AtomicU64::new(0), input_irq_ns: AtomicU64::new(0), input_deliver_ns: AtomicU64::new(0),
            slots: [const { LatencySlot { tag: AtomicU64::new(0), words: [const { AtomicU64::new(0) }; SAMPLE_WORDS] } };
                FRAME_LATENCY_SLOTS],
        }
    }

    /// An input event reached the compositor. The oldest one waits for the next frame.
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn note_input(&self, irq_ns: u64, deliver_ns: u64) {
        if irq_ns != 0 && self.input_irq_ns.compare_exchange(0, irq_ns, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            self.input_deliver_ns.store(deliver_ns, Ordering::SeqCst);
        }
    }

    /// `(t_irq_ns, t_deliver_ns)` of the frame being built now, `(0, 0)` without input.
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn take_input(&self) -> (u64, u64) {
        let deliver = self.input_deliver_ns.swap(0, Ordering::SeqCst);
        (self.input_irq_ns.swap(0, Ordering::SeqCst), deliver)
    }

    /// A writer lapped by a whole ring loses its sample rather than waiting.
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn record(&self, sample: &FrameLatencySample) {
        let n = self.head.fetch_add(1, Ordering::SeqCst);
        let slot = &self.slots[(n % FRAME_LATENCY_SLOTS as u64) as usize];
        let seen = slot.tag.load(Ordering::SeqCst);
        if seen & 1 != 0 || seen > 2 * n
            || slot.tag.compare_exchange(seen, 2 * n + 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        let words = sample.words();
        for i in 0..words.len() { slot.words[i].store(words[i], Ordering::SeqCst); }
        slot.tag.store(2 * n + 2, Ordering::SeqCst);
    }

    /// A frame whose producer measured ages on its own clock, placed on `now_ns`'s clock.
    /// It has no latch feedback, so `t_flip_ns` stays 0.
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn record_ages(&self, now_ns: u64, frame_seq: u64, begin_age_ns: u64, submit_age_ns: u64,
        done_age_ns: u64, gpu_ns: u64, target_frame_ns: u64)
    {
        let at = |age: u64| now_ns.saturating_sub(age);
        let (t_irq_ns, t_deliver_ns) = self.take_input();
        self.record(&FrameLatencySample {
            frame_seq, t_irq_ns, t_deliver_ns, t_begin_ns: at(begin_age_ns), t_submit_ns: at(submit_age_ns),
            t_gpu_done_ns: at(done_age_ns), gpu_ns, target_frame_ns, ..Default::default()
        });
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    fn read(&self, n: u64) -> Option<FrameLatencySample> {
        let slot = &self.slots[(n % FRAME_LATENCY_SLOTS as u64) as usize];
        if slot.tag.load(Ordering::SeqCst) != 2 * n + 2 { return None }
        let words = std::array::from_fn(|i| slot.words[i].load(Ordering::SeqCst));
        (slot.tag.load(Ordering::SeqCst) == 2 * n + 2).then(|| FrameLatencySample::from_words(words))
    }

    /// For queries, not for frame paths: it copies and sorts on the stack.
    pub fn summary(&self) -> LatencySummary {
        let head = self.head.load(Ordering::SeqCst);
        let mut frames = [FrameLatencySample::default(); FRAME_LATENCY_SLOTS];
        let mut len = 0;
        for n in head.saturating_sub(FRAME_LATENCY_SLOTS as u64)..head {
            if let Some(sample) = self.read(n) {
                frames[len] = sample;
                len += 1;
            }
        }
        let frames = &frames[..len];
        let mut out = LatencySummary { frames: len as u32, ..Default::default() };
        for f in frames {
            out.input_frames += u32::from(f.t_irq_ns != 0);
            out.ai_active_frames += u32::from(f.ai_active);
            out.ai_yield_total += u64::from(f.ai_yields);
        }
        let mut values = [0u64; FRAME_LATENCY_SLOTS];
        let mut collect = |value: &dyn Fn(&FrameLatencySample) -> Option<u64>| {
            let mut n = 0;
            for v in frames.iter().filter_map(value) {
                values[n] = v;
                n += 1;
            }
            Percentiles::of(&mut values[..n])
        };
        let since_irq = |t: u64, f: &FrameLatencySample| (f.t_irq_ns != 0 && t != 0).then(|| t.saturating_sub(f.t_irq_ns));
        out.motion_to_photon_ns = collect(&|f| since_irq(f.t_flip_ns, f));
        out.input_to_submit_ns = collect(&|f| since_irq(f.t_submit_ns, f));
        out.gpu_ns = collect(&|f| (f.gpu_ns != 0).then_some(f.gpu_ns));
        let mut intervals = [0u64; FRAME_LATENCY_SLOTS];
        let mut n = 0;
        for pair in frames.windows(2) {
            let (prev, next) = (&pair[0], &pair[1]);
            let (from, to) = if prev.t_flip_ns != 0 && next.t_flip_ns != 0 {
                (prev.t_flip_ns, next.t_flip_ns)
            } else {
                (prev.t_submit_ns, next.t_submit_ns)
            };
            let target = next.target_frame_ns;
            // Work that began a whole frame after the last one was never due at that VBlank.
            if from == 0 || to <= from || (target != 0 && next.t_begin_ns >= from.saturating_add(target)) { continue }
            intervals[n] = to - from;
            n += 1;
            if target != 0 {
                out.missed_vblanks += ((to - from + target / 2) / target).saturating_sub(1);
            }
        }
        out.frame_interval_ns = Percentiles::of(&mut intervals[..n]);
        out
    }
}

/// The ring of this image's compositor.
pub fn frame_latency() -> &'static FrameLatencyRing {
    static RING: FrameLatencyRing = FrameLatencyRing::new();
    &RING
}

#[cfg(test)]
mod tests {
    use super::*;

    static GLOBAL_TELEMETRY_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn async_perf_log_caps_queue_and_drops_overflow_without_blocking() {
        let log = AsyncPerfLog::new();
        for i in 0..MAX_LOG_QUEUE + 4 {
            assert_eq!(log.push(i.to_string()), i < MAX_LOG_QUEUE);
        }
        for i in 0..MAX_LOG_QUEUE {
            assert_eq!(log.pop_blocking(), i.to_string());
        }
        assert!(log.q.lock().unwrap().is_empty());
    }

    #[test]
    fn perf_telemetry_record_gpu_frame_returns_without_blocking_on_summary() {
        let _guard = GLOBAL_TELEMETRY_TEST.lock().unwrap();
        let jit = JitHudInput::default();
        let start = global_telemetry().ring.lock().unwrap().last_present.unwrap_or(0);
        record_gpu_frame(0, 0, start, 0, 0, &jit, None);
        let end = start + SUMMARY_INTERVAL_NS + 1_000_000;
        record_gpu_frame(0, 1, end, 30_000_000, 0, &jit, None);
        assert!(PERF_LOG.get().is_some(), "reporting went through the async logger");
        let metrics = hud_metrics(end);
        assert!(metrics.fps > 0, "summary published");
        let spike = metrics.bars.last().unwrap();
        assert_eq!(spike.frame_us, 1_001_000);
        assert_eq!(cause_name(spike.cause), "GPU");
    }

    #[test]
    fn ui_busy_tracks_touch_and_three_consecutive_slow_frames() {
        let _guard = GLOBAL_TELEMETRY_TEST.lock().unwrap();
        let t = global_telemetry();
        let jit = RelaxLiveSnapshot::default();
        note_touch_active(true);
        assert!(is_ui_busy());
        note_touch_active(false);
        assert!(!is_ui_busy());
        t.record_gpu_frame_collect(0, 0, 0, 0, &jit, None);
        for i in 1..=3 {
            t.record_gpu_frame_collect(i, i * 15_000_000, 0, 0, &jit, None);
            assert_eq!(is_ui_busy(), i == 3);
        }
        t.record_gpu_frame_collect(4, 59_000_000, 0, 0, &jit, None);
        assert!(!is_ui_busy(), "14 ms clears the slow-frame window");
        for i in 5..=7 {
            let end = 59_000_000 + (i - 4) * 17_000_000;
            t.note_ui_turn_begin(end - 12_000_000, BIG, 0);
            t.note_ui_turn_end(end, BIG, 12_000_000);
            t.record_gpu_frame_collect(i, end, 15_000_000, 0, &jit, None);
        }
        assert!(!is_ui_busy(), "GPU-paced frames leave CPU time for prewarming");
        note_touch_active(true);
        assert!(is_ui_busy(), "touch still pauses a GPU-paced app");
        note_touch_active(false);
        for i in 8..=10 {
            let end = 59_000_000 + (i - 4) * 17_000_000;
            t.note_ui_turn_begin(end - 16_000_000, BIG, 0);
            t.note_ui_turn_end(end, BIG, 16_000_000);
            t.record_gpu_frame_collect(i, end, 15_000_000, 0, &jit, None);
        }
        assert!(is_ui_busy(), "the UI now takes longer than the GPU");
        t.record_gpu_frame_collect(11, 175_000_000, 0, 0, &jit, None);
        assert!(!is_ui_busy());
        for i in 12..=14 {
            let end = 175_000_000 + (i - 11) * 15_000_000;
            t.note_ui_turn_begin(end - 12_000_000, BIG, 0);
            t.note_ui_turn_end(end, BIG, 12_000_000);
            t.record_gpu_frame_collect(i, end, 10_000_000, 0, &jit, None);
        }
        assert!(!is_ui_busy(), "steady 60+ fps vsync within UI budget stays idle for background work");
        for i in 15..=17 {
            let end = 220_000_000 + (i - 14) * 15_000_000;
            t.note_ui_turn_begin(end - 15_000_000, BIG, 0);
            t.note_ui_turn_end(end, BIG, 15_000_000);
            t.record_gpu_frame_collect(i, end, 10_000_000, 0, &jit, None);
        }
        assert!(is_ui_busy(), "over-budget UI turns at 60 fps still pause background work");
        // Wall-time UI wait on vsync with CPU within budget stays idle, including when
        // GPU collects while the UI thread is mid-turn (seq odd).
        for i in 18..=20 {
            let end = 265_000_000 + (i - 17) * 15_400_000;
            t.note_ui_turn_begin(end - 14_500_000, BIG, 0);
            t.note_ui_turn_end(end, BIG, 12_000_000);
            t.record_gpu_frame_collect(i, end, 10_200_000, 0, &jit, None);
        }
        assert!(!is_ui_busy(), "vsync-waiting UI turn with <=14 ms CPU stays idle");
        for i in 21..=23 {
            let end = 311_200_000 + (i - 20) * 15_400_000;
            t.note_ui_turn_begin(end - 2_000_000, BIG, 0);
            t.record_gpu_frame_collect(i, end, 10_200_000, 0, &jit, None);
            t.note_ui_turn_end(end + 12_000_000, BIG, 12_000_000);
        }
        assert!(!is_ui_busy(), "mid-turn GPU collection at 60+ fps keeps prior CPU budget state");
    }

    #[test]
    fn perf_telemetry_steady_97hz_computes_fps_percentiles_and_summary_line() {
        static PROBES:AtomicU32 = AtomicU32::new(0);
        fn probe() -> u32 { PROBES.fetch_add(1,Ordering::Relaxed); 123 }
        let before = PROBES.load(Ordering::Relaxed);
        let t = LiveTelemetry::new();
        let j = RelaxLiveSnapshot { fns:22_000,o3:18,..Default::default() };
        for i in 0..=98 {
            let now = i*10_266_471;
            t.note_ui_turn_begin(now,BIG|4,0);
            t.note_ui_turn_end(now+2_000_000,BIG|4,1_000_000);
            let (spike,summary) = t.record_gpu_frame_collect(i,now,3_000_000,400_000,&j,Some(probe));
            assert!(spike.is_none());
            if i == 98 {
                assert_eq!(summary.as_deref(),Some("[perf] t=1.0s fps=97 p50=10.3ms p95=10.3ms p99=10.3ms max=10.3ms ui=2.0ms gpu=3.0ms(p95=3.0ms) vop=0.4ms jit_w=0.0ms hal_w=0.0ms(max=0.0ms) hold=none core=A72(4) a53=0 acq=0Hz(f=0%) fns=22000 o2=0 o3=18 o3b=0/0 ram=123MiB spikes=0"));
            } else { assert!(summary.is_none()); }
        }
        assert_eq!(PROBES.load(Ordering::Relaxed)-before,1);
        assert_eq!(t.hud_metrics(1_010_000_000,true).p95_ms_x10,103);
    }
    #[test]
    fn perf_telemetry_nested_pumps_keep_the_outer_turn_until_submission() {
        let t = LiveTelemetry::new();
        let j = RelaxLiveSnapshot::default();
        t.record_gpu_frame_collect(0,0,0,0,&j,None);
        t.note_ui_turn_begin(1_000_000,2,2_000_000);
        t.note_ui_turn_begin(8_000_000,BIG|4,6_000_000);
        t.note_ui_turn_begin(21_000_000,BIG|4,7_000_000);
        assert_eq!(t.ui_turns_done(),0);
        t.note_ui_turn_end(29_000_000,BIG|4,10_000_000);
        t.note_ui_turn_end(30_000_000,BIG|4,11_000_000);
        assert_eq!(t.ui_turns_done(),1);
        let (line,_) = t.record_gpu_frame_collect(1,31_000_000,9_000_000,0,&j,None);
        let line = line.unwrap();
        assert!(line.contains("cause=SCHED ui=28.0ms(cpu=8.0ms)"),"{line}");
        assert!(line.contains("core=A53(2)"),"{line}");
        t.note_ui_turn_begin(32_000_000,BIG|4,12_000_000);
        t.note_ui_turn_end(33_000_000,BIG|4,13_000_000);
        assert_eq!(t.ui_turns_done(),2);
        assert_eq!(t.ui.turn_ns.load(Ordering::Relaxed),1_000_000);
    }

    #[test]
    fn perf_telemetry_spikes_rank_distinct_durations_for_log_and_hud() {
        for (gpu,vop,jit,owner,cause,wait) in [
            (9u64,12u64,5u64,4u64,CAUSE_UI,""), (18,12,5,4,CAUSE_GPU,""),
            (9,18,5,4,CAUSE_VOP,""), (9,12,16,15,CAUSE_JIT_UI," wait=jit_w"),
            (9,12,5,13,CAUSE_UI,""), (9,12,5,16,CAUSE_JIT_UI," wait=own_w"),
        ] {
            let t = LiveTelemetry::new();
            let mut j = RelaxLiveSnapshot::default();
            t.record_gpu_frame_collect(0,0,0,0,&j,None);
            let now = 40_000_000;
            t.note_ui_turn_begin(now-24_000_000,BIG,0);
            t.note_ui_turn_end(now,BIG,14_000_000);
            j.ui_wait_ns_total = jit*1_000_000;
            j.owner_wait_ns_total = owner*1_000_000;
            let (line,_) = t.record_gpu_frame_collect(1,now,gpu*1_000_000,vop*1_000_000,&j,None);
            let line = line.unwrap();
            assert!(line.contains(&format!("cause={}{wait} ui=",cause_name(cause))),"{line}");
            assert_eq!(t.hud_metrics(now,true).bars.last().unwrap().cause,cause);
        }
    }

    #[test]
    fn perf_telemetry_spike_emits_cause_attributed_log_and_rate_limits() {
        let t = LiveTelemetry::new();
        let mut j = RelaxLiveSnapshot::default();
        for i in 0..=11 {
            j.owner_wait_ns_total += 5_000_000;
            j.direct_installs += 3;
            j.hal_wait_ns_total += 2_000_000;
            j.hal_hold = Some(|| Some(StateHold { ns: 7_000_000, site: std::panic::Location::caller() }));
            let (spike,summary) = t.record_gpu_frame_collect(i,i*100_000_000,0,0,&j,None);
            assert_eq!(spike.is_some(),(1..=4).contains(&i) || i==11);
            if let Some(line) = spike {
                assert!(line.contains("dt=100.0ms cause=JIT_UI wait=own_w"));
                assert!(line.contains("own_w=5.0ms hal_w=2.0ms"));
                assert!(line.contains("fns=0 dem=3 "));
            }
            if i == 10 {
                let line = summary.unwrap();
                assert!(line.ends_with("spikes=10"));
                assert!(line.contains(" hal_w=2.0ms(max=2.0ms) hold=7.0ms@perf_telemetry.rs:"),"{line}");
            }
        }
    }
    #[test]
    fn perf_telemetry_acq_rate_and_forced_percentage_and_hud_bars_order() {
        let t = LiveTelemetry::new();
        let j = RelaxLiveSnapshot::default();
        t.record_gpu_frame_collect(0,0,0,0,&j,None);
        let mut now = 0;
        for i in 1u64..=248 {
            now += 5_000_000+i.saturating_sub(200)*1000;
            if i%2 == 0 { t.note_acq_frame(now,i%8 == 0); }
            let (_,summary) = t.record_gpu_frame_collect(i,now,0,0,&j,None);
            if let Some(line) = summary { assert!(line.contains("acq=100Hz(f=25%)"),"{line}"); }
        }
        let m = t.hud_metrics(now,false);
        assert!(m.acq_valid);
        assert_eq!(m.acq_hz,100);
        for (i,b) in m.bars.iter().enumerate() { assert_eq!(b.frame_us,5001+i as u32); }
    }
    #[test]
    fn perf_telemetry_detects_a53_core_migration_on_begin_or_end() {
        let t = LiveTelemetry::new();
        let j = RelaxLiveSnapshot::default();
        t.record_gpu_frame_collect(0,0,0,0,&j,None);
        for (i,(a,b,id)) in [(2,BIG|4,2),(BIG|5,1,1)].into_iter().enumerate() {
            let now = (i+1) as u64 * 30_000_000;
            t.note_ui_turn_begin(now-6_000_000,a,100);
            t.note_ui_turn_end(now,b,300);
            let (line,_) = t.record_gpu_frame_collect(i as u64,now,0,0,&j,None);
            assert!(line.unwrap().contains("cause=SCHED"));
            let m = t.hud_metrics(now,true);
            assert_eq!((m.ui_core_valid,m.ui_on_big,m.ui_core_id),(true,false,id));
        }
    }
    #[test]
    fn latency_ring_summarizes_the_newest_frames_exactly() {
        const FRAME: u64 = 8_333_333;
        let ring = FrameLatencyRing::new();
        assert_eq!(ring.summary(), LatencySummary::default());
        // Overwritten below: none of these may show up.
        for _ in 0..FRAME_LATENCY_SLOTS {
            ring.record(&FrameLatencySample { t_irq_ns: 1, t_flip_ns: u64::MAX, gpu_ns: u64::MAX, ..Default::default() });
        }
        for _ in 0..FRAME_LATENCY_SLOTS - 240 { ring.record(&FrameLatencySample::default()); }
        let mut now = 1_000_000_000;
        let mut last_flip = now;
        for i in 1..=240u64 {
            // Frame 200 is one VBlank late; frame 201 starts after half a second of idle.
            now += FRAME + if i == 200 { FRAME } else { 0 } + if i == 201 { 500_000_000 } else { 0 };
            ring.note_input(now - i * 10_000, now - i * 10_000 + 100);
            ring.note_input(now, now);
            let (t_irq_ns, t_deliver_ns) = ring.take_input();
            assert_eq!(t_deliver_ns, t_irq_ns + 100, "the oldest input waits for the frame");
            // Built right after the last flip, except the one that waited out the idle time.
            let begin = if i == 201 { now - 5_000_000 } else { last_flip + 1_000_000 };
            last_flip = now;
            ring.record(&FrameLatencySample {
                frame_seq: i, t_irq_ns, t_deliver_ns, t_begin_ns: begin, t_submit_ns: t_irq_ns + 1_000,
                t_gpu_done_ns: now - 1, t_flip_ns: now, gpu_ns: i * 100, target_frame_ns: FRAME,
                ai_active: i % 2 == 0, ai_yields: 2,
            });
        }
        let s = ring.summary();
        assert_eq!((s.frames, s.input_frames, s.ai_active_frames, s.ai_yield_total), (512, 240, 120, 480));
        assert_eq!(s.motion_to_photon_ns, Percentiles { p50: 1_200_000, p95: 2_280_000, p99: 2_380_000, max: 2_400_000 });
        assert_eq!(s.input_to_submit_ns, Percentiles { p50: 1_000, p95: 1_000, p99: 1_000, max: 1_000 });
        assert_eq!(s.gpu_ns, Percentiles { p50: 12_000, p95: 22_800, p99: 23_800, max: 24_000 });
        assert_eq!((s.frame_interval_ns.p50, s.frame_interval_ns.max, s.missed_vblanks), (FRAME, 2 * FRAME, 1));
        ring.record_ages(2_000, 7, 900, 800, 100, 700, FRAME);
        let last = ring.read(ring.head.load(Ordering::SeqCst) - 1).unwrap();
        assert_eq!((last.t_begin_ns, last.t_submit_ns, last.t_gpu_done_ns, last.t_flip_ns), (1_100, 1_200, 1_900, 0));
    }
}
