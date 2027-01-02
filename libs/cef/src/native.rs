use crate::{
    ffi, AudioCaptureConfig, AudioCaptureStats, AudioEvent, AudioFormat, AudioPacket,
    BootstrapResult, CapturedFrame, CaptureTimestamp, ConsoleMessage, Error, Evaluation, Frame,
    Result, TEXT_INPUT_MODE_NONE,
};

/// A diagnostic line on stderr that survives a closed pipe. A browser hosted
/// by the window manager keeps painting for a moment after its host has gone
/// and taken the pipe with it; `eprintln!` panics on that write ("failed
/// printing to stderr"), and the panic took the browser down with a crash
/// report on every quit of the desk.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use libloading::Library;
#[cfg(target_os = "macos")]
use makepad_objc_sys::declare::ClassDecl;
#[cfg(target_os = "macos")]
use makepad_objc_sys::runtime::{self, Class, ObjcId, Object, Protocol, Sel, BOOL, NO, YES};
#[cfg(target_os = "macos")]
use makepad_objc_sys::{class, msg_send, sel, sel_impl};
use std::env;
use std::ffi::{c_char, c_void, CString};
use std::os::raw::c_int;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(target_os = "macos")]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::ptr;
use std::slice;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(target_os = "macos")]
extern "C" {
    static NSRunLoopCommonModes: ObjcId;
    static NSAppearanceNameAqua: ObjcId;
    static NSAppearanceNameDarkAqua: ObjcId;
}

#[cfg(target_os = "macos")]
#[link(name = "Metal", kind = "framework")]
extern "C" {
    fn MTLCreateSystemDefaultDevice() -> ObjcId;
}

#[cfg(target_os = "macos")]
#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    fn IOSurfaceLookup(id: u32) -> *mut c_void;
    fn IOSurfaceGetWidth(surface: *mut c_void) -> usize;
    fn IOSurfaceGetHeight(surface: *mut c_void) -> usize;
    fn IOSurfaceGetPixelFormat(surface: *mut c_void) -> u32;
    fn IOSurfaceLock(surface: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(surface: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceGetBaseAddress(surface: *mut c_void) -> *mut c_void;
    fn IOSurfaceGetBytesPerRow(surface: *mut c_void) -> usize;
}

/// `kIOSurfaceLockReadOnly`.
#[cfg(target_os = "macos")]
const IOSURFACE_LOCK_READ_ONLY: u32 = 1;

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

// Metal constants (MTLPixelFormat / MTLTextureType / MTLStorageMode / MTLTextureUsage).
#[cfg(target_os = "macos")]
const MTL_PIXEL_FORMAT_BGRA8_UNORM: u64 = 80;
#[cfg(target_os = "macos")]
const MTL_TEXTURE_TYPE_2D: u64 = 2;
#[cfg(target_os = "macos")]
const MTL_STORAGE_MODE_SHARED: u64 = 0;
#[cfg(target_os = "macos")]
const MTL_TEXTURE_USAGE_SHADER_READ: u64 = 1;
#[cfg(target_os = "macos")]
const MTL_TEXTURE_USAGE_RENDER_TARGET: u64 = 4;

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct MTLOrigin {
    x: u64,
    y: u64,
    z: u64,
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct MTLSize {
    width: u64,
    height: u64,
    depth: u64,
}

/// How a browser delivers its frames. `Accelerated` = CEF paints on the GPU
/// into a pooled IOSurface which we blit into a client-owned IOSurface on
/// every `on_accelerated_paint`; `Software` = the classic CPU BGRA buffer of
/// `on_paint`. `None` = nothing arrived yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderMode {
    None,
    Software,
    Accelerated,
}

/// Our own Metal device + command queue for the IOSurface -> IOSurface blit.
/// This is the system default device, i.e. the same GPU Makepad renders with;
/// both sides talk to the same IOSurface memory, so no cross-device transfer
/// is involved.
#[cfg(target_os = "macos")]
struct MetalBlit {
    device: usize,
    queue: usize,
}

#[cfg(target_os = "macos")]
unsafe impl Send for MetalBlit {}
#[cfg(target_os = "macos")]
unsafe impl Sync for MetalBlit {}

#[cfg(target_os = "macos")]
impl MetalBlit {
    fn device(&self) -> ObjcId {
        self.device as ObjcId
    }

    fn queue(&self) -> ObjcId {
        self.queue as ObjcId
    }
}

#[cfg(target_os = "macos")]
fn metal_blit() -> Option<&'static MetalBlit> {
    static METAL: OnceLock<Option<MetalBlit>> = OnceLock::new();
    METAL
        .get_or_init(|| unsafe {
            let device = MTLCreateSystemDefaultDevice();
            if device.is_null() {
                return None;
            }
            let queue: ObjcId = msg_send![device, newCommandQueue];
            if queue.is_null() {
                return None;
            }
            Some(MetalBlit {
                device: device as usize,
                queue: queue as usize,
            })
        })
        .as_ref()
}

/// Wrap an IOSurface in a Metal texture on our blit device. Returns a +1
/// retained MTLTexture (caller releases).
#[cfg(target_os = "macos")]
unsafe fn metal_texture_for_iosurface(
    device: ObjcId,
    iosurface: *mut c_void,
    width: usize,
    height: usize,
    pixel_format: u64,
) -> ObjcId {
    let descriptor: ObjcId = msg_send![class!(MTLTextureDescriptor), new];
    if descriptor.is_null() {
        return ptr::null_mut();
    }
    let () = msg_send![descriptor, setTextureType: MTL_TEXTURE_TYPE_2D];
    let () = msg_send![descriptor, setPixelFormat: pixel_format];
    let () = msg_send![descriptor, setWidth: width as u64];
    let () = msg_send![descriptor, setHeight: height as u64];
    let () = msg_send![descriptor, setDepth: 1u64];
    let () = msg_send![descriptor, setMipmapLevelCount: 1u64];
    let () = msg_send![descriptor, setStorageMode: MTL_STORAGE_MODE_SHARED];
    let () = msg_send![
        descriptor,
        setUsage: (MTL_TEXTURE_USAGE_SHADER_READ | MTL_TEXTURE_USAGE_RENDER_TARGET)
    ];
    let texture: ObjcId = msg_send![
        device,
        newTextureWithDescriptor: descriptor
        iosurface: iosurface
        plane: 0u64
    ];
    let () = msg_send![descriptor, release];
    texture
}

/// The client-owned copy destination for accelerated paints: an IOSurface
/// created by the HAL and exported through `TextureShare` that
/// we keep retained, plus a Metal view of it on our blit device.
#[cfg(target_os = "macos")]
struct AccelTarget {
    iosurface: usize,
    texture: usize,
    width: usize,
    height: usize,
}

#[cfg(target_os = "macos")]
unsafe impl Send for AccelTarget {}

