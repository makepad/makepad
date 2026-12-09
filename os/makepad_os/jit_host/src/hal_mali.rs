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
use makepad_hal::exec::{self, Gpu, LentState, PipeStatus, SubmittedFrame};
use makepad_hal::lease::Lease;
use makepad_hal::ledger::Kind;
use makepad_hal::session::{BufferObj, Session, TextureObj, World};
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, FastMap, Hal, Pixels, SessionNotify};
use makepad_os_core::abi::{
    KernelPalTable, PixelFormat, VirtioInputEvent, DMA_FLAG_BELOW_4G, DMA_FLAG_CACHE_WC, EV_ABS,
    CORE_PREF_PREFER_BIG, EV_KEY, EV_SYN, SCHED_CLASS_INTERACTIVE, VA_MMIO_BASE,
};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::jit_hud::{render_pill, HudController, HudFrame, HudLiveMetrics, HudMode,
    HudPhase, HudRect, JitHudInput};
use makepad_os_mali::desc::{
    swizzle, AttributeBuffer, AttributeMeta, BlendMode, ColorTargetFormat, DrawMode, IndexType,
    MaliFormat, Sampler, Texture2d, Viewport, UBO_ALIGN,
};
use makepad_os_mali::draw::{MaliDrawCall, MaliStageCode};
use makepad_os_mali::jm::MaliDevice;
use makepad_os_mali::mmu::{MapFlags, MAX_GPU_VA, PAGE_SIZE};
use makepad_os_mali::{GpuAlloc, GpuBuf, MaliError, GPU_BASE};
use makepad_os_mali_midgard::binary::{block, BankCopy, MaliDrawBinary};
use makepad_os_mali_midgard::shader_cache::MidgardShaderCache;
use rk3399_display::vop::{FlipOutcome, Vop, VopError, VopSwapchain, VOPL_BASE};
use std::collections::VecDeque;
use std::ops::Range as PoolRange;
use std::sync::{Arc, Mutex, Condvar, OnceLock, Weak, mpsc};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

/// Required alignment for HAL uniform stream slices (every 256-byte aligned slice is also 16-byte aligned).
const UNIFORM_ALIGN: u32 = 16;

/// Target display pacing interval (97.41 Hz panel).
const DISPLAY_PERIOD_NS: u64 = 10_266_471;

/// The format probe session can bind one candidate R format byte when creating its diagnostic pipeline.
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
static SHADER_HITS: AtomicU64 = AtomicU64::new(0);
static SHADER_MISSES: AtomicU64 = AtomicU64::new(0);
static SHADER_COMPILE_NS: AtomicU64 = AtomicU64::new(0);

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

pub(super) fn profiling_shaders() -> bool {
    BOOT_T0_NS.get().is_some() && FIRST_PRESENT_CB_NS.load(Ordering::Relaxed) == 0
}

