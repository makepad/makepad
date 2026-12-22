//! Hardware ARM Mali-T860 MP4 (Midgard v5) backend for `makepad-hal` on MakepadOS.
//!
//! Drives the physical Mali-T860 MP4 GPU on the Rigol DHO924S (Rockchip RK3399) directly via
//! `makepad_os_mali::MaliDevice` (`VERTEX -> TILER -> FRAGMENT` Midgard job chains, 4-level LPAE
//! MMU, linear MFBD writeback to triple-buffered VOPL scanout) and `makepad_os_mali_midgard`
//! (`MKPMAL1` compiled Midgard VLIW draw shaders).
//!
//! Zero software rasterizer: every pass and draw call executes on Mali-T860 hardware (or
//! `makepad_os_mali::mock::MockMaliHw` in host unit tests).

use dho900_input::{
    frontpanel::KEY_POWER,
    ft5422::{
        ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y,
        BTN_TOUCH, MAX_POINTS, SYN_REPORT,
    },
};
use makepad_hal::buffers::{self, CmdView, PipelineBlob, Wire};
use makepad_hal::direct::{match_mode_rate, normalize_modes, parse_mode_string, DisplayCommand, LinuxDisplayOutput, LinuxDisplayScreen, LinuxDisplaySnapshot, VirtualDisplay};
use makepad_hal::exec::{self, Gpu, LentState, PipeStatus, SubmittedFrame};
use makepad_hal::lease::Lease;
use makepad_hal::ledger::Kind;
use makepad_hal::session::{BufferObj, Session, TextureObj, World};
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, EventQueue, FastMap, Hal, Pixels, SessionNotify, WindowRead};
use makepad_os_core::abi::{
    KernelPalTable, PixelFormat, VirtioInputEvent, DMA_FLAG_BELOW_4G, DMA_FLAG_CACHE_WC, EV_ABS,
    CORE_PREF_PREFER_BIG, EV_KEY, EV_SYN, SCHED_CLASS_INTERACTIVE, VA_MMIO_BASE,
};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::jit_hud::{render_pill, HudController, HudFrame, HudLiveMetrics, HudMode,
    HudPhase, HudRect, JitHudInput};
use makepad_os_mali::desc::{
    swizzle, AttributeBuffer, AttributeMeta, BlendMode, ColorTargetFormat, DrawMode, IndexType,
    FilterMode, MaliFormat, MfbdColorTarget, RasterState, Sampler, Texture2d, Viewport, WrapMode, UBO_ALIGN,
};
use makepad_os_mali::draw::{MaliDrawCall, MaliStageCode, PassTargets};
use makepad_os_mali::jm::MaliDevice;
use makepad_os_mali::mmu::{MapFlags, PagePool, PAGE_SIZE};
use makepad_os_mali::{GpuAlloc, GpuBuf, MaliError, GPU_BASE};
use makepad_os_mali_midgard::binary::{block, BankCopy, MaliDrawBinary, MKPMAL_MAX_TEXTURES};
use makepad_os_mali_midgard::{AluOp, Bundle, BundleTag, MirOp, MirPrecision, MirProg, Swizzle,
    TexOp, VaryInterp, decode_stream, pack_program};
use rk3399_display::board::Timing;
use rk3399_display::multi_head::{mode_from_timing, HdmiModeSummary, HdmiReport, HdmiSink, LCD_NAME};
use rk3399_display::vop::{Framebuffer, FlipOutcome, Vop, VopError, VopSwapchain, VOPL_BASE};
use std::collections::VecDeque;
use std::ops::Range as PoolRange;
use std::sync::{Arc, Mutex, Condvar, OnceLock, Weak, mpsc};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use crate::wm_scanout::DesktopScanout;
use makepad_hal::completion::{Completion, CompletionReply};

#[path = "hal_mali_desktop.rs"]
mod desktop;
use desktop::{DesktopHead, DesktopRequest, DesktopTargets, Head};
pub use desktop::{RemoteInput, WM_REMOTE_INPUT};
#[cfg(not(test))]
pub use desktop::inject_remote_input;

/// The live desktop head's frames, for the screen encoder (`mali_video_bridge`).
pub static WM_SCANOUT: DesktopScanout = DesktopScanout::new();

/// Required alignment for HAL uniform stream slices (every 256-byte aligned slice is also 16-byte aligned).
const UNIFORM_ALIGN: u32 = 16;

/// Nominal period for the first frame and recovery when the panel clock stops.
const DISPLAY_PERIOD_NS: u64 = Timing::PANEL_1024X600.frame_ns();

/// How often the GPU worker looks for the frame-start latch while a flip waits for it: nothing
/// signals the latch, and a flip seen late delays its `Presented` and the next frame.
const LATCH_POLL: Duration = Duration::from_millis(1);

/// Identifiers retained for the standalone DSO diagnostic client.
pub const F16_PROBE_APP_KEY: u64 = 0x0860_0016;
pub const F16_SCAN_BASES: [u8; 5] = [0x86, 0xc6, 0xc7, 0xe6, 0xe7];

/// CPU preparation and the serial GPU worker rotate through three packet arenas.
const FRAME_SLOTS: usize = 3;

/// Initial size of the reusable GPU uniform arena for per-frame `cbuf0` banks.
const CBUF_ARENA_INIT: usize = 64 * 1024;

// Verify HAL uniform slot ordering matches `MaliDrawBinary::block`.
const _: () = assert!(block::PASS == 0);
const _: () = assert!(block::DRAW_CALL == 1 + uniform_slot::DRAW_CALL as u16);
const _: () = assert!(block::DRAW_LIST == 1 + uniform_slot::DRAW_LIST as u16);
const _: () = assert!(block::DYN == 1 + uniform_slot::DYN as u16);
const _: () = assert!(block::SCOPE == 1 + uniform_slot::SCOPE as u16);

#[derive(Clone, Copy)]
pub struct TelemetryHooks {
    pub on_touch_active: fn(bool),
    pub on_ui_turn_begin: fn(u64, u32, u64),
    pub on_ui_turn_end: fn(u64, u32, u64),
    pub on_gpu_frame: fn(u64, u64, u64, u64, &JitHudInput, Option<fn() -> u32>),
    pub snapshot_hud_metrics: fn(u64) -> HudLiveMetrics,
}

#[derive(Clone, Copy)]
struct PalProbes {
    monotonic_ns: extern "C" fn() -> u64,
    thread_current_cpu: extern "C" fn() -> u32,
    thread_cpu_ns: extern "C" fn() -> u64,
    free_mib: fn() -> u32,
}
impl PalProbes {
    fn stamp(self, hook: fn(u64,u32,u64)) {
        hook((self.monotonic_ns)(), (self.thread_current_cpu)(), (self.thread_cpu_ns)());
    }
}

static LIVE_PAL: OnceLock<&'static KernelPalTable> = OnceLock::new();

// All marks use the PAL monotonic clock, including the GPU worker's PalClock.
static BOOT_T0_NS: OnceLock<u64> = OnceLock::new();
static APP_MAIN_ENTER_NS: AtomicU64 = AtomicU64::new(0);
static MALI_OPEN_BEGIN_NS: AtomicU64 = AtomicU64::new(0);
static MALI_OPEN_END_NS: AtomicU64 = AtomicU64::new(0);
static MALI_DISPLAY_CFG_NS: AtomicU64 = AtomicU64::new(0);
static FIRST_SUBMIT_NS: AtomicU64 = AtomicU64::new(0);
static FIRST_PRESENT_CB_NS: AtomicU64 = AtomicU64::new(0);
pub(super) static SHADER_CACHE: OnceLock<makepad_os_mali_midgard::shader_cache::MidgardShaderCache> = OnceLock::new();
static SHADER_HITS: AtomicU64 = AtomicU64::new(0);
static SHADER_HIT_NS: AtomicU64 = AtomicU64::new(0);
static SHADER_MISSES: AtomicU64 = AtomicU64::new(0);
static SHADER_COMPILE_NS: AtomicU64 = AtomicU64::new(0);

pub fn start_shader_writer() {
    if let Some(cache) = SHADER_CACHE.get() { cache.start_writer(); }
}

pub fn begin_boot_prof(pal: &KernelPalTable) {
    BOOT_T0_NS.get_or_init(|| (pal.monotonic_ns)());
}

fn boot_mark(stamp: &AtomicU64, now: impl FnOnce() -> u64) {
    if stamp.load(Ordering::Relaxed) == 0 && BOOT_T0_NS.get().is_some() {
        let _ = stamp.compare_exchange(0, now(), Ordering::Relaxed, Ordering::Relaxed);
    }
}

pub fn boot_app_enter(pal: &KernelPalTable) {
    boot_mark(&APP_MAIN_ENTER_NS, || (pal.monotonic_ns)());
}

/// True once the boot's Mali device is open (after `begin_boot_prof`).
pub fn boot_mali_open_done() -> bool {
    MALI_OPEN_END_NS.load(Ordering::Relaxed) != 0
}

/// True once the boot's first app frame went to the GPU (after `begin_boot_prof`).
pub fn boot_first_submit_done() -> bool {
    FIRST_SUBMIT_NS.load(Ordering::Relaxed) != 0
}

pub(super) fn profiling_shaders() -> bool {
    BOOT_T0_NS.get().is_some() && FIRST_PRESENT_CB_NS.load(Ordering::Relaxed) == 0
}

pub(super) fn note_boot_shader(hit: bool, start: std::time::Instant) {
    if !profiling_shaders() { return; }
    if hit {
        SHADER_HITS.fetch_add(1, Ordering::Relaxed);
        SHADER_HIT_NS.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    } else {
        SHADER_MISSES.fetch_add(1, Ordering::Relaxed);
        SHADER_COMPILE_NS.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

pub fn boot_prof_summary() -> String {
    let t0 = BOOT_T0_NS.get().copied().unwrap_or(0);
    let elapsed = |stamp: &AtomicU64| match stamp.load(Ordering::Relaxed) {
        0 => "-".to_owned(),
        ns => ns.saturating_sub(t0).to_string(),
    };
    let cache = SHADER_CACHE.get().map(|cache| cache.stats()).unwrap_or_default();
    format!("[boot-prof] hal-mali: app_main_enter_ns={} mali_open_begin_ns={} mali_open_end_ns={} mali_display_cfg_ns={} shader_hits={} shader_misses={} shader_compile_ms={:.2} first_submit_ns={} first_present_cb_ns={} shader_hit_ms={:.2} shader_loaded={} shader_load_ms={:.2}",
        elapsed(&APP_MAIN_ENTER_NS), elapsed(&MALI_OPEN_BEGIN_NS), elapsed(&MALI_OPEN_END_NS), elapsed(&MALI_DISPLAY_CFG_NS),
        SHADER_HITS.load(Ordering::Relaxed), SHADER_MISSES.load(Ordering::Relaxed), SHADER_COMPILE_NS.load(Ordering::Relaxed) as f64 / 1e6,
        elapsed(&FIRST_SUBMIT_NS), elapsed(&FIRST_PRESENT_CB_NS), SHADER_HIT_NS.load(Ordering::Relaxed) as f64 / 1e6,
        cache.loaded, cache.load_time.as_secs_f64() * 1e3)
}

static TELEMETRY: OnceLock<TelemetryHooks> = OnceLock::new();
static DEPTH_WRITE_DROPPED: AtomicBool = AtomicBool::new(false);
static HUD_PROBE: AtomicUsize = AtomicUsize::new(0);
static HUD_MODE: AtomicU32 = AtomicU32::new(HudMode::AutoHide as u32);
static GLOBAL_WORKER_WAKE: Mutex<Option<Weak<WorkerState>>> = Mutex::new(None);

fn pal_free_mib() -> u32 {
    LIVE_PAL.get().map_or(0, |pal| {
        (((pal.free_frames)().saturating_mul(pal.page_size)) >> 20).min(u64::from(u32::MAX)) as u32
    })
}
pub fn set_telemetry_hooks(hooks: TelemetryHooks) { let _ = TELEMETRY.set(hooks); }
pub fn set_jit_hud_probe(probe: fn() -> JitHudInput) {
    HUD_PROBE.store(probe as usize, Ordering::Release);
    wake_jit_hud();
}
pub fn clear_jit_hud_probe() {
    HUD_PROBE.store(0, Ordering::Release);
    wake_jit_hud();
}
pub fn set_hud_mode(mode: HudMode) {
    HUD_MODE.store(mode as u32, Ordering::Release);
    wake_jit_hud();
}
pub fn hud_mode() -> HudMode { HudMode::from_u8(HUD_MODE.load(Ordering::Acquire) as u8) }
pub fn wake_jit_hud() {
    let worker = GLOBAL_WORKER_WAKE.lock().unwrap().as_ref().and_then(Weak::upgrade);
    if let Some(worker) = worker {
        worker.wake_hud();
    }
}

enum HudSource {
    Global,
    Local { probe: Option<Arc<dyn Fn() -> JitHudInput + Send + Sync>>, mode: HudMode },
}
impl Default for HudSource {
    fn default() -> Self { Self::Local { probe: None, mode: HudMode::AutoHide } }
}
impl HudSource {
    fn mode(&self) -> HudMode {
        match self { Self::Global => hud_mode(), Self::Local { mode, .. } => *mode }
    }
    fn has_probe(&self) -> bool {
        match self {
            Self::Global => HUD_PROBE.load(Ordering::Acquire) != 0,
            Self::Local { probe, .. } => probe.is_some(),
        }
    }
    fn sample(&self) -> JitHudInput {
        match self {
            Self::Global => {
                let ptr = HUD_PROBE.load(Ordering::Acquire);
                if ptr == 0 { return JitHudInput::default(); }
                // SAFETY: set_jit_hud_probe publishes only permanent functions with this signature.
                let probe = unsafe { std::mem::transmute::<usize, fn() -> JitHudInput>(ptr) };
                probe()
            }
            Self::Local { probe, .. } => probe.as_ref().map_or_else(JitHudInput::default, |f| f()),
        }
    }
}

#[derive(Clone, Copy)]
struct OverlayFrame {
    slot: usize,
    image: Framebuffer,
    origin: [u32; 2],
}

/// WIN2 has one scanner and one shadow address. A completed image may
/// also be waiting for the shadow, while LOAD needs a distinct destination.
#[derive(Default)]
struct Overlay {
    slots: [Option<FbTarget>; 4],
    scanning: Option<usize>,
    pending: Option<Option<usize>>,
    ready: Option<Option<OverlayFrame>>,
    drawing: Option<usize>,
    app: Option<Id>,
}

impl Overlay {
    fn ready_slot(&self) -> Option<Option<usize>> {
        self.ready.map(|image| image.map(|f| f.slot))
    }

    fn front(&self) -> Option<FbTarget> {
        self.slots[self.ready_slot().or(self.pending).unwrap_or(self.scanning)?]
    }

    fn begin(&mut self, alloc: &mut impl GpuAlloc, width: u32, height: u32) -> Result<FbTarget, MaliError> {
        if let Some(i) = self.drawing {
            return Ok(self.slots[i].unwrap());
        }
        let i = (0..self.slots.len()).find(|&i| self.scanning != Some(i)
            && self.pending != Some(Some(i)) && self.ready_slot() != Some(Some(i)))
            .ok_or(MaliError::InvalidArg("WIN2 slot ownership"))?;
        let stride_bytes = (width * 4).next_multiple_of(16);
        let len = stride_bytes as usize * height as usize;
        if self.slots[i].is_none_or(|f| f.width != width || f.height != height) {
            let buf = alloc.alloc_gpu(len, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
            if u32::try_from(buf.pa).is_err() {
                alloc.free_gpu(buf);
                return Err(MaliError::InvalidArg("WIN2 address above 4 GiB"));
            }
            let fb = FbTarget { buf, width, height, stride_bytes, owned: true, format: ColorTargetFormat::Bgra8888Linear };
            if let Some(old) = self.slots[i].replace(fb) {
                alloc.free_gpu(old.buf);
            }
        }
        self.drawing = Some(i);
        Ok(self.slots[i].unwrap())
    }

    fn complete(&mut self, ok: bool, alloc: &mut impl GpuAlloc, panel: Option<[u32; 4]>, origin: [u32; 2]) {
        let Some(i) = self.drawing.take() else { return };
        if !ok { return; }
        let fb = self.slots[i].unwrap();
        let stride = fb.stride_bytes;
        let [x, y, right, bottom] = panel.unwrap_or([0, 0, fb.width, fb.height]);
        if right <= x || bottom <= y || right > fb.width || bottom > fb.height.min(Timing::PANEL_1024X600.vactive) {
            self.ready = Some(None);
            return;
        }
        let left = x & !1;
        let offset = y * stride + left * 4;
        let height = bottom - y;
        if x != left {
            // WIN2 requires an eight-byte base. Pad the left edge with
            // one transparent pixel after JS0 and before handing it to VOP.
            const COLUMN_BYTES: usize = Timing::PANEL_1024X600.vactive as usize * 4;
            const ZERO: [u8; COLUMN_BYTES] = [0; COLUMN_BYTES];
            alloc.write_rows(&fb.buf, offset as usize, stride as usize, 4, &ZERO[..height as usize * 4]);
        }
        let image = Framebuffer { bus: fb.buf.pa as u32 + offset, width: right - left, height, stride_bytes: stride };
        self.ready = Some(Some(OverlayFrame { slot: i, image, origin: [origin[0] + left, origin[1] + y] }));
    }

    fn latch(&mut self) {
        if let Some(index) = self.pending.take() {
            self.scanning = index;
        }
    }
}

struct HudOverlay {
    source: HudSource,
    controller: HudController,
    rect: Option<HudRect>,
    stage: Vec<u32>,
    white: Vec<u32>,
    pixels: Vec<u8>,
    last_frame: Option<HudFrame>,
    last_jit_input: JitHudInput,
}

impl HudOverlay {
    fn new(fb: FbTarget, source: HudSource) -> Self {
        let rect = HudRect::top_right(fb.width, fb.height);
        let pixels = rect.map_or(0, HudRect::pixel_count);
        Self { controller: HudController::new(source.mode()), source, rect, stage: vec![0; pixels],
            white: vec![0; pixels], pixels: vec![0; pixels*4], last_frame: None, last_jit_input: JitHudInput::default() }
    }

    fn is_enabled(&self) -> bool {
        self.rect.is_some() && (self.source.mode() == HudMode::AlwaysLive || self.source.has_probe()
            || self.last_frame.is_some() || self.controller.phase() != HudPhase::Hidden)
    }

    fn idle_poll_ms(&self) -> Option<u64> {
        self.rect?;
        if self.last_jit_input.ui_waiting { return Some(50); }
        self.controller.idle_poll_ms(self.source.has_probe())
    }

    fn update(&mut self, alloc: &mut impl GpuAlloc, plane: &mut Overlay, now: u64, telemetry: Option<TelemetryHooks>) {
        let Some(r) = self.rect else { return };
        self.controller.set_mode(self.source.mode());
        self.last_jit_input = self.source.sample();
        let metrics = telemetry.map_or_else(HudLiveMetrics::default, |t| (t.snapshot_hud_metrics)(now));
        let frame = self.controller.tick(now, &self.last_jit_input, &metrics);
        // An explicit host panel owns WIN2 until WindowOverlay is removed.
        if plane.app.is_some() {
            self.last_frame = None;
            return;
        }
        if frame.opacity_q8 == 0 {
            if self.last_frame.take().is_some() { plane.ready = Some(None); }
            return;
        }
        if self.last_frame.is_some_and(|last| last.visual_eq(&frame)) { return; }
        let fb = match plane.begin(alloc, r.w, r.h) {
            Ok(fb) => fb,
            Err(err) => {
                eprintln!("[hal-mali] HUD plane allocation: {err:?}");
                return;
            }
        };
        // The shared pill painter outputs opaque RGB. Black yields the
        // premultiplied channels, white minus black the uncovered fraction.
        self.stage.fill(0);
        self.white.fill(u32::MAX);
        render_pill(&mut self.stage, None, r, PixelFormat::Bgrx8888, &frame);
        render_pill(&mut self.white, None, r, PixelFormat::Bgrx8888, &frame);
        for ((bytes, &black), &white) in self.pixels.chunks_exact_mut(4).zip(&self.stage).zip(&self.white) {
            let [b,g,red,_] = black.to_le_bytes();
            let a = 255 - (white as u8).saturating_sub(b);
            bytes.copy_from_slice(&[b,g,red,a.max(b).max(g).max(red)]);
        }
        alloc.write_rows(&fb.buf, 0, fb.stride_bytes as usize, r.w as usize * 4, &self.pixels);
        plane.complete(true, alloc, None, [r.x, r.y]);
        self.last_frame = Some(frame);
    }
}

struct MaliCounters {
    frames: AtomicU64,
    draws: AtomicU64,
    errors: AtomicU64,
    total_gpu_ns: AtomicU64,
    last_gpu_ns: AtomicU64,
}

impl MaliCounters {
    const fn new() -> Self {
        Self {
            frames: AtomicU64::new(0),
            draws: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            total_gpu_ns: AtomicU64::new(0),
            last_gpu_ns: AtomicU64::new(0),
        }
    }

    fn record_completion(&self, event: &WorkerEvent) {
        if let WorkerEvent::FrameDone { gpu_ns, ok: true, .. } = event {
            self.total_gpu_ns.fetch_add(*gpu_ns, Ordering::Relaxed);
            self.last_gpu_ns.store(*gpu_ns, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> MaliStats {
        MaliStats {
            frames: self.frames.load(Ordering::Relaxed),
            draws: self.draws.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            total_gpu_ns: self.total_gpu_ns.load(Ordering::Relaxed),
            last_gpu_ns: self.last_gpu_ns.load(Ordering::Relaxed),
        }
    }
}

static COUNTERS: MaliCounters = MaliCounters::new();

#[test]
fn hal_mali_stats_accumulates_gpu_ns_without_perf_trace() {
    let counters = MaliCounters::new();
    for (gpu_ns, ok) in [(7, true), (11, true), (13, true), (19, false)] {
        counters.record_completion(&WorkerEvent::FrameDone {
            pkt: FramePacketBuf::default(), gpu_ns, ok, done_ns: 100,
        });
    }
    let stats = counters.snapshot();
    assert_eq!(stats.total_gpu_ns, 31);
    assert_eq!(stats.last_gpu_ns, 13);
}

/// Atomic boot-splash -> application display handoff state shared between `MaliBackend`
/// and `GpuWorker`.
///
/// While `boot_session != 0`:
/// - Opening a new app session (`app_sid != boot_session && app_sid != HOST`) allocates resources
///   and runs GPU jobs normally without stealing `display_owner` or input routing.
/// - When `app_sid` finishes its first window frame (`FrameEnd`), `GpuWorker` invokes
///   `app_first_frame_cb(now_ns)` while the boot splash still scans out, flips `app_sid`'s
///   rendered framebuffer directly onto `VopSwapchain`, atomically swaps `display_owner = app_sid`
///   and clears `boot_session = 0`.
/// - Any in-flight or late window frame from `boot_sid` arriving after handoff is retired silently
///   without touching `VopSwapchain` or overwriting `app_sid`'s backbuffer.
///
/// After the handoff, another top-level session (a devhub lease's visible app) that opens a
/// window is the foreground `candidate`: its frames render, and the first one that flips takes
/// `display_owner` and input. The owner it covers is `covered`: its frames retire without
/// presenting, while it keeps its display beats so its own work runs on. When the foreground
/// session closes, the covered owner takes the display back. A second foreground session covers
/// the same owner; only that owner comes back.
pub struct BootHandoff {
    boot_session: AtomicU32,
    display_owner: AtomicU32,
    retired_boot_session: AtomicU32,
    candidate: AtomicU32,
    covered: AtomicU32,
    app_pre_first_frame_cb: AtomicUsize,
    app_first_frame_cb: AtomicUsize,
}

impl Default for BootHandoff {
    fn default() -> Self {
        Self::new()
    }
}

impl BootHandoff {
    pub const fn new() -> Self {
        Self {
            boot_session: AtomicU32::new(0),
            display_owner: AtomicU32::new(0),
            retired_boot_session: AtomicU32::new(0),
            candidate: AtomicU32::new(0),
            covered: AtomicU32::new(0),
            app_pre_first_frame_cb: AtomicUsize::new(0),
            app_first_frame_cb: AtomicUsize::new(0),
        }
    }

    pub fn set_boot_splash_session(&self, sid: u32) {
        self.candidate.store(0, Ordering::Release);
        self.covered.store(0, Ordering::Release);
        if sid != 0 {
            self.retired_boot_session.store(0, Ordering::Release);
            self.display_owner.store(sid, Ordering::Release);
            self.boot_session.store(sid, Ordering::Release);
        } else {
            self.boot_session.store(0, Ordering::Release);
            self.display_owner.store(0, Ordering::Release);
            self.retired_boot_session.store(0, Ordering::Release);
        }
    }

    pub fn set_app_pre_first_frame_callback(&self, cb: fn()) {
        self.app_pre_first_frame_cb.store(cb as usize, Ordering::Release);
    }

    pub fn clear_app_pre_first_frame_callback(&self) {
        self.app_pre_first_frame_cb.store(0, Ordering::Release);
    }

    pub fn set_app_first_frame_callback(&self, cb: fn(u64)) {
        self.app_first_frame_cb.store(cb as usize, Ordering::Release);
    }

    pub fn clear_app_first_frame_callback(&self) {
        self.app_first_frame_cb.store(0, Ordering::Release);
    }

    #[inline]
    pub fn boot_session(&self) -> u32 {
        self.boot_session.load(Ordering::Acquire)
    }

    #[inline]
    pub fn display_owner(&self) -> u32 {
        self.display_owner.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_retired_boot(&self, sid: u32) -> bool {
        if sid == 0 {
            return false;
        }
        let retired = self.retired_boot_session.load(Ordering::Acquire);
        if retired != 0 && retired == sid {
            return true;
        }
        let owner = self.display_owner.load(Ordering::Acquire);
        let boot = self.boot_session.load(Ordering::Acquire);
        boot == 0 && owner != 0 && owner != sid && self.candidate.load(Ordering::Acquire) != sid
    }

    /// The owner a foreground session covers (0 = none).
    #[inline]
    pub fn covered(&self) -> u32 {
        self.covered.load(Ordering::Acquire)
    }

    /// `sid` opened a top-level window after the boot handoff: its first frame that flips takes
    /// the display. Returns whether it became the candidate.
    fn offer_foreground(&self, sid: u32) -> bool {
        let owner = self.display_owner.load(Ordering::Acquire);
        if sid == 0 || self.boot_session.load(Ordering::Acquire) != 0 || owner == 0 || owner == sid {
            return false;
        }
        self.candidate.store(sid, Ordering::Release);
        true
    }

    /// The candidate's frame flipped: it owns the display from now. Returns the owner it took
    /// the display from.
    fn claim_foreground(&self, sid: u32) -> Option<u32> {
        self.candidate.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire).ok()?;
        let previous = self.display_owner.swap(sid, Ordering::AcqRel);
        if previous != 0 && previous != sid {
            // The first foreground keeps the owner every later one covers too.
            let _ = self.covered.compare_exchange(0, previous, Ordering::AcqRel, Ordering::Acquire);
        }
        Some(previous)
    }

    /// Atomically transfers display ownership from `boot_sid` to `app_sid` and invokes the
    /// registered callback (if any) with `now_ns`. Returns `true` iff this call won the handoff.
    fn complete_handoff(&self, boot_sid: u32, app_sid: u32, now_ns: u64) -> bool {
        if self
            .boot_session
            .compare_exchange(boot_sid, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.retired_boot_session.store(boot_sid, Ordering::Release);
        self.display_owner.store(app_sid, Ordering::Release);
        self.fire_first_frame(now_ns);
        true
    }

    fn fire_pre_first_frame(&self) {
        let cb = self.app_pre_first_frame_cb.swap(0, Ordering::AcqRel);
        if cb != 0 {
            // SAFETY: `app_pre_first_frame_cb` only stores `fn()` pointers from `set_app_pre_first_frame_callback`.
            let f: fn() = unsafe { core::mem::transmute(cb) };
            f();
        }
    }

    fn fire_first_frame(&self, now_ns: u64) {
        // Zero is reserved for a missing milestone, including at the clock epoch.
        let now_ns = now_ns.max(1);
        let cb = self.app_first_frame_cb.swap(0, Ordering::AcqRel);
        if cb != 0 {
            // SAFETY: `app_first_frame_cb` only ever stores valid `fn(u64)` pointers set by
            // `set_app_first_frame_callback`.
            let f: fn(u64) = unsafe { core::mem::transmute(cb) };
            boot_mark(&FIRST_PRESENT_CB_NS, || now_ns);
            f(now_ns);
        }
    }

    /// Returns the covered owner when `sid` was the foreground and hands it the display back.
    fn on_session_closed(&self, sid: u32) -> Option<u32> {
        if sid == 0 {
            return None;
        }
        let _ = self.boot_session.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
        let _ = self.retired_boot_session.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
        let _ = self.candidate.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
        // A covered owner that ends leaves the display to whoever draws next.
        let _ = self.covered.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
        if self.display_owner.load(Ordering::Acquire) != sid {
            return None;
        }
        let back = self.covered.swap(0, Ordering::AcqRel);
        if self.display_owner.compare_exchange(sid, back, Ordering::AcqRel, Ordering::Acquire).is_err() {
            // Another foreground took the display meanwhile: it covers the same owner.
            let _ = self.covered.compare_exchange(0, back, Ordering::AcqRel, Ordering::Acquire);
            return None;
        }
        (back != 0).then_some(back)
    }
}

#[derive(Clone)]
enum HandoffRef {
    Global,
    Local(Arc<BootHandoff>),
}

impl HandoffRef {
    #[inline]
    fn get(&self) -> &BootHandoff {
        match self {
            Self::Global => &GLOBAL_HANDOFF,
            Self::Local(h) => h,
        }
    }
}

static GLOBAL_HANDOFF: BootHandoff = BootHandoff::new();

/// Register `sid` as the active bare-metal boot splash session (`0` clears boot handoff mode).
pub fn set_boot_splash_session(sid: u32) {
    GLOBAL_HANDOFF.set_boot_splash_session(sid);
}

/// Register a one-shot lock-free callback invoked right before the app's first window flip, while
/// the boot splash framebuffer still scans out.
pub fn on_app_pre_first_frame_callback(cb: fn()) {
    GLOBAL_HANDOFF.set_app_pre_first_frame_callback(cb);
}

/// Clear the registered pre-first-frame callback.
pub fn clear_app_pre_first_frame_callback() {
    GLOBAL_HANDOFF.clear_app_pre_first_frame_callback();
}

/// Register a lock-free callback invoked with the monotonic timestamp (`ns`) when the first
/// application session completes its first window frame and atomically takes display ownership
/// from the boot splash session.
pub fn on_app_first_frame_callback(cb: fn(u64)) {
    GLOBAL_HANDOFF.set_app_first_frame_callback(cb);
}

/// Clear the registered first-frame handoff callback.
pub fn clear_app_first_frame_callback() {
    GLOBAL_HANDOFF.clear_app_first_frame_callback();
}

/// Inspect the current global boot splash session id (`0` if inactive or already handed off).
pub fn boot_splash_session() -> u32 {
    GLOBAL_HANDOFF.boot_session()
}

/// Inspect the current global VOP display owner session id (`0` if unmanaged).
pub fn display_owner_session() -> u32 {
    GLOBAL_HANDOFF.display_owner()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MaliStats {
    pub frames: u64,
    pub draws: u64,
    pub errors: u64,
    /// Sum of successful frame render intervals on the GPU worker, measured before presentation.
    pub total_gpu_ns: u64,
    /// Render interval of the last successful frame.
    pub last_gpu_ns: u64,
}

pub fn stats() -> MaliStats {
    COUNTERS.snapshot()
}

#[inline]
fn dma_barrier() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: architectural data synchronization barrier ensuring Normal-NC DMA writes/reads complete.
    unsafe {
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
    #[cfg(not(target_arch = "aarch64"))]
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Volatile MMIO window over MakepadOS's kernel-mapped SoC/PCIe device space (`VA_MMIO_BASE + pa`).
#[derive(Clone, Copy)]
pub struct PalMmio {
    base_va: u64,
}

impl PalMmio {
    pub const fn from_pa(pa: u64) -> Self {
        Self { base_va: VA_MMIO_BASE + pa }
    }

    #[allow(dead_code)]
    pub const fn from_va(base_va: u64) -> Self {
        Self { base_va }
    }
}

impl Mmio for PalMmio {
    fn r8(&self, off: u32) -> u8 {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *const u8).read_volatile() }
    }
    fn r16(&self, off: u32) -> u16 {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *const u16).read_volatile() }
    }
    fn r32(&self, off: u32) -> u32 {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *const u32).read_volatile() }
    }
    fn w8(&self, off: u32, v: u8) {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *mut u8).write_volatile(v) }
    }
    fn w16(&self, off: u32, v: u16) {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *mut u16).write_volatile(v) }
    }
    fn w32(&self, off: u32, v: u32) {
        // SAFETY: `base_va + off` is inside the kernel's Device-nGnRnE MMIO mapping.
        unsafe { ((self.base_va + u64::from(off)) as *mut u32).write_volatile(v) }
    }
}

