// SPDX-License-Identifier: MIT OR Apache-2.0
//! Makepad HAL renderer for the t8132 G16G.
//! The board registers a factory with its coherent DMA/MMIO transport and
//! linear scanout buffers, and gives the backend a resident worker
//! ([`AgxBackend::with_worker`]) so the queue advances without any app's pump.
extern crate alloc;

#[cfg(test)]
#[path = "hal_agx/mock.rs"]
pub mod mock;
#[path = "hal_agx/backend.rs"]
mod backend;
#[path = "hal_agx/input_queue.rs"]
mod input_queue;
#[path = "hal_agx/device.rs"]
mod device;
#[path = "hal_agx/pass.rs"]
mod pass;
#[path = "hal_agx/profile.rs"]
mod profile;
#[path = "hal_agx/scanout.rs"]
mod scanout;
#[path = "hal_agx/input.rs"]
mod input;
#[path = "hal_agx/virtual_screen.rs"]
mod virtual_screen;
#[path = "hal_agx/costs.rs"]
mod costs;
#[path = "hal_agx/copy.rs"]
mod copy;

pub use backend::AgxBackend;
pub use input_queue::{InputQueue, InputRecord};
pub use device::AgxDevice;
pub use input::AgxInputInbox;
pub use device::{UnifiedMapping, UnifiedPages};
pub use device::compute::{ComputeBudget, ComputeDispatch, ComputeKernel};
pub use apple_agx::apple9::desc::AgxCdmEncoder;
use device::{CommandSpace, PassTiming, Space, Submitted, DATA};
use pass::{Linkage, RecordedPass};
use scanout::Scanout;
use costs::{DesktopCosts, FrameCost};
use copy::ImageCopy;
use virtual_screen::{MonitorPicture, RetiredScreen, ScreenChange, ScreenEpoch, VirtualScreen};
pub use scanout::{AgxPresentedSurface, AgxSurfaceRead};

use apple_agx::{AgxMmio, GfxRtkitTransport, LinearSurfaceTarget, PixelFormat, Texture2dDesc, TextureLayoutKind, UatMemory};
use apple_agx::uat::UAT_PAGE_SIZE;
use apple_agx::payload::ZlsBuffer;
use apple_agx::ring::is_stamp_reached;
use makepad_hal::clipboard::ClipboardData;
use makepad_hal::direct::{self, LinuxDisplayOutput, LinuxDisplaySnapshot, VirtualDisplay, VirtualPanels};
use makepad_hal::types::clock_ns;
use makepad_hal::{Backend, BackendCtx, Doorbell, Hal, PipelinesAhead, SessionBells, buffers::{CmdView, PipelineBlob}, completion::{Answer, CompletionReply}, exec::{self, Gpu, PipeStatus, SubmittedFrame},
    session::{BufferObj, Session, TextureObj, World}, types::*};
use makepad_os_wm::input::{evdev_to_keycode, keycode, keycode_to_ascii};
use makepad_os_agx_isa::{AgxArch, AgxDrawBinary, ColorTarget, binary::{COMPILER_ABI_VERSION, G16G}, shader_cache::AgxShaderCache};
use makepad_shader::{shader_ir::IrModule, shader_output::ShaderOutput, shader_types::ShaderTypes};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
};

pub const BACKEND_ID: u32 = makepad_hal::backend_id::AGX;
pub const DIALECT: u32 = makepad_hal::dialect::AGX;
const UNIFORM_ALIGN: u32 = 16;
const DEFAULT_DISPLAY_PERIOD_NS: u64 = 16_666_667;
const BUSY_POLL_NS: u64 = 250_000;

static ON_APP_FIRST_FRAME: Mutex<Option<fn(u64)>> = Mutex::new(None);
static ON_APP_FIRST_FRAME_ARMED: AtomicBool = AtomicBool::new(false);
/// How often [`on_app_first_frame_callback`] registered; changes under `ON_APP_FIRST_FRAME`.
static APP_LAUNCHES: AtomicU64 = AtomicU64::new(0);
/// A `fn()` taken once, right before the first app frame goes to scanout; 0: none.
static ON_APP_PRE_FIRST_FRAME: AtomicUsize = AtomicUsize::new(0);
static DISPLAY_PERIOD_NS: AtomicU64 = AtomicU64::new(DEFAULT_DISPLAY_PERIOD_NS);
static SCANOUT: Scanout = Scanout::new();
static INJECTED_INPUT: Mutex<InputQueue<AgxInputEvent>> = Mutex::new(InputQueue::new(INJECTED_INPUT_COALESCE_AT));
const INJECTED_INPUT_COALESCE_AT: usize = 512;
static MONO_EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
static UI_ACTIVITY: UiActivity = UiActivity::new();

// One boot's launch marks on the HAL clock (`clock_ns`: the PAL monotonic clock on MakepadOS,
// as the boot's other marks). Each keeps its first value, taken only after `begin_boot_prof`.
static BOOT_T0_NS: OnceLock<u64> = OnceLock::new();
static APP_MAIN_ENTER_NS: AtomicU64 = AtomicU64::new(0);
static AGX_OPEN_BEGIN_NS: AtomicU64 = AtomicU64::new(0);
static AGX_OPEN_END_NS: AtomicU64 = AtomicU64::new(0);
static APP_GPU_NS: AtomicU64 = AtomicU64::new(0);
static FIRST_SUBMIT_NS: AtomicU64 = AtomicU64::new(0);
static FIRST_PRESENT_NS: AtomicU64 = AtomicU64::new(0);
static SHADER_CALLS: AtomicU64 = AtomicU64::new(0);
static SHADER_NS: AtomicU64 = AtomicU64::new(0);

pub fn begin_boot_prof() {
    BOOT_T0_NS.get_or_init(clock_ns);
}

fn boot_mark(stamp: &AtomicU64, now: impl FnOnce() -> u64) {
    if stamp.load(Ordering::Relaxed) == 0 && BOOT_T0_NS.get().is_some() {
        let _ = stamp.compare_exchange(0, now(), Ordering::Relaxed, Ordering::Relaxed);
    }
}

pub fn boot_app_enter() {
    boot_mark(&APP_MAIN_ENTER_NS, clock_ns);
}

/// True once the desktop app queued its first GPU work (after `begin_boot_prof`): the host
/// opened the device before the launch.
pub fn boot_app_gpu_done() -> bool {
    APP_GPU_NS.load(Ordering::Relaxed) != 0
}

/// True once the desktop app's first window pass went to the firmware (after `begin_boot_prof`).
pub fn boot_first_submit_done() -> bool {
    FIRST_SUBMIT_NS.load(Ordering::Relaxed) != 0
}

/// One boot's GPU marks, absolute on the HAL clock; 0 for a step not reached.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BootMarks {
    pub open_begin_ns: u64,
    pub open_end_ns: u64,
    pub app_gpu_ns: u64,
    pub first_submit_ns: u64,
}

pub fn boot_marks() -> BootMarks {
    BootMarks {
        open_begin_ns: AGX_OPEN_BEGIN_NS.load(Ordering::Relaxed),
        open_end_ns: AGX_OPEN_END_NS.load(Ordering::Relaxed),
        app_gpu_ns: APP_GPU_NS.load(Ordering::Relaxed),
        first_submit_ns: FIRST_SUBMIT_NS.load(Ordering::Relaxed),
    }
}

fn profiling_shaders() -> bool {
    BOOT_T0_NS.get().is_some() && FIRST_PRESENT_NS.load(Ordering::Relaxed) == 0
}

/// The ISA cache answers a lookup and a compile alike: `shader_ms` is both, until first present.
pub fn boot_prof_summary() -> String {
    let t0 = BOOT_T0_NS.get().copied().unwrap_or(0);
    let elapsed = |stamp: &AtomicU64| match stamp.load(Ordering::Relaxed) {
        0 => "-".to_owned(),
        ns => ns.saturating_sub(t0).to_string(),
    };
    let cache = CACHE.get().map(|cache| cache.stats()).unwrap_or_default();
    format!("[boot-prof] hal-agx: app_main_enter_ns={} agx_open_begin_ns={} agx_open_end_ns={} app_gpu_ns={} shader_calls={} shader_ms={:.2} first_submit_ns={} first_present_ns={} shader_hits={} shader_misses={} shader_loaded={} shader_load_ms={:.2}",
        elapsed(&APP_MAIN_ENTER_NS), elapsed(&AGX_OPEN_BEGIN_NS), elapsed(&AGX_OPEN_END_NS), elapsed(&APP_GPU_NS),
        SHADER_CALLS.load(Ordering::Relaxed), SHADER_NS.load(Ordering::Relaxed) as f64 / 1e6,
        elapsed(&FIRST_SUBMIT_NS), elapsed(&FIRST_PRESENT_NS),
        cache.hits, cache.misses, cache.loaded, cache.load_time.as_secs_f64() * 1e3)
}

fn compile_agx_cached(output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes) -> Result<Vec<u8>, String> {
    let cache = CACHE.get().expect("registered AGX compiler");
    if !profiling_shaders() { return cache.compile_or_lookup(output, ir, types); }
    let start = clock_ns();
    let result = cache.compile_or_lookup(output, ir, types);
    SHADER_CALLS.fetch_add(1, Ordering::Relaxed);
    SHADER_NS.fetch_add(clock_ns().saturating_sub(start), Ordering::Relaxed);
    result
}

fn mono_now_ns() -> u64 {
    MONO_EPOCH.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

/// Whether the person or the desktop needs the machine: input, or frames that miss their budget.
struct UiActivity {
    /// The last sign of it on the caller's clock; 0: none.
    last_ns: AtomicU64,
    /// Desktop frames over budget in a row.
    slow: AtomicU32,
}

impl UiActivity {
    /// How long one sign counts.
    const WINDOW_NS: u64 = 100_000_000;
    /// One late frame is a hiccup; this many in a row are a desktop short of time.
    const SLOW_FRAMES: u32 = 3;

    const fn new() -> Self { Self { last_ns: AtomicU64::new(0), slow: AtomicU32::new(0) } }

    /// Input and render threads note at once: the latest sign stays.
    fn note(&self, now: u64) { self.last_ns.fetch_max(now.max(1), Ordering::Release); }

    /// A desktop frame that took `work_ns` reached the display. Only the render worker calls this.
    fn frame(&self, work_ns: u64, budget_ns: u64, now: u64) {
        let slow = if work_ns > budget_ns { self.slow.load(Ordering::Relaxed).saturating_add(1) } else { 0 };
        self.slow.store(slow, Ordering::Relaxed);
        if slow >= Self::SLOW_FRAMES { self.note(now); }
    }

    fn is_busy(&self, now: u64) -> bool {
        let last = self.last_ns.load(Ordering::Acquire);
        last != 0 && now.saturating_sub(last) < Self::WINDOW_NS
    }
}

/// Records foreground UI input (lock-free, one atomic update).
pub fn note_ui_activity() {
    UI_ACTIVITY.note(mono_now_ns());
}

/// Lock-free foreground busy probe for Relax's background O3 baseline and cache pre-warm workers:
/// the person is at the controls, or the desktop keeps missing its frame budget. A desktop that
/// draws within it leaves the other cores to them.
pub fn is_ui_busy() -> bool {
    UI_ACTIVITY.is_busy(mono_now_ns())
}

/// Enqueues a synthetic input event (e.g. from DeskLink remote input) for the active AGX session.
pub fn inject_input_event(ev: AgxInputEvent) {
    note_ui_activity();
    injected_input().push(ev);
}

fn injected_input() -> std::sync::MutexGuard<'static, InputQueue<AgxInputEvent>> {
    INJECTED_INPUT.lock().unwrap_or_else(|p| p.into_inner())
}

/// A first application frame on the display, on its way to the callback of the launch it ended.
struct FirstFrame { at_ns: u64, launch: u64 }

impl FirstFrame {
    fn now(at_ns: u64) -> Self { Self { at_ns, launch: APP_LAUNCHES.load(Ordering::Acquire) } }

    /// Calls the callback unless a later launch registered its own, which this frame says nothing
    /// about. A launch that registers meanwhile waits for the call to end.
    fn deliver(self) {
        let callback = ON_APP_FIRST_FRAME.lock().unwrap_or_else(|p| p.into_inner());
        if self.launch != APP_LAUNCHES.load(Ordering::Acquire) { return; }
        if let Some(callback) = *callback { callback(self.at_ns); }
    }
}

/// Runs the pre-first-frame callback, at most once.
fn app_pre_first_frame() {
    let callback = ON_APP_PRE_FIRST_FRAME.swap(0, Ordering::AcqRel);
    if callback != 0 {
        // SAFETY: only `on_app_pre_first_frame_callback` stores here, and it stores a `fn()`.
        let callback: fn() = unsafe { core::mem::transmute(callback) };
        callback();
    }
}

pub fn try_read_presented_surface() -> Option<AgxSurfaceRead<'static>> {
    SCANOUT.try_read()
}

type Capture = std::sync::mpsc::SyncSender<makepad_hal::Pixels>;

thread_local! {
    // Hal::submit records synchronously. Hand the reply port to the queued
    // snapshot so its result never enters the app's event queue.
    static CAPTURE: std::cell::Cell<Option<Capture>> = const { std::cell::Cell::new(None) };
}

/// The last completed frame of a window whose session is not the caller's: its own image, or the
/// display when the session has it. Called on the inspect thread. Wait for the worker only outside the HAL locks.
pub fn window_pixels(hal: &Hal, sid: u32, window: Id, timeout: std::time::Duration) -> Option<makepad_hal::Pixels> {
    if hal.backend_info()?.backend != BACKEND_ID { return None; }
    let mut cmd = makepad_hal::CmdWriter::new(sid);
    cmd.snapshot(window, 0);
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    CAPTURE.set(Some(send));
    hal.submit(&cmd.buf());
    // A close racing the submission can consume the command before recording.
    CAPTURE.set(None);
    makepad_hal::may_wait();
    receive.recv_timeout(timeout).ok()
}

/// The display clock's cadence, as the scanout's monitor reports it.
pub fn set_display_period_ns(period_ns: u64) {
    if period_ns >= 1_000_000 {
        DISPLAY_PERIOD_NS.store(period_ns, Ordering::Release);
    }
}

fn display_period_ns() -> u64 {
    DISPLAY_PERIOD_NS.load(Ordering::Acquire)
}

/// Register a one-shot callback invoked right before the first application frame goes to
/// scanout, on the thread that queues it: the boot splash ends its last frame there. It must not
/// take a lock of this backend's.
pub fn on_app_pre_first_frame_callback(cb: fn()) {
    ON_APP_PRE_FIRST_FRAME.store(cb as usize, Ordering::Release);
}

/// Register a one-shot callback invoked with the monotonic timestamp (`ns`) on the first
/// presented application frame (used by `app_boot` to release the boot splash & commit caches).
/// A replacement registers after the run before it closed, whose frames then count no more. The
/// callback must not register another.
pub fn on_app_first_frame_callback(cb: fn(u64)) {
    let mut callback = ON_APP_FIRST_FRAME.lock().unwrap_or_else(|p| p.into_inner());
    *callback = Some(cb);
    APP_LAUNCHES.fetch_add(1, Ordering::AcqRel);
    ON_APP_FIRST_FRAME_ARMED.store(true, Ordering::Release);
}

/// Minimal Linux evdev-style input event passed from a board's USB/HID poller into `AgxBackend`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgxInputEvent {
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

impl InputRecord for AgxInputEvent {
    fn parts(&self) -> (u16, u16, i32) { (self.event_type, self.code, self.value) }
    fn with_value(self, value: i32) -> Self { Self { value, ..self } }
}

/// Non-blocking input event poller seam (live kernel USB-C HID or no-op in host tests).
pub trait AgxInputPoller: Send {
    fn set_session(&mut self, _owner: Option<u32>) {}
    /// How often the desktop's pump polls although nothing rings it: a source without a bell of
    /// its own, or a board whose watchdog takes the poll as the UI's sign of life. None: never.
    fn poll_every_ns(&self) -> Option<u64> { None }
    fn poll_events(&mut self, out: &mut [AgxInputEvent]) -> usize;
}

pub struct NoAgxInput;
impl AgxInputPoller for NoAgxInput {
    fn poll_events(&mut self, _out: &mut [AgxInputEvent]) -> usize { 0 }
}

#[derive(Default)]
struct PointerState {
    x: f64,
    y: f64,
    mods: u32,
    dirty: bool,
    wheel: makepad_os_wm::input::WheelReport,
}