#[cfg(target_os = "macos")]
impl Drop for AccelTarget {
    fn drop(&mut self) {
        unsafe {
            if self.texture != 0 {
                let () = msg_send![self.texture as ObjcId, release];
            }
            if self.iosurface != 0 {
                CFRelease(self.iosurface as *const c_void);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum DropReason {
    NoTarget,
    RingFull,
    BadFrame,
    CopyFailed,
}

#[derive(Clone, Copy, Debug, Default)]
struct DropCount {
    total: u64,
    since_log: u64,
    last_log: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default)]
struct PaintDrops {
    no_target: DropCount,
    ring_full: DropCount,
    bad_frame: DropCount,
    copy_failed: DropCount,
}

impl PaintDrops {
    fn drop(&mut self, reason: DropReason, now: f64) -> Option<String> {
        let (count, name) = match reason {
            DropReason::NoTarget => (&mut self.no_target, "no target"),
            DropReason::RingFull => (&mut self.ring_full, "ring full"),
            DropReason::BadFrame => (&mut self.bad_frame, "bad frame"),
            DropReason::CopyFailed => (&mut self.copy_failed, "copy failed"),
        };
        count.total += 1;
        count.since_log += 1;
        if count.last_log.is_some_and(|last| now - last < 5.0) {
            return None;
        }
        count.last_log = Some(now);
        let since = std::mem::take(&mut count.since_log);
        Some(format!("paint dropped ({name}): since last log={since}, total={}", count.total))
    }
}

impl std::fmt::Display for PaintDrops {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "drops: no_target={} ring_full={} bad_frame={} copy_failed={}",
            self.no_target.total, self.ring_full.total, self.bad_frame.total, self.copy_failed.total)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct AccelStats {
    frames: u64,
    last_width: usize,
    last_height: usize,
    last_format: c_int,
    last_blit_micros: u64,
    total_blit_micros: u64,
    drops: PaintDrops,
    /// Blits into the target that is registered *right now*, reset to 0 the
    /// moment a different IOSurface is registered. The embedder needs this to
    /// know when a freshly handed-over surface holds a page frame: until it
    /// does, the surface is blank and must not be shown.
    target_frames: u64,
    /// The region of the target the last blit actually filled — `min(paint,
    /// target)`. A target bigger than the page (the embedder over-allocates so
    /// a resize does not need a new surface every step) only holds pixels in
    /// this sub-rect; everything outside it is stale or never written.
    last_copy_width: usize,
    last_copy_height: usize,
}

/// The API version handed to `cef_api_hash`: the ABI layout the structs in
/// `ffi.rs` were written for (the 138 distribution's last). A newer libcef
/// (144, 151, …) keeps serving this layout when asked for it, so one set of
/// structs works across dists; asking for a dist's own newest version would
/// misalign `cef_browser_settings_t` (144 inserts `databases`).
use crate::subprocess::CEF_API_VERSION;
#[cfg(target_os = "macos")]
const HELPER_APP_SUFFIXES: [(&str, &str); 4] = [
    ("", ""),
    (" (GPU)", ".gpu"),
    (" (Plugin)", ".plugin"),
    (" (Renderer)", ".renderer"),
];
#[cfg(target_os = "macos")]
const PKGINFO_CONTENTS: &str = "APPL????";
#[cfg(target_os = "macos")]
const RTLD_FIRST: c_int = 0x100;
#[cfg(target_os = "macos")]
const EXTERNAL_PUMP_TIMER_PLACEHOLDER: i64 = i32::MAX as i64;
#[cfg(target_os = "macos")]
const EXTERNAL_PUMP_MAX_DELAY_MS: i64 = 1000 / 30;
#[cfg(target_os = "macos")]
const MOCK_KEYCHAIN_SWITCH: &str = "use-mock-keychain";
/// Set by measurement (see `use_angle_backend`): `metal` is the lowest-CPU
/// backend that delivers IOSurfaces; `Some("gl")` was the pre-accelerated
/// choice; `None` = Chromium's own default.
#[cfg(target_os = "macos")]
const DEFAULT_USE_ANGLE: Option<&str> = Some("metal");
/// Chromium's own default (ANGLE over D3D11) on Windows.
#[cfg(windows)]
const DEFAULT_USE_ANGLE: Option<&str> = None;
/// Windowless Linux also runs without an X or Wayland display. ANGLE's GL
/// default requires an X display even with the headless Ozone platform.
#[cfg(target_os = "linux")]
const DEFAULT_USE_ANGLE: Option<&str> = Some("vulkan");
const FAVICON_MAX_SIZE: u32 = 64;

struct CefApi {
    cef_api_hash: unsafe extern "C" fn(version: c_int, entry: c_int) -> *const c_char,
    cef_execute_process: unsafe extern "C" fn(
        args: *const ffi::cef_main_args_t,
        application: *mut ffi::cef_app_t,
        windows_sandbox_info: *mut c_void,
    ) -> c_int,
    cef_initialize: unsafe extern "C" fn(
        args: *const ffi::cef_main_args_t,
        settings: *const ffi::cef_settings_t,
        application: *mut ffi::cef_app_t,
        windows_sandbox_info: *mut c_void,
    ) -> c_int,
    cef_get_exit_code: unsafe extern "C" fn() -> c_int,
    cef_shutdown: unsafe extern "C" fn(),
    cef_do_message_loop_work: unsafe extern "C" fn(),
    cef_cookie_manager_get_global_manager: unsafe extern "C" fn(
        callback: *mut ffi::cef_completion_callback_t,
    ) -> *mut ffi::cef_cookie_manager_t,
    cef_browser_host_create_browser_sync: unsafe extern "C" fn(
        window_info: *const ffi::cef_window_info_t,
        client: *mut ffi::cef_client_t,
        url: *const ffi::cef_string_t,
        settings: *const ffi::cef_browser_settings_t,
        extra_info: *mut ffi::cef_dictionary_value_t,
        request_context: *mut ffi::cef_request_context_t,
    ) -> *mut ffi::cef_browser_t,
    cef_string_utf8_to_utf16: unsafe extern "C" fn(
        src: *const c_char,
        src_len: usize,
        output: *mut ffi::cef_string_t,
    ) -> c_int,
    cef_string_utf16_clear: unsafe extern "C" fn(str_: *mut ffi::cef_string_t),
    cef_string_userfree_utf16_free: unsafe extern "C" fn(str_: ffi::cef_string_userfree_t),
    cef_string_list_size: unsafe extern "C" fn(list: ffi::cef_string_list_t) -> usize,
    cef_string_list_value: unsafe extern "C" fn(
        list: ffi::cef_string_list_t,
        index: usize,
        value: *mut ffi::cef_string_t,
    ) -> c_int,
}

#[cfg(target_os = "macos")]
struct RuntimePaths {
    framework_bin: PathBuf,
    framework_dir: PathBuf,
    _resources_dir: PathBuf,
}

/// The binary distribution as laid out on Windows: `Release/libcef.dll` with
/// its sibling DLLs (the module dir), `Resources/` with the pak files,
/// `icudtl.dat` and `locales/`.
#[cfg(any(windows, target_os = "linux"))]
struct RuntimePaths {
    libcef: PathBuf,
    module_dir: PathBuf,
    resources_dir: PathBuf,
}

struct Runtime {
    _library: Library,
    api: CefApi,
    _paths: RuntimePaths,
    state: Mutex<RuntimeState>,
    /// Browsers created and not yet gone: counted up when one is made and
    /// down when CEF says it has closed, which is what `shutdown` waits for.
    live_browsers: AtomicUsize,
    #[cfg(target_os = "macos")]
    browsers: Mutex<Vec<std::sync::Weak<AtomicUsize>>>,
}

#[derive(Default)]
struct RuntimeState {
    initialized: bool,
    shutting_down: bool,
    app: usize,
    #[cfg(target_os = "macos")]
    main_loop: Option<makepad_hal::MainLoopGuard>,
    #[cfg(target_os = "macos")]
    shutdown_flush: Option<Arc<AtomicBool>>,
}

#[cfg(target_os = "macos")]
struct SyntheticAppBundle {
    bundle_dir: PathBuf,
    framework_dir: PathBuf,
    helper_executable: PathBuf,
    log_file: PathBuf,
}

#[cfg(unix)]
struct MainArgsStorage {
    _args: Vec<CString>,
    _ptrs: Vec<*mut c_char>,
    main_args: ffi::cef_main_args_t,
}

/// Windows CEF takes the module handle and reads `GetCommandLineW` itself;
/// the switches unix passes in argv go in through
/// `app_on_before_command_line_processing`.
#[cfg(windows)]
struct MainArgsStorage {
    main_args: ffi::cef_main_args_t,
}

struct CefString {
    value: ffi::cef_string_t,
    clear: unsafe extern "C" fn(*mut ffi::cef_string_t),
}

struct CaptureClock(Instant);

impl Default for CaptureClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

#[derive(Default)]
struct SharedBrowserState {
    view: Mutex<ViewState>,
    frame: Mutex<Option<CapturedFrame>>,
    capture_clock: CaptureClock,
    navigation_epoch: AtomicU64,
    editable_focus: AtomicBool,
    /// Accelerated paint: the copy destination and the frame statistics.
    #[cfg(target_os = "macos")]
    accel_target: Mutex<Option<Arc<AccelTarget>>>,
    /// An external sink of accelerated frames; it replaces `accel_target`.
    frame_sink: Mutex<Option<Arc<dyn crate::FrameSink>>>,
    /// The sink's slot textures wrapped for the blit, by handle.
    #[cfg(target_os = "macos")]
    sink_targets: Mutex<Vec<(u64, Arc<AccelTarget>)>>,
    accel: Mutex<AccelStats>,
    accel_frames: AtomicU64,
    software_frames: AtomicU64,
    /// Navigation state mirrored from the display/load handlers. `nav_gen`
    /// bumps on every change so the embedder can poll cheaply.
    nav: Mutex<NavState>,
    nav_gen: AtomicU64,
    /// `window.open` / target=_blank requests, cancelled as native popups and
    /// handed to the embedder to open as tabs.
    popup_requests: Mutex<Vec<String>>,
    /// Addresses of the main frame that the guard refused.
    refused_navigations: Mutex<Vec<String>>,
    /// The latest decoded favicon bitmap (BGRA, premultiplied).
    favicon: Mutex<Option<Frame>>,
    favicon_url: Mutex<String>,
    /// Audio capture, absent until the embedder asks for it: a browser that
    /// never does hands CEF no audio handler at all.
    audio: OnceLock<AudioTap>,
    /// What the page wrote to its console, newest last, until the embedder
    /// takes it; bounded, so a page that logs in a loop costs a few
    /// kilobytes and nothing else.
    console: Mutex<std::collections::VecDeque<ConsoleMessage>>,
    /// Evaluations handed out so far: each one's answer comes back through
    /// the console under its own number.
    evaluations: AtomicU64,
    /// The page's current text selection, as Chromium last reported it
    /// (`OnTextSelectionChanged`): what a copy or cut puts on the
    /// embedder's clipboard. Written and read on the thread that pumps CEF.
    selection: Mutex<String>,
}

/// Packets the queue to the embedder holds before the capture thread drops
/// one: about ten seconds at the default packet size, so a UI thread stalled
/// behind a dialog loses nothing.
const AUDIO_QUEUE_PACKETS: usize = 512;
/// Packet buffers made up front. The embedder hands each one back as it
/// drains, so in a steady state the capture thread never allocates.
const AUDIO_POOL_PACKETS: usize = 64;

/// The half of a browser's audio capture that CEF's threads touch.
///
/// Chromium's capture thread must never wait on the embedder, so nothing here
/// is a lock the embedder can hold: packets and stream changes go out through
/// a bounded `try_send`, buffers come back through a `try_recv`, and the rest
/// is atomics. `capture` is a mutex only to make the type `Sync`; it is taken
/// with `try_lock`, by capture callbacks alone.
struct AudioTap {
    enabled: AtomicBool,
    want_sample_rate: AtomicU32,
    want_channels: AtomicU32,
    want_frames_per_buffer: AtomicU32,
    events: SyncSender<AudioEvent>,
    capture: Mutex<AudioCaptureSide>,
    /// The stream now running, for an embedder that lost a `Started` or a
    /// `Stopped` to a full queue.
    streaming: AtomicBool,
    epoch: AtomicU32,
    navigation_epoch: AtomicU64,
    sample_rate: AtomicU32,
    channels: AtomicU32,
    channel_layout: AtomicU32,
    frames_per_buffer: AtomicU32,
    packets: AtomicU64,
    dropped_packets: AtomicU64,
    dropped_frames: AtomicU64,
    pool_misses: AtomicU64,
}

struct AudioCaptureSide {
    spare: Receiver<Vec<f32>>,
    /// The buffer of a packet the queue refused, kept for the next one.
    held: Option<Vec<f32>>,
}

/// The embedder's half: owned by the [`Browser`], on the thread that pumps.
struct AudioDrain {
    events: Receiver<AudioEvent>,
    recycle: SyncSender<Vec<f32>>,
    /// The stream the embedder has been told about.
    streaming: bool,
    epoch: u32,
    /// Events made up to cover a lost `Started`/`Stopped`, and the packet
    /// that revealed the loss, in the order the embedder must see them.
    pending: VecDeque<AudioEvent>,
}

impl AudioDrain {
    /// A stream the embedder has not heard of: the one before it ends first,
    /// if its `Stopped` never arrived.
    fn begin(&mut self, format: AudioFormat) {
        if self.streaming {
            self.pending.push_back(AudioEvent::Stopped);
        }
        self.streaming = true;
        self.epoch = format.epoch;
        self.pending.push_back(AudioEvent::Started(format));
    }
}

impl AudioTap {
    fn format(&self) -> AudioFormat {
        AudioFormat {
            epoch: self.epoch.load(Ordering::Acquire),
            sample_rate: self.sample_rate.load(Ordering::Acquire),
            channels: self.channels.load(Ordering::Acquire),
            channel_layout: self.channel_layout.load(Ordering::Acquire) as i32,
            frames_per_buffer: self.frames_per_buffer.load(Ordering::Acquire),
        }
    }

    fn set_config(&self, config: AudioCaptureConfig) {
        self.want_sample_rate
            .store(config.sample_rate.clamp(8_000, 192_000), Ordering::Release);
        self.want_channels
            .store(if config.channels == 1 { 1 } else { 2 }, Ordering::Release);
        self.want_frames_per_buffer
            .store(config.frames_per_buffer.clamp(128, 8_192), Ordering::Release);
    }
}

#[derive(Default, Clone, Debug)]
struct NavState {
    title: String,
    url: String,
    loading: bool,
    can_go_back: bool,
    can_go_forward: bool,
}

#[derive(Clone, Copy)]
struct ViewState {
    width: usize,
    height: usize,
    scale_factor: f32,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            width: 1,
            height: 1,
            scale_factor: 1.0,
        }
    }
}

#[repr(C)]
struct RenderHandler {
    cef_render_handler: ffi::cef_render_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct ClientHandler {
    cef_client: ffi::cef_client_t,
    ref_count: AtomicUsize,
    render_handler: *mut RenderHandler,
    display_handler: *mut DisplayHandler,
    load_handler: *mut LoadHandler,
    life_span_handler: *mut LifeSpanHandler,
    audio_handler: *mut AudioHandler,
    /// Null for a browser without a guard.
    request_handler: *mut RequestHandler,
}

/// Asks the browser's guard about its documents, and hands out what asks it about every request.
#[repr(C)]
struct RequestHandler {
    cef_request_handler: ffi::cef_request_handler_t,
    ref_count: AtomicUsize,
    resources: *mut ResourceRequestHandler,
    guard: Arc<dyn crate::RequestGuard>,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct ResourceRequestHandler {
    cef_resource_request_handler: ffi::cef_resource_request_handler_t,
    ref_count: AtomicUsize,
    guard: Arc<dyn crate::RequestGuard>,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct AudioHandler {
    cef_audio_handler: ffi::cef_audio_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct DisplayHandler {
    cef_display_handler: ffi::cef_display_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct LoadHandler {
    cef_load_handler: ffi::cef_load_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct LifeSpanHandler {
    cef_life_span_handler: ffi::cef_life_span_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

/// Told once when something CEF was asked to do is done. Holds a flag the
/// asker polls while turning the loop; the object lives as long as CEF
/// holds a reference to it.
#[repr(C)]
struct CompletionCallback {
    cef_callback: ffi::cef_completion_callback_t,
    ref_count: AtomicUsize,
    done: Arc<AtomicBool>,
}

/// `#[repr(C)]` like every handler CEF is handed: CEF gets a pointer to
/// the first field and hands it back as the whole struct.
#[repr(C)]
struct DownloadImageCallback {
    cef_callback: ffi::cef_download_image_callback_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

/// The `cef_base_ref_counted_t` vtable for a `#[repr(C)]` handler whose first
/// field is the CEF struct. `$drop_hook` runs right before the box is freed.
macro_rules! impl_ref_counted {
    ($ty:ident, $add_ref:ident, $release:ident, $has_one:ident, $has_at_least_one:ident, $drop_hook:expr) => {
        unsafe extern "system" fn $add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
            let this = self_ as *mut $ty;
            (*this).ref_count.fetch_add(1, Ordering::Relaxed);
        }

        unsafe extern "system" fn $release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
            let this = self_ as *mut $ty;
            if (*this).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
                let hook: unsafe fn(*mut $ty) = $drop_hook;
                hook(this);
                drop(Box::from_raw(this));
                1
            } else {
                0
            }
        }

        unsafe extern "system" fn $has_one(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
            let this = self_ as *mut $ty;
            ((*this).ref_count.load(Ordering::Acquire) == 1) as c_int
        }

        unsafe extern "system" fn $has_at_least_one(
            self_: *mut ffi::cef_base_ref_counted_t,
        ) -> c_int {
            let this = self_ as *mut $ty;
            ((*this).ref_count.load(Ordering::Acquire) >= 1) as c_int
        }
    };
}

unsafe fn no_drop_hook<T>(_this: *mut T) {}

impl_ref_counted!(
    CompletionCallback,
    completion_add_ref,
    completion_release,
    completion_has_one_ref,
    completion_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    DisplayHandler,
    display_add_ref,
    display_release,
    display_has_one_ref,
    display_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    LoadHandler,
    load_add_ref,
    load_release,
    load_has_one_ref,
    load_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    LifeSpanHandler,
    life_span_add_ref,
    life_span_release,
    life_span_has_one_ref,
    life_span_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    AudioHandler,
    audio_add_ref,
    audio_release,
    audio_has_one_ref,
    audio_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    DownloadImageCallback,
    download_image_add_ref,
    download_image_release,
    download_image_has_one_ref,
    download_image_has_at_least_one_ref,
    no_drop_hook
);

unsafe fn request_drop_hook(this: *mut RequestHandler) {
    release_param((*this).resources);
}

impl_ref_counted!(
    RequestHandler,
    request_add_ref,
    request_release,
    request_has_one_ref,
    request_has_at_least_one_ref,
    request_drop_hook
);
impl_ref_counted!(
    ResourceRequestHandler,
    resource_request_add_ref,
    resource_request_release,
    resource_request_has_one_ref,
    resource_request_has_at_least_one_ref,
    no_drop_hook
);

/// Copy a CEF UTF-16 string into a Rust `String`.
unsafe fn cef_string_to_string(value: *const ffi::cef_string_t) -> String {
    if value.is_null() {
        return String::new();
    }
    let value = &*value;
    if value.str_.is_null() || value.length == 0 {
        return String::new();
    }
    String::from_utf16_lossy(slice::from_raw_parts(value.str_, value.length))
}

/// Hand a handler pointer back to CEF with an extra reference, the way every
/// `get_*_handler` accessor must.
unsafe fn add_ref_and_return<T>(handler: *mut T) -> *mut T {
    if handler.is_null() {
        return ptr::null_mut();
    }
    let base = handler as *mut ffi::cef_base_ref_counted_t;
    if let Some(add_ref) = (*base).add_ref {
        add_ref(base);
    }
    handler
}

#[repr(C)]
struct BrowserProcessHandler {
    cef_browser_process_handler: ffi::cef_browser_process_handler_t,
    ref_count: AtomicUsize,
}

#[repr(C)]
struct AppHandler {
    cef_app: ffi::cef_app_t,
    ref_count: AtomicUsize,
    browser_process_handler: *mut BrowserProcessHandler,
}

#[cfg(target_os = "macos")]
struct ExternalPump {
    handler: usize,
    timer: Mutex<usize>,
    is_active: AtomicBool,
    reentrancy_detected: AtomicBool,
}

/// How a browser is made, beyond its address and size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BrowserOptions {
    /// Deliver every frame as a CPU buffer through [`Browser::take_frame`]
    /// even where GPU paint is available: for an embedder that reads the
    /// pixels (records them, delays them, sends them on) rather than
    /// showing the page as it is painted. Off, the browser paints the way
    /// [`accelerated_paint_requested`] says.
    pub software_frames: bool,
}

pub struct Browser {
    /// CEF owns this reference on its UI thread; the app only queues work naming it.
    browser: Arc<AtomicUsize>,
    error: Arc<Mutex<Option<String>>>,
    state: Arc<SharedBrowserState>,
    width: usize,
    height: usize,
    scale_factor: f32,
    accelerated: bool,
    hidden: bool,
    audio: Option<AudioDrain>,
}

/// A snapshot of the accelerated-paint statistics for reporting.
#[derive(Clone, Copy, Debug, Default)]
pub struct AcceleratedStats {
    pub frames: u64,
    pub last_width: usize,
    pub last_height: usize,
    /// `1` = BGRA_8888, `0` = RGBA_8888 (cef_color_type_t).
    pub last_format: i32,
    pub last_blit_micros: u64,
    pub total_blit_micros: u64,
    pub no_target: u64,
    pub ring_full: u64,
    pub bad_frame: u64,
    pub copy_failed: u64,
    /// Blits into the currently registered target since it was registered.
    /// `0` means the surface handed to `set_accelerated_target` is still
    /// blank — show the previous one until this turns non-zero.
    pub target_frames: u64,
    /// The sub-rect of the target the last blit filled (`min(paint, target)`);
    /// the region outside it holds no page pixels. Sample only this part.
    pub last_copy_width: usize,
    pub last_copy_height: usize,
}

unsafe fn load_symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T> {
    let symbol = library.get::<T>(name).map_err(|err| {
        Error::new(format!(
            "failed to load {}: {err}",
            String::from_utf8_lossy(name)
        ))
    })?;
    Ok(*symbol)
}

fn runtime_paths() -> Result<RuntimePaths> {
    let exe = env::current_exe().unwrap_or_default();
    let paths = makepad_cef_locate::find_runtime(&exe).map_err(|err| Error::new(err.to_string()))?;
    #[cfg(target_os = "macos")]
    let paths = RuntimePaths {
        framework_bin: paths.library,
        framework_dir: paths.module_dir,
        _resources_dir: paths.resources_dir,
    };
    #[cfg(any(windows, target_os = "linux"))]
    let paths = RuntimePaths {
        libcef: paths.library,
        module_dir: paths.module_dir,
        resources_dir: paths.resources_dir,
    };
    Ok(paths)
}

/// The Windows distribution keeps `Resources/` (icudtl.dat, the pak files,
/// locales/) apart from `Release/` (libcef.dll), but libcef looks for them
/// next to itself — icudtl.dat with no override at all ("Invalid file
/// descriptor to ICU data received" and a breakpoint otherwise). Link the
/// resources into the DLL's directory once, so the untouched download is a
/// working layout.
#[cfg(any(windows, target_os = "linux"))]
fn ensure_flat_layout(paths: &RuntimePaths) -> Result<()> {
    link_tree(&paths.resources_dir, &paths.module_dir)
}

/// Every file under `source` appears under `target` (same relative path):
/// a hard link when the volume allows it, a copy otherwise; files already
/// there are left alone, so a second call is a cheap walk.
#[cfg_attr(not(windows), allow(dead_code))]
fn link_tree(source: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", target.display())))?;
    let entries = std::fs::read_dir(source)
        .map_err(|err| Error::new(format!("failed to read {}: {err}", source.display())))?;
    for entry in entries {
        let entry = entry
            .map_err(|err| Error::new(format!("failed to read {}: {err}", source.display())))?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        if from.is_dir() {
            link_tree(&from, &to)?;
            continue;
        }
        if to.exists() {
            continue;
        }
        if std::fs::hard_link(&from, &to).is_err() {
            std::fs::copy(&from, &to).map_err(|err| {
                Error::new(format!(
                    "failed to place {} at {}: {err}",
                    from.display(),
                    to.display()
                ))
            })?;
        }
    }
    Ok(())
}

static RUNTIME: OnceLock<Result<Runtime>> = OnceLock::new();

fn runtime() -> Result<&'static Runtime> {
    let runtime_result = RUNTIME.get_or_init(|| {
        let paths = runtime_paths()?;
        #[cfg(any(windows, target_os = "linux"))]
        ensure_flat_layout(&paths)?;
        // the library CEF's subprocesses load: a program running on the makepad loader (Relax)
        // is the loader's process, and the loader runs `cef_execute_process` from this library
        // when CEF starts it with `--type=..` (Linux, Windows; macOS starts its helper bundle)
        #[cfg(any(windows, target_os = "linux"))]
        env::set_var("MAKEPAD_CEF_LIBRARY", &paths.libcef);
        // loading the framework installs Chromium's malloc shim (a library constructor): threads
        // that allocate on their own are parked across it (makepad-alloc-epoch)
        #[cfg(target_os = "macos")]
        makepad_alloc_epoch::before_allocator_swap();
        #[cfg(target_os = "macos")]
        let library = unsafe {
            libloading::os::unix::Library::open(
                Some(&paths.framework_bin),
                libloading::os::unix::RTLD_LAZY | libloading::os::unix::RTLD_LOCAL | RTLD_FIRST,
            )
            .map(Library::from)
        };
        #[cfg(target_os = "macos")]
        makepad_alloc_epoch::after_allocator_swap();
        #[cfg(target_os = "macos")]
        let library = library
        .map_err(|err| {
            Error::new(format!(
                "failed to load {}: {err}",
                paths.framework_bin.display()
            ))
        })?;
        // libcef.dll imports chrome_elf.dll and friends from its own
        // directory, which is not the executable's: search the DLL's
        // directory as well as the defaults.
        #[cfg(windows)]
        let library = unsafe {
            libloading::os::windows::Library::load_with_flags(
                &paths.libcef,
                libloading::os::windows::LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                    | libloading::os::windows::LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
            .map(Library::from)
        }
        .map_err(|err| Error::new(format!("failed to load {}: {err}", paths.libcef.display())))?;
        #[cfg(target_os = "linux")]
        let library = unsafe {
            libloading::os::unix::Library::open(
                Some(&paths.libcef), libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_LOCAL,
            ).map(Library::from)
        }.map_err(|err| Error::new(format!("failed to load {}: {err}", paths.libcef.display())))?;
        // libcef's memory dump CHECKs glibc's int-field mallinfo: see malloc_compat.rs
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        crate::malloc_compat::install();
        let api = unsafe {
            CefApi {
                cef_api_hash: load_symbol(&library, b"cef_api_hash\0")?,
                cef_execute_process: load_symbol(&library, b"cef_execute_process\0")?,
                cef_initialize: load_symbol(&library, b"cef_initialize\0")?,
                cef_get_exit_code: load_symbol(&library, b"cef_get_exit_code\0")?,
                cef_shutdown: load_symbol(&library, b"cef_shutdown\0")?,
                cef_do_message_loop_work: load_symbol(&library, b"cef_do_message_loop_work\0")?,
                cef_cookie_manager_get_global_manager: load_symbol(
                    &library,
                    b"cef_cookie_manager_get_global_manager\0",
                )?,
                cef_browser_host_create_browser_sync: load_symbol(
                    &library,
                    b"cef_browser_host_create_browser_sync\0",
                )?,
                cef_string_utf8_to_utf16: load_symbol(&library, b"cef_string_utf8_to_utf16\0")?,
                cef_string_utf16_clear: load_symbol(&library, b"cef_string_utf16_clear\0")?,
                cef_string_userfree_utf16_free: load_symbol(&library, b"cef_string_userfree_utf16_free\0")?,
                cef_string_list_size: load_symbol(&library, b"cef_string_list_size\0")?,
                cef_string_list_value: load_symbol(&library, b"cef_string_list_value\0")?,
            }
        };

        let hash = unsafe { (api.cef_api_hash)(CEF_API_VERSION, 0) };
        if hash.is_null() {
            return Err(Error::new("cef_api_hash returned a null pointer"));
        }

        Ok(Runtime {
            live_browsers: AtomicUsize::new(0),
            #[cfg(target_os = "macos")]
            browsers: Mutex::new(Vec::new()),
            _library: library,
            api,
            _paths: paths,
            state: Mutex::new(RuntimeState::default()),
        })
    });
    runtime_result
        .as_ref()
        .map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
fn objc_bool(value: bool) -> BOOL {
    if value {
        YES
    } else {
        NO
    }
}

#[cfg(target_os = "macos")]
extern "C" fn cef_is_handling_send_event(_this: &Object, _cmd: Sel) -> BOOL {
    objc_bool(CEF_HANDLING_SEND_EVENT.load(Ordering::Acquire))
}

#[cfg(target_os = "macos")]
extern "C" fn cef_set_handling_send_event(_this: &Object, _cmd: Sel, handling: BOOL) {
    CEF_HANDLING_SEND_EVENT.store(handling != NO, Ordering::Release);
}

#[cfg(target_os = "macos")]
extern "C" fn cef_application_send_event(this: &Object, _cmd: Sel, event: ObjcId) {
    let previous = CEF_HANDLING_SEND_EVENT.swap(true, Ordering::AcqRel);
    unsafe {
        let superclass = Class::get("MakepadCefApplication").and_then(|class| class.superclass()).unwrap_or(class!(NSApplication));
        let () = msg_send![super(this, superclass), sendEvent: event];
    };
    CEF_HANDLING_SEND_EVENT.store(previous, Ordering::Release);
}

#[cfg(target_os = "macos")]
fn ensure_cef_application_class() -> Result<&'static Class> {
    static APP_CLASS: OnceLock<Result<&'static Class>> = OnceLock::new();
    APP_CLASS
        .get_or_init(|| unsafe {
            if let Some(existing) = Class::get("MakepadCefApplication") {
                return Ok(existing);
            }

            let app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let superclass = &*(runtime::object_getClass(app) as *const Class);
            let mut decl = ClassDecl::new("MakepadCefApplication", superclass)
                .ok_or_else(|| Error::new("failed to allocate MakepadCefApplication"))?;
            if let Some(protocol) = Protocol::get("CefAppProtocol") {
                decl.add_protocol(protocol);
            }
            decl.add_method(
                sel!(isHandlingSendEvent),
                cef_is_handling_send_event as extern "C" fn(&Object, Sel) -> BOOL,
            );
            decl.add_method(
                sel!(setHandlingSendEvent:),
                cef_set_handling_send_event as extern "C" fn(&Object, Sel, BOOL),
            );
            decl.add_method(
                sel!(sendEvent:),
                cef_application_send_event as extern "C" fn(&Object, Sel, ObjcId),
            );
            Ok(decl.register())
        })
        .as_ref()
        .map(|class| *class)
        .map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
fn ensure_cef_application_patch() -> Result<()> {
    static PATCH_RESULT: OnceLock<Result<()>> = OnceLock::new();
    PATCH_RESULT
        .get_or_init(|| unsafe {
            let app_class = ensure_cef_application_class()?;
            let ns_app: ObjcId = msg_send![app_class, sharedApplication];
            if ns_app.is_null() {
                return Err(Error::new(
                    "MakepadCefApplication sharedApplication returned null",
                ));
            }

            let actual_class = runtime::object_getClass(ns_app as *const Object) as *mut Class;
            if actual_class.is_null() {
                return Err(Error::new("object_getClass(NSApp) returned null"));
            }

            let actual_class = &*actual_class;
            if actual_class.name() != app_class.name() {
                extern "C" { fn object_setClass(object: ObjcId, class: *const Class) -> *const Class; }
                object_setClass(ns_app, app_class);
            }
            Ok(())
        })
        .as_ref()
        .map(|_| ())
        .map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
static CEF_HANDLING_SEND_EVENT: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
extern "C" fn external_pump_timer_fired(_this: &Object, _cmd: Sel, _timer: ObjcId) {
    if let Ok(pump) = external_pump() {
        pump.handle_timer_timeout();
    }
}

#[cfg(target_os = "macos")]
fn ensure_external_pump_class() -> Result<&'static Class> {
    static PUMP_CLASS: OnceLock<Result<&'static Class>> = OnceLock::new();
    PUMP_CLASS
        .get_or_init(|| unsafe {
            if let Some(existing) = Class::get("MakepadCefMessagePumpTarget") {
                return Ok(existing);
            }

            let mut decl = ClassDecl::new("MakepadCefMessagePumpTarget", class!(NSObject))
                .ok_or_else(|| Error::new("failed to allocate MakepadCefMessagePumpTarget"))?;
            decl.add_method(
                sel!(timerFired:),
                external_pump_timer_fired as extern "C" fn(&Object, Sel, ObjcId),
            );
            Ok(decl.register())
        })
        .as_ref()
        .map(|class| *class)
        .map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
fn external_pump() -> Result<&'static ExternalPump> {
    static EXTERNAL_PUMP: OnceLock<Result<ExternalPump>> = OnceLock::new();
    let result = EXTERNAL_PUMP.get_or_init(|| unsafe {
        let pump_class = ensure_external_pump_class()?;
        let handler: ObjcId = msg_send![pump_class, new];
        if handler.is_null() {
            return Err(Error::new("MakepadCefMessagePumpTarget new returned null"));
        }
        Ok(ExternalPump {
            handler: handler as usize,
            timer: Mutex::new(0),
            is_active: AtomicBool::new(false),
            reentrancy_detected: AtomicBool::new(false),
        })
    });
    result.as_ref().map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
impl ExternalPump {
    fn handler(&self) -> ObjcId {
        self.handler as ObjcId
    }

    fn schedule(&self, delay_ms: i64) {
        schedule_pump_work(delay_ms);
    }
    fn is_timer_pending(&self) -> bool {
        *self.timer.lock().unwrap() != 0
    }

    fn kill_timer(&self) {
        let timer = {
            let mut timer_slot = self.timer.lock().unwrap();
            let timer = *timer_slot as ObjcId;
            *timer_slot = 0;
            timer
        };
        if !timer.is_null() {
            unsafe {
                let _: () = msg_send![timer, invalidate];
            }
        }
    }

    fn set_timer(&self, delay_ms: i64) {
        debug_assert!(delay_ms > 0);
        unsafe {
            let timer: ObjcId = msg_send![
                class!(NSTimer),
                timerWithTimeInterval: (delay_ms as f64 / 1000.0)
                target: self.handler()
                selector: sel!(timerFired:)
                userInfo: ptr::null_mut::<Object>()
                repeats: NO
            ];
            let run_loop: ObjcId = msg_send![class!(NSRunLoop), mainRunLoop];
            let _: () = msg_send![run_loop, addTimer: timer forMode: NSRunLoopCommonModes];
            *self.timer.lock().unwrap() = timer as usize;
        }
    }

    fn handle_schedule_work(&self, mut delay_ms: i64) {
        if delay_ms == EXTERNAL_PUMP_TIMER_PLACEHOLDER && self.is_timer_pending() {
            return;
        }

        self.kill_timer();

        if delay_ms <= 0 {
            self.do_work();
            return;
        }

        if delay_ms > EXTERNAL_PUMP_MAX_DELAY_MS {
            delay_ms = EXTERNAL_PUMP_MAX_DELAY_MS;
        }
        self.set_timer(delay_ms);
    }

    fn handle_timer_timeout(&self) {
        self.kill_timer();
        self.do_work();
    }

    fn do_work(&self) {
        let was_reentrant = self.perform_message_loop_work();
        if !is_initialized() { self.kill_timer(); return; }
        if was_reentrant {
            self.schedule(0);
        } else if !self.is_timer_pending() {
            self.schedule(EXTERNAL_PUMP_TIMER_PLACEHOLDER);
        }
    }

    fn perform_message_loop_work(&self) -> bool {
        if self.is_active.swap(true, Ordering::AcqRel) {
            self.reentrancy_detected.store(true, Ordering::Release);
            return false;
        }

        self.reentrancy_detected.store(false, Ordering::Release);
        do_message_loop_work_impl();
        self.is_active.store(false, Ordering::Release);
        self.reentrancy_detected.load(Ordering::Acquire)
    }
}

#[cfg(unix)]
impl MainArgsStorage {
    fn current_process() -> Result<Self> {
        let args_os = env::args_os().collect::<Vec<_>>();
        let mut filtered_args = Vec::with_capacity(args_os.len());
        if let Some(program) = args_os.first() {
            filtered_args.push(program.clone());
        }

        let mut skip_next = false;
        for arg in args_os.into_iter().skip(1) {
            if skip_next {
                skip_next = false;
                continue;
            }

            let arg_str = arg.to_string_lossy();
            if arg_str == "--stdin-loop" {
                continue;
            }
            if arg_str == "--message-format" {
                skip_next = true;
                continue;
            }
            if arg_str.starts_with("--message-format=") {
                continue;
            }

            filtered_args.push(arg);
        }

        for switch in chromium_switches() {
            let name = switch.split('=').next().unwrap_or(&switch);
            if !filtered_args
                .iter()
                .skip(1)
                .any(|arg| arg.to_string_lossy().starts_with(name))
            {
                filtered_args.push(switch.into());
            }
        }
        for extra in extra_chromium_switches() {
            filtered_args.push(extra.into());
        }

        let mut args = Vec::new();
        for arg in filtered_args {
            let bytes = arg.into_vec();
            args.push(
                CString::new(bytes)
                    .map_err(|_| Error::new("failed to convert process arguments for CEF"))?,
            );
        }
        let mut ptrs = args
            .iter()
            .map(|arg| arg.as_ptr() as *mut c_char)
            .collect::<Vec<_>>();
        let main_args = ffi::cef_main_args_t {
            argc: ptrs.len() as c_int,
            argv: ptrs.as_mut_ptr(),
        };
        Ok(Self {
            _args: args,
            _ptrs: ptrs,
            main_args,
        })
    }
}

#[cfg(windows)]
impl MainArgsStorage {
    fn current_process() -> Result<Self> {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
        }
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        if instance.is_null() {
            return Err(Error::new("GetModuleHandleW(NULL) returned null"));
        }
        Ok(Self {
            main_args: ffi::cef_main_args_t { instance },
        })
    }
}

/// The Chromium switches every browser process gets unless its command line
/// already carries them: the ANGLE backend (see `use_angle_backend`) and no
/// phoning home from an embedded page renderer — Chromium's push / GCM
/// registration, sync and component updates only litter the log
/// ("Registration response error message: PHONE_REGISTRATION_ERROR"). The
/// GCM client still registers with the background-networking switch on; its
/// endpoints are overridable, so they point at an unroutable local address
/// instead of Google. No notifications either: on macOS Chromium registers
/// the app (and its Alerts helper, which the synthetic bundle no longer
/// carries) with the notification centre, and every differently named build
/// is a new app there, so each one raised its own system banner.
fn makepad_mute_active() -> bool {
    env::var("MAKEPAD_MUTE").is_ok_and(|v| !v.is_empty() && v != "0")
}

fn chromium_switches() -> Vec<String> {
    chromium_switches_with_mute(makepad_mute_active())
}

fn chromium_switches_with_mute(muted: bool) -> Vec<String> {
    let mut switches = Vec::new();
    if muted {
        switches.push("--mute-audio".to_string());
    }
    if let Some(backend) = use_angle_backend() {
        switches.push(format!("--use-angle={backend}"));
    }
    // Linux: GPU paint (dmabufs) needs Chromium on a display (the headless
    // platform hands out no native pixmaps); software paint runs headless.
    #[cfg(target_os = "linux")]
    {
        let ozone = if linux_gpu_paint() { linux_ozone() } else { "headless".to_string() };
        switches.push(format!("--ozone-platform={ozone}"));
        // Headless has no scanout images: a playing <video> asked for one
        // (GpuMemoryBuffer video frames) and took the GPU process down
        // ("Could not find SharedImageBackingFactory ... Scanout", a pool node).
        if ozone == "headless" {
            switches.push("--disable-accelerated-video-decode".to_string());
            switches.push("--disable-gpu-memory-buffer-video-frames".to_string());
        }
        if ozone != "headless" && use_angle_backend().as_deref() == Some("vulkan") {
            switches.push("--enable-features=Vulkan,VulkanFromANGLE,DefaultANGLEVulkan".to_string());
        }
    }
    for switch in [
        "--disable-background-networking",
        "--disable-sync",
        "--disable-component-update",
        // MacAppCodeSignClone: synthetic bundles are never updated in place, and the clone's hard
        // link to the main executable trips check_helper_bundle's nlink check.
        "--disable-features=OptimizationHints,InterestFeedContentSuggestions,NativeNotifications,SystemNotifications,MacAppCodeSignClone",
        "--disable-notifications",
        "--gcm-checkin-url=http://127.0.0.1:9/checkin",
        "--gcm-registration-url=http://127.0.0.1:9/register",
        "--gcm-mcs-endpoint=127.0.0.1:9",
    ] {
        switches.push(switch.to_string());
    }
    switches
}

/// The cheap platform setup that must precede the embedder's windows: on
/// macOS NSApp becomes the CEF-aware subclass and the external pump timer
/// exists; Windows needs nothing — the embedder's own pump timer drives
/// `cef_do_message_loop_work`.
#[cfg(target_os = "macos")]
fn platform_prepare() -> Result<()> {
    ensure_cef_application_patch()?;
    external_pump()?;
    env::set_var("MallocNanoZone", "0");
    Ok(())
}

#[cfg(any(windows, target_os = "linux"))]
fn platform_prepare() -> Result<()> {
    Ok(())
}

/// CEF asked for `cef_do_message_loop_work` within `delay_ms`
/// (`on_schedule_message_pump_work`, and our own nudges after init and
/// browser creation).
#[cfg(target_os = "macos")]
fn schedule_pump_work(delay_ms: i64) {
    let _ = on_cef_thread(move || {
        if is_initialized() {
            if let Ok(pump) = external_pump() { pump.handle_schedule_work(delay_ms); }
        }
    });
}
#[cfg(any(windows, target_os = "linux"))]
fn schedule_pump_work(_delay_ms: i64) {}

/// Whether browsers are created with `shared_texture_enabled`: requested and
/// a Metal blit device exists. Windows paints in software (`on_paint`); the
/// D3D11 shared-texture interop is not wired up.
#[cfg(target_os = "macos")]
fn accelerated_paint_available() -> bool {
    accelerated_paint_requested() && metal_blit().is_some()
}

#[cfg(target_os = "linux")]
fn accelerated_paint_available() -> bool {
    linux_gpu_paint()
}

/// Linux browsers paint on the GPU (dmabufs copied into the sink's slots)
/// only when `MAKEPAD_CEF_LINUX_GPU=1` and Chromium has a display to run on;
/// otherwise in software (one upload per frame into the slot). Measured on
/// CEF 144 / NVIDIA 580 (a pool node): every Ozone/ANGLE combination either
/// fails to make the shared images (headless; ANGLE over GL on Wayland or
/// X11) or hands out dmabufs that stay empty (ANGLE over Vulkan on Wayland or
/// X11), so GPU paint is not the default.
#[cfg(target_os = "linux")]
fn linux_gpu_paint() -> bool {
    accelerated_paint_requested() && env_flag("MAKEPAD_CEF_LINUX_GPU").unwrap_or(false) && linux_ozone() != "headless"
}

/// The Ozone platform Chromium runs on: `MAKEPAD_CEF_OZONE`, else the
/// session's (Wayland, X11), else headless.
#[cfg(target_os = "linux")]
fn linux_ozone() -> String {
    let set = |name: &str| env::var_os(name).is_some_and(|v| !v.is_empty());
    match env::var("MAKEPAD_CEF_OZONE") {
        Ok(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ if set("WAYLAND_DISPLAY") => "wayland".into(),
        _ if set("DISPLAY") => "x11".into(),
        _ => "headless".into(),
    }
}

/// Windows browsers paint on the GPU (D3D11 shared textures copied into the sink's slots) when
/// asked to; without a sink nothing in this process shows accelerated frames.
#[cfg(windows)]
fn accelerated_paint_available() -> bool {
    accelerated_paint_requested()
}

/// The user's home: `HOME`, or `USERPROFILE` on Windows.
fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Whether detailed CEF tracing is enabled.
fn cef_debug() -> bool {
    makepad_error_log::trace_enabled("cef")
}

fn env_flag(name: &str) -> Option<bool> {
    let value = env::var(name).ok()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Whether browsers are created with `shared_texture_enabled` (GPU paint into
/// IOSurfaces). Default on; `MAKEPAD_CEF_SOFTWARE=1` forces the CPU
/// `on_paint` path (kept for A/B measurement).
pub fn accelerated_paint_requested() -> bool {
    !env_flag("MAKEPAD_CEF_SOFTWARE").unwrap_or(false)
}

/// `cef_browser_settings_t::background_color` for browsers created from now
/// on. Zero (the default) makes the windowless path composite its first
/// frames on BLACK — a page opens dark and jumps bright once the site paints,
/// and area the page has not laid out yet (mid-resize, before the reflow
/// lands) is black too. An embedder sets its theme colour here once, before
/// creating browsers, and gets a themed fill instead.
static BACKGROUND_COLOR: AtomicU32 = AtomicU32::new(0);

/// Set the opaque ARGB (0xAARRGGBB, alpha 0xFF) CEF fills unpainted page area
/// with. Takes effect for browsers created afterwards.
pub fn set_background_color(argb: u32) {
    BACKGROUND_COLOR.store(argb, Ordering::Release);
}

/// Set the embedder's native appearance before initializing Chromium. On
/// macOS, a windowless browser still inherits AppKit's appearance for its
/// initial renderer and color-scheme client hints. A later media override
/// alone cannot fix server-rendered pages that already chose a palette.
/// Must be called on the application's UI thread after platform preparation.
pub fn set_application_dark_mode(dark: bool) {
    #[cfg(target_os = "macos")]
    let _ = on_cef_thread(move || unsafe {
        static APPEARANCE: AtomicU32 = AtomicU32::new(0);
        let value = if dark { 2 } else { 1 };
        if APPEARANCE.swap(value, Ordering::Relaxed) == value {
            return;
        }
        let name = if dark { NSAppearanceNameDarkAqua } else { NSAppearanceNameAqua };
        let appearance: ObjcId = msg_send![class!(NSAppearance), appearanceNamed:name];
        let app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let () = msg_send![app,setAppearance:appearance];
    });
    #[cfg(not(target_os = "macos"))]
    let _ = dark;
}

/// The colour `set_background_color` installed (0 = CEF's own default).
pub fn background_color() -> u32 {
    BACKGROUND_COLOR.load(Ordering::Acquire)
}

/// The `--use-angle=` value handed to Chromium, or `None` for Chromium's own
/// default (ANGLE over Metal on macOS).
///
/// Measured on CEF 138 / macOS 26 (Apple silicon) with windowless rendering
/// and shared textures, WebGL aquarium at 2560x1504 for 20 s, `top` samples:
/// `metal`   browser 5.8% / gpu-process 9.1%   (accelerated, 1000+ frames)
/// `gl`      browser 6.8% / gpu-process 15.7%  (accelerated, 1000+ frames)
/// `default` (= Metal on macOS) accelerated as well.
/// The earlier note that Chromium's Metal path crashed this embedding did
/// not reproduce; `metal` is the default, `MAKEPAD_CEF_USE_ANGLE=metal|gl|
/// default` overrides.
fn use_angle_backend() -> Option<String> {
    match env::var("MAKEPAD_CEF_USE_ANGLE") {
        Ok(value) => {
            let value = value.trim().to_string();
            if value.is_empty() || value == "default" || value == "none" {
                None
            } else {
                Some(value)
            }
        }
        Err(_) => DEFAULT_USE_ANGLE.map(|value| value.to_string()),
    }
}

/// Extra Chromium switches for experiments: `MAKEPAD_CEF_SWITCHES="--a --b=c"`.
fn extra_chromium_switches() -> Vec<String> {
    env::var("MAKEPAD_CEF_SWITCHES")
        .ok()
        .map(|value| {
            value
                .split_whitespace()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

impl CefString {
    fn new(api: &CefApi, value: impl AsRef<str>) -> Result<Self> {
        let string = value.as_ref();
        let c_string = CString::new(string)
            .map_err(|_| Error::new(format!("string contains interior null bytes: {string:?}")))?;
        let mut out = ffi::cef_string_t::default();
        let ok = unsafe {
            (api.cef_string_utf8_to_utf16)(c_string.as_ptr(), c_string.as_bytes().len(), &mut out)
        };
        if ok == 0 {
            return Err(Error::new(format!(
                "CEF failed to convert string: {string}"
            )));
        }
        Ok(Self {
            value: out,
            clear: api.cef_string_utf16_clear,
        })
    }

    fn raw(&self) -> ffi::cef_string_t {
        self.value
    }
}

impl Drop for CefString {
    fn drop(&mut self) {
        unsafe {
            (self.clear)(&mut self.value);
        }
    }
}

/// CEF's UI thread is the HAL main thread on macOS. Calls enqueue owned work and never wait
/// for AppKit from the app's Cx thread. On other hosts the caller owns CEF's UI loop.
fn on_cef_thread(f: impl FnOnce() + Send + 'static) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let guard = makepad_hal::keep_main_loop_alive()
            .ok_or_else(|| Error::new("CEF requires run_app and a live HAL main loop"))?;
        if makepad_hal::dispatch_main(move || {
            let _guard = guard;
            f();
        }) {
            Ok(())
        } else {
            Err(Error::new(
                "CEF requires a running HAL main loop (start through run_app)",
            ))
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        f();
        Ok(())
    }
}

static INITIALIZATION_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// An asynchronous initialization failure, if any. Readable on the app thread.
pub fn initialization_error() -> Option<String> {
    INITIALIZATION_ERROR.lock().unwrap().clone()
}

#[cfg(target_os = "macos")]
fn check_loose_plists(start: &Path) -> Result<()> {
    for dir in start.ancestors() {
        let plist = dir.join("Info.plist");
        match std::fs::symlink_metadata(&plist) {
            Ok(_) => return Err(Error::new(format!(
                "{} makes this build folder an unsigned app bundle (older Makepad builds wrote it); delete that file",
                plist.display()
            ))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(Error::new(format!("failed to inspect {}: {err}", plist.display()))),
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn check_executable_plists(executable: &Path) -> Result<()> {
    let dir = enclosing_app_bundle(executable).unwrap_or(executable).parent()
        .ok_or_else(|| Error::new("CEF executable has no parent directory"))?;
    check_loose_plists(dir)
}

#[cfg(target_os = "macos")]
fn checked_current_exe() -> Result<PathBuf> {
    let exe = env::current_exe()
        .map_err(|err| Error::new(format!("failed to resolve current executable: {err}")))?;
    check_executable_plists(&exe)?;
    let real = exe.canonicalize()
        .map_err(|err| Error::new(format!("failed to resolve {}: {err}", exe.display())))?;
    if real != exe {
        check_executable_plists(&real)?;
    }
    Ok(real)
}

fn ensure_initialized() -> Result<()> {
    #[cfg(target_os = "macos")]
    let current_exe = checked_current_exe()?;
    let runtime = runtime()?;
    let state = runtime.state.lock().unwrap();
    if state.shutting_down {
        return Err(Error::new("CEF is shutting down"));
    }
    if state.initialized {
        return Ok(());
    }

    drop(state);
    // Windows: Chromium paces windowless frames with timers; at the default 15.6 ms timer
    // resolution a 60 fps page misses about one frame in twenty (Stage's recorder measured
    // 95% of the source's frames). 1 ms resolution for the life of the process.
    #[cfg(windows)]
    unsafe {
        makepad_windows_sys::Win32::Media::timeBeginPeriod(1);
    }
    #[cfg(target_os = "macos")]
    let main_loop = makepad_hal::keep_main_loop_alive()
        .ok_or_else(|| Error::new("CEF requires a live HAL main loop"))?;
    platform_prepare()?;

    let args = MainArgsStorage::current_process()?;
    #[cfg(not(target_os = "macos"))]
    let current_exe = env::current_exe()
        .map_err(|err| Error::new(format!("failed to resolve current executable: {err}")))?;
    #[cfg(not(target_os = "macos"))]
    let current_exe = current_exe.canonicalize().unwrap_or(current_exe);
    // A STABLE on-disk profile by default, so cookies/logins/localStorage
    // survive restarts (the per-pid temp dir made every launch incognito:
    // the Google cookie banner on each start). MAKEPAD_CEF_EPHEMERAL=1
    // restores the throwaway profile; MAKEPAD_CEF_PROFILE_DIR overrides
    // the location. A profile in use by another process is never shared:
    // that instance runs ephemeral (`profile_root_cache_path`).
    let root_cache_path = profile_root_cache_path()?;
    // macOS: Chromium's subprocesses are the helper app inside the synthetic
    // bundle. Windows: this executable is its own subprocess — `bootstrap()`
    // runs `cef_execute_process` before anything else.
    // The process itself stays where it is (no exec into the bundle): an executable outside an
    // app bundle (a dev build, the Relax loader) names the synthetic bundle as Chromium's main
    // bundle and framework directory instead.
    #[cfg(target_os = "macos")]
    let (helper_executable, log_file, main_bundle, framework_dir) = {
        let synthetic_bundle =
            ensure_synthetic_app_bundle(&runtime_paths()?, &current_exe)?;
        let root = synthetic_bundle.bundle_dir.parent()
            .ok_or_else(|| Error::new("CEF helper bundle has no parent directory"))?;
        let (files, bytes) = check_helper_bundle(root, &synthetic_bundle.bundle_dir)?;
        say!("[makepad-cef] helper bundle {}: {files} files, {bytes} bytes", root.display());
        remove_unused_synthetic_bundles(root);
        let outside = enclosing_app_bundle(&current_exe).is_none();
        (
            synthetic_bundle.helper_executable.to_string_lossy().to_string(),
            synthetic_bundle.log_file.to_string_lossy().to_string(),
            outside.then(|| synthetic_bundle.bundle_dir.to_string_lossy().to_string()),
            outside.then(|| synthetic_bundle.framework_dir.to_string_lossy().to_string()),
        )
    };
    #[cfg(target_os = "macos")]
    let main_bundle = main_bundle.map(|path| CefString::new(&runtime.api, path)).transpose()?;
    #[cfg(target_os = "macos")]
    let framework_dir = framework_dir.map(|path| CefString::new(&runtime.api, path)).transpose()?;
    #[cfg(target_os = "macos")]
    let (main_bundle_path, framework_dir_path) = (
        main_bundle.as_ref().map_or_else(ffi::cef_string_t::default, |s| s.raw()),
        framework_dir.as_ref().map_or_else(ffi::cef_string_t::default, |s| s.raw()),
    );
    #[cfg(any(windows, target_os = "linux"))]
    let (main_bundle_path, framework_dir_path) = (ffi::cef_string_t::default(), ffi::cef_string_t::default());
    #[cfg(any(windows, target_os = "linux"))]
    let (helper_executable, log_file) = (
        current_exe.to_string_lossy().to_string(),
        root_cache_path.join("cef.log").to_string_lossy().to_string(),
    );
    // The resources sit beside libcef.dll (`ensure_flat_layout`); say so.
    #[cfg(any(windows, target_os = "linux"))]
    let paths = runtime_paths()?;
    #[cfg(any(windows, target_os = "linux"))]
    let resources_dir = CefString::new(&runtime.api, paths.module_dir.to_string_lossy())?;
    #[cfg(any(windows, target_os = "linux"))]
    let locales_dir =
        CefString::new(&runtime.api, paths.module_dir.join("locales").to_string_lossy())?;
    #[cfg(any(windows, target_os = "linux"))]
    let (resources_dir_path, locales_dir_path) = (resources_dir.raw(), locales_dir.raw());
    #[cfg(target_os = "macos")]
    let (resources_dir_path, locales_dir_path) =
        (ffi::cef_string_t::default(), ffi::cef_string_t::default());

    let browser_subprocess_path = CefString::new(&runtime.api, helper_executable)?;
    let log_file = CefString::new(&runtime.api, log_file)?;
    let cache_path = CefString::new(&runtime.api, root_cache_path.to_string_lossy())?;
    let root_cache_path = CefString::new(&runtime.api, root_cache_path.to_string_lossy())?;

    let mut settings = ffi::cef_settings_t {
        size: std::mem::size_of::<ffi::cef_settings_t>(),
        no_sandbox: 1,
        browser_subprocess_path: browser_subprocess_path.raw(),
        framework_dir_path,
        main_bundle_path,
        multi_threaded_message_loop: 0,
        external_message_pump: 1,
        windowless_rendering_enabled: 1,
        command_line_args_disabled: 0,
        // cache_path == root_cache_path: a real persistent profile (an
        // empty cache_path would be incognito regardless of the root).
        cache_path: cache_path.raw(),
        root_cache_path: root_cache_path.raw(),
        persist_session_cookies: 1,
        user_agent: ffi::cef_string_t::default(),
        user_agent_product: ffi::cef_string_t::default(),
        locale: ffi::cef_string_t::default(),
        log_file: log_file.raw(),
        log_severity: ffi::LOGSEVERITY_INFO,
        log_items: ffi::LOG_ITEMS_DEFAULT,
        javascript_flags: ffi::cef_string_t::default(),
        resources_dir_path,
        locales_dir_path,
        ..Default::default()
    };

    let app = AppHandler::allocate();

    // CefInitialize reconfigures Chromium's allocator (PartitionAlloc's partitions after the
    // feature list), which also must not race other threads' allocations (makepad-alloc-epoch)
    makepad_alloc_epoch::before_allocator_swap();
    // The browser-process half of CEF bootstrap belongs to the same main thread as init.
    #[cfg(target_os = "macos")]
    {
        // libcef's CToCpp wrapper owns the reference it is handed and releases it when the call
        // ends: pass one of its own, or the first call frees the app that `cef_initialize` takes.
        unsafe { add_ref_and_return(app); }
        let code = unsafe { (runtime.api.cef_execute_process)(&args.main_args, &mut (*app).cef_app, ptr::null_mut()) };
        if code >= 0 {
            makepad_alloc_epoch::after_allocator_swap();
            unsafe { release_ref_counted(&mut (*app).cef_app.base as *mut _); }
            return Err(Error::new(format!("CEF browser process unexpectedly exited with {code}")));
        }
    }
    let initialized = unsafe {
        (runtime.api.cef_initialize)(
            &args.main_args,
            &mut settings,
            &mut (*app).cef_app,
            ptr::null_mut(),
        )
    };
    makepad_alloc_epoch::after_allocator_swap();
    if initialized == 0 {
        let exit_code = unsafe { (runtime.api.cef_get_exit_code)() };
        unsafe {
            release_ref_counted(&mut (*app).cef_app.base as *mut _);
        }
        return Err(Error::new(format!(
            "cef_initialize returned false with exit code {exit_code}"
        )));
    }

    {
        let mut state = runtime.state.lock().unwrap();
        state.app = app as usize;
        state.initialized = true;
        #[cfg(target_os = "macos")]
        { state.main_loop = Some(main_loop); }
    }
    schedule_pump_work(0);
    Ok(())
}

fn temp_root_cache_path() -> Result<PathBuf> {
    let exe = env::current_exe()
        .map_err(|err| Error::new(format!("failed to resolve current executable: {err}")))?;
    let stem = exe
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("makepad-cef");
    let path = env::temp_dir()
        .join("makepad-cef")
        .join(stem)
        .join(format!("pid-{}", std::process::id()));
    std::fs::create_dir_all(&path)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", path.display())))?;
    Ok(path)
}

/// The browser profile directory: stable across launches so cookies and
/// logins persist. `MAKEPAD_CEF_PROFILE_DIR` overrides; `MAKEPAD_CEF_
/// EPHEMERAL=1` (or no resolvable home) falls back to the per-pid temp
/// profile. One process per profile: `claim_profile` takes it atomically
/// for this process (a second instance of the same app runs ephemeral), and
/// a profile Chromium's own SingletonLock names a live pid for (a process
/// without that claim) is left alone too. Two processes on one profile
/// meet in Chromium's process singleton: measured on CEF 154, the earlier
/// one dies on a check in its IO thread and the later one hangs inside
/// `cef_initialize`; a relaunch the earlier one does take opens a native
/// Chrome window by default (`browser_process_on_already_running_app_relaunch`).
fn profile_root_cache_path() -> Result<PathBuf> {
    if env::var("MAKEPAD_CEF_EPHEMERAL").is_ok() {
        return temp_root_cache_path();
    }
    if let Ok(dir) = env::var("MAKEPAD_CEF_PROFILE_DIR") {
        let path = PathBuf::from(dir);
        std::fs::create_dir_all(&path)
            .map_err(|err| Error::new(format!("failed to create {}: {err}", path.display())))?;
        if !claim_profile(&path) {
            return temp_root_cache_path();
        }
        return Ok(path);
    }
    // A hidden instance (tests, batch renders, agents) never takes the
    // stable profile: holding it would push the person's own instance of
    // the same app onto a throwaway profile, logged out of every site.
    if env::var_os("MAKEPAD_HIDE_WINDOWS").is_some() {
        return temp_root_cache_path();
    }
    let Some(home) = home_dir() else {
        return temp_root_cache_path();
    };
    let exe = env::current_exe()
        .map_err(|err| Error::new(format!("failed to resolve current executable: {err}")))?;
    let stem = exe
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("makepad-cef")
        .to_string();
    let path = home.join(".makepad-cef").join(&stem);
    std::fs::create_dir_all(&path)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", path.display())))?;
    // Claim the profile before looking at Chromium's own lock: Chromium
    // takes that only inside `cef_initialize`, so two instances starting
    // together both found it free and both used the profile (see above).
    // This lock is atomic and held until the process ends (the OS drops it
    // on any exit, so it is never stale).
    if !claim_profile(&path) {
        return temp_root_cache_path();
    }
    // Live-lock check: Chromium's SingletonLock is a symlink "host-pid"
    // (unix; Windows: `lockfile`, below).
    #[cfg(unix)]
    let lock = path.join("SingletonLock");
    #[cfg(unix)]
    if let Ok(target) = std::fs::read_link(&lock) {
        let alive = target
            .to_string_lossy()
            .rsplit('-')
            .next()
            .and_then(|pid| pid.parse::<i32>().ok())
            .map(|pid| unsafe { libc_kill_probe(pid) })
            .unwrap_or(false);
        if alive {
            return temp_root_cache_path();
        }
        // Stale lock from a dead process: clear it.
        let _ = std::fs::remove_file(&lock);
    }
    // Windows: Chromium's ProcessSingleton keeps `lockfile` open (delete-on-
    // close, no delete sharing) for the profile's lifetime, so it exists
    // only while a live sibling owns the profile — and cannot be removed
    // while it does. A stale one removes fine.
    #[cfg(windows)]
    {
        let lock = path.join("lockfile");
        if lock.exists() && std::fs::remove_file(&lock).is_err() {
            return temp_root_cache_path();
        }
    }
    Ok(path)
}

/// Take this process's exclusive hold on the profile at `path`, kept for
/// the rest of the process. False when another live process holds it (or
/// the lock file cannot be opened): the caller runs on a throwaway profile.
fn claim_profile(path: &Path) -> bool {
    static HELD: Mutex<Vec<std::fs::File>> = Mutex::new(Vec::new());
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.join("MakepadProfileLock"))
    else {
        return false;
    };
    if file.try_lock().is_err() {
        return false;
    }
    HELD.lock().unwrap().push(file);
    true
}

/// True when `pid` is alive (signal 0 probe).
#[cfg(unix)]
unsafe fn libc_kill_probe(pid: i32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    kill(pid, 0) == 0
}

#[cfg(target_os = "macos")]
fn ensure_symlink(source: &PathBuf, destination: &PathBuf) -> Result<()> {
    if source == destination {
        return Ok(());
    }
    if let (Ok(source_real), Ok(destination_real)) =
        (source.canonicalize(), destination.canonicalize())
    {
        if source_real == destination_real {
            return Ok(());
        }
    }

    if let Ok(existing) = std::fs::read_link(destination) {
        if existing == *source {
            return Ok(());
        }
    }

    match std::fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
                std::fs::remove_dir_all(destination).map_err(|err| {
                    Error::new(format!(
                        "failed to remove stale directory {}: {err}",
                        destination.display()
                    ))
                })?;
            } else {
                std::fs::remove_file(destination).map_err(|err| {
                    Error::new(format!(
                        "failed to remove stale path {}: {err}",
                        destination.display()
                    ))
                })?;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Error::new(format!(
                "failed to inspect {}: {err}",
                destination.display()
            )));
        }
    }

    symlink(source, destination).map_err(|err| {
        Error::new(format!(
            "failed to create symlink {} -> {}: {err}",
            destination.display(),
            source.display()
        ))
    })
}

#[cfg(target_os = "macos")]
fn write_if_changed(path: &PathBuf, content: &str) -> Result<()> {
    match std::fs::read_to_string(path) {
        Ok(existing) if existing == content => return Ok(()),
        Ok(_) | Err(_) => {}
    }
    std::fs::write(path, content)
        .map_err(|err| Error::new(format!("failed to write {}: {err}", path.display())))
}

#[cfg(target_os = "macos")]
fn copy_executable(source: &Path, destination: &Path) -> Result<()> {
    if source == destination {
        return Ok(());
    }
    if let (Ok(source_real), Ok(destination_real)) =
        (source.canonicalize(), destination.canonicalize())
    {
        if source_real == destination_real {
            return Ok(());
        }
    }
    // Warm start: the bundle already holds this exact build.
    if let (Ok(src), Ok(dst)) = (std::fs::metadata(source), std::fs::metadata(destination)) {
        if dst.is_file()
            && src.len() == dst.len()
            && src.modified().ok().is_some()
            && src.modified().ok() == dst.modified().ok()
        {
            return Ok(());
        }
    }

    match std::fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
                std::fs::remove_dir_all(destination).map_err(|err| {
                    Error::new(format!(
                        "failed to remove stale directory {}: {err}",
                        destination.display()
                    ))
                })?;
            } else {
                std::fs::remove_file(destination).map_err(|err| {
                    Error::new(format!(
                        "failed to remove stale executable {}: {err}",
                        destination.display()
                    ))
                })?;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Error::new(format!(
                "failed to inspect {}: {err}",
                destination.display()
            )));
        }
    }

    // A separate inode keeps macOS's code checks inside the helper bundle.
    std::fs::copy(source, destination).map_err(|err| {
        Error::new(format!(
            "failed to copy {} to {}: {err}",
            source.display(),
            destination.display()
        ))
    })?;

    let metadata = std::fs::metadata(source)
        .map_err(|err| Error::new(format!("failed to stat {}: {err}", source.display())))?;
    std::fs::set_permissions(destination, metadata.permissions()).map_err(|err| {
        Error::new(format!(
            "failed to set permissions on {}: {err}",
            destination.display()
        ))
    })?;
    let modified = metadata.modified().map_err(|err| {
        Error::new(format!("failed to read modification time of {}: {err}", source.display()))
    })?;
    std::fs::File::open(destination)
        .and_then(|file| file.set_modified(modified))
        .map_err(|err| Error::new(format!("failed to set modification time of {}: {err}", destination.display())))
}

#[cfg(target_os = "macos")]
fn bundle_id_component(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn main_bundle_info_plist(executable_name: &str, bundle_name: &str, bundle_id: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>{executable_name}</string>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>{bundle_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleSignature</key>
    <string>????</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSEnvironment</key>
    <dict>
        <key>MallocNanoZone</key>
        <string>0</string>
    </dict>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
"#
    )
}

#[cfg(target_os = "macos")]
fn helper_bundle_info_plist(executable_name: &str, bundle_name: &str, bundle_id: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>{executable_name}</string>
    <key>CFBundleExecutable</key>
    <string>{executable_name}</string>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>{bundle_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleSignature</key>
    <string>????</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSEnvironment</key>
    <dict>
        <key>MallocNanoZone</key>
        <string>0</string>
    </dict>
    <key>LSFileQuarantineEnabled</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>LSUIElement</key>
    <string>1</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
"#
    )
}

#[cfg(target_os = "macos")]
fn ensure_framework_bundle_layout(
    source_framework_dir: &PathBuf,
    framework_dir: &PathBuf,
) -> Result<()> {
    // Already inside a complete app bundle: do not make Versions/A link back
    // to its own framework when reusing the bundle's runtime paths.
    if source_framework_dir.canonicalize().ok().is_some_and(|source| {
        framework_dir.canonicalize().ok().as_ref() == Some(&source)
    }) {
        return Ok(());
    }
    match std::fs::symlink_metadata(framework_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            std::fs::remove_file(framework_dir).map_err(|err| {
                Error::new(format!(
                    "failed to remove stale framework symlink {}: {err}",
                    framework_dir.display()
                ))
            })?;
        }
        Ok(metadata) if !metadata.file_type().is_dir() => {
            std::fs::remove_file(framework_dir).map_err(|err| {
                Error::new(format!(
                    "failed to remove stale framework path {}: {err}",
                    framework_dir.display()
                ))
            })?;
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Error::new(format!(
                "failed to inspect {}: {err}",
                framework_dir.display()
            )));
        }
    }

    std::fs::create_dir_all(framework_dir).map_err(|err| {
        Error::new(format!(
            "failed to create {}: {err}",
            framework_dir.display()
        ))
    })?;
    let versions_dir = framework_dir.join("Versions");
    std::fs::create_dir_all(&versions_dir).map_err(|err| {
        Error::new(format!(
            "failed to create {}: {err}",
            versions_dir.display()
        ))
    })?;

    ensure_symlink(source_framework_dir, &versions_dir.join("A"))?;
    ensure_symlink(&PathBuf::from("A"), &versions_dir.join("Current"))?;
    ensure_symlink(
        &PathBuf::from("Versions/Current/Chromium Embedded Framework"),
        &framework_dir.join("Chromium Embedded Framework"),
    )?;
    ensure_symlink(
        &PathBuf::from("Versions/Current/Libraries"),
        &framework_dir.join("Libraries"),
    )?;
    ensure_symlink(
        &PathBuf::from("Versions/Current/Resources"),
        &framework_dir.join("Resources"),
    )?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn ensure_synthetic_app_bundle(
    runtime_paths: &RuntimePaths,
    main_executable: &PathBuf,
) -> Result<SyntheticAppBundle> {
    ensure_synthetic_app_bundle_in(&synthetic_bundle_base(), &runtime_paths.framework_dir, main_executable)
}

#[cfg(target_os = "macos")]
fn check_helper_bundle(root: &Path, bundle: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    check_loose_plists(root)?;
    let physical_root = root.canonicalize()
        .map_err(|err| Error::new(format!("failed to resolve {}: {err}", root.display())))?;
    if physical_root != root {
        check_loose_plists(&physical_root)?;
    }

    let mut files = 0;
    let mut bytes = 0;
    let mut pending = vec![bundle.to_path_buf()];
    while let Some(path) = pending.pop() {
        let inspect_error = |err| Error::new(format!("failed to inspect {}: {err}", path.display()));
        let metadata = std::fs::symlink_metadata(&path).map_err(inspect_error)?;
        if metadata.is_dir() {
            for entry in std::fs::read_dir(&path).map_err(inspect_error)? {
                pending.push(entry.map_err(inspect_error)?.path());
            }
        } else if path == bundle {
            return Err(Error::new(format!("{} is not a bundle directory", path.display())));
        } else if metadata.is_file() {
            let names = metadata.nlink();
            if names != 1 {
                return Err(Error::new(format!(
                    "{} has {names} names; each CEF helper must be its own file (another name can put a build folder in reach of macOS's code checks); delete {} and start again",
                    path.display(), root.display()
                )));
            }
            files += 1;
            bytes += metadata.len();
        }
    }
    Ok((files, bytes))
}

#[cfg(target_os = "macos")]
fn ensure_synthetic_app_bundle_in(
    base: &Path,
    source_framework: &PathBuf,
    main_executable: &Path,
) -> Result<SyntheticAppBundle> {
    let app_name = main_executable
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("makepad-browser");
    let bundle_id = format!("dev.makepad.{}", bundle_id_component(app_name));

    // One bundle per distinct build of the executable, held in use by this
    // process (see `synthetic_bundle_root`, `hold_synthetic_bundle`). The
    // bundle's executable keeps the app's own name, so everything keyed by
    // that name (the CEF profile, the bundle id) stays as it was.
    let root_dir = synthetic_bundle_root(base, main_executable, app_name);
    if let Some(app) = enclosing_app_bundle(main_executable)
        .filter(|app| app.parent() == Some(root_dir.as_path()))
    {
        // Inspect an existing in-bundle launch before any layout repairs can change its files.
        check_helper_bundle(&root_dir, app)?;
    }
    std::fs::create_dir_all(&root_dir)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", root_dir.display())))?;
    hold_synthetic_bundle(&root_dir)?;
    let bundle_dir = root_dir.join(format!("{app_name}.app"));
    let contents_dir = bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let resources_dir = contents_dir.join("Resources");
    let frameworks_dir = contents_dir.join("Frameworks");

    std::fs::create_dir_all(&macos_dir)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", macos_dir.display())))?;
    std::fs::create_dir_all(&resources_dir).map_err(|err| {
        Error::new(format!(
            "failed to create {}: {err}",
            resources_dir.display()
        ))
    })?;
    std::fs::create_dir_all(&frameworks_dir).map_err(|err| {
        Error::new(format!(
            "failed to create {}: {err}",
            frameworks_dir.display()
        ))
    })?;

    let framework_dir = frameworks_dir.join("Chromium Embedded Framework.framework");
    let main_bundle_executable = macos_dir.join(app_name);
    let main_info_plist = contents_dir.join("Info.plist");
    let main_pkginfo = contents_dir.join("PkgInfo");
    let log_file = root_dir.join("cef.log");

    copy_executable(main_executable, &main_bundle_executable)?;
    ensure_framework_bundle_layout(source_framework, &framework_dir)?;

    write_if_changed(
        &main_info_plist,
        &main_bundle_info_plist(app_name, app_name, &bundle_id),
    )?;
    write_if_changed(&main_pkginfo, PKGINFO_CONTENTS)?;

    let mut helper_executable = None;
    for (name_suffix, bundle_id_suffix) in HELPER_APP_SUFFIXES {
        let helper_name = format!("{app_name} Helper{name_suffix}");
        let helper_bundle_id = format!("{bundle_id}.helper{bundle_id_suffix}");
        let helper_bundle_dir = frameworks_dir.join(format!("{helper_name}.app"));
        let helper_contents_dir = helper_bundle_dir.join("Contents");
        let helper_macos_dir = helper_contents_dir.join("MacOS");
        let helper_resources_dir = helper_contents_dir.join("Resources");
        let helper_info_plist = helper_contents_dir.join("Info.plist");
        let helper_pkginfo = helper_contents_dir.join("PkgInfo");
        let helper_binary = helper_macos_dir.join(&helper_name);

        std::fs::create_dir_all(&helper_macos_dir).map_err(|err| {
            Error::new(format!(
                "failed to create {}: {err}",
                helper_macos_dir.display()
            ))
        })?;
        std::fs::create_dir_all(&helper_resources_dir).map_err(|err| {
            Error::new(format!(
                "failed to create {}: {err}",
                helper_resources_dir.display()
            ))
        })?;

        // current_exe is the standalone app, or the Relax loader hosting it.
        // Both dispatch --type= before any application/loader initialization.
        copy_executable(main_executable, &helper_binary)?;
        write_if_changed(
            &helper_info_plist,
            &helper_bundle_info_plist(&helper_name, &helper_name, &helper_bundle_id),
        )?;
        write_if_changed(&helper_pkginfo, PKGINFO_CONTENTS)?;

        if helper_executable.is_none() {
            helper_executable = Some(helper_binary);
        }
    }
    let helper_executable =
        helper_executable.ok_or_else(|| Error::new("failed to create CEF helper bundle"))?;

    Ok(SyntheticAppBundle {
        bundle_dir,
        framework_dir,
        helper_executable,
        log_file,
    })
}

/// Where the synthetic bundles live, one directory each.
#[cfg(target_os = "macos")]
fn synthetic_bundle_base() -> PathBuf {
    env::temp_dir().join("makepad-cef").join("bundle")
}

/// The file every process running from (or about to run from) a synthetic
/// bundle holds a shared lock on; a bundle nobody holds is not in use.
#[cfg(target_os = "macos")]
const SYNTHETIC_BUNDLE_LOCK: &str = "bundle.lock";

#[cfg(target_os = "macos")]
const SYNTHETIC_BUNDLE_LAYOUT: u32 = 2;

/// The directory of `main_executable`'s synthetic bundle. Already running
/// from one, it is that one's. Otherwise it is named for this exact build:
/// the executable's canonical path, size and modification time. Two builds
/// (a copy elsewhere, a rebuild) launched together each get their own, so
/// neither replaces the other's executable while it starts or runs.
#[cfg(target_os = "macos")]
fn synthetic_bundle_root(base: &Path, main_executable: &Path, app_name: &str) -> PathBuf {
    let inside = enclosing_app_bundle(main_executable)
        .and_then(Path::parent)
        .filter(|root| {
            root.parent().and_then(|parent| parent.canonicalize().ok())
                .is_some_and(|parent| base.canonicalize().ok().as_ref() == Some(&parent))
        });
    if let Some(root) = inside {
        // The launch check guards in-bundle starts because this path skips the layout version.
        return root.to_path_buf();
    }
    let canonical = main_executable.canonicalize().unwrap_or_else(|_| main_executable.to_path_buf());
    let metadata = std::fs::metadata(&canonical).ok();
    let modified_ns = metadata
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos());
    let len = metadata.as_ref().map_or(0, |metadata| metadata.len());
    base.join(format!(
        "{app_name}-{:016x}",
        build_key(&canonical.to_string_lossy(), len, modified_ns)
    ))
}

/// FNV-1a over a build's identity: stable across processes and compilers,
/// unlike std's hasher.
#[cfg(target_os = "macos")]
fn build_key(path: &str, len: u64, modified_ns: u128) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let bytes = path
        .bytes()
        .chain(len.to_le_bytes())
        .chain(modified_ns.to_le_bytes())
        .chain(SYNTHETIC_BUNDLE_LAYOUT.to_le_bytes());
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Held shared locks on the synthetic bundles this process runs from.
#[cfg(target_os = "macos")]
static HELD_BUNDLES: Mutex<Vec<(PathBuf, std::fs::File)>> = Mutex::new(Vec::new());

/// Mark the bundle at `root` in use for the rest of this process. A cleanup
/// that removed the bundle between opening its lock and taking it leaves
/// the lock file unlinked: then the bundle is made again.
#[cfg(target_os = "macos")]
fn hold_synthetic_bundle(root: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut held = HELD_BUNDLES.lock().unwrap();
    if held.iter().any(|(path, _)| path == root) {
        return Ok(());
    }
    let lock_path = root.join(SYNTHETIC_BUNDLE_LOCK);
    loop {
        std::fs::create_dir_all(root)
            .map_err(|err| Error::new(format!("failed to create {}: {err}", root.display())))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| Error::new(format!("failed to open {}: {err}", lock_path.display())))?;
        file.lock_shared()
            .map_err(|err| Error::new(format!("failed to lock {}: {err}", lock_path.display())))?;
        let same = match (file.metadata(), std::fs::metadata(&lock_path)) {
            (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
            _ => false,
        };
        if same {
            held.push((root.to_path_buf(), file));
            return Ok(());
        }
    }
}

/// Whether `name` is a directory name `synthetic_bundle_root` makes: an
/// app name, a dash and sixteen hex digits.
#[cfg(target_os = "macos")]
fn is_keyed_bundle_name(name: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(app, key)| {
        !app.is_empty() && key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Remove the keyed synthetic bundles no process holds (older builds, and
/// builds whose processes all ended), except `keep`. A bundle is removed
/// only while this process holds its lock exclusively, so a process
/// starting from it waits and then makes it again. Bundles of the older
/// unkeyed layout carry no lock and are never touched.
#[cfg(target_os = "macos")]
fn remove_unused_synthetic_bundles(keep: &Path) {
    let Ok(entries) = std::fs::read_dir(synthetic_bundle_base()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || !entry.file_name().to_str().is_some_and(is_keyed_bundle_name) {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(lock) = std::fs::OpenOptions::new().read(true).write(true).open(path.join(SYNTHETIC_BUNDLE_LOCK)) else {
            continue;
        };
        if lock.try_lock().is_ok() {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => makepad_error_log::trace!("cef", "removed unused synthetic bundle {}", path.display()),
                Err(err) => makepad_error_log::trace!("cef", "could not remove {}: {err}", path.display()),
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn enclosing_app_bundle(executable: &Path) -> Option<&Path> {
    let macos_dir = executable.parent()?;
    let contents_dir = macos_dir.parent()?;
    let bundle_dir = contents_dir.parent()?;
    (macos_dir.ends_with("Contents/MacOS") && bundle_dir.extension().is_some_and(|ext| ext == "app"))
        .then_some(bundle_dir)
}


pub fn initialize() -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    return ensure_initialized();
    #[cfg(target_os = "macos")]
    on_cef_thread(|| {
        if let Err(error) = ensure_initialized() {
            *INITIALIZATION_ERROR.lock().unwrap() = Some(error.to_string());
            say!("[makepad-cef] initialize: {error}");
        }
    })
}

/// Queues platform preparation on the HAL main thread on macOS: the existing NSApp becomes
/// the CEF-aware subclass without replacing its delegate, and the external pump is installed. The heavy `cef_initialize` (subprocess
/// spawn, GPU bring-up) is left to `initialize()` / the first `Browser::new`,
/// so a window can be on screen first.
pub fn prepare() -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    return platform_prepare();
    #[cfg(target_os = "macos")]
    {
        checked_current_exe()?;
        // Loading the framework swaps the process allocator (a library constructor, see
        // makepad-alloc-epoch): a free on another thread inside that window crashes the process.
        // Under the HAL the app thread runs next to the HAL's main thread, so the load happens
        // here, at the start of the app thread before any other thread allocates, never later
        // on the main thread beside a running app.
        runtime()?;
        on_cef_thread(|| {
            if let Err(error) = platform_prepare() {
                *INITIALIZATION_ERROR.lock().unwrap() = Some(error.to_string());
                say!("[makepad-cef] prepare: {error}");
            }
        })
    }
}

/// True once `cef_initialize` has run.
pub fn is_initialized() -> bool {
    RUNTIME.get().and_then(|runtime| runtime.as_ref().ok())
        .is_some_and(|runtime| runtime.state.lock().unwrap().initialized)
}

impl SharedBrowserState {
    fn new(width: usize, height: usize, scale_factor: f32) -> Self {
        let scale_factor = scale_factor.max(0.1);
        Self {
            view: Mutex::new(ViewState {
                width: ((width.max(1) as f32 / scale_factor).round() as usize).max(1),
                height: ((height.max(1) as f32 / scale_factor).round() as usize).max(1),
                scale_factor,
            }),
            frame: Mutex::new(None),
            editable_focus: AtomicBool::new(false),
            ..Default::default()
        }
    }

    fn view(&self) -> ViewState {
        *self.view.lock().unwrap()
    }

    /// `width`/`height` are the PIXEL size of the surface; CEF's view rect is
    /// in device-independent points and it multiplies by
    /// `device_scale_factor` itself, so the stored view is the logical size.
    /// (Reporting pixels here made CEF paint at scale² — 5120x3008 for a
    /// 2560-pixel-wide view on a 2x display.)
    fn update_view(&self, width: usize, height: usize, scale_factor: f32) {
        let scale_factor = scale_factor.max(0.1);
        *self.view.lock().unwrap() = ViewState {
            width: ((width.max(1) as f32 / scale_factor).round() as usize).max(1),
            height: ((height.max(1) as f32 / scale_factor).round() as usize).max(1),
            scale_factor,
        };
    }

    fn set_frame(&self, frame: CapturedFrame) {
        *self.frame.lock().unwrap() = Some(frame);
    }

    fn try_take_frame(&self) -> Option<CapturedFrame> {
        let frame = self.frame.try_lock().ok()?.take()?;
        // A queued paint from the previous document cannot be relabeled as
        // content from a navigation that committed before the UI drained it.
        (frame.timestamp.navigation_epoch == self.navigation_epoch.load(Ordering::Acquire))
            .then_some(frame)
    }

    fn capture_timestamp(&self, navigation_epoch: u64) -> CaptureTimestamp {
        let callback_elapsed_ns = self.capture_clock.0.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let callback_unix_ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(time) => time.as_millis().min(i64::MAX as u128) as i64,
            Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
        };
        CaptureTimestamp { callback_unix_ms, callback_elapsed_ns, navigation_epoch }
    }

    fn editable_focus(&self) -> bool {
        self.editable_focus.load(Ordering::Acquire)
    }

    fn set_editable_focus(&self, editable_focus: bool) {
        self.editable_focus.store(editable_focus, Ordering::Release);
    }

    fn update_nav(&self, f: impl FnOnce(&mut NavState)) {
        {
            let mut nav = self.nav.lock().unwrap();
            f(&mut nav);
        }
        self.nav_gen.fetch_add(1, Ordering::AcqRel);
    }

    fn nav(&self) -> NavState {
        self.nav.lock().unwrap().clone()
    }
}

unsafe fn release_ref_counted(base: *mut ffi::cef_base_ref_counted_t) {
    if let Some(release) = (*base).release {
        release(base);
    }
}

/// Structs CEF passes INTO a callback arrive with one reference that belongs
/// to the callee (libcef_dll's `CppToC::Wrap` adds it "to be released once
/// the structure arrives on the other side"); every handler releases what it
/// receives. Structs we pass INTO CEF transfer our reference the same way.
unsafe fn release_param<T>(param: *mut T) {
    if !param.is_null() {
        release_ref_counted(param as *mut ffi::cef_base_ref_counted_t);
    }
}

unsafe extern "system" fn client_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let client = self_ as *mut ClientHandler;
    (*client).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn client_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let client = self_ as *mut ClientHandler;
    if (*client).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        if !(*client).render_handler.is_null() {
            release_ref_counted(&mut (*(*client).render_handler).cef_render_handler.base as *mut _);
        }
        if !(*client).display_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).display_handler).cef_display_handler.base as *mut _,
            );
        }
        if !(*client).load_handler.is_null() {
            release_ref_counted(&mut (*(*client).load_handler).cef_load_handler.base as *mut _);
        }
        if !(*client).life_span_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).life_span_handler).cef_life_span_handler.base as *mut _,
            );
        }
        if !(*client).audio_handler.is_null() {
            release_ref_counted(&mut (*(*client).audio_handler).cef_audio_handler.base as *mut _);
        }
        release_param((*client).request_handler);
        drop(Box::from_raw(client));
        1
    } else {
        0
    }
}

unsafe extern "system" fn client_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let client = self_ as *mut ClientHandler;
    ((*client).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn client_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let client = self_ as *mut ClientHandler;
    ((*client).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn render_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let render = self_ as *mut RenderHandler;
    (*render).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn render_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let render = self_ as *mut RenderHandler;
    if (*render).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(render));
        1
    } else {
        0
    }
}

unsafe extern "system" fn render_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let render = self_ as *mut RenderHandler;
    ((*render).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn render_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let render = self_ as *mut RenderHandler;
    ((*render).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn browser_process_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let handler = self_ as *mut BrowserProcessHandler;
    (*handler).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn browser_process_release(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut BrowserProcessHandler;
    if (*handler).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(handler));
        1
    } else {
        0
    }
}

unsafe extern "system" fn browser_process_has_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut BrowserProcessHandler;
    ((*handler).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn browser_process_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut BrowserProcessHandler;
    ((*handler).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

/// Another process started CEF on this process's profile (the same
/// `root_cache_path`): Chromium's process singleton forwarded its launch here
/// and that process exits. Unhandled, Chromium's default is to open a new
/// Chrome-styled NATIVE browser window in this process — a full Chromium
/// window beside an embedder whose browsers are all windowless. Every
/// browser here is the embedder's own, so the relaunch is handled by doing
/// nothing; `profile_root_cache_path` keeps a second instance off a profile
/// that is in use, so this is only the last line.
unsafe extern "system" fn browser_process_on_already_running_app_relaunch(
    _self: *mut ffi::cef_browser_process_handler_t,
    _command_line: *mut ffi::cef_command_line_t,
    _current_directory: *const ffi::cef_string_t,
) -> c_int {
    say!("CEF: another process tried to start on this profile; no browser window opened for it");
    1
}

unsafe extern "system" fn browser_process_on_schedule_message_pump_work(
    _self: *mut ffi::cef_browser_process_handler_t,
    delay_ms: i64,
) {
    schedule_pump_work(delay_ms);
}

unsafe extern "system" fn app_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let app = self_ as *mut AppHandler;
    (*app).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn app_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let app = self_ as *mut AppHandler;
    if (*app).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        if !(*app).browser_process_handler.is_null() {
            release_ref_counted(
                &mut (*(*app).browser_process_handler)
                    .cef_browser_process_handler
                    .base as *mut _,
            );
        }
        drop(Box::from_raw(app));
        1
    } else {
        0
    }
}

unsafe extern "system" fn app_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let app = self_ as *mut AppHandler;
    ((*app).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn app_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let app = self_ as *mut AppHandler;
    ((*app).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn app_get_browser_process_handler(
    self_: *mut ffi::cef_app_t,
) -> *mut ffi::cef_browser_process_handler_t {
    let app = self_ as *mut AppHandler;
    let handler = (*app).browser_process_handler;
    if handler.is_null() {
        return ptr::null_mut();
    }
    let base = &mut (*handler).cef_browser_process_handler.base as *mut ffi::cef_base_ref_counted_t;
    if let Some(add_ref) = (*base).add_ref {
        add_ref(base);
    }
    &mut (*handler).cef_browser_process_handler
}

unsafe extern "system" fn app_on_before_command_line_processing(
    _self: *mut ffi::cef_app_t,
    process_type: *const ffi::cef_string_t,
    command_line: *mut ffi::cef_command_line_t,
) {
    if command_line.is_null() {
        return;
    }
    let Ok(runtime) = runtime() else {
        return;
    };
    #[cfg(target_os = "linux")]
    let _ = (runtime, process_type);
    #[cfg(target_os = "macos")]
    {
        let _ = process_type;
        let Ok(switch_name) = CefString::new(&runtime.api, MOCK_KEYCHAIN_SWITCH) else {
            return;
        };
        let switch_name_raw = switch_name.raw();
        if let Some(append_switch) = (*command_line).append_switch {
            append_switch(command_line, &switch_name_raw);
        }
    }
    // Windows CEF parses `GetCommandLineW` itself, so the switches unix
    // hands over in argv are appended here — browser process only (an empty
    // process type); Chromium forwards what its subprocesses need.
    #[cfg(windows)]
    {
        if !process_type.is_null() && (*process_type).length > 0 {
            return;
        }
        for switch in chromium_switches() {
            append_chromium_switch(&runtime.api, command_line, &switch, false);
        }
        for switch in extra_chromium_switches() {
            append_chromium_switch(&runtime.api, command_line, &switch, true);
        }
    }
}

/// `--name=value` → `("name", Some("value"))`, `--name` → `("name", None)`;
/// the first `=` splits, so a value may hold its own.
#[cfg_attr(not(windows), allow(dead_code))]
fn split_switch(switch: &str) -> (&str, Option<&str>) {
    let body = switch.trim_start_matches('-');
    match body.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (body, None),
    }
}

/// `--name` / `--name=value` onto a CEF command line; `replace` overrides a
/// switch already present (the defaults never do — the command line wins).
#[cfg(windows)]
unsafe fn append_chromium_switch(
    api: &CefApi,
    command_line: *mut ffi::cef_command_line_t,
    switch: &str,
    replace: bool,
) {
    let (name, value) = split_switch(switch);
    let Ok(name) = CefString::new(api, name) else {
        return;
    };
    let name_raw = name.raw();
    if !replace {
        if let Some(has_switch) = (*command_line).has_switch {
            if has_switch(command_line, &name_raw) != 0 {
                return;
            }
        }
    }
    match value {
        Some(value) => {
            let Ok(value) = CefString::new(api, value) else {
                return;
            };
            let value_raw = value.raw();
            if let Some(append_switch_with_value) = (*command_line).append_switch_with_value {
                append_switch_with_value(command_line, &name_raw, &value_raw);
            }
        }
        None => {
            if let Some(append_switch) = (*command_line).append_switch {
                append_switch(command_line, &name_raw);
            }
        }
    }
}

unsafe extern "system" fn client_null_handler(_self: *mut ffi::cef_client_t) -> *mut c_void {
    ptr::null_mut()
}

unsafe extern "system" fn client_get_render_handler(
    self_: *mut ffi::cef_client_t,
) -> *mut ffi::cef_render_handler_t {
    let client = self_ as *mut ClientHandler;
    let render = (*client).render_handler;
    if !render.is_null() {
        let base = &mut (*render).cef_render_handler.base as *mut ffi::cef_base_ref_counted_t;
        if let Some(add_ref) = (*base).add_ref {
            add_ref(base);
        }
        return &mut (*render).cef_render_handler;
    }
    ptr::null_mut()
}

unsafe extern "system" fn client_get_request_handler(self_: *mut ffi::cef_client_t) -> *mut c_void {
    add_ref_and_return((*(self_ as *mut ClientHandler)).request_handler) as *mut c_void
}

/// A request's address, and what it is for.
unsafe fn read_request(request: *mut ffi::cef_request_t) -> (String, crate::RequestKind) {
    let kind = match (*request).get_resource_type.map(|get| get(request)) {
        Some(ffi::RT_MAIN_FRAME) => crate::RequestKind::MainFrame,
        Some(ffi::RT_SUB_FRAME) => crate::RequestKind::SubFrame,
        _ => crate::RequestKind::Resource,
    };
    let text = (*request).get_url.map_or(ptr::null_mut(), |get| get(request));
    let url = cef_string_to_string(text);
    if let (false, Ok(runtime)) = (text.is_null(), runtime()) {
        (runtime.api.cef_string_userfree_utf16_free)(text);
    }
    (url, kind)
}

impl SharedBrowserState {
    /// The main frame stays where it is; its owner hears of it.
    fn refuse(&self, url: String, kind: crate::RequestKind) {
        if kind == crate::RequestKind::MainFrame {
            self.refused_navigations.lock().unwrap().push(url);
            self.nav_gen.fetch_add(1, Ordering::AcqRel);
        }
    }
}

/// On the UI thread, before a document or what it is redirected to is loaded. What has to be asked
/// for waits in `resource_request_on_before_resource_load`, which sees documents too.
unsafe extern "system" fn request_on_before_browse(
    self_: *mut ffi::cef_request_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    request: *mut ffi::cef_request_t,
    _user_gesture: c_int,
    _is_redirect: c_int,
) -> c_int {
    let is_main = !frame.is_null() && (*frame).is_main.is_some_and(|is_main| is_main(frame) != 0);
    release_param(browser);
    release_param(frame);
    if request.is_null() {
        return 1;
    }
    let (url, _) = read_request(request);
    release_param(request);
    let handler = &*(self_ as *mut RequestHandler);
    let kind = if is_main { crate::RequestKind::MainFrame } else { crate::RequestKind::SubFrame };
    let refused = matches!(handler.guard.admit(&url, kind), crate::Admission::Refuse);
    if refused {
        handler.state.refuse(url, kind);
    }
    refused as c_int
}

unsafe extern "system" fn request_get_resource_request_handler(
    self_: *mut ffi::cef_request_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    request: *mut ffi::cef_request_t,
    _is_navigation: c_int,
    _is_download: c_int,
    _request_initiator: *const ffi::cef_string_t,
    _disable_default_handling: *mut c_int,
) -> *mut ffi::cef_resource_request_handler_t {
    release_param(browser);
    release_param(frame);
    release_param(request);
    add_ref_and_return((*(self_ as *mut RequestHandler)).resources) as *mut ffi::cef_resource_request_handler_t
}

/// A request that waits for its guard's answer; one that is never given refuses it.
struct Waiting(*mut ffi::cef_callback_t);

// SAFETY: CEF's callbacks are reference counted atomically and may be answered on any thread.
unsafe impl Send for Waiting {}

impl Waiting {
    fn answer(mut self, goes_on: bool) {
        self.give(goes_on);
    }

    fn give(&mut self, goes_on: bool) {
        let callback = std::mem::replace(&mut self.0, ptr::null_mut());
        if callback.is_null() {
            return;
        }
        // SAFETY: this held the reference that CEF handed over with the request, and gives it back.
        unsafe {
            if let Some(answer) = if goes_on { (*callback).cont } else { (*callback).cancel } {
                answer(callback);
            }
            release_param(callback);
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.give(false);
    }
}

/// On the IO thread, before each request and each address it is redirected to.
unsafe extern "system" fn resource_request_on_before_resource_load(
    self_: *mut ffi::cef_resource_request_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    request: *mut ffi::cef_request_t,
    callback: *mut ffi::cef_callback_t,
) -> ffi::cef_return_value_t {
    release_param(browser);
    release_param(frame);
    if request.is_null() {
        release_param(callback);
        return ffi::RV_CANCEL;
    }
    let (url, kind) = read_request(request);
    release_param(request);
    let handler = &*(self_ as *mut ResourceRequestHandler);
    match handler.guard.admit(&url, kind) {
        crate::Admission::Allow => {
            release_param(callback);
            ffi::RV_CONTINUE
        }
        crate::Admission::Ask(ask) if !callback.is_null() => {
            let waiting = Waiting(callback);
            let state = handler.state.clone();
            handler.guard.run(Box::new(move || {
                let goes_on = ask();
                if !goes_on {
                    state.refuse(url, kind);
                }
                waiting.answer(goes_on);
            }));
            ffi::RV_CONTINUE_ASYNC
        }
        _ => {
            release_param(callback);
            handler.state.refuse(url, kind);
            ffi::RV_CANCEL
        }
    }
}

impl RequestHandler {
    fn allocate(guard: Arc<dyn crate::RequestGuard>, state: Arc<SharedBrowserState>) -> *mut RequestHandler {
        let resources = Box::into_raw(Box::new(ResourceRequestHandler {
            cef_resource_request_handler: ffi::cef_resource_request_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_resource_request_handler_t>(),
                    add_ref: Some(resource_request_add_ref),
                    release: Some(resource_request_release),
                    has_one_ref: Some(resource_request_has_one_ref),
                    has_at_least_one_ref: Some(resource_request_has_at_least_one_ref),
                },
                get_cookie_access_filter: None,
                on_before_resource_load: Some(resource_request_on_before_resource_load),
                get_resource_handler: None,
                on_resource_redirect: None,
                on_resource_response: None,
                get_resource_response_filter: None,
                on_resource_load_complete: None,
                on_protocol_execution: None,
            },
            ref_count: AtomicUsize::new(1),
            guard: guard.clone(),
            state: state.clone(),
        }));
        Box::into_raw(Box::new(Self {
            cef_request_handler: ffi::cef_request_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_request_handler_t>(),
                    add_ref: Some(request_add_ref),
                    release: Some(request_release),
                    has_one_ref: Some(request_has_one_ref),
                    has_at_least_one_ref: Some(request_has_at_least_one_ref),
                },
                on_before_browse: Some(request_on_before_browse),
                on_open_urlfrom_tab: None,
                get_resource_request_handler: Some(request_get_resource_request_handler),
                get_auth_credentials: None,
                on_certificate_error: None,
                on_select_client_certificate: None,
                on_render_view_ready: None,
                on_render_process_unresponsive: None,
                on_render_process_responsive: None,
                on_render_process_terminated: None,
                on_document_available_in_main_frame: None,
            },
            ref_count: AtomicUsize::new(1),
            resources,
            guard,
            state,
        }))
    }
}