/// Monotonic clock adapter backed by `KernelPalTable`.
#[derive(Clone, Copy)]
pub struct PalClock {
    pal: &'static KernelPalTable,
}

impl PalClock {
    pub const fn new(pal: &'static KernelPalTable) -> Self {
        Self { pal }
    }
}

/// A word nobody wakes: a bounded sleep is a `futex_wait` on it with a timeout.
static NEVER_WOKEN: AtomicU32 = AtomicU32::new(0);

/// Below this much time left a wait spins: a sleep would cost about what it saves.
const SPIN_WAIT_NS: u64 = 15_000;

/// Waits `ns`: sleeps in `futex_wait` while at least `SPIN_WAIT_NS` is left, spins for the
/// rest. Never yields: a yield is no sleep, and burns the CPU a lower class could use.
fn wait_with_futex(ns: u64, now_ns: impl Fn() -> u64, futex_wait: impl Fn(*const u32, u32, i64) -> i32) {
    if ns == 0 {
        return;
    }
    let start = now_ns();
    loop {
        let elapsed = now_ns().wrapping_sub(start);
        if elapsed >= ns {
            break;
        }
        let rem = ns - elapsed;
        if rem >= SPIN_WAIT_NS {
            // -EINVAL: the kernel refused the sleep; spin and look at the clock again.
            if futex_wait(NEVER_WOKEN.as_ptr(), 0, rem.min(i64::MAX as u64) as i64) == -22 {
                core::hint::spin_loop();
            }
        } else {
            core::hint::spin_loop();
        }
    }
}

impl Clock for PalClock {
    fn now_ns(&self) -> u64 {
        (self.pal.monotonic_ns)()
    }

    fn wait(&self, ns: u64) {
        wait_with_futex(ns, || (self.pal.monotonic_ns)(), |word, expected, timeout_ns| (self.pal.futex_wait)(word, expected, timeout_ns));
    }
}

/// VOP and page tables use contiguous DMA. GPU-only buffers have a
/// contiguous GPU VA backed by independently allocated 4 KiB pages.
#[derive(Clone)]
pub struct PalGpuAlloc {
    pal: &'static KernelPalTable,
    pages: Arc<Mutex<PagePool>>,
}

impl PalGpuAlloc {
    pub fn new(pal: &'static KernelPalTable) -> Self {
        Self { pal, pages: Arc::new(Mutex::new(PagePool::default())) }
    }

    fn dma(&self, bytes: usize, flags: u32) -> Option<GpuBuf> {
        let mut va = 0u64;
        let mut pa = 0u64;
        let rc = (self.pal.dma_alloc)(bytes, DMA_FLAG_CACHE_WC | flags, &mut va, &mut pa);
        if rc != 0 || va == 0 {
            return None;
        }
        if pa == 0 || pa & (PAGE_SIZE as u64 - 1) != 0 || pa.saturating_add(bytes as u64) > 1 << 40 {
            let _ = (self.pal.dma_free)(va);
            return None;
        }
        Some(GpuBuf { va, pa, len: bytes })
    }

    fn release_runs(&self, runs: &[GpuBuf]) {
        for run in runs {
            let _ = (self.pal.dma_free)(run.va);
        }
    }
}

impl GpuAlloc for PalGpuAlloc {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        let bytes = size.max(PAGE_SIZE).checked_next_multiple_of(align.max(PAGE_SIZE))?;
        let buf = self.dma(bytes, DMA_FLAG_BELOW_4G)?;
        dma_barrier();
        Some(buf)
    }

    fn alloc_pages(&mut self, size: usize) -> Option<GpuBuf> {
        let bytes = size.max(PAGE_SIZE).checked_next_multiple_of(PAGE_SIZE)?;
        let mut left = bytes;
        let mut runs = Vec::new();
        // One L3 table per run when available. Fragmented memory falls
        // back all the way to single pages, with no power-of-two tail waste.
        let mut largest = PAGE_SIZE * 512;
        while left > 0 {
            let n = largest.min(1usize << left.ilog2());
            if runs.try_reserve(1).is_err() {
                self.release_runs(&runs);
                return None;
            }
            if let Some(run) = self.dma(n, 0) {
                runs.push(run);
                left -= n;
            } else if n > PAGE_SIZE {
                largest = n / 2;
            } else {
                self.release_runs(&runs);
                return None;
            }
        }
        dma_barrier();
        let runs = Arc::new(runs);
        let buf = self.pages.lock().unwrap().insert(runs.clone(), bytes);
        if buf.is_none() {
            self.release_runs(&runs);
        }
        buf
    }

    fn page_runs(&self, buf: &GpuBuf) -> Option<Arc<Vec<GpuBuf>>> {
        if buf.pa == 0 { self.pages.lock().unwrap().runs(buf) } else { None }
    }

    fn free_gpu(&mut self, buf: GpuBuf) {
        if buf.pa == 0 {
            let runs = self.pages.lock().unwrap().remove(buf);
            if let Some(runs) = runs {
                self.release_runs(&runs);
            } else {
                eprintln!("[hal-mali] GPU allocation still borrowed or already released");
            }
        } else if buf.va != 0 {
            let _ = (self.pal.dma_free)(buf.va);
        }
    }

    fn read_pte(&self, buf: &GpuBuf, offset: usize) -> u64 {
        assert!(buf.pa != 0 && offset & 7 == 0 && offset.checked_add(8).is_some_and(|end| end <= buf.len));
        // SAFETY: CPU-owned, aligned entry in a live Normal-NC table.
        unsafe { ((buf.va + offset as u64) as *const u64).read_volatile() }
    }

    fn write_pte(&mut self, buf: &GpuBuf, offset: usize, value: u64) {
        assert!(buf.pa != 0 && offset & 7 == 0 && offset.checked_add(8).is_some_and(|end| end <= buf.len));
        // SAFETY: single aligned store to a CPU-owned, live Normal-NC table.
        unsafe { ((buf.va + offset as u64) as *mut u64).write_volatile(value) }
    }

    fn publish_ptes(&self) { dma_barrier() }

    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]) {
        self.read_rows(buf, offset, dst.len(), dst.len(), dst);
    }

    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]) {
        self.write_rows(buf, offset, src.len(), src.len(), src);
    }

    fn read_rows(&self, buf: &GpuBuf, off: usize, stride: usize, width: usize, dst: &mut [u8]) {
        dma_barrier();
        buf.for_each_span(self, off, stride, width, dst.len(), |va, start, n| {
            // SAFETY: transfer splits each checked row at live DMA boundaries.
            unsafe { core::ptr::copy_nonoverlapping(va as *const u8, dst[start..].as_mut_ptr(), n) };
        });
    }

    fn write_rows(&mut self, buf: &GpuBuf, off: usize, stride: usize, width: usize, src: &[u8]) {
        buf.for_each_span(self, off, stride, width, src.len(), |va, start, n| {
            // SAFETY: transfer splits each checked row at live DMA boundaries.
            unsafe { core::ptr::copy_nonoverlapping(src[start..].as_ptr(), va as *mut u8, n) };
        });
        dma_barrier();
    }
}

/// Input events one backend turn takes at most: a full kernel input ring twice over, so input
/// never queues up behind frames, while a source that never runs dry cannot starve the UI loop.
const INPUT_DRAIN_MAX: usize = 512;

/// Non-blocking input event poller seam (live `pal.input_poll_events` or no-op in host tests).
pub trait InputPoller: Send {
    fn poll_events(&mut self, out: &mut [VirtioInputEvent]) -> usize;
}

pub struct PalInput {
    pal: &'static KernelPalTable,
}

impl PalInput {
    pub const fn new(pal: &'static KernelPalTable) -> Self {
        Self { pal }
    }
}

impl InputPoller for PalInput {
    fn poll_events(&mut self, out: &mut [VirtioInputEvent]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let n = (self.pal.input_poll_events)(out.as_mut_ptr(), out.len(), 0);
        if n > 0 { n as usize } else { 0 }
    }
}

#[allow(dead_code)]
pub struct NoInput;

impl InputPoller for NoInput {
    fn poll_events(&mut self, _out: &mut [VirtioInputEvent]) -> usize {
        0
    }
}

/// Scanout framebuffer descriptor owned or borrowed by `MaliBackend`.
#[derive(Clone, Copy, Debug)]
pub struct FbTarget {
    pub buf: GpuBuf,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub format: ColorTargetFormat,
    /// True if allocated from `GpuAlloc` (freed on drop); false for the kernel's `pal.fb`.
    pub owned: bool,
}

impl FbTarget {
    fn as_texture(self) -> Texture2d {
        let swizzle = match self.format {
            ColorTargetFormat::Rgba8888Linear => swizzle::RGBA,
            ColorTargetFormat::Bgra8888Linear => swizzle::BGRA,
            ColorTargetFormat::Xrgb8888Linear => swizzle::BGR1,
        };
        Texture2d::new_linear(self.width as u16, self.height as u16, MaliFormat::Rgba8Unorm,
            swizzle, self.buf.gpu_va(), self.stride_bytes)
    }
}

// MKPMAL1 exports BGRA in the final move, including register-allocated
// swizzles and half-register widening. Specialize that move once at pipeline
// creation. Branch destinations, bundle tags and the original program stay fixed.
fn rgba_writeout(first: BundleTag, bgra: &[u8]) -> Result<Vec<u8>, String> {
    let mut rgba = bgra.to_vec();
    let bundles = decode_stream(first, bgra)?;
    for (i, &(off, tag, ref bundle)) in bundles.iter().enumerate() {
        if !tag.is_writeout() { continue; }
        let Bundle::Alu(mut alu) = bundle.clone() else {
            return Err("invalid fragment writeout".into());
        };
        let next = bundles.get(i + 1).map_or(BundleTag::EndOfShader, |b| b.1);
        let dst = &mut rgba[off..off + tag.byte_len()];
        if alu.encode(next).as_slice() != dst {
            return Err("unrecognized fragment writeout encoding".into());
        }
        let Some(mov) = alu.vmul.as_mut().filter(|v| v.op == AluOp::Fmov && v.dst == 0) else {
            return Err("unsupported fragment writeout".into());
        };
        let sw = mov.swizzle2;
        mov.swizzle2 = Swizzle::lanes(sw.lane(2), sw.lane(1), sw.lane(0), sw.lane(3));
        dst.copy_from_slice(&alu.encode(next));
    }
    Ok(rgba)
}

fn fragment_stage(mut stage: MaliStageCode, rgba_offset: usize, format: ColorTargetFormat) -> MaliStageCode {
    if format == ColorTargetFormat::Rgba8888Linear {
        stage.code_va += rgba_offset as u64;
    }
    stage
}

struct ReloadShaders {
    buf: GpuBuf,
    vs: MaliStageCode,
    fs: MaliStageCode,
    rgba_offset: usize,
}

impl ReloadShaders {
    fn create(alloc: &mut impl GpuAlloc, transfers: &mut Transfers) -> Result<Self, String> {
        let mut vs = MirProg::default();
        for (attr_index, lanes) in [(0, 4), (1, 2)] {
            let values = std::array::from_fn(|i| (i < lanes).then(|| vs.vreg()));
            vs.push(MirOp::LoadAttrVec4 { dsts: values, attr_index });
            vs.push(MirOp::StoreVaryVec4 { srcs: values, vary_index: attr_index, prec: MirPrecision::F32 });
        }
        let mut fs = MirProg::default();
        let (u, v) = (fs.vreg(), fs.vreg());
        fs.push(MirOp::LoadVaryVec4 {
            dsts: [Some(u), Some(v), None, None], vary_index: 1,
            interp: VaryInterp::ScreenLinear, prec: MirPrecision::F32,
        });
        let rgba = std::array::from_fn(|_| Some(fs.vreg()));
        fs.push(MirOp::TexSample {
            op: TexOp::Sample2dImplicit, vertex_stage: false, texture_idx: 0, sampler_idx: 0,
            coord_x: u, coord_y: v, extra: None, dsts: rgba,
        });
        fs.push(MirOp::FragWriteOut { rgba });
        let vs = pack_program(&vs)?;
        let fs = pack_program(&fs)?;
        let rgba = rgba_writeout(fs.first_tag, &fs.code_bytes)?;
        let fs_offset = vs.code_bytes.len();
        let rgba_offset = fs.code_bytes.len();
        let code = [vs.code_bytes.as_slice(), fs.code_bytes.as_slice(), rgba.as_slice()].concat();
        let buf = alloc.alloc_pages(code.len().max(PAGE_SIZE)).ok_or("tile reload shader allocation failed")?;
        alloc.write_buf(&buf, 0, &code);
        transfers.maps.push((buf, MapFlags::SHADER_RX));
        let stage = |s: makepad_os_mali_midgard::PackedStage, offset: usize| MaliStageCode {
            code_va: buf.gpu_va() + offset as u64,
            first_tag: s.first_tag as u8,
            work_reg_count: s.work_reg_count,
            uniform_reg_count: s.uniform_reg_count,
            uses_discard: s.uses_discard,
            reads_fragcoord: s.reads_fragcoord,
        };
        Ok(Self { buf, vs: stage(vs, 0), fs: stage(fs, fs_offset), rgba_offset })
    }

    // The full-screen quad runs before user geometry. Nearest sampling at
    // pixel centres keeps every read within the tile being initialized.
    fn append(&self, out: &mut FramePacketBuf, fb: FbTarget) -> usize {
        let offset = out.cbuf_shadow.len().next_multiple_of(64);
        out.cbuf_shadow.resize(offset, 0);
        for (u, v) in [(0.0, 0.0), (0.0, 1.0), (1.0, 0.0), (1.0, 1.0)] {
            for value in [u * fb.width as f32, v * fb.height as f32, 0.0, 1.0, u, v, 0.0, 0.0] {
                out.cbuf_shadow.extend_from_slice(&value.to_le_bytes());
            }
        }
        let vb = AttributeBuffer::linear(0, 32, 4 * 32);
        let attr_meta = append(&mut out.attr_meta, &[
            AttributeMeta::new(0, MaliFormat::Rgba32F, swizzle::RGBA, 0),
            AttributeMeta::new(0, MaliFormat::Rg32F, swizzle::RG01, 16),
        ]);
        let vary_meta = append(&mut out.vary_meta, &[AttributeMeta::new(1, MaliFormat::Rg32F, swizzle::RG01, 0)]);
        let sampler = Sampler::new(FilterMode::Nearest, WrapMode::ClampToEdge, WrapMode::ClampToEdge);
        let texture = out.textures.len();
        out.draws.push(PreparedDraw {
            vs_stage: self.vs, fs_stage: fragment_stage(self.fs, self.rgba_offset, fb.format),
            vertex_count: 4, instance_count: 1, draw_start: 0, index_buf: None,
            attrs: [vb; 2], attr_len: 1, attr_meta, vary_meta, varying_stride: 8,
            bank: 0, staged_attr: Some((0, offset)), raster: RasterState::default(),
            draw_mode: DrawMode::TriangleStrip,
            textures: append(&mut out.textures, &[fb.as_texture()]),
            samplers: append(&mut out.samplers, &[sampler]), ubos: 0..0, blend: BlendMode::Opaque,
            viewport: Viewport::fullscreen(fb.width as u16, fb.height as u16),
        });
        texture
    }
}

struct MaliTex {
    w: u32,
    h: u32,
    format: u32,
    mali_format: MaliFormat,
    swizzle: u16,
    bpp: u32,
    stride: u32,
    buf: GpuBuf,
}

/// Only completed child textures are visible through the parent's lent
/// alias. Pending packets own their back buffers until the JS0 fence.
struct ChildSurface {
    window: Id,
    tex: Id,
    spare: Vec<MaliTex>,
    latest: Option<FbTarget>,
}

struct MaliBuf {
    size: u64,
    buf: Option<GpuBuf>,
    cpu: Option<Vec<u8>>,
}

struct MaliPipe {
    bin: MaliDrawBinary,
    copies: Vec<BankCopy>,
    base_attr_meta: Vec<AttributeMeta>,
    inst_attr_start: usize,
    vs_buf: GpuBuf,
    fs_buf: GpuBuf,
    vs_stage: MaliStageCode,
    fs_stage: MaliStageCode,
    vary_meta: Vec<AttributeMeta>,
    varying_stride: u32,
    blend_flags: u32,
    render_state: Option<RenderStateDesc>,
    vertex_textures: u64,
    samplers: Vec<Sampler>,
}

impl MaliPipe {
    fn vertex_textures(first: BundleTag, code: &[u8], texture_count: usize) -> Result<u64, String> {
        const _: () = assert!(MKPMAL_MAX_TEXTURES <= u64::BITS as usize);
        let mut mask = 0u64;
        for (_, _, bundle) in decode_stream(first, code)? {
            let Bundle::Tex(tex) = bundle else { continue };
            if matches!(tex.op, TexOp::Dfdx | TexOp::Dfdy) { continue; }
            if usize::from(tex.texture_idx) >= texture_count {
                return Err("unbound vertex texture".into());
            }
            mask |= 1 << tex.texture_idx;
        }
        Ok(mask)
    }

    fn raster(&self, d: &Draw, depth: bool, format: ColorTargetFormat) -> Option<(DrawMode, RasterState)> {
        let mut raster = RasterState::default();
        let mut mode = DrawMode::Triangles;
        if let Some(state) = self.render_state {
            mode = match state.topology {
                0 => DrawMode::Points,
                1 => DrawMode::Lines,
                2 => DrawMode::LineStrip,
                3 => DrawMode::Triangles,
                4 => DrawMode::TriangleStrip,
                _ => return None,
            };
            // The viewport transform negates y between clip and window coordinates.
            raster.front_ccw = state.front_face == 1;
            raster.cull_front = state.cull == 1;
            raster.cull_back = state.cull == 2;
            if depth && state.state_flags & render_state_flags::DEPTH_TEST != 0 {
                raster.depth_compare = state.depth_compare;
                raster.depth_bias = [state.depth_bias as f32, f32::from_bits(state.depth_bias_slope_bits),
                    f32::from_bits(state.depth_bias_clamp_bits)];
            }
            raster.sample_mask = state.sample_mask as u16;
            let mask = state.color_write_mask[0];
            raster.color_mask = if format == ColorTargetFormat::Rgba8888Linear {
                mask
            } else {
                (mask & 0xa) | ((mask & 1) << 2) | ((mask & 4) >> 2)
            };
        } else {
            let cull = Draw::cull_mode(d.flags)?;
            raster.cull_front = cull == CullMode::Front;
            raster.cull_back = cull == CullMode::Back;
            // Depth is held only in the tile buffer, cleared at pass start, and is never written.
            // A requested write is dropped, so the draw is compared against the clear value.
            if depth {
                raster.depth_compare = if d.flags & Draw::DEPTH_GREATER != 0 { 4 } else { 3 };
            }
        }
        Some((mode, raster))
    }

    fn pack_uniforms(&self, bank: &mut [u8], blocks: &[&[u8]; block::COUNT], sizes: &[[f32; 2]]) -> Option<()> {
        bank.fill(0);
        for copy in &self.copies {
            let len = copy.bytes as usize;
            let source = blocks.get(usize::from(copy.block))?.get(copy.src as usize..)?.get(..len)?;
            bank.get_mut(copy.dst as usize..)?.get_mut(..len)?.copy_from_slice(source);
        }
        for (texture, size) in self.bin.textures.iter().zip(sizes) {
            if let Some(offset) = texture.size_offset {
                let dst = bank.get_mut(offset as usize..)?.get_mut(..8)?;
                dst[..4].copy_from_slice(&size[0].to_le_bytes());
                dst[4..].copy_from_slice(&size[1].to_le_bytes());
            }
        }
        Some(())
    }
}

type Span = PoolRange<usize>;

struct PreparedDraw {
    vs_stage: MaliStageCode,
    fs_stage: MaliStageCode,
    vertex_count: u32,
    instance_count: u32,
    draw_start: u32,
    index_buf: Option<(u64, IndexType, u32)>,
    attrs: [AttributeBuffer; 2],
    attr_len: usize,
    attr_meta: Span,
    vary_meta: Span,
    varying_stride: u32,
    bank: usize,
    staged_attr: Option<(usize, usize)>,
    raster: RasterState,
    draw_mode: DrawMode,
    textures: Span,
    samplers: Span,
    ubos: Span,
    blend: BlendMode,
    viewport: Viewport,
}

struct PreparedPass {
    fb: FbTarget,
    load_source: Option<FbTarget>,
    reload: Option<usize>,
    extra_colors: Span,
    clear_depth: f32,
    clear_stencil: u8,
    vertex_reads_previous: bool,
    window: bool,
    clear: Option<[f32; 4]>,
    draws: Span,
}

impl PreparedPass {
    fn writes(&self, extra: &[MfbdColorTarget], gpu_va: u64) -> bool {
        (!self.window && self.fb.buf.gpu_va() == gpu_va)
            || extra[self.extra_colors.clone()].iter().any(|rt| rt.framebuffer == gpu_va)
    }
}

struct UploadOp {
    buf: GpuBuf,
    dst: usize,
    stride: usize,
    row_bytes: usize,
    src: Span,
}

#[derive(Default)]
struct Transfers {
    upload_bytes: Vec<u8>,
    upload_ops: Vec<UploadOp>,
    maps: Vec<(GpuBuf, MapFlags)>,
    retire_bufs: Vec<GpuBuf>,
}

impl Transfers {
    fn upload(&mut self, buf: GpuBuf, dst: usize, stride: usize, row_bytes: usize, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let src = append(&mut self.upload_bytes, data);
        self.upload_ops.push(UploadOp { buf, dst, stride, row_bytes, src });
    }
    fn write_uploads(&mut self, alloc: &mut impl GpuAlloc) {
        for op in self.upload_ops.drain(..) {
            let data = &self.upload_bytes[op.src];
            alloc.write_rows(&op.buf, op.dst, op.stride, op.row_bytes, data);
        }
        self.upload_bytes.clear();
    }
}

fn append<T: Copy>(vec: &mut Vec<T>, slice: &[T]) -> Span {
    let start = vec.len();
    vec.extend_from_slice(slice);
    start..vec.len()
}

#[derive(Default)]
struct FramePacketBuf {
    slot: u8,
    head: Head,
    /// The desktop's render size, for a desktop frame's window passes.
    desktop_size: [u32; 2],
    sid: u32,
    incarnation: u64,
    lifetime: Weak<u64>,
    target: Id,
    kind: u32,
    frame: u64,
    window_drawn: bool,
    panel: Option<[u32; 4]>,
    child: Option<(Id, MaliTex)>,
    hdmi: Option<rk3399_display::multi_head::HdmiFrame>,
    passes: Vec<PreparedPass>,
    extra_colors: Vec<MfbdColorTarget>,
    draws: Vec<PreparedDraw>,
    attr_meta: Vec<AttributeMeta>,
    vary_meta: Vec<AttributeMeta>,
    textures: Vec<Texture2d>,
    samplers: Vec<Sampler>,
    ubos: Vec<(u64, usize)>,
    cbuf_shadow: Vec<u8>,
    tex_sizes: Vec<[f32; 2]>,
    transfers: Transfers,
}