fn error(e: impl std::fmt::Debug) -> String { format!("AGX: {e:?}") }

/// How long ago one presented frame's steps happened, and how long the GPU held it. Ages, so
/// the receiver can place them on its own clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgxFrameTiming {
    pub frame: u64,
    /// Since the HAL accepted the frame.
    pub begin_age_ns: u64,
    /// Since its first pass went to the firmware.
    pub submit_age_ns: u64,
    /// Since its last pass was seen retired.
    pub done_age_ns: u64,
    /// Submission to observed retirement, summed over the passes: includes the poll delay.
    pub gpu_ns: u64,
    pub target_frame_ns: u64,
}

static FRAME_TIMING: OnceLock<fn(AgxFrameTiming)> = OnceLock::new();

/// Installs the sink of presented frames' timings. It runs on the render path: it must not
/// block or allocate. The first sink stays.
pub fn on_frame_timing(sink: fn(AgxFrameTiming)) {
    let _ = FRAME_TIMING.set(sink);
}

/// Display-owned DMA pages, contiguous for the page-rounded height times stride.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgxFramebuffer {
    pub pa: u64,
    pub gpu_va: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
}

impl AgxFramebuffer {
    fn bytes(self) -> u64 { (u64::from(self.height)*u64::from(self.stride)).next_multiple_of(UAT_PAGE_SIZE) }

    fn surface(self) -> Result<LinearSurfaceTarget, String> {
        if !matches!(self.format, PixelFormat::X8R8G8B8Unorm | PixelFormat::B8G8R8A8Unorm | PixelFormat::R8G8B8A8Unorm) {
            return Err("unsupported AGX scanout format".into());
        }
        LinearSurfaceTarget::new(self.gpu_va, self.width, self.height, self.stride, self.format).map_err(error)
    }
}

/// The output row of the one monitor the DCP drives.
pub const DISPLAY_OUTPUT: &str = "HDMI-A-1";
/// Its bus token in saved display profiles.
pub const DISPLAY_BUS: &str = "soc:apple-dcp";

/// `(width, height, refresh in millihertz)`.
pub type AgxMode = (u32, u32, u32);

/// What the display adapter knows of its monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgxDisplay {
    /// Changes whenever the mode on the wire or the mode list does.
    pub generation: u64,
    /// The monitor's own name, empty when it gives none.
    pub monitor: String,
    pub fingerprint: u64,
    /// The mode on the wire. The scanout buffers can have another size, which the display scales.
    pub active: AgxMode,
    pub native: Option<AgxMode>,
    pub modes: Vec<AgxMode>,
    /// The display clock period while this mode is active.
    pub period_ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgxModeChange {
    /// The switch is running: ask again next turn.
    Pending,
    /// The mode is on screen. [`AgxScanoutTarget::buffers`] and
    /// [`AgxScanoutTarget::display`] describe it.
    Applied,
}

/// The display adapter keeps these buffers pinned. An acquired index is
/// exclusively writable until present. Wake the HAL on display release and
/// AGX IRQ using the notify callback supplied to the backend factory.
pub trait AgxScanoutTarget: Send {
    /// Framebuffer descriptions, stable between mode changes. A buffer keeps its pages and
    /// `gpu_va` for this backend's lifetime; a mode of another size brings other buffers.
    fn buffers(&self) -> &[AgxFramebuffer];
    /// Return a writable buffer, or None while the display owns every buffer.
    fn acquire(&mut self) -> Result<Option<usize>, String>;
    /// Transfer the acquired buffer to the display after GPU retirement.
    fn present(&mut self, index: usize) -> Result<(), String>;
    /// Return a retired buffer without displaying it when the owner closes.
    fn release(&mut self, index: usize);
    /// The monitor and its modes. None for a display that reports none.
    fn display(&self) -> Option<AgxDisplay> { None }
    /// Start or continue a switch to one of [`AgxDisplay::modes`]. Never waits: it is called
    /// again every turn while it answers [`AgxModeChange::Pending`], with no buffer acquired
    /// and nothing drawing. After an error the display shows the mode it describes.
    fn set_mode(&mut self, _mode: AgxMode) -> Result<AgxModeChange, String> {
        Err("this display has no modesetting".into())
    }
    /// The display's VSync clock. None for a display that reports none: the HAL then
    /// ticks on its own period.
    fn vsync_clock(&self) -> Option<VsyncClock> { None }
    /// The GPU is lost and this board cannot start it again: no frame will ever be presented.
    /// The display adapter hands the machine to its watchdog.
    fn gpu_lost(&mut self) {}
}

/// Lock-free: `(swaps put on screen, monotonic ns of the newest)` on the HAL clock, or None
/// before the first.
pub type VsyncClock = Arc<dyn Fn() -> Option<(u64, u64)> + Send + Sync>;

/// The HAL's inventory: the output rows of the one monitor and of the virtual display while it
/// is the desktop, and the screen the desktop draws at `render` pixels.
pub fn display_snapshot(display: Option<&AgxDisplay>, virtual_display: Option<VirtualDisplay>, render: (u32, u32)) -> LinuxDisplaySnapshot {
    let mode = |(width, height, mhz): AgxMode| (width, height, f64::from(mhz) / 1000.0);
    let monitor = display.map(|display| {
        let (width, height, refresh_hz) = mode(display.active);
        LinuxDisplayOutput {
            name: DISPLAY_OUTPUT.into(), monitor: display.monitor.clone(), fingerprint: display.fingerprint,
            width, height, refresh_hz, active: true, status: "active".into(),
            native: display.native.map(mode), modes: direct::normalize_modes(display.modes.iter().copied().map(mode)),
            pci: Some(DISPLAY_BUS.into()), ..Default::default()
        }
    });
    let mut snapshot = direct::single_screen_snapshot(monitor.into_iter().collect(), virtual_display);
    for screen in &mut snapshot.screens {
        (screen.width, screen.height) = render;
    }
    snapshot.paced_by = virtual_display.map(|_| direct::VIRTUAL_OUTPUT.into());
    snapshot
}

/// The monitor's mode a `WxH` or `WxH@Hz` request names; none asks for its native mode.
#[cfg(any(target_os = "linux", test))]
fn resolve_mode(display: &AgxDisplay, mode: Option<&str>) -> Result<AgxMode, String> {
    let Some(text) = mode.map(str::trim).filter(|m| !m.is_empty()) else {
        return display.native.or_else(|| display.modes.first().copied()).ok_or_else(|| "the monitor lists no modes".to_string());
    };
    let (width, height, hz) = direct::parse_mode_string(text)
        .ok_or_else(|| format!("{text:?} is not a display mode: use WxH or WxH@Hz"))?;
    let rate = |m: &AgxMode| f64::from(m.2) / 1000.0;
    let listed: Vec<_> = display.modes.iter().map(|m| (m.0, m.1, rate(m))).collect();
    direct::match_mode_rate(&listed, width, height, hz)
        .and_then(|wanted| display.modes.iter().copied().find(|m| (m.0, m.1) == (width, height) && rate(m) == wanted))
        .ok_or_else(|| format!("the monitor does not offer {text}"))
}

static CACHE: OnceLock<AgxShaderCache> = OnceLock::new();

/// The board supplies a cache path before registration. Host instances stay in memory.
pub fn open_shader_cache(path: &std::path::Path) {
    CACHE.get_or_init(|| AgxShaderCache::open(COMPILER_ABI_VERSION, G16G.into(), path));
}

pub fn start_shader_writer() {
    if let Some(cache) = CACHE.get() { cache.start_writer(); }
}

pub fn register<M, R, T, S>(hal: &Hal, open: impl Fn(&BackendCtx) -> Result<AgxBackend<M,R,T,S>,String> + Send + Sync + 'static)
where M: AgxMmio + Send + 'static, R: UatMemory + Send + 'static, T: GfxRtkitTransport + Send + 'static, S: AgxScanoutTarget + 'static
{
    use makepad_script::shader_compile::register_global_draw_dialect;
    CACHE.get_or_init(|| AgxShaderCache::in_memory(COMPILER_ABI_VERSION, G16G.into()));
    register_global_draw_dialect(DIALECT, compile_agx_cached);
    hal.register_backend(BACKEND_ID, Box::new(move |ctx| {
        boot_mark(&AGX_OPEN_BEGIN_NS, clock_ns);
        let backend = open(ctx)?;
        boot_mark(&AGX_OPEN_END_NS, clock_ns);
        Ok(Box::new(backend))
    }));
}

#[derive(Clone, Copy)]
struct Allocation { va: u64, size: u64 }

/// A VA range becomes available again after its last submission retires.
struct Heap { free: BTreeMap<u64,u64> }

impl Heap {
    fn new(base: u64, limit: u64) -> Self {
        Self { free: BTreeMap::from([(base, limit - base)]) }
    }

    fn exclude(&mut self, start: u64, end: u64) {
        let spans: Vec<_> = self.free.range(..end)
            .filter(|&(&va, &size)| va + size > start).map(|(&va, &size)| (va, va + size)).collect();
        for (va, limit) in spans {
            self.free.remove(&va);
            if va < start { self.free.insert(va, start - va); }
            if limit > end { self.free.insert(end, limit - end); }
        }
    }

    fn take(&mut self, bytes: u64) -> Result<Allocation, String> {
        let size = bytes.max(1).checked_next_multiple_of(UAT_PAGE_SIZE).ok_or("AGX allocation overflow")?;
        let (&va,&available) = self.free.iter().find(|(_,len)| **len >= size).ok_or("AGX VA aperture exhausted")?;
        self.free.remove(&va);
        if available > size { self.free.insert(va+size, available-size); }
        Ok(Allocation {va,size})
    }

    fn release(&mut self, a: Allocation) {
        let (mut va, mut size) = (a.va, a.size);
        if let Some(after) = self.free.remove(&(va+size)) { size += after; }
        if let Some((&before,&len)) = self.free.range(..va).next_back() {
            if before+len == va { self.free.remove(&before); va = before; size += len; }
        }
        self.free.insert(va,size);
    }
}

/// Uniform blocks pack into each draw's bank on the CPU, so they never get GPU pages.
/// Every other buffer lives only on the GPU.
enum BufferStore { Gpu(Allocation), Host(Vec<u8>) }

struct Buffer {
    store: BufferStore,
    size: u64,
    kind: u16,
    indices: IndexBounds,
}

/// The least and largest index of a run, `min` above `max` for a run without any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IndexSpan { min: u32, max: u32 }

impl IndexSpan {
    const NONE: Self = Self { min: u32::MAX, max: 0 };
    const ZERO: Self = Self { min: 0, max: 0 };
    const UNKNOWN: Self = Self { min: 0, max: u32::MAX };

    /// The spans of little-endian indices, whole ones from the start of `bytes`.
    fn of_bytes(bytes: &[u8], wide: bool) -> [Self; 2] {
        if wide { Self::of(bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])), u32::MAX) }
        else { Self::of(bytes.chunks_exact(2).map(|c| u32::from(u16::from_le_bytes([c[0], c[1]]))), u32::from(u16::MAX)) }
    }

    fn join(self, o: Self) -> Self { Self { min: self.min.min(o.min), max: self.max.max(o.max) } }

    /// The span of `indices`, and the span of those that are not `restart`.
    fn of(indices: impl Iterator<Item = u32>, restart: u32) -> [Self; 2] {
        indices.fold([Self::NONE; 2], |[all, drawn], i| {
            let one = Self { min: i, max: i };
            [all.join(one), if i == restart { drawn } else { drawn.join(one) }]
        })
    }
}

/// The spans of a run of bytes as u16 and as u32 indices: all of them, and those that are no restart.
type Spans = [[IndexSpan; 2]; 2];

/// What an index buffer holds, to keep a draw's indices inside its geometry.
#[derive(Default)]
struct IndexBounds {
    /// The spans of each upload, keyed by its byte range. A later upload replaces the ranges it
    /// covers, so the bounds of the few uploads a slice overlaps are its own or wider ones, without
    /// a scan of its indices. Bytes never uploaded count as index 0.
    uploads: BTreeMap<u64, (u64, Spans)>,
    /// The bytes up to the furthest upload, in whole chunks, for the slices that those bounds are too wide for.
    bytes: Vec<u8>,
    /// The spans of each [`INDEX_CHUNK`] of `bytes`, so that such a slice scans its two ends alone.
    chunks: Vec<Spans>,
}

const INDEX_CHUNK: usize = 1024;

impl IndexBounds {
    /// Makes room for uploads up to byte `end`.
    fn reserve(&mut self, end: u64) -> Result<(), String> {
        let len = usize::try_from(end).map_err(error)?.checked_next_multiple_of(INDEX_CHUNK).ok_or("AGX index mirror overflow")?;
        self.bytes.try_reserve(len.saturating_sub(self.bytes.len())).map_err(error)?;
        self.chunks.try_reserve((len / INDEX_CHUNK).saturating_sub(self.chunks.len())).map_err(error)
    }

    fn upload(&mut self, off: u64, bytes: &[u8]) {
        let end = off + bytes.len() as u64;
        if bytes.is_empty() { return; }
        // An index the upload only partly covers has an unknown value.
        let whole = |width: usize| off % width as u64 == 0 && bytes.len() % width == 0;
        let narrow = if !whole(2) { [IndexSpan::UNKNOWN; 2] } else {
            IndexSpan::of_bytes(bytes, false)
        };
        let wide = if !whole(4) { [IndexSpan::UNKNOWN; 2] } else {
            IndexSpan::of_bytes(bytes, true)
        };
        let covered: Vec<u64> = self.uploads.range(..end).rev().take_while(|(_, &(e, _))| e > off).map(|(&s, _)| s).collect();
        for start in covered {
            let (e, m) = self.uploads.remove(&start).unwrap();
            if start < off { self.uploads.insert(start, (off, m)); }
            if e > end { self.uploads.insert(end, (e, m)); }
        }
        self.uploads.insert(off, (end, [narrow, wide]));

        let (off, end) = (off as usize, end as usize);
        let len = end.next_multiple_of(INDEX_CHUNK).max(self.bytes.len());
        self.bytes.resize(len, 0);
        self.chunks.resize(len / INDEX_CHUNK, [[IndexSpan::ZERO; 2]; 2]);
        self.bytes[off..end].copy_from_slice(bytes);
        for at in off / INDEX_CHUNK..end.div_ceil(INDEX_CHUNK) {
            let chunk = &self.bytes[at * INDEX_CHUNK..][..INDEX_CHUNK];
            self.chunks[at] = [false, true].map(|wide| IndexSpan::of_bytes(chunk, wide));
        }
    }

    /// Whether every index of a draw's slice `[begin, end)` lies in `vertices`. With `restart` the
    /// largest value of the type is a strip's restart marker, not an index.
    fn inside(&self, begin: u64, end: u64, wide: bool, restart: bool, vertices: std::ops::Range<i64>) -> bool {
        let fits = |span: Option<(u32, u32)>| span.is_none_or(|(min, max)|
            i64::from(min) >= vertices.start && i64::from(max) < vertices.end);
        fits(self.span(begin, end, wide, restart)) || fits(self.exact(begin, end, wide, restart))
    }

    /// A bound of the indices in `[begin, end)`, `None` if there are none: that of the uploads
    /// the slice overlaps.
    fn span(&self, begin: u64, end: u64, wide: bool, restart: bool) -> Option<(u32, u32)> {
        let (mut span, mut uploaded) = (IndexSpan::NONE, 0);
        for (&s, &(e, spans)) in self.uploads.range(..end).rev().take_while(|(_, &(e, _))| e > begin) {
            span = span.join(spans[usize::from(wide)][usize::from(restart)]);
            uploaded += e.min(end) - s.max(begin);
        }
        if uploaded < end.saturating_sub(begin) { span = span.join(IndexSpan::ZERO); }
        (span.min <= span.max).then_some((span.min, span.max))
    }

    /// The least and largest index in `[begin, end)`, `None` if there are none.
    fn exact(&self, begin: u64, end: u64, wide: bool, restart: bool) -> Option<(u32, u32)> {
        let held = self.bytes.len() as u64;
        let mut span = if end > held.max(begin) { IndexSpan::ZERO } else { IndexSpan::NONE };
        let (mut at, end) = (begin.min(held) as usize, end.min(held) as usize);
        while at < end {
            let next = ((at / INDEX_CHUNK + 1) * INDEX_CHUNK).min(end);
            let spans = if next - at == INDEX_CHUNK { self.chunks[at / INDEX_CHUNK][usize::from(wide)] }
                else { IndexSpan::of_bytes(&self.bytes[at..next], wide) };
            span = span.join(spans[usize::from(restart)]);
            at = next;
        }
        (span.min <= span.max).then_some((span.min, span.max))
    }
}