pub(super) fn note_boot_shader(hit: bool, start: std::time::Instant) {
    if !profiling_shaders() { return; }
    if hit {
        SHADER_HITS.fetch_add(1, Ordering::Relaxed);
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
    format!("[boot-prof] hal-mali: app_main_enter_ns={} mali_open_begin_ns={} mali_open_end_ns={} mali_display_cfg_ns={} shader_hits={} shader_misses={} shader_compile_ms={:.2} first_submit_ns={} first_present_cb_ns={}",
        elapsed(&APP_MAIN_ENTER_NS), elapsed(&MALI_OPEN_BEGIN_NS), elapsed(&MALI_OPEN_END_NS), elapsed(&MALI_DISPLAY_CFG_NS),
        SHADER_HITS.load(Ordering::Relaxed), SHADER_MISSES.load(Ordering::Relaxed), SHADER_COMPILE_NS.load(Ordering::Relaxed) as f64 / 1e6,
        elapsed(&FIRST_SUBMIT_NS), elapsed(&FIRST_PRESENT_CB_NS))
}

static TELEMETRY: OnceLock<TelemetryHooks> = OnceLock::new();
static HUD_PROBE: AtomicUsize = AtomicUsize::new(0);
static HUD_MODE: AtomicU32 = AtomicU32::new(HudMode::AutoHide as u32);
static HUD_WAKE_SEQ: AtomicU64 = AtomicU64::new(0);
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
    HUD_WAKE_SEQ.fetch_add(1, Ordering::Release);
    if let Ok(worker) = GLOBAL_WORKER_WAKE.try_lock() {
        if let Some(worker) = worker.as_ref().and_then(Weak::upgrade) { worker.cv.notify_one(); }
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
    fn wake_seq(&self, _shared: &WorkerState) -> u64 {
        match self {
            Self::Global => HUD_WAKE_SEQ.load(Ordering::Acquire),
            #[cfg(test)]
            Self::Local { .. } => _shared.hud_wake_seq.load(Ordering::Acquire),
            #[cfg(not(test))]
            Self::Local { .. } => 0,
        }
    }
}

// Only the GPU worker accesses these buffers. All DMA transfers respect the scanout stride.
struct HudOverlay {
    source: HudSource,
    controller: HudController,
    rect: Option<HudRect>,
    backing: Vec<u32>,
    stage: Vec<u32>,
    row_bytes: Vec<u8>,
    backing_fb_pa: Option<u64>,
    backing_full: bool,
    painted_fb_pa: Option<u64>,
    last_frame: Option<HudFrame>,
    last_tick_ns: u64,
    last_jit_input: JitHudInput,
}
impl HudOverlay {
    fn new(fb: FbTarget, source: HudSource) -> Self {
        let rect = HudRect::top_right(fb.width, fb.height);
        let pixels = rect.map_or(0, HudRect::pixel_count);
        Self { controller: HudController::new(source.mode()), source, rect, backing: vec![0; pixels],
            stage: vec![0; pixels], row_bytes: vec![0; rect.map_or(0, |r| r.w as usize * 4)],
            backing_fb_pa: None, backing_full: false, painted_fb_pa: None, last_frame: None,
            last_tick_ns: 0, last_jit_input: JitHudInput::default() }
    }
    fn is_enabled(&self) -> bool {
        self.rect.is_some() && (self.source.mode() == HudMode::AlwaysLive || self.source.has_probe()
            || self.painted_fb_pa.is_some() || self.controller.phase() != HudPhase::Hidden)
    }
    fn idle_poll_ms(&self) -> Option<u64> {
        self.rect?;
        // A wake can precede the 35 ms debounce. Recheck that open wait at the stall cadence.
        if self.last_jit_input.ui_waiting { return Some(50); }
        self.controller.idle_poll_ms(self.source.has_probe())
    }
    fn copy_row(&mut self, alloc: &impl GpuAlloc, fb: FbTarget, r: HudRect, y: usize, x: usize, w: usize) {
        let offset = (r.y as usize+y)*fb.stride_bytes as usize + (r.x as usize+x)*4;
        let bytes = &mut self.row_bytes[..w*4];
        alloc.read_buf(&fb.buf, offset, bytes);
        let at = y*r.w as usize+x;
        for (dst, src) in self.backing[at..at+w].iter_mut().zip(bytes.chunks_exact(4)) {
            *dst = u32::from_le_bytes(src.try_into().unwrap());
        }
    }
    fn write_rows(&mut self, alloc: &mut impl GpuAlloc, fb: FbTarget, r: HudRect, restore: bool) {
        let pixels = if restore { &self.backing } else { &self.stage };
        for (y,row) in pixels.chunks_exact(r.w as usize).enumerate() {
            for (dst,src) in self.row_bytes.chunks_exact_mut(4).zip(row) {
                dst.copy_from_slice(&src.to_le_bytes());
            }
            let at = (r.y as usize+y)*fb.stride_bytes as usize + r.x as usize*4;
            alloc.write_buf(&fb.buf, at, &self.row_bytes);
        }
        dma_barrier();
    }
    fn apply(&mut self, alloc: &mut impl GpuAlloc, fb: FbTarget, now: u64, fresh: bool, telemetry: Option<TelemetryHooks>) {
        let Some(r) = self.rect else { return };
        let pa = Some(fb.buf.pa);
        if fresh || self.backing_fb_pa != pa {
            self.backing_fb_pa = None;
            self.backing_full = false;
            self.painted_fb_pa = None;
        }
        self.controller.set_mode(self.source.mode());
        self.last_jit_input = self.source.sample();
        let metrics = telemetry.map_or_else(HudLiveMetrics::default, |t| (t.snapshot_hud_metrics)(now));
        let mut frame = self.controller.tick(now, &self.last_jit_input, &metrics);
        self.last_tick_ns = now;
        // An opaque overlay only saved its corners. Until the GPU draws again there is
        // no clean interior to fade over or restore, even when the new mode is Hidden.
        if frame.mode == HudMode::AutoHide && self.painted_fb_pa == pa && !self.backing_full {
            frame.mode = HudMode::AlwaysLive;
            frame.opacity_q8 = 255;
            if frame.phase == HudPhase::Hidden { frame.phase = HudPhase::Live; }
        }
        if frame.opacity_q8 == 0 {
            if self.painted_fb_pa == pa && self.backing_full {
                self.write_rows(alloc, fb, r, true);
            }
            self.painted_fb_pa = None;
        } else if self.painted_fb_pa != pa || !self.last_frame.as_ref().is_some_and(|last| last.visual_eq(&frame)) {
            let full = frame.mode == HudMode::AutoHide || frame.opacity_q8 < 255;
            let w = r.w as usize;
            let h = r.h as usize;
            if full {
                if !self.backing_full {
                    for y in 0..h { self.copy_row(alloc, fb, r, y, 0, w); }
                    self.backing_full = true;
                }
            } else {
                let rad = r.radius_px() as usize;
                for y in (0..rad).chain(h-rad..h) {
                    for x in [0,w-rad] {
                        if self.backing_fb_pa != pa { self.copy_row(alloc, fb, r, y, x, rad); }
                        let at = y*w+x;
                        self.stage[at..at+rad].copy_from_slice(&self.backing[at..at+rad]);
                    }
                }
            }
            self.backing_fb_pa = pa;
            let fmt = if fb.format == ColorTargetFormat::Rgba8888Linear { PixelFormat::Rgbx8888 } else { PixelFormat::Bgrx8888 };
            render_pill(&mut self.stage, full.then_some(self.backing.as_slice()), r, fmt, &frame);
            self.write_rows(alloc, fb, r, false);
            self.painted_fb_pa = pa;
        }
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
/// - When `app_sid` finishes its first window frame (`FrameEnd`), `GpuWorker` flips `app_sid`'s
///   rendered framebuffer directly onto `VopSwapchain`, atomically swaps `display_owner = app_sid`,
///   clears `boot_session = 0`, and invokes `app_first_frame_cb(now_ns)`.
/// - Any in-flight or late window frame from `boot_sid` arriving after handoff is retired silently
///   without touching `VopSwapchain` or overwriting `app_sid`'s backbuffer.
pub struct BootHandoff {
    boot_session: AtomicU32,
    display_owner: AtomicU32,
    retired_boot_session: AtomicU32,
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
            app_first_frame_cb: AtomicUsize::new(0),
        }
    }

    pub fn set_boot_splash_session(&self, sid: u32) {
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
        boot == 0 && owner != 0 && owner != sid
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

    fn fire_first_frame(&self, now_ns: u64) {
        let cb = self.app_first_frame_cb.swap(0, Ordering::AcqRel);
        if cb != 0 {
            // SAFETY: `app_first_frame_cb` only ever stores valid `fn(u64)` pointers set by
            // `set_app_first_frame_callback`.
            let f: fn(u64) = unsafe { core::mem::transmute(cb) };
            boot_mark(&FIRST_PRESENT_CB_NS, || now_ns);
            f(now_ns);
        }
    }

    fn on_session_closed(&self, sid: u32) {
        if sid == 0 {
            return;
        }
        let _ = self.boot_session.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
        let _ = self.retired_boot_session.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
        let _ = self.display_owner.compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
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

/// Contiguous non-cacheable/WC DMA allocator backed by `KernelPalTable::dma_alloc` / `dma_free`.
#[derive(Clone, Copy)]
pub struct PalGpuAlloc {
    pal: &'static KernelPalTable,
}

impl PalGpuAlloc {
    pub const fn new(pal: &'static KernelPalTable) -> Self {
        Self { pal }
    }
}

impl GpuAlloc for PalGpuAlloc {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        let align = align.max(PAGE_SIZE);
        let bytes = size.max(PAGE_SIZE).next_multiple_of(align);
        let mut va = 0u64;
        let mut pa = 0u64;
        let rc = (self.pal.dma_alloc)(bytes, DMA_FLAG_CACHE_WC | DMA_FLAG_BELOW_4G, &mut va, &mut pa);
        if rc != 0 || va == 0 || pa == 0 {
            return None;
        }
        dma_barrier();
        Some(GpuBuf { va, pa, len: bytes })
    }

    fn free_gpu(&mut self, buf: GpuBuf) {
        if buf.va != 0 {
            let _ = (self.pal.dma_free)(buf.va);
        }
    }

    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]) {
        assert!(offset.checked_add(dst.len()).is_some_and(|end| end <= buf.len));
        if dst.is_empty() {
            return;
        }
        dma_barrier();
        // SAFETY: `buf.va` is a valid kernel DMA mapping of `buf.len` bytes; bounds checked above.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (buf.va + offset as u64) as *const u8,
                dst.as_mut_ptr(),
                dst.len(),
            );
        }
    }

    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]) {
        assert!(offset.checked_add(src.len()).is_some_and(|end| end <= buf.len));
        if src.is_empty() {
            return;
        }
        // SAFETY: `buf.va` is a valid kernel DMA mapping of `buf.len` bytes; bounds checked above.
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                (buf.va + offset as u64) as *mut u8,
                src.len(),
            );
        }
        dma_barrier();
    }
}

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

struct MaliTex {
    w: u32,
    h: u32,
    format: u32,
    mali_format: MaliFormat,
    swizzle: u16,
    bpp: u32,
    cpu: Vec<u8>,
    stride: u32,
    buf: GpuBuf,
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
    samplers: Vec<Sampler>,
}

impl MaliPipe {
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
    staged_instance: Option<usize>,
    textures: Span,
    samplers: Span,
    ubos: Span,
    blend: BlendMode,
    viewport: Viewport,
}

struct PreparedPass {
    fb: FbTarget,
    window: bool,
    clear: Option<[f32; 4]>,
    draws: Span,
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
            if op.stride == op.row_bytes {
                alloc.write_buf(&op.buf, op.dst, data);
            } else {
                for (y, row) in data.chunks_exact(op.row_bytes).enumerate() {
                    alloc.write_buf(&op.buf, op.dst + y * op.stride, row);
                }
            }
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
    sid: u32,
    incarnation: u64,
    target: Id,
    kind: u32,
    frame: u64,
    window_drawn: bool,
    passes: Vec<PreparedPass>,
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
        self.passes.clear();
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
        Ok(Self { vop: Vop::new(mmio), swap: VopSwapchain::new(buses)? })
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
        self.swap.resume_arm(&self.vop, clock);
        self.swap.poll_latched(&self.vop).then(|| clock.now_ns())
    }
    fn clear_draw_ready(&mut self) {
        self.swap.clear_draw_ready();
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
        if width == self.stride {
            alloc.read_buf(&self.buf, start, &mut bytes);
        } else {
            for (row, dst) in bytes.chunks_exact_mut(width).enumerate() {
                alloc.read_buf(&self.buf, start + row * self.stride, dst);
            }
        }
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
    Frame(FramePacketBuf),
    Transfers(Transfers),
    Read { source: ReadSource, rect: [u32; 4], reply: ReadReply },
}

enum WorkerEvent {
    FrameDone { pkt: FramePacketBuf, gpu_ns: u64, done_ns: u64, ok: bool },
    Presented(PendingPresent),
    DisplayHandoff { app_sid: u32 },
    ReadbackDone { sid: u32, incarnation: u64, req: u32, status: u32, rect: [u32; 4], pixels: Option<Vec<u8>> },
}

#[derive(Default)]
struct Queue {
    ready: VecDeque<Work>,
    waiting: VecDeque<Work>,
    reported_full: bool,
    shutdown: bool,
}