impl FramePacketBuf {
    fn clear(&mut self) {
        self.window_drawn = false;
        self.hdmi = None;
        self.passes.clear();
        self.extra_colors.clear();
        self.draws.clear();
        self.attr_meta.clear();
        self.vary_meta.clear();
        self.textures.clear();
        self.samplers.clear();
        self.ubos.clear();
        self.cbuf_shadow.clear();
        self.tex_sizes.clear();
        self.transfers.maps.clear();
        self.transfers.upload_bytes.clear();
        self.transfers.upload_ops.clear();
        self.transfers.retire_bufs.clear();
        self.head = Head::Panel;
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingPresent {
    sid: u32,
    incarnation: u64,
    target: Id,
    frame: u64,
    gpu_ns: u64,
    present_ns: u64,
}

pub struct PresentResult {
    pub latched_prev: bool,
    pub latched_ns: u64,
    pub outcome: FlipOutcome,
}

pub trait DisplayPresenter<C: Clock>: Send {
    fn draw_idx(&self) -> usize;
    fn scanning_idx(&self) -> usize;
    fn last_presented_idx(&self) -> usize;
    fn poll_latched(&mut self, clock: &C) -> Option<u64>;
    fn clear_draw_ready(&mut self);
    fn overlay(&mut self, image: Option<&Framebuffer>, origin: [u32; 2], with_base: bool) -> Result<(), VopError>;
    fn present_frame(&mut self, clock: &C, timeout_ns: u64) -> Result<PresentResult, VopError>;
    fn try_flush_deferred(&mut self, clock: &C) -> Result<Option<FlipOutcome>, VopError>;
}

/// Both hardware and register-level host tests use the same frame-start latch protocol.
pub struct VopPresenter<M: Mmio> {
    vop: Vop<M>,
    swap: VopSwapchain,
}
pub type LiveVopPresenter = VopPresenter<PalMmio>;

impl<M: Mmio> VopPresenter<M> {
    pub fn new(mmio: M, buses: [u32; 3]) -> Result<Self, VopError> {
        #[cfg(test)]
        let vop = Vop::synchronous(mmio);
        #[cfg(not(test))]
        let vop = Vop::new(mmio);
        Ok(Self { vop, swap: VopSwapchain::new(buses)? })
    }
}
impl<M: Mmio + Send, C: Clock> DisplayPresenter<C> for VopPresenter<M> {
    fn draw_idx(&self) -> usize {
        self.swap.draw_idx()
    }
    fn scanning_idx(&self) -> usize {
        self.swap.scanning_idx()
    }
    fn last_presented_idx(&self) -> usize {
        self.swap.last_presented_idx()
    }
    fn poll_latched(&mut self, clock: &C) -> Option<u64> {
        self.swap.poll_latched(&self.vop).then(|| clock.now_ns())
    }
    fn clear_draw_ready(&mut self) {
        self.swap.clear_draw_ready();
    }
    fn overlay(&mut self, image: Option<&Framebuffer>, origin: [u32; 2], with_base: bool) -> Result<(), VopError> {
        if with_base {
            self.vop.set_overlay(image, origin)
        } else {
            self.swap.arm_overlay(&self.vop, image, origin)
        }
    }
    fn present_frame(&mut self, clock: &C, timeout_ns: u64) -> Result<PresentResult, VopError> {
        let had_pending = self.swap.pending_idx().is_some();
        let outcome = self.swap.present_frame(&self.vop, clock, timeout_ns)?;
        Ok(PresentResult {
            latched_prev: had_pending && matches!(outcome, FlipOutcome::Flipped { .. }),
            latched_ns: clock.now_ns(),
            outcome,
        })
    }
    fn try_flush_deferred(&mut self, clock: &C) -> Result<Option<FlipOutcome>, VopError> {
        self.swap.try_flush_deferred(&self.vop, clock)
    }
}

/// A queued read holds the DMA descriptor until its FIFO position. Destruction is
/// queued on the same worker, so storage cannot be recycled during the row copy.
#[derive(Clone, Copy)]
struct ReadImage {
    buf: GpuBuf,
    stride: usize,
    bpp: usize,
    format: u32,
    opaque: bool,
}

impl MaliTex {
    fn color_target(&self) -> Option<FbTarget> {
        let format = match self.format {
            format::RGBA8 => ColorTargetFormat::Rgba8888Linear,
            format::BGRA8 => ColorTargetFormat::Bgra8888Linear,
            _ => return None,
        };
        Some(FbTarget { buf: self.buf, width: self.w, height: self.h,
            stride_bytes: self.stride, format, owned: false })
    }

    fn read_image(&self) -> ReadImage {
        ReadImage {
            buf: self.buf,
            stride: self.stride as usize,
            bpp: self.bpp as usize,
            format: self.format,
            opaque: false,
        }
    }
}

impl ReadImage {
    fn copy(&self, alloc: &impl GpuAlloc, rect: [u32; 4]) -> Option<(u32, Vec<u8>)> {
        let [x, y, w, h] = rect.map(|v| v as usize);
        let width = w.checked_mul(self.bpp)?;
        let start = y.checked_mul(self.stride)?.checked_add(x.checked_mul(self.bpp)?)?;
        let last = (h.checked_sub(1)?).checked_mul(self.stride)?.checked_add(start)?;
        if width == 0 || last.checked_add(width)? > self.buf.len {
            return None;
        }
        let mut bytes = vec![0; width.checked_mul(h)?];
        alloc.read_rows(&self.buf, start, self.stride, width, &mut bytes);
        if self.format == format::BGRA8 {
            for px in bytes.chunks_exact_mut(4) {
                px.swap(0, 2);
                if self.opaque {
                    px[3] = 255;
                }
            }
        }
        let status = if matches!(self.format, format::RGBA8 | format::BGRA8) { readback::OK } else { readback::NATIVE };
        Some((status, bytes))
    }
}

type WindowKey = (u32, u64, Id);
enum ReadSource {
    Window(WindowKey),
    Texture(ReadImage),
}
enum ReadReply {
    Session { sid: u32, incarnation: u64, req: u32 },
    Host(mpsc::SyncSender<Option<Pixels>>),
}

enum Work {
    HideOverlay(Id),
    Frame(FramePacketBuf),
    Transfers(Transfers),
    Read { source: ReadSource, rect: [u32; 4], reply: ReadReply },
    /// Answered once every frame queued before it on its head has finished.
    Completion(CompletionReply),
    /// The desktop closed after its queued frames: release its render targets.
    DesktopClosed,
}

enum WorkerEvent {
    FrameDone { pkt: FramePacketBuf, gpu_ns: u64, done_ns: u64, ok: bool },
    Presented(PendingPresent),
    DisplayHandoff { app_sid: u32, incarnation: u64 },
    ReadbackDone { sid: u32, incarnation: u64, req: u32, status: u32, rect: [u32; 4], pixels: Option<Vec<u8>> },
}

#[derive(Default)]
struct HeadQueue {
    ready: VecDeque<Work>,
    waiting: VecDeque<Work>,
}

impl HeadQueue {
    fn pop(&mut self) -> Option<Work> {
        let job = self.ready.pop_front()?;
        if let Some(next) = self.waiting.pop_front() {
            self.ready.push_back(next);
        }
        Some(job)
    }
}

/// One FIFO per head. The panel's work always runs first: a desktop frame never delays the
/// panel app. The heads share no images (a session draws with its own; the reload shaders are
/// mapped for both), so only the order within a head matters.
#[derive(Default)]
struct Queue {
    heads: [HeadQueue; 2],
    hud_wake_seq: u64,
    reported_full: bool,
    shutdown: bool,
}

impl Queue {
    fn push(&mut self, head: Head, job: Work) -> bool {
        let queue = &mut self.heads[head.index()];
        if queue.ready.len() < FRAME_SLOTS {
            queue.ready.push_back(job);
            false
        } else {
            // Keep the command in order until the worker makes room. This also
            // progresses host-only reads when the application stops pumping.
            queue.waiting.push_back(job);
            !std::mem::replace(&mut self.reported_full, true)
        }
    }

    fn pop(&mut self) -> Option<Work> {
        self.heads.iter_mut().find_map(HeadQueue::pop)
    }

    fn is_empty(&self) -> bool {
        self.heads.iter().all(|q| q.ready.is_empty())
    }
}

#[derive(Default)]
struct WorkerState {
    #[cfg(test)]
    hud_ticks: AtomicU64,
    work: Mutex<Queue>,
    cv: Condvar,
    gpu_wedged: AtomicBool,
    completed: Mutex<VecDeque<WorkerEvent>>,
    completed_cv: Condvar,
}

impl WorkerState {
    fn wake_hud(&self) -> u64 {
        // Serialize the sequence change with the worker's final check before wait.
        let mut queue = self.work.lock().unwrap();
        queue.hud_wake_seq = queue.hud_wake_seq.wrapping_add(1);
        self.cv.notify_one();
        queue.hud_wake_seq
    }

    fn enqueue(&self, head: Head, job: Work) {
        let report_full = self.work.lock().unwrap().push(head, job);
        self.cv.notify_one();
        if report_full {
            eprintln!("[hal-mali] GPU queue full, retaining queued work in order");
        }
    }

    fn complete(&self, event: WorkerEvent) {
        self.completed.lock().unwrap().push_back(event);
        self.completed_cv.notify_one();
    }
}

struct GpuWorker<M: Mmio, A: GpuAlloc, C: Clock, P: DisplayPresenter<C>> {
    dev: MaliDevice<M, A>,
    clock: C,
    presenter: P,
    fb: [FbTarget; 3],
    hud: HudOverlay,
    telemetry: Option<TelemetryHooks>,
    free_mib_probe: Option<fn() -> u32>,
    has_app_frame: bool,
    arenas: [Option<GpuBuf>; FRAME_SLOTS],
    overlay: Overlay,
    pending_present: Option<PendingPresent>,
    deferred_present: Option<(PendingPresent, Weak<u64>)>,
    shared: Arc<WorkerState>,
    handoff: HandoffRef,
    retained_window: Option<WindowKey>,
    sessions: Option<SessionNotify>,
    desktop: DesktopTargets,
    scanout: &'static DesktopScanout,
}

impl<M: Mmio, A: GpuAlloc, C: Clock, P: DisplayPresenter<C>> GpuWorker<M, A, C, P> {
    fn arm_overlay(&mut self, with_base: bool) {
        if self.pending_present.is_some() || self.overlay.pending.is_some() { return; }
        let Some(frame) = self.overlay.ready else { return };
        let image = frame.as_ref().map(|f| &f.image);
        let origin = frame.map_or([0, 0], |f| f.origin);
        match self.presenter.overlay(image, origin, with_base) {
            Ok(()) => {
                self.overlay.pending = self.overlay.ready_slot();
                self.overlay.ready = None;
            }
            Err(err) => eprintln!("[hal-mali] WIN2: {err:?}"),
        }
    }

    fn presented(&mut self, ns: u64) {
        self.overlay.latch();
        let Some(mut p) = self.pending_present.take() else { return };
        p.present_ns = ns;
        self.shared.complete(WorkerEvent::Presented(p));
        if let Some(wake) = &self.sessions {
            wake(p.sid, true);
        }
    }

    fn reap_and_promote_if_latched(&mut self) {
        if self.pending_present.is_some() || self.overlay.pending.is_some() {
            if let Some(ns) = self.presenter.poll_latched(&self.clock) {
                self.presented(ns);
                if self.deferred_present.as_ref().is_some_and(|(_, life)| life.strong_count() == 0) {
                    self.deferred_present = None;
                    self.presenter.clear_draw_ready();
                }
                self.arm_overlay(self.deferred_present.is_some());
                if self.deferred_present.is_some()
                    && matches!(self.presenter.try_flush_deferred(&self.clock), Ok(Some(FlipOutcome::Flipped { .. })))
                {
                    let (promoted, _) = self.deferred_present.take().unwrap();
                    self.pending_present = Some(promoted);
                    self.retained_window = Some((promoted.sid, promoted.incarnation, promoted.target));
                    self.maybe_complete_boot_handoff(promoted.sid, promoted.incarnation);
                }
            }
        }
    }

    fn apply_transfers(&mut self, transfers: &mut Transfers, flush_now: bool) -> Result<(), MaliError> {
        let dev = &mut self.dev;
        for (buf, flags) in &transfers.maps {
            dev.map_buf(buf, *flags)?;
        }
        transfers.write_uploads(&mut dev.alloc);
        if flush_now {
            dev.flush_mappings(&self.clock)?;
        }
        Ok(())
    }

    fn render(&mut self, pkt: &mut FramePacketBuf, mut wrote_window: bool) -> Result<(), MaliError> {
        self.apply_transfers(&mut pkt.transfers, false)?;
        let dev = &mut self.dev;
        let transfers = &mut pkt.transfers;
        let arena = &mut self.arenas[pkt.slot as usize];
        if !pkt.cbuf_shadow.is_empty() && arena.is_none_or(|a| a.len < pkt.cbuf_shadow.len()) {
            let bytes = pkt.cbuf_shadow.len().next_power_of_two().max(CBUF_ARENA_INIT);
            let buf = dev.alloc.alloc_pages(bytes).ok_or(MaliError::OutOfMemory)?;
            if let Err(e) = dev.map_buf(&buf, MapFlags::GPU_CACHED_RO) {
                dev.alloc.free_gpu(buf);
                return Err(e);
            }
            if let Some(old) = arena.replace(buf) {
                transfers.retire_bufs.push(old);
            }
        }
        dev.flush_mappings(&self.clock)?;
        let mut base = 0;
        if let Some(buf) = arena {
            base = buf.gpu_va();
            dev.alloc.write_buf(buf, 0, &pkt.cbuf_shadow);
        }
        for (address, _) in &mut pkt.ubos {
            *address += base;
        }
        for draw in &mut pkt.draws {
            if let Some((index, off)) = draw.staged_attr {
                draw.attrs[index].elements = base + off as u64;
            }
        }
        let (window_fb, retained) = match pkt.head {
            Head::Panel => (Some(self.fb[self.presenter.draw_idx()]), self.retained_window),
            Head::Desktop => (self.desktop.drawing(), self.desktop.retained.filter(|_| self.desktop.front().is_some())),
        };
        for pass in &pkt.passes {
            // Only the most recent fragment job can still be in flight.
            // Fragment reads are already ordered by JS0 submission.
            if pass.vertex_reads_previous {
                dev.finish_frame(&self.clock)?;
            }
            let fb = if !pass.window {
                pass.fb
            } else if pkt.kind & target::OVERLAY == 0 {
                window_fb.ok_or(MaliError::InvalidArg("desktop frame without a render target"))?
            } else {
                self.overlay.begin(&mut dev.alloc, pass.fb.width, pass.fb.height)?
            };
            let mut draws = pass.draws.clone();
            let mut clear = pass.clear;
            if pass.window && !wrote_window && pkt.kind & target::OVERLAY == 0 && clear.is_none()
                && (pass.reload.is_none() || retained != Some((pkt.sid, pkt.incarnation, pkt.target)))
            {
                // Scanout slots are shared across domains. A first LOAD without
                // this window's image skips only the leading reload quad. Clear
                // DONT_CARE too, since the recycled draw slot can belong to anyone.
                if pass.reload.is_some() {
                    draws.start += 1;
                }
                clear = Some([0.; 4]);
            } else if let Some(index) = pass.reload {
                let source = if let Some(window) = window_fb.filter(|_| pkt.hdmi.as_ref().is_some_and(|frame| u64::from(frame.fb.bus) == fb.buf.pa)) {
                    window
                } else if !pass.window {
                    pass.load_source.unwrap_or(fb)
                } else if wrote_window {
                    fb
                } else if pkt.kind & target::OVERLAY != 0 {
                    if self.overlay.app == Some(pkt.target) {
                        self.overlay.front().unwrap_or(fb)
                    } else {
                        // Never carry the HUD or an old panel into a new host overlay.
                        dev.enqueue_clear(&self.clock, fb.width, fb.height,
                            PassTargets::single(MfbdColorTarget::new_linear(fb.buf.pa, fb.stride_bytes, fb.format, Some([0.;4]))))?;
                        fb
                    }
                } else if pkt.head == Head::Desktop {
                    self.desktop.front().unwrap_or(fb)
                } else {
                    self.fb[self.presenter.last_presented_idx()]
                };
                pkt.textures[index] = source.as_texture();
            }
            wrote_window |= pass.window;
            let calls = pkt.draws[draws].iter().map(|p| (MaliDrawCall {
                vertex_shader: p.vs_stage,
                fragment_shader: p.fs_stage,
                draw_mode: p.draw_mode,
                vertex_count: p.vertex_count,
                instance_count: p.instance_count,
                draw_start: p.draw_start,
                index_buf: p.index_buf,
                attributes: &p.attrs[..p.attr_len],
                attribute_meta: &pkt.attr_meta[p.attr_meta.clone()],
                varying_meta: &pkt.vary_meta[p.vary_meta.clone()],
                varying_stride: p.varying_stride,
                push_uniforms_va: base + p.bank as u64,
                ubos: &pkt.ubos[p.ubos.clone()],
                textures: &pkt.textures[p.textures.clone()],
                samplers: &pkt.samplers[p.samplers.clone()],
                blend: p.blend,
                viewport: Some(p.viewport),
            }, p.raster));
            if !self.has_app_frame
                && pkt.head == Head::Panel
                && pkt.window_drawn
                && pkt.kind & target::OVERLAY == 0
                && pkt.sid != makepad_hal::session::HOST
                && pkt.sid != self.handoff.get().boot_session()
            {
                boot_mark(&FIRST_SUBMIT_NS, || self.clock.now_ns());
            }
            let targets = PassTargets {
                color: MfbdColorTarget::new_linear(fb.buf.gpu_va(), fb.stride_bytes, fb.format, clear),
                extra_colors: &pkt.extra_colors[pass.extra_colors.clone()],
                clear_depth: pass.clear_depth,
                clear_stencil: pass.clear_stencil,
            };
            dev.enqueue_pass_iter(&self.clock, fb.width, fb.height, targets, calls)?;
        }
        Ok(())
    }

    fn retire(&mut self, transfers: &mut Transfers) {
        if self.shared.gpu_wedged.load(Ordering::Acquire) || transfers.retire_bufs.is_empty() {
            return;
        }
        for buf in transfers.retire_bufs.drain(..) {
            self.dev.alloc.free_gpu(buf);
        }
        if let Err(err) = self.dev.reclaim(&self.clock) {
            COUNTERS.errors.fetch_add(1, Ordering::Relaxed);
            eprintln!("[hal-mali] DMA retirement: {err:?}");
            if matches!(err, MaliError::GpuHung(_)) {
                self.shared.gpu_wedged.store(true, Ordering::Release);
            }
        }
    }

    /// Closing a session or handing off the splash cancels presentation.
    /// Its FIFO position still orders shared maps, uploads and retirements.
    fn cancel(&mut self, mut pkt: FramePacketBuf) {
        #[cfg(not(test))]
        if let Some(frame) = pkt.hdmi.take() {
            crate::dho900_bridge::hdmi_finish(frame, false);
        }
        let mut ok = true;
        if !self.shared.gpu_wedged.load(Ordering::Acquire) {
            if let Err(err) = self.apply_transfers(&mut pkt.transfers, true) {
                ok = false;
                COUNTERS.errors.fetch_add(1, Ordering::Relaxed);
                eprintln!("[hal-mali] cancelled frame {} transfers: {err:?}", pkt.frame);
                if matches!(err, MaliError::GpuHung(_)) {
                    self.shared.gpu_wedged.store(true, Ordering::Release);
                }
            }
            self.retire(&mut pkt.transfers);
        }
        let sid = pkt.sid;
        let done_ns = self.clock.now_ns();
        self.shared.complete(WorkerEvent::FrameDone { pkt, gpu_ns: 0, done_ns, ok });
        if let Some(wake) = &self.sessions {
            wake(sid, false);
        }
    }

    fn process(&mut self, mut pkt: FramePacketBuf) {
        self.reap_and_promote_if_latched();
        if pkt.head == Head::Desktop {
            self.process_desktop(pkt);
            return;
        }
        let window = pkt.window_drawn && pkt.kind & target::OVERLAY == 0;
        let retired_boot = window && self.handoff.get().is_retired_boot(pkt.sid);
        if retired_boot || pkt.lifetime.strong_count() == 0 {
            self.cancel(pkt);
            return;
        }
        // A dropped flip still holds the most recent image of this window.
        // LOAD must sample it before reusing the draw buffer.
        let reuse_draw = window && self.deferred_present.as_ref().is_some_and(|(p, _)| {
            (p.sid, p.incarnation, p.target) == (pkt.sid, pkt.incarnation, pkt.target)
        });
        if window {
            self.deferred_present = None;
            self.presenter.clear_draw_ready();
        }
        let start = self.clock.now_ns();
        let mut ok = false;
        if !self.shared.gpu_wedged.load(Ordering::Acquire) {
            let result = self.render(&mut pkt, reuse_draw);
            // Even a later encoding failure leaves the preceding JS0 in flight.
            match self.dev.finish_frame(&self.clock).and(result) {
                Ok(()) => ok = true,
                Err(err) => {
                    COUNTERS.errors.fetch_add(1, Ordering::Relaxed);
                    eprintln!("[hal-mali] frame {}: {err:?}", pkt.frame);
                    if matches!(err, MaliError::GpuHung(_)) {
                        self.shared.gpu_wedged.store(true, Ordering::Release);
                    }
                }
            }
            self.retire(&mut pkt.transfers);
        }
        ok &= pkt.lifetime.strong_count() != 0;
        // The kernel can rotate or reconfigure VOPB only after JS0 has retired.
        // On a hung GPU keep the DMA ticket pinned.
        #[cfg(not(test))]
        if !self.shared.gpu_wedged.load(Ordering::Acquire) {
            if let Some(frame) = pkt.hdmi.take() {
                crate::dho900_bridge::hdmi_finish(frame, ok);
            }
        }
        let gpu_ns = self.clock.now_ns().saturating_sub(start);
        if pkt.window_drawn && pkt.kind & target::OVERLAY != 0 {
            self.overlay.complete(ok, &mut self.dev.alloc, pkt.panel, [0, 0]);
            if ok {
                self.overlay.app = Some(pkt.target);
                self.arm_overlay(false);
            }
        }
        if window && ok {
            let boot_sid = self.handoff.get().boot_session();
            let is_boot_frame = boot_sid != 0 && pkt.sid == boot_sid;
            if !is_boot_frame && self.hud.is_enabled() {
                self.hud.update(&mut self.dev.alloc, &mut self.overlay, self.clock.now_ns(), self.telemetry);
            }
            let p = PendingPresent {
                sid: pkt.sid,
                incarnation: pkt.incarnation,
                target: pkt.target,
                frame: pkt.frame,
                gpu_ns,
                present_ns: 0,
            };
            // Paint the final 100% splash state before arming the flip, while the boot splash
            // still scans out; first-frame health completes only once the flip commits below.
            if !is_boot_frame && pkt.sid != makepad_hal::session::HOST {
                self.handoff.get().fire_pre_first_frame();
            }
            let present_start = self.clock.now_ns();
            let mut flipped = false;
            let had_pending = self.pending_present.is_some() || self.overlay.pending.is_some();
            self.arm_overlay(true);
            match self.presenter.present_frame(&self.clock, 0) {
                Ok(PresentResult { outcome: FlipOutcome::Flipped { .. }, latched_prev, latched_ns }) => {
                    if latched_prev && had_pending {
                        self.presented(latched_ns);
                    }
                    self.pending_present = Some(p);
                    self.retained_window = Some((p.sid, p.incarnation, p.target));
                    flipped = true;
                }
                Ok(_) => {
                    self.deferred_present = Some((p, pkt.lifetime.clone()));
                }
                Err(e) => {
                    ok = false;
                    eprintln!("[hal-mali] frame {} flip: {e:?}", pkt.frame);
                }
            }
            let done_ns = self.clock.now_ns();
            if ok {
                if flipped {
                    self.maybe_complete_boot_handoff(pkt.sid, pkt.incarnation);
                }
                if !is_boot_frame {
                    self.has_app_frame = true;
                    if let Some(t) = self.telemetry {
                        (t.on_gpu_frame)(pkt.frame, done_ns, gpu_ns, done_ns.saturating_sub(present_start),
                            &self.hud.last_jit_input, self.free_mib_probe);
                    }
                }
            }
        } else {
            self.reap_and_promote_if_latched();
        }
        let sid = pkt.sid;
        let window_drawn = pkt.window_drawn;
        let done_ns = self.clock.now_ns();
        self.shared.complete(WorkerEvent::FrameDone { pkt, gpu_ns, done_ns, ok });
        if let Some(wake) = &self.sessions {
            wake(sid, window_drawn);
        }
    }

    /// A desktop frame: drawn into a desktop buffer, published to the encoder and copied onto
    /// HDMI-A-1. Nothing here touches the panel's scanout, HUD, boot handoff or telemetry.
    fn process_desktop(&mut self, mut pkt: FramePacketBuf) {
        self.reap_desktop();
        if pkt.lifetime.strong_count() == 0 {
            self.cancel(pkt);
            return;
        }
        let window = pkt.window_drawn;
        let start = self.clock.now_ns();
        let mut ok = false;
        if !self.shared.gpu_wedged.load(Ordering::Acquire) {
            let target = if window { self.desktop.begin(&mut self.dev, pkt.desktop_size, self.scanout).map(drop) } else { Ok(()) };
            let result = target.and_then(|()| self.render(&mut pkt, false));
            match self.dev.finish_frame(&self.clock).and(result) {
                Ok(()) => ok = true,
                Err(err) => {
                    COUNTERS.errors.fetch_add(1, Ordering::Relaxed);
                    eprintln!("[hal-mali] desktop frame {}: {err:?}", pkt.frame);
                    if matches!(err, MaliError::GpuHung(_)) {
                        self.shared.gpu_wedged.store(true, Ordering::Release);
                    }
                }
            }
            self.retire(&mut pkt.transfers);
        }
        ok &= pkt.lifetime.strong_count() != 0;
        #[cfg(not(test))]
        if !self.shared.gpu_wedged.load(Ordering::Acquire) {
            if let Some(frame) = pkt.hdmi.take() {
                crate::dho900_bridge::hdmi_finish(frame, ok);
            }
        }
        let done_ns = self.clock.now_ns();
        let gpu_ns = done_ns.saturating_sub(start);
        if window {
            self.desktop.finish(ok, pkt.frame, done_ns, self.scanout);
            if ok {
                self.desktop.retained = Some((pkt.sid, pkt.incarnation, pkt.target));
                self.shared.complete(WorkerEvent::Presented(PendingPresent {
                    sid: pkt.sid, incarnation: pkt.incarnation, target: pkt.target, frame: pkt.frame, gpu_ns, present_ns: done_ns,
                }));
            }
        }
        let sid = pkt.sid;
        self.shared.complete(WorkerEvent::FrameDone { pkt, gpu_ns, done_ns, ok });
        if let Some(wake) = &self.sessions {
            wake(sid, window);
        }
    }

    /// Frees desktop buffers of an old size once the encoder no longer reads them.
    fn reap_desktop(&mut self) {
        if self.shared.gpu_wedged.load(Ordering::Acquire) || !self.desktop.reap(&mut self.dev.alloc, self.scanout) {
            return;
        }
        if let Err(err) = self.dev.reclaim(&self.clock) {
            COUNTERS.errors.fetch_add(1, Ordering::Relaxed);
            eprintln!("[hal-mali] desktop retirement: {err:?}");
            if matches!(err, MaliError::GpuHung(_)) {
                self.shared.gpu_wedged.store(true, Ordering::Release);
            }
        }
    }

    /// Display ownership moves to the app once its first frame is committed to VOP, and from
    /// the app to a foreground candidate once that one's is.
    fn maybe_complete_boot_handoff(&self, sid: u32, incarnation: u64) {
        let handoff = self.handoff.get();
        let boot_sid = handoff.boot_session();
        if sid == makepad_hal::session::HOST { return; }
        if boot_sid == 0 {
            if handoff.claim_foreground(sid).is_some() {
                self.shared.complete(WorkerEvent::DisplayHandoff { app_sid: sid, incarnation });
            }
            if handoff.app_first_frame_cb.load(Ordering::Acquire) != 0 {
                handoff.fire_first_frame(self.clock.now_ns());
            }
        } else if sid != boot_sid {
            let now_ns = self.clock.now_ns();
            if handoff.complete_handoff(boot_sid, sid, now_ns) {
                self.shared.complete(WorkerEvent::DisplayHandoff { app_sid: sid, incarnation });
                if let Some(wake) = &self.sessions {
                    wake(boot_sid, true);
                }
            }
        }
    }

    fn read(&self, source: ReadSource, rect: [u32; 4], reply: ReadReply) {
        let window = |fb: FbTarget| ReadImage {
            buf: fb.buf,
            stride: fb.stride_bytes as usize,
            bpp: 4,
            format: if fb.format == ColorTargetFormat::Rgba8888Linear { format::RGBA8 } else { format::BGRA8 },
            opaque: fb.format == ColorTargetFormat::Xrgb8888Linear,
        };
        let image = match source {
            ReadSource::Texture(image) => Some(image),
            ReadSource::Window(key) if self.retained_window == Some(key) => Some(window(self.fb[self.presenter.last_presented_idx()])),
            ReadSource::Window(key) if self.desktop.retained == Some(key) => self.desktop.front().map(window),
            ReadSource::Window(_) => None,
        };
        let result = image
            .filter(|_| !self.shared.gpu_wedged.load(Ordering::Acquire))
            .and_then(|image| image.copy(&self.dev.alloc, rect));
        match reply {
            ReadReply::Session { sid, incarnation, req } => {
                let (status, pixels) = result.map_or((readback::FAILED, None), |(s, p)| (s, Some(p)));
                self.shared.complete(WorkerEvent::ReadbackDone { sid, incarnation, req, status, rect, pixels });
                if let Some(wake) = &self.sessions {
                    wake(sid, false);
                }
            }
            ReadReply::Host(tx) => {
                let pixels = result.filter(|(status, _)| *status == readback::OK).map(|(_, rgba)| Pixels {
                    w: rect[2],
                    h: rect[3],
                    rgba,
                });
                let _ = tx.send(pixels);
            }
        }
    }

    fn update_idle_plane(&mut self, _wake_seq: u64) {
        if self.hud.is_enabled() {
            self.hud.update(&mut self.dev.alloc, &mut self.overlay, self.clock.now_ns(), self.telemetry);
            self.arm_overlay(false);
        }
        #[cfg(test)]
        {
            self.shared.hud_ticks.store(_wake_seq, Ordering::Release);
            // Pair test observations with the work predicate and its condvar.
            let _guard = self.shared.work.lock().unwrap();
            self.shared.cv.notify_all();
        }
    }

    fn run(mut self) {
        let shared = self.shared.clone();
        loop {
            self.reap_and_promote_if_latched();
            let mut queue = shared.work.lock().unwrap();
            if let Some(job) = queue.pop() {
                drop(queue);
                match job {
                    Work::Frame(pkt) => self.process(pkt),
                    Work::HideOverlay(id) => {
                        if self.overlay.app == Some(id) {
                            self.overlay.app = None;
                            self.overlay.ready = Some(None);
                            self.hud.last_frame = None;
                            self.arm_overlay(false);
                        }
                    }
                    Work::Read { source, rect, reply } => self.read(source, rect, reply),
                    Work::Transfers(mut transfers) => {
                        if !shared.gpu_wedged.load(Ordering::Acquire) {
                            transfers.write_uploads(&mut self.dev.alloc);
                            self.retire(&mut transfers);
                        }
                    }
                    Work::Completion(reply) => reply.send(Ok(None)),
                    Work::DesktopClosed => {
                        self.desktop.close(self.scanout);
                        self.reap_desktop();
                    }
                }
            } else if queue.shutdown {
                break;
            } else if self.pending_present.is_some() || self.overlay.pending.is_some() || self.desktop.retiring() {
                drop(shared.cv.wait_timeout(queue, LATCH_POLL).unwrap());
                self.reap_desktop();
            } else if self.deferred_present.is_none() && self.has_app_frame &&
                self.handoff.get().boot_session() == 0 && !shared.gpu_wedged.load(Ordering::Acquire) {
                let wake_seq = queue.hud_wake_seq;
                drop(queue);
                self.update_idle_plane(wake_seq);
                let queue = shared.work.lock().unwrap();
                if !queue.is_empty() || queue.shutdown || queue.hud_wake_seq != wake_seq {
                    continue;
                }
                if let Some(ms) = self.hud.idle_poll_ms() {
                    drop(shared.cv.wait_timeout(queue, Duration::from_millis(ms)).unwrap());
                } else {
                    drop(shared.cv.wait(queue).unwrap());
                }
            } else {
                drop(shared.cv.wait(queue).unwrap());
            }
        }
        if !shared.gpu_wedged.load(Ordering::Acquire) {
            for (i, slot) in self.overlay.slots.into_iter().enumerate() {
                if self.overlay.scanning != Some(i) && self.overlay.pending != Some(Some(i)) {
                    if let Some(fb) = slot { self.dev.alloc.free_gpu(fb.buf); }
                }
            }
            for b in self.arenas.into_iter().flatten() {
                self.dev.alloc.free_gpu(b);
            }
            self.desktop.release(&mut self.dev.alloc, self.scanout);
            // VOP is an independent DMA master and may still latch the armed buffer after exit.
            for (i, fb) in self.fb.iter().enumerate() {
                if fb.owned && i != self.presenter.scanning_idx() && i != self.presenter.last_presented_idx() {
                    self.dev.alloc.free_gpu(fb.buf);
                }
            }
            self.dev.shutdown();
        }
    }
}

/// Multi-touch protocol B + single-touch pointer tracker for FT5422 `VirtioInputEvent`s.
#[derive(Clone, Copy, Debug)]
struct MtSlot {
    tracking_id: i32,
    x: f32,
    y: f32,
    changed: bool,
    was_active: bool,
}

impl Default for MtSlot {
    fn default() -> Self {
        Self { tracking_id: -1, x: 0.0, y: 0.0, changed: false, was_active: false }
    }
}

struct InputState {
    cur_slot: usize,
    slots: [MtSlot; MAX_POINTS],
    touch_dirty: bool,
    touch_bytes: Vec<u8>,
    abs_x: f64,
    abs_y: f64,
    btn_touch: bool,
    prev_btn_touch: bool,
    pointer_dirty: bool,
    /// The report being read carries multi-touch (`ABS_MT_*`) events. Its single-touch
    /// emulation (`ABS_X`/`ABS_Y`/`BTN_TOUCH`) repeats the first contact, which already goes out
    /// as a touch, so it is not sent again as a mouse.
    mt_seen: bool,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            cur_slot: 0,
            slots: [MtSlot::default(); MAX_POINTS],
            touch_dirty: false,
            touch_bytes: Vec::with_capacity(MAX_POINTS * TouchPoint::SIZE),
            abs_x: 0.0,
            abs_y: 0.0,
            btn_touch: false,
            prev_btn_touch: false,
            pointer_dirty: false,
            mt_seen: false,
        }
    }
}