#[test]
fn index_bounds_follow_the_uploads_a_draw_overlaps() {
    let le = |v: &[u16]| v.iter().flat_map(|i| i.to_le_bytes()).collect::<Vec<u8>>();
    let mut b = IndexBounds::default();
    let max = |b: &IndexBounds, begin, end, wide| b.span(begin, end, wide, false).unwrap().1;
    b.upload(0, &le(&[0, 999, 998, 997]));
    // A shrunken geometry rewrites the head of the reused buffer.
    b.upload(0, &le(&[0, 1, 2]));
    assert_eq!(max(&b, 0, 6, false), 2);
    assert_eq!(max(&b, 0, 8, false), 999);
    assert_eq!(max(&b, 6, 8, false), 999);
    // The trimmed ends keep their upload's bound: never below a real index.
    b.upload(2, &le(&[7]));
    assert_eq!((max(&b, 0, 2, false), max(&b, 2, 4, false), max(&b, 4, 6, false)), (2, 7, 2));
    assert_eq!(b.span(0, 4, true, false), Some((0, u32::MAX)), "a half-written u32 index is unknown");
    assert_eq!(b.span(100, 104, false, false), Some((0, 0)));
}

#[test]
fn index_bounds_tell_restarts_and_unwritten_bytes_from_indices() {
    let mut b = IndexBounds::default();
    b.upload(0, &[10, 0, 11, 0, 0xff, 0xff, 12, 0]);
    assert_eq!(b.span(0, 8, false, false), Some((10, 0xffff)));
    assert_eq!(b.span(0, 8, false, true), Some((10, 12)));
    // Two bytes past the upload were never written: index 0.
    assert_eq!(b.span(0, 10, false, true), Some((0, 12)));
    b.upload(16, &[0xff; 8]);
    assert_eq!(b.span(16, 24, false, true), None);
    assert_eq!(b.span(16, 24, true, true), None);
    assert_eq!(b.span(16, 24, true, false), Some((u32::MAX, u32::MAX)));
    // Half an index is no restart marker, whatever its bytes.
    b.upload(32, &[0xff; 2]);
    assert_eq!(b.span(32, 36, true, true), Some((0, u32::MAX)));
}

#[test]
fn a_slice_the_uploads_do_not_settle_is_read_exactly() {
    let le = |v: &[u32], width: usize| v.iter().flat_map(|i| i.to_le_bytes()[..width].to_vec()).collect::<Vec<u8>>();
    for (wide, width) in [(false, 2), (true, 4)] {
        let mut b = IndexBounds::default();
        // Every index is its place, over more than three chunks. The last one is a restart.
        let n = 3 * INDEX_CHUNK as u64 / width as u64 + 5;
        let mut all: Vec<u32> = (0..n as u32).collect();
        *all.last_mut().unwrap() = u32::MAX;
        b.upload(0, &le(&all, width));
        let exact = |b: &IndexBounds, from: u64, to: u64, restart| b.exact(from * width as u64, to * width as u64, wide, restart);
        let half = n / 2;
        for (from, to) in [(0, 3), (1, n - 1), (half, half + 1), (half, n - 1), (INDEX_CHUNK as u64 / width as u64, n - 2)] {
            assert_eq!(exact(&b, from, to, false), Some((from as u32, to as u32 - 1)));
        }
        assert_eq!(exact(&b, 7, 7, false), None);
        assert_eq!((exact(&b, n - 1, n, true), exact(&b, n - 2, n, true)), (None, Some((n as u32 - 2, n as u32 - 2))));
        // Never written, inside the last chunk and past it.
        assert_eq!(exact(&b, n - 2, n + 1, true), Some((0, n as u32 - 2)));
        assert_eq!(exact(&b, 100 * n, 100 * n + 3, false), Some((0, 0)));
        // An overwrite counts from its own index on, to its last.
        b.upload(half * width as u64, &le(&[60_000], width));
        assert_eq!((exact(&b, half - 1, half, false), exact(&b, half, half + 1, false), exact(&b, half + 1, half + 2, false)),
            (Some((half as u32 - 1, half as u32 - 1)), Some((60_000, 60_000)), Some((half as u32 + 1, half as u32 + 1))));
        assert_eq!(exact(&b, 1, n - 1, false), Some((1, 60_000)));
        let count = |b: &IndexBounds, to| b.inside(0, half * width as u64, wide, false, 0..to);
        assert_eq!((count(&b, half as i64), count(&b, half as i64 - 1)), (true, false));
    }
    // Half of a u32 index: the bounds of the uploads do not know it, the bytes do.
    let mut b = IndexBounds::default();
    b.upload(0, &[1, 0, 0, 0]);
    b.upload(0, &[5, 0]);
    assert_eq!((b.span(0, 4, true, false), b.exact(0, 4, true, false)), (Some((0, u32::MAX)), Some((5, 5))));
}

impl Buffer {
    fn gpu(&self) -> Option<Allocation> {
        match self.store { BufferStore::Gpu(a) => Some(a), BufferStore::Host(_) => None }
    }

    fn host(&self) -> Option<&[u8]> {
        match &self.store { BufferStore::Host(bytes) => Some(bytes), BufferStore::Gpu(_) => None }
    }
}

/// The ZLS planes of a depth texture: Z32F, then S8 for a stencil format.
#[derive(Clone, Copy)]
struct DepthPlanes { depth: ZlsBuffer, stencil: Option<ZlsBuffer> }

struct Texture {
    range: Allocation,
    surface: LinearSurfaceTarget,
    desc: Texture2dDesc,
    /// The HAL format. Uploads and readbacks carry the surface's own texels.
    format: u32,
    zls: Option<DepthPlanes>,
    /// The key of the frames' hazards: the base of the allocation that owns them. It is
    /// `range.va` except for an import, which maps another texture's frames.
    hazard: u64,
}

/// A texture whose frames other sessions can map, by their hazard key: the owner's allocation
/// base, which stays reserved until the last holder's frames are reclaimed.
struct Share {
    /// What imports name; 0 once the owner's texture or session is gone. Imports made already
    /// keep their frames.
    handle: u64,
    owner: (u32, Id),
    /// The owner's texture and its imports whose free the queues have not reached yet.
    holders: u32,
}
/// The part of a pipeline that needs no device.
struct Program { bin: AgxDrawBinary, link: Linkage }

impl Program {
    fn decode(dialect: u32, blob: &PipelineBlob) -> Result<Self, String> {
        if dialect != DIALECT || blob.desc.compute.len != 0 { return Err("expected AGX draw pipeline".into()); }
        let bin = AgxDrawBinary::decode(blob.code)?;
        if bin.options.arch != AgxArch::Apple9 { return Err("expected Apple9 AGX draw pipeline".into()); }
        let link = Linkage::new(&bin)?;
        Ok(Self { bin, link })
    }
}

struct Pipeline {
    code: Allocation, fs: u64, bin: AgxDrawBinary, link: Linkage, render_state: Option<RenderStateDesc>,
    /// `PipelineDesc::blend` (`pipeline_blend` bits).
    blend: u32,
    /// Fragment code re-linked for the targets passes drew into, past the compiled export's.
    variants: Vec<(ColorTarget, Allocation)>,
    facts: OnceLock<Box<[makepad_os_apple_core::apple_trace::GpuRow; 2]>>,
}

impl Pipeline {
    /// The fragment body that exports to `target`, if made.
    fn fragment(&self, target: &ColorTarget) -> Option<u64> {
        if *target == self.bin.options.target() { return Some(self.fs); }
        self.variants.iter().find(|(t, _)| t == target).map(|(_, code)| code.va)
    }

    fn allocations(&self) -> impl Iterator<Item = Allocation> + '_ {
        std::iter::once(self.code).chain(self.variants.iter().map(|&(_, code)| code))
    }
}
/// The executor validates creates before calling the backend. A newer
/// generation replaces the previous allocation in the same session slot.
struct Objects<T>(HashMap<(u32,u32),(u32,T)>);

impl<T> Default for Objects<T> {
    fn default() -> Self { Self(HashMap::new()) }
}

impl<T> Objects<T> {
    fn get(&self, &(sid,id): &(u32,Id)) -> Option<&T> {
        self.0.get(&(sid,id.index)).filter(|(gen,_)| *gen == id.gen).map(|(_,value)| value)
    }

    fn get_mut(&mut self, &(sid,id): &(u32,Id)) -> Option<&mut T> {
        self.0.get_mut(&(sid,id.index)).filter(|(gen,_)| *gen == id.gen).map(|(_,value)| value)
    }

    fn insert(&mut self, (sid,id): (u32,Id), value: T) {
        self.0.insert((sid,id.index),(id.gen,value));
    }

    fn remove(&mut self, &(sid,id): &(u32,Id)) -> Option<T> {
        let entry = self.0.entry((sid,id.index));
        match entry {
            std::collections::hash_map::Entry::Occupied(e) if e.get().0 <= id.gen => Some(e.remove().1),
            _ => None,
        }
    }

    fn close(&mut self, sid: u32, mut retire: impl FnMut(&T)) {
        self.0.retain(|(owner,_),(_,obj)| {
            if *owner == sid { retire(obj); }
            *owner != sid
        });
    }
}

#[derive(Default)]
struct Resources {
    textures: Objects<Texture>,
    buffers: Objects<Buffer>,
    pipelines: Objects<Pipeline>,
    /// What the windows of a session draw while it does not have the display.
    windows: Objects<Texture>,
}

impl Resources {
    /// What a parent samples for a lent image: the child's render target its alias stands for.
    /// While that target's pass is in flight, the parent's pass waits for it in the firmware.
    fn lent_texture(&self, lent: &makepad_hal::session::LentRef) -> Option<&Texture> {
        self.textures.get(&(lent.child, lent.tex))
    }
}

/// Queued and in-flight work on one allocation, keyed by its base VA.
#[derive(Default)]
struct Hazard {
    /// Serials of queued passes, copies and readbacks reading it, per queue (desktop, apps).
    reads: [Vec<u64>; 2],
    /// Serials of queued CPU writes, copies and passes writing it.
    writes: Vec<u64>,
    /// Fragment stamps of the newest published passes that read and wrote it.
    read_stamp: Option<u32>,
    write_stamp: Option<u32>,
}

impl Hazard {
    fn queued(&self) -> bool { self.reads.iter().any(|r| !r.is_empty()) || !self.writes.is_empty() }
}

/// The newer of two fragment stamps of the one render queue.
fn newer(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if is_stamp_reached(a, b) { a } else { b }),
        (a, b) => a.or(b),
    }
}

enum Command {
    Write { base: u64, va: u64, bytes: Vec<u8> },
    /// A sub-rect upload: `row` bytes per row, rows `stride` apart from `va`, packed back to back.
    Rows { base: u64, va: u64, stride: u64, row: usize, bytes: Vec<u8> },
    Copy(ImageCopy),
    Free(Allocation),
    Completion(makepad_hal::completion::CompletionReply),
    Pass(u32, RecordedPass),
    Finish { sid: u32, target: Id, kind: u32, frame: u64, queued_ns: u64, cancelled: bool },
    Readback(Readback),
}

impl Command {
    /// The hazard keys of what it reads and what it writes while queued.
    fn hazards(&self) -> (&[u64], &[u64]) {
        use std::slice::from_ref;
        match self {
            Command::Write { base, .. } | Command::Rows { base, .. } => (&[], from_ref(base)),
            Command::Copy(c) => (from_ref(&c.src), from_ref(&c.dst)),
            Command::Pass(_, pass) => (&pass.reads, &pass.writes),
            Command::Readback(Readback { source: ReadSource::Image { hazard, .. }, .. }) => (from_ref(hazard), &[]),
            Command::Readback(_) | Command::Free(_) | Command::Completion(_) | Command::Finish { .. } => (&[], &[]),
        }
    }
}

/// A texture or window snapshot, read in queue order after the GPU writes retire.
struct Readback {
    sid: u32,
    reply: ReadbackReply,
    rect: [u32; 4],
    source: ReadSource,
    bpp: usize,
    /// `readback::OK` for 8-bit colour, else `readback::NATIVE`.
    status: u32,
    texels: Texels,
}

enum ReadbackReply { App(u32), Inspect(Capture) }

impl Readback {
    fn finish(self, done: &mut Vec<Done>, status: u32, pixels: Option<Vec<u8>>) {
        match self.reply {
            ReadbackReply::App(req) => done.push(Done::Readback { sid: self.sid, req, status, rect: self.rect, pixels }),
            ReadbackReply::Inspect(send) => {
                if let Some(rgba) = pixels {
                    let [_, _, w, h] = self.rect;
                    let _ = send.try_send(makepad_hal::Pixels { w, h, rgba });
                }
            }
        }
    }
}

/// How stored texels become the readback's: 8-bit colour comes back as RGBA8.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Texels { Native, Bgra, R8, Rg8 }

#[derive(Clone, Copy)]
enum ReadSource {
    /// Texels from `base` on, in the memory `hazard` is the key of.
    Image { hazard: u64, base: u64, stride: u64 },
    /// The scanout buffer on screen when the read happens, which no pass draws, if it shows this window.
    Screen(Id),
}

struct Queued {
    serial: u64,
    command: Command,
}

/// Desktop work goes first whenever it can make progress. The queues share nothing but
/// allocations, and the hazards order those: work waits only on queued work recorded
/// before it, so neither queue can wait on the other in a cycle.
#[derive(Default)]
struct RenderQueue {
    desktop: VecDeque<Queued>,
    apps: VecDeque<Queued>,
    serial: u64,
}

impl RenderQueue {
    fn push(&mut self, desktop: bool, command: Command) {
        if desktop { boot_mark(&APP_GPU_NS, clock_ns); }
        self.serial += 1;
        let queue = if desktop { &mut self.desktop } else { &mut self.apps };
        queue.push_back(Queued { serial: self.serial, command });
    }

    fn is_empty(&self) -> bool { self.desktop.is_empty() && self.apps.is_empty() }

    fn queue(&mut self, desktop: bool) -> &mut VecDeque<Queued> {
        if desktop { &mut self.desktop } else { &mut self.apps }
    }
}

/// Work queued behind its passes' fragment stamps, in queue order.
enum Finishing {
    /// Once its session has `closed` it is nobody's: a relaunched domain has the same `sid`.
    Frame { stamp: u32, ticket: u64, sid: u32, target: Id, kind: u32, frame: u64, queued_ns: u64, scanout: Option<usize>, closed: bool },
    Completion { stamp: u32, reply: CompletionReply },
    /// The monitor's copy of virtual screen buffer `source`, or black, in display buffer `scanout`.
    Monitor { stamp: u32, scanout: usize, source: Option<usize> },
}

impl Finishing {
    fn stamp(&self) -> u32 {
        match self { Self::Frame { stamp, .. } | Self::Completion { stamp, .. } | Self::Monitor { stamp, .. } => *stamp }
    }
}

/// One step of a queue's front command.
enum Step { Done, Wait }

/// Work the GPU has finished and the HAL's world has not heard of yet.
enum Done {
    /// `presented` carries the GPU time of a frame that reached the display, `at` when it finished.
    Frame { sid: u32, target: Id, kind: u32, frame: u64, gpu_ns: u64, presented: Option<u64>, at: u64 },
    /// The answer to a session's display request.
    Display { sid: u32, req: u64, tag: u32, refused: Option<String> },
    /// A readback's pixels, None when the GPU could not deliver them.
    Readback { sid: u32, req: u32, status: u32, rect: [u32; 4], pixels: Option<Vec<u8>> },
    /// The answer to a session's clipboard read: the packed `ClipboardData` of the slot it read.
    Clipboard { sid: u32, req: u64, content: Arc<[u8]> },
    DeviceLost,
}

/// How often the GPU failed on a session's passes, and when it last did.
#[derive(Clone, Copy, Default)]
struct Strikes { count: u32, last_ns: u64 }

/// A session that brings the GPU down this often, each time within `STRIKE_WINDOW_NS` of the
/// time before, draws no more: every restart costs all of them their pictures.
const MAX_STRIKES: u32 = 3;
const STRIKE_WINDOW_NS: u64 = 60_000_000_000;

/// A mode request on its way through the display.
struct ModeChange {
    /// The `(session, request, tag)` owed an answer, until that session closes.
    asked: Option<(u32, u64, u32)>,
    mode: AgxMode,
    /// While undoing a mode whose buffers the GPU could not take: the answer owed.
    failed: Option<String>,
}

