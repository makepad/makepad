//! UI and acquisition publish atomic samples. The GPU worker alone owns the rolling window.
use makepad_os_core::jit_hud::{
    cause_name, classify_spike, HudBarSample, HudLiveMetrics, JitHudInput, SpikeInputs, HUD_BARS,
    SPIKE_THRESHOLD_NS,
};
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

const RING_CAP: usize = 128;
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
    pub o2: u64,
    pub o3: u64,
    pub o3b_done: u64,
    pub o3b_eligible: u64,
}
impl From<&JitHudInput> for RelaxLiveSnapshot {
    fn from(j: &JitHudInput) -> Self {
        Self {
            ui_wait_ns_total: j.ui_wait_ns_total, owner_wait_ns_total: j.owner_wait_ns_total,
            fns: j.display_fns(), o2: j.o2_done, o3: j.o3_done,
            o3b_done: j.o3b_done, o3b_eligible: j.o3b_eligible,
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
    little: u64,
    spikes: u64,
    acq_start: [u64; 2],
}
struct RingState {
    records: [FrameRecord; RING_CAP],
    next: usize,
    len: usize,
    sort_us: [u32; RING_CAP],
    last_present: Option<u64>,
    last_jit: RelaxLiveSnapshot,
    last_turn_seq: u64,
    core: Option<u32>,
    window: Window,
    summary: PerfWindowSummary,
}
impl RingState {
    fn new() -> Self {
        Self { records:[FrameRecord::default();RING_CAP], next:0, len:0, sort_us:[0;RING_CAP],
            last_present:None, last_jit:RelaxLiveSnapshot::default(), last_turn_seq:0, core:None,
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
struct Ms(u64);
impl fmt::Display for Ms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tenths = self.0.saturating_add(50_000)/100_000;
        write!(f,"{}.{}",tenths/10,tenths%10)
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
    pub fn note_ui_turn_begin(&self, now_ns:u64, cpu_word:u32, thread_cpu_ns:u64) {
        self.ui.start_ns.store(now_ns,Ordering::Relaxed);
        self.ui.start_cpu_ns.store(thread_cpu_ns,Ordering::Relaxed);
        self.ui.start_word.store(cpu_word,Ordering::Relaxed);
        self.ui.begun.store(true,Ordering::Relaxed);
    }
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
        let slow = u32::from(s.frame_ns > 14_000_000);
        let prev = self.recent_slow_frames.load(Ordering::Relaxed);
        self.recent_slow_frames.store(((prev << 1) | slow) & 0b111, Ordering::Relaxed);
        s.jit_ui_wait_ns = jit.ui_wait_ns_total.saturating_sub(previous.ui_wait_ns_total);
        s.owner_wait_ns = jit.owner_wait_ns_total.saturating_sub(previous.owner_wait_ns_total);
        if acq != [0,0] { s.acq_gap_ns = present_ns.saturating_sub(self.last_acq_ns.load(Ordering::Relaxed)); }
        let cause = classify_spike(&s);
        r.push(FrameRecord { frame_us:(s.frame_ns/1000).min(u64::from(u32::MAX)) as u32,cause });
        let core = Core(r.core);
        let w = &mut r.window;
        w.frames += 1;
        w.max_ns = w.max_ns.max(s.frame_ns);
        w.ui_ns = w.ui_ns.saturating_add(s.ui_turn_ns);
        w.gpu_ns = w.gpu_ns.saturating_add(gpu_ns);
        w.vop_ns = w.vop_ns.saturating_add(vop_wait_ns);
        w.jit_ns = w.jit_ns.saturating_add(s.jit_ui_wait_ns);
        w.little += u64::from(s.ui_on_little);
        let mut spike = None;
        if s.frame_ns > SPIKE_THRESHOLD_NS {
            w.spikes += 1;
            if w.spikes <= MAX_SPIKES_PER_SEC {
                spike = Some(format!("[perf-spike] f={frame_seq} dt={}ms cause={} ui={}ms(cpu={}ms) gpu={}ms vop={}ms jit_w={}ms own_w={}ms core={core} acq_gap={}ms fns={} o3={}",
                    Ms(s.frame_ns),cause_name(cause),Ms(s.ui_turn_ns),Ms(s.ui_cpu_ns),Ms(gpu_ns),Ms(vop_wait_ns),
                    Ms(s.jit_ui_wait_ns),Ms(s.owner_wait_ns),Ms(s.acq_gap_ns),jit.fns,jit.o3));
            }
        }
        let elapsed = present_ns.saturating_sub(w.start_ns);
        if elapsed < SUMMARY_INTERVAL_NS { return (spike,None); }
        r.summarize(elapsed,acq);
        let w = std::mem::replace(&mut r.window,Window { start_ns:present_ns,acq_start:acq,..Default::default() });
        let p = &r.summary;
        let ram = free_mib_probe.map_or(0,|probe| probe());
        let summary = format!("[perf] t={}.{}s fps={} p50={}ms p95={}ms p99={}ms max={}ms ui={}ms gpu={}ms vop={}ms jit_w={}ms core={core} a53={} acq={}Hz(f={}%) fns={} o2={} o3={} o3b={}/{} ram={ram}MiB spikes={}",
            present_ns/1_000_000_000,present_ns/100_000_000%10,p.fps,Ms(u64::from(p.p50_us)*1000),Ms(u64::from(p.p95_us)*1000),
            Ms(u64::from(p.p99_us)*1000),Ms(w.max_ns),Ms(w.ui_ns/w.frames),Ms(w.gpu_ns/w.frames),Ms(w.vop_ns/w.frames),
            Ms(w.jit_ns/w.frames),w.little,p.acq_hz,p.forced_pct,jit.fns,jit.o2,jit.o3,jit.o3b_done,jit.o3b_eligible,w.spikes);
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
pub fn hud_metrics(now_ns:u64) -> HudLiveMetrics {
    let t = global_telemetry();
    t.hud_metrics(now_ns,t.jit_enabled.load(Ordering::Relaxed))
}
pub fn record_gpu_frame(frame_seq:u64,present_ns:u64,gpu_ns:u64,vop_wait_ns:u64,jit:&JitHudInput,free_mib_probe:Option<fn()->u32>) {
    let (spike,summary) = global_telemetry().record_gpu_frame_collect(frame_seq,present_ns,gpu_ns,vop_wait_ns,&jit.into(),free_mib_probe);
    if spike.is_some() || summary.is_some() {
        let log = global_perf_log();
        if let Some(line) = spike { let _ = log.push(line); }
        if let Some(line) = summary { let _ = log.push(line); }
    }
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
        record_gpu_frame(0, start, 0, 0, &jit, None);
        let end = start + SUMMARY_INTERVAL_NS + 1_000_000;
        record_gpu_frame(1, end, 30_000_000, 0, &jit, None);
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
                assert_eq!(summary.as_deref(),Some("[perf] t=1.0s fps=97 p50=10.3ms p95=10.3ms p99=10.3ms max=10.3ms ui=2.0ms gpu=3.0ms vop=0.4ms jit_w=0.0ms core=A72(4) a53=0 acq=0Hz(f=0%) fns=22000 o2=0 o3=18 o3b=0/0 ram=123MiB spikes=0"));
            } else { assert!(summary.is_none()); }
        }
        assert_eq!(PROBES.load(Ordering::Relaxed)-before,1);
        assert_eq!(t.hud_metrics(1_010_000_000,true).p95_ms_x10,103);
    }
    #[test]
    fn perf_telemetry_spike_emits_cause_attributed_log_and_rate_limits() {
        let t = LiveTelemetry::new();
        let mut j = RelaxLiveSnapshot::default();
        for i in 0..=11 {
            j.owner_wait_ns_total += 5_000_000;
            let (spike,summary) = t.record_gpu_frame_collect(i,i*100_000_000,0,0,&j,None);
            assert_eq!(spike.is_some(),(1..=4).contains(&i) || i==11);
            if let Some(line) = spike { assert!(line.contains("dt=100.0ms cause=JIT_UI")); assert!(line.contains("own_w=5.0ms")); }
            if i == 10 { assert!(summary.unwrap().ends_with("spikes=10")); }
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
}