/// Real hardware ARM Mali-T860 MP4 `makepad_hal::Backend` + `exec::Gpu`.
/// The panel's connector, named as Linux DRM names a DSI one.
pub const LCD_OUTPUT: &str = "DSI-1";
/// The kernel's HDMI head (VOPB + DW-HDMI).
pub const HDMI_OUTPUT: &str = "HDMI-A-1";
/// Both heads' bus token (`LinuxDisplayOutput::pci`).
pub const DISPLAY_BUS: &str = "soc:rk3399-display";

/// The HDMI head as hal_mali sees it. The kernel drives it; `dho900-hdmi` (`dho900_bridge`)
/// publishes the in-memory display exchange through [`HdmiSink`]. The UI
/// thread reads one generation counter before acquiring the latest report.
pub struct HdmiShared {
    generation: AtomicU64,
    report: Mutex<Option<Arc<HdmiReport>>>,
    /// The newest mode request not yet sent (ticket, mode); a newer one replaces it.
    pending: Mutex<Option<(u32, Option<(u32, u32, Option<u32>)>)>>,
    answers: Mutex<Vec<(u32, Result<(), String>)>>,
    next_ticket: AtomicU32,
    /// `dho900-hdmi` sleeps on this word.
    pub wake: AtomicU32,
}

impl HdmiShared {
    pub const fn new() -> Self {
        Self { generation: AtomicU64::new(0), report: Mutex::new(None), pending: Mutex::new(None), answers: Mutex::new(Vec::new()), next_ticket: AtomicU32::new(0), wake: AtomicU32::new(0) }
    }

    /// Changes whenever `report` does.
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn report(&self) -> Option<Arc<HdmiReport>> {
        self.report.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The latest report has a sink plugged in.
    fn connected(&self) -> bool {
        self.report.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|r| r.connected)
    }

    /// Queues a mode request (`None`: automatic) and wakes `dho900-hdmi`; `take_answers` gives
    /// its answer under the returned ticket. A request not sent yet is answered as replaced.
    fn request_mode(&self, mode: Option<(u32, u32, Option<u32>)>) -> u32 {
        let ticket = self.next_ticket.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let replaced = self.pending.lock().unwrap_or_else(|e| e.into_inner()).replace((ticket, mode));
        if let Some((old, _)) = replaced {
            self.answer(old, Err("replaced by a newer mode request".into()));
        }
        self.wake.fetch_add(1, Ordering::Release);
        if let Some(pal) = LIVE_PAL.get() {
            (pal.futex_wake)(self.wake.as_ptr(), 1);
        }
        ticket
    }