struct Core<M,R,T,S> {
    device: AgxDevice<M,R,T>,
    scanout: S,
    active_session: Option<u32>,
    /// What the desktop draws: a buffer of the display, or of the virtual screen while one is up.
    display: LinearSurfaceTarget,
    /// The display's own buffers.
    buffers: Vec<AgxFramebuffer>,
    /// The buffer of [`Self::drawn`] the desktop's current frame draws, until its Finish.
    acquired: Option<usize>,
    /// The buffer of [`Self::drawn`] last presented, on screen until the next present.
    front: Option<usize>,
    /// The open session and window that drew `front`, which stays on screen after the session closed.
    front_owner: Option<(u32, Id)>,
    screen: Option<VirtualScreen>,
    screen_change: Option<ScreenChange>,
    retired_screens: Vec<RetiredScreen>,
    /// How many switches there were: part of the inventory's generation.
    screen_changes: u64,
    screen_epoch: ScreenEpoch,
    /// The display's own period, to go back to from a virtual screen's.
    panel_period_ns: u64,
    monitor_owed: Option<MonitorPicture>,
    costs: DesktopCosts,
    /// Since when the desktop's next frame has had no buffer, and how long that took.
    buffer_wait: (Option<u64>, u64),
    resources: Resources,
    /// Programs decoded before the batch that creates their pipelines.
    ahead: PipelinesAhead<Result<Program, String>>,
    commands: RenderQueue,
    hazards: HashMap<u64, Hazard>,
    /// Textures other sessions can import, by the hazard key of their frames.
    shares: HashMap<u64, Share>,
    next_share: u64,
    finishing: VecDeque<Finishing>,
    /// The timing ticket of each session's frame in recording, and the retired passes' sums.
    tickets: HashMap<u32, u64>,
    next_ticket: u64,
    timings: HashMap<u64, (PassTiming, FrameCost)>,
    direct_windows: Vec<(u32, Id)>,
    pending_os_geom: Vec<(u32, Id, bool)>,
    /// A direct window of the desktop asked for its next display beat, which the pump owes it.
    frame_requested: bool,
    /// Why the GPU is lost. Nothing goes to it until [`Self::restart`].
    fault: Option<String>,
    strikes: HashMap<u32, Strikes>,
    done: Vec<Done>,
    /// Finished work whose sessions the worker has rung, until a step publishes it.
    told: Vec<Done>,
    replies: Vec<(CompletionReply, Answer)>,
    first_frame: Option<FirstFrame>,
    /// The monitor as the scanout last described it.
    monitor: Option<AgxDisplay>,
    mode_change: Option<ModeChange>,
    /// The direct windows are owed the inventory and their geometry again.
    monitor_changed: bool,
    /// The system clipboard every session on this display shares, packed as the last copy wrote
    /// it (`ClipboardData::pack`): `[clipboard, primary selection]`.
    clipboard: [Arc<[u8]>; 2],
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S: AgxScanoutTarget> Core<M,R,T,S> {
    fn new(mut device: AgxDevice<M,R,T>, scanout: S) -> Result<Self,String> {
        let buffers = scanout.buffers().to_vec();
        let init = (|| {
            let display = Self::check_buffers(&buffers)?;
            for &fb in &buffers { device.map_scanout(fb)?; }
            Ok(display)
        })();
        let display = match init { Ok(d) => d, Err(e) => { device.shutdown().map_err(error)?; return Err(e); } };
        let monitor = scanout.display();
        if let Some(m) = &monitor { set_display_period_ns(m.period_ns); }
        Ok(Self {device, scanout, active_session: None, display, buffers, acquired: None, front: None, front_owner: None,
            screen: None, screen_change: None, retired_screens: Vec::new(), screen_changes: 0, screen_epoch: Default::default(),
            panel_period_ns: display_period_ns(), monitor_owed: None, costs: DesktopCosts::default(), buffer_wait: (None, 0),
            resources: Resources::default(), commands: RenderQueue::default(), hazards: HashMap::new(),
            shares: HashMap::new(), next_share: 0, finishing: VecDeque::new(), tickets: HashMap::new(), next_ticket: 0, timings: HashMap::new(),
            direct_windows: Vec::new(), pending_os_geom: Vec::new(), frame_requested: false, fault: None, strikes: HashMap::new(),
            ahead: Default::default(), done: Vec::new(), told: Vec::new(), replies: Vec::new(), first_frame: None,
            monitor, mode_change: None, monitor_changed: false,
            clipboard: std::array::from_fn(|_| ClipboardData::default().pack().into())})
    }

    /// The surface a set of scanout buffers shares, if they can be one swapchain.
    fn check_buffers(buffers: &[AgxFramebuffer]) -> Result<LinearSurfaceTarget,String> {
        if buffers.len() < 2 { return Err("AGX requires at least two scanout buffers".into()); }
        let display = buffers[0].surface()?;
        for (i,&fb) in buffers.iter().enumerate() {
            fb.surface()?;
            if (fb.width, fb.height, fb.format) != (display.width(), display.height(), display.format()) {
                return Err("scanout buffers must share geometry and format".into());
            }
            if fb.pa == 0 || fb.pa.checked_add(fb.bytes()).is_none_or(|end| end > 1<<42) ||
                buffers[..i].iter().any(|&old| fb.pa < old.pa+old.bytes() && old.pa < fb.pa+fb.bytes()) {
                return Err("invalid or overlapping scanout pages".into());
            }
        }
        Ok(display)
    }

    /// A session's display request. A refusal is answered at once, a mode change once the
    /// display has settled it.
    #[cfg(any(target_os = "linux", test))]
    fn display_command(&mut self, sid: u32, req: u64, command: direct::DisplayCommand) {
        let tag = command.tag() as u32;
        // The other sessions' direct windows draw images of their own.
        let owns = !self.off_display(sid) && self.direct_window(Some(sid)).is_some();
        let wanted = self.wanted_screen();
        if let Some(asked) = VirtualDisplay::requested(&command, wanted).filter(|_| owns && self.fault.is_none()) {
            let refused = match asked {
                Err(e) => Some(e),
                Ok(to) if to == wanted => None,
                Ok(to) => return self.change_screen(ScreenChange { asked: Some((sid, req, tag)), owner: sid, to }),
            };
            self.done.push(Done::Display { sid, req, tag, refused });
            return;
        }
        let refused = match (&command, &self.monitor) {
            _ if !owns => Some("this session does not own the display".to_string()),
            _ if self.fault.is_some() => self.fault.clone(),
            (direct::DisplayCommand::Mode { name, mode }, Some(monitor)) if name == DISPLAY_OUTPUT => match resolve_mode(monitor, mode.as_deref()) {
                Err(e) => Some(e),
                Ok(mode) if mode == monitor.active => None,
                Ok(_) if self.mode_change.is_some() => Some("another mode change is running".to_string()),
                Ok(mode) => {
                    self.mode_change = Some(ModeChange { asked: Some((sid, req, tag)), mode, failed: None });
                    return;
                }
            },
            (direct::DisplayCommand::Mode { name, .. }, Some(_)) => Some(format!("no display is named {name:?}")),
            (direct::DisplayCommand::Mode { .. }, None) => Some("this display has no modesetting".to_string()),
            _ => Some("this display has one output: only its mode and the virtual display can be changed".to_string()),
        };
        self.done.push(Done::Display { sid, req, tag, refused });
    }

    /// One non-waiting step of the pending mode change, with the GPU idle and no buffer held.
    fn step_mode_change(&mut self) -> Result<(), String> {
        let Some(change) = self.mode_change.as_ref() else { return Ok(()) };
        let previous = self.monitor.as_ref().map(|m| m.active);
        let settled = match self.scanout.set_mode(change.mode) {
            Ok(AgxModeChange::Pending) => return Ok(()),
            Ok(AgxModeChange::Applied) => Ok(()),
            Err(e) => Err(e),
        };
        let ModeChange { asked, failed, .. } = self.mode_change.take().unwrap();
        let undoing = failed.is_some();
        // Whatever the display settled on is what the GPU has to draw now.
        let adopted = self.adopt_scanout();
        let refused = match (settled, adopted) {
            (Ok(()), Ok(())) => failed,
            (Err(e), Ok(())) if !undoing => Some(e),
            (Ok(()), Err(e)) if !undoing => {
                // The GPU cannot draw the new swapchain: back to the mode it could.
                let Some(mode) = previous else { return Err(e) };
                eprintln!("[agx] display mode {:?}: {e}; restoring {mode:?}", self.scanout.display().map(|m| m.active));
                self.mode_change = Some(ModeChange { asked, mode, failed: Some(e) });
                return Ok(());
            }
            (Err(e), _) | (_, Err(e)) => {
                if let Some((sid, req, tag)) = asked {
                    self.done.push(Done::Display { sid, req, tag, refused: Some(failed.unwrap_or_else(|| e.clone())) });
                }
                return Err(format!("display mode could not be restored: {e}"));
            }
        };
        if let Some((sid, req, tag)) = asked { self.done.push(Done::Display { sid, req, tag, refused }); }
        Ok(())
    }

    /// Takes the scanout as it is now: maps buffers the GPU has not seen, follows the monitor
    /// and its clock, and for a new size drops what was recorded for the old one.
    fn adopt_scanout(&mut self) -> Result<(), String> {
        let buffers = self.scanout.buffers().to_vec();
        if buffers != self.buffers {
            let display = Self::check_buffers(&buffers)?;
            // The GPU is idle during a mode change: retired buffers lose their GPU mapping now.
            let retired: Vec<AgxFramebuffer> = self.buffers.iter().copied().filter(|fb| !buffers.contains(fb)).collect();
            let added: Vec<AgxFramebuffer> = buffers.iter().copied().filter(|fb| !self.buffers.contains(fb)).collect();
            for &fb in &retired { self.device.unmap_scanout(fb)?; }
            for (i, &fb) in added.iter().enumerate() {
                if let Err(e) = self.device.map_scanout(fb) {
                    // Leave the GPU mapping the swapchain it had, so the previous mode can draw again.
                    for &undo in &added[..i] { self.device.unmap_scanout(undo)?; }
                    for &old in &retired { self.device.map_scanout(old)?; }
                    return Err(e);
                }
            }
            self.buffers = buffers;
            match &self.screen {
                // The desktop is elsewhere. The new buffers are owed its picture.
                Some(screen) => self.monitor_owed = Some(match screen.asked.panels {
                    VirtualPanels::Mirror => MonitorPicture::Desktop,
                    VirtualPanels::Off => MonitorPicture::Black,
                }),
                None => {
                    if (display.width(), display.height()) != (self.display.width(), self.display.height()) {
                        self.drop_passes(|_, _, pass| pass.window)?;
                    }
                    self.display = display;
                    (self.front, self.front_owner) = (None, None);
                }
            }
        }
        let monitor = self.scanout.display();
        if monitor != self.monitor {
            if let Some(m) = &monitor {
                self.panel_period_ns = m.period_ns;
                if self.screen.is_none() { set_display_period_ns(m.period_ns); }
            }
            self.monitor = monitor;
            self.monitor_changed = true;
        }
        Ok(())
    }

    /// Remove queued passes that will never publish, with their chunks and hazards.
    fn drop_passes(&mut self, mut doomed: impl FnMut(u32, u64, &RecordedPass) -> bool) -> Result<(), String> {
        for desktop in [true, false] {
            let queue = std::mem::take(self.commands.queue(desktop));
            let mut kept = VecDeque::with_capacity(queue.len());
            for item in queue {
                match item.command {
                    Command::Pass(sid, mut pass) if doomed(sid, item.serial, &pass) => {
                        self.unqueue(desktop, item.serial, &pass.reads, &pass.writes);
                        self.device.recycle(pass.take_chunks())?;
                    }
                    command => kept.push_back(Queued { serial: item.serial, command }),
                }
            }
            *self.commands.queue(desktop) = kept;
        }
        Ok(())
    }

    /// Drop `pass` and the rest of its frame, which still completes: the session gets its answer,
    /// and the display keeps the picture it has.
    fn skip_frame(&mut self, desktop: bool, serial: u64, sid: u32, mut pass: RecordedPass) -> Result<(), String> {
        eprintln!("[agx] out of memory: session {sid} skips a frame");
        self.unqueue(desktop, serial, &pass.reads, &pass.writes);
        self.device.recycle(pass.take_chunks())?;
        let queue = self.commands.queue(desktop);
        let end = queue.iter().position(|q| matches!(q.command, Command::Finish { sid: s, .. } if s == sid)).map_or(u64::MAX, |i| queue[i].serial);
        self.drop_passes(|owner, at, _| owner == sid && at < end)?;
        if let Some(i) = self.acquired.take_if(|_| desktop) { self.give_back(i); }
        Ok(())
    }

    /// Queue `command`. What it reads and writes is held for it until it ran or was dropped.
    fn enqueue(&mut self, desktop: bool, command: Command) {
        let serial = self.commands.serial + 1;
        let (reads, writes) = command.hazards();
        for &base in reads { self.hazards.entry(base).or_default().reads[usize::from(!desktop)].push(serial); }
        for &base in writes { self.hazards.entry(base).or_default().writes.push(serial); }
        self.commands.push(desktop, command);
    }

    fn unqueue(&mut self, desktop: bool, serial: u64, reads: &[u64], writes: &[u64]) {
        for base in reads {
            if let Some(h) = self.hazards.get_mut(base) { h.reads[usize::from(!desktop)].retain(|&s| s != serial); }
        }
        for base in writes {
            if let Some(h) = self.hazards.get_mut(base) { h.writes.retain(|&s| s != serial); }
        }
    }

    fn direct_window(&self, session: Option<u32>) -> Option<Id> {
        self.direct_windows.iter().find(|(owner, _)| Some(*owner) == session).map(|&(_, id)| id)
    }

    /// Make the fragment variants a pass's draws export with into a target of `format`.
    fn fragment_variants(&mut self, sid: u32, view: &CmdView, p: &Pass, format: PixelFormat) -> Result<(), String> {
        let draws = view.draws.get(p.draws.off as usize..p.draws.off.saturating_add(p.draws.len) as usize).unwrap_or(&[]);
        for d in draws {
            let key = (sid, d.pipeline);
            // A missing pipeline fails the recording.
            let Some(pipe) = self.resources.pipelines.get(&key) else { continue };
            let target = pass::color_target(pipe, d.flags, format)?;
            if pipe.fragment(&target).is_some() { continue }
            let Some(code) = pipe.bin.fragment_variant(&[target])? else { continue };
            let range = self.reserve(code.len() as u64, Space::Code)?;
            self.write(self.active_session == Some(sid), range.va, range.va, &code)?;
            if let Some(pipe) = self.resources.pipelines.get_mut(&key) { pipe.variants.push((target, range)); }
        }
        Ok(())
    }

    /// A linear colour image, or the ZLS planes of a depth format.
    fn new_texture(&mut self, t: &TextureObj) -> Result<Texture, String> {
        if t.depth > 1 || t.mips > 1 || t.is_volume() { return Err("AGX requires a 2D image".into()); }
        if matches!(t.format, format::DEPTH32F | format::DEPTH24_STENCIL8) {
            use apple_agx::payload::zls_plane;
            let plane = |va, bytes| zls_plane(va, t.w, t.h, bytes).map_err(error);
            // Size both planes at a placeholder VA, then lay them out in one allocation.
            let depth_bytes = plane(UAT_PAGE_SIZE, 4)?.1;
            let stencil_bytes = if t.format == format::DEPTH24_STENCIL8 { plane(UAT_PAGE_SIZE, 1)?.1 } else { 0 };
            let range = self.reserve(depth_bytes + stencil_bytes, Space::Data)?;
            let depth = plane(range.va, 4)?.0;
            let stencil = if stencil_bytes != 0 { Some(plane(range.va + depth_bytes, 1)?.0) } else { None };
            let stride = t.w.checked_mul(4).and_then(|n| n.checked_next_multiple_of(16)).ok_or("AGX stride overflow")?;
            let surface = LinearSurfaceTarget::new(range.va,t.w,t.h,stride,PixelFormat::R32Float).map_err(error)?;
            let desc = Texture2dDesc::new(range.va,t.w,t.h,PixelFormat::R32Float,TextureLayoutKind::Linear {stride_bytes: stride},
                u64::from(stride)*u64::from(t.h)).map_err(error)?;
            return Ok(Texture { range, surface, desc, format: t.format, zls: Some(DepthPlanes { depth, stencil }), hazard: range.va });
        }
        let format = match t.format {
            format::BGRA8 => PixelFormat::B8G8R8A8Unorm,
            format::RGBA8 => PixelFormat::R8G8B8A8Unorm,
            format::RG8 => PixelFormat::R8G8Unorm,
            format::R8 => PixelFormat::R8Unorm,
            format::RGBA32F => PixelFormat::R32G32B32A32Float,
            format::RGBA16F => PixelFormat::R16G16B16A16Float,
            format::R32F => PixelFormat::R32Float,
            format::R32UINT => PixelFormat::R32Uint,
            _ => return Err("unsupported AGX image format".into()),
        };
        let tex_bpp = format.bytes_per_pixel();
        let stride = t.w.checked_mul(tex_bpp).and_then(|n| n.checked_next_multiple_of(16)).ok_or("AGX stride overflow")?;
        let bytes = u64::from(stride)*u64::from(t.h);
        LinearSurfaceTarget::new(DATA,t.w,t.h,stride,format).map_err(error)?;
        let mut desc = Texture2dDesc::new(DATA,t.w,t.h,format,TextureLayoutKind::Linear {stride_bytes: stride},bytes).map_err(error)?;
        let range = self.reserve(bytes, Space::Data)?;
        desc.address = range.va;
        let surface = LinearSurfaceTarget::new(range.va,t.w,t.h,stride,format).map_err(error)?;
        Ok(Texture { range, surface, desc, format: t.format, zls: None, hazard: range.va })
    }

    /// The render target of the world's ring that a child window's frame draws into, made on
    /// first use. The world retires it through `texture_destroy`.
    fn ring_surface(&mut self, s: &Session, sid: u32, tex: Id) -> Result<LinearSurfaceTarget, String> {
        if let Some(t) = self.resources.textures.get(&(sid, tex)) { return Ok(t.surface); }
        let obj = s.textures.get(sid, tex).map_err(|_| String::new())?.val.clone();
        let texture = self.new_texture(&obj)?;
        let surface = texture.surface;
        self.resources.textures.insert((sid, tex), texture);
        Ok(surface)
    }

    /// Whether a session without a parent draws windows the display does not show. Only the
    /// session that has the display may take a scanout buffer. When it closes, the others stay
    /// off the display: the next session to open gets it.
    fn off_display(&self, sid: u32) -> bool {
        self.active_session != Some(sid)
    }

    /// The image such a window's frames draw into, the size of the display.
    fn window_surface(&mut self, sid: u32, window: Id) -> Result<LinearSurfaceTarget, String> {
        let (w, h) = (self.display.width(), self.display.height());
        if let Some(t) = self.resources.windows.get(&(sid, window)).filter(|t| (t.desc.width, t.desc.height) == (w, h)) { return Ok(t.surface); }
        let texture = self.new_texture(&TextureObj { format: format::BGRA8, w, h, depth: 1, mips: 1,
            usage: usage::SAMPLED | usage::RENDER_TARGET, bytes: 0, imported: false, uploaded: 0, lent: None })?;
        let surface = texture.surface;
        self.free_window_surface(sid, window);
        self.resources.windows.insert((sid, window), texture);
        Ok(surface)
    }

    fn free_window_surface(&mut self, sid: u32, window: Id) {
        if let Some(t) = self.resources.windows.remove(&(sid, window)) {
            self.commands.push(self.active_session == Some(sid), Command::Free(t.range));
        }
    }

    fn busy(&self) -> bool {
        self.fault.is_none() && (self.device.has_pending() || !self.commands.is_empty() || !self.finishing.is_empty()
            || self.mode_change.is_some() || self.screen_change.is_some())
    }

    /// Whether only news from outside can give the queue something to do. A picture owed to the
    /// monitor and a screen the encoder still reads are not GPU work, but wait for a turn.
    fn at_rest(&self) -> bool {
        self.fault.is_some() || !self.busy() && self.monitor_owed.is_none() && self.retired_screens.is_empty()
    }

    fn reserve(&mut self, bytes: u64, space: Space) -> Result<Allocation,String> {
        if let Some(e) = &self.fault { return Err(e.clone()); }
        self.device.reserve(bytes, space)
    }

    /// Whether a CPU write may land now: nothing queued holds the allocation and no pass in
    /// flight reads or writes it.
    fn idle(&self, base: u64) -> bool {
        self.hazards.get(&base).is_none_or(|h| !h.queued()
            && h.read_stamp.is_none_or(|s| self.device.stamp_retired(s))
            && h.write_stamp.is_none_or(|s| self.device.stamp_retired(s)))
    }

    /// Apply a CPU write at once when nothing can observe the change, else queue a copy in order.
    fn write(&mut self, desktop: bool, base: u64, va: u64, bytes: &[u8]) -> Result<(), String> {
        if self.lands_now(desktop, base) { return self.device.write(va, bytes); }
        self.enqueue(desktop, Command::Write { base, va, bytes: bytes.to_vec() });
        Ok(())
    }

    /// As [`Self::write`], for tight rows of `row` bytes that land `stride` apart.
    fn write_rows(&mut self, desktop: bool, base: u64, va: u64, stride: u64, row: usize, bytes: &[u8]) -> Result<(), String> {
        if self.lands_now(desktop, base) { return self.copy_rows(va, stride, row, bytes); }
        self.enqueue(desktop, Command::Rows { base, va, stride, row, bytes: bytes.to_vec() });
        Ok(())
    }

    fn lands_now(&mut self, desktop: bool, base: u64) -> bool {
        self.commands.queue(desktop).is_empty() && self.idle(base)
    }

    fn copy_rows(&mut self, va: u64, stride: u64, row: usize, bytes: &[u8]) -> Result<(), String> {
        for (i, line) in bytes.chunks_exact(row).enumerate() {
            self.device.write(va + i as u64 * stride, line)?;
        }
        Ok(())
    }

    fn apply(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Write { va, bytes, .. } => self.device.write(va, &bytes),
            Command::Rows { va, stride, row, bytes, .. } => self.copy_rows(va, stride, row, &bytes),
            _ => unreachable!(),
        }
    }

