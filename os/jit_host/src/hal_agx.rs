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

pub use backend::{AgxBackend, AgxWorld};
pub use input_queue::{InputQueue, InputRecord};
pub use device::AgxDevice;
pub use input::AgxInputInbox;
pub use device::{UnifiedMapping, UnifiedPages};
pub use device::compute::{ComputeBudget, ComputeDispatch, ComputeKernel};
pub use apple_agx::apple9::desc::AgxCdmEncoder;
use device::{CommandSpace, PassTiming, Space, DATA};
use pass::{Linkage, RecordedPass};
use scanout::Scanout;
pub use scanout::{AgxPresentedSurface, AgxSurfaceRead};

use apple_agx::{AgxMmio, GfxRtkitTransport, LinearSurfaceTarget, PixelFormat, Texture2dDesc, TextureLayoutKind, UatMemory};
use apple_agx::uat::UAT_PAGE_SIZE;
use apple_agx::payload::ZlsBuffer;
use apple_agx::ring::is_stamp_reached;
use makepad_hal::clipboard::ClipboardData;
use makepad_hal::direct::{self, LinuxDisplayOutput, LinuxDisplaySnapshot};
use makepad_hal::types::clock_ns;
use makepad_hal::{Backend, BackendCtx, Hal, buffers::{CmdView, PipelineBlob}, completion::{Answer, CompletionReply}, exec::{self, Gpu, PipeStatus, SubmittedFrame},
    session::{BufferObj, Session, TextureObj, World}, types::*};
use makepad_os_wm::input::{evdev_to_keycode, keycode, keycode_to_ascii};
use makepad_os_agx_isa::{AgxArch, AgxDrawBinary, ColorTarget, binary::{COMPILER_ABI_VERSION, G16G}, shader_cache::AgxShaderCache};
use makepad_shader::{shader_ir::IrModule, shader_output::ShaderOutput, shader_types::ShaderTypes};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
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
/// A `fn()` taken once, right before the first app frame goes to scanout; 0: none.
static ON_APP_PRE_FIRST_FRAME: AtomicUsize = AtomicUsize::new(0);
static DISPLAY_PERIOD_NS: AtomicU64 = AtomicU64::new(DEFAULT_DISPLAY_PERIOD_NS);
static SCANOUT: Scanout = Scanout::new();
static INJECTED_INPUT: Mutex<InputQueue<AgxInputEvent>> = Mutex::new(InputQueue::new(INJECTED_INPUT_COALESCE_AT));
const INJECTED_INPUT_COALESCE_AT: usize = 512;
const UI_BUSY_WINDOW_NS: u64 = 100_000_000;
static MONO_EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
static LAST_UI_ACTIVITY_NS: AtomicU64 = AtomicU64::new(0);
static GPU_WORK_ACTIVE: AtomicBool = AtomicBool::new(false);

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

/// Records foreground UI input or frame-submission activity (lock-free, single atomic store).
pub fn note_ui_activity() {
    LAST_UI_ACTIVITY_NS.store(mono_now_ns().max(1), Ordering::Release);
}

/// Lock-free foreground busy probe for Relax's background O3 baseline and cache pre-warm workers.
pub fn is_ui_busy() -> bool {
    if GPU_WORK_ACTIVE.load(Ordering::Acquire) {
        return true;
    }
    let last = LAST_UI_ACTIVITY_NS.load(Ordering::Acquire);
    last != 0 && mono_now_ns().saturating_sub(last) < UI_BUSY_WINDOW_NS
}

/// Enqueues a synthetic input event (e.g. from DeskLink remote input) for the active AGX session.
pub fn inject_input_event(ev: AgxInputEvent) {
    note_ui_activity();
    injected_input().push(ev);
}

fn injected_input() -> std::sync::MutexGuard<'static, InputQueue<AgxInputEvent>> {
    INJECTED_INPUT.lock().unwrap_or_else(|p| p.into_inner())
}