    fn take_answers(&self, out: &mut Vec<(u32, Result<(), String>)>) {
        out.append(&mut self.answers.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

impl Default for HdmiShared {
    fn default() -> Self {
        Self::new()
    }
}

impl HdmiSink for HdmiShared {
    fn next_request(&self) -> Option<(u32, Option<(u32, u32, Option<u32>)>)> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn publish(&self, report: HdmiReport) {
        let mut slot = self.report.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_deref() != Some(&report) {
            *slot = Some(Arc::new(report));
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    fn answer(&self, ticket: u32, result: Result<(), String>) {
        self.answers.lock().unwrap_or_else(|e| e.into_inner()).push((ticket, result));
    }
}

/// The HDMI head's link of this process.
pub static HDMI_LINK: HdmiShared = HdmiShared::new();

/// The kernel's latest report has a sink plugged into HDMI-A-1 (its EDID read).
pub fn hdmi_connected() -> bool {
    HDMI_LINK.connected()
}

/// The panel's one mode as the inventory lists it.
fn lcd_mode() -> (u32, u32, f64) {
    let m = mode_from_timing(&Timing::PANEL_1024X600);
    (m.hactive, m.vactive, m.refresh_hz_f64())
}

fn summary_hz(m: &HdmiModeSummary) -> f64 {
    f64::from(m.refresh_mhz) / 1000.0
}

/// HDMI-A-1's inventory row while the kernel reports a sink on it. It lists the modes it can
/// drive; while it can drive none, every mode within VOPB, so the monitor's modes still show.
fn hdmi_output(hdmi: Option<&HdmiReport>) -> Option<LinuxDisplayOutput> {
    let r = hdmi.filter(|r| r.connected)?;
    let active = r.active.filter(|_| r.live);
    let drivable = r.modes.iter().any(|m| m.drivable);
    let reason = if r.status.is_empty() { "not driven".to_string() } else { format!("not driven: {}", r.status) };
    Some(LinuxDisplayOutput {
        name: HDMI_OUTPUT.into(), monitor: r.monitor.clone(), fingerprint: r.fingerprint,
        width: active.map_or(0, |m| m.width), height: active.map_or(0, |m| m.height), refresh_hz: active.as_ref().map_or(0.0, summary_hz),
        active: r.live, error: (!r.live).then(|| reason.clone()), status: if r.live { "active".into() } else { reason },
        native: r.native.map(|m| (m.width, m.height, summary_hz(&m))),
        modes: normalize_modes(r.modes.iter().filter(|m| m.drivable || !drivable).map(|m| (m.width, m.height, summary_hz(m)))),
        pci: Some(DISPLAY_BUS.into()), ..Default::default()
    })
}

/// The display inventory: DSI-1, the panel hal_mali renders to (fixed, the only screen), and
/// HDMI-A-1 (`hdmi_output`) unless the desktop head has it.
fn display_snapshot(hdmi: Option<&HdmiReport>) -> LinuxDisplaySnapshot {
    let panel @ (w, h, hz) = lcd_mode();
    let pixel_hz = Timing::PANEL_1024X600.pixel_hz;
    let mut outputs = vec![LinuxDisplayOutput {
        name: LCD_OUTPUT.into(), monitor: LCD_NAME.into(),
        fingerprint: makepad_os_core::edid::edid_fingerprint(format!("{LCD_OUTPUT} {w}x{h} {pixel_hz}").as_bytes()),
        width: w, height: h, refresh_hz: hz, active: true, status: "active".into(),
        native: Some(panel), modes: vec![panel], pci: Some(DISPLAY_BUS.into()), ..Default::default()
    }];
    outputs.extend(hdmi_output(hdmi));
    let screens = vec![LinuxDisplayScreen { name: LCD_OUTPUT.into(), outputs: vec![LCD_OUTPUT.into()], optimise_for: LCD_OUTPUT.into(), x: 0, y: 0, width: w, height: h, primary: true }];
    LinuxDisplaySnapshot { direct: true, outputs, screens, paced_by: Some(LCD_OUTPUT.into()), ..Default::default() }
}

/// What a display request asks of the HDMI head: `Ok(Some(mode))` to send it (`mode` `None`:
/// automatic), `Ok(None)` when there is nothing to change, or why it is refused. The panel's
/// mode is fixed; so is the arrangement (the panel is the only screen).
fn display_request(command: &DisplayCommand, hdmi: Option<&HdmiReport>) -> Result<Option<Option<(u32, u32, Option<u32>)>>, String> {
    let asked = |mode: &Option<String>| mode.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(str::to_string);
    match command {
        DisplayCommand::Mode { name, mode } if name == LCD_OUTPUT => {
            let panel @ (w, h, hz) = lcd_mode();
            match asked(mode) {
                None => Ok(None),
                Some(m) if parse_mode_string(&m).is_some_and(|(mw, mh, mhz)| match_mode_rate(&[panel], mw, mh, mhz).is_some()) => Ok(None),
                Some(_) => Err(format!("{LCD_OUTPUT} is the built-in panel: its {w}x{h}@{hz:.2} Hz mode is fixed")),
            }
        }
        DisplayCommand::Mode { name, mode } if name == HDMI_OUTPUT => {
            let Some(r) = hdmi.filter(|r| r.connected) else { return Err(format!("{HDMI_OUTPUT} is not connected")) };
            let why = || if r.status.is_empty() { "no TMDS PHY settings for it".to_string() } else { r.status.clone() };
            let Some(m) = asked(mode) else {
                return if r.modes.iter().any(|m| m.drivable) { Ok(Some(None)) } else { Err(format!("{HDMI_OUTPUT} cannot be driven: {}", why())) };
            };
            let Some((w, h, hz)) = parse_mode_string(&m) else { return Err(format!("{m:?} is not a display mode: use WxH, WxH@Hz or WxH-Hz")) };
            let offers = |drivable_only: bool| {
                let modes: Vec<_> = r.modes.iter().filter(|s| s.drivable || !drivable_only).map(|s| (s.width, s.height, summary_hz(s))).collect();
                match_mode_rate(&modes, w, h, hz).is_some()
            };
            if offers(true) {
                Ok(Some(Some((w, h, hz))))
            } else if offers(false) {
                Err(format!("{HDMI_OUTPUT} cannot drive {m}: {}", why()))
            } else {
                Err(format!("{HDMI_OUTPUT} offers no {m} mode"))
            }
        }
        DisplayCommand::Mode { name, .. } => Err(format!("no output is named {name:?}")),
        DisplayCommand::Source(name) if name == LCD_OUTPUT => Ok(None),
        DisplayCommand::Source(name) => Err(format!("{LCD_OUTPUT} is the only screen here, not {name:?}")),
        _ => Err(format!("{LCD_OUTPUT} is the only screen here: of the displays, only {HDMI_OUTPUT}'s mode can be changed")),
    }
}

/// The displays hal_mali reports to each head's root windows and the requests it answers.
/// While the desktop head exists it has HDMI-A-1 (and the virtual display); the panel's
/// session sees DSI-1 alone.
#[derive(Default)]
struct MaliDisplays {
    link: Option<&'static HdmiShared>,
    /// The desktop head's session.
    desktop: Option<u32>,
    virtual_display: Option<VirtualDisplay>,
    /// The link generation `report` was read at.
    seen: Option<u64>,
    report: Option<Arc<HdmiReport>>,
    generation: u64,
    /// Top-level windows of root sessions, with the inventory generation each was told.
    windows: Vec<(u32, Id, Option<u64>)>,
    /// Requests sent to the kernel: session, request, command tag, ticket.
    forwarded: Vec<(u32, u64, u32, u32)>,
    /// Answers due: session, request, command tag, why it was refused.
    answers: Vec<(u32, u64, u32, Option<String>)>,
    taken: Vec<(u32, Result<(), String>)>,
}

impl MaliDisplays {
    fn window_opened(&mut self, sid: u32, id: Id) {
        if !self.windows.iter().any(|&(s, w, _)| (s, w) == (sid, id)) {
            self.windows.push((sid, id, None));
        }
    }

    fn window_closed(&mut self, sid: u32, id: Id) {
        self.windows.retain(|&(s, w, _)| (s, w) != (sid, id));
    }

    fn session_closed(&mut self, sid: u32) {
        self.windows.retain(|w| w.0 != sid);
        self.forwarded.retain(|f| f.0 != sid);
        self.answers.retain(|a| a.0 != sid);
        if self.desktop == Some(sid) {
            self.desktop = None;
            self.virtual_display = None;
            self.generation += 1;
        }
    }

    fn open_desktop(&mut self, sid: u32) {
        self.desktop = Some(sid);
        self.virtual_display = None;
        self.generation += 1;
    }

    /// The desktop's render size and refresh (mHz).
    fn desktop_mode(&self) -> ([u32; 2], u32) {
        desktop::desktop_mode(self.report.as_deref(), self.virtual_display)
    }

    fn hdmi_shows_desktop(&self) -> bool {
        desktop::hdmi_shows_desktop(self.report.as_deref(), self.virtual_display)
    }

    fn command(&mut self, sid: u32, req: u64, command: DisplayCommand) {
        let tag = command.tag() as u32;
        let refused = if !self.windows.iter().any(|w| w.0 == sid) {
            Some("this session does not own the displays".to_string())
        } else if self.desktop == Some(sid) {
            match (desktop::desktop_request(&command, self.report.as_deref(), self.virtual_display), self.link) {
                (Ok(DesktopRequest::Hdmi(mode)), Some(link)) => {
                    self.forwarded.push((sid, req, tag, link.request_mode(mode)));
                    return;
                }
                (Ok(DesktopRequest::Hdmi(_)), None) => Some(format!("{HDMI_OUTPUT} is not connected")),
                (Ok(DesktopRequest::Virtual(v)), _) => {
                    self.virtual_display = v;
                    self.generation += 1;
                    None
                }
                (Ok(DesktopRequest::Nothing), _) => None,
                (Err(why), _) => Some(why),
            }
        } else if self.desktop.is_some() && matches!(&command, DisplayCommand::Mode { name, .. } if name == HDMI_OUTPUT) {
            Some(format!("{HDMI_OUTPUT} shows the desktop"))
        } else {
            let hdmi = self.report.as_deref().filter(|_| self.desktop.is_none());
            match (display_request(&command, hdmi), self.link) {
                (Ok(Some(mode)), Some(link)) => {
                    self.forwarded.push((sid, req, tag, link.request_mode(mode)));
                    return;
                }
                (Ok(Some(_)), None) => Some(format!("{HDMI_OUTPUT} is not connected")),
                (Ok(None), _) => None,
                (Err(why), _) => Some(why),
            }
        };
        self.answers.push((sid, req, tag, refused));
    }

    /// The link's news: the kernel's answers to sent requests, and a new report (a new inventory).
    fn poll(&mut self) {
        let Some(link) = self.link else { return };
        // Every answer belongs to a forwarded ticket: without one there is nothing to take.
        if !self.forwarded.is_empty() {
            link.take_answers(&mut self.taken);
        }
        for (ticket, result) in self.taken.drain(..) {
            if let Some(i) = self.forwarded.iter().position(|f| f.3 == ticket) {
                let (sid, req, tag, _) = self.forwarded.swap_remove(i);
                self.answers.push((sid, req, tag, result.err()));
            }
        }
        let generation = link.generation();
        if self.seen != Some(generation) {
            self.seen = Some(generation);
            let report = link.report();
            if report != self.report {
                self.report = report;
                self.generation += 1;
            }
        }
    }

    /// Answers requests and tells every root window the inventory it has not seen. Per turn,
    /// without news: one atomic load and a scan of the windows.
    fn step(&mut self, world: &mut World) {
        self.poll();
        for (sid, req, tag, refused) in self.answers.drain(..) {
            let answer = |q: &mut EventQueue| q.direct_display_result(req, tag, refused.is_none(), refused.as_deref().unwrap_or("").as_bytes());
            if self.desktop == Some(sid) {
                // The desktop idles between frames: wake it.
                world.to_session(sid, answer);
            } else if let Some(s) = world.session_mut(sid) {
                answer(&mut s.events);
            }
        }
        let generation = self.generation;
        if self.windows.iter().all(|w| w.2 == Some(generation)) {
            return;
        }
        self.windows.retain(|w| world.session(w.0).is_some_and(|s| s.parent == 0));
        let report = self.report.as_deref();
        let (mut panel, mut desk) = (None, None);
        for (sid, id, told) in &mut self.windows {
            if *told != Some(generation) {
                *told = Some(generation);
                if self.desktop == Some(*sid) {
                    let packed = desk.get_or_insert_with(|| desktop::desktop_snapshot(report, self.virtual_display).pack(1.0));
                    world.to_session(*sid, |q| q.direct_displays(*id, generation, packed));
                    continue;
                }
                let packed = panel.get_or_insert_with(|| display_snapshot(report.filter(|_| self.desktop.is_none())).pack(1.0));
                if let Some(s) = world.session_mut(*sid) {
                    s.events.direct_displays(*id, generation, packed);
                }
            }
        }
    }
}

pub struct MaliBackend<A: GpuAlloc + Send, I: InputPoller> {
    alloc: A,
    input: I,
    fb: [FbTarget;3],
    dummy_tex: MaliTex,
    reload_shaders: Option<ReloadShaders>,
    /// Maps, uploads and retirements waiting for each head's next work item.
    transfers: [Transfers; 2],
    textures: FastMap<(u32, Id), MaliTex>,
    children: FastMap<(u32, u32), ChildSurface>,
    buffers: FastMap<(u32, Id), MaliBuf>,
    pipelines: FastMap<(u32, Id), MaliPipe>,
    input_state: InputState,
    next_display_tick: u64,
    active_session: Option<u32>,
    pending_app_session: Option<u32>,
    handoff: HandoffRef,
    shared: Arc<WorkerState>,
    worker: Option<std::thread::JoinHandle<()>>,
    // Only the session owns a strong reference. A queued frame can check
    // for closure without locking the UI thread or waiting for the GPU.
    session_incarnations: FastMap<u32, Arc<u64>>,
    next_incarnation: u64,
    retained_window: Option<WindowKey>,
    free_slots: [Vec<FramePacketBuf>; FRAME_SLOTS],
    next_slot: usize,
    /// Each head paces on its own. The panel FIFO also serves offscreen
    /// sessions whose frames count for completion but never delay its tick.
    head_in_flight: [usize; 2],
    offscreen_in_flight: usize,
    telemetry: Option<TelemetryHooks>,
    pal_probes: Option<PalProbes>,
    displays: MaliDisplays,
    desktop: Option<DesktopHead>,
    /// The desktop's session and the sessions under it: their work goes to the desktop head
    /// until each closes (children may outlive the desktop's own session by a turn).
    desktop_sessions: Vec<u32>,
    /// The WM runs as a launched domain beside the boot app: its session takes head 1.
    desktop_launched: fn() -> bool,
    scanout: &'static DesktopScanout,
    remote: &'static RemoteInput,
    #[cfg(feature = "perf-trace")]
    perf_start: u64,
    #[cfg(feature = "perf-trace")]
    perf_frames: u64,
    #[cfg(feature = "perf-trace")]
    perf_gpu_ns: u64,
}

pub type LiveMaliBackend = MaliBackend<PalGpuAlloc, PalInput>;

/// A host-built backend's own desktop exchange: the process-wide one belongs to the live GPU.
fn own_desktop_links() -> (&'static DesktopScanout, &'static RemoteInput) {
    (Box::leak(Box::new(DesktopScanout::new())), Box::leak(Box::new(RemoteInput::new())))
}

impl LiveMaliBackend {
    /// Initialize Mali-T860 MP4 hardware from `KernelPalTable` (soft reset, power on L2/Tiler/4
    /// shader cores, activate AS0 4-level LPAE MMU, identity-map the 1024x600 scanout framebuffer).
    pub fn open_live(pal: &'static KernelPalTable, sessions: Option<SessionNotify>) -> Result<Self, String> {
        boot_mark(&MALI_OPEN_BEGIN_NS, || (pal.monotonic_ns)());
        let _ = LIVE_PAL.set(pal);
        let probes = PalProbes { monotonic_ns: pal.monotonic_ns, thread_current_cpu: pal.thread_current_cpu,
            thread_cpu_ns: pal.thread_cpu_ns, free_mib: pal_free_mib };
        let mmio = PalMmio::from_pa(GPU_BASE);
        let clock = PalClock::new(pal);
        let alloc = PalGpuAlloc::new(pal);
        let mut dev = MaliDevice::init(mmio, &clock, alloc)
            .map_err(|e| format!("Mali-T860 hardware init failed: {e:?}"))?;
        let fb = if pal.fb.present != 0 && pal.fb.phys_base != 0 && pal.fb_va != 0 {
            let width = pal.fb.width.max(1);
            let height = pal.fb.height.max(1);
            let stride_bytes = pal.fb.stride_pixels.max(width) * 4;
            let len = (stride_bytes as usize) * (height as usize);
            let format = match PixelFormat::from_u32(pal.fb.format) {
                PixelFormat::Rgbx8888 => ColorTargetFormat::Rgba8888Linear,
                _ => ColorTargetFormat::Bgra8888Linear,
            };
            FbTarget {
                buf: GpuBuf { va: pal.fb_va, pa: pal.fb.phys_base, len },
                width,
                height,
                stride_bytes,
                format,
                owned: false,
            }
        } else {
            let timing = Timing::PANEL_1024X600;
            let (width, height) = (timing.hactive, timing.vactive);
            let stride_bytes = width * 4;
            let buf = dev
                .alloc
                .alloc_gpu((stride_bytes * height) as usize, PAGE_SIZE)
                .ok_or("failed to allocate fallback Mali framebuffer")?;
            FbTarget {
                buf,
                width,
                height,
                stride_bytes,
                format: ColorTargetFormat::Bgra8888Linear,
                owned: true,
            }
        };

        let mut backend = Self::from_device_inner(dev, clock, PalInput::new(pal), fb, |buses| {
            LiveVopPresenter::new(PalMmio::from_pa(VOPL_BASE), buses)
        }, sessions, HandoffRef::Global, HudSource::Global, TELEMETRY.get().copied(), Some(probes), Some(Box::new(move || {
            let _ = (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
        })), (&WM_SCANOUT, &WM_REMOTE_INPUT))?;
        backend.displays.link = Some(&HDMI_LINK);
        #[cfg(not(test))]
        {
            backend.desktop_launched = crate::wm_authority::launched;
        }
        boot_mark(&MALI_OPEN_END_NS, || (pal.monotonic_ns)());
        Ok(backend)
    }

    /// Register `MaliBackend` under `backend_id::MALI` on `hal`.
    pub fn register(hal: &Hal, pal: &'static KernelPalTable) {
        hal.register_backend(
            backend_id::MALI,
            Box::new(move |ctx: &BackendCtx| {
                let backend = LiveMaliBackend::open_live(pal, Some(ctx.sessions.clone()))?;
                Ok(Box::new(backend) as Box<dyn Backend>)
            }),
        );
    }
}

#[cfg(test)]
impl<A: GpuAlloc + Send, I: InputPoller> MaliBackend<A, I> {
    pub(crate) fn buffer_storage(&self, sid: u32, id: Id) -> Option<(bool, Option<GpuBuf>)> {
        self.buffers.get(&(sid, id)).map(|entry| (entry.cpu.is_some(), entry.buf))
    }

    pub(crate) fn frame_slots(&self) -> usize { FRAME_SLOTS }
    pub(crate) fn next_slot(&self) -> usize { self.next_slot }
    pub(crate) fn queue_reported_full(&self) -> bool { self.shared.work.lock().unwrap().reported_full }
}

impl<A: GpuAlloc + Send, I: InputPoller> MaliBackend<A, I> {
    /// The allocator clone must reference the same DMA pool. MMU edits and submission
    /// belong exclusively to the worker. New DMA allocations can proceed on the host.
    pub fn from_device<M, C, P>(
        dev: MaliDevice<M, A>,
        clock: C,
        input: I,
        first: FbTarget,
        presenter: impl FnOnce([u32; 3]) -> Result<P, VopError>,
        sessions: Option<SessionNotify>,
    ) -> Result<Self, String>
    where
        M: Mmio + Send + 'static,
        A: Clone + 'static,
        C: Clock + Send + 'static,
        P: DisplayPresenter<C> + 'static,
    {
        Self::from_device_inner(dev, clock, input, first, presenter, sessions, HandoffRef::Global, HudSource::default(), None, None, None, own_desktop_links())
    }

    /// Construct a `MaliBackend` wired to an isolated `BootHandoff` instance (for parallel host tests).
    #[allow(dead_code)]
    pub fn from_device_with_handoff<M, C, P>(
        dev: MaliDevice<M, A>,
        clock: C,
        input: I,
        first: FbTarget,
        presenter: impl FnOnce([u32; 3]) -> Result<P, VopError>,
        sessions: Option<SessionNotify>,
        handoff: Arc<BootHandoff>,
    ) -> Result<Self, String>
    where
        M: Mmio + Send + 'static,
        A: Clone + 'static,
        C: Clock + Send + 'static,
        P: DisplayPresenter<C> + 'static,
    {
        Self::from_device_inner(dev, clock, input, first, presenter, sessions, HandoffRef::Local(handoff), HudSource::default(), None, None, None, own_desktop_links())
    }

    /// Gives the desktop head to a privileged root session while `launched` says the WM runs
    /// beside the boot app (the live backend asks `wm_authority`).
    pub fn with_desktop_head(mut self, launched: fn() -> bool) -> Self {
        self.desktop_launched = launched;
        self
    }

    /// Where this backend publishes desktop frames.
    pub fn desktop_scanout(&self) -> &'static DesktopScanout {
        self.scanout
    }

    /// The queue this backend takes the desktop's viewer input from.
    pub fn remote_input(&self) -> &'static RemoteInput {
        self.remote
    }

    #[cfg(test)]
    fn from_device_with_hud<M,C,P>(dev: MaliDevice<M,A>, clock: C, input: I, first: FbTarget,
        presenter: impl FnOnce([u32;3]) -> Result<P,VopError>, handoff: Arc<BootHandoff>, source: HudSource) -> Result<Self,String>
    where M: Mmio + Send + 'static, A: Clone + 'static, C: Clock + Send + 'static, P: DisplayPresenter<C> + 'static {
        Self::from_device_inner(dev, clock, input, first, presenter, None, HandoffRef::Local(handoff),
            source, None, None, None, own_desktop_links())
    }

    #[allow(clippy::too_many_arguments)]
    fn from_device_inner<M, C, P>(
        mut dev: MaliDevice<M, A>,
        clock: C,
        input: I,
        first: FbTarget,
        presenter: impl FnOnce([u32; 3]) -> Result<P, VopError>,
        sessions: Option<SessionNotify>,
        handoff: HandoffRef,
        hud_source: HudSource,
        telemetry: Option<TelemetryHooks>,
        pal_probes: Option<PalProbes>,
        worker_init: Option<Box<dyn FnOnce() + Send>>,
        (scanout, remote): (&'static DesktopScanout, &'static RemoteInput),
    ) -> Result<Self, String>
    where
        M: Mmio + Send + 'static,
        A: Clone + 'static,
        C: Clock + Send + 'static,
        P: DisplayPresenter<C> + 'static,
    {
        let bytes = first.stride_bytes as usize * first.height as usize;
        let mut fb = [first; 3];
        let mut allocated = Vec::new();
        if first.owned { allocated.push(first.buf); }
        let init = (|| {
            for target in &mut fb[1..] {
                target.buf = dev.alloc.alloc_gpu(bytes, PAGE_SIZE).ok_or("scanout DMA allocation failed")?;
                allocated.push(target.buf);
                target.owned = true;
            }
            let mut buses = [0; 3];
            for (bus, target) in buses.iter_mut().zip(fb) {
                *bus = u32::try_from(target.buf.pa).map_err(|_| "scanout above 4 GiB")?;
                dev.ensure_fb_mapped(target.buf.pa, bytes).map_err(|e| format!("scanout map: {e:?}"))?;
            }
            let presenter = presenter(buses).map_err(|e| format!("VOP swapchain: {e:?}"))?;
            boot_mark(&MALI_DISPLAY_CFG_NS, || clock.now_ns());
            let dummy = dev.alloc.alloc_pages(PAGE_SIZE).ok_or("dummy texture allocation failed")?;
            allocated.push(dummy);
            dev.map_buf(&dummy, MapFlags::GPU_CACHED_RO).and_then(|()| dev.flush_mappings(&clock))
                .map_err(|e| format!("dummy texture map: {e:?}"))?;
            // Transfer ownership only after thread creation succeeds. Until then
            // the caller can unwind every DMA allocation, including page tables.
            let (start_tx, start_rx) = mpsc::sync_channel::<GpuWorker<M, A, C, P>>(1);
            let worker = std::thread::Builder::new().name("mali-gpu".into()).spawn(move || {
                if let Some(init) = worker_init { init(); }
                if let Ok(gpu) = start_rx.recv() { gpu.run(); }
            }).map_err(|e| e.to_string())?;
            Ok::<_, String>((presenter, dummy, start_tx, worker))
        })();
        let (presenter, dummy, start_tx, worker) = match init {
            Ok(pair) => pair,
            Err(e) => {
                for b in allocated {
                    dev.alloc.free_gpu(b);
                }
                dev.shutdown();
                return Err(e);
            }
        };
        let alloc = dev.alloc.clone();
        let shared = Arc::new(WorkerState::default());
        if matches!(hud_source, HudSource::Global) {
            *GLOBAL_WORKER_WAKE.lock().unwrap() = Some(Arc::downgrade(&shared));
        }
        let gpu = GpuWorker {
            hud: HudOverlay::new(first, hud_source),
            telemetry,
            free_mib_probe: pal_probes.map(|p| p.free_mib),
            has_app_frame: false,
            dev,
            clock,
            presenter,
            fb,
            arenas: [None; FRAME_SLOTS],
            overlay: Overlay::default(),
            pending_present: None,
            deferred_present: None,
            shared: shared.clone(),
            handoff: handoff.clone(),
            retained_window: None,
            sessions,
            desktop: DesktopTargets::default(),
            scanout,
        };
        start_tx.send(gpu).expect("new Mali worker waiting for device");
        Ok(Self {
            alloc,
            input,
            fb,
            reload_shaders: None,
            dummy_tex: MaliTex {
                w: 1,
                h: 1,
                format: format::RGBA8,
                mali_format: MaliFormat::Rgba8Unorm,
                swizzle: swizzle::RGBA,
                bpp: 4,
                stride: 16,
                buf: dummy,
            },
            transfers: Default::default(),
            textures: Default::default(),
            children: Default::default(),
            buffers: Default::default(),
            pipelines: Default::default(),
            input_state: Default::default(),
            next_display_tick: 0,
            active_session: None,
            pending_app_session: None,
            handoff,
            shared,
            worker: Some(worker),
            session_incarnations: Default::default(),
            next_incarnation: 0,
            retained_window: None,
            free_slots: Default::default(),
            next_slot: 0,
            head_in_flight: [0; 2],
            offscreen_in_flight: 0,
            telemetry,
            pal_probes,
            displays: MaliDisplays::default(),
            desktop: None,
            desktop_sessions: Vec::new(),
            desktop_launched: || false,
            scanout,
            remote,
            #[cfg(feature = "perf-trace")]
            perf_start: 0,
            #[cfg(feature = "perf-trace")]
            perf_frames: 0,
            #[cfg(feature = "perf-trace")]
            perf_gpu_ns: 0,
        })
    }

    fn open_incarnation(&mut self, sid: u32) -> u64 {
        self.next_incarnation = self.next_incarnation.checked_add(1).expect("session incarnation exhausted");
        self.session_incarnations.insert(sid, Arc::new(self.next_incarnation));
        self.next_incarnation
    }

    fn incarnation(&mut self, sid: u32) -> u64 {
        self.session_incarnations.get(&sid).map(|id| **id).unwrap_or_else(|| self.open_incarnation(sid))
    }

    fn live(&self, world: &World, sid: u32, incarnation: u64) -> bool {
        self.session_incarnations.get(&sid).map(Arc::as_ref) == Some(&incarnation) && world.session(sid).is_some()
    }

    fn in_flight(&mut self, pkt: &FramePacketBuf) -> &mut usize {
        if pkt.head == Head::Panel && !pkt.window_drawn {
            &mut self.offscreen_in_flight
        } else {
            &mut self.head_in_flight[pkt.head.index()]
        }
    }

    fn enqueue_frame(&mut self, pkt: FramePacketBuf) {
        *self.in_flight(&pkt) += 1;
        self.shared.enqueue(pkt.head, Work::Frame(pkt));
    }

    fn receive(&mut self, event: WorkerEvent, world: Option<&mut World>) {
        COUNTERS.record_completion(&event);
        match event {
            WorkerEvent::Presented(p) => {
                if let Some(world) = world.filter(|w| self.live(w, p.sid, p.incarnation)) {
                    world.window_presented(p.sid, p.target, p.frame, p.gpu_ns, p.present_ns);
                    if self.head_of(p.sid) == Head::Desktop {
                        // The desktop's next beat waits for the WM to ask for one.
                        if let Some(desktop) = self.desktop.as_mut() {
                            desktop.next_tick = p.present_ns.saturating_add(desktop.period_ns());
                        }
                        return;
                    }
                    self.next_display_tick = p.present_ns.saturating_add(DISPLAY_PERIOD_NS);
                    let handoff = self.handoff.get();
                    if !handoff.is_retired_boot(p.sid) {
                        frame_ready(world, p.sid, p.present_ns, self.next_display_tick);
                    } else {
                        let owner = handoff.display_owner();
                        if owner != 0 && owner != p.sid {
                            frame_ready(world, owner, p.present_ns, self.next_display_tick);
                        }
                    }
                    if let Some(app_sid) = self.pending_app_session {
                        if app_sid != p.sid {
                            frame_ready(world, app_sid, p.present_ns, self.next_display_tick);
                        }
                    }
                    let covered = handoff.covered();
                    if covered != 0 && covered != p.sid {
                        frame_ready(world, covered, p.present_ns, self.next_display_tick);
                    }
                }
            }
            WorkerEvent::DisplayHandoff { app_sid, incarnation } => {
                if self.session_incarnations.get(&app_sid).map(Arc::as_ref) != Some(&incarnation) { return; }
                self.active_session = Some(app_sid);
                if self.pending_app_session == Some(app_sid) {
                    self.pending_app_session = None;
                }
            }
            WorkerEvent::ReadbackDone { sid, incarnation, req, status, rect, pixels } => {
                if let Some(world) = world.filter(|w| self.live(w, sid, incarnation)) {
                    world.to_session(sid, |q| q.readback(req, status, rect, pixels.map(|b| Lease::from_vec(b, 0))));
                }
            }
            WorkerEvent::FrameDone { mut pkt, gpu_ns, done_ns, ok: _ok } => {
                *self.in_flight(&pkt) -= 1;
                self.complete_child(&mut pkt, _ok);
                if let Some(world) = world.filter(|w| self.live(w, pkt.sid, pkt.incarnation)) {
                    world.frame_done(pkt.sid, pkt.target, pkt.kind, pkt.frame, gpu_ns, done_ns, [0.0; 2]);
                }
                #[cfg(feature = "perf-trace")]
                if _ok {
                    if self.perf_frames == 0 {
                        self.perf_start = done_ns.saturating_sub(gpu_ns);
                    }
                    self.perf_frames += 1;
                    self.perf_gpu_ns += gpu_ns;
                    if self.perf_frames == 60 {
                        let elapsed = done_ns.saturating_sub(self.perf_start).max(1);
                        println!(
                            "[mali-perf] frame={} fps={:.1} gpu={:.2}ms",
                            pkt.frame,
                            60e9 / elapsed as f64,
                            self.perf_gpu_ns as f64 / 60e6
                        );
                        self.perf_frames = 0;
                        self.perf_gpu_ns = 0;
                    }
                }
                if !self.shared.gpu_wedged.load(Ordering::Acquire) {
                    pkt.clear();
                    self.free_slots[pkt.slot as usize].push(pkt);
                }
            }
        }
    }

    fn collect(&mut self, mut world: Option<&mut World>) {
        loop {
            let event = self.shared.completed.lock().unwrap().pop_front();
            let Some(event) = event else { break };
            self.receive(event, world.as_deref_mut());
        }
    }

    fn drain_worker(&mut self, mut world: Option<&mut World>) {
        self.collect(world.as_deref_mut());
        while self.head_in_flight != [0; 2] || self.offscreen_in_flight != 0 {
            let event = {
                let completed = self.shared.completed.lock().unwrap();
                self.shared.completed_cv.wait_while(completed, |q| q.is_empty()).unwrap().pop_front().unwrap()
            };
            self.receive(event, world.as_deref_mut());
        }
    }

    /// Detach CPU writes and retirements at this position in the head's FIFO. Surviving
    /// GPU mappings are installed at the head's next frame, before its first submission.
    fn queue_transfers(&mut self, head: Head) {
        let pending = &mut self.transfers[head.index()];
        if pending.upload_ops.is_empty() && pending.retire_bufs.is_empty() {
            return;
        }
        if !pending.maps.is_empty() && !pending.retire_bufs.is_empty() {
            pending.retire_bufs.sort_unstable_by_key(|b| b.gpu_va());
            pending.maps.retain(|(b, _)| pending.retire_bufs.binary_search_by_key(&b.gpu_va(), |t| t.gpu_va()).is_err());
        }
        let maps = std::mem::take(&mut pending.maps);
        let work = std::mem::take(pending);
        pending.maps = maps;
        self.shared.enqueue(head, Work::Transfers(work));
    }

    fn queue_read(&mut self, head: Head, source: ReadSource, rect: [u32; 4], reply: ReadReply) {
        self.queue_transfers(head);
        self.shared.enqueue(head, Work::Read { source, rect, reply });
    }

    fn head_of(&self, sid: u32) -> Head {
        if self.desktop_sessions.contains(&sid) { Head::Desktop } else { Head::Panel }
    }

    /// The WM launched beside the boot app takes the desktop head, and the sessions under it
    /// follow it there. Returns whether `session` is on the desktop.
    fn open_desktop_session(&mut self, world: &World, session: u32) -> bool {
        let Some(s) = world.session(session) else { return false };
        if s.parent != 0 {
            if !self.desktop_sessions.contains(&s.parent) { return false }
            self.desktop_sessions.push(session);
            return true;
        }
        if self.desktop.is_some() || session == makepad_hal::session::HOST || !s.privileged || s.auxiliary
            || !(self.desktop_launched)()
        {
            return false;
        }
        let mode = self.displays.desktop_mode();
        self.desktop = Some(DesktopHead::new(session, mode));
        self.desktop_sessions.push(session);
        self.displays.open_desktop(session);
        self.remote.attach(session);
        self.scanout.set_size(Some(mode.0));
        true
    }

    /// After a desktop session's resources were queued for retirement on the desktop head.
    fn close_desktop_session(&mut self, session: u32) {
        let Some(i) = self.desktop_sessions.iter().position(|&s| s == session) else { return };
        self.desktop_sessions.swap_remove(i);
        if self.desktop.as_ref().is_none_or(|d| d.sid != session) { return }
        self.desktop = None;
        self.remote.detach(session);
        self.scanout.set_size(None);
        // Behind its last frame: nothing is published any more, and the buffers go once the
        // encoder has let go of them.
        self.shared.enqueue(Head::Desktop, Work::DesktopClosed);
    }

    /// The desktop's turn: viewers' input, its mode and placement, and a beat once the WM
    /// asked for one. Nothing here touches the panel.
    fn step_desktop(&mut self, world: &mut World, now: u64) {
        let Some(desktop) = self.desktop.as_mut() else { return };
        let (size, refresh_mhz) = self.displays.desktop_mode();
        if (size, refresh_mhz) != (desktop.size, desktop.refresh_mhz) {
            desktop.size = size;
            desktop.refresh_mhz = refresh_mhz;
            desktop.geom_dirty = true;
            self.scanout.set_size(Some(size));
        }
        desktop.flush_geom(world);
        if self.remote.pending() {
            desktop.deliver_remote_input(self.remote, world, now);
        }
        if desktop.requested && self.head_in_flight[Head::Desktop.index()] == 0 && now >= desktop.next_tick {
            desktop.requested = false;
            desktop.next_tick = now.saturating_add(desktop.period_ns());
            frame_ready(world, desktop.sid, now, desktop.next_tick);
        }
    }

    fn append_reload(&mut self, out: &mut FramePacketBuf, fb: FbTarget) -> Result<usize, String> {
        let shaders = match &self.reload_shaders {
            Some(shaders) => shaders,
            None => {
                let shaders = ReloadShaders::create(&mut self.alloc, &mut out.transfers)?;
                // Both heads draw with them; either head's frame may run first.
                let other = if out.head == Head::Panel { Head::Desktop } else { Head::Panel };
                self.transfers[other.index()].maps.push((shaders.buf, MapFlags::SHADER_RX));
                self.reload_shaders.insert(shaders)
            }
        };
        Ok(shaders.append(out, fb))
    }

    /// Reuse the tile reload shader for a full-screen sample of this
    /// packet's LCD draw buffer. The two JS0 jobs retire in submission order.
    fn append_mirror(&mut self, out: &mut FramePacketBuf, image: Framebuffer) -> Result<(), String> {
        if image.stride_bytes % 16 != 0 { return Err("unsupported HDMI stride".into()); }
        let pa = u64::from(image.bus);
        let fb = FbTarget {
            buf: GpuBuf { va: makepad_os_core::abi::VA_DMA_BASE + pa, pa, len: image.len() },
            width: image.width, height: image.height, stride_bytes: image.stride_bytes,
            format: ColorTargetFormat::Bgra8888Linear, owned: false,
        };
        let first = out.draws.len();
        let texture = self.append_reload(out, fb)?;
        out.passes.push(PreparedPass {
            fb, load_source: None, reload: Some(texture), extra_colors: 0..0, clear_depth: 1.0,
            clear_stencil: 0, vertex_reads_previous: false, window: false, clear: None, draws: first..out.draws.len(),
        });
        Ok(())
    }

    fn acquire_child(&mut self, s: &Session, window: Id, tex: Id) -> Result<MaliTex, String> {
        let key = (s.id, window.index);
        let head = self.head_of(s.id).index();
        let mut obj = s.textures.get(s.id, tex).map_err(|_| "missing embedded texture")?.val.clone();
        let surface = self.children.entry(key).or_insert_with(|| ChildSurface {
            window, tex, spare: Vec::new(), latest: None,
        });
        if (surface.window, surface.tex) != (window, tex) {
            self.transfers[head].retire_bufs.extend(surface.spare.drain(..).map(|t| t.buf));
            if let Some(front) = self.textures.remove(&(s.id, surface.tex)) {
                if surface.window == window {
                    // Preserve the last completed image across a resize until
                    // the first frame at the new size is ready.
                    self.textures.insert((s.id, tex), front);
                } else {
                    self.transfers[head].retire_bufs.push(front.buf);
                }
            }
            surface.window = window;
            surface.tex = tex;
            surface.latest = None;
        }
        if let Some(back) = surface.spare.pop() {
            return Ok(back);
        }
        self.allocate_texture(head, &mut obj)
    }

    fn complete_child(&mut self, pkt: &mut FramePacketBuf, ok: bool) {
        let Some((id, back)) = pkt.child.take() else { return };
        let Some(surface) = self.children.get_mut(&(pkt.sid, pkt.target.index)).filter(|surface| {
            surface.window == pkt.target && surface.tex == id
                && self.session_incarnations.get(&pkt.sid).map(Arc::as_ref) == Some(&pkt.incarnation)
        }) else {
            self.transfers[pkt.head.index()].retire_bufs.push(back.buf);
            self.queue_transfers(pkt.head);
            return;
        };
        let key = (pkt.sid, id);
        if ok {
            let size = (back.w, back.h);
            if let Some(front) = self.textures.insert(key, back) {
                if size == (front.w, front.h) {
                    surface.spare.push(front);
                } else {
                    self.transfers[pkt.head.index()].retire_bufs.push(front.buf);
                }
            }
        } else {
            if surface.latest.is_some_and(|fb| fb.buf == back.buf) {
                surface.latest = self.textures.get(&key).and_then(MaliTex::color_target)
                    .filter(|t| (t.width, t.height) == (back.w, back.h));
            }
            surface.spare.push(back);
        }
    }

    fn read_texture(&self, s: &Session, id: Id) -> Option<&MaliTex> {
        let key = match exec::lent_state(s, s.id, id) {
            LentState::Own => (s.id, id),
            LentState::Lent(r) => (r.child, r.tex),
            LentState::Dead => return None,
        };
        self.textures.get(&key)
    }

    fn window_source(&self, s: &Session, window: Id, incarnation: u64) -> Option<(ReadSource, [u32; 4])> {
        let entry = s.windows.get(s.id, window).ok()?;
        if let Some(embedded) = entry.val.embedded {
            let tex = self.read_texture(s, embedded.tex)?;
            return Some((ReadSource::Texture(tex.read_image()), [0, 0, tex.w, tex.h]));
        }
        if !drives_head(s) { return None }
        let key = if entry.lent_to != 0 {
            let (sid, id, _) = entry.val.base_frame?;
            (sid, **self.session_incarnations.get(&sid)?, id)
        } else {
            (s.id, incarnation, window)
        };
        if let Some(desktop) = self.desktop.as_ref().filter(|d| d.retained == Some(key)) {
            let [w, h] = desktop.size;
            return Some((ReadSource::Window(key), [0, 0, w, h]));
        }
        (self.retained_window == Some(key))
            .then_some((ReadSource::Window(key), [0, 0, self.fb[0].width, self.fb[0].height]))
    }

    fn drain_input(&mut self, world: &mut World, sid: u32) {
        let mut evs = [VirtioInputEvent::default(); INPUT_DRAIN_MAX];
        let mut count = 0;
        while count < evs.len() {
            let n = self.input.poll_events(&mut evs[count..]);
            if n == 0 {
                break;
            }
            count += n;
        }
        if count == 0 {
            return;
        }
        // A flip can commit while input is being polled, before the next
        // DisplayHandoff reaches the HAL. The worker's owner is authoritative.
        let owner = self.handoff.get().display_owner();
        let target_sid = if owner != 0 { owner } else { self.active_session.unwrap_or(sid) };
        let now = world.now();
        let Some(s) = world.session_mut(target_sid) else { return };
        let Some((win, _)) = s.windows.iter_of(target_sid).find(|(_, w)| w.val.kind & 0xff != window_kind::BADGE) else {
            return;
        };

        s.events.set_time(now);

        for ev in &evs[..count] {
            match ev.event_type {
                EV_ABS => match ev.code {
                    ABS_MT_SLOT => {
                        self.input_state.cur_slot = (ev.value.max(0) as usize).min(MAX_POINTS - 1);
                        self.input_state.mt_seen = true;
                    }
                    ABS_MT_TRACKING_ID => {
                        let slot = &mut self.input_state.slots[self.input_state.cur_slot];
                        slot.tracking_id = ev.value;
                        slot.changed = true;
                        self.input_state.touch_dirty = true;
                        self.input_state.mt_seen = true;
                    }
                    ABS_MT_POSITION_X => {
                        let slot = &mut self.input_state.slots[self.input_state.cur_slot];
                        slot.x = ev.value as f32;
                        slot.changed = true;
                        self.input_state.touch_dirty = true;
                        self.input_state.mt_seen = true;
                    }
                    ABS_MT_POSITION_Y => {
                        let slot = &mut self.input_state.slots[self.input_state.cur_slot];
                        slot.y = ev.value as f32;
                        slot.changed = true;
                        self.input_state.touch_dirty = true;
                        self.input_state.mt_seen = true;
                    }
                    ABS_X => {
                        self.input_state.abs_x = f64::from(ev.value);
                        self.input_state.pointer_dirty = true;
                    }
                    ABS_Y => {
                        self.input_state.abs_y = f64::from(ev.value);
                        self.input_state.pointer_dirty = true;
                    }
                    _ => {}
                },
                EV_KEY => {
                    if ev.code == BTN_TOUCH {
                        self.input_state.btn_touch = ev.value != 0;
                        self.input_state.pointer_dirty = true;
                    } else {
                        let key_code = map_panel_evdev_key(ev.code);
                        if ev.value != 0 {
                            s.events.key_down(win, key_code, false, 0);
                        } else {
                            s.events.key_up(win, key_code, 0);
                        }
                    }
                }
                EV_SYN if ev.code == SYN_REPORT => {
                    if let Some(t) = self.telemetry {
                        let any_touch = self.input_state.btn_touch || self.input_state.slots.iter().any(|s| s.tracking_id >= 0);
                        (t.on_touch_active)(any_touch);
                    }
                    if self.input_state.touch_dirty {
                        let bytes = &mut self.input_state.touch_bytes;
                        bytes.clear();
                        for (idx, slot) in self.input_state.slots.iter_mut().enumerate() {
                            let active = slot.tracking_id >= 0;
                            if active || slot.was_active {
                                let phase = match (slot.was_active, active, slot.changed) {
                                    (false, true, _) => input::touch::START,
                                    (true, false, _) => input::touch::STOP,
                                    (true, true, true) => input::touch::MOVE,
                                    (true, true, false) => input::touch::STABLE,
                                    (false, false, _) => continue,
                                };
                                TouchPoint {
                                    id: idx as u32,
                                    phase,
                                    x: slot.x,
                                    y: slot.y,
                                    force: if active { 1.0 } else { 0.0 },
                                }.write(bytes);
                            }
                            slot.was_active = active;
                            slot.changed = false;
                        }
                        if !bytes.is_empty() {
                            s.events.touch(win, (bytes.len() / TouchPoint::SIZE) as u32, bytes);
                        }
                        self.input_state.touch_dirty = false;
                    }
                    if self.input_state.pointer_dirty {
                        let x = self.input_state.abs_x;
                        let y = self.input_state.abs_y;
                        let down = self.input_state.btn_touch;
                        let was_down = self.input_state.prev_btn_touch;
                        match (was_down, down) {
                            _ if self.input_state.mt_seen => {}
                            (false, true) => {
                                s.events.mouse_move(win, x, y, 0.0, 0.0, 0);
                                s.events.mouse_down(win, x, y, 1, 0);
                            }
                            (true, true) => {
                                s.events.mouse_move(win, x, y, 0.0, 0.0, 0);
                            }
                            (true, false) => {
                                s.events.mouse_up(win, x, y, 1, 0);
                            }
                            (false, false) => {}
                        }
                        self.input_state.prev_btn_touch = down;
                        self.input_state.pointer_dirty = false;
                    }
                    self.input_state.mt_seen = false;
                }
                _ => {}
            }
        }
    }
}

fn map_panel_evdev_key(code: u16) -> u32 {
    if code == KEY_POWER {
        // KeyCode::Escape index or raw code fallback; apps can also read raw MCU frames directly.
        return 0;
    }
    u32::from(code)
}

fn map_hal_format(fmt: u32) -> Option<(MaliFormat, u16, u32)> {
    match fmt {
        format::RGBA8 => Some((MaliFormat::Rgba8Unorm, swizzle::RGBA, 4)),
        format::BGRA8 => Some((MaliFormat::Rgba8Unorm, swizzle::BGRA, 4)),
        format::R8 => Some((MaliFormat::R8Unorm, swizzle::R001, 1)),
        format::RG8 => Some((MaliFormat::Rg8Unorm, swizzle::RG01, 2)),
        format::RGBA32F => Some((MaliFormat::Rgba32F, swizzle::RGBA, 16)),
        format::DEPTH32F | format::R32F => Some((MaliFormat::R32F, swizzle::R001, 4)),
        format::R32UINT => Some((MaliFormat::R32Uint, swizzle::R001, 4)),
        _ => None,
    }
}

fn swizzle_for_lanes(lanes: u8) -> u16 {
    match lanes {
        1 => swizzle::R001,
        2 => swizzle::RG01,
        3 => swizzle::RGB1,
        _ => swizzle::RGBA,
    }
}

fn build_viewport(pass_vp: [f32; 4], scissor: [f32; 4], rt_w: u32, rt_h: u32) -> Option<Viewport> {
    let fw = rt_w as f32;
    let fh = rt_h as f32;
    let (vx, vy, vw, vh) = if pass_vp[2] > 0.0 && pass_vp[3] > 0.0 && pass_vp.iter().all(|v| v.is_finite()) {
        (pass_vp[0], pass_vp[1], pass_vp[2], pass_vp[3])
    } else {
        (0.0, 0.0, fw, fh)
    };
    let clip_minx = vx.clamp(0.0, fw);
    let clip_miny = vy.clamp(0.0, fh);
    let clip_maxx = (vx + vw).clamp(clip_minx, fw);
    let clip_maxy = (vy + vh).clamp(clip_miny, fh);

    let (mut s_min_x, mut s_min_y, mut s_max_x, mut s_max_y) = (
        clip_minx.floor().clamp(0.0, (rt_w.saturating_sub(1)) as f32) as u16,
        clip_miny.floor().clamp(0.0, (rt_h.saturating_sub(1)) as f32) as u16,
        (clip_maxx.ceil() as u32).saturating_sub(1).min(rt_w.saturating_sub(1)) as u16,
        (clip_maxy.ceil() as u32).saturating_sub(1).min(rt_h.saturating_sub(1)) as u16,
    );

    if scissor.iter().all(|v| v.is_finite()) {
        let sx0 = scissor[0].max(0.0).floor() as u32;
        let sy0 = scissor[1].max(0.0).floor() as u32;
        let sx1 = (scissor[0] + scissor[2]).max(0.0).ceil() as u32;
        let sy1 = (scissor[1] + scissor[3]).max(0.0).ceil() as u32;
        if sx1 <= sx0 || sy1 <= sy0 || sx0 >= rt_w || sy0 >= rt_h {
            return None;
        }
        s_min_x = s_min_x.max(sx0.min(rt_w - 1) as u16);
        s_min_y = s_min_y.max(sy0.min(rt_h - 1) as u16);
        s_max_x = s_max_x.min(sx1.saturating_sub(1).min(rt_w - 1) as u16);
        s_max_y = s_max_y.min(sy1.saturating_sub(1).min(rt_h - 1) as u16);
        if s_min_x > s_max_x || s_min_y > s_max_y {
            return None;
        }
    }

    Some(Viewport {
        clip_minx,
        clip_miny,
        clip_maxx,
        clip_maxy,
        clip_minz: 0.0,
        clip_maxz: 1.0,
        scissor_min_x: s_min_x,
        scissor_min_y: s_min_y,
        scissor_max_x: s_max_x,
        scissor_max_y: s_max_y,
    })
}

impl<A: GpuAlloc + Send, I: InputPoller> MaliBackend<A, I> {
    fn allocate_texture(&mut self, head: usize, t: &mut TextureObj) -> Result<MaliTex, String> {
        let Some((mali_format, swiz, bpp)) = map_hal_format(t.format) else {
            return Err(format!("MaliBackend: unsupported texture format {}", format::name(t.format)));
        };
        let w = t.w.max(1);
        let h = t.h.max(1);
        if w > 4096 || h > 4096 {
            return Err(format!("MaliBackend: texture {w}x{h} exceeds 4096 limit"));
        }
        let stride = (w * bpp).next_multiple_of(16);
        let alloc_bytes = ((stride as usize) * (h as usize)).max(PAGE_SIZE);
        let buf = self.alloc
            .alloc_pages(alloc_bytes)
            .ok_or("MaliBackend: texture DMA allocation failed")?;
        self.transfers[head].maps.push((buf, MapFlags::GPU_CACHED_RW));
        t.bytes = buf.len as u64;
        Ok(MaliTex { w, h, format: t.format, mali_format, swizzle: swiz, bpp, stride, buf })
    }
}

impl<A: GpuAlloc + Send, I: InputPoller> Gpu for MaliBackend<A,I>
{
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
        let head = self.head_of(s.id).index();
        let tex = self.allocate_texture(head, t)?;
        if let Some(old) = self.textures.insert((s.id, id), tex) {
            self.transfers[head].retire_bufs.push(old.buf);
        }
        Ok(())
    }

    fn texture_update(
        &mut self,
        s: &mut Session,
        id: Id,
        _t: &TextureObj,
        mip: u16,
        rect: [u32; 4],
        layer: u32,
        data: &[u8],
    ) {
        if mip != 0 || layer != 0 {
            return;
        }
        let Some(tex) = self.textures.get(&(s.id, id)) else { return };
        let [rx, ry, rw, rh] = rect;
        if rw == 0 || rh == 0 || rx > tex.w || ry > tex.h || rw > tex.w - rx || rh > tex.h - ry {
            return;
        }
        let row_bytes = (rw * tex.bpp) as usize;
        if data.len() < row_bytes * (rh as usize) {
            return;
        }
        let buf = tex.buf;
        let stride = tex.stride as usize;
        let x_off = (rx * tex.bpp) as usize;
        let dst = ry as usize * stride + x_off;
        let bytes = &data[..row_bytes * rh as usize];
        let head = self.head_of(s.id).index();
        self.transfers[head].upload(buf, dst, stride, row_bytes, bytes);
    }

    fn texture_destroy(&mut self, sid: u32, id: Id) {
        if let Some(tex) = self.textures.remove(&(sid, id)) {
            let head = self.head_of(sid).index();
            self.transfers[head].retire_bufs.push(tex.buf);
        }
    }

    fn texture_readback(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32; 4]) {
        let incarnation = self.incarnation(s.id);
        let Some(tex) = self.read_texture(s, id) else {
            s.events.readback(req, readback::FAILED, rect, None);
            return;
        };
        let [x, y, w, h] = rect;
        if x >= tex.w || y >= tex.h || w == 0 || h == 0 || self.shared.gpu_wedged.load(Ordering::Acquire) {
            s.events.readback(req, readback::FAILED, rect, None);
            return;
        }
        let rect = [x, y, w.min(tex.w - x), h.min(tex.h - y)];
        let image = tex.read_image();
        let head = self.head_of(s.id);
        self.queue_read(head, ReadSource::Texture(image), rect, ReadReply::Session { sid: s.id, incarnation, req });
    }

    fn texture_share(&mut self, s: &mut Session, id: Id) {
        let handle = self
            .textures
            .get(&(s.id, id))
            .map_or(0, |t| t.buf.gpu_va());
        s.events.texture_shared(id, handle);
    }

    fn texture_import(&mut self, _s: &mut Session, _id: Id, _handle: u64, _kind: u32) -> Option<TextureObj> {
        None
    }

    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String> {
        let head = self.head_of(s.id).index();
        let kind = b.kind & buffer_kind::KIND_MASK;
        let size = b.size;
        let entry = if kind == buffer_kind::UNIFORM {
            MaliBuf { size, buf: None, cpu: Some(vec![0u8; size as usize]) }
        } else {
            let alloc_len = (size as usize).max(PAGE_SIZE);
            let gpu_buf = self.alloc
                .alloc_pages(alloc_len)
                .ok_or("MaliBackend: buffer DMA allocation failed")?;
            let flags = if kind == buffer_kind::STORAGE {
                MapFlags::GPU_CACHED_RW
            } else {
                MapFlags::GPU_CACHED_RO
            };
            self.transfers[head].maps.push((gpu_buf,flags));
            b.bytes = gpu_buf.len as u64;
            let cpu_shadow = if kind == buffer_kind::VERTEX || kind == buffer_kind::INDEX {
                None
            } else {
                Some(vec![0u8; size as usize])
            };
            MaliBuf { size, buf: Some(gpu_buf), cpu: cpu_shadow }
        };
        if let Some(old) = self.buffers.insert((s.id, id), entry) {
            if let Some(buf) = old.buf {
                self.transfers[head].retire_bufs.push(buf);
            }
        }
        Ok(())
    }

    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, _b: &mut BufferObj, parts: BufferParts<'_>) {
        let head = self.head_of(s.id).index();
        let Some(entry) = self.buffers.get_mut(&(s.id, id)) else { return };
        // SAFETY: `parts` borrows caller memory valid for this `hal_submit` call.
        for (off, slice) in unsafe { parts.iter() } {
            let off = off as usize;
            if let Some(cpu) = entry.cpu.as_mut() {
                if let Some(dst) = cpu.get_mut(off..off.saturating_add(slice.len())) {
                    dst.copy_from_slice(slice);
                }
            }
            if let Some(gpu_buf) = entry.buf {
                if off.saturating_add(slice.len()) <= entry.size as usize {
                    self.transfers[head].upload(gpu_buf,off,slice.len(),slice.len(),slice);
                }
            }
        }
    }

    fn buffer_destroy(&mut self, sid: u32, id: Id) {
        if let Some(old) = self.buffers.remove(&(sid, id)) {
            if let Some(buf) = old.buf {
                let head = self.head_of(sid).index();
                self.transfers[head].retire_bufs.push(buf);
            }
        }
    }

    fn buffer_evictable(&mut self, _sid: u32, _id: Id) {}

    fn pipeline_create(
        &mut self,
        s: &mut Session,
        id: Id,
        dialect: u32,
        blob: &PipelineBlob,
        _attr: Attr,
    ) -> PipeStatus {
        if dialect != dialect::MIDGARD {
            return PipeStatus::Failed(format!("MaliBackend expects dialect::MIDGARD, got {dialect}"));
        }
        let bin = match MaliDrawBinary::decode(blob.code) {
            Ok(b) => b,
            Err(e) => return PipeStatus::Failed(format!("MKPMAL1 decode failed: {e}")),
        };
        if blob.desc.outputs & !1 != 0 {
            return PipeStatus::Failed("MKPMAL1 exports only color output 0".into());
        }
        let vertex_textures = match MaliPipe::vertex_textures(bin.vertex.first_tag, &bin.vertex.code_bytes, bin.textures.len()) {
            Ok(mask) => mask,
            Err(e) => return PipeStatus::Failed(e),
        };
        if blob.render_state.is_some_and(|state| state.state_flags &
            (render_state_flags::STENCIL_TEST | render_state_flags::DEPTH_WRITE) != 0) {
            return PipeStatus::Failed("Midgard depth/stencil writeback is unavailable".into());
        }
        let rgba = match rgba_writeout(bin.fragment.first_tag, &bin.fragment.code_bytes) {
            Ok(code) => code,
            Err(e) => return PipeStatus::Failed(e),
        };
        let vs_len = bin.vertex.code_bytes.len().max(PAGE_SIZE);
        let rgba_offset = bin.fragment.code_bytes.len();
        let fs_len = (rgba_offset + rgba.len()).max(PAGE_SIZE);
        let Some(vs_buf) = self.alloc.alloc_pages(vs_len) else {
            return PipeStatus::Failed("MaliBackend: vertex shader DMA OOM".into());
        };
        let Some(fs_buf) = self.alloc.alloc_pages(fs_len) else {
            self.alloc.free_gpu(vs_buf);
            return PipeStatus::Failed("MaliBackend: fragment shader DMA OOM".into());
        };
        self.alloc.write_buf(&vs_buf, 0, &bin.vertex.code_bytes);
        self.alloc.write_buf(&fs_buf, 0, &bin.fragment.code_bytes);
        self.alloc.write_buf(&fs_buf, rgba_offset, &rgba);
        let head = self.head_of(s.id).index();
        self.transfers[head].maps.extend([(vs_buf,MapFlags::SHADER_RX),(fs_buf,MapFlags::SHADER_RX)]);

        let vs_stage = MaliStageCode {
            code_va: vs_buf.gpu_va(),
            first_tag: bin.vertex.first_tag as u8,
            work_reg_count: bin.vertex.work_reg_count,
            uniform_reg_count: bin.vertex.uniform_reg_count,
            uses_discard: false,
            reads_fragcoord: false,
        };
        let fs_stage = MaliStageCode {
            code_va: fs_buf.gpu_va(),
            first_tag: bin.fragment.first_tag as u8,
            work_reg_count: bin.fragment.work_reg_count,
            uniform_reg_count: bin.fragment.uniform_reg_count,
            uses_discard: bin.fragment.uses_discard,
            reads_fragcoord: bin.fragment.reads_fragcoord,
        };
        let mut base_attr_meta = Vec::new();
        let inst_attr_start = usize::from(bin.geometry_words).div_ceil(4);
        for (index,words) in [(0,bin.geometry_words),(1,bin.instance_words)] {
            for word in (0..words).step_by(4) {
                let lanes = (words-word).min(4) as u8;
                base_attr_meta.push(AttributeMeta::new(index,MaliFormat::f32_lanes(lanes),swizzle_for_lanes(lanes),u32::from(word)*4));
            }
        }
        let copies = bin.bank_copies();
        // Explicit `f16` varyings (`MaliVarying::is_f16`, written as `f16`/`vecNh` in the
        // shader) get the `R16F..Rgba16F` formats; `byte_offset` and the stride come from the
        // binary's layout (f32 varyings first, then f16, stride rounded up to 4 bytes).
        let vary_meta: Vec<AttributeMeta> = bin
            .varyings
            .iter()
            .map(|v| {
                let swizzle = swizzle_for_lanes(v.lanes);
                AttributeMeta::new(1, MaliFormat::lanes_for(v.lanes, v.is_f16), swizzle, v.byte_offset)
            })
            .collect();
        let varying_stride = bin.varying_stride_bytes();
        let samplers: Vec<Sampler> = bin
            .textures
            .iter()
            .map(|t| Sampler::new(t.filter, t.wrap, t.wrap))
            .collect();

        if let Some(old) = self.pipelines.insert(
            (s.id, id),
            MaliPipe {
                bin,
                copies, base_attr_meta, inst_attr_start,
                vs_buf,
                fs_buf,
                vs_stage,
                fs_stage,
                vary_meta,
                varying_stride,
                blend_flags: blob.desc.blend,
                render_state: blob.render_state,
                vertex_textures,
                samplers,
            },
        ) {
            self.transfers[head].retire_bufs.extend([old.vs_buf, old.fs_buf]);
        }
        PipeStatus::Ready
    }

    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        if let Some(old) = self.pipelines.remove(&(sid, id)) {
            let head = self.head_of(sid).index();
            self.transfers[head].retire_bufs.extend([old.vs_buf, old.fs_buf]);
        }
        false
    }