    /// Retires, completes what retired, then submits whatever can go.
    /// True when it left work it could do at once.
    fn advance(&mut self) -> Result<bool,String> {
        self.device.service().map_err(error)?;
        for (ticket, t) in self.device.take_retired() {
            // A cancelled frame's ticket is gone: its late passes count for nobody.
            let Some((frame, cost)) = self.timings.get_mut(&ticket) else { continue };
            cost.passes += 1;
            cost.gpu_ns += t.busy_ns;
            if frame.submit_ns == 0 { frame.submit_ns = t.submit_ns; }
            frame.done_ns = t.done_ns;
            frame.gpu_ns = frame.gpu_ns.saturating_add(t.gpu_ns);
        }
        self.complete()?;
        if self.mode_change.is_some() && self.acquired.is_none() {
            // The frame in flight was presented. Nothing new starts until the display has
            // settled the mode, and the display starts once the GPU is idle.
            if !self.device.has_pending() && self.finishing.is_empty() { self.step_mode_change()?; }
            return Ok(false);
        }
        self.free_retired_screens()?;
        self.step_screen_change()?;
        self.show_on_monitor()?;
        let start = clock_ns();
        loop {
            let mut progressed = false;
            for desktop in [true, false] {
                while !self.commands.queue(desktop).is_empty() {
                    match self.step(desktop)? {
                        Step::Done => progressed = true,
                        Step::Wait => break,
                    }
                    // Let retirement in between long upload bursts.
                    if clock_ns().saturating_sub(start) >= BUSY_POLL_NS { return Ok(true); }
                }
            }
            if !progressed {
                // Frames whose passes already retired finish now: no interrupt is coming for them.
                let finishing = self.finishing.len();
                self.complete()?;
                if self.finishing.len() == finishing { return Ok(false); }
                // A pending change decides what starts next, and the monitor is due its copy.
                if self.mode_change.is_some() || self.screen_change_due() || self.monitor_owed.is_some() { return Ok(true); }
            }
        }
    }

    /// The queue front's next step. A step that cannot go yet leaves the command in place.
    fn step(&mut self, desktop: bool) -> Result<Step,String> {
        let q = usize::from(!desktop);
        let Queued { serial, command } = self.commands.queue(desktop).pop_front().unwrap();
        let wait = |core: &mut Self, command| {
            core.commands.queue(desktop).push_front(Queued { serial, command });
            Ok(Step::Wait)
        };
        match command {
            Command::Write { base, .. } | Command::Rows { base, .. } if !self.writable(base, serial, q) => wait(self, command),
            command @ (Command::Write { .. } | Command::Rows { .. }) => {
                let base = match &command { Command::Write { base, .. } | Command::Rows { base, .. } => *base, _ => unreachable!() };
                self.apply(command)?;
                self.unqueue(desktop, serial, &[], &[base]);
                Ok(Step::Done)
            }
            Command::Copy(c) if !(self.writable(c.dst, serial, q) && self.readable(c.src, serial)) => wait(self, Command::Copy(c)),
            Command::Copy(c) => {
                self.copy_image(&c)?;
                self.unqueue(desktop, serial, &[c.src], &[c.dst]);
                Ok(Step::Done)
            }
            // The other queue may still hold work recorded against it before the free. Later
            // work cannot name it, and waiting on that could close a cycle between the queues.
            Command::Free(a) if self.hazards.get(&self.device.owner(a.va))
                .is_some_and(|h| h.reads.iter().flatten().chain(&h.writes).any(|&at| at < serial)) => {
                wait(self, Command::Free(a))
            }
            Command::Free(a) => {
                // Shared frames keep their hazards until the queues reach the last holder's free.
                let key = self.device.owner(a.va);
                let held = self.shares.get_mut(&key).is_some_and(|s| { s.holders -= 1; s.holders != 0 });
                if !held {
                    self.shares.remove(&key);
                    self.hazards.remove(&key);
                }
                self.device.release_resource(a.va).map_err(error)?;
                Ok(Step::Done)
            }
            Command::Completion(reply) => {
                self.finishing.push_back(Finishing::Completion { stamp: self.device.last_stamp(), reply });
                Ok(Step::Done)
            }
            // Later work of this queue waits behind the read, and that of the other queue for its hazard.
            Command::Readback(r) => {
                // An image waits for its own writers alone: newer stamps of other work could
                // starve it under continuous load.
                let ready = match r.source {
                    ReadSource::Image { hazard, .. } => self.readable(hazard, serial),
                    ReadSource::Screen(_) => self.device.stamp_retired(self.device.last_stamp()),
                };
                if !ready { return wait(self, Command::Readback(r)); }
                if let ReadSource::Image { hazard, .. } = r.source { self.unqueue(desktop, serial, &[hazard], &[]); }
                self.read_back(r);
                Ok(Step::Done)
            }
            Command::Pass(sid, mut pass) => {
                // Writes queued earlier in the other queue, to anything the pass touches, go first,
                // and so do earlier reads there of what it draws into.
                let blocked = pass.reads.iter().chain(&pass.writes)
                    .any(|b| self.hazards.get(b).is_some_and(|h| h.writes.iter().any(|&w| w < serial)))
                    || pass.writes.iter().any(|b| self.hazards.get(b).is_some_and(|h| h.reads[1 - q].iter().any(|&r| r < serial)));
                if blocked { return wait(self, Command::Pass(sid, pass)); }
                if pass.window {
                    if self.acquired.is_none() && self.held_buffers().count() < self.frame_depth() && !self.screen_change_due() {
                        self.acquired = self.acquire()?;
                    }
                    let Some(i) = self.acquired else {
                        self.buffer_wait.0.get_or_insert_with(clock_ns);
                        return wait(self, Command::Pass(sid, pass));
                    };
                    if let Some(since) = self.buffer_wait.0.take() { self.buffer_wait.1 += clock_ns().saturating_sub(since); }
                    pass.set_target(&self.drawn()[i].surface()?)?;
                }
                let mut after = None;
                for base in &pass.reads {
                    after = newer(after, self.hazards.get(base).and_then(|h| h.write_stamp));
                }
                for base in &pass.writes {
                    after = newer(after, self.hazards.get(base).and_then(|h| newer(h.read_stamp, h.write_stamp)));
                }
                let ticket = *self.tickets.entry(sid).or_insert_with(|| {
                    self.next_ticket += 1;
                    self.timings.insert(self.next_ticket, Default::default());
                    self.next_ticket
                });
                if desktop && pass.window { boot_mark(&FIRST_SUBMIT_NS, clock_ns); }
                let stamp = match self.device.submit(&mut pass, after, sid, ticket)? {
                    Submitted::Stamp(stamp) => stamp,
                    Submitted::Later => return wait(self, Command::Pass(sid, pass)),
                    Submitted::NoMemory => {
                        self.skip_frame(desktop, serial, sid, pass)?;
                        return Ok(Step::Done);
                    }
                };
                if let Some((_, cost)) = self.timings.get_mut(&ticket) { cost.draws += pass.draws; }
                self.unqueue(desktop, serial, &pass.reads, &pass.writes);
                for &base in &pass.reads { self.hazards.entry(base).or_default().read_stamp = Some(stamp); }
                for &base in &pass.writes { self.hazards.entry(base).or_default().write_stamp = Some(stamp); }
                Ok(Step::Done)
            }
            Command::Finish {sid,target,kind,frame,queued_ns,cancelled} => {
                let scanout = if desktop { self.acquired.take() } else { None };
                let ticket = self.tickets.remove(&sid).unwrap_or(0);
                if scanout.is_some() {
                    let waited = std::mem::take(&mut self.buffer_wait.1);
                    if let Some((_, cost)) = self.timings.get_mut(&ticket) { cost.buffer_ns = waited; }
                }
                if cancelled {
                    self.timings.remove(&ticket);
                    if let Some(i) = scanout { self.give_back(i); }
                    return Ok(Step::Done);
                }
                self.finishing.push_back(Finishing::Frame { stamp: self.device.last_stamp(), ticket, sid, target, kind,
                    frame, queued_ns, scanout, closed: false });
                Ok(Step::Done)
            }
        }
    }

    /// A queued CPU write lands once what the other queue recorded before it to read or write the
    /// allocation has gone, and no published pass that reads or writes it is in flight. Append
    /// buffers never overwrite bytes a frame in flight reads.
    fn writable(&self, base: u64, serial: u64, q: usize) -> bool {
        self.hazards.get(&base).is_none_or(|h| h.reads[1 - q].iter().chain(&h.writes).all(|&at| at >= serial)
            && h.read_stamp.is_none_or(|s| self.device.stamp_retired(s))
            && h.write_stamp.is_none_or(|s| self.device.stamp_retired(s)))
    }

    /// Whether the CPU may read what was written before `serial`: no such write is queued or in flight.
    fn readable(&self, base: u64, serial: u64) -> bool {
        self.hazards.get(&base).is_none_or(|h| h.writes.iter().all(|&w| w >= serial)
            && h.write_stamp.is_none_or(|s| self.device.stamp_retired(s)))
    }

    /// Copy a readback's texels out of GPU memory that no pass in flight touches.
    fn read_back(&mut self, r: Readback) {
        let [x, y, w, h] = r.rect;
        let source = match r.source {
            ReadSource::Image { base, stride, .. } => Some((base, stride)),
            ReadSource::Screen(window) => self.front.filter(|_| self.front_owner == Some((r.sid, window))).map(|i| (self.drawn()[i].gpu_va, u64::from(self.drawn()[i].stride))),
        };
        let Some((base, stride)) = source else {
            r.finish(&mut self.done, readback::STALE, None);
            return;
        };
        let row = w as usize * r.bpp;
        let mut pixels = Vec::new();
        let read = pixels.try_reserve_exact(row * h as usize).map_err(error).and_then(|()| {
            pixels.resize(row * h as usize, 0);
            for (i, line) in pixels.chunks_exact_mut(row.max(1)).enumerate() {
                self.device.read(base + (u64::from(y) + i as u64) * stride + u64::from(x) * r.bpp as u64, line)?;
            }
            Ok(())
        });
        let pixels = match r.texels {
            Texels::Native => pixels,
            Texels::Bgra => { for p in pixels.chunks_exact_mut(4) { p.swap(0, 2); } pixels }
            Texels::R8 => pixels.iter().flat_map(|&r| [r, 0, 0, 255]).collect(),
            Texels::Rg8 => pixels.chunks_exact(2).flat_map(|p| [p[0], p[1], 0, 255]).collect(),
        };
        let (status, pixels) = match read { Ok(()) => (r.status, Some(pixels)), Err(_) => (readback::FAILED, None) };
        r.finish(&mut self.done, status, pixels);
    }