impl Queue {
    fn push(&mut self, job: Work) -> bool {
        if self.ready.len() < FRAME_SLOTS {
            self.ready.push_back(job);
            false
        } else {
            // Keep the command in order until the worker makes room. This also
            // progresses host-only reads when the application stops pumping.
            self.waiting.push_back(job);
            !std::mem::replace(&mut self.reported_full, true)
        }
    }

    fn pop(&mut self) -> Option<Work> {
        let job = self.ready.pop_front()?;
        if let Some(next) = self.waiting.pop_front() {
            self.ready.push_back(next);
        }
        Some(job)
    }
}

#[derive(Default)]
struct WorkerState {
    #[cfg(test)]
    hud_ticks: AtomicU64,
    #[cfg(test)]
    hud_wake_seq: AtomicU64,
    work: Mutex<Queue>,
    cv: Condvar,
    gpu_wedged: AtomicBool,
    completed: Mutex<VecDeque<WorkerEvent>>,
    completed_cv: Condvar,
}

impl WorkerState {
    fn enqueue(&self, job: Work) {
        let report_full = self.work.lock().unwrap().push(job);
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
    overlay: Option<FbTarget>,
    pending_present: Option<PendingPresent>,
    deferred_present: Option<PendingPresent>,
    shared: Arc<WorkerState>,
    handoff: HandoffRef,
    retained_window: Option<WindowKey>,
    sessions: Option<SessionNotify>,
}

impl<M: Mmio, A: GpuAlloc, C: Clock, P: DisplayPresenter<C>> GpuWorker<M, A, C, P> {
    fn presented(&mut self, ns: u64) {
        let mut p = self.pending_present.take().expect("latched pending flip");
        p.present_ns = ns;
        self.shared.complete(WorkerEvent::Presented(p));
        if let Some(wake) = &self.sessions {
            wake(p.sid, true);
        }
    }

    fn reap_and_promote_if_latched(&mut self) {
        if self.pending_present.is_some() {
            if let Some(ns) = self.presenter.poll_latched(&self.clock) {
                self.presented(ns);
                if self.deferred_present.is_some()
                    && matches!(self.presenter.try_flush_deferred(&self.clock), Ok(Some(FlipOutcome::Flipped { .. })))
                {
                    self.pending_present = self.deferred_present.take();
                    self.retained_window = self.pending_present.map(|p| (p.sid, p.incarnation, p.target));
                }
            }
        }
    }

    fn apply_transfers(&mut self, transfers: &mut Transfers, flush_now: bool) -> Result<bool, MaliError> {
        let dev = &mut self.dev;
        let dirty = !transfers.maps.is_empty();
        for (buf, flags) in &transfers.maps {
            dev.mmu.map_buf_identity(&mut dev.alloc, buf, *flags)?;
        }
        transfers.write_uploads(&mut dev.alloc);
        if dirty && flush_now {
            dev.mmu.flush_as(&dev.mmio, &self.clock, dev.as_nr, 0, MAX_GPU_VA, false)?;
        }
        Ok(dirty)
    }