    fn frame(
        &mut self,
        s: &mut Session,
        sid: u32,
        target: Id,
        kind: u32,
        packet: u32,
        view: &CmdView,
        now: u64,
    ) -> Option<SubmittedFrame> {
        let pkt = view.frames.get(packet as usize)?;
        let passes_start = pkt.passes.off as usize;
        let passes_end = passes_start.checked_add(pkt.passes.len as usize)?;
        let passes = view.passes.get(passes_start..passes_end)?;
        let uniform_stream = exec::packet_uniforms(view, pkt)?;

        let frame = pkt.frame;
        s.frame = frame;
        if self.shared.gpu_wedged.load(Ordering::Acquire) { return None; }
        let head = self.head_of(sid);
        // The desktop has no host overlay plane.
        if head == Head::Desktop && kind & target::OVERLAY != 0 { return None; }
        let embedded = (kind & !target::FLAGS == target::WINDOW)
            .then(|| s.windows.get(sid, target).ok()?.val.embedded).flatten()
            .filter(|_| passes.iter().any(|p| p.kind == pass_kind::DRAW && p.color.iter().all(Id::is_none)));
        let child = if let Some(em) = embedded {
            match self.acquire_child(s, target, em.tex) {
                Ok(back) => Some((em.tex, back)),
                Err(err) => {
                    eprintln!("[hal-mali] embedded target {target:?}: {err}");
                    return None;
                }
            }
        } else { None };
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % FRAME_SLOTS;
        let mut out = self.free_slots[slot].pop().unwrap_or_default();
        out.slot = slot as u8;
        out.sid = sid;
        out.incarnation = self.incarnation(sid);
        out.lifetime = Arc::downgrade(&self.session_incarnations[&sid]);
        out.frame = frame;
        out.target = target;
        out.kind = kind;
        out.child = child;
        out.head = head;
        let window_target = match head {
            Head::Panel => self.fb[0],
            Head::Desktop => {
                let [width, height] = self.desktop.as_ref().map_or(desktop::DESKTOP_DEFAULT, |d| d.size);
                out.desktop_size = [width, height];
                // Only its size and format matter here: the worker picks the desktop buffer.
                FbTarget { buf: GpuBuf { va: 0, pa: 0, len: 0 }, width, height, stride_bytes: width * 4,
                    format: ColorTargetFormat::Bgra8888Linear, owned: false }
            }
        };
        out.panel = if kind & target::OVERLAY != 0 {
            let dpi = s.window_dpi(target);
            s.windows.get(sid, target).ok().and_then(|w| w.val.overlay.as_ref()).map(|panel| {
                let [x, y, w, h] = panel.rect;
                [(x * dpi).floor() as u32, (y * dpi).floor() as u32,
                 (((x + w) * dpi).ceil() as u32).min(self.fb[0].width),
                 (((y + h) * dpi).ceil() as u32).min(self.fb[0].height)]
            })
        } else { None };
        std::mem::swap(&mut self.transfers[head.index()], &mut out.transfers);
        let mut deps = Vec::new();
        let mut total_draws_in_frame = 0;

        let mut wrote_child = false;
        'passes: for pass in passes {
            if pass.kind != pass_kind::DRAW {
                continue;
            }
            let drawable = pass.color.iter().all(Id::is_none);
            let window = drawable && out.child.is_none();
            if window && !drives_head(s) {
                // An embedded session never falls back to either scanout.
                s.bad();
                continue;
            }
            let (fb, load_source) = if window {
                (window_target, None)
            } else if drawable {
                let Some(fb) = out.child.as_ref().and_then(|(_, back)| back.color_target()) else {
                    s.bad();
                    continue;
                };
                let prior = if wrote_child { Some(fb) } else { self.children[&(sid, target.index)].latest };
                (fb, prior)
            } else {
                let cid = pass.color[0];
                let Some(tex) = self.textures.get(&(sid, cid)) else {
                    s.stale();
                    continue;
                };
                s.ledger.touch(Kind::Texture, cid.index, cid.gen, frame, now);
                let Some(fb) = tex.color_target() else {
                    s.bad();
                    continue;
                };
                (fb, Some(fb))
            };

            if !pass.color_extra.is_empty() || pass.layer != [0; 4] || pass.color_mip != [0; 4] {
                s.bad();
                continue;
            }
            let color_start = out.extra_colors.len();
            for (i, &id) in pass.color.iter().enumerate().skip(1) {
                if id.is_none() { continue; }
                let Some(rt) = self.textures.get(&(sid, id)).and_then(MaliTex::color_target) else {
                    s.stale();
                    continue 'passes;
                };
                if (rt.width, rt.height) != (fb.width, fb.height) || pass.color[..i].contains(&id) {
                    s.bad();
                    continue 'passes;
                }
                // A shader can only export RT0. Unwritten LOAD attachments are
                // already preserved and need neither a reload nor writeback.
                if pass.load[i] == pass_load::CLEAR {
                    s.ledger.touch(Kind::Texture, id.index, id.gen, frame, now);
                    out.extra_colors.push(MfbdColorTarget::new_linear(rt.buf.gpu_va(), rt.stride_bytes,
                        rt.format, Some(pass.clear[i])));
                }
            }
            let extra_colors = color_start..out.extra_colors.len();
            let depth = !pass.depth.is_none();
            if depth {
                let Some(z) = self.textures.get(&(sid, pass.depth)) else {
                    s.stale();
                    continue;
                };
                // The in-tile depth clear can feed read-only comparisons. A
                // stored depth image requires a separate Z/S writeback record.
                if z.format != format::DEPTH32F || (z.w, z.h) != (fb.width, fb.height)
                    || pass.load[4] != pass_load::CLEAR || pass.depth_layer != 0 || pass.depth_mip != 0
                {
                    s.bad();
                    continue;
                }
                s.ledger.touch(Kind::Texture, pass.depth.index, pass.depth.gen, frame, now);
            }
            let clear_depth = if depth { pass.clear_depth } else { 1.0 };
            let clear_stencil = if depth && pass.effective_stencil_load() == pass_load::CLEAR {
                pass.clear_stencil as u8
            } else { 0 };
            let clear_rgba = (pass.load[0] == pass_load::CLEAR).then_some(pass.clear[0]);
            let Some(pass_uni) = exec::uniform_slice(uniform_stream, pass.uniforms, UNIFORM_ALIGN) else {
                s.bad();
                continue;
            };

            let draws_start = pass.draws.off as usize;
            let Some(draws_end) = draws_start.checked_add(pass.draws.len as usize) else {
                s.bad();
                continue;
            };
            let Some(pass_draws) = view.draws.get(draws_start..draws_end) else {
                s.bad();
                continue;
            };

            let first_draw = out.draws.len();
            let reload = if pass.load[0] == pass_load::LOAD && (!pass_draws.is_empty() || !extra_colors.is_empty()) {
                match self.append_reload(&mut out, fb) {
                    Ok(index) => Some(index),
                    Err(err) => {
                        eprintln!("[hal-mali] cannot reload color: {err}");
                        s.bad();
                        continue;
                    }
                }
            } else { None };
            let mut vertex_reads_previous = false;
            for d in pass_draws {
                let Some(pipe) = self.pipelines.get(&(sid, d.pipeline)) else {
                    s.stats.skipped_draws += 1;
                    continue;
                };
                let Some(vb) = self.buffers.get(&(sid, d.vb)).and_then(|b| b.buf.map(|g| (b.size, g))) else {
                    s.stats.skipped_draws += 1;
                    continue;
                };

                // Resolve uniform blocks for `cbuf0`.
                let mut blocks: [&[u8]; block::COUNT] = [&[]; block::COUNT];
                blocks[usize::from(block::PASS)] = pass_uni;
                let mut uni_ok = true;
                for slot in 0..4 {
                    match exec::uniform_slice(uniform_stream, d.uniforms[slot], UNIFORM_ALIGN) {
                        Some(slice) => blocks[1 + slot] = slice,
                        None => {
                            uni_ok = false;
                            break;
                        }
                    }
                }
                if !uni_ok {
                    s.bad();
                    s.stats.skipped_draws += 1;
                    continue;
                }
                for (i, &uid) in d.ubufs.iter().enumerate() {
                    if !uid.is_none() {
                        if let Some(cpu) = self.buffers.get(&(sid, uid)).and_then(|b| b.cpu.as_deref()) {
                            blocks[usize::from(block::UBUF0) + i] = cpu;
                        }
                    }
                }

                // Resolve textures (supporting both session-owned textures and lent HOST font atlases).
                let tex_start = out.textures.len();
                out.tex_sizes.clear();
                for (i, pt) in pipe.bin.textures.iter().enumerate() {
                    let tid = buffers::id_at(view.arena,d.tex,pt.slot as usize);
                    let tex = if tid.is_none() {
                        &self.dummy_tex
                    } else {
                        match exec::lent_state(s, sid, tid) {
                            LentState::Own => {
                                s.ledger.touch(Kind::Texture, tid.index, tid.gen, frame, now);
                                self.textures.get(&(sid, tid)).unwrap_or(&self.dummy_tex)
                            }
                            LentState::Lent(lref) => {
                                deps.push(lref);
                                self.textures
                                    .get(&(lref.child, lref.tex))
                                    .unwrap_or(&self.dummy_tex)
                            }
                            LentState::Dead => &self.dummy_tex,
                        }
                    };
                    if pipe.vertex_textures & (1 << i) != 0 && !vertex_reads_previous {
                        vertex_reads_previous = out.passes.last()
                            .is_some_and(|p| p.writes(&out.extra_colors, tex.buf.gpu_va()));
                    }
                    out.textures.push(Texture2d::new_linear(
                        tex.w as u16,
                        tex.h as u16,
                        tex.mali_format,
                        tex.swizzle,
                        tex.buf.gpu_va(),
                        tex.stride,
                    ));
                    out.tex_sizes.push([tex.w as f32, tex.h as f32]);
                }

                // Viewport & scissor clipping (needed early to populate `cbuf0[0..32]` viewport transform!).
                let Some(vp) = build_viewport(pass.viewport, d.scissor, fb.width, fb.height) else {
                    continue;
                };

                // Pack `cbuf0` into the 256-byte aligned GPU uniform arena.
                let bank_off = out.cbuf_shadow.len().next_multiple_of(UBO_ALIGN);
                let bank_len = pipe.bin.cbuf0_bytes as usize;
                let aligned_len = bank_len.next_multiple_of(16);
                out.cbuf_shadow.resize(bank_off+aligned_len,0);
                let bank = &mut out.cbuf_shadow[bank_off..bank_off+bank_len];
                if pipe.pack_uniforms(bank, &blocks, &out.tex_sizes).is_none() {
                    s.stats.skipped_draws += 1;
                    continue;
                }
                if bank.len() >= 32 {
                    let vp_w = vp.clip_maxx - vp.clip_minx;
                    let vp_h = vp.clip_maxy - vp.clip_miny;
                    let vp_z = vp.clip_maxz - vp.clip_minz;
                    let vp_words: [f32; 8] = [
                        vp_w * 0.5,
                        -vp_h * 0.5,
                        vp_z * 0.5,
                        0.0,
                        vp.clip_minx + vp_w * 0.5,
                        vp.clip_miny + vp_h * 0.5,
                        vp.clip_minz + vp_z * 0.5,
                        0.0,
                    ];
                    for (i, w) in vp_words.iter().enumerate() {
                        bank[i * 4..i * 4 + 4].copy_from_slice(&w.to_bits().to_le_bytes());
                    }
                }
                let vs_stage = pipe.vs_stage;
                let fs_stage = fragment_stage(pipe.fs_stage, pipe.bin.fragment.code_bytes.len(), fb.format);
                let Some((draw_mode, raster)) = pipe.raster(d, depth, fb.format) else {
                    s.bad();
                    s.stats.skipped_draws += 1;
                    continue;
                };
                if depth && d.flags & Draw::DEPTH_WRITE != 0 && !DEPTH_WRITE_DROPPED.swap(true, Ordering::Relaxed) {
                    eprintln!("[hal-mali] depth writes are not stored: depth-tested draws compare against the pass clear");
                }
                let varying_stride = pipe.varying_stride;
                let blend_flags = pipe.blend_flags;
                let geom_words = u32::from(pipe.bin.geometry_words);
                let inst_words = u32::from(pipe.bin.instance_words);
                let ubo_start = out.ubos.len();
                if pipe.bin.vertex.ubo_count > 0 || pipe.bin.fragment.ubo_count > 0 {
                    out.ubos.push((bank_off as u64,aligned_len));
                }
                let ubos = ubo_start..out.ubos.len();
                let textures = tex_start..out.textures.len();
                let samplers = append(&mut out.samplers,&pipe.samplers);
                let vary_meta = append(&mut out.vary_meta,&pipe.vary_meta);
                let metas = if inst_words == 0 { &pipe.base_attr_meta[..pipe.inst_attr_start] } else { &pipe.base_attr_meta };
                let attr_meta = append(&mut out.attr_meta,metas);

                // Geometry & index buffer setup.
                let geom_stride = geom_words * 4;
                let inst_stride = inst_words * 4;
                let (vertex_count, draw_start, index_buf) = if d.flags & Draw::NON_INDEXED == 0 && !d.ib.is_none() {
                    let Some(ib_gpu) = self.buffers.get(&(sid, d.ib)).and_then(|b| b.buf) else {
                        s.stats.skipped_draws += 1;
                        continue;
                    };
                    let idx_count = d.index[1];
                    if idx_count == 0 {
                        continue;
                    }
                    let (idx_ty, elem_bytes) = if d.flags & Draw::INDEX_U32 != 0 {
                        (IndexType::Uint32, 4u64)
                    } else {
                        (IndexType::Uint16, 2u64)
                    };
                    let idx_va = ib_gpu.gpu_va() + u64::from(d.index[0]) * elem_bytes;
                    let vcount = if geom_stride > 0 {
                        ((vb.0 as u32) / geom_stride).max(1)
                    } else {
                        idx_count
                    };
                    (vcount, 0u32, Some((idx_va, idx_ty, idx_count)))
                } else {
                    let vcount = d.index[1];
                    if vcount == 0 {
                        continue;
                    }
                    (vcount, d.index[0], None)
                };

                // Blend mode.
                let blend = if d.flags & Draw::BLEND == 0 || blend_flags & pipeline_blend::RAW != 0 {
                    BlendMode::Opaque
                } else if blend_flags & pipeline_blend::ADD != 0 {
                    BlendMode::Additive
                } else {
                    BlendMode::PremultipliedAlpha
                };

                // Midgard invocation vertex shift (`ceil_log2(vertex_count)`), matching `pack_invocations`.
                let v_shift = makepad_os_mali::desc::instance_shift(vertex_count);

                // Instance runs.
                let runs = (d.inst_ranges.len == 0).then_some([d.inst.off, d.inst.count])
                    .into_iter().chain(buffers::read_pairs(view.arena, d.inst_ranges));
                let inst_gpu = if inst_words > 0 {
                    let Some(ig) = self.buffers.get(&(sid, d.inst.id)).and_then(|b| b.buf.map(|g| (b.size, g))) else {
                        s.stats.skipped_draws += 1;
                        continue;
                    };
                    Some(ig)
                } else {
                    None
                };

                // Touch ledger for pipeline & buffers.
                s.ledger.touch(Kind::Pipeline, d.pipeline.index, d.pipeline.gen, frame, now);
                for bid in [d.vb, d.ib, d.inst.id].into_iter().chain(d.ubufs) {
                    if !bid.is_none() && self.buffers.contains_key(&(sid, bid)) {
                        s.ledger.touch(Kind::Buffer, bid.index, bid.gen, frame, now);
                    }
                }

                let mut emitted_any = false;
                for [first_row, row_count] in runs {
                    let instances = if inst_words == 0 { row_count.max(1) } else { row_count };
                    if instances == 0 {
                        continue;
                    }
                    let mut attrs = [AttributeBuffer::linear(0, 0, 0); 2];
                    let mut staged_attr = None;
                    attrs[0] = if instances > 1 {
                        AttributeBuffer::modulus(vb.1.gpu_va(), geom_stride.max(4), vb.0 as u32, v_shift)
                    } else {
                        AttributeBuffer::linear(vb.1.gpu_va(), geom_stride.max(4), vb.0 as u32)
                    };
                    if let Some((inst_size, inst_buf)) = inst_gpu {
                        let byte_off = u64::from(first_row) * u64::from(inst_stride);
                        let bytes = u64::from(instances) * u64::from(inst_stride);
                        if byte_off + bytes > inst_size {
                            s.bad();
                            continue;
                        }
                        let raw = inst_buf.gpu_va() + byte_off;
                        let (elements, stride, size) = if (raw & 0x3F) != 0 || (inst_stride & 0xF) != 0 {
                            // Align all rows once per run in the frame's mapped upload arena.
                            let Some(cpu) = self.buffers.get(&(sid, d.inst.id)).and_then(|b| b.cpu.as_deref()) else {
                                s.bad();
                                continue;
                            };
                            let stride = inst_stride.next_multiple_of(16);
                            let Some(size) = stride.checked_mul(instances) else {
                                s.bad();
                                continue;
                            };
                            let start = out.cbuf_shadow.len().next_multiple_of(64);
                            out.cbuf_shadow.resize(start + size as usize, 0);
                            let source = &cpu[byte_off as usize..(byte_off + bytes) as usize];
                            let rows = source.chunks_exact(inst_stride as usize);
                            for (src, dst) in rows.zip(out.cbuf_shadow[start..].chunks_exact_mut(stride as usize)) {
                                dst[..src.len()].copy_from_slice(src);
                            }
                            staged_attr = Some((1, start));
                            (0, stride, size)
                        } else {
                            (raw, inst_stride, bytes as u32)
                        };
                        attrs[1] = if instances == 1 {
                            AttributeBuffer::linear(elements, 0, size)
                        } else {
                            AttributeBuffer::instanced_pot(elements, stride, size, v_shift)
                        };
                    }
                    out.draws.push(PreparedDraw {
                        vs_stage, fs_stage, draw_mode, raster, vertex_count, instance_count: instances,
                        draw_start, index_buf, attrs, attr_len: 1 + usize::from(inst_gpu.is_some()),
                        attr_meta: attr_meta.clone(), vary_meta: vary_meta.clone(), varying_stride,
                        staged_attr, textures:textures.clone(),samplers:samplers.clone(),
                        bank:bank_off, ubos:ubos.clone(), blend, viewport:vp,
                    });
                    emitted_any = true;
                }
                if emitted_any {
                    s.stats.draws += 1;
                    total_draws_in_frame += 1;
                }
            }

            if clear_rgba.is_none() && extra_colors.is_empty() && first_draw == out.draws.len() { continue; }
            out.window_drawn |= window;
            wrote_child |= drawable && !window;
            out.passes.push(PreparedPass {
                window, fb, load_source, reload, extra_colors, clear_depth, clear_stencil, vertex_reads_previous,
                clear: clear_rgba, draws: first_draw..out.draws.len(),
            });
        }

        s.stats.frames += 1;
        COUNTERS.frames.fetch_add(1,Ordering::Relaxed);
        COUNTERS.draws.fetch_add(total_draws_in_frame,Ordering::Relaxed);
        if let Some((_, back)) = &out.child {
            let surface = self.children.get_mut(&(sid, target.index)).expect("acquired embedded surface");
            if wrote_child {
                surface.latest = back.color_target();
            } else if let Some((_, unused)) = out.child.take() {
                surface.spare.push(unused);
            }
        }
        let window = out.window_drawn;
        let app_turn = head == Head::Panel && window && kind & target::OVERLAY == 0 && !self.handoff.get().is_retired_boot(sid);
        // HDMI-A-1 mirrors the panel until the desktop takes it.
        #[cfg(not(test))]
        let hdmi_turn = match head {
            Head::Panel => app_turn && self.desktop.is_none(),
            Head::Desktop => window && self.displays.hdmi_shows_desktop(),
        };
        #[cfg(not(test))]
        if hdmi_turn && self.displays.link.is_some() {
            if let Some(frame) = crate::dho900_bridge::hdmi_acquire() {
                match self.append_mirror(&mut out, frame.fb) {
                    Ok(()) => out.hdmi = Some(frame),
                    Err(err) => {
                        eprintln!("[hal-mali] HDMI mirror: {err}");
                        crate::dho900_bridge::hdmi_finish(frame, false);
                    }
                }
            }
        }
        if app_turn {
            self.retained_window = Some((sid, out.incarnation, target));
        }
        if let Some(desktop) = self.desktop.as_mut().filter(|d| window && d.sid == sid) {
            desktop.retained = Some((sid, out.incarnation, target));
        }
        self.enqueue_frame(out);
        if app_turn {
            if let (Some(p), Some(t)) = (self.pal_probes, self.telemetry) { p.stamp(t.on_ui_turn_end); }
        }
        Some(SubmittedFrame {deps,window})
    }

    fn completes_inline(&self) -> bool {
        false
    }

    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32) {
        let incarnation = self.incarnation(s.id);
        let Some((source, rect)) = self.window_source(s, window, incarnation) else {
            s.events.readback(req, readback::FAILED, [0; 4], None);
            return;
        };
        if self.shared.gpu_wedged.load(Ordering::Acquire) {
            s.events.readback(req, readback::FAILED, rect, None);
            return;
        }
        let head = self.head_of(s.id);
        self.queue_read(head, source, rect, ReadReply::Session { sid: s.id, incarnation, req });
    }

    fn overlays(&self) -> bool { true }

    fn window_overlay(&mut self, _s: &mut Session, id: Id, rect: Option<[f32; 4]>, _layer: Id, _now: u64) {
        if rect.is_none() { self.shared.enqueue(Head::Panel, Work::HideOverlay(id)); }
    }

    fn window_closed(&mut self, sid: u32, id: Id) {
        if sid == makepad_hal::session::HOST { self.shared.enqueue(Head::Panel, Work::HideOverlay(id)); }
        if self.retained_window.is_some_and(|(owner, _, target)| owner == sid && target == id) {
            self.retained_window = None;
        }
        if let Some(desktop) = self.desktop.as_mut().filter(|d| d.sid == sid) {
            desktop.windows.retain(|w| w.0 != id);
            if desktop.retained.is_some_and(|(_, _, target)| target == id) {
                desktop.retained = None;
            }
        }
        self.displays.window_closed(sid, id);
        if self.children.get(&(sid, id.index)).is_some_and(|c| c.window == id) {
            if let Some(child) = self.children.remove(&(sid, id.index)) {
                let head = self.head_of(sid).index();
                self.transfers[head].retire_bufs.extend(child.spare.into_iter().map(|t| t.buf));
                self.texture_destroy(sid, child.tex);
            }
        }
    }

    /// Notes root sessions' top-level windows for the display inventory and takes their
    /// display requests. The desktop's windows are placed here, full screen on its head, and
    /// its frame requests start its next beat.
    fn os(&mut self, sid: u32, cmd: exec::OsCmd) -> bool {
        let desktop = self.desktop.as_mut().filter(|d| d.sid == sid);
        match cmd {
            exec::OsCmd::WindowCreate { id, kind, parent, .. }
                if sid != makepad_hal::session::HOST && parent.is_none() && matches!(kind & 0xff, window_kind::NORMAL | window_kind::CHROMELESS) =>
            {
                self.displays.window_opened(sid, id);
                if let Some(desktop) = desktop {
                    desktop.windows.push((id, false));
                    desktop.geom_dirty = true;
                    return true;
                }
                // (a child domain's windows are embedded: they never come here)
                self.handoff.get().offer_foreground(sid);
                false
            }
            exec::OsCmd::WindowGeom { id, .. } if desktop.as_ref().is_some_and(|d| d.windows.iter().any(|w| w.0 == id)) => {
                // Desktop windows stay full screen: answer with the placement they have.
                if let Some(desktop) = desktop {
                    desktop.geom_dirty = true;
                }
                true
            }
            exec::OsCmd::FrameRequest { .. } if desktop.is_some() => {
                if let Some(desktop) = desktop {
                    desktop.requested = true;
                }
                true
            }
            #[cfg(target_os = "linux")]
            exec::OsCmd::DirectDisplay { req, command } => {
                self.displays.command(sid, req, command);
                true
            }
            _ => false,
        }
    }
}

impl<A: GpuAlloc + Send, I: InputPoller> Backend for MaliBackend<A, I> {
    /// Answers once every frame `session` queued so far is drawn: the head's queue is a FIFO,
    /// so the marker queued behind them answers then. The other head cannot delay it past
    /// the item the worker is running.
    fn frame_completion(&mut self, session: u32, notify: Arc<dyn Fn() + Send + Sync>) -> Result<Completion, String> {
        if self.shared.gpu_wedged.load(Ordering::Acquire) { return Err("the Mali GPU is wedged".into()); }
        let head = self.head_of(session);
        if self.head_in_flight[head.index()] == 0 && (head == Head::Desktop || self.offscreen_in_flight == 0) {
            notify();
            return Ok(Completion::done());
        }
        let (completion, reply) = CompletionReply::new(notify);
        self.shared.enqueue(head, Work::Completion(reply));
        Ok(completion)
    }