    /// Present and answer, in queue order, whatever its passes retired.
    fn complete(&mut self) -> Result<(), String> {
        while let Some(next) = self.finishing.front() {
            if !self.device.stamp_retired(next.stamp()) { return Ok(()); }
            match self.finishing.pop_front().unwrap() {
                Finishing::Completion { reply, .. } => self.replies.push((reply, Ok(None))),
                Finishing::Monitor { scanout, .. } => self.scanout.present(scanout)?,
                Finishing::Frame { stamp, ticket, sid, target, kind, frame, queued_ns, scanout, closed } => {
                    let (gpu, cost) = self.timings.get(&ticket).copied().unwrap_or_default();
                    let mut presented = None;
                    if let Some(i) = scanout {
                        let now = clock_ns();
                        let fb = self.drawn()[i];
                        let owner = (!closed && kind & !target::FLAGS == target::WINDOW).then_some((sid, target));
                        let surface = AgxPresentedSurface { owner, phys_addr: fb.pa, width: fb.width, height: fb.height,
                            stride_bytes: fb.stride, frame, present_ns: now };
                        if !closed && ON_APP_FIRST_FRAME_ARMED.load(Ordering::Acquire) { app_pre_first_frame(); }
                        let shown = self.screen.is_none();
                        if !SCANOUT.try_present(surface, || if shown { self.scanout.present(i) } else { Ok(()) })? {
                            self.finishing.push_front(Finishing::Frame { stamp, ticket, sid, target, kind, frame, queued_ns, scanout, closed });
                            return Ok(());
                        }
                        (self.front, self.front_owner) = (Some(i), owner);
                        presented = Some(gpu.gpu_ns);
                        if self.screen.as_ref().is_some_and(|s| s.asked.panels == VirtualPanels::Mirror) {
                            self.monitor_owed = Some(MonitorPicture::Desktop);
                        }
                        let cost = FrameCost { queue_ns: gpu.submit_ns.saturating_sub(queued_ns),
                            total_ns: gpu.done_ns.saturating_sub(queued_ns), ..cost };
                        // (a paced desktop waits for a display buffer every frame: that is no work)
                        UI_ACTIVITY.frame(cost.total_ns.saturating_sub(cost.buffer_ns), display_period_ns(), mono_now_ns());
                        if let Some(line) = self.costs.frame(cost, now) {
                            let target = self.screen.as_ref().map_or("display", |s| match s.asked.panels {
                                VirtualPanels::Mirror => "virtual+mirror", VirtualPanels::Off => "virtual" });
                            eprintln!("[hal-agx] desktop size={}x{} on={target} {line}", fb.width, fb.height);
                        }
                        if let Some(sink) = FRAME_TIMING.get() {
                            let clock = mono_now_ns();
                            let age = |at: u64| if at == 0 { 0 } else { clock.saturating_sub(at) };
                            sink(AgxFrameTiming { frame, begin_age_ns: age(queued_ns), submit_age_ns: age(gpu.submit_ns),
                                done_age_ns: age(gpu.done_ns), gpu_ns: gpu.gpu_ns, target_frame_ns: display_period_ns() });
                        }
                        if !closed && ON_APP_FIRST_FRAME_ARMED.swap(false, Ordering::AcqRel) {
                            boot_mark(&FIRST_PRESENT_NS, || now);
                            self.first_frame = Some(FirstFrame::now(now));
                        }
                    }
                    if presented.is_none() { self.costs.other(cost.gpu_ns); }
                    self.timings.remove(&ticket);
                    if !closed { self.done.push(Done::Frame {sid,target,kind,frame,gpu_ns:gpu.gpu_ns,presented,at:clock_ns()}); }
                }
            }
        }
        Ok(())
    }

    fn service(&mut self) -> bool {
        let mut more = false;
        if self.fault.is_none() {
            match self.advance() {
                Ok(again) => more = again,
                Err(e) => self.lose(e),
            }
        }
        more
    }

    /// A fault or timeout stops the queue until the GPU has restarted.
    fn lose(&mut self, e: String) {
        if self.fault.is_some() { return; }
        eprintln!("[agx] render queue stopped: {e}");
        if let Some(s) = self.device.suspect() {
            let desktop = self.active_session == Some(s.session);
            eprintln!("[agx] the oldest of {} passes in flight: session {}{} slot {} stamp {:#x}, submitted {} ms before",
                s.in_flight, s.session, if desktop { " (desktop)" } else { "" }, s.slot, s.stamp, s.age_ns / 1_000_000);
            if !desktop && s.session != makepad_hal::session::HOST { self.strike(s.session, mono_now_ns()); }
        }
        self.abandon(&e);
        if !self.device.can_restart() {
            eprintln!("[agx] this board cannot restart its GPU: the watchdog resets the machine");
            self.scanout.gpu_lost();
        }
        self.fault = Some(e);
        self.done.push(Done::DeviceLost);
    }

    fn strike(&mut self, sid: u32, now: u64) {
        let strikes = self.strikes.entry(sid).or_default();
        if now.saturating_sub(strikes.last_ns) > STRIKE_WINDOW_NS { strikes.count = 0; }
        *strikes = Strikes { count: strikes.count + 1, last_ns: now };
        if strikes.count == MAX_STRIKES { eprintln!("[agx] session {sid} stopped the GPU {MAX_STRIKES} times: its frames are refused"); }
    }

    fn barred(&self, sid: u32) -> bool {
        self.active_session != Some(sid) && self.strikes.get(&sid).is_some_and(|s| s.count >= MAX_STRIKES)
    }

    /// Boots a lost GPU again. The scanout and virtual screen buffers stay where they are, with
    /// the picture last shown. Every texture, buffer and pipeline is gone.
    fn restart(&mut self) -> Result<(), String> {
        let Some(e) = self.fault.clone() else { return Ok(()) };
        self.abandon(&e);
        self.device.restart().map_err(error)?;
        self.resources = Resources::default();
        self.adopt_scanout()?;
        self.fault = None;
        Ok(())
    }

    /// Ends everything queued or in flight unfinished. Nothing may keep holding the display or
    /// the watchdog's frame: every scanout buffer and every waiting reply is handed back.
    fn abandon(&mut self, e: &str) {
        for item in self.commands.desktop.drain(..).chain(self.commands.apps.drain(..)) {
            match item.command {
                Command::Completion(reply) => self.replies.push((reply, Err(e.into()))),
                Command::Readback(r) => r.finish(&mut self.done, readback::FAILED, None),
                _ => {}
            }
        }
        for f in self.finishing.drain(..) {
            match f {
                Finishing::Frame { scanout: Some(i), .. } => if self.screen.is_none() { self.scanout.release(i) },
                Finishing::Monitor { scanout, .. } => self.scanout.release(scanout),
                Finishing::Completion { reply, .. } => self.replies.push((reply, Err(e.into()))),
                Finishing::Frame { .. } => {}
            }
        }
        if let Some(i) = self.acquired.take() { self.give_back(i); }
        if let Some((sid, req, tag)) = self.screen_change.take().and_then(|c| c.asked) {
            self.done.push(Done::Display { sid, req, tag, refused: Some(e.into()) });
        }
        self.buffer_wait = (None, 0);
        self.hazards.clear();
        // Handles die with the queue: nothing can order an import's work any more.
        self.shares.clear();
        self.tickets.clear();
        self.timings.clear();
    }

    fn session_closed(&mut self, sid: u32) {
        if self.active_session == Some(sid) { self.active_session = None; }
        for f in &mut self.finishing {
            if let Finishing::Frame { sid: owner, closed, .. } = f { *closed |= *owner == sid; }
        }
        self.front_owner.take_if(|(owner, _)| *owner == sid);
        SCANOUT.disown(sid);
        self.ahead.end(sid);
        self.strikes.remove(&sid);
        // The virtual display goes with the session that asked for it.
        let owner = self.screen_change.as_ref().map(|c| c.owner).or(self.screen.as_ref().map(|s| s.owner));
        if owner == Some(sid) { self.screen_change = Some(ScreenChange { asked: None, owner: sid, to: None }); }
        // A mode change goes on, with nobody left to answer.
        if let Some(change) = &mut self.mode_change { change.asked.take_if(|(owner, ..)| *owner == sid); }
        self.direct_windows.retain(|&(s, _)| s != sid);
        self.pending_os_geom.retain(|&(s, _, _)| s != sid);
        if let Err(e) = self.drop_passes(|owner, _, _| owner == sid) { self.lose(e); }
        // After a loss, which ends its readbacks too: the next run under its id gets none of its answers.
        for done in [&mut self.told, &mut self.done] {
            done.retain(|d| !matches!(d, Done::Frame { sid: owner, .. } | Done::Readback { sid: owner, .. }
                | Done::Clipboard { sid: owner, .. } | Done::Display { sid: owner, .. } if *owner == sid));
        }
        for queue in [&mut self.commands.desktop, &mut self.commands.apps] {
            queue.retain(|item| {
                let gone = matches!(&item.command, Command::Readback(r) if r.sid == sid);
                for base in item.command.hazards().0.iter().filter(|_| gone) {
                    if let Some(h) = self.hazards.get_mut(base) { h.reads.iter_mut().for_each(|r| r.retain(|&s| s != item.serial)); }
                }
                !gone
            });
            for item in queue.iter_mut() {
                if let Command::Finish {sid:owner,cancelled,..} = &mut item.command {
                    if *owner == sid { *cancelled = true; }
                }
            }
        }
        let desktop = self.active_session == Some(sid);
        let mut frees = Vec::new();
        self.resources.buffers.close(sid, |b| frees.extend(b.gpu()));
        // A closed session's handles go with its textures. Imports made already keep the frames.
        self.resources.textures.close(sid, |t| {
            frees.push(t.range);
            if let Some(share) = self.shares.get_mut(&t.range.va) { share.handle = 0; }
        });
        self.resources.windows.close(sid, |t| frees.push(t.range));
        self.resources.pipelines.close(sid, |p| frees.extend(p.allocations()));
        for a in frees { self.commands.push(desktop, Command::Free(a)); }
    }

    fn before_exit(&mut self) {
        // The worker has stopped. Release any waiting inspectors before shutdown.
        for queue in [&mut self.commands.desktop, &mut self.commands.apps] {
            queue.retain(|item| !matches!(&item.command, Command::Readback(_)));
        }
        match self.device.shutdown() {
            Ok(()) => {
                for f in self.finishing.drain(..) {
                    match f {
                        Finishing::Frame { scanout: Some(i), .. } => if self.screen.is_none() { self.scanout.release(i) },
                        Finishing::Monitor { scanout, .. } => self.scanout.release(scanout),
                        _ => {}
                    }
                }
                if let Some(i) = self.acquired.take() { self.give_back(i); }
                if let Err(e) = self.close_screens() { eprintln!("[agx] virtual display: {e}"); }
            }
            Err(e) => eprintln!("[agx] quiesce: {e:?}"),
        }
    }
}

fn emit_frame_ready(world: &mut World, sid: u32, now: u64, next: u64) {
    if let Some(s) = world.session_mut(sid) {
        s.events.set_time(now);
        for (win, entry) in s.windows.iter_of(sid) {
            if entry.val.kind & 0xff != window_kind::BADGE {
                s.events.frame_ready(win, next);
            }
        }
    }
}