fn app_first_frame(now: u64) {
    let callback = *ON_APP_FIRST_FRAME.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(callback) = callback { callback(now); }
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

/// Called on the inspect thread. Wait for the worker only outside the HAL locks.
pub fn hidden_pixels(hal: &Hal, sid: u32, window: Id, timeout: std::time::Duration) -> Option<makepad_hal::Pixels> {
    if hal.backend_info()?.backend != BACKEND_ID { return None; }
    let mut cmd = makepad_hal::CmdWriter::new(sid);
    cmd.snapshot(window, 0);
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    CAPTURE.set(Some(send));
    hal.submit(&cmd.buf());
    // A close racing the submission can consume the command before recording.
    CAPTURE.set(None);
    receive.recv_timeout(timeout).ok()
}

/// Override the display clock cadence (e.g. `8_333_333` ns for 120 Hz DeskLink streaming).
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
pub fn on_app_first_frame_callback(cb: fn(u64)) {
    *ON_APP_FIRST_FRAME.lock().unwrap_or_else(|p| p.into_inner()) = Some(cb);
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
}

/// Lock-free: `(swaps put on screen, monotonic ns of the newest)` on the HAL clock, or None
/// before the first.
pub type VsyncClock = Arc<dyn Fn() -> Option<(u64, u64)> + Send + Sync>;

/// The HAL's inventory of the one monitor: its output row, and the screen the desktop draws
/// at `render` pixels, which the display scales to the mode on the wire.
pub fn display_snapshot(display: &AgxDisplay, render: (u32, u32)) -> LinuxDisplaySnapshot {
    let mode = |(width, height, mhz): AgxMode| (width, height, f64::from(mhz) / 1000.0);
    let (width, height, refresh_hz) = mode(display.active);
    let mut snapshot = direct::single_screen_snapshot(vec![LinuxDisplayOutput {
        name: DISPLAY_OUTPUT.into(), monitor: display.monitor.clone(), fingerprint: display.fingerprint,
        width, height, refresh_hz, active: true, status: "active".into(),
        native: display.native.map(mode), modes: direct::normalize_modes(display.modes.iter().copied().map(mode)),
        pci: Some(DISPLAY_BUS.into()), ..Default::default()
    }], None);
    for screen in &mut snapshot.screens {
        (screen.width, screen.height) = render;
    }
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

/// The largest u16 and u32 index of each upload, keyed by its byte range. A later upload
/// replaces the ranges it covers, so a draw's bound is the largest over the few uploads its
/// slice overlaps, without a scan of its indices. Bytes never uploaded count as index 0.
#[derive(Default)]
struct IndexBounds(BTreeMap<u64, (u64, [u32; 2])>);

impl IndexBounds {
    fn upload(&mut self, off: u64, bytes: &[u8]) {
        let end = off + bytes.len() as u64;
        if bytes.is_empty() { return; }
        // An index the upload only partly covers has an unknown value.
        let max = |width: usize| if off % width as u64 != 0 || bytes.len() % width != 0 { u32::MAX } else {
            bytes.chunks_exact(width).map(|c| match width {
                2 => u32::from(u16::from_le_bytes([c[0], c[1]])),
                _ => u32::from_le_bytes([c[0], c[1], c[2], c[3]]),
            }).max().unwrap_or(0)
        };
        let covered: Vec<u64> = self.0.range(..end).rev().take_while(|(_, &(e, _))| e > off).map(|(&s, _)| s).collect();
        for start in covered {
            let (e, m) = self.0.remove(&start).unwrap();
            if start < off { self.0.insert(start, (off, m)); }
            if e > end { self.0.insert(end, (e, m)); }
        }
        self.0.insert(off, (end, [max(2), max(4)]));
    }

    fn max(&self, begin: u64, end: u64, wide: bool) -> u32 {
        self.0.range(..end).rev().take_while(|(_, &(e, _))| e > begin).map(|(_, &(_, m))| m[usize::from(wide)]).max().unwrap_or(0)
    }
}

#[test]
fn index_bounds_follow_the_uploads_a_draw_overlaps() {
    let le = |v: &[u16]| v.iter().flat_map(|i| i.to_le_bytes()).collect::<Vec<u8>>();
    let mut b = IndexBounds::default();
    b.upload(0, &le(&[0, 999, 998, 997]));
    // A shrunken geometry rewrites the head of the reused buffer.
    b.upload(0, &le(&[0, 1, 2]));
    assert_eq!(b.max(0, 6, false), 2);
    assert_eq!(b.max(0, 8, false), 999);
    assert_eq!(b.max(6, 8, false), 999);
    // The trimmed ends keep their upload's bound: never below a real index.
    b.upload(2, &le(&[7]));
    assert_eq!((b.max(0, 2, false), b.max(2, 4, false), b.max(4, 6, false)), (2, 7, 2));
    assert_eq!(b.max(0, 4, true), u32::MAX, "a half-written u32 index is unknown");
    assert_eq!(b.max(100, 104, false), 0);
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
    /// Serials of queued passes reading it, per queue (desktop, apps).
    reads: [Vec<u64>; 2],
    /// Serials of queued CPU writes.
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
    Free(Allocation),
    Completion(makepad_hal::completion::CompletionReply),
    Pass(u32, RecordedPass),
    Finish { sid: u32, target: Id, kind: u32, frame: u64, queued_ns: u64, cancelled: bool },
    Readback(Readback),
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
    Image { base: u64, stride: u64 },
    /// The scanout buffer on screen when the read happens, which no pass draws.
    Screen,
}

struct Queued {
    serial: u64,
    command: Command,
}

/// Desktop work goes first whenever it can make progress. The queues share nothing but
/// allocations, and the hazards order those: a pass waits only on queued work recorded
/// before it, so neither queue can wait on the other in a cycle.
#[derive(Default)]
struct RenderQueue {
    desktop: VecDeque<Queued>,
    apps: VecDeque<Queued>,
    serial: u64,
}

impl RenderQueue {
    fn push(&mut self, desktop: bool, command: Command) -> u64 {
        if desktop { boot_mark(&APP_GPU_NS, clock_ns); }
        self.serial += 1;
        let queue = if desktop { &mut self.desktop } else { &mut self.apps };
        queue.push_back(Queued { serial: self.serial, command });
        self.serial
    }

    fn is_empty(&self) -> bool { self.desktop.is_empty() && self.apps.is_empty() }

    fn queue(&mut self, desktop: bool) -> &mut VecDeque<Queued> {
        if desktop { &mut self.desktop } else { &mut self.apps }
    }
}

/// Work queued behind its passes' fragment stamps, in queue order.
enum Finishing {
    Frame { stamp: u32, ticket: u64, sid: u32, target: Id, kind: u32, frame: u64, queued_ns: u64, scanout: Option<usize> },
    Completion { stamp: u32, reply: CompletionReply },
}

impl Finishing {
    fn stamp(&self) -> u32 {
        match self { Self::Frame { stamp, .. } | Self::Completion { stamp, .. } => *stamp }
    }
}

/// One step of a queue's front command.
enum Step { Done, Wait }

/// Work the GPU has finished and the HAL's world has not heard of yet.
enum Done {
    /// `presented` carries the GPU time of a frame that reached the display.
    Frame { sid: u32, target: Id, kind: u32, frame: u64, gpu_ns: u64, presented: Option<u64> },
    /// The answer to a session's display request.
    Display { sid: u32, req: u64, tag: u32, refused: Option<String> },
    /// A readback's pixels, None when the GPU could not deliver them.
    Readback { sid: u32, req: u32, status: u32, rect: [u32; 4], pixels: Option<Vec<u8>> },
    /// The answer to a session's clipboard read: the packed `ClipboardData` of the slot it read.
    Clipboard { sid: u32, req: u64, content: Arc<[u8]> },
    DeviceLost,
}

/// A mode request on its way through the display.
struct ModeChange {
    sid: u32,
    req: u64,
    tag: u32,
    mode: AgxMode,
    /// While undoing a mode whose buffers the GPU could not take: the answer owed.
    failed: Option<String>,
}

struct Core<M,R,T,S> {
    device: AgxDevice<M,R,T>,
    scanout: S,
    active_session: Option<u32>,
    display: LinearSurfaceTarget,
    buffers: Vec<AgxFramebuffer>,
    /// The scanout buffer the desktop's current frame draws, until its Finish.
    acquired: Option<usize>,
    /// The scanout buffer last presented, on screen until the next present.
    front: Option<usize>,
    resources: Resources,
    commands: RenderQueue,
    hazards: HashMap<u64, Hazard>,
    /// Textures other sessions can import, by the hazard key of their frames.
    shares: HashMap<u64, Share>,
    next_share: u64,
    finishing: VecDeque<Finishing>,
    /// The timing ticket of each session's frame in recording, and the retired passes' sums.
    tickets: HashMap<u32, u64>,
    next_ticket: u64,
    timings: HashMap<u64, PassTiming>,
    direct_windows: Vec<(u32, Id)>,
    pending_os_geom: Vec<(u32, Id, bool)>,
    fault: Option<String>,
    done: Vec<Done>,
    replies: Vec<(CompletionReply, Answer)>,
    first_frame: Option<u64>,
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
        Ok(Self {device, scanout, active_session: None, display, buffers, acquired: None, front: None,
            resources: Resources::default(), commands: RenderQueue::default(), hazards: HashMap::new(),
            shares: HashMap::new(), next_share: 0, finishing: VecDeque::new(), tickets: HashMap::new(), next_ticket: 0, timings: HashMap::new(),
            direct_windows: Vec::new(), pending_os_geom: Vec::new(), fault: None,
            done: Vec::new(), replies: Vec::new(), first_frame: None,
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
        let refused = match (&command, &self.monitor) {
            _ if !self.direct_windows.iter().any(|&(owner, _)| owner == sid) => Some("this session does not own the display".to_string()),
            (direct::DisplayCommand::Mode { name, mode }, Some(monitor)) if name == DISPLAY_OUTPUT => match resolve_mode(monitor, mode.as_deref()) {
                Err(e) => Some(e),
                Ok(mode) if mode == monitor.active => None,
                Ok(_) if self.mode_change.is_some() => Some("another mode change is running".to_string()),
                Ok(mode) => {
                    self.mode_change = Some(ModeChange { sid, req, tag, mode, failed: None });
                    return;
                }
            },
            (direct::DisplayCommand::Mode { name, .. }, Some(_)) => Some(format!("no display is named {name:?}")),
            (direct::DisplayCommand::Mode { .. }, None) => Some("this display has no modesetting".to_string()),
            _ => Some("this display has one output: only its mode can be changed".to_string()),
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
        let ModeChange { sid, req, tag, failed, .. } = self.mode_change.take().unwrap();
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
                self.mode_change = Some(ModeChange { sid, req, tag, mode, failed: Some(e) });
                return Ok(());
            }
            (Err(e), _) | (_, Err(e)) => {
                self.done.push(Done::Display { sid, req, tag, refused: Some(failed.unwrap_or_else(|| e.clone())) });
                return Err(format!("display mode could not be restored: {e}"));
            }
        };
        self.done.push(Done::Display { sid, req, tag, refused });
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
            if (display.width(), display.height()) != (self.display.width(), self.display.height()) {
                self.drop_passes(|_, pass| pass.window)?;
            }
            self.display = display;
            self.buffers = buffers;
            self.front = None;
        }
        let monitor = self.scanout.display();
        if monitor != self.monitor {
            if let Some(m) = &monitor { set_display_period_ns(m.period_ns); }
            self.monitor = monitor;
            self.monitor_changed = true;
        }
        Ok(())
    }

    /// Remove queued passes that will never publish, with their chunks and queued reads.
    fn drop_passes(&mut self, mut doomed: impl FnMut(u32, &RecordedPass) -> bool) -> Result<(), String> {
        for desktop in [true, false] {
            let queue = std::mem::take(self.commands.queue(desktop));
            let mut kept = VecDeque::with_capacity(queue.len());
            for item in queue {
                match item.command {
                    Command::Pass(sid, mut pass) if doomed(sid, &pass) => {
                        self.unqueue_reads(desktop, item.serial, &pass.reads);
                        self.device.recycle(pass.take_chunks())?;
                    }
                    command => kept.push_back(Queued { serial: item.serial, command }),
                }
            }
            *self.commands.queue(desktop) = kept;
        }
        Ok(())
    }

    fn unqueue_reads(&mut self, desktop: bool, serial: u64, reads: &[u64]) {
        for base in reads {
            if let Some(h) = self.hazards.get_mut(base) { h.reads[usize::from(!desktop)].retain(|&s| s != serial); }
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
            self.write(self.active_session == Some(sid), Command::Write { base: range.va, va: range.va, bytes: code })?;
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

    fn busy(&self) -> bool {
        self.fault.is_none() && (self.device.has_pending() || !self.commands.is_empty() || !self.finishing.is_empty()
            || self.mode_change.is_some())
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

    /// Apply a CPU write at once when nothing can observe the change, else queue it in order.
    fn write(&mut self, desktop: bool, command: Command) -> Result<(), String> {
        let base = match &command { Command::Write { base, .. } | Command::Rows { base, .. } => *base, _ => unreachable!() };
        if self.commands.queue(desktop).is_empty() && self.idle(base) {
            return self.apply(command);
        }
        let serial = self.commands.push(desktop, command);
        self.hazards.entry(base).or_default().writes.push(serial);
        Ok(())
    }

    fn apply(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Write { va, bytes, .. } => self.device.write(va, &bytes),
            Command::Rows { va, stride, row, bytes, .. } => {
                for (i, line) in bytes.chunks_exact(row).enumerate() {
                    self.device.write(va + i as u64 * stride, line)?;
                }
                Ok(())
            }
            _ => unreachable!(),
        }
    }

    /// Retires, completes what retired, then submits whatever can go.
    /// True when it left work it could do at once.
    fn advance(&mut self) -> Result<bool,String> {
        self.device.service().map_err(error)?;
        for (ticket, t) in self.device.take_retired() {
            // A cancelled frame's ticket is gone: its late passes count for nobody.
            let Some(frame) = self.timings.get_mut(&ticket) else { continue };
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
                // A pending mode change decides what starts next.
                if self.mode_change.is_some() { return Ok(true); }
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
                if let Some(h) = self.hazards.get_mut(&base) { h.writes.retain(|&s| s != serial); }
                Ok(Step::Done)
            }
            // The other queue may still hold a pass recorded against it before the free. Later
            // passes cannot name it, and waiting on them could close a cycle between the queues.
            Command::Free(a) if self.hazards.get(&self.device.owner(a.va)).is_some_and(|h| h.reads.iter().flatten().any(|&r| r < serial)) => {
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
            // Later passes of this queue wait behind the read, so none can overwrite the image.
            Command::Readback(r) => {
                // A hidden window's private image has just one writer. Waiting on
                // newer desktop stamps could starve capture under continuous load.
                let stamp = match (&r.reply, r.source) {
                    (ReadbackReply::Inspect(_), ReadSource::Image { base, .. }) =>
                        self.hazards.get(&base).and_then(|h| h.write_stamp),
                    _ => Some(self.device.last_stamp()),
                };
                if stamp.is_some_and(|s| !self.device.stamp_retired(s)) { return wait(self, Command::Readback(r)); }
                self.read_back(r);
                Ok(Step::Done)
            }
            Command::Pass(sid, mut pass) => {
                // Allocations with CPU writes queued earlier in the other queue, and targets that a
                // pass recorded earlier there still has to read, wait for those to go first.
                let blocked = pass.reads.iter().chain(&pass.writes)
                    .any(|b| self.hazards.get(b).is_some_and(|h| h.writes.iter().any(|&w| w < serial)))
                    || pass.writes.iter().any(|b| self.hazards.get(b).is_some_and(|h| h.reads[1 - q].iter().any(|&r| r < serial)));
                if blocked { return wait(self, Command::Pass(sid, pass)); }
                if pass.window {
                    // One scanout buffer at a time: the next frame draws once the last presented.
                    let holding = self.finishing.iter().any(|f| matches!(f, Finishing::Frame { scanout: Some(_), .. }));
                    if self.acquired.is_none() && !holding {
                        if let Some(i) = self.scanout.acquire()? {
                            let fb = self.buffers.get(i).ok_or("invalid AGX scanout buffer index")?;
                            if SCANOUT.try_draw(fb.pa) { self.acquired = Some(i); } else { self.scanout.release(i); }
                        }
                    }
                    let Some(i) = self.acquired else { return wait(self, Command::Pass(sid, pass)) };
                    pass.set_target(&self.buffers[i].surface()?)?;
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
                    self.timings.insert(self.next_ticket, PassTiming::default());
                    self.next_ticket
                });
                if desktop && pass.window { boot_mark(&FIRST_SUBMIT_NS, clock_ns); }
                let Some(stamp) = self.device.submit(&mut pass, after, ticket)? else { return wait(self, Command::Pass(sid, pass)) };
                for &base in &pass.reads {
                    let h = self.hazards.entry(base).or_default();
                    h.reads[q].retain(|&s| s != serial);
                    h.read_stamp = Some(stamp);
                }
                for &base in &pass.writes { self.hazards.entry(base).or_default().write_stamp = Some(stamp); }
                Ok(Step::Done)
            }
            Command::Finish {sid,target,kind,frame,queued_ns,cancelled} => {
                let scanout = if desktop { self.acquired.take() } else { None };
                let ticket = self.tickets.remove(&sid).unwrap_or(0);
                if cancelled {
                    self.timings.remove(&ticket);
                    if let Some(i) = scanout { self.scanout.release(i); }
                    return Ok(Step::Done);
                }
                self.finishing.push_back(Finishing::Frame { stamp: self.device.last_stamp(), ticket, sid, target, kind,
                    frame, queued_ns, scanout });
                Ok(Step::Done)
            }
        }
    }

    /// A queued CPU write lands once the passes the other queue recorded before it that read
    /// the allocation have published, and no published pass that reads or writes it is in
    /// flight. Append buffers never overwrite bytes a frame in flight reads.
    fn writable(&self, base: u64, serial: u64, q: usize) -> bool {
        self.hazards.get(&base).is_none_or(|h| h.reads[1 - q].iter().all(|&r| r > serial)
            && h.read_stamp.is_none_or(|s| self.device.stamp_retired(s))
            && h.write_stamp.is_none_or(|s| self.device.stamp_retired(s)))
    }

    /// Copy a readback's texels out of GPU memory that no pass in flight touches.
    fn read_back(&mut self, r: Readback) {
        let [x, y, w, h] = r.rect;
        let source = match r.source {
            ReadSource::Image { base, stride } => Some((base, stride)),
            ReadSource::Screen => self.front.map(|i| (self.buffers[i].gpu_va, u64::from(self.buffers[i].stride))),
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
                Finishing::Frame { stamp, ticket, sid, target, kind, frame, queued_ns, scanout } => {
                    let gpu = self.timings.get(&ticket).copied().unwrap_or_default();
                    let mut presented = None;
                    if let Some(i) = scanout {
                        let now = clock_ns();
                        let fb = self.buffers[i];
                        let surface = AgxPresentedSurface { phys_addr: fb.pa, width: fb.width, height: fb.height,
                            stride_bytes: fb.stride, frame, present_ns: now };
                        if ON_APP_FIRST_FRAME_ARMED.load(Ordering::Acquire) { app_pre_first_frame(); }
                        if !SCANOUT.try_present(surface, || self.scanout.present(i))? {
                            self.finishing.push_front(Finishing::Frame { stamp, ticket, sid, target, kind, frame, queued_ns, scanout });
                            return Ok(());
                        }
                        self.front = Some(i);
                        presented = Some(gpu.gpu_ns);
                        if let Some(sink) = FRAME_TIMING.get() {
                            let clock = mono_now_ns();
                            let age = |at: u64| if at == 0 { 0 } else { clock.saturating_sub(at) };
                            sink(AgxFrameTiming { frame, begin_age_ns: age(queued_ns), submit_age_ns: age(gpu.submit_ns),
                                done_age_ns: age(gpu.done_ns), gpu_ns: gpu.gpu_ns, target_frame_ns: display_period_ns() });
                        }
                        if ON_APP_FIRST_FRAME_ARMED.swap(false, Ordering::AcqRel) {
                            boot_mark(&FIRST_PRESENT_NS, || now);
                            self.first_frame = Some(now);
                        }
                    }
                    self.timings.remove(&ticket);
                    self.done.push(Done::Frame {sid,target,kind,frame,gpu_ns:gpu.gpu_ns,presented});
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
        GPU_WORK_ACTIVE.store(self.busy(), Ordering::Release);
        more
    }

    /// A fault or timeout stops the queue for good. Nothing may keep holding the display or
    /// the watchdog's frame: every scanout buffer and every waiting reply is handed back.
    fn lose(&mut self, e: String) {
        eprintln!("[agx] render queue stopped: {e}");
        self.fault = Some(e.clone());
        for item in self.commands.desktop.drain(..).chain(self.commands.apps.drain(..)) {
            match item.command {
                Command::Completion(reply) => self.replies.push((reply, Err(e.clone()))),
                Command::Readback(r) => r.finish(&mut self.done, readback::FAILED, None),
                _ => {}
            }
        }
        for f in self.finishing.drain(..) {
            match f {
                Finishing::Frame { scanout: Some(i), .. } => self.scanout.release(i),
                Finishing::Completion { reply, .. } => self.replies.push((reply, Err(e.clone()))),
                Finishing::Frame { .. } => {}
            }
        }
        if let Some(i) = self.acquired.take() { self.scanout.release(i); }
        self.hazards.clear();
        // Handles die with the queue: nothing can order an import's work any more.
        self.shares.clear();
        self.tickets.clear();
        self.timings.clear();
        self.done.push(Done::DeviceLost);
    }

    fn session_closed(&mut self, sid: u32) {
        if self.active_session == Some(sid) { self.active_session = None; }
        self.done.retain(|d| !matches!(d, Done::Frame { sid: owner, .. } | Done::Readback { sid: owner, .. }
            | Done::Clipboard { sid: owner, .. } if *owner == sid));
        self.direct_windows.retain(|&(s, _)| s != sid);
        self.pending_os_geom.retain(|&(s, _, _)| s != sid);
        if let Err(e) = self.drop_passes(|owner, _| owner == sid) { self.lose(e); }
        for queue in [&mut self.commands.desktop, &mut self.commands.apps] {
            queue.retain(|item| !matches!(&item.command, Command::Readback(r) if r.sid == sid));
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
        self.resources.pipelines.close(sid, |p| frees.extend(p.allocations()));
        for a in frees { self.commands.push(desktop, Command::Free(a)); }
    }

    fn before_exit(&mut self) {
        GPU_WORK_ACTIVE.store(false, Ordering::Release);
        // The worker has stopped. Release any waiting inspectors before shutdown.
        for queue in [&mut self.commands.desktop, &mut self.commands.apps] {
            queue.retain(|item| !matches!(&item.command, Command::Readback(_)));
        }
        match self.device.shutdown() {
            Ok(()) => {
                for f in self.finishing.drain(..) {
                    if let Finishing::Frame { scanout: Some(i), .. } = f { self.scanout.release(i); }
                }
                if let Some(i) = self.acquired.take() { self.scanout.release(i); }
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
        let bytes = data.to_vec();
        let row = w as usize * tex_bpp;
        let command = if row as u64 == stride { Command::Write { base, va, bytes } } else { Command::Rows { base, va, stride, row, bytes } };
        if let Err(e) = self.write(self.active_session == Some(s.id), command) { self.lose(e); }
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
            source: ReadSource::Image { base: t.range.va, stride: u64::from(t.surface.stride_bytes()) },
            bpp: t.surface.format().bytes_per_pixel() as usize, status, texels };
        self.commands.push(self.active_session == Some(s.id), Command::Readback(readback));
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
        let mut writes = Vec::new();
        // SAFETY: the HAL lends each part for this submit. Each destination takes its own copy.
        for (off,bytes) in unsafe { parts.iter() } {
            if off.checked_add(bytes.len() as u64).is_none_or(|end| end > b.size) { s.bad(); return; }
            match &mut b.store {
                BufferStore::Host(host) => host[off as usize..off as usize + bytes.len()].copy_from_slice(bytes),
                BufferStore::Gpu(a) => writes.push(Command::Write { base: a.va, va: a.va + off, bytes: bytes.to_vec() }),
            }
            if index { b.indices.upload(off, bytes); }
        }
        for command in writes {
            let result = match command {
                // Append slabs never overwrite bytes that a frame in flight reads.
                Command::Write { va, bytes, .. } if append => self.device.write(va, &bytes),
                command => self.write(desktop, command),
            };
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
            if dialect != DIALECT || blob.desc.compute.len != 0 { return Err("expected AGX draw pipeline".into()); }
            let bin = AgxDrawBinary::decode(blob.code)?;
            if bin.options.arch != AgxArch::Apple9 { return Err("expected Apple9 AGX draw pipeline".into()); }
            let link = Linkage::new(&bin)?;
            let code = self.reserve((bin.vertex.code.len()+bin.fragment.code.len()) as u64,Space::Code)?;
            let fs = code.va + bin.vertex.code.len() as u64;
            let desktop = self.active_session == Some(s.id);
            self.write(desktop, Command::Write { base: code.va, va: code.va, bytes: bin.vertex.code.clone() })?;
            self.write(desktop, Command::Write { base: code.va, va: fs, bytes: bin.fragment.code.clone() })?;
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
        if self.fault.is_some() { s.bad(); return None; }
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
            let screen = id.is_none() && embedded.is_none();
            if screen && s.parent != makepad_hal::session::HOST {
                failure = Some("a child pass needs a render target".into());
                break;
            }
            let (rt, hazard) = if let Some(em) = embedded.filter(|_| id.is_none()) {
                match self.ring_surface(s, sid, em.tex) { Ok(surface) => (surface, surface.gpu_va()), Err(e) => { failure = Some(e); break } }
            } else if screen { (self.display, self.display.gpu_va()) } else {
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
            let serial = self.commands.serial + 1;
            for &base in &pass.reads { self.hazards.entry(base).or_default().reads[usize::from(!desktop)].push(serial); }
            self.commands.push(desktop, Command::Pass(sid, pass));
        }
        self.commands.push(desktop, Command::Finish {sid,target,kind,frame:pkt.frame,queued_ns:mono_now_ns(),cancelled:false});
        note_ui_activity();
        GPU_WORK_ACTIVE.store(true, Ordering::Release);
        Some(SubmittedFrame {deps,window})
    }
    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32) {
        // Inspect reads a completed surface. The app can ask for its newest
        // submitted frame, including a frame still waiting in the same queue.
        let embedded = s.windows.get(s.id, window).ok().and_then(|w| w.val.embedded);
        let capture = CAPTURE.take();
        if capture.is_some() && (self.fault.is_some() || embedded.is_none_or(|em| em.front.is_none())) { return; }
        let (source, surface) = match embedded {
            Some(em) => match self.resources.textures.get(&(s.id, if capture.is_some() { em.front } else { em.tex })) {
                Some(t) => (ReadSource::Image { base: t.range.va, stride: u64::from(t.surface.stride_bytes()) }, t.surface),
                None if capture.is_some() => return,
                None => { s.events.readback(req,readback::STALE,[0;4],None); return }
            },
            None if self.direct_window(Some(s.id)) == Some(window) => (ReadSource::Screen, self.display),
            None => { s.events.readback(req,readback::STALE,[0;4],None); return }
        };
        let rect = [0, 0, surface.width(), surface.height()];
        let bgra = matches!(surface.format(), PixelFormat::B8G8R8A8Unorm | PixelFormat::X8R8G8B8Unorm);
        let texels = if bgra { Texels::Bgra } else { Texels::Native };
        let reply = capture.map_or(ReadbackReply::App(req), ReadbackReply::Inspect);
        let readback = Readback { sid: s.id, reply, rect, source, bpp: 4, status: readback::OK, texels };
        self.commands.push(self.active_session == Some(s.id), Command::Readback(readback));
    }
    fn window_closed(&mut self, sid: u32, id: Id) {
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
    use makepad_hal::direct::DisplayInventory;
    use makepad_hal::display_profiles::OutputKey;

    #[test]
    fn hidden_domain_renders_to_its_own_texture_and_grabs_without_scanout() {
        use apple_agx::fw::{BootConfig, PerfLevel, ThermalPolicy};
        use makepad_hal::{CmdWriter, EventStore, HalEvent};
        use mock::{Peer, TT};

        struct Display([AgxFramebuffer; 2]);
        impl AgxScanoutTarget for Display {
            fn buffers(&self) -> &[AgxFramebuffer] { &self.0 }
            fn acquire(&mut self) -> Result<Option<usize>, String> { panic!("hidden frame acquired scanout") }
            fn present(&mut self, _: usize) -> Result<(), String> { panic!("hidden frame presented") }
            fn release(&mut self, _: usize) { panic!("hidden frame released a display buffer") }
        }

        let mut peer = Peer::new();
        let levels = [PerfLevel::default(), PerfLevel { freq_a_mhz: 338, freq_b_mhz: 618, core_mv: 640, sram_mv: 700,
            relative_a: 35, relative_b: 60, index_a: 1, index_b: 2 }];
        let cfg = BootConfig { revision: 0x11, period_ms: 4, max_power_mw: 10000, base_pstate: 1, levels: &levels,
            meta_sw_interrupt: 0x3_8101_4248, active_mcc: 3, entropy: 7, policy: ThermalPolicy::g16_default(4, None) };
        let device = AgxDevice::boot(peer.clone(), peer.clone(), peer.clone(), TT, TT + UAT_PAGE_SIZE, &cfg, 2).unwrap();
        let display = Display(std::array::from_fn(|i| AgxFramebuffer {
            pa: 0x8000_0000 + i as u64 * 0x800000, gpu_va: 0x3000_0000 + i as u64 * 0x800000,
            width: 1920, height: 1080, stride: 7680, format: PixelFormat::X8R8G8B8Unorm,
        }));
        let backend = Mutex::new(Some(AgxBackend::new(device, display).unwrap()));
        let hal = Hal::new();
        register(&hal, move |_| Ok(backend.lock().unwrap().take().unwrap()));
        let req = OpenReq { backend: BACKEND_ID, dpi_hint: 1., ..Default::default() };
        let desktop = hal.open(&req).session;
        // a hidden domain's windowless parent, as devhub's domain runner opens it
        let parent = hal.with_world(|world| world.open_session(0, makepad_hal::session::HOST, false, 1.0));
        let launch = hal.with_world(|world| world.start_domain(parent, 1, "app".into(), String::new()));
        let info = hal.open(&OpenReq { parent, app_key: launch.app_key, ..req });
        let sid = info.session;
        assert_eq!(sid, launch.domain);
        assert_eq!(info.flags & (info_flags::EMBEDDED | info_flags::DIRECT_DISPLAY), info_flags::EMBEDDED);
        let win = Id::new(0, 1);
        let mut cmd = CmdWriter::new(sid);
        cmd.window_create(win, window_kind::NORMAL, Id::NONE, [0., 0., 64., 32.], false);
        cmd.frame_begin(1, Default::default());
        cmd.pass(Pass { color: [Id::NONE; 4], depth: Id::NONE, load: [pass_load::CLEAR; 5],
            clear: [[0.25, 0.5, 1., 1.]; 4], ..Default::default() });
        cmd.frame_end(win, target::WINDOW);
        hal.submit(&cmd.buf());
        assert_eq!(peer.kicks(), 1);
        assert!(hidden_pixels(&hal, sid, win, std::time::Duration::from_secs(1)).is_none());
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
        let pixels = hidden_pixels(&hal, sid, win, std::time::Duration::from_secs(1)).expect("completed AGX surface");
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
        let snapshot = display_snapshot(&monitor, (3840, 2160));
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
}