    fn info(&self) -> HalInfo {
        let mut info = HalInfo {
            backend: backend_id::MALI,
            dialect: dialect::MIDGARD,
            flags: info_flags::DIRECT_DISPLAY | info_flags::DISPLAY_CLOCK | info_flags::PREFER_SDF_TEXT,
            formats: (1 << format::RGBA8)
                | (1 << format::BGRA8)
                | (1 << format::R8)
                | (1 << format::RG8)
                | (1 << format::RGBA32F),
            msaa: 1,
            dpi: 1.0,
            max_texture: 4096,
            max_window: [self.fb[0].width, self.fb[0].height],
            max_buffer: 64 << 20,
            working_set: 128 << 20,
            vendor_id: 0x13b5,
            device_kind: device_kind::INTEGRATED,
            uniform_align: UNIFORM_ALIGN,
            ..Default::default()
        };
        info.set_device_name("ARM Mali-T860 MP4");
        info
    }

    /// The desktop's sessions draw windows up to the size of a 4K monitor; the panel's stay
    /// at the panel's size.
    fn session_info(&self, _world: &World, session: u32) -> Option<HalInfo> {
        (self.head_of(session) == Head::Desktop).then(|| HalInfo { max_window: [4096, 4096], ..self.info() })
    }

    fn submit(&mut self, world: &mut World, session: u32, view: &CmdView) {
        self.incarnation(session);
        self.collect(Some(world));
        exec::submit(self, world, session, view);
    }

    fn step(&mut self, world: &mut World, session: u32) {
        exec::step_timers(world, session);
        self.collect(Some(world));
        // The HAL clocks embedded windows. Only a root session drives its
        // head, and the panel alone drains the physical input.
        if !world.session(session).is_some_and(drives_head) { return }
        let desktop_turn = self.head_of(session) == Head::Desktop;
        if !desktop_turn {
            self.drain_input(world, session);
        }
        self.displays.step(world);
        let now = world.now();
        if desktop_turn {
            // (the sessions under the desktop are embedded: the HAL paces their frames)
            if self.desktop.as_ref().is_some_and(|d| d.sid == session) {
                self.step_desktop(world, now);
            }
            return;
        }
        if self.next_display_tick == 0 {
            self.next_display_tick = now.saturating_add(DISPLAY_PERIOD_NS);
        }
        if self.head_in_flight[Head::Panel.index()] == 0 && now >= self.next_display_tick {
            self.next_display_tick = now.saturating_add(DISPLAY_PERIOD_NS);
            let handoff = self.handoff.get();
            let retired = handoff.is_retired_boot(session);
            if !retired {
                frame_ready(world, session, now, self.next_display_tick);
            }
            if let Some(app_sid) = self.pending_app_session {
                if app_sid != session {
                    frame_ready(world, app_sid, now, self.next_display_tick);
                }
            }
            // While a foreground session covers the owner, both draw whichever turn takes the
            // tick: the covered one unseen, so what it serves (a scope's stream) stays live.
            let covered = handoff.covered();
            if covered != 0 {
                for sid in [covered, handoff.display_owner()] {
                    if sid != 0 && (sid != session || retired) {
                        frame_ready(world, sid, now, self.next_display_tick);
                    }
                }
            }
        }
        if let (Some(p), Some(t)) = (self.pal_probes, self.telemetry) { p.stamp(t.on_ui_turn_begin); }
    }