fn update_key_mods(mods: &mut u32, code: u16, down: bool) {
    let bit = match code {
        42 | 54 => 1 << 0,       // Shift
        29 | 97 => 1 << 1,       // Control
        56 | 100 => 1 << 2,      // Alt
        125 | 126 => 1 << 3,     // Logo / Meta
        _ => 0,
    };
    if bit != 0 {
        if down { *mods |= bit; } else { *mods &= !bit; }
    }
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S: AgxScanoutTarget> Gpu for Core<M,R,T,S> {
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(), String> {
        let texture = self.new_texture(t)?;
        t.bytes = texture.range.size;
        self.texture_destroy(s.id,id);
        self.resources.textures.insert((s.id,id), texture);
        Ok(())
    }

    fn texture_update(&mut self, s: &mut Session, id: Id, _: &TextureObj, mip: u16, rect: [u32;4], layer: u32, data: &[u8]) {
        let Some(t) = self.resources.textures.get(&(s.id,id)) else { s.stale(); return };
        let [x,y,w,h] = rect;
        let tex_bpp = t.surface.format().bytes_per_pixel() as usize;
        if t.zls.is_some() || mip != 0 || layer != 0 || w == 0 || x.checked_add(w).is_none_or(|n| n>t.desc.width) ||
            y.checked_add(h).is_none_or(|n| n>t.desc.height) || data.len() as u64 != tex_bpp as u64*u64::from(w)*u64::from(h) { s.bad(); return; }
        let stride = u64::from(t.surface.stride_bytes());
        let (base, va) = (t.hazard, t.range.va + u64::from(y)*stride + u64::from(x)*tex_bpp as u64);
        let row = w as usize * tex_bpp;
        let desktop = self.active_session == Some(s.id);
        let result = if row as u64 == stride { self.write(desktop, base, va, data) } else { self.write_rows(desktop, base, va, stride, row, data) };
        if let Err(e) = result { self.lose(e); }
    }
    /// A CPU copy in queue order, ordered as a read of the source and a write of the destination.
    fn texture_copy(&mut self, s: &mut Session, src: Id, dst: Id, p: &TextureCopyParams) {
        let textures = &self.resources.textures;
        let (Some(from), Some(to)) = (textures.get(&(s.id,src)), textures.get(&(s.id,dst))) else { s.stale(); return };
        let Some(copy) = ImageCopy::new(from, to, p) else { s.bad(); return };
        self.enqueue(self.active_session == Some(s.id), Command::Copy(copy));
    }
    fn texture_destroy(&mut self, sid: u32, id: Id) {
        let Some(t) = self.resources.textures.remove(&(sid,id)) else { return };
        // The owner's destroy revokes its handle. Imports made already keep the frames.
        if let Some(share) = self.shares.get_mut(&t.range.va) { share.handle = 0; }
        self.commands.push(self.active_session == Some(sid), Command::Free(t.range));
    }
    fn texture_readback(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32;4]) {
        let Some(t) = self.resources.textures.get(&(s.id,id)) else { s.events.readback(req,readback::STALE,rect,None); return };
        let [x,y,w,h] = rect;
        // ZLS planes are GPU-tiled: no linear texels to hand back.
        if t.zls.is_some() || x.checked_add(w).is_none_or(|n| n > t.desc.width) || y.checked_add(h).is_none_or(|n| n > t.desc.height) {
            s.events.readback(req,readback::FAILED,rect,None);
            return;
        }
        let (status, texels) = match t.format {
            format::RGBA8 => (readback::OK, Texels::Native),
            format::BGRA8 => (readback::OK, Texels::Bgra),
            format::R8 => (readback::OK, Texels::R8),
            format::RG8 => (readback::OK, Texels::Rg8),
            _ => (readback::NATIVE, Texels::Native),
        };
        let readback = Readback { sid: s.id, reply: ReadbackReply::App(req), rect,
            source: ReadSource::Image { hazard: t.hazard, base: t.range.va, stride: u64::from(t.surface.stride_bytes()) },
            bpp: t.surface.format().bytes_per_pixel() as usize, status, texels };
        self.enqueue(self.active_session == Some(s.id), Command::Readback(readback));
    }
    /// The owner's frames get one handle, never reused, which names them while its texture lives.
    fn texture_share(&mut self, s: &mut Session, id: Id) {
        use std::collections::hash_map::Entry;
        let handle = match self.resources.textures.get(&(s.id,id)) {
            // ZLS planes are GPU-tiled: there is no linear image to hand to another session.
            Some(t) if t.zls.is_none() && self.fault.is_none() => match self.shares.entry(t.hazard) {
                // An import passes on its owner's handle, 0 once revoked.
                Entry::Occupied(share) => share.get().handle,
                Entry::Vacant(share) => {
                    self.next_share += 1;
                    share.insert(Share { handle: self.next_share, owner: (s.id,id), holders: 1 }).handle
                }
            },
            _ => 0,
        };
        s.events.texture_shared(id,handle);
    }
    /// Maps the owner's frames at a fresh VA of this session: no copy, the owner's format and layout.
    fn texture_import(&mut self, s: &mut Session, id: Id, handle: u64, kind: u32) -> Option<TextureObj> {
        // A revoked share answers 0, which never names frames.
        if kind != texture_handle::NATIVE || handle == 0 { return None; }
        let (&key, share) = self.shares.iter_mut().find(|(_, share)| share.handle == handle)?;
        let owner = self.resources.textures.get(&share.owner)?;
        let (o, mut desc, format) = (owner.surface, owner.desc, owner.format);
        let range = self.device.import(key).map_err(|e| eprintln!("[agx] texture import: {e}")).ok()?;
        let Ok(surface) = LinearSurfaceTarget::new(range.va, o.width(), o.height(), o.stride_bytes(), o.format()) else {
            if let Err(e) = self.device.release_resource(range.va) { self.lose(error(e)); }
            return None;
        };
        share.holders += 1;
        desc.address = range.va;
        self.texture_destroy(s.id,id);
        self.resources.textures.insert((s.id,id), Texture { range, surface, desc, format, zls: None, hazard: key });
        Some(TextureObj { format, w: desc.width, h: desc.height, depth: 1, mips: 1, usage: usage::SAMPLED | usage::RENDER_TARGET,
            bytes: 0, imported: true, uploaded: 0, lent: None })
    }

    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(),String> {
        let kind = b.kind & buffer_kind::KIND_MASK;
        let store = if kind == buffer_kind::UNIFORM {
            let mut host = Vec::new();
            host.try_reserve_exact(usize::try_from(b.size).map_err(error)?).map_err(error)?;
            host.resize(b.size as usize, 0);
            BufferStore::Host(host)
        } else {
            BufferStore::Gpu(self.reserve(b.size, if kind == buffer_kind::INDEX { Space::Index } else { Space::Data })?)
        };
        self.buffer_destroy(s.id,id);
        b.bytes = match &store { BufferStore::Gpu(a) => a.size, BufferStore::Host(h) => h.len() as u64 };
        self.resources.buffers.insert((s.id,id), Buffer { store, size: b.size, kind: b.kind, indices: IndexBounds::default() });
        Ok(())
    }
    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, _: &mut BufferObj, parts: BufferParts<'_>) {
        let desktop = self.active_session == Some(s.id);
        let Some(b) = self.resources.buffers.get_mut(&(s.id,id)) else { s.stale(); return };
        let index = b.kind & buffer_kind::KIND_MASK == buffer_kind::INDEX;
        let append = b.kind & buffer_kind::APPEND != 0;
        // SAFETY: the HAL lends each part for this submit. No part is kept: a destination takes
        // its bytes at once, or the queue a copy of them.
        let parts = || unsafe { parts.iter() };
        // One part out of range drops the update whole.
        if parts().any(|(off, bytes)| off.checked_add(bytes.len() as u64).is_none_or(|end| end > b.size)) { s.bad(); return; }
        if index {
            // Without room to check its indices the update is dropped too, on both sides alike.
            let end = parts().map(|(off, bytes)| off + bytes.len() as u64).max().unwrap_or(0);
            if b.indices.reserve(end).is_err() { s.bad(); return; }
            for (off, bytes) in parts() { b.indices.upload(off, bytes); }
        }
        let base = match &mut b.store {
            BufferStore::Host(host) => {
                for (off, bytes) in parts() { host[off as usize..off as usize + bytes.len()].copy_from_slice(bytes); }
                return;
            }
            BufferStore::Gpu(a) => a.va,
        };
        for (off, bytes) in parts() {
            // Append slabs never overwrite bytes that a frame in flight reads.
            let result = if append { self.device.write(base + off, bytes) } else { self.write(desktop, base, base + off, bytes) };
            if let Err(e) = result { self.lose(e); return; }
        }
    }
    fn buffer_destroy(&mut self, sid: u32, id: Id) {
        if let Some(a) = self.resources.buffers.remove(&(sid,id)).and_then(|b| b.gpu()) {
            self.commands.push(self.active_session == Some(sid), Command::Free(a));
        }
    }
    fn buffer_evictable(&mut self, _: u32, _: Id) {}

    fn pipeline_create(&mut self, s: &mut Session, id: Id, dialect: u32, blob: &PipelineBlob, _: Attr) -> PipeStatus {
        let mut create = || -> Result<Pipeline,String> {
            let Program { bin, link } = self.ahead.take(s.id, id, dialect, blob).unwrap_or_else(|| Program::decode(dialect, blob))?;
            let code = self.reserve((bin.vertex.code.len()+bin.fragment.code.len()) as u64,Space::Code)?;
            let fs = code.va + bin.vertex.code.len() as u64;
            let desktop = self.active_session == Some(s.id);
            self.write(desktop, code.va, code.va, &bin.vertex.code)?;
            self.write(desktop, code.va, fs, &bin.fragment.code)?;
            Ok(Pipeline {bin,link,code,fs,render_state:blob.render_state,blend:blob.desc.blend,variants:Vec::new(),facts:OnceLock::new()})
        };
        match create() {
            Ok(p) => { self.pipeline_destroy(s.id,id); self.resources.pipelines.insert((s.id,id),p); PipeStatus::Ready }
            Err(e) => PipeStatus::Failed(e),
        }
    }
    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        if let Some(p) = self.resources.pipelines.remove(&(sid,id)) {
            for code in p.allocations() { self.commands.push(self.active_session == Some(sid), Command::Free(code)); }
        }
        false
    }

    fn frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<SubmittedFrame> {
        if self.fault.is_some() || self.barred(sid) { s.bad(); return None; }
        let pkt = view.frames.get(packet as usize)?;
        let passes = view.passes.get(pkt.passes.off as usize..pkt.passes.off.checked_add(pkt.passes.len)? as usize)?;
        let stream = exec::packet_uniforms(view,pkt)?;
        let mut recorded: Vec<RecordedPass> = Vec::new();
        let mut deps = Vec::new();
        let embedded = if kind & !target::FLAGS == target::WINDOW {
            s.windows.get(sid, target).ok().and_then(|w| w.val.embedded)
        } else { None };
        let mut window = false;
        let mut failure = None;
        for p in passes {
            let id = p.color[0];
            let window_pass = id.is_none() && embedded.is_none();
            if window_pass && s.parent != makepad_hal::session::HOST {
                failure = Some("a child pass needs a render target".into());
                break;
            }
            let screen = window_pass && !self.off_display(sid);
            let (rt, hazard) = if let Some(em) = embedded.filter(|_| id.is_none()) {
                match self.ring_surface(s, sid, em.tex) { Ok(surface) => (surface, surface.gpu_va()), Err(e) => { failure = Some(e); break } }
            } else if screen { (self.display, self.display.gpu_va()) } else if window_pass {
                match self.window_surface(sid, target) { Ok(surface) => (surface, surface.gpu_va()), Err(e) => { failure = Some(e); break } }
            } else {
                let Some(t) = self.resources.textures.get(&(sid,id)) else { failure = Some(String::new()); break };
                s.ledger.touch(makepad_hal::ledger::Kind::Texture,id.index,id.gen,pkt.frame,now);
                (t.surface, t.hazard)
            };
            if let Err(e) = self.fragment_variants(sid, view, p, rt.format()) { failure = Some(e); break }
            let trace = profile::PassTrace::begin(self.device.trace_sink, sid, pkt.frame, id, screen);
            match pass::record(&self.resources, &mut self.device, s, view, stream, p, &rt, hazard, screen, &mut deps, pkt.frame, now, trace) {
                Ok(pass) => recorded.push(pass),
                Err(e) => { failure = Some(e); break }
            }
            window |= screen;
        }
        if let Some(e) = failure {
            for mut pass in recorded {
                if let Err(e) = self.device.recycle(pass.take_chunks()) { self.lose(e); }
            }
            if e.is_empty() { s.stale() } else { s.bad(); eprintln!("[agx] frame {}: {e}",pkt.frame); }
            return None;
        }
        s.frame = pkt.frame;
        s.stats.frames += 1;
        s.stats.draws += passes.iter().map(|p| u64::from(p.draws.len)).sum::<u64>();
        let desktop = self.active_session == Some(sid);
        for mut pass in recorded {
            if let Some(trace) = pass.trace.as_mut() { trace.queued(); }
            self.enqueue(desktop, Command::Pass(sid, pass));
        }
        self.commands.push(desktop, Command::Finish {sid,target,kind,frame:pkt.frame,queued_ns:mono_now_ns(),cancelled:false});
        Some(SubmittedFrame {deps,window})
    }
    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32) {
        // Inspect reads a completed surface. The app can ask for its newest
        // submitted frame, including a frame still waiting in the same queue.
        let embedded = s.windows.get(s.id, window).ok().and_then(|w| w.val.embedded);
        let capture = CAPTURE.take();
        if capture.is_some() && self.fault.is_some() { return; }
        let image = |t: &Texture| (ReadSource::Image { hazard: t.hazard, base: t.range.va, stride: u64::from(t.surface.stride_bytes()) }, t.surface);
        let source = match embedded {
            Some(em) => self.resources.textures.get(&(s.id, if capture.is_some() { em.front } else { em.tex })).map(image),
            None if self.off_display(s.id) => self.resources.windows.get(&(s.id, window)).map(image),
            None if self.direct_window(Some(s.id)) == Some(window) => Some((ReadSource::Screen(window), self.display)),
            None => None,
        };
        let Some((source, surface)) = source else {
            // An inspecting caller learns it by its dropped reply port.
            if capture.is_none() { s.events.readback(req,readback::STALE,[0;4],None); }
            return;
        };
        let rect = [0, 0, surface.width(), surface.height()];
        let bgra = matches!(surface.format(), PixelFormat::B8G8R8A8Unorm | PixelFormat::X8R8G8B8Unorm);
        let texels = if bgra { Texels::Bgra } else { Texels::Native };
        let reply = capture.map_or(ReadbackReply::App(req), ReadbackReply::Inspect);
        let readback = Readback { sid: s.id, reply, rect, source, bpp: 4, status: readback::OK, texels };
        self.enqueue(self.active_session == Some(s.id), Command::Readback(readback));
    }
    fn window_closed(&mut self, sid: u32, id: Id) {
        self.free_window_surface(sid, id);
        self.direct_windows.retain(|&entry| entry != (sid, id));
        self.pending_os_geom.retain(|&(s, w, _)| (s, w) != (sid, id));
    }
    fn os(&mut self, sid: u32, cmd: exec::OsCmd) -> bool {
        match cmd {
            exec::OsCmd::WindowCreate { id, kind, .. }
                if matches!(kind & 0xff, window_kind::NORMAL | window_kind::CHROMELESS) =>
            {
                if !self.direct_windows.contains(&(sid, id)) {
                    self.direct_windows.push((sid, id));
                }
                self.pending_os_geom.push((sid, id, true));
                true
            }
            exec::OsCmd::WindowGeom { id, .. } if self.direct_windows.contains(&(sid, id)) => {
                self.pending_os_geom.push((sid, id, false));
                true
            }
            // The desktop's window is paced by the display. Any other is answered at once.
            exec::OsCmd::FrameRequest { id } if self.active_session == Some(sid) && self.direct_windows.contains(&(sid, id)) => {
                self.frame_requested = true;
                true
            }
            // A copy replaces the clipboard, a selection the primary selection; a read answers
            // with every representation the slot's writer left, with the turn's other replies.
            exec::OsCmd::ClipSet { data } => {
                self.clipboard[0] = data.pack().into();
                true
            }
            exec::OsCmd::SelectionSet { text } => {
                self.clipboard[1] = ClipboardData { text, ..Default::default() }.pack().into();
                true
            }
            exec::OsCmd::ClipRead { req, primary } => {
                self.done.push(Done::Clipboard { sid, req, content: self.clipboard[usize::from(primary)].clone() });
                true
            }
            #[cfg(target_os = "linux")]
            exec::OsCmd::DirectDisplay { req, command } => {
                self.display_command(sid, req, command);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;
    use crate::backend::tests::{answers, core, mode, window, CLOCK};
    use makepad_hal::direct::DisplayInventory;
    use makepad_hal::display_profiles::OutputKey;

    /// The scanout buffers' memory, and their first pixel.
    const SCANOUT_PA: u64 = 0x8000_0000;
    const SHOWN: u32 = 0xff11_2233;

    impl mock::Peer {
        /// Gives `bytes` of memory at `pa`, outside the driver's allocations, filled with `word`.
        /// Returns its pages.
        fn back(&self, pa: u64, bytes: u64, word: u32) -> usize {
            let pages: Vec<_> = (pa..pa + bytes).step_by(UAT_PAGE_SIZE as usize)
                .map(|at| (at, Some(Box::new(std::array::from_fn(|i| word.to_le_bytes()[i % 4]))))).collect();
            let count = pages.len();
            self.0.lock().unwrap().pages.extend(pages);
            count
        }
    }

    /// A HAL whose desktop session has the display and never draws: no scanout buffer may move.
    fn idle_desktop() -> (mock::Peer, std::sync::Arc<Hal>, OpenReq, u32) { desktop_drawing(0) }

    /// A HAL whose desktop session draws `frames` frames. Any other that asks for a scanout buffer fails.
    fn desktop_drawing(frames: usize) -> (mock::Peer, std::sync::Arc<Hal>, OpenReq, u32) {
        use apple_agx::fw::{BootConfig, PerfLevel, ThermalPolicy};
        use mock::{Peer, TT};

        struct Display([AgxFramebuffer; 2], usize);
        impl AgxScanoutTarget for Display {
            fn buffers(&self) -> &[AgxFramebuffer] { &self.0 }
            fn acquire(&mut self) -> Result<Option<usize>, String> {
                self.1 = self.1.checked_sub(1).expect("an app's frame acquired scanout");
                Ok(Some(self.1 % 2))
            }
            fn present(&mut self, i: usize) -> Result<(), String> { assert_eq!(i, self.1 % 2); Ok(()) }
            fn release(&mut self, _: usize) { panic!("an app's frame released a display buffer") }
        }

        let peer = Peer::new();
        let levels = [PerfLevel::default(), PerfLevel { freq_a_mhz: 338, freq_b_mhz: 618, core_mv: 640, sram_mv: 700,
            relative_a: 35, relative_b: 60, index_a: 1, index_b: 2 }];
        let cfg = BootConfig { revision: 0x11, period_ms: 4, max_power_mw: 10000, base_pstate: 1, levels: &levels,
            meta_sw_interrupt: 0x3_8101_4248, active_mcc: 3, entropy: 7, policy: ThermalPolicy::g16_default(4, None) };
        let device = AgxDevice::boot(peer.clone(), peer.clone(), peer.clone(), TT, TT + UAT_PAGE_SIZE, &cfg, 2).unwrap();
        let display = Display(std::array::from_fn(|i| AgxFramebuffer {
            pa: SCANOUT_PA + i as u64 * 0x800000, gpu_va: 0x3000_0000 + i as u64 * 0x800000,
            width: 1920, height: 1080, stride: 7680, format: PixelFormat::X8R8G8B8Unorm,
        }), frames);
        let backend = Mutex::new(Some(AgxBackend::new(device, display).unwrap()));
        let hal = Hal::new();
        register(&hal, move |_| Ok(backend.lock().unwrap().take().unwrap()));
        let req = OpenReq { backend: BACKEND_ID, dpi_hint: 1., ..Default::default() };
        let desktop = hal.open(&req).session;
        (peer, hal, req, desktop)
    }

    fn cleared_window(sid: u32, win: Id) -> makepad_hal::CmdWriter {
        let mut cmd = makepad_hal::CmdWriter::new(sid);
        cmd.window_create(win, window_kind::NORMAL, Id::NONE, [0., 0., 64., 32.], false);
        clear(&mut cmd, win, 1);
        cmd
    }

    fn clear(cmd: &mut makepad_hal::CmdWriter, win: Id, frame: u64) {
        cmd.frame_begin(frame, Default::default());
        cmd.pass(Pass { color: [Id::NONE; 4], depth: Id::NONE, load: [pass_load::CLEAR; 5],
            clear: [[0.25, 0.5, 1., 1.]; 4], ..Default::default() });
        cmd.frame_end(win, target::WINDOW);
    }

    /// A visible domain's window has no parent to show it, and the desktop keeps the display.
    #[test]
    fn a_window_beside_the_desktop_draws_and_grabs_its_own_image() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        use makepad_hal::EventStore;
        let (mut peer, hal, req, desktop) = idle_desktop();
        let launch = hal.with_world(|world| world.start_domain(makepad_hal::session::HOST, 1, "app".into(), String::new()));
        let sid = hal.open(&OpenReq { app_key: launch.app_key, ..req }).session;
        assert_eq!(sid, launch.domain);
        let win = Id::new(0, 1);
        hal.submit(&cleared_window(sid, win).buf());
        assert_eq!(peer.kicks(), 1);
        let wait = std::time::Duration::from_millis(5);
        assert!(window_pixels(&hal, sid, win, wait).is_none(), "its pass is still in flight");
        assert!(window_pixels(&hal, desktop, win, wait).is_none(), "the desktop has shown nothing");
        let mut image = 0;
        peer.inspect_sized(1, &[], None, (1920, 1080), &mut image);
        peer.put(image, 0xff40_80ff);
        peer.retire(1);
        hal.pump(0, &mut EventStore::new(sid, 32, 4096).buf());
        let pixels = window_pixels(&hal, sid, win, std::time::Duration::from_secs(1)).expect("the window's own frame");
        assert_eq!((pixels.w, pixels.h, pixels.rgba.len()), (1920, 1080, 1920 * 1080 * 4));
        assert_eq!(&pixels.rgba[..4], &[64, 128, 255, 255]);
        let mut cmd = makepad_hal::CmdWriter::new(sid);
        cmd.window_close(win);
        hal.submit(&cmd.buf());
        assert!(window_pixels(&hal, sid, win, wait).is_none(), "a closed window has no image");
        assert!(hal.close(sid));
        hal.before_exit();
        assert_eq!(peer.live_pages(), 0);
    }

    /// The picture on the display belongs to the window that drew it, also once its session has gone.
    #[test]
    fn a_closed_desktops_picture_is_nobody_elses_window() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        use makepad_hal::EventStore;
        let (mut peer, hal, req, desktop) = desktop_drawing(1);
        let pages = peer.back(SCANOUT_PA, 7680 * 1080, SHOWN);
        let win = Id::new(0, 1);
        let wait = std::time::Duration::from_millis(5);
        let long = std::time::Duration::from_secs(1);
        let app = |hal: &Hal| {
            let launch = hal.with_world(|world| world.start_domain(makepad_hal::session::HOST, 1, "app".into(), String::new()));
            hal.open(&OpenReq { app_key: launch.app_key, ..req }).session
        };
        let window = |sid| {
            let mut cmd = makepad_hal::CmdWriter::new(sid);
            cmd.window_create(win, window_kind::NORMAL, Id::NONE, [0., 0., 64., 32.], false);
            cmd
        };
        let survivor = app(&hal);
        hal.submit(&window(survivor).buf());
        hal.submit(&cleared_window(desktop, win).buf());
        assert_eq!(peer.kicks(), 1);
        assert!(window_pixels(&hal, desktop, win, wait).is_none(), "its first frame is still in flight");
        peer.retire(1);
        hal.pump(0, &mut EventStore::new(desktop, 32, 4096).buf());
        let shown = window_pixels(&hal, desktop, win, long).expect("the desktop's own frame");
        assert_eq!(&shown.rgba[..4], &[0x11, 0x22, 0x33, 0xff]);
        let unseen = Id::new(1, 1);
        let mut cmd = makepad_hal::CmdWriter::new(desktop);
        cmd.window_create(unseen, window_kind::NORMAL, Id::NONE, [0., 0., 64., 32.], false);
        cmd.window_close(win);
        hal.submit(&cmd.buf());
        assert!(window_pixels(&hal, desktop, unseen, wait).is_none(), "a window that drew nothing shows the closed one's picture");
        assert!(window_pixels(&hal, survivor, win, wait).is_none());

        // Nobody has the display now, and its buffers still show the desktop.
        assert!(hal.close(desktop));
        assert!(window_pixels(&hal, survivor, win, wait).is_none(), "the survivor reads the closed desktop's picture");
        let mut cmd = makepad_hal::CmdWriter::new(survivor);
        clear(&mut cmd, win, 1);
        hal.submit(&cmd.buf());
        assert_eq!(peer.kicks(), 2, "its frame waits for no scanout buffer");
        let mut image = 0;
        peer.inspect_sized(2, &[], None, (1920, 1080), &mut image);
        peer.put(image, 0xff40_80ff);
        peer.retire(2);
        hal.pump(0, &mut EventStore::new(survivor, 32, 4096).buf());
        let own = window_pixels(&hal, survivor, win, long).expect("the survivor's own frame");
        assert_eq!(&own.rgba[..4], &[64, 128, 255, 255]);

        // The next session to open has the display, not what is on it.
        let next = app(&hal);
        hal.submit(&window(next).buf());
        assert!(window_pixels(&hal, next, win, wait).is_none(), "the new desktop has shown nothing");
        assert_eq!(&window_pixels(&hal, survivor, win, long).unwrap().rgba[..4], &[64, 128, 255, 255]);
        for sid in [survivor, next] { assert!(hal.close(sid)); }
        hal.before_exit();
        assert_eq!(peer.live_pages(), pages);
    }

    /// A relaunched domain has the session and window ids of the run before it, and none of its
    /// pictures. Only its own frame ends its launch.
    #[test]
    fn a_relaunched_domain_never_reads_the_last_runs_frame() {
        use makepad_hal::{EventStore, HalEvent};
        static ENDING: AtomicUsize = AtomicUsize::new(0);
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let launches = || (ENDING.load(Ordering::Relaxed), STARTED.load(Ordering::Relaxed));
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        for late in [false, true] {
            let (mut peer, hal, req, desktop) = desktop_drawing(if late { 3 } else { 1 });
            let pages = peer.back(SCANOUT_PA, 0x800000 + 7680 * 1080, SHOWN);
            assert!(hal.close(desktop));
            let launch = hal.with_world(|world| world.start_domain(makepad_hal::session::HOST, 1, "app".into(), String::new()));
            let sid = hal.open(&OpenReq { app_key: launch.app_key, ..req }).session;
            let win = Id::new(0, 1);
            let owner = || SCANOUT.try_read().expect("a frame on the display").surface.owner;
            let (wait, long) = (std::time::Duration::from_millis(5), std::time::Duration::from_secs(1));
            hal.submit(&cleared_window(sid, win).buf());
            peer.retire(1);
            hal.pump(0, &mut EventStore::new(sid, 32, 4096).buf());
            assert_eq!(&window_pixels(&hal, sid, win, long).expect("the first run's frame").rgba[..4], &[0x11, 0x22, 0x33, 0xff]);
            assert_eq!(owner(), Some((sid, win)));
            if late {
                let mut cmd = makepad_hal::CmdWriter::new(sid);
                clear(&mut cmd, win, 2);
                hal.submit(&cmd.buf());
                assert_eq!(peer.kicks(), 2, "its second frame is in flight");
            }

            assert!(hal.close(sid));
            assert_eq!(hal.with_world(|world| world.relaunch_domain(sid)).unwrap().domain, sid);
            assert_eq!(hal.open(&OpenReq { app_key: launch.app_key, ..req }).session, sid);
            let mut cmd = makepad_hal::CmdWriter::new(sid);
            cmd.window_create(win, window_kind::NORMAL, Id::NONE, [0., 0., 64., 32.], false);
            hal.submit(&cmd.buf());
            // A read waits for the frame in flight. Without one it is answered at once.
            let limit = if late { wait } else { long };
            assert!(window_pixels(&hal, sid, win, limit).is_none(), "the new run reads the frame on the display");
            assert_eq!(owner(), None);

            if late {
                // The last run's frame ends now, and goes to the display as nobody's.
                let last = FirstFrame::now(0);
                on_app_pre_first_frame_callback(|| { ENDING.fetch_add(1, Ordering::Relaxed); });
                on_app_first_frame_callback(|_| { STARTED.fetch_add(1, Ordering::Relaxed); });
                peer.retire(2);
                let mut events = EventStore::new(sid, 32, 4096);
                let mut buf = events.buf();
                let count = hal.pump(0, &mut buf);
                assert!(!events.reader(count, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::FrameDone { .. })));
                assert_eq!(SCANOUT.try_read().unwrap().surface.frame, 2);
                assert_eq!(owner(), None);
                assert!(window_pixels(&hal, sid, win, long).is_none(), "the new run reads the last one's late frame");
                last.deliver();
                assert_eq!(launches(), (0, 0), "a frame of the last run ended the new one's launch");
                cmd.clear();
                clear(&mut cmd, win, 1);
                hal.submit(&cmd.buf());
                peer.retire(3);
                hal.pump(0, &mut events.buf());
                assert_eq!((owner(), launches()), (Some((sid, win)), (1, 1)), "its own frame ends it, once");
            }
            assert!(hal.close(sid));
            hal.before_exit();
            assert_eq!(peer.live_pages(), pages);
        }
    }

    #[test]
    fn a_relaunched_domain_gets_no_display_answer_of_the_last_run() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut core = core(&mock::Peer::new(), [Ok(AgxModeChange::Pending), Ok(AgxModeChange::Applied)]);
        // One answer the worker has rung for, one it has not, and one the display still owes.
        core.display_command(7, 1, mode("1280x720"));
        core.told.append(&mut core.done);
        core.display_command(7, 2, mode("1280x720"));
        core.display_command(7, 3, mode("1920x1080@120"));
        core.service();
        core.session_closed(7);
        assert!(core.told.is_empty() && core.done.is_empty());

        core.active_session = Some(7);
        core.direct_windows.push((7, window()));
        core.service();
        assert!(core.mode_change.is_none() && answers(&mut core).is_empty(), "the change settles and answers nobody");
        core.display_command(7, 4, mode("1920x1080@120"));
        assert_eq!(answers(&mut core), [(7, 4, None)], "the new run finds the mode it left");
        core.before_exit();
    }

    #[test]
    fn hidden_domain_renders_to_its_own_texture_and_grabs_without_scanout() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        use makepad_hal::{EventStore, HalEvent};
        let (mut peer, hal, req, desktop) = idle_desktop();
        // a hidden domain's windowless parent, as devhub's domain runner opens it
        let parent = hal.with_world(|world| world.open_session(0, makepad_hal::session::HOST, false, 1.0));
        let launch = hal.with_world(|world| world.start_domain(parent, 1, "app".into(), String::new()));
        let info = hal.open(&OpenReq { parent, app_key: launch.app_key, ..req });
        let sid = info.session;
        assert_eq!(sid, launch.domain);
        assert_eq!(info.flags & (info_flags::EMBEDDED | info_flags::DIRECT_DISPLAY), info_flags::EMBEDDED);
        let win = Id::new(0, 1);
        hal.submit(&cleared_window(sid, win).buf());
        assert_eq!(peer.kicks(), 1);
        assert!(window_pixels(&hal, sid, win, std::time::Duration::from_secs(1)).is_none());
        hal.with_world(|world| {
            let ring = world.session(sid).unwrap().windows.get(sid, win).unwrap().val.embedded.unwrap();
            assert!(world.session(parent).unwrap().textures.get(parent, ring.alias).is_ok());
            assert!(world.session(desktop).unwrap().textures.get(desktop, ring.alias).is_err());
        });
        let mut image = 0;
        peer.inspect(1, &[], None, &mut image);
        // The firmware peer validates the pass and emulates its store into the AGX target.
        peer.put(image, 0xff00_8040);
        peer.retire(1);
        let mut events = EventStore::new(sid, 32, 4096);
        hal.pump(0, &mut events.buf());
        let pixels = window_pixels(&hal, sid, win, std::time::Duration::from_secs(1)).expect("completed AGX surface");
        assert_eq!((pixels.w, pixels.h, pixels.rgba.len()), (64, 32, 64 * 32 * 4));
        assert_eq!(&pixels.rgba[..4], &[64, 128, 0, 255]);
        let mut buf = events.buf();
        let count = hal.pump(0, &mut buf);
        assert!(!events.reader(count, buf.arena_len).any(|(_, ev)| matches!(ev, HalEvent::Readback { .. })));
        assert!(hal.close(sid));
        hal.close(parent);
        assert!(hal.with_world(|world| world.session(parent).is_none() && world.session(desktop).is_some()));
        hal.before_exit();
        assert_eq!(peer.live_pages(), 0);
    }

    #[test]
    fn snapshot_lists_the_monitor_under_the_soc_bus_token() {
        let monitor = AgxDisplay {
            generation: 3, monitor: "MKP HDMI".into(), fingerprint: 0x1234_5678_9abc_def0,
            active: (1920, 1080, 60_000), native: Some((3840, 2160, 60_000)),
            modes: vec![(1920, 1080, 60_000), (3840, 2160, 59_940), (3840, 2160, 60_000), (1920, 1080, 119_880), (1024, 768, 0)],
            period_ns: 16_666_666,
        };
        // A 4K desktop the display scales down to the 1080p mode on the wire.
        let snapshot = display_snapshot(Some(&monitor), None, (3840, 2160));
        let [out] = &snapshot.outputs[..] else { panic!("one output") };
        assert_eq!((out.name.as_str(), out.monitor.as_str(), out.fingerprint), (DISPLAY_OUTPUT, "MKP HDMI", 0x1234_5678_9abc_def0));
        assert_eq!((out.width, out.height, out.refresh_hz, out.active, out.status.as_str()), (1920, 1080, 60.0, true, "active"));
        assert_eq!(out.native, Some((3840, 2160, 60.0)));
        assert_eq!(out.modes, [(3840, 2160, 60.0), (1920, 1080, 119.88), (1920, 1080, 60.0)], "one row per size and nominal rate, no rateless mode");
        let key = OutputKey::of(out).expect("a saved profile can name the output");
        assert_eq!((key.pci.as_str(), key.connector.as_str(), key.fingerprint), ("soc:apple-dcp", "HDMI-A-1", 0x1234_5678_9abc_def0));
        let [screen] = &snapshot.screens[..] else { panic!("one screen") };
        assert_eq!((screen.name.as_str(), screen.width, screen.height, screen.primary), (DISPLAY_OUTPUT, 3840, 2160, true));
        assert!(snapshot.direct);
        let read = DisplayInventory::read(&snapshot.pack(2.0)).expect("the packed inventory reads back");
        assert_eq!(read.snapshot.outputs[0].pci.as_deref(), Some(DISPLAY_BUS));
        assert_eq!(read.snapshot.outputs[0].modes, out.modes);

        assert_eq!(resolve_mode(&monitor, None), Ok((3840, 2160, 60_000)), "no mode asks for the native one");
        assert_eq!(resolve_mode(&monitor, Some(" 1920x1080@120 ")), Ok((1920, 1080, 119_880)));
        assert_eq!(resolve_mode(&monitor, Some("1920x1080")), Ok((1920, 1080, 119_880)), "no rate asks for the fastest");
        assert_eq!(resolve_mode(&monitor, Some("3840x2160@59.94")), Ok((3840, 2160, 60_000)));
        assert!(resolve_mode(&monitor, Some("1920x1080@75")).unwrap_err().contains("does not offer"));
        assert!(resolve_mode(&monitor, Some("1024x768")).unwrap_err().contains("does not offer"), "a mode without a rate cannot be asked for");
        assert!(resolve_mode(&monitor, Some("big")).unwrap_err().contains("not a display mode"));
        let unlisted = AgxDisplay { native: None, modes: Vec::new(), ..monitor };
        assert!(resolve_mode(&unlisted, None).is_err());
    }

    #[test]
    fn only_input_and_repeated_slow_frames_make_the_ui_busy() {
        const MS: u64 = 1_000_000;
        const BUDGET: u64 = 16_666_667;
        let ui = UiActivity::new();
        let mut now = MS;
        let mut present = |work_ns: u64| { now += BUDGET; ui.frame(work_ns, BUDGET, now); (now, ui.is_busy(now)) };
        // A minute at a steady 60 Hz.
        let steady = 6 * MS;
        for n in 0..3600 { assert!(!present(steady).1, "frame {n}"); }
        let slow = 24 * MS;
        // Hiccups are not enough, three slow frames in a row are, for as long as they go on.
        for work_ns in [slow, slow, steady, slow, slow] { assert!(!present(work_ns).1); }
        for _ in 0..10 { assert!(present(slow).1); }
        // It ends by itself, also when no other frame comes.
        let (last, _) = present(slow);
        assert!(ui.is_busy(last + UiActivity::WINDOW_NS - 1) && !ui.is_busy(last + UiActivity::WINDOW_NS));
        let at = last + 1000 * MS;
        ui.frame(steady, BUDGET, at);
        ui.note(at);
        assert!(ui.is_busy(at + 99 * MS), "input counts at once");
        // A thread that read its clock earlier but notes later takes nothing back.
        ui.note(at - 200 * MS);
        assert!(ui.is_busy(at + 99 * MS));
        ui.frame(steady, BUDGET, at + 100 * MS);
        assert!(!ui.is_busy(at + 100 * MS));
    }
}