unsafe extern "system" fn client_get_display_handler(self_: *mut ffi::cef_client_t) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).display_handler) as *mut c_void
}

unsafe extern "system" fn client_get_load_handler(self_: *mut ffi::cef_client_t) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).load_handler) as *mut c_void
}

unsafe extern "system" fn client_get_life_span_handler(
    self_: *mut ffi::cef_client_t,
) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).life_span_handler) as *mut c_void
}

/// JavaScript dialogs (`alert`, `confirm`, `prompt`, "leave this page?")
/// never become native windows: CEF's default for them is a native panel
/// of its own, shown on screen even for a windowless browser in a hidden
/// app, and modal to the page until someone answers it. One handler serves
/// every browser; it holds no state.
unsafe extern "system" fn client_get_jsdialog_handler(_self: *mut ffi::cef_client_t) -> *mut c_void {
    static HANDLER: OnceLock<usize> = OnceLock::new();
    *HANDLER.get_or_init(|| {
        Box::into_raw(Box::new(ffi::cef_jsdialog_handler_t {
            base: ffi::cef_base_ref_counted_t {
                size: std::mem::size_of::<ffi::cef_jsdialog_handler_t>(),
                add_ref: Some(static_add_ref),
                release: Some(static_release),
                has_one_ref: Some(static_has_one_ref),
                has_at_least_one_ref: Some(static_has_at_least_one_ref),
            },
            on_jsdialog: Some(jsdialog_on_jsdialog),
            on_before_unload_dialog: Some(jsdialog_on_before_unload_dialog),
            on_reset_dialog_state: None,
            on_dialog_closed: None,
        })) as usize
    }) as *mut c_void
}