    fn render(&mut self, pkt: &mut FramePacketBuf) -> Result<(), MaliError> {
        let mut dirty = self.apply_transfers(&mut pkt.transfers, false)?;
        let dev = &mut self.dev;
        let transfers = &mut pkt.transfers;
        let arena = &mut self.arenas[pkt.slot as usize];
        if !pkt.cbuf_shadow.is_empty() && arena.is_none_or(|a| a.len < pkt.cbuf_shadow.len()) {
            let bytes = pkt.cbuf_shadow.len().next_power_of_two().max(CBUF_ARENA_INIT);
            let buf = dev.alloc.alloc_gpu(bytes, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
            if let Err(e) = dev.mmu.map_buf_identity(&mut dev.alloc, &buf, MapFlags::GPU_CACHED_RO) {
                dev.alloc.free_gpu(buf);
                return Err(e);
            }
            if let Some(old) = arena.replace(buf) {
                transfers.retire_bufs.push(old);
            }
            dirty = true;
        }
        if dirty {
            dev.mmu.flush_as(&dev.mmio, &self.clock, dev.as_nr, 0, MAX_GPU_VA, false)?;
        }
        let mut base = 0;
        if let Some(buf) = arena {
            base = buf.pa;
            dev.alloc.write_buf(buf, 0, &pkt.cbuf_shadow);
        }
        for (address, _) in &mut pkt.ubos {
            *address += base;
        }
        for draw in &mut pkt.draws {
            if let Some(off) = draw.staged_instance {
                draw.attrs[1].elements = base + off as u64;
            }
        }
        for pass in &pkt.passes {
            let fb = if !pass.window {
                pass.fb
            } else if pkt.kind & target::OVERLAY == 0 {
                self.fb[self.presenter.draw_idx()]
            } else if let Some(fb) = self.overlay {
                fb
            } else {
                // A window overlay does not flip. Rendering it into the draw slot
                // would overwrite a deferred base frame while the panel is halted.
                let first = self.fb[0];
                let len = first.stride_bytes as usize * first.height as usize;
                let buf = dev.alloc.alloc_gpu(len, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
                let fb = FbTarget { buf, owned: true, ..first };
                self.overlay = Some(fb);
                fb
            };
            if pass.draws.is_empty() && pass.clear.is_none() {
                continue;
            }
            let calls = pkt.draws[pass.draws.clone()].iter().map(|p| MaliDrawCall {
                vertex_shader: p.vs_stage,
                fragment_shader: p.fs_stage,
                draw_mode: DrawMode::Triangles,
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
            });
            if !self.has_app_frame { boot_mark(&FIRST_SUBMIT_NS, || self.clock.now_ns()); }
            dev.submit_frame_iter(
                &self.clock,
                fb.buf.pa,
                fb.width,
                fb.height,
                fb.stride_bytes,
                fb.format,
                pass.clear,
                calls,
            )?;
        }
        Ok(())
    }

    fn process(&mut self, mut pkt: FramePacketBuf) {
        self.reap_and_promote_if_latched();
        let window = pkt.window_drawn && pkt.kind & target::OVERLAY == 0;
        let retired_boot = window && self.handoff.get().is_retired_boot(pkt.sid);
        if retired_boot {
            // In-flight boot-splash frame arrived after `app_sid` took VOP ownership:
            // still commit shared GPU maps/uploads/retirements, but skip rendering and VOP flip.
            let mut ok = true;
            if !self.shared.gpu_wedged.load(Ordering::Acquire) {
                if let Err(err) = self.apply_transfers(&mut pkt.transfers, true) {
                    ok = false;
                    COUNTERS.errors.fetch_add(1, Ordering::Relaxed);
                    eprintln!("[hal-mali] retired boot frame {} transfers: {err:?}", pkt.frame);
                    if matches!(err, MaliError::GpuHung(_)) {
                        self.shared.gpu_wedged.store(true, Ordering::Release);
                    }
                }
                if !self.shared.gpu_wedged.load(Ordering::Acquire) {
                    for buf in pkt.transfers.retire_bufs.drain(..) {
                        self.dev.alloc.free_gpu(buf);
                    }
                }
            }
            let sid = pkt.sid;
            let done_ns = self.clock.now_ns();
            self.shared.complete(WorkerEvent::FrameDone { pkt, gpu_ns: 0, done_ns, ok });
            if let Some(wake) = &self.sessions {
                wake(sid, false);
            }
            return;
        }
        if window {
            self.deferred_present = None;
            self.presenter.clear_draw_ready();
        }
        let start = self.clock.now_ns();
        let mut ok = false;
        if !self.shared.gpu_wedged.load(Ordering::Acquire) {
            match self.render(&mut pkt) {
                Ok(()) => ok = true,
                Err(err) => {
                    COUNTERS.errors.fetch_add(1, Ordering::Relaxed);
                    eprintln!("[hal-mali] frame {}: {err:?}", pkt.frame);
                    if matches!(err, MaliError::GpuHung(_)) {
                        self.shared.gpu_wedged.store(true, Ordering::Release);
                    }
                }
            }
            if !self.shared.gpu_wedged.load(Ordering::Acquire) {
                for buf in pkt.transfers.retire_bufs.drain(..) {
                    self.dev.alloc.free_gpu(buf);
                }
            }
        }
        let gpu_ns = self.clock.now_ns().saturating_sub(start);
        if window && ok {
            let boot_sid = self.handoff.get().boot_session();
            let is_boot_frame = boot_sid != 0 && pkt.sid == boot_sid;
            if !is_boot_frame && self.hud.is_enabled() {
                let fb = self.fb[self.presenter.draw_idx()];
                self.hud.apply(&mut self.dev.alloc, fb, self.clock.now_ns(), true, self.telemetry);
            }
            let p = PendingPresent {
                sid: pkt.sid,
                incarnation: pkt.incarnation,
                target: pkt.target,
                frame: pkt.frame,
                gpu_ns,
                present_ns: 0,
            };
            let present_start = self.clock.now_ns();
            match self.presenter.present_frame(&self.clock, VopSwapchain::FLIP_TIMEOUT_NS) {
                Ok(PresentResult { outcome: FlipOutcome::Flipped { .. }, latched_prev, latched_ns }) => {
                    if latched_prev {
                        self.presented(latched_ns);
                    }
                    self.pending_present = Some(p);
                    self.retained_window = Some((p.sid, p.incarnation, p.target));
                }
                Ok(_) => {
                    self.deferred_present = Some(p);
                }
                Err(e) => {
                    ok = false;
                    eprintln!("[hal-mali] frame {} flip: {e:?}", pkt.frame);
                }
            }
            let done_ns = self.clock.now_ns();
            if ok {
                self.maybe_complete_boot_handoff(pkt.sid);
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

    fn maybe_complete_boot_handoff(&self, sid: u32) {
        let handoff = self.handoff.get();
        let boot_sid = handoff.boot_session();
        if sid == makepad_hal::session::HOST { return; }
        if boot_sid == 0 {
            if handoff.app_first_frame_cb.load(Ordering::Acquire) != 0 {
                handoff.fire_first_frame(self.clock.now_ns());
            }
        } else if sid != boot_sid {
            let now_ns = self.clock.now_ns();
            if handoff.complete_handoff(boot_sid, sid, now_ns) {
                self.shared.complete(WorkerEvent::DisplayHandoff { app_sid: sid });
                if let Some(wake) = &self.sessions {
                    wake(boot_sid, true);
                }
            }
        }
    }

    fn read(&self, source: ReadSource, rect: [u32; 4], reply: ReadReply) {
        let image = match source {
            ReadSource::Texture(image) => Some(image),
            ReadSource::Window(key) if self.retained_window == Some(key) => {
                let fb = self.fb[self.presenter.last_presented_idx()];
                Some(ReadImage {
                    buf: fb.buf,
                    stride: fb.stride_bytes as usize,
                    bpp: 4,
                    format: if fb.format == ColorTargetFormat::Rgba8888Linear { format::RGBA8 } else { format::BGRA8 },
                    opaque: fb.format == ColorTargetFormat::Xrgb8888Linear,
                })
            }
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

    fn hud_tick_idle(&mut self, _wake_seq: u64) {
        if self.hud.is_enabled() {
            let fb = self.fb[self.presenter.scanning_idx()];
            self.hud.apply(&mut self.dev.alloc, fb, self.clock.now_ns(), false, self.telemetry);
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
                    Work::Read { source, rect, reply } => self.read(source, rect, reply),
                    Work::Transfers(mut transfers) => {
                        if !shared.gpu_wedged.load(Ordering::Acquire) {
                            transfers.write_uploads(&mut self.dev.alloc);
                            for b in transfers.retire_bufs {
                                self.dev.alloc.free_gpu(b);
                            }
                        }
                    }
                }
            } else if queue.shutdown {
                break;
            } else if self.pending_present.is_some() {
                drop(shared.cv.wait_timeout(queue, Duration::from_micros(250)).unwrap());
            } else if self.deferred_present.is_none() && self.has_app_frame &&
                self.handoff.get().boot_session() == 0 && !shared.gpu_wedged.load(Ordering::Acquire) {
                let wake_seq = self.hud.source.wake_seq(&shared);
                drop(queue);
                self.hud_tick_idle(wake_seq);
                let queue = shared.work.lock().unwrap();
                if !queue.ready.is_empty() || queue.shutdown || self.hud.source.wake_seq(&shared) != wake_seq {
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
            if let Some(fb) = self.overlay {
                self.dev.alloc.free_gpu(fb.buf);
            }
            for b in self.arenas.into_iter().flatten() {
                self.dev.alloc.free_gpu(b);
            }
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
        }
    }
}

/// Real hardware ARM Mali-T860 MP4 `makepad_hal::Backend` + `exec::Gpu`.
pub struct MaliBackend<A: GpuAlloc + Send, I: InputPoller> {
    alloc: A,
    input: I,
    fb: [FbTarget;3],
    dummy_tex: MaliTex,
    transfers: Transfers,
    textures: FastMap<(u32, Id), MaliTex>,
    buffers: FastMap<(u32, Id), MaliBuf>,
    pipelines: FastMap<(u32, Id), MaliPipe>,
    input_state: InputState,
    next_display_tick: u64,
    active_session: Option<u32>,
    pending_app_session: Option<u32>,
    handoff: HandoffRef,
    shared: Arc<WorkerState>,
    worker: Option<std::thread::JoinHandle<()>>,
    session_incarnations: FastMap<u32, u64>,
    next_incarnation: u64,
    retained_window: Option<WindowKey>,
    free_slots: [Vec<FramePacketBuf>; FRAME_SLOTS],
    next_slot: usize,
    in_flight: usize,
    first_frame_presented: bool,
    telemetry: Option<TelemetryHooks>,
    pal_probes: Option<PalProbes>,
    shader_cache: Option<Arc<MidgardShaderCache>>,
    cache_flush: Option<std::thread::JoinHandle<()>>,
    #[cfg(feature = "perf-trace")]
    perf_start: u64,
    #[cfg(feature = "perf-trace")]
    perf_frames: u64,
    #[cfg(feature = "perf-trace")]
    perf_gpu_ns: u64,
}

pub type LiveMaliBackend = MaliBackend<PalGpuAlloc, PalInput>;

impl LiveMaliBackend {
    /// Initialize Mali-T860 MP4 hardware from `KernelPalTable` (soft reset, power on L2/Tiler/4
    /// shader cores, activate AS0 4-level LPAE MMU, identity-map the 1024x600 scanout framebuffer).
    pub fn open_live(pal: &'static KernelPalTable, sessions: Option<SessionNotify>, cache: Option<Arc<MidgardShaderCache>>) -> Result<Self, String> {
        boot_mark(&MALI_OPEN_BEGIN_NS, || (pal.monotonic_ns)());
        let _ = LIVE_PAL.set(pal);
        let probes = PalProbes { monotonic_ns: pal.monotonic_ns, thread_current_cpu: pal.thread_current_cpu,
            thread_cpu_ns: pal.thread_cpu_ns, free_mib: pal_free_mib };
        let mmio = PalMmio::from_pa(GPU_BASE);
        let clock = PalClock::new(pal);
        let alloc = PalGpuAlloc::new(pal);
        let mut dev = MaliDevice::init(mmio, &clock, alloc)
            .map_err(|e| format!("Mali-T860 hardware init failed: {e:?}"))?;
        #[cfg(target_arch = "aarch64")]
        {
            // Log RK3399 CRU GPU & CPU PLL/clock registers once so we know real silicon MHz!
            let cru = PalMmio::from_pa(0xff76_0000);
            let clksel13 = cru.r32(0x134); // clk_gpu
            let clksel0 = cru.r32(0x100);  // clk_core_l
            let clksel2 = cru.r32(0x108);  // clk_core_b
            let aplll0 = cru.r32(0x000);
            let aplll1 = cru.r32(0x004);
            let apllb0 = cru.r32(0x020);
            let apllb1 = cru.r32(0x024);
            let gpll0 = cru.r32(0x080);
            let gpll1 = cru.r32(0x084);
            println!(
                "[hal-mali] RK3399 clocks: gpu_cs13={clksel13:#x} coreL_cs0={clksel0:#x} coreB_cs2={clksel2:#x} APLLL=({aplll0:#x},{aplll1:#x}) APLLB=({apllb0:#x},{apllb1:#x}) GPLL=({gpll0:#x},{gpll1:#x})"
            );
        }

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
            let (width, height) = (1024u32, 600u32);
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

        let backend = Self::from_device_inner(dev, clock, PalInput::new(pal), fb, |buses| {
            LiveVopPresenter::new(PalMmio::from_pa(VOPL_BASE), buses)
        }, sessions, cache, HandoffRef::Global, HudSource::Global, TELEMETRY.get().copied(), Some(probes), Some(Box::new(move || {
            let _ = (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
        })))?;
        boot_mark(&MALI_OPEN_END_NS, || (pal.monotonic_ns)());
        Ok(backend)
    }

    /// Register `MaliBackend` under `backend_id::MALI` on `hal`.
    pub fn register(hal: &Hal, pal: &'static KernelPalTable, cache: Arc<MidgardShaderCache>) {
        hal.register_backend(
            backend_id::MALI,
            Box::new(move |ctx: &BackendCtx| {
                let backend = LiveMaliBackend::open_live(pal, Some(ctx.sessions.clone()), Some(cache.clone()))?;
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
        shader_cache: Option<Arc<MidgardShaderCache>>,
    ) -> Result<Self, String>
    where
        M: Mmio + Send + 'static,
        A: Clone + 'static,
        C: Clock + Send + 'static,
        P: DisplayPresenter<C> + 'static,
    {
        Self::from_device_inner(dev, clock, input, first, presenter, sessions, shader_cache, HandoffRef::Global, HudSource::default(), None, None, None)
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
        shader_cache: Option<Arc<MidgardShaderCache>>,
        handoff: Arc<BootHandoff>,
    ) -> Result<Self, String>
    where
        M: Mmio + Send + 'static,
        A: Clone + 'static,
        C: Clock + Send + 'static,
        P: DisplayPresenter<C> + 'static,
    {
        Self::from_device_inner(dev, clock, input, first, presenter, sessions, shader_cache, HandoffRef::Local(handoff), HudSource::default(), None, None, None)
    }

    #[cfg(test)]
    fn from_device_with_hud<M,C,P>(dev: MaliDevice<M,A>, clock: C, input: I, first: FbTarget,
        presenter: impl FnOnce([u32;3]) -> Result<P,VopError>, handoff: Arc<BootHandoff>, source: HudSource) -> Result<Self,String>
    where M: Mmio + Send + 'static, A: Clone + 'static, C: Clock + Send + 'static, P: DisplayPresenter<C> + 'static {
        Self::from_device_inner(dev, clock, input, first, presenter, None, None, HandoffRef::Local(handoff),
            source, None, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn from_device_inner<M, C, P>(
        mut dev: MaliDevice<M, A>,
        clock: C,
        input: I,
        first: FbTarget,
        presenter: impl FnOnce([u32; 3]) -> Result<P, VopError>,
        sessions: Option<SessionNotify>,
        shader_cache: Option<Arc<MidgardShaderCache>>,
        handoff: HandoffRef,
        hud_source: HudSource,
        telemetry: Option<TelemetryHooks>,
        pal_probes: Option<PalProbes>,
        worker_init: Option<Box<dyn FnOnce() + Send>>,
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
            let dummy = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or("dummy texture allocation failed")?;
            allocated.push(dummy);
            dev.map_identity_and_flush(&clock, dummy.pa, dummy.len, MapFlags::GPU_CACHED_RO)
                .map_err(|e| format!("dummy texture map: {e:?}"))?;
            dev.mmu
                .flush_as(&dev.mmio, &clock, dev.as_nr, 0, MAX_GPU_VA, false)
                .map_err(|e| format!("scanout flush: {e:?}"))?;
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
            overlay: None,
            pending_present: None,
            deferred_present: None,
            shared: shared.clone(),
            handoff: handoff.clone(),
            retained_window: None,
            sessions,
        };
        start_tx.send(gpu).expect("new Mali worker waiting for device");
        Ok(Self {
            alloc,
            input,
            fb,
            dummy_tex: MaliTex {
                w: 1,
                h: 1,
                format: format::RGBA8,
                mali_format: MaliFormat::Rgba8Unorm,
                swizzle: swizzle::RGBA,
                bpp: 4,
                cpu: Vec::new(),
                stride: 16,
                buf: dummy,
            },
            transfers: Transfers::default(),
            textures: Default::default(),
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
            in_flight: 0,
            first_frame_presented: false,
            telemetry,
            pal_probes,
            shader_cache,
            cache_flush: None,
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
        self.session_incarnations.insert(sid, self.next_incarnation);
        self.next_incarnation
    }

    fn incarnation(&mut self, sid: u32) -> u64 {
        self.session_incarnations.get(&sid).copied().unwrap_or_else(|| self.open_incarnation(sid))
    }

    fn live(&self, world: &World, sid: u32, incarnation: u64) -> bool {
        self.session_incarnations.get(&sid) == Some(&incarnation) && world.session(sid).is_some()
    }

    fn receive(&mut self, event: WorkerEvent, world: Option<&mut World>) {
        COUNTERS.record_completion(&event);
        match event {
            WorkerEvent::Presented(p) => {
                if let Some(world) = world.filter(|w| self.live(w, p.sid, p.incarnation)) {
                    world.window_presented(p.sid, p.target, p.frame, p.gpu_ns, p.present_ns);
                    if !self.first_frame_presented {
                        self.first_frame_presented = true;
                        if let Some(cache) = &self.shader_cache {
                            self.cache_flush = cache.flush_async_if_dirty();
                        }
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
                }
            }
            WorkerEvent::DisplayHandoff { app_sid } => {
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
                self.in_flight -= 1;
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
        while self.in_flight != 0 {
            let event = {
                let completed = self.shared.completed.lock().unwrap();
                self.shared.completed_cv.wait_while(completed, |q| q.is_empty()).unwrap().pop_front().unwrap()
            };
            self.receive(event, world.as_deref_mut());
        }
    }

    /// Detach CPU writes and retirements at this position in the FIFO. Surviving
    /// GPU mappings are installed at the next frame, before its first submission.
    fn queue_transfers(&mut self) {
        let pending = &mut self.transfers;
        if pending.upload_ops.is_empty() && pending.retire_bufs.is_empty() {
            return;
        }
        if !pending.retire_bufs.is_empty() {
            pending.maps.retain(|(b, _)| !pending.retire_bufs.contains(b));
        }
        let maps = std::mem::take(&mut pending.maps);
        let work = std::mem::take(pending);
        pending.maps = maps;
        self.shared.enqueue(Work::Transfers(work));
    }

    fn queue_read(&mut self, source: ReadSource, rect: [u32; 4], reply: ReadReply) {
        self.queue_transfers();
        self.shared.enqueue(Work::Read { source, rect, reply });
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
        let key = if entry.lent_to != 0 {
            let (sid, id, _) = entry.val.base_frame?;
            (sid, *self.session_incarnations.get(&sid)?, id)
        } else {
            (s.id, incarnation, window)
        };
        (self.retained_window == Some(key))
            .then_some((ReadSource::Window(key), [0, 0, self.fb[0].width, self.fb[0].height]))
    }

    fn drain_input(&mut self, world: &mut World, sid: u32) {
        let mut evs = [VirtioInputEvent::default(); 64];
        let count = self.input.poll_events(&mut evs);
        if count == 0 {
            return;
        }
        let target_sid = self.active_session.unwrap_or(sid);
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
                    }
                    ABS_MT_TRACKING_ID => {
                        let slot = &mut self.input_state.slots[self.input_state.cur_slot];
                        slot.tracking_id = ev.value;
                        slot.changed = true;
                        self.input_state.touch_dirty = true;
                    }
                    ABS_MT_POSITION_X => {
                        let slot = &mut self.input_state.slots[self.input_state.cur_slot];
                        slot.x = ev.value as f32;
                        slot.changed = true;
                        self.input_state.touch_dirty = true;
                    }
                    ABS_MT_POSITION_Y => {
                        let slot = &mut self.input_state.slots[self.input_state.cur_slot];
                        slot.y = ev.value as f32;
                        slot.changed = true;
                        self.input_state.touch_dirty = true;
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

impl<A: GpuAlloc + Send, I: InputPoller> Gpu for MaliBackend<A,I>
{
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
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
            .alloc_gpu(alloc_bytes, PAGE_SIZE)
            .ok_or("MaliBackend: texture DMA allocation failed")?;
        self.transfers.maps.push((buf, MapFlags::GPU_CACHED_RW));
        t.bytes = buf.len as u64;
        if let Some(old) = self.textures.insert(
            (s.id, id),
            MaliTex { w, h, format: t.format, mali_format, swizzle: swiz, bpp, cpu:vec![0; alloc_bytes], stride, buf },
        ) {
            self.transfers.retire_bufs.push(old.buf);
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
        let Some(tex) = self.textures.get_mut(&(s.id, id)) else { return };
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
        for (y,row) in bytes.chunks_exact(row_bytes).enumerate() {
            let at = dst + y * stride;
            tex.cpu[at..at + row_bytes].copy_from_slice(row);
        }
        self.transfers.upload(buf, dst, stride, row_bytes, bytes);
    }

    fn texture_destroy(&mut self, sid: u32, id: Id) {
        if let Some(tex) = self.textures.remove(&(sid, id)) {
            self.transfers.retire_bufs.push(tex.buf);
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
        self.queue_read(ReadSource::Texture(image), rect, ReadReply::Session { sid: s.id, incarnation, req });
    }

    fn texture_share(&mut self, s: &mut Session, id: Id) {
        let handle = self
            .textures
            .get(&(s.id, id))
            .map_or(0, |t| t.buf.pa);
        s.events.texture_shared(id, handle);
    }

    fn texture_import(&mut self, _s: &mut Session, _id: Id, _handle: u64, _kind: u32) -> Option<TextureObj> {
        None
    }

    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String> {
        let kind = b.kind & buffer_kind::KIND_MASK;
        let size = b.size;
        let entry = if kind == buffer_kind::UNIFORM {
            MaliBuf { size, buf: None, cpu: Some(vec![0u8; size as usize]) }
        } else {
            let alloc_len = (size as usize).max(PAGE_SIZE);
            let gpu_buf = self.alloc
                .alloc_gpu(alloc_len, PAGE_SIZE)
                .ok_or("MaliBackend: buffer DMA allocation failed")?;
            let flags = if kind == buffer_kind::STORAGE {
                MapFlags::GPU_CACHED_RW
            } else {
                MapFlags::GPU_CACHED_RO
            };
            self.transfers.maps.push((gpu_buf,flags));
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
                self.transfers.retire_bufs.push(buf);
            }
        }
        Ok(())
    }

    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, _b: &mut BufferObj, parts: BufferParts<'_>) {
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
                    self.transfers.upload(gpu_buf,off,slice.len(),slice.len(),slice);
                }
            }
        }
    }

    fn buffer_destroy(&mut self, sid: u32, id: Id) {
        if let Some(old) = self.buffers.remove(&(sid, id)) {
            if let Some(buf) = old.buf {
                self.transfers.retire_bufs.push(buf);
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
        let scan_base = if s.app_key == F16_PROBE_APP_KEY && !blob.bindings.is_empty() {
            match blob.bindings.as_slice() {
                &[base] if F16_SCAN_BASES.iter().any(|&b| u32::from(b) == base) => Some(base as u8),
                _ => return PipeStatus::Failed("invalid f16 probe format binding".into()),
            }
        } else {
            None
        };
        let vs_len = bin.vertex.code_bytes.len().max(PAGE_SIZE);
        let fs_len = bin.fragment.code_bytes.len().max(PAGE_SIZE);
        let Some(vs_buf) = self.alloc.alloc_gpu(vs_len, PAGE_SIZE) else {
            return PipeStatus::Failed("MaliBackend: vertex shader DMA OOM".into());
        };
        let Some(fs_buf) = self.alloc.alloc_gpu(fs_len, PAGE_SIZE) else {
            self.alloc.free_gpu(vs_buf);
            return PipeStatus::Failed("MaliBackend: fragment shader DMA OOM".into());
        };
        self.alloc.write_buf(&vs_buf, 0, &bin.vertex.code_bytes);
        self.alloc.write_buf(&fs_buf, 0, &bin.fragment.code_bytes);
        self.transfers.maps.extend([(vs_buf,MapFlags::SHADER_RX),(fs_buf,MapFlags::SHADER_RX)]);

        let vs_stage = MaliStageCode {
            code_va: vs_buf.pa,
            first_tag: bin.vertex.first_tag as u8,
            work_reg_count: bin.vertex.work_reg_count,
            uniform_reg_count: bin.vertex.uniform_reg_count,
            uses_discard: false,
            reads_fragcoord: false,
        };
        let fs_stage = MaliStageCode {
            code_va: fs_buf.pa,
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
                if let Some(base) = scan_base.filter(|_| v.is_f16) {
                    AttributeMeta::with_raw_format(1, base + ((v.lanes - 1) << 3), swizzle, v.byte_offset)
                } else {
                    AttributeMeta::new(1, MaliFormat::lanes_for(v.lanes, v.is_f16), swizzle, v.byte_offset)
                }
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
                samplers,
            },
        ) {
            self.transfers.retire_bufs.push(old.vs_buf);
            self.transfers.retire_bufs.push(old.fs_buf);
        }
        PipeStatus::Ready
    }

    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        if let Some(old) = self.pipelines.remove(&(sid, id)) {
            self.transfers.retire_bufs.push(old.vs_buf);
            self.transfers.retire_bufs.push(old.fs_buf);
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
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % FRAME_SLOTS;
        let mut out = self.free_slots[slot].pop().unwrap_or_default();
        out.slot = slot as u8;
        out.sid = sid;
        out.incarnation = self.incarnation(sid);
        out.frame = frame;
        out.target = target;
        out.kind = kind;
        std::mem::swap(&mut self.transfers,&mut out.transfers);
        let mut deps = Vec::new();
        let mut total_draws_in_frame = 0;

        for pass in passes {
            if pass.kind != pass_kind::DRAW {
                continue;
            }
            let window = pass.color.iter().all(Id::is_none);
            let fb = if window {
                self.fb[0]
            } else {
                let cid = pass.color[0];
                let Some(tex) = self.textures.get(&(sid, cid)) else {
                    s.stale();
                    continue;
                };
                s.ledger.touch(Kind::Texture, cid.index, cid.gen, frame, now);
                let fmt = if tex.format == format::BGRA8 {
                    ColorTargetFormat::Bgra8888Linear
                } else {
                    ColorTargetFormat::Rgba8888Linear
                };
                FbTarget {buf:tex.buf,width:tex.w,height:tex.h,stride_bytes:tex.stride,format:fmt,owned:false}
            };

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
                for pt in &pipe.bin.textures {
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
                    out.textures.push(Texture2d::new_linear(
                        tex.w as u16,
                        tex.h as u16,
                        tex.mali_format,
                        tex.swizzle,
                        tex.buf.pa,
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
                let fs_stage = pipe.fs_stage;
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
                let (vertex_count, draw_start, index_buf) = if !d.ib.is_none() {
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
                    let idx_va = ib_gpu.pa + u64::from(d.index[0]) * elem_bytes;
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
                let v_shift = (32 - (vertex_count.max(1) - 1).leading_zeros()).min(31) as u8;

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
                    // Midgard `AttributeBuffer::Modulus` / `PotDivide` (`v_id % (1<<shift)`,
                    // `v_id >> shift`) only match `VertexTilerPrefix::pack_invocations` when
                    // `vertex_count` is a power of two (e.g. `vc=4` quads). For non-POT meshes
                    // drawn instanced (e.g. `DrawVector` `vc=174, ic=9` in menus), unroll into
                    // single-instance draws with `stride=0` on the instance attribute buffer so
                    // `padded_vertex_count` vs `2^v_shift` can never mismatch or overflow!
                    let unroll_non_pot = instances > 1 && !vertex_count.is_power_of_two();
                    let sub_count = if unroll_non_pot { instances } else { 1 };
                    for sub_idx in 0..sub_count {
                        let sub_first_row = first_row + sub_idx;
                        let sub_instances = if unroll_non_pot { 1 } else { instances };
                        let mut attrs = [AttributeBuffer::linear(0,0,0);2];
                        let mut staged_instance = None;
                        attrs[0] = if sub_instances > 1 {
                            AttributeBuffer::modulus(vb.1.pa, geom_stride.max(4), vb.0 as u32, v_shift)
                        } else {
                            AttributeBuffer::linear(vb.1.pa, geom_stride.max(4), vb.0 as u32)
                        };
                        if let Some((inst_size, inst_buf)) = inst_gpu {
                            let byte_off = u64::from(sub_first_row) * u64::from(inst_stride);
                            if byte_off >= inst_size {
                                continue;
                            }
                            let raw_pa = inst_buf.pa + byte_off;
                            let needs_stage = (raw_pa & 0x3F) != 0 || (inst_stride & 0xF) != 0;
                            if needs_stage {
                                // Stage unaligned or odd-stride instance rows into 16-byte-aligned
                                // slots of `cbuf_shadow` from L1-cached CPU shadow (zero uncached DMA reads!).
                                let padded_stride = inst_stride.next_multiple_of(16);
                                let avail_rows = ((inst_size - byte_off) / u64::from(inst_stride))
                                    .min(u64::from(sub_instances)) as usize;
                                let staged_bytes = avail_rows.max(1) * (padded_stride as usize);
                                let stage_off = out.cbuf_shadow.len().next_multiple_of(64);
                                let stage_end = stage_off + staged_bytes;
                                if out.cbuf_shadow.len() < stage_end {
                                    out.cbuf_shadow.resize(stage_end, 0);
                                }
                                let row_bytes = inst_stride as usize;
                                let pad_bytes = padded_stride as usize;
                                if let Some(cpu_src) = self.buffers.get(&(sid, d.inst.id)).and_then(|b| b.cpu.as_deref()) {
                                    let base_off = byte_off as usize;
                                    for r in 0..avail_rows {
                                        let s0 = base_off + r * row_bytes;
                                        let d0 = stage_off + r * pad_bytes;
                                        if s0 + row_bytes <= cpu_src.len() {
                                            out.cbuf_shadow[d0..d0 + row_bytes]
                                                .copy_from_slice(&cpu_src[s0..s0 + row_bytes]);
                                        }
                                    }
                                }
                                staged_instance = Some(stage_off);
                                if sub_instances == 1 {
                                    // `stride = 0` broadcasts this single instance row to every vertex!
                                    attrs[1] = AttributeBuffer::linear(
                                        0,
                                        0,
                                        staged_bytes as u32,
                                    );
                                } else {
                                    attrs[1] = AttributeBuffer::instanced_pot(
                                        0,
                                        padded_stride,
                                        staged_bytes as u32,
                                        v_shift,
                                    );
                                }
                            } else if sub_instances == 1 {
                                let avail = (inst_size - byte_off).min(u64::from(u32::MAX)) as u32;
                                attrs[1] = AttributeBuffer::linear(raw_pa, 0, avail);
                            } else {
                                let avail = (inst_size - byte_off).min(u64::from(u32::MAX)) as u32;
                                attrs[1] = AttributeBuffer::instanced_pot(
                                    raw_pa,
                                    inst_stride,
                                    avail,
                                    v_shift,
                                );
                            }
                        }
                        out.draws.push(PreparedDraw {
                            vs_stage,
                            fs_stage,
                            vertex_count,
                            instance_count: sub_instances,
                            draw_start,
                            index_buf,
                            attrs,
                            attr_len: 1 + usize::from(inst_gpu.is_some()),
                            attr_meta: attr_meta.clone(), vary_meta: vary_meta.clone(), varying_stride,
                            staged_instance, textures:textures.clone(),samplers:samplers.clone(),
                            bank:bank_off, ubos:ubos.clone(), blend, viewport:vp,
                        });
                        emitted_any = true;
                    }
                }
                if emitted_any {
                    s.stats.draws += 1;
                    total_draws_in_frame += 1;
                }
            }

            if clear_rgba.is_none() && first_draw == out.draws.len() { continue; }
            out.window_drawn |= window;
            out.passes.push(PreparedPass {window,fb,clear:clear_rgba,draws:first_draw..out.draws.len()});
        }

        s.stats.frames += 1;
        COUNTERS.frames.fetch_add(1,Ordering::Relaxed);
        COUNTERS.draws.fetch_add(total_draws_in_frame,Ordering::Relaxed);
        let window = out.window_drawn;
        let app_turn = window && kind & target::OVERLAY == 0 && !self.handoff.get().is_retired_boot(sid);
        if app_turn {
            self.retained_window = Some((sid, out.incarnation, target));
        }
        self.in_flight += 1;
        self.shared.enqueue(Work::Frame(out));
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
        self.queue_read(source, rect, ReadReply::Session { sid: s.id, incarnation, req });
    }

    fn window_closed(&mut self, sid: u32, id: Id) {
        if self.retained_window.is_some_and(|(owner, _, target)| owner == sid && target == id) {
            self.retained_window = None;
        }
    }
}

impl<A: GpuAlloc + Send, I: InputPoller> Backend for MaliBackend<A, I> {
    fn info(&self) -> HalInfo {
        let mut info = HalInfo {
            backend: backend_id::MALI,
            dialect: dialect::MIDGARD,
            flags: info_flags::DIRECT_DISPLAY | info_flags::DISPLAY_CLOCK,
            formats: (1 << format::RGBA8)
                | (1 << format::BGRA8)
                | (1 << format::R8)
                | (1 << format::RG8)
                | (1 << format::RGBA32F)
                | (1 << format::DEPTH32F),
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

    fn submit(&mut self, world: &mut World, session: u32, view: &CmdView) {
        self.incarnation(session);
        self.collect(Some(world));
        exec::submit(self, world, session, view);
    }

    fn step(&mut self, world: &mut World, session: u32) {
        exec::step_timers(world, session);
        self.drain_input(world, session);
        self.collect(Some(world));
        let now = world.now();
        if self.next_display_tick == 0 {
            self.next_display_tick = now.saturating_add(DISPLAY_PERIOD_NS);
        }
        if self.in_flight == 0 && now >= self.next_display_tick {
            self.next_display_tick = now.saturating_add(DISPLAY_PERIOD_NS);
            if !self.handoff.get().is_retired_boot(session) {
                frame_ready(world, session, now, self.next_display_tick);
            }
            if let Some(app_sid) = self.pending_app_session {
                if app_sid != session {
                    frame_ready(world, app_sid, now, self.next_display_tick);
                }
            }
        }
        if let (Some(p), Some(t)) = (self.pal_probes, self.telemetry) { p.stamp(t.on_ui_turn_begin); }
    }

    fn next_due(&self, world: &World, session: u32) -> Option<u64> {
        let timer_due = exec::next_timer(world, session);
        let has_window = world.session(session).is_some_and(|s| s.windows.iter_of(session).next().is_some());
        let display_due =
            (self.in_flight == 0 && has_window && self.next_display_tick > 0).then_some(self.next_display_tick);
        match (timer_due, display_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn window_pixels(&mut self, world: &mut World, session: u32, window: Option<Id>) -> Option<Pixels> {
        let s = world.session(session)?;
        let window = window.or_else(|| s.windows.keys_of(session).into_iter().next())?;
        let (source, rect) = self.window_source(s, window, *self.session_incarnations.get(&session)?)?;
        let (reply, rx) = mpsc::sync_channel(1);
        self.queue_read(source, rect, ReadReply::Host(reply));
        rx.recv().ok().flatten()
    }

    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> {
        Some(self)
    }

    fn session_opened(&mut self, _world: &mut World, session: u32) {
        self.open_incarnation(session);
        if session != makepad_hal::session::HOST {
            let boot_sid = self.handoff.get().boot_session();
            if boot_sid != 0 && session != boot_sid {
                // Keep display/input ownership on `boot_sid` until `app_sid` completes frame #1.
                self.pending_app_session = Some(session);
            } else {
                self.active_session = Some(session);
            }
        }
    }

    fn session_closed(&mut self, world: &mut World, session: u32) {
        self.session_incarnations.remove(&session);
        if self.retained_window.is_some_and(|(sid, _, _)| sid == session) {
            self.retained_window = None;
        }
        self.drain_worker(Some(world));
        if self.pending_app_session == Some(session) {
            self.pending_app_session = None;
        }
        self.handoff.get().on_session_closed(session);
        if self.active_session == Some(session) {
            let owner = self.handoff.get().display_owner();
            self.active_session = (owner != 0 && owner != session).then_some(owner);
        }
        self.textures.retain(|(sid, _), t| {
            if *sid == session {
                self.transfers.retire_bufs.push(t.buf);
            }
            *sid != session
        });
        self.buffers.retain(|(sid, _), b| {
            if *sid == session {
                self.transfers.retire_bufs.extend(b.buf);
            }
            *sid != session
        });
        self.pipelines.retain(|(sid, _), p| {
            if *sid == session {
                self.transfers.retire_bufs.extend([p.vs_buf, p.fs_buf]);
            }
            *sid != session
        });
        self.queue_transfers();
        exec::free_session(world, session);
    }

    fn before_exit(&mut self) {
        self.shutdown();
    }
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
        self.queue_transfers();
        self.shared.work.lock().unwrap().shutdown = true;
        self.shared.cv.notify_one();
        worker.join().expect("Mali worker failed");
        if let Some(flush) = self.cache_flush.take() {
            let _ = flush.join();
        }
        if self.shared.gpu_wedged.load(Ordering::Acquire) {
            return;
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
    struct Panel(Arc<AtomicBool>);
    impl Mmio for Panel {
        fn r32(&self, off: u32) -> u32 {
            if off == reg::INTR_RAW_STATUS0 && self.0.load(Ordering::Acquire) { bits::INTR_FS } else { 0 }
        }
        fn w32(&self, off: u32, v: u32) {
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

    struct Rig {
        backend: MaliBackend<CountAlloc,NoInput>,
        panel: Panel,
        clock: SharedClock,
        input: Arc<Mutex<JitHudInput>>,
        handoff: Arc<BootHandoff>,
    }
    impl Rig {
        fn new(mode:HudMode,w:u32,h:u32) -> Self {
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
            let mut backend = MaliBackend::from_device_with_hud(dev,clock.clone(),NoInput,first,
                |bus| VopPresenter::new(panel.clone(),bus),handoff.clone(),source).unwrap();
            backend.alloc.targets.set(backend.fb.map(|f| f.buf.pa)).unwrap();
            for (i,fb) in backend.fb.iter().enumerate() {
                let bg:Vec<u8> = (0..fb.stride_bytes*h).map(|p| (p as u8).wrapping_add(17*i as u8)).collect();
                backend.alloc.raw.write_buf(&fb.buf,0,&bg);
            }
            Self {backend,panel,clock,input,handoff}
        }
        fn frame(&mut self,sid:u32) {
            let fb = self.backend.fb[0];
            let pkt = FramePacketBuf { sid, frame:1,window_drawn:true,
                passes:vec![PreparedPass { fb,window:true,clear:Some([0.3,0.2,0.4,1.]),draws:0..0 }],..Default::default() };
            self.backend.in_flight += 1;
            self.backend.shared.enqueue(Work::Frame(pkt));
            self.backend.drain_worker(None);
        }
        fn bytes(&self,index:usize) -> Vec<u8> {
            let fb = self.backend.fb[index];
            let mut out = vec![0;(fb.height*fb.stride_bytes) as usize];
            self.backend.alloc.raw.read_buf(&fb.buf,0,&mut out);
            out
        }
        fn rect_bytes(&self,index:usize) -> Vec<u8> {
            let fb = self.backend.fb[index];
            let r = HudRect::top_right(fb.width,fb.height).unwrap();
            self.bytes(index).chunks_exact(fb.stride_bytes as usize).skip(r.y as usize).take(r.h as usize)
                .flat_map(|row| row[r.x as usize*4..(r.x+r.w) as usize*4].iter().copied()).collect()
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
            let queue = shared.work.lock().unwrap();
            let seq = shared.hud_wake_seq.fetch_add(1,Ordering::Release)+1;
            shared.cv.notify_all();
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
            self.backend.shared.enqueue(Work::Read { source:ReadSource::Window((u32::MAX,0,Id::NONE)),
                rect:[0,0,1,1],reply:ReadReply::Host(tx) });
            assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap().is_none());
        }
    }

    #[test]
    fn hal_mali_hud_autohide_draws_on_stall_and_restores_clean_backing_bit_for_bit() {
        let mut r = Rig::new(HudMode::AutoHide,320,80);
        r.frame(17);
        let clean = r.bytes(1);
        r.stall(24_180);
        r.fence();
        assert_eq!(r.traffic(),(0,0),"pending flip must block idle writes");
        r.latch();
        let painted = r.bytes(1);
        assert!(painted != clean);
        let n = 288*44*4;
        assert_eq!(r.traffic(),(n,n));
        r.stall(25_200);
        r.tick();
        assert!(r.bytes(1) != painted,"changed function count while the app was frozen");
        assert_eq!(r.traffic(),(n,2*n));
        r.tick();
        assert_eq!(r.traffic(),(n,2*n),"unchanged stall frame should not write");
        let active = r.clock.now_ns();
        *r.input.lock().unwrap() = JitHudInput { compiled_fns:25_200,..Default::default() };
        r.clock.0.now.store(active+799_000_000,Ordering::Relaxed);
        r.tick();
        assert!(r.bytes(1) != clean,"hold lasts 800 ms");
        r.clock.0.now.store(active+1_000_000_000,Ordering::Relaxed);
        r.tick();
        assert!(r.bytes(1) == clean,"restored stride, unused channel and corners");
        let hidden = r.traffic();
        r.tick();
        assert_eq!(r.traffic(),hidden);
        let clean2 = r.rect_bytes(2);
        r.stall(26_000);
        r.frame(17);
        assert!(r.rect_bytes(2) != clean2);
        r.latch();
        *r.input.lock().unwrap() = JitHudInput {compiled_fns:26_000,..Default::default()};
        r.clock.wait(1_000_000_000);
        r.tick();
        assert!(r.rect_bytes(2) == clean2,"restore must use the new GPU frame's backing");
    }

    #[test]
    fn hal_mali_hud_always_live_draws_pill_on_frame_with_zero_full_readback_and_updates_on_stall() {
        let mut r = Rig::new(HudMode::AlwaysLive,320,80);
        let scanning = r.bytes(0);
        let clean = r.rect_bytes(1);
        r.frame(17);
        assert!(r.bytes(0) == scanning,"active frame must only change draw target");
        assert!(r.rect_bytes(1) != clean);
        let n = 288*44*4;
        assert_eq!(r.traffic(),(1024,n));
        r.latch();
        assert_eq!(r.traffic(),(1024,n));
        r.stall(100);
        r.tick();
        let painted = r.rect_bytes(1);
        r.stall(200);
        r.tick();
        let repaint = r.rect_bytes(1);
        assert!(repaint != painted);
        for y in (0..8).chain(36..44) {
            for x in [0,280] {
                let off = (y*288+x)*4;
                assert_eq!(&repaint[off..off+32],&painted[off..off+32],"AA compounded at ({x},{y})");
            }
        }
        assert_eq!(r.traffic(),(1024,3*n));
    }

    #[test]
    fn hal_mali_hud_skips_boot_splash_session_until_app_handoff() {
        let mut r = Rig::new(HudMode::AlwaysLive,320,80);
        r.handoff.set_boot_splash_session(17);
        r.stall(25_000);
        let clean = r.rect_bytes(1);
        r.frame(17);
        r.panel.0.store(true,Ordering::Release);
        r.fence();
        assert_eq!(r.traffic(),(0,0));
        assert!(r.rect_bytes(1) == clean);
        r.frame(18);
        assert_eq!(r.handoff.boot_session(),0);
        assert_eq!(r.traffic(),(1024,288*44*4));
    }
    #[test]
    fn hal_mali_hud_ignores_small_framebuffers_without_allocating() {
        let mut r = Rig::new(HudMode::AlwaysLive,128,64);
        let hud = HudOverlay::new(r.backend.fb[0],HudSource::default());
        assert_eq!((hud.backing.capacity(),hud.stage.capacity(),hud.row_bytes.capacity()),(0,0,0));
        r.stall(30_000);
        r.frame(17);
        r.latch();
        assert_eq!(r.traffic(),(0,0));
    }
}