    fn next_due(&self, world: &World, session: u32) -> Option<u64> {
        let timer_due = exec::next_timer(world, session);
        let display_due = if self.head_of(session) == Head::Desktop {
            // Idle until the WM asks for a frame or a viewer's input waits.
            self.desktop.as_ref().filter(|d| d.sid == session).and_then(|desktop| {
                if self.remote.pending() || desktop.geom_dirty || desktop.mode_changed(self.displays.desktop_mode()) {
                    Some(world.now())
                } else {
                    (desktop.requested && self.head_in_flight[Head::Desktop.index()] == 0).then_some(desktop.next_tick)
                }
            })
        } else {
            let has_window = world.session(session).is_some_and(|s| drives_head(s)
                && s.windows.iter_of(session).next().is_some());
            (self.head_in_flight[Head::Panel.index()] == 0 && has_window && self.next_display_tick > 0).then_some(self.next_display_tick)
        };
        match (timer_due, display_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn window_pixels(&mut self, world: &mut World, session: u32, window: Option<Id>) -> Option<Pixels> {
        self.begin_window_read(world, session, window)?.wait(Duration::from_secs(5))
    }

    fn begin_window_read(&mut self, world: &mut World, session: u32, window: Option<Id>) -> Option<WindowRead> {
        if !drives_head(world.session(session)?) { self.collect(Some(world)); }
        let s = world.session(session)?;
        let window = window.or_else(|| s.windows.keys_of(session).into_iter().next())?;
        let (source, rect) = self.window_source(s, window, **self.session_incarnations.get(&session)?)?;
        let (reply, rx) = mpsc::sync_channel(1);
        let head = self.head_of(session);
        self.queue_read(head, source, rect, ReadReply::Host(reply));
        Some(WindowRead::Pending(rx))
    }

    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> {
        Some(self)
    }

    fn session_opened(&mut self, world: &mut World, session: u32) {
        self.open_incarnation(session);
        if self.open_desktop_session(world, session) {
            return;
        }
        if !world.session(session).is_some_and(drives_head) { return }
        if session != makepad_hal::session::HOST {
            let handoff = self.handoff.get();
            let boot_sid = handoff.boot_session();
            if boot_sid != 0 && session != boot_sid {
                // Keep display/input ownership on `boot_sid` until `app_sid` completes frame #1.
                self.pending_app_session = Some(session);
            } else if boot_sid != 0 || handoff.display_owner() == 0 {
                self.active_session = Some(session);
            }
            // Otherwise input stays with the display owner until this session claims the
            // display (`BootHandoff::offer_foreground`); a hidden one never does.
        }
    }

    fn session_closed(&mut self, world: &mut World, session: u32) {
        self.session_incarnations.remove(&session);
        self.displays.session_closed(session);
        if self.retained_window.is_some_and(|(sid, _, _)| sid == session) {
            self.retained_window = None;
        }
        // Events for this incarnation are now stale. FIFO retirements follow
        // every submitted user of these buffers, including parent samplers.
        self.collect(Some(world));
        let head = self.head_of(session);
        let pending = &mut self.transfers[head.index()];
        self.children.retain(|(owner, _), child| {
            if *owner == session {
                pending.retire_bufs.extend(child.spare.drain(..).map(|t| t.buf));
            }
            *owner != session
        });
        if self.pending_app_session == Some(session) {
            self.pending_app_session = None;
        }
        let back = self.handoff.get().on_session_closed(session);
        if self.active_session == Some(session) {
            let owner = self.handoff.get().display_owner();
            self.active_session = (owner != 0 && owner != session).then_some(owner);
        }
        if let Some(owner) = back {
            // The display still shows the closed session's last frame: the owner draws all of
            // its windows again, at once.
            let now = world.now();
            world.to_session(owner, |q| q.redraw(Id::NONE, false));
            frame_ready(world, owner, now, self.next_display_tick.max(now));
        }
        let pending = &mut self.transfers[head.index()];
        self.textures.retain(|(sid, _), t| {
            if *sid == session {
                pending.retire_bufs.push(t.buf);
            }
            *sid != session
        });
        self.buffers.retain(|(sid, _), b| {
            if *sid == session {
                pending.retire_bufs.extend(b.buf);
            }
            *sid != session
        });
        self.pipelines.retain(|(sid, _), p| {
            if *sid == session {
                pending.retire_bufs.extend([p.vs_buf, p.fs_buf]);
            }
            *sid != session
        });
        self.queue_transfers(head);
        self.close_desktop_session(session);
        exec::free_session(world, session);
    }

    fn before_exit(&mut self) {
        self.shutdown();
    }
}

fn drives_head(s: &Session) -> bool {
    s.parent == makepad_hal::session::HOST && !s.auxiliary
}

fn frame_ready(world: &mut World, sid: u32, now: u64, next: u64) {
    if let Some(s) = world.session_mut(sid) {
        s.events.set_time(now);
        for (win, entry) in s.windows.iter_of(sid) {
            if entry.val.kind & 0xff != window_kind::BADGE {
                s.events.frame_ready(win, next);
            }
        }
    }
}

impl<A: GpuAlloc + Send, I: InputPoller> MaliBackend<A, I> {
    fn shutdown(&mut self) {
        let Some(worker) = self.worker.take() else { return };
        self.drain_worker(None);
        self.queue_transfers(Head::Panel);
        self.queue_transfers(Head::Desktop);
        self.shared.work.lock().unwrap().shutdown = true;
        self.shared.cv.notify_one();
        worker.join().expect("Mali worker failed");
        if self.shared.gpu_wedged.load(Ordering::Acquire) {
            return;
        }
        for (_, child) in self.children.drain() {
            for t in child.spare {
                self.alloc.free_gpu(t.buf);
            }
        }
        for (_, t) in self.textures.drain() {
            self.alloc.free_gpu(t.buf);
        }
        for (_, b) in self.buffers.drain() {
            if let Some(buf) = b.buf {
                self.alloc.free_gpu(buf);
            }
        }
        for (_, p) in self.pipelines.drain() {
            self.alloc.free_gpu(p.vs_buf);
            self.alloc.free_gpu(p.fs_buf);
        }
        if let Some(reload) = self.reload_shaders.take() {
            self.alloc.free_gpu(reload.buf);
        }
        self.alloc.free_gpu(self.dummy_tex.buf);
    }
}
impl<A: GpuAlloc + Send, I: InputPoller> Drop for MaliBackend<A, I> {
    fn drop(&mut self) {
        self.shutdown();
    }
}


#[cfg(test)]
#[allow(dead_code)]
#[path = "perf_telemetry.rs"]
mod perf_telemetry_tests;

#[cfg(test)]
#[allow(dead_code)]
#[path = "dho900_cfg_mailbox.rs"]
mod dho900_cfg_mailbox_tests;

#[cfg(test)]
mod pal_clock_tests {
    use super::wait_with_futex;
    use std::cell::{Cell, RefCell};

    /// How the fake kernel answers a `futex_wait`.
    #[derive(Clone, Copy)]
    enum Sleep {
        /// Sleeps the whole timeout.
        Full,
        /// Wakes this many ns before the timeout.
        Early(u64),
        /// Refuses the sleep (-EINVAL) without sleeping.
        Refused,
    }

    /// `wait_with_futex` on a fake clock that moves `step` ns at every read. Returns the time
    /// waited and the sleeps' timeouts. The helper is given no way to yield: a `thread_yield`
    /// is not among what it can call.
    fn run(ns: u64, step: u64, sleep: Sleep) -> (u64, Vec<i64>) {
        let clock = Cell::new(1_000_000u64);
        let sleeps = RefCell::new(Vec::new());
        let start = clock.get();
        wait_with_futex(
            ns,
            || {
                clock.set(clock.get() + step);
                clock.get()
            },
            |_, expected, timeout_ns| {
                assert_eq!(expected, 0, "the sleep is on a word that stays 0");
                sleeps.borrow_mut().push(timeout_ns);
                match sleep {
                    Sleep::Full => clock.set(clock.get() + timeout_ns as u64),
                    Sleep::Early(by) => clock.set(clock.get() + (timeout_ns as u64).saturating_sub(by)),
                    Sleep::Refused => return -22,
                }
                -110
            },
        );
        (clock.get() - start, sleeps.into_inner())
    }

    #[test]
    fn test_pal_clock_wait_uses_futex_without_yield() {
        let (waited, sleeps) = run(10_000, 500, Sleep::Full);
        assert!(waited >= 10_000, "a short wait ended early: {waited} ns");
        assert!(sleeps.is_empty(), "a wait under 15 us must spin, not sleep: {sleeps:?}");

        let (waited, sleeps) = run(1_000_000, 500, Sleep::Full);
        assert!(waited >= 1_000_000, "a long wait ended early: {waited} ns");
        assert_eq!(sleeps.len(), 1, "a long wait sleeps once for what is left: {sleeps:?}");
        assert!(sleeps[0] > 990_000 && sleeps[0] <= 1_000_000, "the sleep covers the wait: {sleeps:?}");

        // Woken 14 us early: what is left is spun, not slept again.
        let (waited, sleeps) = run(100_000, 500, Sleep::Early(14_000));
        assert!(waited >= 100_000, "an early wake-up ended the wait early: {waited} ns");
        assert_eq!(sleeps.len(), 1, "under 15 us left must spin: {sleeps:?}");

        // A kernel that refuses the sleep: the wait spins on the clock and still ends on time.
        let (waited, sleeps) = run(100_000, 1_000, Sleep::Refused);
        assert!(waited >= 100_000, "a refused sleep ended the wait early: {waited} ns");
        assert!(!sleeps.is_empty() && sleeps.iter().all(|&t| t >= 15_000), "only 15 us and more is slept: {sleeps:?}");
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::*;
    use makepad_os_mali::mock::MockMaliHw;
    use makepad_os_mali_midgard::AluBundle;

    #[test]
    fn vertex_texture_dependencies_skip_derivatives_and_check_binding_indices() {
        let tex = makepad_os_mali_midgard::TexBundle {
            op: TexOp::Sample2dLod, vertex_stage: true, texture_idx: 63, sampler_idx: 1,
            in_reg: 28, out_reg: 28, in_swizzle: Swizzle::XYZW, out_swizzle: Swizzle::XYZW, out_mask4: 15,
        };
        let code = tex.encode(BundleTag::EndOfShader);
        assert_eq!(MaliPipe::vertex_textures(tex.tag(), &code, 64).unwrap(), 1u64 << 63);
        assert!(MaliPipe::vertex_textures(tex.tag(), &code, 63).is_err());
        let deriv = makepad_os_mali_midgard::TexBundle { op: TexOp::Dfdx, ..tex };
        let code = deriv.encode(BundleTag::EndOfShader);
        assert_eq!(MaliPipe::vertex_textures(deriv.tag(), &code, 0).unwrap(), 0);
    }

    #[test]
    fn depth_writing_ui_draws_compare_against_the_pass_clear() {
        let stage = makepad_os_mali_midgard::binary::MaliStageBinary { first_tag: BundleTag::EndOfShader, work_reg_count: 1,
            uniform_reg_count: 0, ubo_count: 0, uses_discard: false, reads_fragcoord: false, code_bytes: Vec::new() };
        let code = MaliStageCode { code_va: 0, first_tag: 1, work_reg_count: 1, uniform_reg_count: 0, uses_discard: false, reads_fragcoord: false };
        let none = GpuBuf { va: 0, pa: 0, len: 0 };
        let pipe = MaliPipe {
            bin: MaliDrawBinary { vertex: stage.clone(), fragment: stage, geometry_words: 0, instance_words: 0, geometry: Vec::new(),
                instance: Vec::new(), varyings: Vec::new(), cbuf0_bytes: 0, uniforms: Vec::new(), textures: Vec::new() },
            copies: Vec::new(), base_attr_meta: Vec::new(), inst_attr_start: 0, vs_buf: none, fs_buf: none, vs_stage: code,
            fs_stage: code, vary_meta: Vec::new(), varying_stride: 0, blend_flags: 0, render_state: None, vertex_textures: 0,
            samplers: Vec::new(),
        };
        // Widgets write depth by default, and a window pass carries a depth attachment.
        for (flags, compare) in [(Draw::DEPTH_WRITE, 3), (Draw::DEPTH_WRITE | Draw::DEPTH_GREATER, 4), (0, 3)] {
            let d = Draw { flags, ..Default::default() };
            let (_, raster) = pipe.raster(&d, true, ColorTargetFormat::Bgra8888Linear).expect("drawn with a depth attachment");
            assert_eq!(raster.depth_compare, compare);
            assert_eq!(pipe.raster(&d, false, ColorTargetFormat::Bgra8888Linear).unwrap().1.depth_compare, 7);
        }
    }

    #[test]
    fn compiler_writeout_matches_target_byte_order() {
        let mut fs = MirProg::default();
        let rgba = std::array::from_fn(|_| Some(fs.vreg()));
        fs.push(MirOp::LoadVaryVec4 {
            dsts: rgba, vary_index: 1, interp: VaryInterp::ScreenLinear, prec: MirPrecision::F32,
        });
        fs.push(MirOp::FragWriteOut { rgba });
        let shader = pack_program(&fs).unwrap();
        let specialized = rgba_writeout(shader.first_tag, &shader.code_bytes).unwrap();
        for (code, expected) in [(&shader.code_bytes, Swizzle::BGRA), (&specialized, Swizzle::XYZW)] {
            let bundles = decode_stream(shader.first_tag, code).unwrap();
            let [(_, _, Bundle::Ldst(load)), (_, _, Bundle::Alu(store))] = bundles.as_slice() else {
                panic!("unexpected varying copy program {bundles:?}");
            };
            let mov = store.vmul.unwrap();
            assert!(store.is_writeout());
            assert_eq!(load.op0.reg, mov.src2);
            for i in 0..4 {
                assert_eq!(load.op0.swizzle.lane(mov.swizzle2.lane(i)), expected.lane(i));
            }
        }
    }

    #[test]
    fn rgba_and_bgra_writeout_match_clears_and_preserve_half_selection() {
        let rgba = [1.0, 0.25, 0.0, 1.0];
        for original in [
            AluBundle::writeout_from(1, Swizzle::BGRA),
            AluBundle::writeout_from_f16(3, false, Swizzle::BGRA),
            AluBundle::writeout_from_f16(3, true, Swizzle::BGRA),
        ] {
            let bgra = original.encode(BundleTag::EndOfShader);
            let code = rgba_writeout(original.tag(), &bgra).unwrap();
            let (variant, end) = AluBundle::decode(original.tag(), &code).unwrap();
            assert_eq!(end, BundleTag::EndOfShader);
            let mut expected = original.clone();
            expected.vmul.as_mut().unwrap().swizzle2 = Swizzle::XYZW;
            assert_eq!(variant, expected);
            for (fmt, bundle) in [
                (ColorTargetFormat::Rgba8888Linear, variant),
                (ColorTargetFormat::Bgra8888Linear, original),
            ] {
                let sw = bundle.vmul.unwrap().swizzle2;
                let lanes = std::array::from_fn(|i| rgba[sw.lane(i as u8) as usize]);
                let rt = MfbdColorTarget::new_linear(0x1000, 64, fmt, Some(rgba));
                assert_eq!(rt.clear_color[0], makepad_os_mali::desc::pack_clear_rgba8(lanes));
            }
        }
        let allocated = AluBundle::writeout_from(4, Swizzle::lanes(3, 0, 2, 1));
        let code = rgba_writeout(allocated.tag(), &allocated.encode(BundleTag::EndOfShader)).unwrap();
        let (rgba, _) = AluBundle::decode(allocated.tag(), &code).unwrap();
        assert_eq!(rgba.vmul.unwrap().swizzle2, Swizzle::lanes(2, 0, 3, 1));
    }

    #[test]
    fn reload_quad_is_opaque_pixel_aligned_and_samples_the_target() {
        let (_, mut alloc) = MockMaliHw::new(1 << 16);
        let mut packet = FramePacketBuf::default();
        let reload = ReloadShaders::create(&mut alloc, &mut packet.transfers).unwrap();
        let fb = FbTarget {
            buf: alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap(), width: 15, height: 7,
            stride_bytes: 64, format: ColorTargetFormat::Rgba8888Linear, owned: true,
        };
        let index = reload.append(&mut packet, fb);
        let draw = &packet.draws[0];
        assert_eq!(draw.fs_stage.code_va, reload.fs.code_va + reload.rgba_offset as u64);
        assert_eq!(draw.draw_mode, DrawMode::TriangleStrip);
        assert_eq!(draw.vertex_count, 4);
        assert_eq!(draw.blend, BlendMode::Opaque);
        assert_eq!(packet.samplers[0].filter, FilterMode::Nearest);
        assert_eq!(packet.textures[index].payload_va, fb.buf.gpu_va());
        assert_eq!(packet.textures[index].row_stride, 64);
        assert_eq!(packet.textures[index].swizzle, swizzle::RGBA);
        assert_eq!(&packet.cbuf_shadow[96..100], &15f32.to_le_bytes());
        assert_eq!(&packet.cbuf_shadow[100..104], &7f32.to_le_bytes());
        let mut code = vec![0; reload.rgba_offset];
        alloc.read_buf(&reload.buf, (draw.fs_stage.code_va - reload.buf.gpu_va()) as usize, &mut code);
        let bundles = decode_stream(BundleTag::from_u8(draw.fs_stage.first_tag).unwrap(), &code).unwrap();
        assert!(bundles.iter().any(|(_, _, b)| matches!(b, Bundle::Tex(t) if t.op == TexOp::Sample2dImplicit)));
    }
}

#[cfg(test)]
mod hud_tests {
    use super::*;
    use makepad_os_mali::mock::{FakeClock, MockGpuAlloc, MockMaliHw};
    use rk3399_display::vop::{bits, reg};

    #[derive(Clone, Default)]
    struct SharedClock(Arc<FakeClock>);
    impl Clock for SharedClock {
        fn now_ns(&self) -> u64 { self.0.now_ns() }
        fn wait(&self, ns: u64) { self.0.wait(ns); }
    }

    #[derive(Clone, Default)]
    struct Panel(Arc<AtomicBool>, Arc<AtomicU32>, Arc<AtomicU32>);
    impl Mmio for Panel {
        fn r32(&self, off: u32) -> u32 {
            if off == reg::INTR_RAW_STATUS0 && self.0.load(Ordering::Acquire) { bits::INTR_FS } else { 0 }
        }
        fn w32(&self, off: u32, v: u32) {
            if off == reg::WIN2_MST0 { self.1.store(v, Ordering::Release); }
            if off == reg::WIN2_CTRL0 { self.2.store(v, Ordering::Release); }
            if off == reg::INTR_CLEAR0 && v & bits::INTR_FS != 0 { self.0.store(false,Ordering::Release); }
        }
        fn r8(&self, _:u32) -> u8 { unreachable!() }
        fn r16(&self, _:u32) -> u16 { unreachable!() }
        fn w8(&self, _:u32, _:u8) { unreachable!() }
        fn w16(&self, _:u32, _:u16) { unreachable!() }
    }

    #[derive(Clone)]
    struct CountAlloc {
        raw: MockGpuAlloc,
        targets: Arc<OnceLock<[u64;3]>>,
        read: Arc<AtomicUsize>,
        written: Arc<AtomicUsize>,
    }
    impl GpuAlloc for CountAlloc {
        fn alloc_gpu(&mut self, n:usize, align:usize) -> Option<GpuBuf> { self.raw.alloc_gpu(n,align) }
        fn free_gpu(&mut self, buf:GpuBuf) { self.raw.free_gpu(buf); }
        fn read_buf(&self, b:&GpuBuf, off:usize, dst:&mut [u8]) {
            if self.targets.get().is_some_and(|t| t.contains(&b.pa)) { self.read.fetch_add(dst.len(),Ordering::Relaxed); }
            self.raw.read_buf(b,off,dst);
        }
        fn write_buf(&mut self, b:&GpuBuf, off:usize, src:&[u8]) {
            if self.targets.get().is_some_and(|t| t.contains(&b.pa)) { self.written.fetch_add(src.len(),Ordering::Relaxed); }
            self.raw.write_buf(b,off,src);
        }
    }

    struct Rig<I: InputPoller = NoInput> {
        backend: MaliBackend<CountAlloc,I>,
        panel: Panel,
        clock: SharedClock,
        input: Arc<Mutex<JitHudInput>>,
        handoff: Arc<BootHandoff>,
    }
    impl Rig {
        fn new(mode:HudMode,w:u32,h:u32) -> Self {
            Self::with_input(mode,w,h,NoInput)
        }
    }
    impl<I: InputPoller> Rig<I> {
        fn with_input(mode:HudMode,w:u32,h:u32,input_source:I) -> Self {
            let (hw,raw) = MockMaliHw::new(4*1024*1024);
            let alloc = CountAlloc { raw,targets:Default::default(),read:Default::default(),written:Default::default() };
            let clock = SharedClock::default();
            let mut dev = MaliDevice::init(hw,&clock,alloc).unwrap();
            let stride = (w+8)*4;
            let buf = dev.alloc.alloc_gpu((stride*h) as usize,PAGE_SIZE).unwrap();
            let first = FbTarget { buf,width:w,height:h,stride_bytes:stride,format:ColorTargetFormat::Bgra8888Linear,owned:true };
            let panel = Panel::default();
            let handoff = Arc::new(BootHandoff::new());
            let input = Arc::new(Mutex::new(JitHudInput::default()));
            let probe = input.clone();
            let source = HudSource::Local { mode, probe:Some(Arc::new(move || *probe.lock().unwrap())) };
            let mut backend = MaliBackend::from_device_with_hud(dev,clock.clone(),input_source,first,
                |bus| VopPresenter::new(panel.clone(),bus),handoff.clone(),source).unwrap();
            backend.alloc.targets.set(backend.fb.map(|f| f.buf.pa)).unwrap();
            for (i,fb) in backend.fb.iter().enumerate() {
                let bg:Vec<u8> = (0..fb.stride_bytes*h).map(|p| (p as u8).wrapping_add(17*i as u8)).collect();
                backend.alloc.raw.write_buf(&fb.buf,0,&bg);
            }
            Self {backend,panel,clock,input,handoff}
        }
        fn queue_frame(&mut self,sid:u32) {
            let fb = self.backend.fb[0];
            let incarnation = self.backend.incarnation(sid);
            let lifetime = Arc::downgrade(&self.backend.session_incarnations[&sid]);
            let pkt = FramePacketBuf { sid, incarnation, lifetime, frame:1,window_drawn:true,
                passes:vec![PreparedPass { fb,window:true,vertex_reads_previous:false,load_source:None, extra_colors:0..0, reload:None, clear_depth:1.0, clear_stencil:0,clear:Some([0.3,0.2,0.4,1.]),draws:0..0 }],..Default::default() };
            self.backend.enqueue_frame(pkt);
        }
        fn frame(&mut self,sid:u32) {
            self.queue_frame(sid);
            self.backend.drain_worker(None);
        }
        fn bytes(&self,index:usize) -> Vec<u8> {
            let fb = self.backend.fb[index];
            let mut out = vec![0;(fb.height*fb.stride_bytes) as usize];
            self.backend.alloc.raw.read_buf(&fb.buf,0,&mut out);
            out
        }
        fn plane(&self) -> Vec<u32> {
            assert_ne!(self.panel.2.load(Ordering::Acquire) & bits::WIN_EN, 0);
            let bus = u64::from(self.panel.1.load(Ordering::Acquire));
            assert!(self.backend.fb.iter().all(|fb| fb.buf.pa != bus));
            let fb = self.backend.fb[0];
            let r = HudRect::top_right(fb.width, fb.height).unwrap();
            let stride = (r.w*4).next_multiple_of(16);
            let ram = self.backend.alloc.raw.ram.lock().unwrap();
            let mut pixels = Vec::new();
            for y in 0..r.h {
                for x in 0..r.w {
                    pixels.push(ram.read_u32_pa(bus+u64::from(y*stride+x*4)).unwrap());
                }
            }
            pixels
        }
        fn traffic(&self) -> (usize,usize) {
            (self.backend.alloc.read.load(Ordering::Acquire),self.backend.alloc.written.load(Ordering::Acquire))
        }
        fn stall(&self,n:u64) {
            *self.input.lock().unwrap() = JitHudInput { compiled_fns:n,ui_waiting:true,
                ui_stall_ns:100_000_000,..Default::default() };
        }
        fn tick(&self) {
            let shared = &self.backend.shared;
            let seq = shared.wake_hud();
            let queue = shared.work.lock().unwrap();
            let (guard,_) = shared.cv.wait_timeout_while(queue,Duration::from_secs(3),
                |_| shared.hud_ticks.load(Ordering::Acquire) < seq).unwrap();
            drop(guard);
            assert!(shared.hud_ticks.load(Ordering::Acquire) >= seq,"GPU worker did not acknowledge the idle tick");
        }
        fn latch(&self) {
            self.panel.0.store(true,Ordering::Release);
            self.tick();
        }
        fn fence(&self) {
            // A FIFO reply acknowledges a worker turn without advancing the panel.
            let (tx,rx) = mpsc::sync_channel(1);
            self.backend.shared.enqueue(Head::Panel, Work::Read { source:ReadSource::Window((u32::MAX,0,Id::NONE)),
                rect:[0,0,1,1],reply:ReadReply::Host(tx) });
            assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap().is_none());
        }
    }

    #[test]
    fn session_close_cancels_a_flip_waiting_for_frame_start() {
        let mut r = Rig::new(HudMode::AutoHide,320,80);
        let mut world = World::new();
        let splash = world.open(1);
        let app = world.open(2);
        r.handoff.set_boot_splash_session(splash);
        r.backend.session_opened(&mut world,splash);
        r.backend.session_opened(&mut world,app);
        r.frame(splash);
        r.frame(app);
        r.backend.session_closed(&mut world,app);
        r.panel.0.store(true,Ordering::Release);
        r.fence();
        assert_eq!(r.handoff.boot_session(),splash);
        assert_eq!(r.handoff.display_owner(),splash);
    }

    /// The beats and redraws queued for `sid`.
    fn queued_draws(world:&mut World,sid:u32) -> Vec<&'static str> {
        use makepad_hal::{EventStore,HalEvent};
        let mut store = EventStore::new(sid,256,1 << 14);
        let mut buf = store.buf();
        let n = world.session_mut(sid).unwrap().events.drain_into(&mut buf);
        store.reader(n,buf.arena_len).filter_map(|(_,e)| match e {
            HalEvent::FrameReady { .. } => Some("beat"),
            HalEvent::Redraw { .. } => Some("redraw"),
            _ => None,
        }).collect()
    }

    /// After the boot handoff a session's top-level window offers it the display: its first
    /// flipped frame takes the display and input, the owner it covers retires its frames but
    /// keeps its beats, and its close hands both back with a redraw. A session that opens no
    /// top-level window (a hidden lease's are embedded) takes neither.
    #[test]
    fn a_foreground_session_covers_the_owner_until_it_closes() {
        let mut r = Rig::with_input(HudMode::AutoHide,320,80,Script(VecDeque::new()));
        let mut world = World::new();
        let [splash,app,hidden,lease,second] = [1,2,3,4,5].map(|key| world.open(key));
        for sid in [app,lease,second] {
            let s = world.session_mut(sid).unwrap();
            assert!(s.windows.insert(sid,Id::new(1,1),sid,makepad_hal::session::WindowObj::default()).is_ok());
        }
        let window = exec::OsCmd::WindowCreate { id:Id::new(1,1),kind:window_kind::NORMAL,parent:Id::NONE,geom:[0.,0.,320.,80.] };
        let show = |r:&mut Rig<Script>,sid| {
            r.panel.0.store(true,Ordering::Release);
            r.fence();
            r.frame(sid);
        };
        let owners = |r:&Rig<Script>| (r.handoff.display_owner(),r.handoff.covered(),r.backend.active_session);
        r.handoff.set_boot_splash_session(splash);
        r.backend.session_opened(&mut world,splash);
        r.backend.session_opened(&mut world,app);
        r.frame(splash);
        show(&mut r,app);
        r.backend.session_closed(&mut world,splash);
        assert_eq!(r.handoff.boot_session(),0);
        assert_eq!(owners(&r),(app,0,Some(app)));

        r.backend.session_opened(&mut world,hidden);
        show(&mut r,hidden);
        assert!(r.handoff.is_retired_boot(hidden));
        r.backend.session_closed(&mut world,hidden);
        assert_eq!(owners(&r),(app,0,Some(app)),"a hidden session never takes the display");

        r.backend.session_opened(&mut world,lease);
        assert_eq!(owners(&r),(app,0,Some(app)),"input stays with the owner until the lease shows");
        assert!(!r.backend.os(lease,window.clone()));
        assert!(!r.handoff.is_retired_boot(lease));
        // The worker has committed the flip, but the HAL has yet to
        // collect DisplayHandoff. Even the covered app can drain this input.
        r.panel.0.store(true,Ordering::Release);
        r.fence();
        r.queue_frame(lease);
        r.fence();
        assert_eq!(owners(&r),(lease,app,Some(app)));
        r.backend.input.0.extend([
            VirtioInputEvent::new(EV_ABS,ABS_X,40),
            VirtioInputEvent::new(EV_ABS,ABS_Y,20),
            VirtioInputEvent::new(EV_KEY,BTN_TOUCH,1),
            VirtioInputEvent::new(EV_SYN,SYN_REPORT,0),
            VirtioInputEvent::new(EV_KEY,BTN_TOUCH,0),
            VirtioInputEvent::new(EV_SYN,SYN_REPORT,0),
        ]);
        r.backend.drain_input(&mut world,app);
        assert!(queued_input(&mut world,app).is_empty());
        assert_eq!(queued_input(&mut world,lease),["move 40 20","down 40 20","up 40 20"]);
        r.backend.drain_worker(None);
        assert_eq!(owners(&r),(lease,app,Some(lease)));
        assert!(r.handoff.is_retired_boot(app),"the covered owner's frames retire");
        queued_draws(&mut world,app);
        queued_draws(&mut world,lease);
        for turn in [lease,app] {
            r.backend.next_display_tick = 1;
            r.backend.step(&mut world,turn);
            assert_eq!(queued_draws(&mut world,app),["beat"],"the covered owner draws on ({turn})");
            assert_eq!(queued_draws(&mut world,lease),["beat"],"the foreground draws at full rate ({turn})");
        }

        // A second foreground covers the same owner, which alone comes back.
        r.backend.session_opened(&mut world,second);
        assert!(!r.backend.os(second,window));
        show(&mut r,second);
        assert_eq!(owners(&r),(second,app,Some(second)));
        r.backend.session_closed(&mut world,second);
        assert_eq!(owners(&r),(app,0,Some(app)));
        assert!(!r.handoff.is_retired_boot(app));
        assert_eq!(queued_draws(&mut world,app),["redraw","beat"]);
        r.backend.session_closed(&mut world,lease);
        assert_eq!(owners(&r),(app,0,Some(app)));
        assert_eq!(queued_draws(&mut world,app),Vec::<&str>::new());
        r.backend.session_closed(&mut world,app);
        assert_eq!(owners(&r),(0,0,None));
        r.fence();
    }

    #[test]
    fn embedded_front_changes_only_at_completion_and_late_buffers_retire_after_close() {
        let mut r = Rig::new(HudMode::AutoHide,320,80);
        let mut world = World::new();
        let sid = world.open(4);
        let b = &mut r.backend;
        b.session_opened(&mut world, sid);
        let incarnation = b.incarnation(sid);
        let target = Id::new(1,1);
        let tex = Id::new(2,1);
        let s = world.session_mut(sid).unwrap();
        let obj = TextureObj { format: format::RGBA8, w: 32, h: 16, depth: 1, mips: 1,
            usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 2048, imported: false, uploaded: 0, lent: None };
        assert!(s.textures.insert(sid, tex, sid, obj).is_ok());
        let packet = |t| FramePacketBuf { sid, incarnation, target, child: Some((tex,t)), ..Default::default() };
        let first = b.acquire_child(s,target,tex).unwrap();
        let a = first.buf;
        b.complete_child(&mut packet(first),true);
        let second = b.acquire_child(s,target,tex).unwrap();
        let c = second.buf;
        let third = b.acquire_child(s,target,tex).unwrap();
        assert_ne!(third.buf, a);
        assert_ne!(third.buf, c);
        assert_ne!(a, c);
        assert_eq!(b.textures[&(sid,tex)].buf, a);
        b.complete_child(&mut packet(second),true);
        assert_eq!(b.textures[&(sid,tex)].buf, c);
        let fourth = b.acquire_child(s,target,tex).unwrap();
        assert_eq!(fourth.buf, a);
        b.complete_child(&mut packet(third),false);
        assert_eq!(b.textures[&(sid,tex)].buf, c);
        b.session_closed(&mut world,sid);
        b.open_incarnation(sid);
        b.complete_child(&mut packet(fourth),true);
        b.receive(WorkerEvent::DisplayHandoff { app_sid:sid, incarnation }, Some(&mut world));
        assert!(!b.textures.contains_key(&(sid,tex)));
        assert!(b.children.is_empty());
        assert_ne!(b.active_session, Some(sid));
        assert!(b.transfers.iter().all(|t| t.retire_bufs.is_empty()));
        r.fence();
    }

    #[test]
    fn mirror_scales_a_reload_quad_into_the_hdmi_back_buffer() {
        let mut r = Rig::new(HudMode::AutoHide,320,80);
        let dst = Framebuffer::packed(0x3010_0000,1280,720);
        let mut out = FramePacketBuf::default();
        r.backend.append_mirror(&mut out,dst).unwrap();
        let pass = &out.passes[0];
        assert!(!pass.window && !pass.fb.owned);
        assert_eq!(pass.fb.buf.gpu_va(), u64::from(dst.bus));
        assert_eq!(pass.fb.buf.len, dst.len());
        assert_eq!(pass.reload, Some(0));
        assert_eq!(out.draws[0].draw_mode, DrawMode::TriangleStrip);
        assert_eq!(&out.cbuf_shadow[96..100], &1280f32.to_le_bytes());
        assert_eq!(&out.cbuf_shadow[100..104], &720f32.to_le_bytes());
    }

    #[test]
    fn app_overlay_keeps_pending_and_scanning_win2_storage_untouched() {
        let mut r = Rig::new(HudMode::AutoHide,320,80);
        let id = Id::new(2,1);
        let ram = r.backend.alloc.raw.ram.clone();
        let sid = makepad_hal::session::HOST;
        let incarnation = r.backend.incarnation(sid);
        let mut submit = |n:u64| {
            let lifetime = Arc::downgrade(&r.backend.session_incarnations[&sid]);
            let pkt = FramePacketBuf { sid, incarnation, lifetime, kind:target::WINDOW | target::OVERLAY,
                target:id, frame:n, window_drawn:true, panel:Some([1,5,320,25]), passes:vec![PreparedPass {
                    fb:r.backend.fb[0], window:true, vertex_reads_previous:false, load_source:None,
                    extra_colors:0..0, reload:None, clear_depth:1.0, clear_stencil:0,
                    clear:Some([n as f32 / 10.0,0.2,0.4,1.]), draws:0..0,
                }], ..Default::default() };
            r.backend.enqueue_frame(pkt);
            r.backend.drain_worker(None);
            r.panel.1.load(Ordering::Acquire)
        };
        let first = submit(1);
        assert_ne!(first,0);
        // The first column is for alignment. The right edge is inside the panel.
        let right_pixel = || ram.lock().unwrap().read_u32_pa(u64::from(first)+319*4).unwrap();
        let pixel = right_pixel();
        assert_eq!(pixel, 0xff1a_3366);
        assert_eq!(ram.lock().unwrap().read_u32_pa(u64::from(first)+160*4),Some(pixel));
        assert_eq!(ram.lock().unwrap().read_u32_pa(u64::from(first)),Some(0), "odd panel edge padded transparently");
        assert_eq!(submit(2),first);
        assert_eq!(right_pixel(),pixel);
        r.panel.0.store(true,Ordering::Release);
        let next = submit(3);
        assert_ne!(next,first);
        assert_eq!(right_pixel(),pixel);
        assert_eq!(r.traffic(), (0,0));
    }

    #[test]
    fn hal_mali_hud_autohide_uses_win2_and_never_touches_win0() {
        let mut r = Rig::new(HudMode::AutoHide,320,80);
        r.frame(17);
        let clean = r.bytes(1);
        r.stall(24_180);
        r.fence();
        assert_eq!(r.panel.2.load(Ordering::Acquire), 0);
        r.latch();
        let painted = r.plane();
        let first = r.panel.1.load(Ordering::Acquire);
        assert!(painted.iter().any(|&p| p >> 24 > 0));
        assert_eq!(painted[0],0);
        r.stall(25_200);
        r.latch();
        assert_ne!(first, r.panel.1.load(Ordering::Acquire));
        assert!(r.plane() != painted);
        let active = r.clock.now_ns();
        *r.input.lock().unwrap() = JitHudInput { compiled_fns:25_200,..Default::default() };
        r.clock.0.now.store(active+799_000_000,Ordering::Relaxed);
        r.latch();
        assert_ne!(r.panel.2.load(Ordering::Acquire),0,"hold lasts 800 ms");
        r.clock.0.now.store(active+1_000_000_000,Ordering::Relaxed);
        r.latch();
        assert_eq!(r.panel.2.load(Ordering::Acquire),0,"hide disables WIN2");
        assert!(r.bytes(1) == clean);
        assert_eq!(r.traffic(),(0,0));
    }

    #[test]
    fn hal_mali_hud_always_live_keeps_premultiplied_corners_across_stalls() {
        let mut r = Rig::new(HudMode::AlwaysLive,320,80);
        let scanning = r.bytes(0);
        r.frame(17);
        assert!(r.bytes(0) == scanning);
        let clean = r.bytes(1);
        r.stall(100);
        r.latch();
        let painted = r.plane();
        r.stall(200);
        r.latch();
        let repaint = r.plane();
        assert!(repaint != painted);
        for y in (0..8).chain(36..44) {
            for x in [0,280] {
                let off = y*288+x;
                assert_eq!(&repaint[off..off+8],&painted[off..off+8],"AA compounded at ({x},{y})");
            }
        }
        assert!(repaint.iter().any(|p| (1..255).contains(&(p >> 24))));
        for pixel in repaint {
            let [b,g,red,a] = pixel.to_le_bytes();
            assert!(a >= b.max(g).max(red));
        }
        assert!(r.bytes(1) == clean);
        assert_eq!(r.traffic(),(0,0));
    }

    #[test]
    fn hal_mali_hud_skips_boot_splash_session_until_app_handoff() {
        let mut r = Rig::new(HudMode::AlwaysLive,320,80);
        r.handoff.set_boot_splash_session(17);
        r.stall(25_000);
        r.frame(17);
        r.panel.0.store(true,Ordering::Release);
        r.fence();
        assert_eq!(r.panel.2.load(Ordering::Acquire),0);
        r.frame(18);
        assert_eq!(r.handoff.boot_session(),0);
        assert_ne!(r.panel.2.load(Ordering::Acquire),0);
        assert_eq!(r.traffic(),(0,0));
    }
    #[test]
    fn hal_mali_hud_ignores_small_framebuffers_without_allocating() {
        let mut r = Rig::new(HudMode::AlwaysLive,128,64);
        let hud = HudOverlay::new(r.backend.fb[0],HudSource::default());
        assert_eq!((hud.white.capacity(),hud.stage.capacity(),hud.pixels.capacity()),(0,0,0));
        r.stall(30_000);
        r.frame(17);
        r.latch();
        assert_eq!(r.traffic(),(0,0));
    }

    /// Scripted evdev input, handed out at most 64 events per poll.
    struct Script(VecDeque<VirtioInputEvent>);
    impl InputPoller for Script {
        fn poll_events(&mut self, out:&mut [VirtioInputEvent]) -> usize {
            let n = out.len().min(self.0.len()).min(64);
            for slot in &mut out[..n] { *slot = self.0.pop_front().unwrap(); }
            n
        }
    }

    /// What the FT5422 driver sends for successive frames of (id, x, y) contacts.
    fn ft5422_reports(frames:&[&[(u8,u16,u16)]]) -> VecDeque<VirtioInputEvent> {
        use dho900_input::ft5422::{heapless_points::Points,to_virtio,Flag,Tracker,VirtioTouch};
        let (mut tracker,mut vt,mut out) = (Tracker::default(),VirtioTouch::default(),VecDeque::new());
        for contacts in frames {
            let mut pts = Points::default();
            for &(id,x,y) in contacts.iter() {
                pts.push(dho900_input::ft5422::TouchPoint { id,flag:Flag::Contact,x,y,weight:0,area:0 });
            }
            let mut events = Vec::new();
            tracker.update(&pts,&mut |e| events.push(e));
            to_virtio(&mut vt,&tracker,&events,&mut |e| out.push_back(e));
        }
        out
    }

    /// A backend reading `script`, and a session with one window for its input.
    fn input_rig(script:VecDeque<VirtioInputEvent>) -> (Rig<Script>,World,u32) {
        let r = Rig::with_input(HudMode::AutoHide,320,80,Script(script));
        let mut world = World::new();
        let sid = world.open(1);
        let s = world.session_mut(sid).unwrap();
        assert!(s.windows.insert(sid,Id::new(1,1),sid,makepad_hal::session::WindowObj::default()).is_ok());
        (r,world,sid)
    }

    /// The pointer and touch events queued for `sid`.
    fn queued_input(world:&mut World,sid:u32) -> Vec<String> {
        use makepad_hal::{EventStore,HalEvent};
        let mut store = EventStore::new(sid,1024,1 << 16);
        let mut buf = store.buf();
        let n = world.session_mut(sid).unwrap().events.drain_into(&mut buf);
        store.reader(n,buf.arena_len).filter_map(|(_,e)| match e {
            HalEvent::Touch { count,touches,.. } => Some(touch(&buffers::read_items::<TouchPoint>(touches,count)
                .map(|t| (t.id,t.phase,t.x,t.y)).collect::<Vec<_>>())),
            HalEvent::MouseDown { x,y,.. } => Some(format!("down {x} {y}")),
            HalEvent::MouseMove { x,y,.. } => Some(format!("move {x} {y}")),
            HalEvent::MouseUp { x,y,.. } => Some(format!("up {x} {y}")),
            _ => None,
        }).collect()
    }

    fn touch(points:&[(u32,u32,f32,f32)]) -> String {
        format!("touch {points:?}")
    }

    /// The FT5422's multi-touch reports carry a single-touch emulation of the first contact;
    /// the app gets the touches alone, never a second (mouse) pointer for the same finger.
    #[test]
    fn ft5422_reports_reach_the_app_as_touches_only() {
        use input::touch::{MOVE,STABLE,START,STOP};
        let script = ft5422_reports(&[&[(0,100,200)],&[(0,110,200)],&[(0,110,200),(1,500,300)],&[(1,500,300)],&[]]);
        let (mut r,mut world,sid) = input_rig(script);
        r.backend.drain_input(&mut world,sid);
        assert_eq!(queued_input(&mut world,sid),[
            touch(&[(0,START,100.,200.)]),
            touch(&[(0,MOVE,110.,200.)]),
            touch(&[(0,STABLE,110.,200.),(1,START,500.,300.)]),
            touch(&[(0,STOP,110.,200.),(1,STABLE,500.,300.)]),
            touch(&[(1,STOP,500.,300.)]),
        ]);
    }

    /// One backend turn takes everything queued, not one poll's worth.
    #[test]
    fn one_turn_drains_every_queued_report() {
        let frames:Vec<[(u8,u16,u16);1]> = (0..40).map(|i| [(0,10+i,300)]).collect();
        let frames:Vec<&[(u8,u16,u16)]> = frames.iter().map(|f| &f[..]).collect();
        let script = ft5422_reports(&frames);
        assert!(script.len() > 3*64,"{} events",script.len());
        let (mut r,mut world,sid) = input_rig(script);
        r.backend.drain_input(&mut world,sid);
        assert!(r.backend.input.0.is_empty(),"input left for a later turn");
        let queued = queued_input(&mut world,sid);
        assert_eq!(queued.len(),40);
        assert_eq!(queued[39],touch(&[(0,input::touch::MOVE,49.,300.)]));
    }

    /// A pointer that sends no multi-touch events (`ABS_X`/`ABS_Y`/`BTN_TOUCH` only) stays a mouse.
    #[test]
    fn single_touch_reports_stay_a_mouse() {
        let abs = |code,v| VirtioInputEvent::new(EV_ABS,code,v);
        let key = |v| VirtioInputEvent::new(EV_KEY,BTN_TOUCH,v);
        let syn = VirtioInputEvent::new(EV_SYN,SYN_REPORT,0);
        let script = VecDeque::from([abs(ABS_X,10),abs(ABS_Y,20),key(1),syn,abs(ABS_X,15),syn,key(0),syn]);
        let (mut r,mut world,sid) = input_rig(script);
        r.backend.drain_input(&mut world,sid);
        assert_eq!(queued_input(&mut world,sid),["move 10 20","down 10 20","move 15 20","up 15 20"]);
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;
    use makepad_hal::direct::{DisplayArrangement, DisplayInventory};
    use rk3399_display::multi_head::{HdmiAnswer, HdmiOutputMode};

    fn mode(width: u32, height: u32, hz: u32, preferred: bool, drivable: bool) -> HdmiModeSummary {
        HdmiModeSummary { width, height, refresh_mhz: hz * 1000, preferred, drivable }
    }

    /// A monitor on HDMI driven at 1080p60: 1080p120 is listed (within VOPB) but has no PHY
    /// settings.
    fn live_report() -> HdmiReport {
        let p1080 = mode(1920, 1080, 60, true, true);
        HdmiReport {
            generation: 3, output_mode: HdmiOutputMode::MakepadOsDesktop, connected: true, live: true, fingerprint: 0xfeed, monitor: "Monitor 27".into(),
            native: Some(p1080), active: Some(p1080), edid_modes: 9,
            modes: vec![mode(1920, 1080, 120, false, false), p1080, mode(1280, 720, 60, false, true)],
            status: String::new(), answer: HdmiAnswer::default(),
        }
    }

    #[test]
    fn hal_mali_lists_the_fixed_panel_and_the_hot_plugged_hdmi_head() {
        let alone = display_snapshot(None);
        let lcd = &alone.outputs[0];
        assert_eq!((alone.outputs.len(), lcd.name.as_str(), lcd.monitor.as_str(), lcd.width, lcd.height, (lcd.refresh_hz * 100.0).round()), (1, "DSI-1", "DHO LCD", 1024, 600, 9741.0));
        assert_eq!((lcd.active, lcd.modes.len(), lcd.native, lcd.pci.as_deref()), (true, 1, Some(lcd.modes[0]), Some("soc:rk3399-display")));
        assert!(lcd.fingerprint != 0);
        let screens = |s: &LinuxDisplaySnapshot| s.screens.iter().map(|s| (s.name.clone(), s.width, s.height, s.primary)).collect::<Vec<_>>();
        assert_eq!(screens(&alone), [("DSI-1".to_string(), 1024, 600, true)]);

        // Both heads: HDMI-A-1 with the monitor's name, its drivable modes and the bus token.
        let both = display_snapshot(Some(&live_report()));
        assert_eq!(both.outputs[0], *lcd, "the panel's row does not change");
        let hdmi = &both.outputs[1];
        assert_eq!((hdmi.name.as_str(), hdmi.monitor.as_str(), hdmi.fingerprint, hdmi.pci.as_deref()), ("HDMI-A-1", "Monitor 27", 0xfeed, Some("soc:rk3399-display")));
        assert_eq!((hdmi.width, hdmi.height, hdmi.refresh_hz, hdmi.active, hdmi.status.as_str(), hdmi.error.as_deref()), (1920, 1080, 60.0, true, "active", None));
        assert_eq!((hdmi.native, hdmi.modes.as_slice()), (Some((1920, 1080, 60.0)), &[(1920, 1080, 60.0), (1280, 720, 60.0)][..]), "only the modes it can drive");
        assert_eq!(screens(&both), screens(&alone), "the desktop is drawn on the panel only");
        assert_eq!(DisplayInventory::read(&both.pack(1.0)).map(|i| i.snapshot), Some(both.clone()), "what the desktop reads");

        // A monitor the board cannot drive yet: listed with every mode within VOPB, and why.
        let undriven = HdmiReport { live: false, active: None, status: "no TMDS PHY settings are known for this board yet".into(), modes: live_report().modes.into_iter().map(|m| HdmiModeSummary { drivable: false, ..m }).collect(), ..live_report() };
        let s = display_snapshot(Some(&undriven));
        let hdmi = &s.outputs[1];
        assert_eq!((hdmi.active, hdmi.width, hdmi.refresh_hz, hdmi.modes.len()), (false, 0, 0.0, 3));
        assert_eq!((hdmi.status.as_str(), hdmi.error.as_deref()), ("not driven: no TMDS PHY settings are known for this board yet", Some("not driven: no TMDS PHY settings are known for this board yet")));
        assert_eq!(display_snapshot(Some(&HdmiReport { connected: false, ..undriven })).outputs.len(), 1, "unplugged: no row");
    }

    #[test]
    fn hdmi_link_answers_a_replaced_request_and_publishes_only_changes() {
        let link = HdmiShared::new();
        let (first, second) = (link.request_mode(Some((1280, 720, None))), link.request_mode(None));
        let mut answers = Vec::new();
        link.take_answers(&mut answers);
        assert_eq!(answers, [(first, Err("replaced by a newer mode request".to_string()))]);
        assert_eq!((link.next_request(), link.next_request()), (Some((second, None)), None), "the newest goes out, once");
        assert!(!link.connected(), "no report yet");
        link.publish(live_report());
        link.publish(live_report());
        assert_eq!(link.generation(), 1, "the same report again is no change");
        link.publish(HdmiReport { live: false, ..live_report() });
        assert_eq!((link.generation(), link.report().map(|r| r.live)), (2, Some(false)));
        assert!(link.connected(), "plugged in, not driven");
        link.publish(HdmiReport { connected: false, live: false, ..live_report() });
        assert!(!link.connected());
    }

    #[test]
    fn hal_mali_display_mode_requests_go_to_hdmi_and_never_change_the_panel() {
        let link: &'static HdmiShared = Box::leak(Box::default());
        link.publish(live_report());
        let mut d = MaliDisplays { link: Some(link), ..Default::default() };
        let (wm, child) = (5, 9);
        d.window_opened(wm, Id::new(1, 1));
        d.poll();
        assert_eq!(d.report.as_deref().map(|r| r.monitor.as_str()), Some("Monitor 27"));
        let ask = |d: &mut MaliDisplays, sid, req, name: &str, mode: Option<&str>| d.command(sid, req, DisplayCommand::Mode { name: name.into(), mode: mode.map(Into::into) });
        let mode_tag = DisplayCommand::Mode { name: String::new(), mode: None }.tag() as u32;
        let source_tag = DisplayCommand::Source(String::new()).tag() as u32;
        let arrangement_tag = DisplayCommand::Arrangement(DisplayArrangement::default()).tag() as u32;

        // HDMI-A-1: sent to the kernel, answered when it answers.
        ask(&mut d, wm, 10, "HDMI-A-1", Some("1280x720@60"));
        assert_eq!(link.next_request(), Some((1, Some((1280, 720, Some(60))))));
        ask(&mut d, wm, 11, "HDMI-A-1", None);
        assert_eq!(link.next_request(), Some((2, None)));
        assert!(d.answers.is_empty() && d.forwarded.len() == 2);

        // DSI-1's mode is fixed: refused, but its own mode is no change.
        ask(&mut d, wm, 12, "DSI-1", Some("800x480@60"));
        ask(&mut d, wm, 13, "DSI-1", Some("1024x600@97"));
        ask(&mut d, wm, 14, "DSI-1", None);
        // Modes the head cannot drive, unknown outputs, other sessions and other commands.
        ask(&mut d, wm, 15, "HDMI-A-1", Some("1920x1080@120"));
        ask(&mut d, wm, 16, "HDMI-A-1", Some("3840x2160@60"));
        ask(&mut d, wm, 17, "HDMI-A-2", Some("1280x720"));
        ask(&mut d, child, 18, "HDMI-A-1", Some("1280x720"));
        d.command(wm, 19, DisplayCommand::Source("DSI-1".into()));
        d.command(wm, 20, DisplayCommand::Arrangement(DisplayArrangement::default()));
        assert_eq!(link.next_request(), None, "nothing else reached the kernel");
        assert_eq!(d.answers.drain(..).collect::<Vec<_>>(), [
            (wm, 12, mode_tag, Some("DSI-1 is the built-in panel: its 1024x600@97.41 Hz mode is fixed".into())),
            (wm, 13, mode_tag, None),
            (wm, 14, mode_tag, None),
            (wm, 15, mode_tag, Some("HDMI-A-1 cannot drive 1920x1080@120: no TMDS PHY settings for it".into())),
            (wm, 16, mode_tag, Some("HDMI-A-1 offers no 3840x2160@60 mode".into())),
            (wm, 17, mode_tag, Some("no output is named \"HDMI-A-2\"".into())),
            (child, 18, mode_tag, Some("this session does not own the displays".into())),
            (wm, 19, source_tag, None),
            (wm, 20, arrangement_tag, Some("DSI-1 is the only screen here: of the displays, only HDMI-A-1's mode can be changed".into())),
        ]);

        // The kernel could not set 720p and went back to 1080p60: the request fails with its
        // reason and the inventory still shows 1080p60. The automatic one worked.
        link.answer(1, Err("the HDMI TMDS PHY did not lock; still 1920x1080@60.00 Hz".to_string()));
        link.answer(2, Ok(()));
        let before = d.generation;
        d.poll();
        assert_eq!(d.answers, [(wm, 10, mode_tag, Some("the HDMI TMDS PHY did not lock; still 1920x1080@60.00 Hz".into())), (wm, 11, mode_tag, None)]);
        assert!(d.forwarded.is_empty() && d.generation == before);
        assert_eq!(display_snapshot(d.report.as_deref()).outputs[1].width, 1920);

        // A new report is a new inventory; an unplugged monitor refuses requests.
        link.publish(HdmiReport { connected: false, live: false, ..live_report() });
        d.poll();
        assert_eq!(d.generation, before + 1);
        d.answers.clear();
        ask(&mut d, wm, 21, "HDMI-A-1", Some("1280x720"));
        assert_eq!(d.answers, [(wm, 21, mode_tag, Some("HDMI-A-1 is not connected".into()))]);
        d.session_closed(wm);
        assert!(d.windows.is_empty() && d.answers.is_empty());
    }

    #[test]
    fn while_the_wm_has_the_desktop_it_owns_hdmi_and_the_virtual_display_and_the_scope_keeps_dsi() {
        let link: &'static HdmiShared = Box::leak(Box::default());
        link.publish(live_report());
        let mut d = MaliDisplays { link: Some(link), ..Default::default() };
        let (scope, wm) = (3, 5);
        d.window_opened(scope, Id::new(1, 1));
        d.window_opened(wm, Id::new(1, 1));
        d.poll();
        let before = d.generation;
        d.open_desktop(wm);
        assert_eq!((d.generation, d.desktop_mode(), d.hdmi_shows_desktop()), (before + 1, ([1920, 1080], 60_000), true));
        let ask = |d: &mut MaliDisplays, sid, req, name: &str, mode: Option<&str>| d.command(sid, req, DisplayCommand::Mode { name: name.into(), mode: mode.map(Into::into) });
        let mode_tag = DisplayCommand::Mode { name: String::new(), mode: None }.tag() as u32;
        let virtual_tag = DisplayCommand::Virtual(None).tag() as u32;

        // HDMI-A-1 is the desktop's: the WM's request goes to the kernel, the scope's does not.
        ask(&mut d, scope, 1, "HDMI-A-1", Some("1280x720@60"));
        ask(&mut d, wm, 2, "HDMI-A-1", Some("1280x720@60"));
        assert_eq!((link.next_request(), link.next_request()), (Some((1, Some((1280, 720, Some(60))))), None));
        ask(&mut d, wm, 3, "DSI-1", None);

        // A virtual display with the panels off: the desktop draws at its size, HDMI goes dark.
        let small = VirtualDisplay::parse("128x64@30", "off").unwrap();
        d.command(wm, 4, DisplayCommand::Virtual(Some(small)));
        assert_eq!((d.generation, d.desktop_mode(), d.hdmi_shows_desktop()), (before + 2, ([128, 64], 30_000), false));
        d.command(scope, 5, DisplayCommand::Virtual(Some(small)));
        assert_eq!(d.answers.drain(..).collect::<Vec<_>>(), [
            (scope, 1, mode_tag, Some("HDMI-A-1 shows the desktop".into())),
            (wm, 3, mode_tag, Some("DSI-1 is the scope's panel, not the desktop's".into())),
            (wm, 4, virtual_tag, None),
            (scope, 5, virtual_tag, Some("DSI-1 is the only screen here: of the displays, only HDMI-A-1's mode can be changed".into())),
        ]);
        assert_eq!(d.forwarded.iter().map(|f| f.0).collect::<Vec<_>>(), [wm]);

        // The WM gone: the virtual display goes with it and HDMI mirrors the panel again.
        d.session_closed(wm);
        assert_eq!((d.desktop, d.virtual_display, d.generation), (None, None, before + 3));
        assert!(d.forwarded.is_empty());
        ask(&mut d, scope, 6, "HDMI-A-1", Some("1280x720@60"));
        assert_eq!(link.next_request(), Some((2, Some((1280, 720, Some(60))))));
    }
}