/// Reference counting for an object that lives as long as the process.
unsafe extern "system" fn static_add_ref(_self: *mut ffi::cef_base_ref_counted_t) {}
unsafe extern "system" fn static_release(_self: *mut ffi::cef_base_ref_counted_t) -> c_int {
    0
}
unsafe extern "system" fn static_has_one_ref(_self: *mut ffi::cef_base_ref_counted_t) -> c_int {
    0
}
unsafe extern "system" fn static_has_at_least_one_ref(_self: *mut ffi::cef_base_ref_counted_t) -> c_int {
    1
}

/// `alert`/`confirm`/`prompt`: suppressed, as a page sees a dismissed
/// dialog (confirm false, prompt null). Suppressing rather than answering
/// is what Chromium expects of an embedder that shows no dialog.
unsafe extern "system" fn jsdialog_on_jsdialog(
    _self: *mut ffi::cef_jsdialog_handler_t,
    browser: *mut ffi::cef_browser_t,
    _origin_url: *const ffi::cef_string_t,
    dialog_type: ffi::cef_jsdialog_type_t,
    message_text: *const ffi::cef_string_t,
    _default_prompt_text: *const ffi::cef_string_t,
    callback: *mut ffi::cef_jsdialog_callback_t,
    suppress_message: *mut c_int,
) -> c_int {
    release_param(browser);
    release_param(callback);
    makepad_error_log::trace!("cef", "javascript dialog {} suppressed: {}", dialog_type, cef_string_to_string(message_text));
    if !suppress_message.is_null() {
        *suppress_message = 1;
    }
    0
}

/// "Leave this page?": answered yes at once, as if confirmed.
unsafe extern "system" fn jsdialog_on_before_unload_dialog(
    _self: *mut ffi::cef_jsdialog_handler_t,
    browser: *mut ffi::cef_browser_t,
    _message_text: *const ffi::cef_string_t,
    _is_reload: c_int,
    callback: *mut ffi::cef_jsdialog_callback_t,
) -> c_int {
    release_param(browser);
    if callback.is_null() {
        return 0;
    }
    if let Some(cont) = (*callback).cont {
        cont(callback, 1, ptr::null());
    }
    release_param(callback);
    1
}

/// Null unless the embedder enabled capture on this browser. CEF asks each
/// time the page becomes audible, and a null answer leaves the page playing
/// through the system device, exactly as it does with no handler bound.
unsafe extern "system" fn client_get_audio_handler(self_: *mut ffi::cef_client_t) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    let audio = (*client).audio_handler;
    if audio.is_null() {
        return ptr::null_mut();
    }
    let enabled = audio_tap(&mut (*audio).cef_audio_handler)
        .is_some_and(|tap| tap.enabled.load(Ordering::Acquire));
    if !enabled {
        return ptr::null_mut();
    }
    add_ref_and_return(audio) as *mut c_void
}

/// The capture state behind a handler CEF passed back, once capture has been
/// enabled on its browser.
unsafe fn audio_tap<'a>(self_: *mut ffi::cef_audio_handler_t) -> Option<&'a AudioTap> {
    let handler = &*(self_ as *mut AudioHandler);
    handler.state.audio.get()
}

/// UI thread. CEF pre-fills `params` with its defaults; returning 1 starts a
/// loopback capture of the page in the embedder's format, and Chromium mutes
/// the page's own output for as long as that capture runs.
unsafe extern "system" fn audio_get_parameters(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
    params: *mut ffi::cef_audio_parameters_t,
) -> c_int {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return 0;
    };
    if params.is_null() || !tap.enabled.load(Ordering::Acquire) {
        return 0;
    }
    (*params).channel_layout = if tap.want_channels.load(Ordering::Acquire) == 1 {
        ffi::CEF_CHANNEL_LAYOUT_MONO
    } else {
        ffi::CEF_CHANNEL_LAYOUT_STEREO
    };
    (*params).sample_rate = tap.want_sample_rate.load(Ordering::Acquire) as c_int;
    (*params).frames_per_buffer = tap.want_frames_per_buffer.load(Ordering::Acquire) as c_int;
    1
}

/// Capture thread.
unsafe extern "system" fn audio_on_stream_started(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
    params: *const ffi::cef_audio_parameters_t,
    channels: c_int,
) {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return;
    };
    let state = &(*(self_ as *mut AudioHandler)).state;
    tap.navigation_epoch.store(state.navigation_epoch.load(Ordering::Acquire), Ordering::Release);
    if !params.is_null() {
        let params = &*params;
        tap.sample_rate
            .store(params.sample_rate.max(0) as u32, Ordering::Release);
        tap.channel_layout
            .store(params.channel_layout as u32, Ordering::Release);
        tap.frames_per_buffer
            .store(params.frames_per_buffer.max(0) as u32, Ordering::Release);
    }
    tap.channels.store(channels.max(0) as u32, Ordering::Release);
    tap.epoch.fetch_add(1, Ordering::AcqRel);
    tap.streaming.store(true, Ordering::Release);
    // A full queue loses this; the packets carry the epoch, and the drain
    // makes the event up again from the atomics above.
    let _ = tap.events.try_send(AudioEvent::Started(tap.format()));
}

/// Chromium stamps audio packets on its `TimeTicks` clock (time since boot,
/// in milliseconds), not on the Unix clock its callers and our frame stamps
/// use: measured 681593465 for a packet captured at Unix 1791865212859 ms.
/// Moved onto the Unix clock here, against this callback's own Unix time and
/// the ticks clock read now (Chromium's mac `TimeTicks` is
/// `mach_absolute_time`). A value already near the Unix time is kept.
fn unix_pts_ms(pts: i64, unix_now_ms: i64) -> i64 {
    const YEAR_MS: i64 = 365 * 24 * 3600 * 1000;
    if (unix_now_ms - pts).abs() < YEAR_MS {
        return pts;
    }
    match ticks_now_ms() {
        Some(ticks) => pts + (unix_now_ms - ticks),
        None => pts,
    }
}

#[cfg(target_os = "macos")]
fn ticks_now_ms() -> Option<i64> {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    let mut base = Timebase { numer: 0, denom: 0 };
    if unsafe { mach_timebase_info(&mut base) } != 0 || base.denom == 0 {
        return None;
    }
    let ns = unsafe { mach_absolute_time() } as u128 * base.numer as u128 / base.denom as u128;
    Some((ns / 1_000_000) as i64)
}

/// Linux: Chromium's `TimeTicks` is `CLOCK_MONOTONIC`.
#[cfg(target_os = "linux")]
fn ticks_now_ms() -> Option<i64> {
    #[repr(C)]
    struct Timespec {
        sec: i64,
        nsec: i64,
    }
    extern "C" {
        fn clock_gettime(clock: c_int, out: *mut Timespec) -> c_int;
    }
    const CLOCK_MONOTONIC: c_int = 1;
    let mut now = Timespec { sec: 0, nsec: 0 };
    if unsafe { clock_gettime(CLOCK_MONOTONIC, &mut now) } != 0 {
        return None;
    }
    Some(now.sec * 1000 + now.nsec / 1_000_000)
}

/// Windows: Chromium's `TimeTicks` is the performance counter (QPC), which the HAL clock reads
/// as absolute nanoseconds.
#[cfg(windows)]
fn ticks_now_ms() -> Option<i64> {
    Some((makepad_hal::clock::raw_ns() / 1_000_000) as i64)
}

/// Capture thread, once per packet: `data` is one plane of `frames` f32 per
/// channel. Interleaved into a recycled buffer and handed over without ever
/// waiting; a packet the embedder has no room for is dropped and counted.
unsafe extern "system" fn audio_on_stream_packet(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
    data: *const *const f32,
    frames: c_int,
    pts: i64,
) {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return;
    };
    let state = &(*(self_ as *mut AudioHandler)).state;
    let capture = state.capture_timestamp(tap.navigation_epoch.load(Ordering::Acquire));
    if !tap.enabled.load(Ordering::Acquire) || data.is_null() || frames <= 0 {
        return;
    }
    let frames = frames as usize;
    let channels = tap.channels.load(Ordering::Acquire) as usize;
    if channels == 0 {
        return;
    }
    let dropped = |tap: &AudioTap| {
        tap.dropped_packets.fetch_add(1, Ordering::Relaxed);
        tap.dropped_frames.fetch_add(frames as u64, Ordering::Relaxed);
    };
    let Ok(mut side) = tap.capture.try_lock() else {
        dropped(tap);
        return;
    };
    let mut samples = match side.held.take() {
        Some(samples) => samples,
        None => match side.spare.try_recv() {
            Ok(samples) => samples,
            Err(_) => {
                tap.pool_misses.fetch_add(1, Ordering::Relaxed);
                Vec::new()
            }
        },
    };
    samples.clear();
    samples.resize(frames * channels, 0.0);
    for channel in 0..channels {
        let plane = *data.add(channel);
        if plane.is_null() {
            continue;
        }
        let plane = slice::from_raw_parts(plane, frames);
        for (frame, sample) in plane.iter().enumerate() {
            samples[frame * channels + channel] = *sample;
        }
    }
    let packet = AudioPacket {
        epoch: tap.epoch.load(Ordering::Acquire),
        channels: channels as u32,
        frames,
        pts_ms: unix_pts_ms(pts, capture.callback_unix_ms),
        capture,
        samples,
    };
    match tap.events.try_send(AudioEvent::Packet(packet)) {
        Ok(()) => {
            tap.packets.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Full(event)) | Err(TrySendError::Disconnected(event)) => {
            dropped(tap);
            // Kept for the next packet, so an overflow frees nothing here.
            if let AudioEvent::Packet(packet) = event {
                side.held = Some(packet.samples);
            }
        }
    }
}

/// UI thread.
unsafe extern "system" fn audio_on_stream_stopped(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
) {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return;
    };
    tap.streaming.store(false, Ordering::Release);
    let _ = tap.events.try_send(AudioEvent::Stopped);
}

/// UI thread while the stream is being set up, capture thread after. CEF
/// stops the stream itself.
unsafe extern "system" fn audio_on_stream_error(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
    message: *const ffi::cef_string_t,
) {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return;
    };
    let _ = tap
        .events
        .try_send(AudioEvent::Error(cef_string_to_string(message)));
}

unsafe extern "system" fn render_get_root_screen_rect(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    rect: *mut ffi::cef_rect_t,
) -> c_int {
    release_param(browser);
    if rect.is_null() {
        return 0;
    }
    let render = self_ as *mut RenderHandler;
    let view = (*render).state.view();
    *rect = ffi::cef_rect_t {
        x: 0,
        y: 0,
        width: view.width as c_int,
        height: view.height as c_int,
    };
    1
}

unsafe extern "system" fn render_get_view_rect(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    rect: *mut ffi::cef_rect_t,
) {
    release_param(browser);
    if rect.is_null() {
        return;
    }
    let render = self_ as *mut RenderHandler;
    let view = (*render).state.view();
    *rect = ffi::cef_rect_t {
        x: 0,
        y: 0,
        width: view.width as c_int,
        height: view.height as c_int,
    };
}

unsafe extern "system" fn render_get_screen_point(
    _self: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    view_x: c_int,
    view_y: c_int,
    screen_x: *mut c_int,
    screen_y: *mut c_int,
) -> c_int {
    release_param(browser);
    if !screen_x.is_null() {
        *screen_x = view_x;
    }
    if !screen_y.is_null() {
        *screen_y = view_y;
    }
    1
}

unsafe extern "system" fn render_get_screen_info(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    screen_info: *mut ffi::cef_screen_info_t,
) -> c_int {
    release_param(browser);
    if screen_info.is_null() {
        return 0;
    }
    let render = self_ as *mut RenderHandler;
    let view = (*render).state.view();
    *screen_info = ffi::cef_screen_info_t {
        size: std::mem::size_of::<ffi::cef_screen_info_t>(),
        device_scale_factor: view.scale_factor,
        depth: 32,
        depth_per_component: 8,
        is_monochrome: 0,
        rect: ffi::cef_rect_t {
            x: 0,
            y: 0,
            width: view.width as c_int,
            height: view.height as c_int,
        },
        available_rect: ffi::cef_rect_t {
            x: 0,
            y: 0,
            width: view.width as c_int,
            height: view.height as c_int,
        },
    };
    1
}

unsafe extern "system" fn render_on_popup_show(
    _self: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    _show: c_int,
) {
    release_param(browser);
}

unsafe extern "system" fn render_on_popup_size(
    _self: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    _rect: *const ffi::cef_rect_t,
) {
    release_param(browser);
}

// Read expensive details (e.g. the HAL's last error) only when the line is due.
// Release the stats lock before writing to stderr.
macro_rules! paint_drop {
    ($state:ident, $reason:ident, $($detail:tt)+) => {{
        let line = $state.accel.lock().unwrap().drops.drop(
            DropReason::$reason, $state.capture_clock.0.elapsed().as_secs_f64(),
        );
        if let Some(line) = line {
            say!("[makepad-cef] {line}: {}", format_args!($($detail)+));
        }
    }};
}

unsafe extern "system" fn render_on_paint(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    type_: ffi::cef_paint_element_type_t,
    _dirty_rects_count: usize,
    _dirty_rects: *const ffi::cef_rect_t,
    buffer: *const c_void,
    width: c_int,
    height: c_int,
) {
    release_param(browser);
    if type_ != ffi::PET_VIEW {
        return;
    }
    let render = self_ as *mut RenderHandler;
    let state: &SharedBrowserState = &(*render).state;
    if buffer.is_null() || width <= 0 || height <= 0 {
        paint_drop!(state, BadFrame, "software paint {width}x{height}, null buffer={}", buffer.is_null());
        return;
    }
    let timestamp = state.capture_timestamp(state.navigation_epoch.load(Ordering::Acquire));
    #[cfg(any(target_os = "linux", windows))]
    if let Some(sink) = state.frame_sink.lock().unwrap().clone() {
        let bytes = slice::from_raw_parts(buffer as *const u8, width as usize * height as usize * 4);
        sink_upload(state, &*sink, bytes, width as usize, height as usize, timestamp);
        return;
    }
    let pixels =
        slice::from_raw_parts(buffer as *const u32, width as usize * height as usize).to_vec();
    let n = state.software_frames.fetch_add(1, Ordering::AcqRel) + 1;
    let milestone = matches!(n, 1 | 2 | 10 | 100 | 1000 | 10000 | 100000);
    let trace = cef_debug();
    if milestone || trace {
        let message = format!(
            "software paint #{n}: CPU buffer {width}x{height} (on_paint, {} bytes copied)",
            width as usize * height as usize * 4
        );
        if trace {
            makepad_error_log::trace!("cef", "{}", message);
        } else {
            say!("[makepad-cef] {message}");
        }
    }
    state.set_frame(CapturedFrame {
        frame: Frame {
            width: width as usize,
            height: height as usize,
            pixels,
        },
        sequence: n,
        timestamp,
    });
}

/// GPU path. CEF hands us an IOSurface out of its pool that is only valid
/// until we return, so the contents are copied (GPU blit, no CPU readback)
/// into the client-owned IOSurface the embedder registered with
/// `Browser::set_accelerated_target`. The blit is waited on: the pool may
/// hand the same surface to the next frame the moment this returns.
#[cfg(target_os = "macos")]
unsafe extern "system" fn render_on_accelerated_paint(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    type_: ffi::cef_paint_element_type_t,
    _dirty_rects_count: usize,
    _dirty_rects: *const ffi::cef_rect_t,
    info: *const c_void,
) {
    release_param(browser);
    if type_ != ffi::PET_VIEW {
        return;
    }
    let render = self_ as *mut RenderHandler;
    let state = &(*render).state;
    let Some(info) = (info as *const ffi::cef_accelerated_paint_info_t).as_ref() else {
        paint_drop!(state, BadFrame, "missing accelerated paint info");
        return;
    };
    let iosurface = info.shared_texture_io_surface;
    if iosurface.is_null() {
        paint_drop!(state, BadFrame, "null IOSurface");
        return;
    }
    let width = IOSurfaceGetWidth(iosurface);
    let height = IOSurfaceGetHeight(iosurface);
    if width == 0 || height == 0 {
        paint_drop!(state, BadFrame, "IOSurface {width}x{height}");
        return;
    }

    let sink = state.frame_sink.lock().unwrap().clone();
    if let Some(sink) = sink {
        sink_paint(state, &*sink, iosurface, width, height);
        return;
    }

    let started = std::time::Instant::now();
    let target = state.accel_target.lock().unwrap().clone();
    let blit = match (target.as_ref(), metal_blit()) {
        (None, _) => Err((DropReason::NoTarget, "no registered IOSurface target")),
        (Some(_), None) => Err((DropReason::CopyFailed, "Metal blit unavailable")),
        (Some(target), Some(metal)) => {
            // Blits need identical pixel formats on both sides, so the pool
            // surface is viewed with the destination's BGRA8 format. CEF on
            // macOS reports BGRA_8888; the format is recorded in the stats so
            // a mismatch is visible instead of silent.
            let source = metal_texture_for_iosurface(
                metal.device(),
                iosurface,
                width,
                height,
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
            );
            if source.is_null() {
                Err((DropReason::CopyFailed, "null Metal source texture"))
            } else {
                let copy_width = width.min(target.width) as u64;
                let copy_height = height.min(target.height) as u64;
                let command_buffer: ObjcId = msg_send![metal.queue(), commandBuffer];
                let encoder: ObjcId = msg_send![command_buffer, blitCommandEncoder];
                let origin = MTLOrigin { x: 0, y: 0, z: 0 };
                let size = MTLSize {
                    width: copy_width,
                    height: copy_height,
                    depth: 1,
                };
                let () = msg_send![
                    encoder,
                    copyFromTexture: source
                    sourceSlice: 0u64
                    sourceLevel: 0u64
                    sourceOrigin: origin
                    sourceSize: size
                    toTexture: target.texture as ObjcId
                    destinationSlice: 0u64
                    destinationLevel: 0u64
                    destinationOrigin: origin
                ];
                let () = msg_send![encoder, endEncoding];
                let () = msg_send![command_buffer, commit];
                let () = msg_send![command_buffer, waitUntilCompleted];
                let () = msg_send![source, release];
                Ok((copy_width as usize, copy_height as usize))
            }
        }
    };
    let micros = started.elapsed().as_micros() as u64;

    let trace = cef_debug();
    let (drop_line, report) = {
        let current = state.accel_target.lock().unwrap();
        // Resizing may have replaced the target while this copy ran; old pixels must never
        // promote a newly allocated surface in the app.
        let current_target = current.as_ref().zip(target.as_ref()).is_some_and(|(a, b)| Arc::ptr_eq(a, b));
        let mut stats = state.accel.lock().unwrap();
        stats.frames += 1;
        stats.last_width = width;
        stats.last_height = height;
        stats.last_format = info.format;
        let drop_line = match blit {
            Ok((copy_width, copy_height)) => {
                stats.last_blit_micros = micros;
                stats.total_blit_micros += micros;
                if current_target {
                    stats.target_frames += 1;
                    stats.last_copy_width = copy_width;
                    stats.last_copy_height = copy_height;
                }
                None
            }
            Err((reason, detail)) => stats.drops.drop(reason, state.capture_clock.0.elapsed().as_secs_f64())
                .map(|line| (line, detail)),
        };
        let milestone = matches!(stats.frames, 1 | 2 | 10 | 100 | 1000 | 10000 | 100000);
        (drop_line, (milestone || trace).then(|| (stats.frames, stats.drops)))
    };
    if let Some((line, detail)) = drop_line {
        say!("[makepad-cef] {line}: {detail}");
    }
    if let Some((frames, drops)) = report {
        let message = format!(
            "accelerated paint #{frames}: IOSurface {width}x{height} format={} ({}) iosurface_pixel_format=0x{:08x} coded_size={}x{} visible_rect={:?} blit={micros}us (copied={}, {drops})",
            info.format,
            if info.format == ffi::CEF_COLOR_TYPE_BGRA_8888 { "BGRA_8888" } else { "RGBA_8888" },
            IOSurfaceGetPixelFormat(iosurface),
            info.extra.coded_size.width,
            info.extra.coded_size.height,
            (
                info.extra.visible_rect.x,
                info.extra.visible_rect.y,
                info.extra.visible_rect.width,
                info.extra.visible_rect.height
            ),
            blit.is_ok(),
        );
        if trace {
            makepad_error_log::trace!("cef", "{}", message);
        } else {
            say!("[makepad-cef] {message}");
        }
    }

    if blit.is_ok() {
        state.accel_frames.fetch_add(1, Ordering::AcqRel);
    }
}

/// Linux GPU path: CEF hands us a dmabuf out of its pool (valid until we
/// return); a sink's slot takes it with one GPU copy (waited on), stamped
/// with this callback's time and the probes read from CEF's own buffer.
/// Without a sink nothing in this process shows accelerated frames.
#[cfg(target_os = "linux")]
unsafe extern "system" fn render_on_accelerated_paint(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    type_: ffi::cef_paint_element_type_t,
    _dirty_rects_count: usize,
    _dirty_rects: *const ffi::cef_rect_t,
    info: *const c_void,
) {
    use makepad_hal::dmabuf::copy;
    release_param(browser);
    if type_ != ffi::PET_VIEW {
        return;
    }
    let render = self_ as *mut RenderHandler;
    let state = &(*render).state;
    let Some(info) = (info as *const ffi::cef_accelerated_paint_info_t).as_ref() else {
        paint_drop!(state, BadFrame, "missing accelerated paint info");
        return;
    };
    let (width, height) = (info.extra.coded_size.width.max(0) as usize, info.extra.coded_size.height.max(0) as usize);
    if info.plane_count != 1 || info.planes[0].fd < 0 || width == 0 || height == 0 {
        paint_drop!(state, BadFrame, "DMA-BUF {width}x{height}, planes={}, invalid fd={}",
            info.plane_count, info.plane_count == 1 && info.planes[0].fd < 0);
        return;
    }
    let Some(sink) = state.frame_sink.lock().unwrap().clone() else {
        paint_drop!(state, NoTarget, "accelerated paint without a sink");
        return;
    };
    let timestamp = state.capture_timestamp(state.navigation_epoch.load(Ordering::Acquire));
    let plane = info.planes[0];
    let layout = copy::Layout {
        width: width as u32,
        height: height as u32,
        fourcc: if info.format == ffi::CEF_COLOR_TYPE_BGRA_8888 { copy::AR24 } else { copy::AB24 },
        modifier: info.modifier,
        offset: plane.offset,
        stride: plane.stride as u64,
    };
    let Some(target) = sink.acquire(width, height) else {
        paint_drop!(state, RingFull, "accelerated paint {width}x{height}");
        return;
    };
    let started = std::time::Instant::now();
    // the HAL's op: the copy's device and the registered slots are the loader's
    let points: Vec<u32> = sink.probes().iter().flatten().copied().collect();
    let mut read = vec![0u8; points.len() / 2 * 4];
    if makepad_hal::dmabuf::hal_dmabuf_copy(plane.fd, &layout.to_words(), target.handle, &points, &mut read) < 0 {
        sink.abandon(target.slot);
        paint_drop!(state, CopyFailed, "accelerated paint into sink slot {}: {}", target.slot, dmabuf_error());
        return;
    }
    let micros = started.elapsed().as_micros() as u64;
    let copied = (width.min(target.width), height.min(target.height));
    sink.publish(target.slot, copied, timestamp, &read.chunks_exact(4).map(|p| luminance(p[0], p[1], p[2])).collect::<Vec<_>>());
    sink_stats(state, width, height, copied, micros, target.slot);
}

/// Software paint into a sink (Linux): the CPU frame goes up into the slot.
#[cfg(target_os = "linux")]
fn sink_upload(state: &SharedBrowserState, sink: &dyn crate::FrameSink, pixels: &[u8], width: usize, height: usize, timestamp: CaptureTimestamp) {
    let Some(target) = sink.acquire(width, height) else {
        paint_drop!(state, RingFull, "software paint {width}x{height}");
        return;
    };
    let started = std::time::Instant::now();
    if makepad_hal::dmabuf::hal_dmabuf_upload(target.handle, pixels, width as u32, height as u32, width as u64 * 4) < 0 {
        sink.abandon(target.slot);
        paint_drop!(state, CopyFailed, "software paint into sink slot {}: {}", target.slot, dmabuf_error());
        return;
    }
    let micros = started.elapsed().as_micros() as u64;
    let probes: Vec<u8> = sink.probes().iter().map(|[x, y]| {
        let (x, y) = (*x as usize, *y as usize);
        if x >= width || y >= height {
            return 0;
        }
        let at = (y * width + x) * 4;
        luminance(pixels[at], pixels[at + 1], pixels[at + 2])
    }).collect();
    let copied = (width.min(target.width), height.min(target.height));
    sink.publish(target.slot, copied, timestamp, &probes);
    sink_stats(state, width, height, copied, micros, target.slot);
}

/// Windows GPU path: CEF hands us a D3D11 shared texture (an NT handle valid until we return);
/// a sink's slot takes it with one GPU copy under the slot's keyed mutex, stamped with this
/// callback's time and the probes read from CEF's own texture. Without a sink nothing in this
/// process shows accelerated frames.
#[cfg(windows)]
unsafe extern "system" fn render_on_accelerated_paint(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    type_: ffi::cef_paint_element_type_t,
    _dirty_rects_count: usize,
    _dirty_rects: *const ffi::cef_rect_t,
    info: *const c_void,
) {
    use makepad_hal::shared_texture;
    release_param(browser);
    if type_ != ffi::PET_VIEW {
        return;
    }
    let render = self_ as *mut RenderHandler;
    let state = &(*render).state;
    let Some(info) = (info as *const ffi::cef_accelerated_paint_info_t).as_ref() else {
        paint_drop!(state, BadFrame, "missing accelerated paint info");
        return;
    };
    let (width, height) = (info.extra.coded_size.width.max(0) as usize, info.extra.coded_size.height.max(0) as usize);
    if info.shared_texture_handle.is_null() || width == 0 || height == 0 {
        paint_drop!(state, BadFrame, "shared texture {width}x{height}, null handle={}", info.shared_texture_handle.is_null());
        return;
    }
    let Some(sink) = state.frame_sink.lock().unwrap().clone() else {
        paint_drop!(state, NoTarget, "accelerated paint without a sink");
        return;
    };
    let timestamp = state.capture_timestamp(state.navigation_epoch.load(Ordering::Acquire));
    let Some(target) = sink.acquire(width, height) else {
        paint_drop!(state, RingFull, "accelerated paint {width}x{height}");
        return;
    };
    let started = std::time::Instant::now();
    let probes = match shared_texture::copy(info.shared_texture_handle as isize, target.handle, &sink.probes()) {
        Ok(probes) => probes,
        Err(error) => {
            sink.abandon(target.slot);
            paint_drop!(state, CopyFailed, "accelerated paint into sink slot {}: {error}", target.slot);
            return;
        }
    };
    let micros = started.elapsed().as_micros() as u64;
    let copied = (width.min(target.width), height.min(target.height));
    sink.publish(target.slot, copied, timestamp, &probes.iter().map(|p| luminance(p[0], p[1], p[2])).collect::<Vec<_>>());
    sink_stats(state, width, height, copied, micros, target.slot);
}

/// Software paint into a sink (Windows): the CPU frame goes up into the slot.
#[cfg(windows)]
fn sink_upload(state: &SharedBrowserState, sink: &dyn crate::FrameSink, pixels: &[u8], width: usize, height: usize, timestamp: CaptureTimestamp) {
    use makepad_hal::shared_texture;
    let Some(target) = sink.acquire(width, height) else {
        paint_drop!(state, RingFull, "software paint {width}x{height}");
        return;
    };
    let started = std::time::Instant::now();
    if let Err(error) = shared_texture::upload(target.handle, pixels, width as u32, height as u32, width * 4) {
        sink.abandon(target.slot);
        paint_drop!(state, CopyFailed, "software paint into sink slot {}: {error}", target.slot);
        return;
    }
    let micros = started.elapsed().as_micros() as u64;
    let probes: Vec<u8> = sink.probes().iter().map(|[x, y]| {
        let (x, y) = (*x as usize, *y as usize);
        if x >= width || y >= height {
            return 0;
        }
        let at = (y * width + x) * 4;
        luminance(pixels[at], pixels[at + 1], pixels[at + 2])
    }).collect();
    let copied = (width.min(target.width), height.min(target.height));
    sink.publish(target.slot, copied, timestamp, &probes);
    sink_stats(state, width, height, copied, micros, target.slot);
}

/// The HAL's text for this thread's last failed DMA-BUF op.
#[cfg(target_os = "linux")]
fn dmabuf_error() -> String {
    let mut text = vec![0u8; 512];
    let n = makepad_hal::dmabuf::hal_dmabuf_error(&mut text) as usize;
    text.truncate(n);
    String::from_utf8_lossy(&text).into_owned()
}

/// A BGRA pixel's luminance byte (the probes' measure).
#[cfg(any(target_os = "linux", windows))]
fn luminance(b: u8, g: u8, r: u8) -> u8 {
    ((r as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8) as u8
}

fn sink_stats(state: &SharedBrowserState, width: usize, height: usize, copied: (usize, usize), micros: u64, slot: usize) {
    let (frames, drops) = {
        let mut stats = state.accel.lock().unwrap();
        stats.frames += 1;
        stats.last_width = width;
        stats.last_height = height;
        stats.last_blit_micros = micros;
        stats.total_blit_micros += micros;
        stats.last_copy_width = copied.0;
        stats.last_copy_height = copied.1;
        if !matches!(stats.frames, 1 | 2 | 10 | 100 | 1000 | 10000 | 100000) {
            return;
        }
        (stats.frames, stats.drops)
    };
    say!("[makepad-cef] paint #{frames} into sink slot {slot}: {width}x{height}, copy {micros}us, {drops}");
}

/// The sink path of an accelerated paint: a slot of the sink's ring takes
/// the frame (GPU copy, waited on), stamped with this callback's time and
/// the probes read from CEF's own surface while it is still ours.
#[cfg(target_os = "macos")]
unsafe fn sink_paint(state: &SharedBrowserState, sink: &dyn crate::FrameSink, iosurface: *mut c_void, width: usize, height: usize) {
    let timestamp = state.capture_timestamp(state.navigation_epoch.load(Ordering::Acquire));
    let Some(metal) = metal_blit() else {
        paint_drop!(state, CopyFailed, "Metal blit unavailable");
        return;
    };
    let Some(target) = sink.acquire(width, height) else {
        paint_drop!(state, RingFull, "accelerated paint {width}x{height}");
        return;
    };
    let Some(dest) = sink_target(state, metal, target) else {
        sink.abandon(target.slot);
        paint_drop!(state, CopyFailed, "could not wrap sink slot {}", target.slot);
        return;
    };
    let source = metal_texture_for_iosurface(metal.device(), iosurface, width, height, MTL_PIXEL_FORMAT_BGRA8_UNORM);
    if source.is_null() {
        sink.abandon(target.slot);
        paint_drop!(state, CopyFailed, "null Metal source texture for sink slot {}", target.slot);
        return;
    }
    let copy = (width.min(dest.width), height.min(dest.height));
    let started = std::time::Instant::now();
    let command_buffer: ObjcId = msg_send![metal.queue(), commandBuffer];
    let encoder: ObjcId = msg_send![command_buffer, blitCommandEncoder];
    let origin = MTLOrigin { x: 0, y: 0, z: 0 };
    let size = MTLSize { width: copy.0 as u64, height: copy.1 as u64, depth: 1 };
    let () = msg_send![
        encoder,
        copyFromTexture: source
        sourceSlice: 0u64
        sourceLevel: 0u64
        sourceOrigin: origin
        sourceSize: size
        toTexture: dest.texture as ObjcId
        destinationSlice: 0u64
        destinationLevel: 0u64
        destinationOrigin: origin
    ];
    let () = msg_send![encoder, endEncoding];
    let () = msg_send![command_buffer, commit];
    let () = msg_send![command_buffer, waitUntilCompleted];
    let () = msg_send![source, release];
    let micros = started.elapsed().as_micros() as u64;
    let probes = read_probes(iosurface, width, height, &sink.probes());
    sink.publish(target.slot, copy, timestamp, &probes);
    sink_stats(state, width, height, copy, micros, target.slot);
}

/// The sink slot's texture on our blit device (wrapped once per handle).
#[cfg(target_os = "macos")]
unsafe fn sink_target(state: &SharedBrowserState, metal: &MetalBlit, target: crate::SinkTarget) -> Option<Arc<AccelTarget>> {
    let mut targets = state.sink_targets.lock().unwrap();
    if let Some((_, found)) = targets.iter().find(|(handle, t)| *handle == target.handle && t.width == target.width && t.height == target.height) {
        return Some(found.clone());
    }
    let iosurface = IOSurfaceLookup(u32::try_from(target.handle).ok()?);
    if iosurface.is_null() {
        return None;
    }
    let texture = metal_texture_for_iosurface(metal.device(), iosurface, target.width, target.height, MTL_PIXEL_FORMAT_BGRA8_UNORM);
    if texture.is_null() {
        CFRelease(iosurface as *const c_void);
        return None;
    }
    // IOSurfaceLookup returned it retained: the target keeps that reference.
    let wrapped = Arc::new(AccelTarget { iosurface: iosurface as usize, texture: texture as usize, width: target.width, height: target.height });
    targets.retain(|(handle, _)| *handle != target.handle);
    targets.push((target.handle, wrapped.clone()));
    Some(wrapped)
}

/// One luminance byte per probe point of a BGRA surface (0 outside it).
#[cfg(target_os = "macos")]
unsafe fn read_probes(iosurface: *mut c_void, width: usize, height: usize, probes: &[[u32; 2]]) -> Vec<u8> {
    if probes.is_empty() {
        return Vec::new();
    }
    if IOSurfaceLock(iosurface, IOSURFACE_LOCK_READ_ONLY, std::ptr::null_mut()) != 0 {
        return vec![0; probes.len()];
    }
    let base = IOSurfaceGetBaseAddress(iosurface) as *const u8;
    let row = IOSurfaceGetBytesPerRow(iosurface);
    let out = probes
        .iter()
        .map(|[x, y]| {
            let (x, y) = (*x as usize, *y as usize);
            if base.is_null() || x >= width || y >= height {
                return 0;
            }
            let px = base.add(y * row + x * 4);
            let (b, g, r) = (*px as u32, *px.add(1) as u32, *px.add(2) as u32);
            ((r * 77 + g * 150 + b * 29) >> 8) as u8
        })
        .collect();
    IOSurfaceUnlock(iosurface, IOSURFACE_LOCK_READ_ONLY, std::ptr::null_mut());
    out
}

unsafe extern "system" fn display_on_address_change(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    url: *const ffi::cef_string_t,
) {
    release_param(browser);
    let mut is_main_frame = true;
    if !frame.is_null() {
        if let Some(is_main) = (*frame).is_main {
            is_main_frame = is_main(frame) != 0;
        }
    }
    release_param(frame);
    if !is_main_frame {
        return;
    }
    let handler = self_ as *mut DisplayHandler;
    let url = cef_string_to_string(url);
    (*handler).state.update_nav(|nav| nav.url = url);
}

unsafe extern "system" fn display_on_title_change(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    title: *const ffi::cef_string_t,
) {
    release_param(browser);
    let handler = self_ as *mut DisplayHandler;
    let title = cef_string_to_string(title);
    (*handler).state.update_nav(|nav| nav.title = title);
}

/// Console messages the embedder may take. A page that logs in a loop
/// costs this many strings and no more.
const CONSOLE_KEEP: usize = 256;

/// What an evaluation's answer is written to the console as: the mark,
/// the evaluation's number, then `ok:` and the JSON of the value or
/// `err:` and the exception's text.
const EVALUATION_MARK: &str = "\u{1}makepad-cef-evaluation\u{1}";

unsafe extern "system" fn display_on_console_message(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    level: ffi::cef_log_severity_t,
    message: *const ffi::cef_string_t,
    source: *const ffi::cef_string_t,
    line: c_int,
) -> c_int {
    release_param(browser);
    let handler = self_ as *mut DisplayHandler;
    let message = cef_string_to_string(message);
    // An evaluation's answer is the embedder's, not the log's.
    let ours = message.starts_with(EVALUATION_MARK);
    let state: &SharedBrowserState = &(*handler).state;
    let mut console = state.console.lock().unwrap();
    if console.len() >= CONSOLE_KEEP {
        console.pop_front();
    }
    console.push_back(ConsoleMessage {
        level: level as i32,
        message,
        source: cef_string_to_string(source),
        line: line as i32,
    });
    ours as c_int
}

unsafe extern "system" fn display_on_favicon_urlchange(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    icon_urls: ffi::cef_string_list_t,
) {
    display_on_favicon_urlchange_inner(self_, browser, icon_urls);
    release_param(browser);
}

unsafe fn display_on_favicon_urlchange_inner(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    icon_urls: ffi::cef_string_list_t,
) {
    let handler = self_ as *mut DisplayHandler;
    let Ok(runtime) = runtime() else {
        return;
    };
    let state = &(*handler).state;
    let mut first_url = None;
    if !icon_urls.is_null() {
        let count = (runtime.api.cef_string_list_size)(icon_urls);
        if count > 0 {
            let mut value = ffi::cef_string_t::default();
            if (runtime.api.cef_string_list_value)(icon_urls, 0, &mut value) != 0 {
                first_url = Some(cef_string_to_string(&value));
                (runtime.api.cef_string_utf16_clear)(&mut value);
            }
        }
    }
    if cef_debug() {
        makepad_error_log::trace!("cef", "favicon urls changed: {:?}", first_url);
    }
    let Some(url) = first_url else {
        *state.favicon_url.lock().unwrap() = String::new();
        *state.favicon.lock().unwrap() = None;
        state.nav_gen.fetch_add(1, Ordering::AcqRel);
        return;
    };
    if *state.favicon_url.lock().unwrap() == url {
        return;
    }
    *state.favicon_url.lock().unwrap() = url.clone();

    if browser.is_null() {
        return;
    }
    let Some(get_host) = (*browser).get_host else {
        return;
    };
    let host = get_host(browser);
    if host.is_null() {
        return;
    }
    if let Some(download_image) = (*host).download_image {
        if let Ok(url) = CefString::new(&runtime.api, &url) {
            let callback = DownloadImageCallback::allocate(state.clone());
            // Our one reference transfers to CEF with the call.
            // Plain image download: the `is_favicon` request path returns no
            // bitmaps in this embedding (no favicon service without a
            // profile), the normal fetch does.
            download_image(
                host,
                &url.value,
                0,
                FAVICON_MAX_SIZE,
                0,
                &mut (*callback).cef_callback,
            );
        }
    }
    release_ref_counted(&mut (*host).base as *mut _);
}

unsafe extern "system" fn download_image_on_finished(
    self_: *mut ffi::cef_download_image_callback_t,
    image_url: *const ffi::cef_string_t,
    http_status_code: c_int,
    image: *mut ffi::cef_image_t,
) {
    if cef_debug() {
        makepad_error_log::trace!(
            "cef",
            "favicon download {} -> http {}",
            cef_string_to_string(image_url),
            http_status_code
        );
    }
    download_image_on_finished_inner(self_, image);
    release_param(image);
}

unsafe fn download_image_on_finished_inner(
    self_: *mut ffi::cef_download_image_callback_t,
    image: *mut ffi::cef_image_t,
) {
    let callback = self_ as *mut DownloadImageCallback;
    let state = &(*callback).state;
    if cef_debug() {
        let empty = if image.is_null() {
            true
        } else {
            (*image).is_empty.map(|f| f(image) != 0).unwrap_or(true)
        };
        makepad_error_log::trace!("cef", "favicon download finished: image null={} empty={}", image.is_null(), empty);
    }
    if image.is_null() {
        return;
    }
    if let Some(is_empty) = (*image).is_empty {
        if is_empty(image) != 0 {
            return;
        }
    }
    let Some(get_as_bitmap) = (*image).get_as_bitmap else {
        return;
    };
    let mut width: c_int = 0;
    let mut height: c_int = 0;
    let bitmap = get_as_bitmap(
        image,
        1.0,
        ffi::CEF_COLOR_TYPE_BGRA_8888,
        ffi::CEF_ALPHA_TYPE_PREMULTIPLIED,
        &mut width,
        &mut height,
    );
    if bitmap.is_null() || width <= 0 || height <= 0 {
        return;
    }
    let expected = width as usize * height as usize * 4;
    let mut bytes = vec![0u8; expected];
    let mut ok = false;
    if let (Some(get_size), Some(get_data)) = ((*bitmap).get_size, (*bitmap).get_data) {
        if get_size(bitmap) >= expected {
            let copied = get_data(bitmap, bytes.as_mut_ptr() as *mut c_void, expected, 0);
            ok = copied == expected;
        }
    }
    release_ref_counted(&mut (*bitmap).base as *mut _);
    if !ok {
        return;
    }
    let pixels = bytes
        .chunks_exact(4)
        .map(|px| u32::from_le_bytes([px[0], px[1], px[2], px[3]]))
        .collect::<Vec<u32>>();
    if cef_debug() {
        makepad_error_log::trace!("cef", "favicon bitmap {}x{}", width, height);
    }
    *state.favicon.lock().unwrap() = Some(Frame {
        width: width as usize,
        height: height as usize,
        pixels,
    });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
}

unsafe extern "system" fn load_on_loading_state_change(
    self_: *mut ffi::cef_load_handler_t,
    browser: *mut ffi::cef_browser_t,
    is_loading: c_int,
    can_go_back: c_int,
    can_go_forward: c_int,
) {
    release_param(browser);
    let handler = self_ as *mut LoadHandler;
    (*handler).state.update_nav(|nav| {
        nav.loading = is_loading != 0;
        nav.can_go_back = can_go_back != 0;
        nav.can_go_forward = can_go_forward != 0;
    });
}

/// CEF calls this after navigation commit. Unlike the display generation,
/// it excludes titles, favicons, failed navigations and same-page history.
unsafe extern "system" fn load_on_load_start(
    self_: *mut ffi::cef_load_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    _transition_type: ffi::cef_transition_type_t,
) {
    let is_main = !frame.is_null() && (*frame).is_main.is_some_and(|is_main| is_main(frame) != 0);
    release_param(frame);
    release_param(browser);
    if is_main {
        let handler = &*(self_ as *mut LoadHandler);
        handler.state.navigation_epoch.fetch_add(1, Ordering::AcqRel);
    }
}

/// Popups (`window.open`, target=_blank) never become native windows here:
/// the request is cancelled and its URL queued for the embedder to open as a
/// tab.
unsafe extern "system" fn life_span_on_before_popup(
    self_: *mut ffi::cef_life_span_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    _popup_id: c_int,
    target_url: *const ffi::cef_string_t,
    _target_frame_name: *const ffi::cef_string_t,
    _target_disposition: ffi::cef_window_open_disposition_t,
    _user_gesture: c_int,
    _popup_features: *const ffi::cef_popup_features_t,
    _window_info: *mut ffi::cef_window_info_t,
    _client: *mut *mut ffi::cef_client_t,
    _settings: *mut ffi::cef_browser_settings_t,
    _extra_info: *mut *mut ffi::cef_dictionary_value_t,
    _no_javascript_access: *mut c_int,
) -> c_int {
    release_param(browser);
    release_param(frame);
    let handler = self_ as *mut LifeSpanHandler;
    let url = cef_string_to_string(target_url);
    if !url.is_empty() {
        let state: &SharedBrowserState = &(*handler).state;
        state.popup_requests.lock().unwrap().push(url);
        state.nav_gen.fetch_add(1, Ordering::AcqRel);
    }
    1
}

impl DisplayHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut DisplayHandler {
        Box::into_raw(Box::new(Self {
            cef_display_handler: ffi::cef_display_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_display_handler_t>(),
                    add_ref: Some(display_add_ref),
                    release: Some(display_release),
                    has_one_ref: Some(display_has_one_ref),
                    has_at_least_one_ref: Some(display_has_at_least_one_ref),
                },
                on_address_change: Some(display_on_address_change),
                on_title_change: Some(display_on_title_change),
                on_favicon_urlchange: Some(display_on_favicon_urlchange),
                on_fullscreen_mode_change: None,
                on_tooltip: None,
                on_status_message: None,
                on_console_message: Some(display_on_console_message),
                on_auto_resize: None,
                on_loading_progress_change: None,
                on_cursor_change: None,
                on_media_access_change: None,
                on_contents_bounds_change: None,
                get_root_window_screen_rect: None,
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl LoadHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut LoadHandler {
        Box::into_raw(Box::new(Self {
            cef_load_handler: ffi::cef_load_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_load_handler_t>(),
                    add_ref: Some(load_add_ref),
                    release: Some(load_release),
                    has_one_ref: Some(load_has_one_ref),
                    has_at_least_one_ref: Some(load_has_at_least_one_ref),
                },
                on_loading_state_change: Some(load_on_loading_state_change),
                on_load_start: Some(load_on_load_start),
                on_load_end: None,
                on_load_error: None,
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl LifeSpanHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut LifeSpanHandler {
        Box::into_raw(Box::new(Self {
            cef_life_span_handler: ffi::cef_life_span_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_life_span_handler_t>(),
                    add_ref: Some(life_span_add_ref),
                    release: Some(life_span_release),
                    has_one_ref: Some(life_span_has_one_ref),
                    has_at_least_one_ref: Some(life_span_has_at_least_one_ref),
                },
                on_before_popup: Some(life_span_on_before_popup),
                on_before_popup_aborted: None,
                on_before_dev_tools_popup: None,
                on_after_created: None,
                do_close: None,
                on_before_close: Some(life_span_on_before_close),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

/// The browser is gone: one fewer for `shutdown` to wait for.
unsafe extern "system" fn life_span_on_before_close(
    _self: *mut ffi::cef_life_span_handler_t,
    browser: *mut ffi::cef_browser_t,
) {
    release_param(browser);
    if let Ok(runtime) = runtime() {
        let mut count = runtime.live_browsers.load(Ordering::Acquire);
        while let Err(now) = runtime.live_browsers.compare_exchange(count, count.saturating_sub(1), Ordering::AcqRel, Ordering::Acquire) {
            count = now;
        }
    }
}

impl CompletionCallback {
    fn allocate(done: Arc<AtomicBool>) -> *mut CompletionCallback {
        Box::into_raw(Box::new(Self {
            cef_callback: ffi::cef_completion_callback_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_completion_callback_t>(),
                    add_ref: Some(completion_add_ref),
                    release: Some(completion_release),
                    has_one_ref: Some(completion_has_one_ref),
                    has_at_least_one_ref: Some(completion_has_at_least_one_ref),
                },
                on_complete: Some(completion_on_complete),
            },
            ref_count: AtomicUsize::new(1),
            done,
        }))
    }
}

unsafe extern "system" fn completion_on_complete(self_: *mut ffi::cef_completion_callback_t) {
    let callback = self_ as *mut CompletionCallback;
    (*callback).done.store(true, Ordering::Release);
}

/// Write the profile out now — its cookies, which Chromium commits in
/// batches half a minute apart and does not commit for a process that
/// simply ends. Call it when the app is told it is shutting down: on macOS
/// the platform terminates the process from inside the event loop, so
/// nothing after `event_loop` (and so [`shutdown`]) ever runs, and a login
/// made in the last half minute of a session would be gone at the next
/// launch. Waits for the store's answer on the loop, bounded; harmless to
/// call more than once or with pages still open.
#[cfg(not(target_os = "macos"))]
pub fn flush_profile() {
    let Ok(runtime) = runtime() else {
        return;
    };
    {
        let state = runtime.state.lock().unwrap();
        if !state.initialized || state.shutting_down {
            return;
        }
    }
    let flushed = flush_cookies(runtime);
    say!("[makepad-cef] profile: cookie store {flushed}");
}

/// The cookie flush itself: asked of the global store, waited for on the
/// loop, bounded so a store that never answers does not hold the process.
#[cfg(not(target_os = "macos"))]
fn flush_cookies(runtime: &Runtime) -> String {
    let done = Arc::new(AtomicBool::new(false));
    unsafe {
        let manager = (runtime.api.cef_cookie_manager_get_global_manager)(ptr::null_mut());
        if manager.is_null() {
            return "not flushed: no global cookie manager".to_string();
        }
        let asked = match (*manager).flush_store {
            Some(flush_store) => {
                let callback = CompletionCallback::allocate(done.clone());
                flush_store(manager, &mut (*callback).cef_callback) != 0
            }
            None => false,
        };
        release_ref_counted(&mut (*manager).base as *mut _);
        if !asked {
            return "not flushed: flush_store refused".to_string();
        }
    }
    let started = Instant::now();
    let deadline = started + std::time::Duration::from_secs(2);
    while !done.load(Ordering::Acquire) && Instant::now() < deadline {
        do_message_loop_work_impl();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if done.load(Ordering::Acquire) {
        format!("flushed in {} ms", started.elapsed().as_millis())
    } else {
        "flush not confirmed within 2 s".to_string()
    }
}

impl DownloadImageCallback {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut DownloadImageCallback {
        Box::into_raw(Box::new(Self {
            cef_callback: ffi::cef_download_image_callback_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_download_image_callback_t>(),
                    add_ref: Some(download_image_add_ref),
                    release: Some(download_image_release),
                    has_one_ref: Some(download_image_has_one_ref),
                    has_at_least_one_ref: Some(download_image_has_at_least_one_ref),
                },
                on_download_image_finished: Some(download_image_on_finished),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

unsafe extern "system" fn render_on_text_selection_changed(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    selected_text: *const ffi::cef_string_t,
    _selected_range: *const ffi::cef_range_t,
) {
    release_param(browser);
    let render = &*(self_ as *mut RenderHandler);
    *render.state.selection.lock().unwrap() = cef_string_to_string(selected_text);
}

unsafe extern "system" fn render_on_virtual_keyboard_requested(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    input_mode: ffi::cef_text_input_mode_t,
) {
    release_param(browser);
    let render = self_ as *mut RenderHandler;
    (*render)
        .state
        .set_editable_focus(input_mode != TEXT_INPUT_MODE_NONE);
}

impl RenderHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut RenderHandler {
        Box::into_raw(Box::new(Self {
            cef_render_handler: ffi::cef_render_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_render_handler_t>(),
                    add_ref: Some(render_add_ref),
                    release: Some(render_release),
                    has_one_ref: Some(render_has_one_ref),
                    has_at_least_one_ref: Some(render_has_at_least_one_ref),
                },
                get_accessibility_handler: None,
                get_root_screen_rect: Some(render_get_root_screen_rect),
                get_view_rect: Some(render_get_view_rect),
                get_screen_point: Some(render_get_screen_point),
                get_screen_info: Some(render_get_screen_info),
                on_popup_show: Some(render_on_popup_show),
                on_popup_size: Some(render_on_popup_size),
                on_paint: Some(render_on_paint),
                on_accelerated_paint: Some(render_on_accelerated_paint),
                get_touch_handle_size: None,
                on_touch_handle_state_changed: None,
                start_dragging: None,
                update_drag_cursor: None,
                on_scroll_offset_changed: None,
                on_ime_composition_range_changed: None,
                on_text_selection_changed: Some(render_on_text_selection_changed),
                on_virtual_keyboard_requested: Some(render_on_virtual_keyboard_requested),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl AudioHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut AudioHandler {
        Box::into_raw(Box::new(Self {
            cef_audio_handler: ffi::cef_audio_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_audio_handler_t>(),
                    add_ref: Some(audio_add_ref),
                    release: Some(audio_release),
                    has_one_ref: Some(audio_has_one_ref),
                    has_at_least_one_ref: Some(audio_has_at_least_one_ref),
                },
                get_audio_parameters: Some(audio_get_parameters),
                on_audio_stream_started: Some(audio_on_stream_started),
                on_audio_stream_packet: Some(audio_on_stream_packet),
                on_audio_stream_stopped: Some(audio_on_stream_stopped),
                on_audio_stream_error: Some(audio_on_stream_error),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl ClientHandler {
    fn allocate(
        render_handler: *mut RenderHandler,
        display_handler: *mut DisplayHandler,
        load_handler: *mut LoadHandler,
        life_span_handler: *mut LifeSpanHandler,
        audio_handler: *mut AudioHandler,
        request_handler: *mut RequestHandler,
    ) -> *mut ClientHandler {
        Box::into_raw(Box::new(Self {
            cef_client: ffi::cef_client_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_client_t>(),
                    add_ref: Some(client_add_ref),
                    release: Some(client_release),
                    has_one_ref: Some(client_has_one_ref),
                    has_at_least_one_ref: Some(client_has_at_least_one_ref),
                },
                get_audio_handler: Some(client_get_audio_handler),
                get_command_handler: Some(client_null_handler),
                get_context_menu_handler: Some(client_null_handler),
                get_dialog_handler: Some(client_null_handler),
                get_display_handler: Some(client_get_display_handler),
                get_download_handler: Some(client_null_handler),
                get_drag_handler: Some(client_null_handler),
                get_find_handler: Some(client_null_handler),
                get_focus_handler: Some(client_null_handler),
                get_frame_handler: Some(client_null_handler),
                get_permission_handler: Some(client_null_handler),
                get_jsdialog_handler: Some(client_get_jsdialog_handler),
                get_keyboard_handler: Some(client_null_handler),
                get_life_span_handler: Some(client_get_life_span_handler),
                get_load_handler: Some(client_get_load_handler),
                get_print_handler: Some(client_null_handler),
                get_render_handler: Some(client_get_render_handler),
                get_request_handler: Some(client_get_request_handler),
                on_process_message_received: None,
            },
            ref_count: AtomicUsize::new(1),
            render_handler,
            display_handler,
            load_handler,
            life_span_handler,
            audio_handler,
            request_handler,
        }))
    }
}

impl BrowserProcessHandler {
    fn allocate() -> *mut BrowserProcessHandler {
        Box::into_raw(Box::new(Self {
            cef_browser_process_handler: ffi::cef_browser_process_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_browser_process_handler_t>(),
                    add_ref: Some(browser_process_add_ref),
                    release: Some(browser_process_release),
                    has_one_ref: Some(browser_process_has_one_ref),
                    has_at_least_one_ref: Some(browser_process_has_at_least_one_ref),
                },
                on_register_custom_preferences: None,
                on_context_initialized: None,
                on_before_child_process_launch: None,
                on_already_running_app_relaunch: Some(browser_process_on_already_running_app_relaunch),
                on_schedule_message_pump_work: Some(browser_process_on_schedule_message_pump_work),
                get_default_client: None,
                get_default_request_context_handler: None,
            },
            ref_count: AtomicUsize::new(1),
        }))
    }
}

impl AppHandler {
    fn allocate() -> *mut AppHandler {
        let browser_process_handler = BrowserProcessHandler::allocate();
        Box::into_raw(Box::new(Self {
            cef_app: ffi::cef_app_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_app_t>(),
                    add_ref: Some(app_add_ref),
                    release: Some(app_release),
                    has_one_ref: Some(app_has_one_ref),
                    has_at_least_one_ref: Some(app_has_at_least_one_ref),
                },
                on_before_command_line_processing: Some(app_on_before_command_line_processing),
                on_register_custom_schemes: None,
                get_resource_bundle_handler: None,
                get_browser_process_handler: Some(app_get_browser_process_handler),
                get_render_process_handler: None,
            },
            ref_count: AtomicUsize::new(1),
            browser_process_handler,
        }))
    }
}

impl Browser {
    /// Select Chromium's native light/dark appearance for this profile.
    /// Offscreen pages also need their media environment updated: they have
    /// no native Chrome window to propagate the profile theme to Blink.
    /// Call on the same UI thread that pumps CEF.
    pub fn set_dark_mode(&mut self, dark: bool) -> Result<()> {
        self.with_host(move |host| unsafe {
            let get = (*host).get_request_context
                .ok_or_else(|| Error::new("CEF request context unavailable"))?;
            let context = get(host);
            if context.is_null() {
                return Err(Error::new("CEF returned a null request context"));
            }
            let result = match (*context).set_chrome_color_scheme {
                Some(set) => {
                    set(context, if dark {ffi::CEF_COLOR_VARIANT_DARK} else {ffi::CEF_COLOR_VARIANT_LIGHT}, 0);
                    Ok(())
                }
                None => Err(Error::new("CEF color scheme API unavailable")),
            };
            release_ref_counted(&mut (*context).base.base as *mut _);
            result?;
            let send = (*host).send_dev_tools_message
                .ok_or_else(|| Error::new("CEF media environment API unavailable"))?;
            // CEF's in-process protocol transport updates the renderer media
            // environment. This opens no tools window, enables no debugger and
            // leaves pages, CSS, navigation history and form state intact.
            static NEXT_APPEARANCE_ID: AtomicU32 = AtomicU32::new(1);
            let id = NEXT_APPEARANCE_ID.fetch_add(1, Ordering::Relaxed);
            let value = if dark {"dark"} else {"light"};
            let message = format!(r#"{{"id":{id},"method":"Emulation.setEmulatedMedia","params":{{"features":[{{"name":"prefers-color-scheme","value":"{value}"}}]}}}}"#);
            if send(host, message.as_ptr().cast(), message.len()) == 0 {
                return Err(Error::new("CEF rejected the page color scheme update"));
            }
            Ok(())
        })
    }

    /// The latest error from queued native work (including browser creation).
    pub fn take_error(&mut self) -> Option<String> {
        self.error.lock().unwrap().take()
    }

    fn with_browser(&self, f: impl FnOnce(*mut ffi::cef_browser_t) -> Result<()> + Send + 'static) -> Result<()> {
        #[cfg(not(target_os = "macos"))]
        {
            let browser = self.browser.load(Ordering::Acquire) as *mut ffi::cef_browser_t;
            if browser.is_null() { return Err(Error::new("browser is closed")); }
            f(browser)
        }
        #[cfg(target_os = "macos")]
        {
            let browser = self.browser.clone();
            let error = self.error.clone();
            on_cef_thread(move || {
                let browser = browser.load(Ordering::Acquire) as *mut ffi::cef_browser_t;
                if !browser.is_null() {
                    if let Err(err) = f(browser) { *error.lock().unwrap() = Some(err.to_string()); }
                }
            })
        }
    }

    fn with_host(&self, f: impl FnOnce(*mut ffi::cef_browser_host_t) -> Result<()> + Send + 'static) -> Result<()> {
        self.with_browser(move |browser| unsafe {
            let host = (*browser).get_host.ok_or_else(|| Error::new("cef_browser_t::get_host missing"))?(browser);
            if host.is_null() { return Err(Error::new("cef_browser_t::get_host returned null")); }
            let result = f(host);
            release_ref_counted(&mut (*host).base as *mut _);
            result
        })
    }

    fn with_focused_frame(&self, f: impl FnOnce(*mut ffi::cef_frame_t) -> Result<()> + Send + 'static) -> Result<()> {
        self.with_frame(true, f)
    }

    fn with_main_frame(&self, f: impl FnOnce(*mut ffi::cef_frame_t) -> Result<()> + Send + 'static) -> Result<()> {
        self.with_frame(false, f)
    }

    fn with_frame(&self, focused: bool, f: impl FnOnce(*mut ffi::cef_frame_t) -> Result<()> + Send + 'static) -> Result<()> {
        self.with_browser(move |browser| unsafe {
            let mut frame = if focused {
                (*browser).get_focused_frame.map_or(ptr::null_mut(), |get| get(browser))
            } else { ptr::null_mut() };
            if frame.is_null() {
                frame = (*browser).get_main_frame.ok_or_else(|| Error::new("cef_browser_t::get_main_frame missing"))?(browser);
            }
            if frame.is_null() { return Err(Error::new("CEF returned a null frame")); }
            let result = f(frame);
            release_ref_counted(&mut (*frame).base as *mut _);
            result
        })
    }

    /// `width`/`height` are the PIXEL size of the surface the page is drawn
    /// into; `scale_factor` is the display scale. CEF works in points: the
    /// view rect it sees is `width/scale x height/scale`, and it paints
    /// `width x height` pixels. Mouse coordinates handed to `send_mouse_*`
    /// are in points as well.
    pub fn new(url: &str, width: usize, height: usize, scale_factor: f32) -> Result<Self> {
        Self::new_with_options(url, width, height, scale_factor, BrowserOptions::default())
    }

    /// [`Self::new`] with a say in how the browser paints.
    pub fn new_with_options(
        url: &str,
        width: usize,
        height: usize,
        scale_factor: f32,
        options: BrowserOptions,
    ) -> Result<Self> {
        Self::new_guarded(url, width, height, scale_factor, options, None)
    }

    /// [`Self::new_with_options`] for a browser that loads only what `guard` admits.
    pub fn new_guarded(
        url: &str,
        width: usize,
        height: usize,
        scale_factor: f32,
        options: BrowserOptions,
        guard: Option<Arc<dyn crate::RequestGuard>>,
    ) -> Result<Self> {
        let state = Arc::new(SharedBrowserState::new(width, height, scale_factor));
        let browser = Arc::new(AtomicUsize::new(0));
        let error = Arc::new(Mutex::new(None));
        let accelerated = accelerated_paint_available() && !options.software_frames;
        let url = url.to_string();
        let native_state = state.clone();
        let native_browser = browser.clone();
        let native_error = error.clone();
        on_cef_thread(move || {
            let state = native_state;
            let result: Result<usize> = (|| {
                ensure_initialized()?;
                let runtime = runtime()?;

                let logical = state.view();
                let render_handler = RenderHandler::allocate(state.clone());
                let display_handler = DisplayHandler::allocate(state.clone());
                let load_handler = LoadHandler::allocate(state.clone());
                let life_span_handler = LifeSpanHandler::allocate(state.clone());
                let audio_handler = AudioHandler::allocate(state.clone());
                let request_handler = guard.map_or(ptr::null_mut(), |guard| RequestHandler::allocate(guard, state.clone()));
                let client = ClientHandler::allocate(
                    render_handler,
                    display_handler,
                    load_handler,
                    life_span_handler,
                    audio_handler,
                    request_handler,
                );

                let url = CefString::new(
                    &runtime.api,
                    if url.is_empty() { "about:blank" } else { &url },
                )?;
                let bounds = ffi::cef_rect_t {
                    x: 0,
                    y: 0,
                    width: logical.width as c_int,
                    height: logical.height as c_int,
                };
                #[cfg(target_os = "macos")]
                let mut window_info = ffi::cef_window_info_t {
                    size: std::mem::size_of::<ffi::cef_window_info_t>(),
                    window_name: ffi::cef_string_t::default(),
                    bounds,
                    hidden: 0,
                    parent_view: ptr::null_mut(),
                    windowless_rendering_enabled: 1,
                    shared_texture_enabled: accelerated as c_int,
                    external_begin_frame_enabled: 0,
                    view: ptr::null_mut(),
                    runtime_style: 0,
                };
                #[cfg(windows)]
                let mut window_info = ffi::cef_window_info_t {
                    size: std::mem::size_of::<ffi::cef_window_info_t>(),
                    ex_style: 0,
                    window_name: ffi::cef_string_t::default(),
                    style: 0,
                    bounds,
                    parent_window: ptr::null_mut(),
                    menu: ptr::null_mut(),
                    windowless_rendering_enabled: 1,
                    shared_texture_enabled: accelerated as c_int,
                    external_begin_frame_enabled: 0,
                    window: ptr::null_mut(),
                    runtime_style: 0,
                };
                #[cfg(target_os = "linux")]
                let mut window_info = ffi::cef_window_info_t {
                    size: std::mem::size_of::<ffi::cef_window_info_t>(),
                    bounds,
                    windowless_rendering_enabled: 1,
                    shared_texture_enabled: accelerated as c_int,
                    ..Default::default()
                };
                let mut browser_settings = ffi::cef_browser_settings_t {
                    size: std::mem::size_of::<ffi::cef_browser_settings_t>(),
                    windowless_frame_rate: 60,
                    // Themed, not black: what the page area shows before the site
                    // has composited anything, and behind area a reflow has not
                    // reached yet.
                    background_color: background_color(),
                    ..Default::default()
                };

                let browser = unsafe {
                    (runtime.api.cef_browser_host_create_browser_sync)(
                        &mut window_info,
                        &mut (*client).cef_client,
                        &url.value,
                        &mut browser_settings,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                };

                if browser.is_null() {
                    unsafe {
                        release_ref_counted(&mut (*client).cef_client.base as *mut _);
                    }
                    return Err(Error::new(
                        "cef_browser_host_create_browser_sync returned null",
                    ));
                }
                runtime.live_browsers.fetch_add(1, Ordering::AcqRel);

                Ok(browser as usize)
            })();
            match result {
                Ok(ptr) => {
                    native_browser.store(ptr, Ordering::Release);
                    #[cfg(target_os = "macos")]
                    if let Ok(runtime) = runtime() {
                        let mut browsers = runtime.browsers.lock().unwrap();
                        browsers.retain(|browser| browser.strong_count() != 0);
                        browsers.push(Arc::downgrade(&native_browser));
                    }
                }
                Err(err) => *native_error.lock().unwrap() = Some(err.to_string()),
            }
        })?;

        #[cfg(not(target_os = "macos"))]
        if let Some(err) = error.lock().unwrap().take() {
            return Err(Error::new(err));
        }
        let mut this = Self {
            browser,
            error,
            state,
            width: 0,
            height: 0,
            scale_factor: 0.0,
            accelerated,
            hidden: false,
            audio: None,
        };
        let _ = this.resize(width, height, scale_factor);
        schedule_pump_work(0);
        Ok(this)
    }

    /// True when this browser was created with `shared_texture_enabled`, i.e.
    /// frames arrive through `on_accelerated_paint` as IOSurfaces.
    pub fn is_accelerated(&self) -> bool {
        self.accelerated
    }

    /// Which path has actually delivered frames so far.
    pub fn render_mode(&self) -> RenderMode {
        let accel = self.state.accel.lock().unwrap().frames;
        let software = self.state.software_frames.load(Ordering::Acquire);
        if accel > 0 {
            RenderMode::Accelerated
        } else if software > 0 {
            RenderMode::Software
        } else {
            RenderMode::None
        }
    }

    pub fn accelerated_stats(&self) -> AcceleratedStats {
        let stats = self.state.accel.lock().unwrap();
        AcceleratedStats {
            frames: stats.frames,
            last_width: stats.last_width,
            last_height: stats.last_height,
            last_format: stats.last_format,
            last_blit_micros: stats.last_blit_micros,
            total_blit_micros: stats.total_blit_micros,
            no_target: stats.drops.no_target.total,
            ring_full: stats.drops.ring_full.total,
            bad_frame: stats.drops.bad_frame.total,
            copy_failed: stats.drops.copy_failed.total,
            target_frames: stats.target_frames,
            last_copy_width: stats.last_copy_width,
            last_copy_height: stats.last_copy_height,
        }
    }

    /// Register the client-owned IOSurface that accelerated paints are copied
    /// into. `handle` is the IOSurface ID from HAL `TextureShared`; the
    /// embedder keeps the HAL texture alive and CEF retains its surface view.
    /// The surface pixel format must be BGRA8.
    ///
    /// The surface may be LARGER than the browser view — the blit fills its
    /// top-left `min(paint, target)` corner and `AcceleratedStats::
    /// last_copy_*` says how much of it holds page pixels. Over-allocating is
    /// how an embedder survives a drag-resize without a new surface (and a
    /// blank frame) at every step. A newly registered surface starts blank:
    /// `target_frames` counts blits into it, so keep showing the previous one
    /// until it is non-zero.
    #[cfg(target_os = "macos")]
    pub fn set_accelerated_target(
        &mut self,
        handle: u64,
        width: usize,
        height: usize,
    ) -> Result<()> {
        let id = u32::try_from(handle).map_err(|_| Error::new("invalid IOSurface ID"))?;
        let iosurface = unsafe { IOSurfaceLookup(id) };
        if iosurface.is_null() {
            return Err(Error::new(
                "the HAL's shared surface is no longer available",
            ));
        }
        let result = (|| {
            if width == 0 || height == 0 {
                let old = self.state.accel_target.lock().unwrap().take();
                drop(old);
                return Ok(());
            }
            let metal = metal_blit().ok_or_else(|| Error::new("no Metal device for CEF blits"))?;
            {
                let current = self.state.accel_target.lock().unwrap();
                if let Some(current) = current.as_ref() {
                    if current.iosurface == iosurface as usize
                        && current.width == width
                        && current.height == height
                    {
                        return Ok(());
                    }
                }
            }
            let texture = unsafe {
                metal_texture_for_iosurface(
                    metal.device(),
                    iosurface,
                    width,
                    height,
                    MTL_PIXEL_FORMAT_BGRA8_UNORM,
                )
            };
            if texture.is_null() {
                return Err(Error::new(format!(
                    "failed to wrap the {width}x{height} target IOSurface in a Metal texture"
                )));
            }
            unsafe {
                CFRetain(iosurface as *const c_void);
            }
            let replacement = Arc::new(AccelTarget {
                iosurface: iosurface as usize,
                texture: texture as usize,
                width,
                height,
            });
            let old = {
                let mut current = self.state.accel_target.lock().unwrap();
                let old = current.replace(replacement);
                let mut stats = self.state.accel.lock().unwrap();
                stats.target_frames = 0;
                stats.last_copy_width = 0;
                stats.last_copy_height = 0;
                old
            };
            drop(old);
            // The page may be idle: ask for a repaint so the new surface fills.
            let _ = self.with_host(move |host| unsafe {
                if let Some(invalidate) = (*host).invalidate {
                    invalidate(host, ffi::PET_VIEW);
                }
                Ok(())
            });
            Ok(())
        })();
        unsafe {
            CFRelease(iosurface as *const c_void);
        }
        result
    }
    /// Send accelerated frames to `sink` (None: back to the target set with
    /// `set_accelerated_target`). See [`crate::FrameSink`].
    pub fn set_frame_sink(&mut self, sink: Option<Arc<dyn crate::FrameSink>>) {
        *self.state.frame_sink.lock().unwrap() = sink;
        #[cfg(target_os = "macos")]
        self.state.sink_targets.lock().unwrap().clear();
        // The page may be idle: ask for a frame for the new sink.
        let _ = self.with_host(move |host| unsafe {
            if let Some(invalidate) = (*host).invalidate {
                invalidate(host, ffi::PET_VIEW);
            }
            Ok(())
        });
    }

    #[cfg(target_os = "macos")]
    pub fn clear_accelerated_target(&mut self) {
        let old = self.state.accel_target.lock().unwrap().take();
        drop(old);
    }

    /// Monotonic count of accelerated frames copied into the target; the
    /// embedder redraws when it changes.
    pub fn accelerated_frame_counter(&self) -> u64 {
        self.state.accel_frames.load(Ordering::Acquire)
    }

    /// Bumps whenever title / url / loading state / favicon / popup queue
    /// change.
    pub fn nav_generation(&self) -> u64 {
        self.state.nav_gen.load(Ordering::Acquire)
    }

    pub fn title(&self) -> String {
        self.state.nav().title
    }

    pub fn url(&self) -> String {
        self.state.nav().url
    }

    pub fn is_loading(&self) -> bool {
        self.state.nav().loading
    }

    pub fn can_go_back(&self) -> bool {
        self.state.nav().can_go_back
    }

    pub fn can_go_forward(&self) -> bool {
        self.state.nav().can_go_forward
    }

    pub fn go_back(&mut self) -> Result<()> {
        self.with_browser(|browser| unsafe {
            if let Some(f) = (*browser).go_back { f(browser); }
            Ok(())
        })
    }
    pub fn go_forward(&mut self) -> Result<()> {
        self.with_browser(|browser| unsafe {
            if let Some(f) = (*browser).go_forward { f(browser); }
            Ok(())
        })
    }
    pub fn reload(&mut self) -> Result<()> {
        self.with_browser(|browser| unsafe {
            if let Some(f) = (*browser).reload { f(browser); }
            Ok(())
        })
    }
    pub fn stop_load(&mut self) -> Result<()> {
        self.with_browser(|browser| unsafe {
            if let Some(f) = (*browser).stop_load { f(browser); }
            Ok(())
        })
    }
    pub fn set_hidden(&mut self, hidden: bool) -> Result<()> {
        if self.hidden == hidden {
            return Ok(());
        }
        self.hidden = hidden;
        self.with_host(move |host| unsafe {
            if let Some(was_hidden) = (*host).was_hidden {
                was_hidden(host, hidden as c_int);
            }
            if !hidden {
                if let Some(invalidate) = (*host).invalidate {
                    invalidate(host, ffi::PET_VIEW);
                }
            }
            Ok(())
        })
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    /// URLs the page asked to open in a new window (cancelled as popups).
    pub fn take_popup_requests(&mut self) -> Vec<String> {
        std::mem::take(&mut *self.state.popup_requests.lock().unwrap())
    }

    /// Addresses that the main frame was to go to and the guard refused.
    pub fn take_refused_navigations(&mut self) -> Vec<String> {
        std::mem::take(&mut *self.state.refused_navigations.lock().unwrap())
    }

    /// The latest favicon bitmap (BGRA8 premultiplied), once per change.
    pub fn take_favicon(&mut self) -> Option<Frame> {
        self.state.favicon.lock().unwrap().take()
    }

    /// Whether Chromium last said a text field holds the page's focus
    /// (`OnVirtualKeyboardRequested`, kept from the render thread). Desktop
    /// OSR often never fires it, so `false` means "not said", not "no
    /// field": key events from the widget are sent as field input either
    /// way (`focus_on_editable_field` in [`Self::send_key_event`]). An
    /// embedder that wants to keep its own single-letter shortcuts off a
    /// page reads this as one more sign, not as the truth.
    pub fn editable_focus(&self) -> bool {
        self.state.editable_focus()
    }

    /// The text the user has selected in the page (in a field or in the
    /// document), empty when nothing is. Chromium reports every selection
    /// the user makes; one a script makes without input is not seen.
    pub fn selected_text(&self) -> String {
        self.state.selection.lock().unwrap().clone()
    }

    /// The page's own Copy command on the focused frame: the page sees its
    /// `copy` event and Chromium writes its clipboard (the system one on
    /// macOS and Windows; on Linux, where the windowless browser runs
    /// without a display server, one private to this process — the
    /// embedder puts [`Self::selected_text`] on the real clipboard).
    pub fn copy_selection(&mut self) -> Result<()> {
        self.with_focused_frame(move |frame| unsafe {
            (*frame).copy.ok_or_else(|| Error::new("cef_frame_t::copy missing"))?(frame);
            Ok(())
        })
    }

    /// The page's own Cut command on the focused frame: as
    /// [`Self::copy_selection`], and an editable selection is removed.
    pub fn cut_selection(&mut self) -> Result<()> {
        self.with_focused_frame(move |frame| unsafe {
            (*frame).cut.ok_or_else(|| Error::new("cef_frame_t::cut missing"))?(frame);
            Ok(())
        })
    }

    /// Delete the focused frame's editable selection without writing to the clipboard.
    pub fn delete_selection(&mut self) -> Result<()> {
        self.with_focused_frame(move |frame| unsafe {
            (*frame).del.ok_or_else(|| Error::new("cef_frame_t::del missing"))?(frame);
            Ok(())
        })
    }

    /// What the page wrote to its console since the last take, oldest
    /// first: `console.log` and its siblings, and the errors Chromium
    /// reports there. The answers to [`Self::evaluate_javascript`] are
    /// taken out first (see [`Self::take_evaluations`]).
    pub fn take_console_messages(&mut self) -> Vec<ConsoleMessage> {
        let mut console = self.state.console.lock().unwrap();
        let (ours, theirs): (Vec<_>, Vec<_>) =
            console.drain(..).partition(|message| message.message.starts_with(EVALUATION_MARK));
        console.extend(ours);
        theirs
    }

    /// Run an expression in the main frame and have its value come back.
    /// The value is JSON (`undefined` reads as `null`; what JSON cannot
    /// carry, such as a DOM node, reads as `{}`), or the exception's text.
    /// Returns the number the answer will carry in
    /// [`Self::take_evaluations`], some pumps later; an expression that
    /// never runs (no document yet) never answers. Statements are not
    /// expressions: wrap them in `(function(){..})()`. Call on the thread
    /// that pumps CEF.
    pub fn evaluate_javascript(&mut self, expression: &str) -> Result<u64> {
        let number = self.state.evaluations.fetch_add(1, Ordering::AcqRel) + 1;
        let code = format!(
            "(function(){{var m=\"\\u0001makepad-cef-evaluation\\u0001{number}:\";try{{var r=(function(){{return ({expression}\n);}})();console.log(m+\"ok:\"+JSON.stringify(r===undefined?null:r));}}catch(e){{console.log(m+\"err:\"+String(e&&e.message||e));}}}})()"
        );
        self.execute_javascript(&code)?;
        Ok(number)
    }

    /// The answers that have come back, oldest first, each under the
    /// number [`Self::evaluate_javascript`] gave out.
    pub fn take_evaluations(&mut self) -> Vec<Evaluation> {
        let mut console = self.state.console.lock().unwrap();
        let mut answers = Vec::new();
        console.retain(|message| {
            let Some(rest) = message.message.strip_prefix(EVALUATION_MARK) else {
                return true;
            };
            let Some((number, rest)) = rest.split_once(':') else {
                return true;
            };
            let Ok(number) = number.parse::<u64>() else {
                return true;
            };
            let result = match rest.split_once(':') {
                Some(("ok", json)) => Ok(json.to_string()),
                Some(("err", text)) => Err(text.to_string()),
                _ => Err(rest.to_string()),
            };
            answers.push(Evaluation { number, result });
            false
        });
        answers
    }

    pub fn resize(&mut self, width: usize, height: usize, scale_factor: f32) -> Result<()> {
        let width = width.max(1);
        let height = height.max(1);
        let scale_factor = scale_factor.max(0.1);
        let scale_changed = (self.scale_factor - scale_factor).abs() >= f32::EPSILON;
        if self.width == width && self.height == height && !scale_changed {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        self.scale_factor = scale_factor;
        self.state.update_view(width, height, scale_factor);

        self.with_host(move |host| unsafe {
            if let Some(notify_screen_info_changed) = (*host).notify_screen_info_changed {
                notify_screen_info_changed(host);
            }
            if let Some(was_resized) = (*host).was_resized {
                was_resized(host);
            }
            if let Some(invalidate) = (*host).invalidate {
                invalidate(host, ffi::PET_VIEW);
            }
            Ok(())
        })
    }

    /// Ask for a genuine repaint of the whole view (`invalidate(PET_VIEW)`):
    /// a still page delivers a fresh paint with its own callback timestamp.
    /// UI thread only; changes nothing about the page.
    pub fn request_repaint(&mut self) -> Result<()> {
        self.with_host(move |host| unsafe {
            if let Some(invalidate) = (*host).invalidate {
                invalidate(host, ffi::PET_VIEW);
            }
            Ok(())
        })
    }

    pub fn set_url(&mut self, url: &str) -> Result<()> {
        let url = if url.is_empty() { "about:blank" } else { url }.to_string();
        self.with_main_frame(move |frame| unsafe {
            let url = CefString::new(&runtime()?.api, &url)?;
            (*frame).load_url.ok_or_else(|| Error::new("cef_frame_t::load_url missing"))?(frame, &url.value);
            Ok(())
        })
    }

    /// Queues JavaScript on the browser's main frame.
    pub fn execute_javascript(&mut self, code: &str) -> Result<()> {
        let code = code.to_string();
        self.with_main_frame(move |frame| unsafe {
            let api = &runtime()?.api;
            let code = CefString::new(api, &code)?;
            let script_url = CefString::new(api, "")?;
            (*frame).execute_java_script.ok_or_else(|| Error::new("cef_frame_t::execute_java_script missing"))?(
                frame, &code.value, &script_url.value, 0);
            Ok(())
        })
    }

    pub fn set_focus(&mut self, focus: bool) -> Result<()> {
        self.with_host(move |host| unsafe {
            (*host)
                .set_focus
                .ok_or_else(|| Error::new("cef_browser_host_t::set_focus missing"))?(
                host,
                focus as c_int,
            );
            Ok(())
        })
    }

    pub fn send_mouse_move(
        &mut self,
        x: i32,
        y: i32,
        modifiers: u32,
        mouse_leave: bool,
    ) -> Result<()> {
        let event = ffi::cef_mouse_event_t { x, y, modifiers };
        self.with_host(move |host| unsafe {
            (*host)
                .send_mouse_move_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_mouse_move_event missing"))?(
                host,
                &event,
                mouse_leave as c_int,
            );
            Ok(())
        })
    }

    /// Tell the page it lost mouse capture: Chromium ends any drag or
    /// pressed-button gesture it was tracking without delivering a mouse-up
    /// (so nothing is clicked). For an embedder that stops routing input to
    /// this browser mid-gesture.
    pub fn send_capture_lost_event(&mut self) -> Result<()> {
        self.with_host(move |host| unsafe {
            (*host)
                .send_capture_lost_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_capture_lost_event missing"))?(host);
            Ok(())
        })
    }

    pub fn send_mouse_click(
        &mut self,
        x: i32,
        y: i32,
        modifiers: u32,
        button: i32,
        mouse_up: bool,
        click_count: i32,
    ) -> Result<()> {
        let event = ffi::cef_mouse_event_t { x, y, modifiers };
        self.with_host(move |host| unsafe {
            (*host)
                .send_mouse_click_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_mouse_click_event missing"))?(
                host,
                &event,
                button,
                mouse_up as c_int,
                click_count,
            );
            Ok(())
        })
    }

    pub fn send_mouse_wheel(
        &mut self,
        x: i32,
        y: i32,
        modifiers: u32,
        delta_x: i32,
        delta_y: i32,
    ) -> Result<()> {
        let event = ffi::cef_mouse_event_t { x, y, modifiers };
        self.with_host(move |host| unsafe {
            (*host)
                .send_mouse_wheel_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_mouse_wheel_event missing"))?(
                host, &event, delta_x, delta_y,
            );
            Ok(())
        })
    }

    pub fn send_key_event(
        &mut self,
        event_type: i32,
        modifiers: u32,
        windows_key_code: i32,
        native_key_code: i32,
        character: u16,
        unmodified_character: u16,
        is_system_key: bool,
    ) -> Result<()> {
        let event = ffi::cef_key_event_t {
            size: std::mem::size_of::<ffi::cef_key_event_t>(),
            type_: event_type,
            modifiers,
            windows_key_code,
            native_key_code,
            is_system_key: is_system_key as c_int,
            character,
            unmodified_character,
            // The widget only sends keys when it has keyboard focus. Treat
            // those as field input so the page's player shortcuts (YouTube
            // L = skip 10s) do not steal letters meant for a text box.
            // CEF's virtual-keyboard callback is also honoured when it fires.
            focus_on_editable_field: 1,
        };
        self.with_host(move |host| unsafe {
            (*host)
                .send_key_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_key_event missing"))?(
                host, &event,
            );
            Ok(())
        })
    }

    pub fn ime_commit_text(&mut self, text: &str) -> Result<()> {
        let text = text.to_string();
        self.with_host(move |host| unsafe {
            let text = CefString::new(&runtime()?.api, &text)?;
            let no_replacement = ffi::cef_range_t { from: u32::MAX, to: u32::MAX };
            (*host).ime_commit_text.ok_or_else(|| Error::new("cef_browser_host_t::ime_commit_text missing"))?(
                host, &text.value, &no_replacement, 0);
            Ok(())
        })
    }
    pub fn enable_audio_capture(&mut self, config: AudioCaptureConfig) {
        if self.audio.is_none() {
            let (events, drain_events) = sync_channel(AUDIO_QUEUE_PACKETS);
            let (recycle, spare) = sync_channel(AUDIO_QUEUE_PACKETS);
            let packet_len = config.frames_per_buffer.clamp(128, 8_192) as usize * 2;
            for _ in 0..AUDIO_POOL_PACKETS {
                let _ = recycle.try_send(Vec::with_capacity(packet_len));
            }
            let tap = AudioTap {
                enabled: AtomicBool::new(false),
                want_sample_rate: AtomicU32::new(0),
                want_channels: AtomicU32::new(0),
                want_frames_per_buffer: AtomicU32::new(0),
                events,
                capture: Mutex::new(AudioCaptureSide { spare, held: None }),
                streaming: AtomicBool::new(false),
                epoch: AtomicU32::new(0),
                navigation_epoch: AtomicU64::new(0),
                sample_rate: AtomicU32::new(0),
                channels: AtomicU32::new(0),
                channel_layout: AtomicU32::new(0),
                frames_per_buffer: AtomicU32::new(0),
                packets: AtomicU64::new(0),
                dropped_packets: AtomicU64::new(0),
                dropped_frames: AtomicU64::new(0),
                pool_misses: AtomicU64::new(0),
            };
            if self.state.audio.set(tap).is_err() {
                return;
            }
            self.audio = Some(AudioDrain {
                events: drain_events,
                recycle,
                streaming: false,
                epoch: 0,
                pending: VecDeque::new(),
            });
        }
        if let Some(tap) = self.state.audio.get() {
            tap.set_config(config);
            tap.enabled.store(true, Ordering::Release);
        }
    }

    /// Stop capturing. The page's next stream plays through the system
    /// device again; one already running stays muted until Chromium stops
    /// it, and its packets are discarded.
    pub fn disable_audio_capture(&mut self) {
        if let Some(tap) = self.state.audio.get() {
            tap.enabled.store(false, Ordering::Release);
        }
    }

    /// The next capture event, or `None` when there is nothing waiting. Never
    /// blocks. Hand every packet back with [`Self::recycle_audio_packet`]
    /// once its samples have been copied out.
    pub fn poll_audio(&mut self) -> Option<AudioEvent> {
        let tap = self.state.audio.get()?;
        let drain = self.audio.as_mut()?;
        loop {
            if let Some(event) = drain.pending.pop_front() {
                return Some(event);
            }
            match drain.events.try_recv() {
                Ok(AudioEvent::Started(format)) => {
                    if !(drain.streaming && drain.epoch == format.epoch) {
                        drain.begin(format);
                    }
                }
                Ok(AudioEvent::Packet(packet)) => {
                    if !(drain.streaming && drain.epoch == packet.epoch) {
                        // Its `Started` found the queue full.
                        drain.begin(AudioFormat {
                            epoch: packet.epoch,
                            channels: packet.channels,
                            ..tap.format()
                        });
                    }
                    drain.pending.push_back(AudioEvent::Packet(packet));
                }
                Ok(AudioEvent::Stopped) => {
                    if drain.streaming {
                        drain.streaming = false;
                        return Some(AudioEvent::Stopped);
                    }
                }
                Ok(event @ AudioEvent::Error(_)) => return Some(event),
                Err(_) => {
                    // A `Stopped` that found the queue full.
                    if drain.streaming
                        && !tap.streaming.load(Ordering::Acquire)
                        && tap.epoch.load(Ordering::Acquire) == drain.epoch
                    {
                        drain.streaming = false;
                        return Some(AudioEvent::Stopped);
                    }
                    return None;
                }
            }
        }
    }

    /// Return a drained packet's buffer to the capture thread.
    pub fn recycle_audio_packet(&mut self, packet: AudioPacket) {
        if let Some(drain) = &self.audio {
            let _ = drain.recycle.try_send(packet.samples);
        }
    }

    pub fn audio_capture_stats(&self) -> AudioCaptureStats {
        let Some(tap) = self.state.audio.get() else {
            return AudioCaptureStats::default();
        };
        AudioCaptureStats {
            enabled: tap.enabled.load(Ordering::Acquire),
            streaming: tap.streaming.load(Ordering::Acquire),
            streams: tap.epoch.load(Ordering::Acquire),
            packets: tap.packets.load(Ordering::Relaxed),
            dropped_packets: tap.dropped_packets.load(Ordering::Relaxed),
            dropped_frames: tap.dropped_frames.load(Ordering::Relaxed),
            pool_misses: tap.pool_misses.load(Ordering::Relaxed),
        }
    }

    pub fn take_frame(&mut self) -> Option<Frame> {
        self.try_take_frame().map(|captured| captured.frame)
    }

    /// Take the latest software paint without waiting for its producer.
    /// `None` also means the publication slot is currently busy; try again
    /// on a later pump. The returned timestamps were sampled in the paint
    /// callback, never at this drain. Must run on the CEF pump thread.
    pub fn try_take_frame(&mut self) -> Option<CapturedFrame> {
        self.state.try_take_frame()
    }

    /// Committed main-frame document epoch, independent of audio restarts
    /// and display-state changes. Zero precedes the first committed load.
    pub fn navigation_epoch(&self) -> u64 {
        self.state.navigation_epoch.load(Ordering::Acquire)
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.disable_audio_capture();
        let browser = self.browser.clone();
        if let Err(err) = on_cef_thread(move || close_browser(&browser)) {
            say!("[makepad-cef] closing browser: {err}");
        }
    }
}
/// Close the native reference exactly once, even if shutdown precedes the proxy's Drop.
fn close_browser(slot: &AtomicUsize) {
    unsafe {
        let browser = slot.swap(0, Ordering::AcqRel) as *mut ffi::cef_browser_t;
        if browser.is_null() {
            return;
        }
        if let Some(get) = (*browser).get_host {
            let host = get(browser);
            if !host.is_null() {
                if let Some(close) = (*host).close_browser {
                    close(host, 1);
                }
                release_ref_counted(&mut (*host).base as *mut _);
            }
        }
        release_ref_counted(&mut (*browser).base as *mut _);
    }
}

/// Ask CEF to persist its cookie store. Its own completion callback signals the result;
/// neither UI thread waits or sleeps. Called only on the CEF UI thread.
#[cfg(target_os = "macos")]
fn request_cookie_flush(runtime: &Runtime) -> Arc<AtomicBool> {
    let done = Arc::new(AtomicBool::new(false));
    unsafe {
        let manager = (runtime.api.cef_cookie_manager_get_global_manager)(ptr::null_mut());
        let asked = if manager.is_null() {
            false
        } else {
            let asked = if let Some(flush) = (*manager).flush_store {
                let callback = CompletionCallback::allocate(done.clone());
                // the callback's one reference passes to CEF with the call (it releases it after
                // `on_complete`); releasing it here as well freed it under CEF -> a call through
                // freed memory in the next pump, the exit segfault with CEF alive
                flush(manager, &mut (*callback).cef_callback) != 0
            } else {
                false
            };
            release_ref_counted(&mut (*manager).base as *mut _);
            asked
        };
        if !asked {
            say!("[makepad-cef] cookie store flush unavailable");
            done.store(true, Ordering::Release);
        }
    }
    done
}

/// Queue a profile flush; CEF commits it while its main-thread pump continues running.
#[cfg(target_os = "macos")]
pub fn flush_profile() {
    let _ = on_cef_thread(|| {
        if let Ok(runtime) = runtime() {
            let state = runtime.state.lock().unwrap();
            let ready = state.initialized && !state.shutting_down;
            drop(state);
            if ready {
                request_cookie_flush(runtime);
            }
        }
    });
}

/// Begin main-thread shutdown. The HAL guard is held until all browsers close and the cookie
/// flush completes, so returning from the app thread cannot strand CEF's callbacks.
#[cfg(target_os = "macos")]
pub fn shutdown() {
    if let Err(err) = on_cef_thread(|| {
        let Ok(runtime) = runtime() else {
            return;
        };
        {
            let mut state = runtime.state.lock().unwrap();
            if !state.initialized || state.shutting_down {
                return;
            }
            state.shutting_down = true;
        }
        let browsers = std::mem::take(&mut *runtime.browsers.lock().unwrap());
        for browser in browsers.into_iter().filter_map(|browser| browser.upgrade()) {
            close_browser(&browser);
        }
        schedule_pump_work(0);
    }) {
        say!("[makepad-cef] shutdown: {err}");
    }
}

#[cfg(target_os = "macos")]
fn advance_shutdown(runtime: &Runtime) {
    let state = runtime.state.lock().unwrap();
    if !state.initialized
        || !state.shutting_down
        || runtime.live_browsers.load(Ordering::Acquire) != 0
    {
        return;
    }
    let flush = state.shutdown_flush.clone();
    drop(state);
    let Some(flush) = flush else {
        let flush = request_cookie_flush(runtime);
        runtime.state.lock().unwrap().shutdown_flush = Some(flush);
        return;
    };
    if !flush.load(Ordering::Acquire) {
        return;
    }
    let app = {
        let mut state = runtime.state.lock().unwrap();
        state.initialized = false;
        std::mem::take(&mut state.app) as *mut AppHandler
    };
    if let Ok(pump) = external_pump() {
        pump.kill_timer();
    }
    unsafe {
        (runtime.api.cef_shutdown)();
        if !app.is_null() {
            release_ref_counted(&mut (*app).cef_app.base as *mut _);
        }
    }
    // Dropping outside the state lock may wake the HAL loop for its final exit.
    let guard = runtime.state.lock().unwrap().main_loop.take();
    drop(guard);
}

pub fn bootstrap() -> Result<BootstrapResult> {
    if let Some(code) = crate::run_helper_if_subprocess() {
        return Ok(BootstrapResult::Exit(code));
    }
    #[cfg(target_os = "macos")]
    return Ok(BootstrapResult::Continue);
    #[cfg(not(target_os = "macos"))]
    {
    let runtime = runtime()?;
    let args = MainArgsStorage::current_process()?;
    let app = AppHandler::allocate();
    let exit_code = unsafe {
        (runtime.api.cef_execute_process)(&args.main_args, &mut (*app).cef_app, ptr::null_mut())
    };
    unsafe {
        release_ref_counted(&mut (*app).cef_app.base as *mut _);
    }
    if exit_code >= 0 {
        Ok(BootstrapResult::Exit(exit_code))
    } else {
        Ok(BootstrapResult::Continue)
    }
    }
}

fn do_message_loop_work_impl() {
    if let Ok(runtime) = runtime() {
        let should_pump = {
            let state = runtime.state.lock().unwrap();
            state.initialized && (cfg!(target_os = "macos") || !state.shutting_down)
        };
        if should_pump {
            unsafe {
                (runtime.api.cef_do_message_loop_work)();
            }
        }
        #[cfg(target_os = "macos")]
        advance_shutdown(runtime);
    }
}

pub fn do_message_loop_work() {
    #[cfg(target_os = "macos")]
    {
        static PENDING: AtomicBool = AtomicBool::new(false);
        if !PENDING.swap(true, Ordering::AcqRel) {
            if on_cef_thread(|| {
                PENDING.store(false, Ordering::Release);
                if let Ok(pump) = external_pump() { pump.perform_message_loop_work(); }
            }).is_err() { PENDING.store(false, Ordering::Release); }
        }
    }
    #[cfg(not(target_os = "macos"))]
    do_message_loop_work_impl();
}

#[cfg(not(target_os = "macos"))]
pub fn shutdown() {
    let Ok(runtime) = runtime() else {
        return;
    };
    {
        let state = runtime.state.lock().unwrap();
        if !state.initialized || state.shutting_down {
            return;
        }
    }
    // Browsers that were dropped have been told to close, and CEF closes
    // them on its own loop: it has to be turned until they are gone, or
    // the shutdown below finds them open and the profile they were using —
    // the cookies of a session, kept in batches — never reaches the disk.
    // Bounded, so a page that will not close does not hold the process.
    let open = runtime.live_browsers.load(Ordering::Acquire);
    let started = Instant::now();
    let deadline = started + std::time::Duration::from_secs(2);
    while runtime.live_browsers.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
        do_message_loop_work_impl();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let left = runtime.live_browsers.load(Ordering::Acquire);
    let closed_ms = started.elapsed().as_millis();
    let flushed = flush_cookies(runtime);
    say!(
        "[makepad-cef] shutdown: {open} browsers open, {left} left after {closed_ms} ms; cookie store {flushed}"
    );
    let mut state = runtime.state.lock().unwrap();
    if !state.initialized || state.shutting_down {
        return;
    }
    state.shutting_down = true;
    unsafe {
        (runtime.api.cef_shutdown)();
    }
    let app = state.app as *mut AppHandler;
    state.app = 0;
    if !app.is_null() {
        unsafe {
            release_ref_counted(&mut (*app).cef_app.base as *mut _);
        }
    }
    state.initialized = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_stall_logs_once_then_rarely() {
        use DropReason::{BadFrame, CopyFailed, NoTarget, RingFull};
        let mut drops = PaintDrops::default();
        let first = drops.drop(RingFull, 0.0).expect("the first full ring must log immediately");
        assert!(first.contains("ring full") && first.contains("since last log=1, total=1"),
            "the first line must identify the full ring and count its first drop: {first}");
        assert!(drops.drop(RingFull, 1.0).is_none(), "a continuing stall must throttle its second drop");
        let other = drops.drop(NoTarget, 4.0).expect("a different reason must log its first drop independently");
        assert!(other.contains("no target") && other.contains("since last log=1, total=1"),
            "the no-target line must report only its own drops: {other}");
        assert!(drops.drop(RingFull, 4.999).is_none(), "the full five seconds must elapse before another line");
        let next = drops.drop(RingFull, 5.0).expect("a full ring must log again exactly five seconds after its line");
        assert!(next.contains("since last log=3, total=4"), "the next line must include every drop since the first: {next}");

        // Delivered frames between these drops do not touch the accounting.
        for now in [6.0, 8.0, 9.999] {
            assert!(drops.drop(RingFull, now).is_none(), "intermittent drops must also throttle at {now}s");
        }
        let next = drops.drop(RingFull, 10.0).expect("intermittent drops must log after another five seconds");
        assert!(next.contains("since last log=4, total=8"), "the interval must reset and the total keep growing: {next}");
        assert!(drops.drop(BadFrame, 10.0).expect("the first bad frame must log").contains("bad frame"),
            "a malformed frame must name its reason");
        assert!(drops.drop(CopyFailed, 10.0).expect("the first copy failure must log").contains("copy failed"),
            "a failed copy must name its reason");
        assert_eq!(drops.to_string(), "drops: no_target=1 ring_full=8 bad_frame=1 copy_failed=1",
            "milestone totals must include the suppressed drops under the right reasons");
    }

    #[cfg(target_os = "macos")]
    struct BundleTestDir(PathBuf);

    #[cfg(target_os = "macos")]
    impl BundleTestDir {
        fn new(name: &str) -> Self {
            let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let path = env::temp_dir().join(format!("makepad-cef-{name}-{}-{nonce}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for BundleTestDir {
        fn drop(&mut self) {
            HELD_BUNDLES.lock().unwrap().retain(|(path, _)| !path.starts_with(&self.0));
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn split_switch_separates_name_and_value_at_the_first_equals() {
        assert_eq!(split_switch("--disable-sync"), ("disable-sync", None));
        assert_eq!(
            split_switch("--gcm-checkin-url=http://127.0.0.1:9/checkin"),
            ("gcm-checkin-url", Some("http://127.0.0.1:9/checkin"))
        );
        assert_eq!(
            split_switch("--disable-features=A,B=c"),
            ("disable-features", Some("A,B=c"))
        );
        assert_eq!(split_switch("bare"), ("bare", None));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn each_build_gets_its_own_bundle_and_only_keyed_ones_are_swept() {
        let a = build_key("/x/target/release/app", 10, 1);
        assert_eq!(a, build_key("/x/target/release/app", 10, 1));
        assert_ne!(a, build_key("/y/copy/app", 10, 1));
        assert_ne!(a, build_key("/x/target/release/app", 11, 1));
        assert_ne!(a, build_key("/x/target/release/app", 10, 2));
        assert!(is_keyed_bundle_name(&format!("makepad-stage-{a:016x}")));
        for unkeyed in ["makepad-stage", "stage-rec1a-047ddc06c0e3", "-0123456789abcdef", "app-0123456789abcdeg"] {
            assert!(!is_keyed_bundle_name(unkeyed), "{unkeyed}");
        }
        // Running from a keyed bundle maps back to that bundle.
        let base = BundleTestDir::new("key");
        let root = base.0.join(format!("app-{a:016x}"));
        let exe = root.join("app.app/Contents/MacOS/app");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert_eq!(synthetic_bundle_root(&base.0, &exe, "app"), root);
    }

    #[cfg(target_os = "macos")]
    fn app_bundle_executables(bundle: &Path) -> Vec<PathBuf> {
        let contents = bundle.join("Contents");
        let mut paths = vec![contents.join("MacOS/app")];
        for (suffix, _) in HELPER_APP_SUFFIXES {
            let name = format!("app Helper{suffix}");
            paths.push(contents.join("Frameworks").join(format!("{name}.app/Contents/MacOS")).join(name));
        }
        paths
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn build_folder_launch_gets_separate_executables_in_a_new_layout() {
        use std::fs;
        use std::os::unix::fs::MetadataExt;

        let temp = BundleTestDir::new("layout");
        let base = temp.0.join("bundles");
        let framework = temp.0.join("distribution");
        fs::create_dir(&framework).unwrap();
        let source = temp.0.join("app");
        fs::write(&source, b"test executable").unwrap();
        fs::File::options().write(true).open(&source).unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)).unwrap();

        // Recreate the previous layout for this exact build, using its unversioned key.
        let metadata = source.metadata().unwrap();
        let time = metadata.modified().unwrap().duration_since(UNIX_EPOCH).unwrap();
        let old_key = source.to_string_lossy().bytes()
            .chain(metadata.len().to_le_bytes())
            .chain(time.as_nanos().to_le_bytes())
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
            });
        let old_root = base.join(format!("app-{old_key:016x}"));
        let old_bundle = old_root.join("app.app");
        let old_paths = app_bundle_executables(&old_bundle);
        for path in &old_paths {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::copy(&source, &old_paths[0]).unwrap();
        fs::File::open(&old_paths[0]).unwrap().set_modified(metadata.modified().unwrap()).unwrap();
        for helper in &old_paths[1..] {
            fs::hard_link(&source, helper).unwrap();
        }

        // An in-bundle launch sees the old root before the layout key is consulted.
        let old_plist = old_bundle.join("Contents/Info.plist");
        fs::write(&old_plist, b"old layout").unwrap();
        let main_inode = old_paths[0].metadata().unwrap().ino();
        let error = ensure_synthetic_app_bundle_in(&base, &framework, &old_paths[0])
            .err().expect("the old hard-linked bundle must refuse an in-bundle launch").to_string();
        assert!(old_paths[1..].iter().any(|helper| error == format!(
            "{} has 5 names; each CEF helper must be its own file (another name can put a build folder in reach of macOS's code checks); delete {} and start again",
            helper.display(), old_root.display()
        )), "unexpected refusal: {error}");
        assert_eq!(old_paths[0].metadata().unwrap().ino(), main_inode);
        for helper in &old_paths[1..] {
            assert_eq!(helper.metadata().unwrap().ino(), metadata.ino(), "old helper was replaced");
        }
        assert_eq!(fs::read(old_plist).unwrap(), b"old layout", "old plist was rewritten");
        assert!(!old_root.join(SYNTHETIC_BUNDLE_LOCK).exists(), "refusal created a bundle lock");

        let bundle = ensure_synthetic_app_bundle_in(&base, &framework, &source).unwrap();
        assert_ne!(bundle.bundle_dir, old_bundle, "a new launch must skip the hard-linked layout");
        assert_eq!(source.metadata().unwrap().nlink(), 5, "the old helper links survive the new build");
        let paths = app_bundle_executables(&bundle.bundle_dir);
        let mut inodes = std::collections::HashSet::from([metadata.ino()]);
        for path in &paths {
            let file = fs::symlink_metadata(path).unwrap();
            assert!(file.is_file(), "expected a regular executable at {}", path.display());
            assert_eq!(file.nlink(), 1, "multiple names for {}", path.display());
            assert!(inodes.insert(file.ino()), "shared executable at {}", path.display());
        }
        assert_eq!(inodes.len(), 6, "the source and five bundled executables each have an inode");

        // Hold each inode open so a replacement cannot recycle its number during the test.
        let original: Vec<_> = paths.iter().map(|path| fs::File::open(path).unwrap()).collect();
        let warm = ensure_synthetic_app_bundle_in(&base, &framework, &source).unwrap();
        assert_eq!(warm.bundle_dir, bundle.bundle_dir);
        for (path, original) in paths.iter().zip(original) {
            assert_eq!(path.metadata().unwrap().ino(), original.metadata().unwrap().ino(),
                "warm launch replaced {}", path.display());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launch_refuses_loose_plists_except_inside_the_executables_app() {
        use std::fs;
        let temp = BundleTestDir::new("plist");
        let exe = temp.0.join("build/release/app");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let refusal = |plist: &Path| format!(
            "{} makes this build folder an unsigned app bundle (older Makepad builds wrote it); delete that file",
            plist.display()
        );
        for dir in exe.parent().unwrap().ancestors().take(2) {
            let plist = dir.join("Info.plist");
            fs::write(&plist, []).unwrap();
            assert_eq!(check_executable_plists(&exe).unwrap_err().to_string(), refusal(&plist));
            fs::remove_file(plist).unwrap();
        }

        let contents = temp.0.join("app.app/Contents");
        let bundled_exe = contents.join("MacOS/app");
        fs::create_dir_all(bundled_exe.parent().unwrap()).unwrap();
        fs::write(contents.join("Info.plist"), []).unwrap();
        check_executable_plists(&bundled_exe).expect("the app's own plist is allowed");
        let loose = temp.0.join("Info.plist");
        fs::write(&loose, []).unwrap();
        assert_eq!(check_executable_plists(&bundled_exe).unwrap_err().to_string(), refusal(&loose));

        let root = temp.0.join("bundles/build");
        let bundle = root.join("app.app");
        fs::create_dir_all(&bundle).unwrap();
        assert_eq!(check_helper_bundle(&root, &bundle).unwrap_err().to_string(), refusal(&loose));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn helper_bundle_walk_counts_files_and_skips_the_linked_distribution() {
        use std::fs;
        let temp = BundleTestDir::new("walk");
        let root = temp.0.join("build");
        let bundle = root.join("app.app");
        let resources = bundle.join("Contents/Resources");
        let dist = temp.0.join("distribution");
        fs::create_dir_all(&resources).unwrap();
        fs::create_dir(&dist).unwrap();
        fs::write(dist.join("library"), b"outside").unwrap();
        symlink(&dist, bundle.join("framework")).unwrap();
        let resource = resources.join("data");
        fs::write(&resource, b"data").unwrap();
        fs::write(bundle.join("Contents/PkgInfo"), b"APPL????").unwrap();
        assert_eq!(check_helper_bundle(&root, &bundle).unwrap(), (2, 12));
        fs::hard_link(&resource, dist.join("second-name")).unwrap();
        let error = check_helper_bundle(&root, &bundle).unwrap_err().to_string();
        assert_eq!(error, format!(
            "{} has 2 names; each CEF helper must be its own file (another name can put a build folder in reach of macOS's code checks); delete {} and start again",
            resource.display(), root.display()
        ));
    }

    #[test]
    fn a_claimed_profile_is_not_claimed_again() {
        let dir = env::temp_dir().join(format!("makepad-cef-claim-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(claim_profile(&dir));
        // A second claim (another open of the lock, as another process
        // would make) is refused while the first is held.
        assert!(!claim_profile(&dir));
        let _ = std::fs::remove_file(dir.join("MakepadProfileLock"));
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn chromium_switches_keep_the_renderer_off_the_network() {
        let switches = chromium_switches();
        for expected in [
            "--disable-background-networking",
            "--disable-sync",
            "--disable-component-update",
            "--gcm-mcs-endpoint=127.0.0.1:9",
        ] {
            assert!(switches.iter().any(|s| s == expected), "missing {expected}");
        }
        // Every entry is a well-formed `--switch[=value]`.
        for switch in &switches {
            assert!(switch.starts_with("--"), "{switch}");
            let (name, _) = split_switch(switch);
            assert!(!name.is_empty() && !name.contains('='), "{switch}");
        }
        // The ANGLE backend is a switch exactly when one is configured.
        let angle = switches.iter().filter(|s| s.starts_with("--use-angle=")).count();
        assert_eq!(angle, usize::from(use_angle_backend().is_some()));
    }

    #[test]
    fn chromium_switches_honor_makepad_mute() {
        assert!(chromium_switches_with_mute(true).iter().any(|s| s == "--mute-audio"));
        assert!(!chromium_switches_with_mute(false).iter().any(|s| s == "--mute-audio"));
    }

    #[test]
    fn link_tree_places_every_file_and_is_idempotent() {
        let root = env::temp_dir().join(format!("makepad-cef-link-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("Resources");
        let target = root.join("Release");
        std::fs::create_dir_all(source.join("locales")).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(source.join("icudtl.dat"), b"icu").unwrap();
        std::fs::write(source.join("locales").join("en-US.pak"), b"en").unwrap();
        std::fs::write(target.join("libcef.dll"), b"dll").unwrap();

        link_tree(&source, &target).unwrap();
        assert_eq!(std::fs::read(target.join("icudtl.dat")).unwrap(), b"icu");
        assert_eq!(
            std::fs::read(target.join("locales").join("en-US.pak")).unwrap(),
            b"en"
        );
        assert_eq!(std::fs::read(target.join("libcef.dll")).unwrap(), b"dll");

        // A second walk changes nothing and touches nothing already there.
        std::fs::write(target.join("icudtl.dat"), b"kept").unwrap();
        link_tree(&source, &target).unwrap();
        assert_eq!(std::fs::read(target.join("icudtl.dat")).unwrap(), b"kept");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn api_version_is_pinned_to_the_ffi_layout() {
        // `ffi.rs` is the 138 layout; a newer libcef serves it when asked.
        assert_eq!(CEF_API_VERSION, 13800);
    }
}
