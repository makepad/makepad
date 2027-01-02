//! makepad-hal: the interface right below Cx.
//!
//! Cx writes a [`CmdWriter`] (fire-and-forget commands, FramePackets inside) and submits it once
//! per loop turn; the HAL answers only through events ([`EventQueue`] -> [`EventReader`]). Ids are
//! chosen by Cx, the HAL keys its tables by (session, kind, index) and checks generations
//! ([`session`]). Synchronous entries cross the boundary as `#[relax_api]` ops, including
//! [`hal_open`], [`hal_submit`], [`hal_pump`], [`hal_wake`], [`expect_main_loop`],
//! [`run_main_loop`], [`stop_main_loop`], [`hal_close_all`] and [`hal_before_exit`]. OS nested loops
//! block the main thread only, where the HAL runs; the sessions go on, so no call into the app
//! is needed. Types are in [`types`], the command and event tables in [`cmds`] and [`events`],
//! the GPU ledger in [`ledger`]. This crate ships the headless backend; the platform backends
//! come with their phases.

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

/// The HAL's maps of objects, keyed by small ids ((session, index) pairs, string ids): hashed
/// with the in-tree FxHash. The per-draw path looks textures, buffers and pipelines up in them
/// many times a frame, where std's SipHash was ~4% of the main thread's encode samples.
pub type FastMap<K, V> = std::collections::HashMap<K, V, fxhash::FxBuildHasher>;

pub(crate) mod backend;
/// The Android backend's items the platform crate and the Android host use.
#[cfg(target_os = "android")]
pub mod android {
    pub use crate::backend::android::{
        assets, inject, media::AUDIO_BLOCK_FRAMES, performance_hint::PerformanceHint, register_natives, socket, standalone,
        system_property,
    };
}
/// The Linux backend's media items the platform crate and the camera example use.
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub mod linux {
    pub use crate::backend::linux::media::{capture_surface, v4l2_camera, AUDIO_BLOCK_FRAMES};
}
/// A click on a native media layer (macOS remote control).
#[cfg(target_os = "macos")]
pub use backend::apple::media::native_click;
/// Compiles MSL on the Metal device, as the HAL builds pipelines (shader tests).
#[cfg(target_vendor = "apple")]
pub use backend::apple::metal::compile_msl;
/// The HAL's own integration tests: a lost device, and a texture's byte size.
pub use backend::exec::{device_lost, texture_bytes};
/// One-shot first-window-frame notification for the headless HAL backend.
pub use backend::headless::{clear_headless_first_frame_callback, on_headless_first_frame_callback};
pub use backend::WindowRead;
pub use backend::ahead::PipelinesAhead;
/// What a backend made outside this crate implements and uses ([`Hal::register_backend`]): the
/// backend's trait, the executor that walks a session's commands into [`exec::Gpu`] calls, and
/// the signal that makes one session's pump look. Named only where the backend is outside the
/// crate (MakepadOS): everywhere else the executor stays the crate's own, as the JIT's
/// provided-crate check requires of code that reaches the session table and the font service.
#[cfg(makepad_os)]
pub use backend::{exec, Backend, Pixels};
pub use doorbell::{Doorbell, SessionBells};
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub mod dmabuf;
/// Shared textures outside any session on Windows (frame rings): a producer's copy or upload
/// into a slot a host shared, a slot read back.
#[cfg(windows)]
pub use backend::windows::d3d11::share_copy as shared_texture;
pub mod spirv;
pub mod hlsl;
pub mod glsl;
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub mod gl_interop;
pub mod automation;
pub mod buffers;
pub mod call_scope;
pub mod completion;
pub mod doorbell;
pub mod confine;
pub mod desktop_capture;
pub mod clock;
#[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
mod xr_carry;
pub mod xr_layers;
pub mod fake_camera;
pub mod clipboard;
pub mod drag_promise;
pub mod direct;
pub mod display_profiles;
pub mod user_input;
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub mod wide_desktop;
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub mod wm_socket;
/// Descriptor I/O over Unix sockets: hosted clients and hosts, and frame rings (app_host).
#[cfg(all(target_os = "linux", not(makepad_os)))]
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod linux_ipc;
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub mod hosted_ipc;
/// The native-layer bridge used by process-hosted Cx; the WM HAL shell uses it directly.
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub use backend::linux::wm::native as hosted_native;
/// The WM connection kept across an exec of a WM-hosted process (a restart into a rebuilt
/// makepad): the next image resumes on it as the same client and window.
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub use backend::linux::wm::{prepare_exec as wm_prepare_exec, undo_exec as wm_undo_exec};
pub mod cmds;
#[cfg(test)]
mod cmd_tests;
pub mod compute;
pub mod codec;
pub mod events;
#[cfg(any(windows, target_os = "macos", all(target_os = "linux", not(makepad_os))))]
pub(crate) mod fnv;
pub mod font;
pub mod ledger;
pub mod lease;
pub use lease::hal_lease_release;
pub mod gpu_limits;
#[cfg(not(target_arch = "wasm32"))]
pub mod gpu_prof;
pub mod gpu_pressure;
pub mod h264_bits;
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub mod stream_encode;
#[cfg(not(target_arch = "wasm32"))]
pub mod stream_decode;
pub mod stream_pack;
pub mod xr_remote;
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub mod frame_tap;
#[cfg(not(target_arch = "wasm32"))]
pub mod framecap;
#[cfg(not(target_arch = "wasm32"))]
pub mod inspect;
pub mod a11y;
pub mod media;
#[cfg(any(makepad_os, test))]
pub mod audio_host;
#[cfg(any(makepad_os, test))]
pub mod game_host;
pub mod native_layer;
pub mod profile;
pub mod threadcpu;
pub mod board;
pub mod session;
pub mod sources;
pub(crate) mod table;
pub mod types;
pub mod window_controls;
pub use window_controls::{host_caption, host_window_controls, HostCaption, WindowControls};
pub mod window_size;
pub use window_size::window_pixels;

#[cfg(target_vendor = "apple")]
pub use backend::apple::media::{can_play_type, video_h264_probe};
/// What a macOS process hands to the image it execs into so its window keeps its place in the
/// stacking and its focus (the exec restart).
#[cfg(target_os = "macos")]
pub use backend::apple::appkit::restack_handover;
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub use backend::linux::media::can_play_type;
#[cfg(target_os = "android")]
pub use backend::android::media::can_play_type;
#[cfg(windows)]
pub use backend::windows::media::can_play_type;
pub use buffers::{CmdWriter, EventQueue, EventReader, EventStore};
pub use cmds::{cmd_tag, HalCmd};
pub use events::{event_tag, HalEvent};
pub use session::World;
pub use types::*;

// Options JIT code reaches in this crate's unmarked items; the binding refuses a tagged Option with no entry.
relax_api::option_layouts! {
    DrawExt,
    RenderStateDesc,
    #[cfg(windows)]
    (),
    #[cfg(target_os = "android")]
    (*mut core::ffi::c_void, *mut core::ffi::c_void),
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    (*mut backend::linux::media::gstreamer_sys::GstElement, *mut backend::linux::media::gstreamer_sys::GstElement),
    #[cfg(all(target_os = "ios", target_arch = "aarch64"))]
    (*mut u8, usize),
    ([u32; 2], [u32; 2], [i32; 2]),
    #[cfg(target_os = "android")]
    ([u32; 2], f32),
    #[cfg(target_os = "android")]
    ([types::XrController; 2], [types::XrHand; 2]),
    (f32, f32),
    #[cfg(windows)]
    (f64, f64),
    (f64, f64, f64),
    (f64, u64, f64),
    (i32, i32, u32, u32),
    #[cfg(target_vendor = "apple")]
    (makepad_apple_sys::CVPixelBufferRef, makepad_apple_sys::CVMetalTextureRef),
    #[cfg(target_vendor = "apple")]
    (makepad_apple_sys::ObjcId, u64),
    #[cfg(target_vendor = "apple")]
    (makepad_apple_sys::ObjcId, usize),
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    (makepad_vulkan::vk::Buffer, makepad_vulkan::vk::DeviceMemory, *mut u8, u64),
    (types::Id, [f32; 4]),
    (types::Id, types::Id),
    #[cfg(target_vendor = "apple")]
    (types::Id, makepad_apple_sys::ObjcId),
    #[cfg(target_os = "android")]
    (types::XrHand, i64),
    (u16, u32, u32),
    #[cfg(target_os = "android")]
    (u32, [f32; 7]),
    (u32, types::Id),
    (u32, types::Id, u64),
    #[cfg(any(windows, target_os = "android"))]
    (u32, u32),
    (u32, u32, f64),
    (u32, u32, u32),
    #[cfg(windows)]
    (u32, u32, u32, u32),
    (u32, u32, u64),
    (u32, u64),
    (u64, f64, usize, usize),
    (u64, makepad_a11y::NodeId),
    #[cfg(windows)]
    (u64, u32),
    (u64, u64),
    (u64, u64, makepad_a11y::NodeId),
    #[cfg(windows)]
    (u64, u64, u64),
    #[cfg(target_os = "android")]
    (usize, i64),
    (usize, u32),
    (usize, u32, i32),
    (usize, u64),
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    *mut backend::linux::media::pulse_sys::pa_threaded_mainloop,
    #[cfg(target_os = "android")]
    [f32; 2],
    [f32; 3],
    #[cfg(windows)]
    [f32; 4],
    [f32; 5],
    #[cfg(target_os = "ios")]
    [f64; 10],
    [f64; 12],
    [f64; 2],
    [i32; 2],
    #[cfg(windows)]
    [i32; 3],
    [i32; 4],
    #[cfg(target_vendor = "apple")]
    [makepad_apple_sys::ObjcId; 3],
    [u32; 2],
    [u32; 3],
    [u32; 4],
    #[cfg(all(target_os = "ios", target_arch = "aarch64"))]
    backend::apple::media::ar::Picture,
    #[cfg(all(target_os = "ios", target_arch = "aarch64"))]
    backend::apple::media::ar::Rows,
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    backend::gl::surface::Display,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    backend::vulkan::share::OpaqueMemory,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    backend::vulkan::share::copy::Layout,
    lease::Held,
    makepad_a11y::NodeId,
    makepad_a11y::Rect,
    #[cfg(target_vendor = "apple")]
    makepad_apple_sys::IOSurfaceRef,
    #[cfg(target_vendor = "apple")]
    makepad_apple_sys::ObjcId,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    makepad_studio_protocol::PresentableDraw,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    makepad_studio_protocol::shared_framebuf::LinuxVulkanSharedImage,
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    makepad_vulkan::vk::DisplayPlaneAlphaFlagsKHR,
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    makepad_vulkan::vk::Extent2D,
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    makepad_vulkan::vk::Format,
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    makepad_vulkan::vk::ImageView,
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    makepad_vulkan::vk::QueryPool,
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    makepad_vulkan::vk::Sampler,
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    makepad_vulkan::vk::Semaphore,
    #[cfg(windows)]
    makepad_windows_sys::Win32::Foundation::HANDLE,
    #[cfg(windows)]
    makepad_windows_sys::Win32::Foundation::HGLOBAL,
    #[cfg(windows)]
    makepad_windows_sys::Win32::Foundation::HWND,
    #[cfg(windows)]
    makepad_windows_sys::Win32::Foundation::LRESULT,
    #[cfg(windows)]
    makepad_windows_sys::Win32::Foundation::POINT,
    #[cfg(windows)]
    makepad_windows_sys::Win32::Foundation::RECT,
    #[cfg(windows)]
    makepad_windows_sys::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE,
    #[cfg(windows)]
    makepad_windows_sys::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    #[cfg(windows)]
    makepad_windows_sys::Win32::Graphics::Dxgi::DXGI_FRAME_STATISTICS,
    #[cfg(windows)]
    makepad_windows_sys::Win32::System::Threading::AVRT_TASK_HANDLE,
    #[cfg(windows)]
    makepad_windows_sys::Win32::UI::Input::Ime::HIMC,
    #[cfg(windows)]
    makepad_windows_sys::Win32::UI::WindowsAndMessaging::HCURSOR,
    #[cfg(windows)]
    makepad_windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    session::Embedded,
    session::LentRef,
    types::HalInfo,
    types::Id,
    #[cfg(target_os = "android")]
    types::Layer,
    types::Range,
    types::RawEvent,
    #[cfg(target_os = "android")]
    types::XrDepth,
    #[cfg(target_os = "android")]
    types::XrFrame,
    #[cfg(target_os = "android")]
    types::XrHand,
    #[cfg(target_os = "android")]
    types::XrHeadAt,
    types::XrPose,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    wide_desktop::SliceRect,
    window_controls::HostCaption,
    window_controls::HostedAppFrame,
    window_controls::HostedResize,
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    wm_socket::Versions,
}

#[cfg(not(makepad_os))]
use backend::Backend;
use backend::headless::Headless;
use relax_api::relax_api;
use std::collections::HashMap;
use std::panic::Location;
use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

pub use board::{session_state, LiveCounts, SessionView, WindowView};
pub use session::{AppCaption, CAPTION_BADGE_ROOM, CloseAs, DomainLaunch, ExecRecord};

/// The loader's reader of the files its run serves from virtual folders (an overlay lease's
/// sources, a git run): the program names such a file, but there is none on disk. None: the
/// path is not virtual.
pub type VirtualRead = fn(&str) -> Option<std::io::Result<Vec<u8>>>;
static VIRTUAL_READ: OnceLock<VirtualRead> = OnceLock::new();

/// Set once, by the loader, before a session opens fonts or loads an automation script.
#[relax_api::relax_api(loader = "the runner sets the reader of its virtual files: JIT code has no use for it")]
pub fn set_virtual_reader(read: VirtualRead) {
    let _ = VIRTUAL_READ.set(read);
}

/// A file the run serves from a virtual folder; None: it is on disk.
pub(crate) fn read_virtual(path: &str) -> Option<std::io::Result<Vec<u8>>> {
    VIRTUAL_READ.get().and_then(|read| read(path))
}

/// What the relax host provides so a privileged session can start, stop and relaunch apps
/// (`DomainStart` / `DomainStop` / `DomainRelaunch`): host-native code, registered with
/// [`Hal::set_domain_host`]. Called outside the HAL's lock, on the thread that submitted the
/// command, so an implementation may call back into the HAL. A started app opens its session with
/// `OpenReq { parent: launch.parent, app_key: launch.app_key, .. }`; a relaunch first stops the
/// old app (asked to quit with `stop(domain, QUIT)`, and its session is freed before
/// `relaunch`) and then starts the new one the same way. `stop`
/// with `KILL` is called after the session is freed (the app hears one quit request on its next pump)
/// may leave a retiring run alive; `can_reuse_domain` then requires a fresh session id.
/// Progress and crashes are reported with [`Hal::report_domain`].
pub trait DomainHost: Send + Sync {
    fn start(&self, launch: DomainLaunch) -> Result<(), String>;
    /// `domain_stop::QUIT` (the app was asked to quit) or `KILL` (its session is already freed).
    fn stop(&self, domain: u32, mode: u32);
    /// Synchronous hosts have already joined in `stop`. An asynchronous host
    /// returns false until every thread and callback of the old run is gone.
    fn can_reuse_domain(&self, _domain: u32) -> bool { true }
    /// Preserve host-owned presentation/state when a relaunch needs a fresh id.
    fn domain_replaced(&self, _previous: u32, _replacement: u32) {}
    fn relaunch(&self, launch: DomainLaunch) -> Result<(), String>;
}

/// What the host grants a session at creation; never claimable from a command or from JIT code.
#[derive(Clone, Copy, Debug, Default)]
pub struct Caps {
    /// may use the domain control commands
    pub privileged: bool,
}

struct State {
    world: World,
    /// THE backend: created by the first open that names one, kept for the life of the Hal so
    /// the device and the host-lent windows outlive app sessions
    backend: Option<(u32, Box<dyn Backend>)>,
    /// how many times a backend instance was created (stays 1 across relaunches)
    backend_inits: u32,
    /// `before_exit` ran: the process is ending, no backend is made again
    exited: bool,
    /// the adapters as the board shows them, and when they are read again (None: at the release)
    inventory: Arc<[HalInfo]>,
    inventory_due: Option<std::time::Instant>,
}

/// How long the board shows the adapters it has before a release reads them again: a device can
/// become ready, or its memory change, without a call that says so.
const INVENTORY_AGE: Duration = Duration::from_secs(1);

/// How long [`Hal::window_pixels`] waits for a renderer that does not answer: past any frame, and
/// a capture of a GPU that hangs still ends.
const WINDOW_READ_LIMIT: Duration = Duration::from_secs(10);

impl State {
    /// Puts what changed on the board, as the state is let go at `now`.
    fn publish(&mut self, board: &board::Board, now: std::time::Instant) {
        self.world.publish_views(board);
        if self.inventory_due.is_some_and(|due| now < due) { return; }
        let infos = self.backend.as_ref().map_or_else(Vec::new, |(_, b)| b.adapter_infos());
        if self.inventory[..] != infos[..] {
            let infos: Arc<[HalInfo]> = infos.into();
            if !board.set_inventory(&infos) { return; }
            self.inventory = infos;
        }
        self.inventory_due = Some(now + INVENTORY_AGE);
    }
}

/// What a thread that must not wait for the HAL tells it ([`Hal::post`]).
pub enum HostMsg {
    /// a domain's progress, or its result, which closes its session
    Report { domain: u32, state: u32, phase: u32, pct: f32, msg: String },
    /// an event for a session, as if the window system had delivered it
    Input { session: u32, event: RawEvent },
    /// input a host driver has for one of the session's windows, with the event's bytes (a text's):
    /// nothing when the window is gone
    WindowInput { session: u32, event: RawEvent, payload: Vec<u8> },
    /// the session is over ([`Hal::close`])
    Close(u32),
    /// the audio host's list of devices changed: every session hears the new one
    #[cfg(any(makepad_os, test))]
    AudioDevices,
}

/// Who has something to pick up: one blocking queue per session, plus the all-sessions wake.
#[derive(Default)]
struct Signal {
    /// bumped by anything an `await_*` waits for
    epoch: u64,
    /// bumped when every session's pump must look again (global wake, clock change)
    all: u64,
    /// per session: its queue got an event or it was woken (never reset: a pump compares it)
    per: HashMap<u32, u64>,
    /// `hal_wake` count, and `wake_session` count per session
    wake_all: u64,
    wake_one: HashMap<u32, u64>,
    /// the wake counts each session's pump has turned into a `Wake` event
    taken: HashMap<u32, (u64, u64)>,
    /// each session's pump blocks on its own condvar: news for one session wakes that pump alone
    cvs: HashMap<u32, Arc<Condvar>>,
    /// what each session's pump did, by cause (`hal pump`)
    counts: HashMap<u32, PumpCounts>,
    /// the sessions whose pump found the state held and waits for its release ([`Hal::try_state`])
    contended: Vec<u32>,
    /// per session: releases of the state its pump found held (never reset: a pump compares it)
    released: HashMap<u32, u64>,
    /// each session's published events, which its pump takes while the state is held by another
    /// call ([`session::Session::published`])
    published: HashMap<u32, Arc<board::Published>>,
}

/// One session's pump loop, counted: every turn steps the backend under the state lock, so an
/// idle system must show none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PumpCounts {
    /// `hal_pump` calls
    pub calls: u64,
    /// loop turns (each steps the backend under the state lock)
    pub turns: u64,
    /// calls that returned events
    pub delivered: u64,
    /// blocked waits that ended because of: events for this session, a wake (`hal_wake` or
    /// `wake_session`), every pump asked to look (window system news, clock, font glyphs),
    /// the timeout (a due timer, the deadline)
    pub by_event: u64,
    pub by_wake: u64,
    pub by_all: u64,
    pub by_timeout: u64,
    /// calls' looks that found the state held by another session's call (no turn: nothing
    /// stepped): they delivered the session's published events or waited for the release,
    /// never for the call itself
    pub contended: u64,
}

/// The counters a pump compares across its wait.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Ticks {
    all: u64,
    per: u64,
    wake_all: u64,
    wake_one: u64,
    released: u64,
}

impl Signal {
    fn ticks(&self, sid: u32) -> Ticks {
        Ticks {
            all: self.all,
            per: self.per.get(&sid).copied().unwrap_or(0),
            wake_all: self.wake_all,
            wake_one: self.wake_one.get(&sid).copied().unwrap_or(0),
            released: self.released.get(&sid).copied().unwrap_or(0),
        }
    }

    /// The condvar `sid`'s pump blocks on.
    fn cv(&mut self, sid: u32) -> Arc<Condvar> {
        self.cvs.entry(sid).or_default().clone()
    }

    /// Whether a wake arrived for `sid` since its pump last asked.
    fn take_wake(&mut self, sid: u32) -> bool {
        let now = (self.wake_all, self.wake_one.get(&sid).copied().unwrap_or(0));
        let seen = self.taken.entry(sid).or_insert((0, 0));
        let woken = *seen != now;
        *seen = now;
        woken
    }

    /// A new session starts with the wakes before it already seen.
    fn start(&mut self, sid: u32) {
        let now = (self.wake_all, self.wake_one.get(&sid).copied().unwrap_or(0));
        self.taken.insert(sid, now);
    }

    /// The session is gone: a pump still blocked for it looks once more (and hears its end).
    fn forget(&mut self, sid: u32) {
        *self.per.entry(sid).or_default() += 1;
        if let Some(cv) = self.cvs.remove(&sid) {
            cv.notify_all();
        }
        self.wake_one.remove(&sid);
        self.taken.remove(&sid);
        self.counts.remove(&sid);
        self.published.remove(&sid);
        self.contended.retain(|&id| id != sid);
        self.released.remove(&sid);
    }
}

/// The wake signal and what waits on it; backends hold a handle to wake the pump from their
/// own threads.
#[derive(Default)]
struct Sig {
    signal: Mutex<Signal>,
    /// the host's `await_*` waits (on `epoch`); pumps wait on their session's own condvar
    cv: Condvar,
}

impl Sig {
    /// Something happened for these sessions' queues (and for the host's `await_*`): only
    /// their pumps wake.
    fn notify(&self, sessions: &[u32]) {
        let mut s = lock(&self.signal);
        s.epoch += 1;
        for id in sessions {
            *s.per.entry(*id).or_default() += 1;
            if let Some(cv) = s.cvs.get(id) {
                cv.notify_all();
            }
        }
        drop(s);
        self.cv.notify_all();
    }

    /// Every session's pump looks again; `wake` also delivers a `Wake` event to each.
    fn notify_all(&self, wake: bool) {
        let mut s = lock(&self.signal);
        s.epoch += 1;
        s.all += 1;
        if wake {
            s.wake_all += 1;
        }
        for cv in s.cvs.values() {
            cv.notify_all();
        }
        drop(s);
        self.cv.notify_all();
    }

    /// Wakes one session's pump (a `Wake` event for it alone).
    fn wake_session(&self, session: u32) {
        let mut s = lock(&self.signal);
        s.epoch += 1;
        *s.wake_one.entry(session).or_default() += 1;
        *s.per.entry(session).or_default() += 1;
        if let Some(cv) = s.cvs.get(&session) {
            cv.notify_all();
        }
        drop(s);
        self.cv.notify_all();
    }

    /// The state was released with these sessions' events published: the pumps that found it
    /// held look again.
    fn released(&self, published: Vec<(u32, Arc<board::Published>)>) {
        let mut s = lock(&self.signal);
        for (id, queue) in published {
            s.published.insert(id, queue);
        }
        if s.contended.is_empty() {
            return;
        }
        let Signal { contended, released, cvs, .. } = &mut *s;
        for id in contended.drain(..) {
            *released.entry(id).or_default() += 1;
            if let Some(cv) = cvs.get(&id) {
                cv.notify_all();
            }
        }
    }
}

/// The HAL's state, held. Its release publishes the sessions' queued events and lets the pumps
/// that found it held look again ([`Hal::try_state`]): a pump never waits for another session's
/// call, and finds what was queued for it before that call.
///
/// What other threads posted ([`Hal::post`]) is applied when the state is taken, so its holder
/// sees all that was told before, and again when it is let go.
pub(crate) struct StateGuard<'a> {
    guard: Option<MutexGuard<'a, State>>,
    hal: &'a Hal,
    after: After,
    since: std::time::Instant,
    site: &'static Location<'static>,
}

/// What is left to do for an operation on the world once the state is free.
#[derive(Default)]
struct After {
    /// there was an operation: whoever awaits a change of the world looks again
    due: bool,
    /// the sessions that got events
    notify: Vec<u32>,
    /// (session, made again by a relaunch)
    closed: Vec<(u32, bool)>,
    calls: Vec<session::HostCall>,
}

impl After {
    /// Adds what is left to do for a later operation.
    fn append(&mut self, later: After) {
        self.due |= later.due;
        self.notify.extend(later.notify);
        self.closed.extend(later.closed);
        self.calls.extend(later.calls);
    }
}

/// The longest hold of the state since it was last asked for ([`Hal::take_longest_hold`]).
#[derive(Default)]
struct LongestHold {
    ns: AtomicU64,
    /// a leaf lock, only tried by who lets the state go
    hold: Mutex<Option<StateHold>>,
}

/// One hold of the HAL's state: how long, and the call that took it.
#[derive(Clone, Copy, Debug)]
pub struct StateHold {
    pub ns: u64,
    pub site: &'static Location<'static>,
}

impl LongestHold {
    fn note(&self, held: Duration, site: &'static Location<'static>) {
        let ns = held.as_nanos() as u64;
        if ns <= self.ns.load(Ordering::Relaxed) { return; }
        if let Ok(mut hold) = self.hold.try_lock() {
            self.ns.store(ns, Ordering::Relaxed);
            *hold = Some(StateHold { ns, site });
        }
    }

    fn take(&self) -> Option<StateHold> {
        let mut hold = lock(&self.hold);
        self.ns.store(0, Ordering::Relaxed);
        hold.take()
    }
}

thread_local! {
    /// How many [`StateGuard`]s this thread holds: it may wait for nothing while it holds one
    /// ([`may_wait`]).
    static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Says that this thread may wait here: for a channel, a thread's end, a fence, some time. Every
/// wait of a backend or of the HAL calls it first; a debug build stops one that would keep
/// everyone else from the HAL.
#[relax_api::relax_api(loader = "the HAL's own waits: JIT code waits in `makepad_hal::hal_pump`")]
#[track_caller]
pub fn may_wait() {
    debug_assert!(HELD.get() == 0 || std::thread::panicking(), "a wait with the HAL's state held");
}

impl<'a> StateGuard<'a> {
    #[track_caller]
    fn new(guard: MutexGuard<'a, State>, hal: &'a Hal) -> Self {
        HELD.set(HELD.get() + 1);
        let mut guard = StateGuard { guard: Some(guard), hal, after: After::default(), since: std::time::Instant::now(), site: Location::caller() };
        (hal.around.taken)(&mut guard);
        guard
    }

    /// Applies what was posted so far, in order.
    fn apply_posts(&mut self) {
        let Some(st) = self.guard.as_deref_mut() else { return };
        if self.hal.inbox.is_empty() { return; }
        for msg in self.hal.inbox.take_all() {
            match msg {
                HostMsg::Report { domain, state, phase, pct, msg } => {
                    if !st.world.report_domain(domain, state, phase, pct, &msg) { continue; }
                    match state {
                        domain_state::CRASHED => st.world.schedule_close(domain, CloseAs::Crash(msg)),
                        domain_state::EXITED => st.world.schedule_close(domain, CloseAs::Exit(msg)),
                        _ => {}
                    }
                }
                HostMsg::Input { session, event } => {
                    // (a badge's press is the host session's, as the OS's would be)
                    let badge = st.world.injected_on_badge(session, &event);
                    self.after.notify.push(if badge { session::HOST } else { session });
                    if let Some(s) = st.world.session_mut(session).filter(|_| !badge) {
                        s.events.push(event);
                    }
                }
                HostMsg::WindowInput { session, event, payload } => {
                    let open = st.world.session(session).is_some_and(|s| !s.closing && s.windows.get(session, event.window).is_ok());
                    if open {
                        st.world.window_event(session, event, &payload);
                        self.after.notify.push(session);
                    }
                }
                HostMsg::Close(session) => st.world.schedule_close(session, CloseAs::Exit("closed".into())),
                #[cfg(any(makepad_os, test))]
                HostMsg::AudioDevices => if let Some(host) = audio_host::registered() { audio_host::tell_devices(host, &mut st.world); },
            }
        }
        self.settle();
    }

    /// Ends an operation on the world: queued closes run; who is to be woken and what the host is
    /// asked for wait until the state is free.
    fn settle(&mut self) {
        let Some(st) = self.guard.as_deref_mut() else { return };
        self.after.due = true;
        self.after.closed.extend(self.hal.settle(st));
        self.after.notify.extend(st.world.take_notified());
        self.after.calls.extend(st.world.take_host_calls());
    }

    /// Lets the state go: publishes, and wakes the pumps that found it held.
    fn release(&mut self) {
        // (a call that panicked left the world as it is: the next holder applies the rest)
        if !std::thread::panicking() { self.apply_posts(); }
        let Some(mut guard) = self.guard.take() else { return };
        let published = guard.world.publish_all();
        let now = std::time::Instant::now();
        guard.publish(&self.hal.board, now);
        // (before the unlock: the next holder's own note is not in the way)
        self.hal.longest_hold.note(now.saturating_duration_since(self.since), self.site);
        drop(guard);
        HELD.set(HELD.get() - 1);
        self.hal.sig.released(published);
    }
}

impl std::ops::Deref for StateGuard<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        match &self.guard { Some(g) => g, None => unreachable!("released only on drop") }
    }
}

impl std::ops::DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        match &mut self.guard { Some(g) => g, None => unreachable!("released only on drop") }
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        // (none: `drain_if_free` released it)
        if self.guard.is_some() { (self.hal.around.released)(self); }
    }
}

/// The work at both ends of a hold of the state, behind pointers that [`Hal::new`] sets. JIT code
/// can compile the HAL's generic readers ([`Hal::read_world`]), and with them the guard: it must
/// not reach the loader's own code through it.
struct AroundHold {
    taken: fn(&mut StateGuard<'_>),
    released: fn(&mut StateGuard<'_>),
}

fn state_released(guard: &mut StateGuard<'_>) {
    guard.release();
    if std::thread::panicking() { return; }
    guard.hal.drain_if_free(std::mem::take(&mut guard.after));
}

/// One HAL instance: the session tables, the backends and the wake signal. The four ops use the
/// process-wide one ([`Hal::global`]); tests and the automation runner may own their own. Every
/// call is keyed by its session and may come from any thread.
pub struct Hal {
    /// this instance, for the work it hands to a thread of its own (domain stops and relaunches)
    me: Weak<Hal>,
    state: Mutex<State>,
    sig: Arc<Sig>,
    /// request ids of host queries
    next_req: AtomicU32,
    /// the automation runs by session (started by `hal_open` when `MAKEPAD_HAL_SCRIPT` is set)
    runners: Mutex<std::collections::HashMap<u32, automation::Running>>,
    domain_host: Mutex<Option<Arc<dyn DomainHost>>>,
    /// backends made outside this crate, by the id an open names ([`Hal::register_backend`])
    registered: Mutex<Vec<(u32, Arc<BackendFactory>)>>,
    /// the thread that makes the backend for the first open; another open waits until it is made
    making: Mutex<Option<usize>>,
    made: Condvar,
    /// the frame completions the ops handed out
    completions: Mutex<completion::Pending>,
    /// the audio entries of closed sessions, each until no block runs it ([`Hal::wait_retired`]).
    /// A leaf lock: nothing waits while it is held.
    retiring: Mutex<Vec<(u32, media::EntryChange)>>,
    /// what other threads told the HAL, applied by who holds the state
    inbox: makepad_lock_free::Inbox<HostMsg>,
    /// what readers see without the state
    board: board::Board,
    longest_hold: LongestHold,
    around: AroundHold,
}

/// What a registered backend is made with ([`Hal::register_backend`]): the open's flags and
/// the HAL's three signals.
#[derive(Clone)]
pub struct BackendCtx {
    /// `OpenReq::flags` of the open that makes the backend
    pub flags: u32,
    /// Wakes every session's pump, each with a `Wake` event.
    pub wake: Doorbell,
    /// Makes every session's pump look, with no event of its own.
    pub notify: Doorbell,
    /// Makes one session's pump look: a GPU completion's ring for the session that owns it.
    pub sessions: SessionBells,
}

/// Makes a registered backend, or says why it cannot ([`Hal::register_backend`]).
pub type BackendFactory = Box<dyn Fn(&BackendCtx) -> Result<Box<dyn Backend>, String> + Send + Sync>;

/// Names the running thread among the live ones. `std::thread::current` panics in the exit handlers
/// [`Hal::before_exit`] runs from; this thread-local has no destructor and lasts.
fn this_thread() -> usize { HELD.with(|held| std::ptr::from_ref(held) as usize) }

/// The right to make the backend ([`Hal::making`]).
enum Making<'a> {
    /// Another open on this same thread is already making a backend and this request cannot bypass.
    Refused,
    /// No making slot is held (none needed yet, or a headless open inside a factory).
    Idle,
    /// This thread owns backend creation and clears `Hal::making` on drop.
    Held(&'a Hal),
}

impl Drop for Making<'_> {
    fn drop(&mut self) {
        if let Self::Held(hal) = *self {
            *lock(&hal.making) = None;
            hal.made.notify_all();
        }
    }
}

/// A backend the open that made it could not use: its threads end before it goes.
struct Unused(Option<Box<dyn Backend>>);

impl Drop for Unused {
    fn drop(&mut self) {
        let Some(mut b) = self.0.take() else { return };
        may_wait();
        b.before_exit();
    }
}

/// Lifts this process's soft open-file limit toward the system's per-process cap (Linux, Android,
/// Apple): every process that makes a HAL (`Hal::new`), the WM and its hosted apps alike, and an
/// app before its `init_process`.
/// - Linux/Android: NVIDIA's Linux driver holds one fd per memory allocation and the usual soft
///   limit is 1024.
/// - Apple: macOS and iOS start GUI apps with a soft limit of 256 while `limit.max` is
///   `RLIM_INFINITY` (which `setrlimit` rejects with `EINVAL` unless clamped to
///   `kern.maxfilesperproc`); an app holding Relax cache packs, Metal caches, fonts and sockets
///   exhausts 256 immediately with `EMFILE`.
/// Hosted children inherit the raised limit from their host.
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android", target_vendor = "apple"))]
pub fn raise_open_file_limit() {
    #[cfg(target_vendor = "apple")]
    type Rlim = u64;
    #[cfg(not(target_vendor = "apple"))]
    type Rlim = std::ffi::c_ulong;
    #[repr(C)]
    struct Rlimit { current: Rlim, max: Rlim }
    extern "C" {
        fn getrlimit(resource: std::ffi::c_int, limit: *mut Rlimit) -> std::ffi::c_int;
        fn setrlimit(resource: std::ffi::c_int, limit: *const Rlimit) -> std::ffi::c_int;
    }
    #[cfg(target_vendor = "apple")]
    const RLIMIT_NOFILE: std::ffi::c_int = 8;
    #[cfg(not(target_vendor = "apple"))]
    const RLIMIT_NOFILE: std::ffi::c_int = 7;

    let mut limit = Rlimit { current: 0, max: 0 };
    // SAFETY: `limit` is a valid writable `rlimit` struct for `getrlimit(RLIMIT_NOFILE, ...)`.
    if unsafe { getrlimit(RLIMIT_NOFILE, &mut limit) } != 0 { return; }

    #[cfg(target_vendor = "apple")]
    let target = {
        extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                oldp: *mut std::ffi::c_void,
                oldlenp: *mut usize,
                newp: *mut std::ffi::c_void,
                newlen: usize,
            ) -> std::ffi::c_int;
        }
        let mut max_per_proc: std::ffi::c_int = 0;
        let mut len = std::mem::size_of::<std::ffi::c_int>();
        // SAFETY: `kern.maxfilesperproc` is NUL-terminated and `max_per_proc` matches `len`.
        let cap = if unsafe {
            sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&mut max_per_proc as *mut std::ffi::c_int).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } == 0 && max_per_proc > 0 {
            max_per_proc as Rlim
        } else {
            10240
        };
        limit.max.min(cap)
    };
    #[cfg(not(target_vendor = "apple"))]
    let target = limit.max;

    if limit.current >= target { return; }
    let raised = Rlimit { current: target, max: limit.max };
    // SAFETY: `raised` is a valid `rlimit` struct with `current <= max`.
    if unsafe { setrlimit(RLIMIT_NOFILE, &raised) } != 0 {
        #[cfg(target_vendor = "apple")]
        {
            let fallback = limit.max.min(10240);
            if fallback > limit.current && fallback < target {
                let low = Rlimit { current: fallback, max: limit.max };
                // SAFETY: `low` is a valid `rlimit` struct with `current <= max`.
                if unsafe { setrlimit(RLIMIT_NOFILE, &low) } == 0 { return; }
            }
        }
        eprintln!("[hal] open-file limit stays at {} (raising it to {} failed: {})", limit.current, target, std::io::Error::last_os_error());
    }
}
#[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "android", target_vendor = "apple")))]
pub fn raise_open_file_limit() {}

/// The process's open file descriptors and its soft limit, for an out-of-memory report: at the
/// limit the driver answers every create with out of memory (`raise_open_file_limit`).
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub(crate) fn open_files() -> Option<(usize, u64)> {
    let open = std::fs::read_dir("/proc/self/fd").ok()?.count();
    let limits = std::fs::read_to_string("/proc/self/limits").ok()?;
    let soft = limits.lines().find(|l| l.starts_with("Max open files"))?.split_whitespace().nth(3)?.parse().ok()?;
    Some((open, soft))
}
/// Whether `open` descriptors are at the soft limit `soft` for the driver's purposes (a few kept
/// for the sockets and files a create may open besides its allocation).
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub(crate) fn at_file_limit(open: usize, soft: u64) -> bool { open as u64 + 16 >= soft }

#[cfg(test)]
mod session_info_tests {
    use super::*;
    use crate::buffers::CmdView;

    #[cfg(target_os = "macos")]
    #[test]
    fn raise_open_file_limit_exceeds_launchservices_default() {
        #[repr(C)]
        struct Rlimit { current: u64, max: u64 }
        extern "C" {
            fn getrlimit(resource: std::ffi::c_int, limit: *mut Rlimit) -> std::ffi::c_int;
        }
        raise_open_file_limit();
        let mut limit = Rlimit { current: 0, max: 0 };
        // SAFETY: `limit` is a valid writable `rlimit` struct for `getrlimit(RLIMIT_NOFILE = 8)`.
        assert_eq!(unsafe { getrlimit(8, &mut limit) }, 0);
        assert!(limit.current >= limit.max.min(10240), "soft NOFILE limit {} was not raised above LaunchServices' 256 default (hard {})", limit.current, limit.max);
    }

    /// One backend over two adapters: a domain's sessions on one, every other on the second.
    struct Composite;

    impl Backend for Composite {
        fn info(&self) -> HalInfo {
            HalInfo { backend: backend_id::NVCHANNEL, ..Default::default() }
        }
        fn session_info(&self, world: &World, session: u32) -> Option<HalInfo> {
            let child = world.session(session).is_some_and(|s| s.parent != 0);
            let dialect = if child { dialect::INTEL_XE } else { dialect::SASS };
            // the session id, density and grant flags here are the HAL's to replace
            let flags = info_flags::DIRECT_DISPLAY | info_flags::PRIVILEGED | info_flags::EMBEDDED;
            Some(HalInfo { session: 999, dpi: 9.0, dialect, flags, ..self.info() })
        }
        fn submit(&mut self, _world: &mut World, _session: u32, _view: &CmdView) {}
        fn step(&mut self, _world: &mut World, _session: u32) {}
        fn next_due(&self, _world: &World, _session: u32) -> Option<u64> { None }
    }

    #[test]
    fn composite_backend_returns_distinct_dialects_per_session() {
        let hal = Hal::new();
        hal.register_backend(backend_id::NVCHANNEL, Box::new(|_| Ok(Box::new(Composite))));
        let req = |app_key, parent, dpi_hint| {
            OpenReq { backend: backend_id::NVCHANNEL, app_key, flags: 0, dpi_hint, parent }
        };
        let wm = hal.open_domain(&req(1, 0, 2.0), Caps { privileged: true });
        let child = hal.open_domain(&req(2, wm.session, 1.5), Caps::default());
        assert_eq!((wm.dialect, child.dialect), (dialect::SASS, dialect::INTEL_XE));
        assert!(wm.session != 0 && child.session != 0 && wm.session != child.session);
        assert!(wm.session != 999 && child.session != 999);
        assert_eq!((wm.dpi, child.dpi), (2.0, 2.0), "a child takes its parent's density");
        let ours = info_flags::DIRECT_DISPLAY | info_flags::PRIVILEGED | info_flags::EMBEDDED;
        assert_eq!(wm.flags & ours, info_flags::DIRECT_DISPLAY | info_flags::PRIVILEGED);
        assert_eq!(child.flags & ours, info_flags::EMBEDDED);
    }
}

#[cfg(test)]
mod state_contention_tests {
    use super::*;
    use crate::buffers::CmdView;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::mpsc;

    #[test]
    fn a_host_capture_releases_the_hal_and_late_replies_cannot_reach_the_next_read() {
        struct Captures(mpsc::Sender<mpsc::SyncSender<Option<backend::Pixels>>>);
        impl Backend for Captures {
            fn info(&self) -> HalInfo { HalInfo { backend: backend_id::NVCHANNEL, ..Default::default() } }
            fn submit(&mut self, _: &mut World, _: u32, _: &CmdView) {}
            fn step(&mut self, _: &mut World, _: u32) {}
            fn next_due(&self, _: &World, _: u32) -> Option<u64> { None }
            fn begin_window_read(&mut self, _: &mut World, _: u32, _: Option<Id>) -> Option<WindowRead> {
                let (reply, rx) = mpsc::sync_channel(1);
                self.0.send(reply).ok()?;
                Some(WindowRead::Pending(rx))
            }
        }

        let hal = Hal::new();
        let (tx, rx) = mpsc::channel();
        hal.register_backend(backend_id::NVCHANNEL, Box::new(move |_| Ok(Box::new(Captures(tx.clone())))));
        let sid = hal.open(&OpenReq { backend: backend_id::NVCHANNEL, ..Default::default() }).session;
        let timeout = Duration::from_secs(1);
        assert!(hal.window_pixels_timeout(sid, None, Duration::ZERO).is_none());
        let late = rx.recv_timeout(timeout).unwrap();
        std::thread::scope(|scope| {
            let capture = scope.spawn(|| hal.window_pixels_timeout(sid, None, timeout));
            let reply = rx.recv_timeout(timeout).unwrap();
            assert!(hal.with_world(|world| world.session(sid).is_some()));
            assert!(late.send(None).is_err());
            assert!(reply.send(Some(backend::Pixels { w: 1, h: 1, rgba: vec![1, 2, 3, 255] })).is_ok());
            assert_eq!(capture.join().unwrap().unwrap().rgba, [1, 2, 3, 255]);
            let capture = scope.spawn(|| hal.window_pixels(sid, None));
            let reply = rx.recv_timeout(timeout).unwrap();
            let free = hal.read_world(timeout, |world| world.session(sid).is_some());
            assert!(reply.send(Some(backend::Pixels { w: 1, h: 1, rgba: vec![4, 5, 6, 255] })).is_ok());
            assert_eq!(capture.join().unwrap().unwrap().rgba, [4, 5, 6, 255]);
            assert_eq!(free, Some(true), "a capture without a deadline kept the HAL");
        });
    }

    /// The GPU ends the frame before a host's read; another session then holds the HAL while the
    /// host pumps. Its frame is in that pump all the same.
    #[test]
    fn a_window_read_leaves_its_frames_completion_to_a_pump_that_finds_the_hal_held() {
        #[derive(Default)]
        struct Gpu { ran: Arc<Mutex<Vec<(u32, u64)>>> }
        impl Backend for Gpu {
            fn info(&self) -> HalInfo { HalInfo { backend: backend_id::NVCHANNEL, ..Default::default() } }
            fn submit(&mut self, _: &mut World, _: u32, _: &CmdView) {}
            fn step(&mut self, world: &mut World, _: u32) { self.deliver(world); }
            fn deliver(&mut self, world: &mut World) {
                for (sid, frame) in lock(&self.ran).drain(..) {
                    world.frame_done(sid, Id::new(1, 1), target::WINDOW, frame, 0, 0, [0.0; 2]);
                }
            }
            fn next_due(&self, _: &World, _: u32) -> Option<u64> { None }
            fn begin_window_read(&mut self, _: &mut World, sid: u32, _: Option<Id>) -> Option<WindowRead> {
                let (reply, rx) = mpsc::sync_channel(1);
                let ran = self.ran.clone();
                std::thread::spawn(move || {
                    lock(&ran).push((sid, 7));
                    let _ = reply.send(Some(backend::Pixels { w: 1, h: 1, rgba: vec![0; 4] }));
                });
                Some(WindowRead::Pending(rx))
            }
        }

        let hal = Hal::new();
        hal.register_backend(backend_id::NVCHANNEL, Box::new(|_| Ok(Box::<Gpu>::default())));
        let sid = hal.open(&OpenReq { backend: backend_id::NVCHANNEL, ..Default::default() }).session;
        let mut store = EventStore::new(sid, 64, 1 << 16);
        let mut out = store.buf();
        hal.pump(0, &mut out);
        assert!(hal.window_pixels(sid, None).is_some());
        let held = hal.state();
        let n = hal.pump(0, &mut out);
        drop(held);
        assert!(store.reader(n, out.arena_len).any(|(_, e)| matches!(e, HalEvent::FrameDone { frame: 7, .. })), "{n} events, without the frame's");
    }

    /// A renderer that keeps every completion it is asked for, for the test to answer.
    struct Completions(Arc<Mutex<Vec<completion::CompletionReply>>>);

    impl Backend for Completions {
        fn frame_completion(&mut self, _: u32, reply: completion::CompletionReply) { lock(&self.0).push(reply); }
        fn info(&self) -> HalInfo { HalInfo { backend: backend_id::NVCHANNEL, ..Default::default() } }
        fn submit(&mut self, _: &mut World, _: u32, _: &CmdView) {}
        fn step(&mut self, _: &mut World, _: u32) {}
        fn next_due(&self, _: &World, _: u32) -> Option<u64> { None }
    }

    fn completions() -> (Arc<Hal>, u32, Arc<Mutex<Vec<completion::CompletionReply>>>) {
        let hal = Hal::new();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let replies = asked.clone();
        hal.register_backend(backend_id::NVCHANNEL, Box::new(move |_| Ok(Box::new(Completions(replies.clone())))));
        let sid = hal.open(&OpenReq { backend: backend_id::NVCHANNEL, ..Default::default() }).session;
        (hal, sid, asked)
    }

    #[test]
    fn a_reply_dropped_unanswered_ends_the_wait() {
        let (hal, sid, asked) = completions();
        let completion = hal.frame_completion(sid).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| completion.wait(Duration::from_secs(10)));
            assert!(completion.poll().is_none());
            lock(&asked).clear();
            assert!(matches!(waiter.join().unwrap(), Some(Err(e)) if e.contains("unanswered")));
        });
        // a reply that answers keeps its answer when it goes, for every look
        let completion = hal.frame_completion(sid).unwrap();
        lock(&asked).pop().unwrap().send(Ok(None));
        for _ in 0..2 { assert!(matches!(completion.poll(), Some(Ok(None)))); }
        // an answer inside the call is there at once, a refusal fails the call
        let refused = Hal::new();
        let sid = refused.open(&OpenReq { backend: backend_id::HEADLESS, ..Default::default() }).session;
        assert!(refused.frame_completion(sid).is_err());
        assert!(refused.frame_completion(sid + 1).is_err());
    }

    #[test]
    fn closing_a_session_answers_its_completions() {
        let (hal, sid, _asked) = completions();
        let other = hal.open(&OpenReq { backend: backend_id::NVCHANNEL, ..Default::default() }).session;
        let [ends, stays] = [sid, other].map(|s| {
            let id = hal.open_completion(s).unwrap();
            hal.completion(id).unwrap()
        });
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| ends.wait(Duration::from_secs(10)));
            assert!(hal.close(sid));
            assert!(matches!(waiter.join().unwrap(), Some(Err(e)) if e.contains("closed")));
        });
        assert!(stays.poll().is_none());
        assert_eq!(lock(&hal.completions).open.len(), 1, "the closed session's entry is gone");
        hal.before_exit();
        assert!(matches!(stays.poll(), Some(Err(_))));
    }

    /// The reader's thread hears the answer though the session never pumps, and with the HAL held
    /// by another call; the session's next pump gets its `Wake`.
    #[test]
    fn a_waiter_is_woken_without_the_sessions_pump() {
        let (hal, sid, asked) = completions();
        let completion = hal.frame_completion(sid).unwrap();
        let mut store = EventStore::new(sid, 64, 1 << 16);
        let mut out = store.buf();
        hal.pump(0, &mut out);
        let reply = lock(&asked).pop().unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| completion.wait(Duration::from_secs(10)));
            let held = hal.state();
            reply.send(Ok(None));
            assert!(matches!(waiter.join().unwrap(), Some(Ok(None))));
            drop(held);
        });
        let n = hal.pump(0, &mut out);
        assert!(store.reader(n, out.arena_len).any(|(_, e)| matches!(e, HalEvent::Wake {})));
    }

    /// A backend whose submit of a child session works under the state lock until the test lets
    /// it go (a long pipeline compile, an upload), then tells the parent.
    struct Busy {
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
        busy: Arc<AtomicBool>,
    }

    impl Backend for Busy {
        fn info(&self) -> HalInfo {
            HalInfo { backend: backend_id::NVCHANNEL, ..Default::default() }
        }
        fn submit(&mut self, world: &mut World, session: u32, _view: &CmdView) {
            let Some(parent) = world.session(session).map(|s| s.parent).filter(|&p| p != 0) else { return };
            self.busy.store(true, Ordering::SeqCst);
            let _ = self.started.send(());
            let _ = lock(&self.release).recv_timeout(Duration::from_secs(10));
            self.busy.store(false, Ordering::SeqCst);
            world.to_session(parent, |q| q.wake());
        }
        fn step(&mut self, _world: &mut World, _session: u32) {}
        fn next_due(&self, _world: &World, _session: u32) -> Option<u64> { None }
    }

    #[test]
    fn a_childs_long_submit_never_blocks_the_parents_pump() {
        let hal = Hal::new();
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let busy = Arc::new(AtomicBool::new(false));
        let made = Mutex::new(Some(Busy { started: started_tx, release: Mutex::new(release_rx), busy: busy.clone() }));
        hal.register_backend(backend_id::NVCHANNEL, Box::new(move |_| {
            lock(&made).take().map(|b| Box::new(b) as Box<dyn Backend>).ok_or_else(|| "made once".to_string())
        }));
        let req = |app_key, parent| OpenReq { backend: backend_id::NVCHANNEL, app_key, flags: 0, dpi_hint: 1.0, parent };
        let wm = hal.open_domain(&req(1, 0), Caps { privileged: true }).session;
        let child = hal.open_domain(&req(2, wm), Caps::default()).session;
        let mut store = EventStore::new(wm, 64, 1 << 16);
        let mut out = store.buf();
        hal.pump(0, &mut out);
        // the WM got an event before the child's call took the state
        hal.with_world(|w| w.to_session(wm, |q| q.wake()));
        let submitter = {
            let hal = hal.clone();
            std::thread::spawn(move || hal.submit(&CmdWriter::new(child).buf()))
        };
        started.recv().unwrap();

        // the WM's pump delivers what was published for it while the child's call runs on
        let n = hal.pump(0, &mut out);
        assert!(busy.load(Ordering::SeqCst), "the pump waited for the child's call");
        assert_eq!(n, 1);
        assert!(matches!(store.reader(n, out.arena_len).next(), Some((_, HalEvent::Wake {}))));
        // with nothing published it waits out its own timeout, not the call
        assert_eq!(hal.pump(20_000_000, &mut out), 0);
        assert!(busy.load(Ordering::SeqCst), "the pump waited for the child's call");
        assert!(hal.window_pixels_timeout(wm, None, Duration::from_millis(10)).is_none());
        assert!(busy.load(Ordering::SeqCst), "a host capture waited past its deadline for the child's call");
        let counts = hal.pump_counts().into_iter().find(|(id, _)| *id == wm).unwrap().1;
        assert!(counts.contended >= 2, "{counts:?}");

        // the call's end wakes the pump that found the state held, with what the call told it
        let letgo = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            release.send(()).unwrap();
        });
        let t0 = std::time::Instant::now();
        let n = hal.pump(5_000_000_000, &mut out);
        assert!(t0.elapsed() < Duration::from_secs(4), "the release did not wake the pump");
        assert_eq!(n, 1);
        assert!(matches!(store.reader(n, out.arena_len).next(), Some((_, HalEvent::Wake {}))));
        letgo.join().unwrap();
        submitter.join().unwrap();
        assert!(!busy.load(Ordering::SeqCst));
    }

    /// A batch that holds the state until the test lets it go, on a session beside `telemetry`'s.
    fn while_a_batch_runs(hal: &Hal, sid: u32, started: &mpsc::Receiver<()>, release: &mpsc::Sender<()>, then: impl FnOnce()) {
        std::thread::scope(|scope| {
            scope.spawn(|| hal.submit(&CmdWriter::new(sid).buf()));
            started.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(hal.state.try_lock().is_err());
            then();
            release.send(()).unwrap();
        });
    }

    fn busy() -> (Arc<Hal>, u32, u32, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let hal = Hal::new();
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let made = Mutex::new(Some((started_tx, release_rx)));
        hal.register_backend(backend_id::NVCHANNEL, Box::new(move |_| {
            let (started, release) = lock(&made).take().ok_or("made twice")?;
            Ok(Box::new(Busy { started, release: Mutex::new(release), busy: Default::default() }))
        }));
        let parent = hal.open(&OpenReq { backend: backend_id::NVCHANNEL, ..Default::default() }).session;
        let child = hal.open_domain(&OpenReq { backend: backend_id::NVCHANNEL, parent, ..Default::default() }, Caps::default()).session;
        assert!(parent != 0 && child != 0);
        (hal, parent, child, started, release)
    }

    #[test]
    fn telemetry_answers_while_a_batch_holds_the_state() {
        let (hal, parent, child, started, release) = busy();
        let window = Id::new(1, 1);
        hal.with_world(|w| {
            w.session_mut(child).unwrap().windows.insert(child, window, child, Default::default()).unwrap();
            w.session_mut(child).unwrap().frame = 7;
            w.frame_done(child, window, target::WINDOW, 6, 0, 0, [0.0; 2]);
            w.to_session(parent, |q| q.lifecycle(lifecycle::QUIT_REQUESTED));
        });
        while_a_batch_runs(&hal, child, &started, &release, || {
            assert_eq!(hal.backend_info().map(|i| i.backend), Some(backend_id::NVCHANNEL));
            assert_eq!(hal.adapter_infos().len(), 1);
            let view = hal.session_view(child).unwrap();
            assert_eq!((view.parent, view.domain, view.live.state()), (parent, true, session_state::OPEN));
            assert_eq!((view.live.frame(), view.live.last_done(), view.presented_frame()), (7, 6, 6));
            assert_eq!(view.windows.iter().map(|w| w.id).collect::<Vec<_>>(), [window]);
            assert!(hal.quit_on_its_way(parent) && !hal.quit_on_its_way(child));
        });
        // its pump takes the quit; a session ended under its app keeps one until its pump
        let mut store = EventStore::new(parent, 64, 1 << 16);
        let mut out = store.buf();
        hal.pump(0, &mut out);
        assert!(!hal.quit_on_its_way(parent));
        assert!(hal.close(child));
        assert!(hal.quit_on_its_way(child));
        assert_eq!(hal.session_view(child).map(|v| (v.live.state(), v.windows.len())), Some((session_state::ENDED, 0)));
        let mut store = EventStore::new(child, 64, 1 << 16);
        let mut out = store.buf();
        assert_eq!(hal.pump(0, &mut out), 1);
        assert!(!hal.quit_on_its_way(child) && hal.session_view(child).is_none());
    }

    /// A renderer with one audio slot per session, and an audio callback the test holds up.
    #[derive(Clone, Default)]
    struct Sound {
        slots: Arc<Mutex<FastMap<u32, Arc<media::EntrySlot>>>>,
        changed: Arc<AtomicUsize>,
    }

    impl Backend for Sound {
        fn info(&self) -> HalInfo { HalInfo { backend: backend_id::NVCHANNEL, ..Default::default() } }
        fn submit(&mut self, world: &mut World, sid: u32, view: &CmdView) {
            for cmd in view.cmds {
                let (entry, ctx) = match cmd.decode(view.arena) {
                    Some(HalCmd::AudioEntry { entry, ctx, .. }) => (entry, ctx),
                    Some(stop @ HalCmd::DomainStop { .. }) => { backend::exec::domain_control(world, sid, stop); continue }
                    _ => continue,
                };
                let slot = lock(&self.slots).entry(sid).or_default().clone();
                let s = world.session_mut(sid).unwrap();
                s.entry_changes.push(slot.begin_replace(media::AudioEntry::registered(entry, ctx)));
                self.changed.fetch_add(1, Ordering::Release);
            }
        }
        fn step(&mut self, _: &mut World, _: u32) {}
        fn next_due(&self, _: &World, _: u32) -> Option<u64> { None }
        fn session_closed(&mut self, world: &mut World, sid: u32) {
            if let Some(slot) = lock(&self.slots).remove(&sid) { world.entry_changes.push(slot.begin_replace(None)); }
            self.changed.fetch_add(1, Ordering::Release);
        }
    }

    /// What the callback is registered with: it enters, waits for `go` and calls the HAL.
    struct Callback {
        hal: Arc<Hal>,
        entered: mpsc::Sender<()>,
        go: mpsc::Receiver<()>,
        ended: Arc<AtomicBool>,
    }

    extern "C" fn calls_the_hal(ctx: *mut std::ffi::c_void, _: *mut media::AudioBlock) {
        // SAFETY: `sounding` registers a `Callback` that outlives its audio thread
        let c = unsafe { &*(ctx as *const Callback) };
        c.entered.send(()).unwrap();
        c.go.recv_timeout(Duration::from_secs(10)).unwrap();
        c.hal.now();
        c.ended.store(true, Ordering::Release);
    }

    /// Runs `body` while a block of `sid` is inside its callback. `body` gets what lets the
    /// callback go on, once the entry changes it causes have begun, and whether it ended.
    fn sounding(hal: &Arc<Hal>, sound: &Sound, sid: u32, body: impl FnOnce(&dyn Fn(), &AtomicBool)) {
        let (entered, inside) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let ended = Arc::new(AtomicBool::new(false));
        let callback = Callback { hal: hal.clone(), entered, go: wait, ended: ended.clone() };
        let mut w = CmdWriter::new(sid);
        w.audio_entry(media::audio_dir::OUTPUT, 0, calls_the_hal as *const () as u64, &callback as *const Callback as u64);
        hal.submit(&w.buf());
        let slot = lock(&sound.slots)[&sid].clone();
        let begun = sound.changed.load(Ordering::Acquire);
        std::thread::scope(|scope| {
            scope.spawn(move || slot.with(|entry| {
                entry.invoke(&mut media::AudioBlock {
                    device: 1, sample_rate: 48_000.0, sample_time: 0.0, host_time: 0, rate_scalar: 1.0,
                    has_time: 0, frames: 0, channels: 0, planes: std::ptr::null_mut(),
                });
            }));
            inside.recv_timeout(Duration::from_secs(10)).unwrap();
            body(&|| {
                let limit = std::time::Instant::now() + Duration::from_secs(10);
                while sound.changed.load(Ordering::Acquire) == begun {
                    assert!(std::time::Instant::now() < limit, "the entry never changed");
                    std::thread::yield_now();
                }
                go.send(()).unwrap();
            }, &ended);
        });
        assert!(ended.load(Ordering::Acquire));
    }

    #[test]
    fn an_audio_callback_that_calls_the_hal_never_stops_it() {
        let (hal, sound) = (Hal::new(), Sound::default());
        let backend = sound.clone();
        hal.register_backend(backend_id::NVCHANNEL, Box::new(move |_| Ok(Box::new(backend.clone()))));
        let sid = hal.open(&OpenReq { backend: backend_id::NVCHANNEL, ..Default::default() }).session;
        sounding(&hal, &sound, sid, |go, ended| std::thread::scope(|scope| {
            let hal = &hal;
            scope.spawn(move || {
                let mut w = CmdWriter::new(sid);
                w.audio_entry(media::audio_dir::OUTPUT, 0, 0, 0);
                hal.submit(&w.buf());
                assert!(ended.load(Ordering::Acquire), "the app frees what its callback uses");
            });
            go();
        }));
        // and a session that closes, with the callback inside
        sounding(&hal, &sound, sid, |go, ended| std::thread::scope(|scope| {
            let hal = &hal;
            scope.spawn(move || {
                assert!(hal.close(sid));
                assert!(ended.load(Ordering::Acquire));
            });
            go();
        }));
    }

    #[test]
    fn an_ended_domains_audio_is_retired_before_its_memory_goes() {
        struct Host(mpsc::Sender<(u32, u32)>);
        impl DomainHost for Host {
            fn start(&self, _: DomainLaunch) -> Result<(), String> { Ok(()) }
            fn stop(&self, domain: u32, mode: u32) { let _ = self.0.send((domain, mode)); }
            fn relaunch(&self, _: DomainLaunch) -> Result<(), String> { Ok(()) }
        }
        let (hal, sound) = (Hal::new(), Sound::default());
        let backend = sound.clone();
        hal.register_backend(backend_id::NVCHANNEL, Box::new(move |_| Ok(Box::new(backend.clone()))));
        let (stops, stopped) = mpsc::channel();
        hal.set_domain_host(Arc::new(Host(stops)));
        let req = OpenReq { backend: backend_id::NVCHANNEL, ..Default::default() };
        let wm = hal.open_domain(&req, Caps { privileged: true }).session;
        let child = hal.with_world(|w| w.start_domain(wm, 1, "app".into(), String::new()));
        assert_eq!(hal.open_domain(&OpenReq { app_key: child.app_key, parent: wm, ..req }, Caps::default()).session, child.domain);
        let child = child.domain;
        sounding(&hal, &sound, child, |go, ended| {
            let mut w = CmdWriter::new(wm);
            w.domain_stop(child, domain_stop::KILL);
            hal.submit(&w.buf());
            assert!(!ended.load(Ordering::Acquire), "the window manager waits for no app's callback");
            assert_eq!(stopped.recv_timeout(Duration::from_millis(50)), Err(mpsc::RecvTimeoutError::Timeout));
            go();
            assert_eq!(stopped.recv_timeout(Duration::from_secs(10)), Ok((child, domain_stop::KILL)));
            assert!(ended.load(Ordering::Acquire));
        });
    }

    #[test]
    fn a_factory_may_open_a_session() {
        let hal = Hal::new();
        let req = OpenReq { backend: backend_id::NVCHANNEL, ..Default::default() };
        let (own, (making, made), (go, wait)) = (Arc::downgrade(&hal), mpsc::channel(), mpsc::channel());
        let wait = Mutex::new(wait);
        hal.register_backend(backend_id::NVCHANNEL, Box::new(move |_| {
            let hal = own.upgrade().unwrap();
            assert_eq!(hal.open(&req).session, 0, "its own backend is the one it makes");
            let sid = hal.open(&OpenReq { backend: backend_id::HEADLESS, app_key: 7, ..Default::default() }).session;
            making.send(sid).unwrap();
            lock(&wait).recv_timeout(Duration::from_secs(10)).unwrap();
            Ok(Box::new(Sound::default()))
        }));
        std::thread::scope(|scope| {
            let opened = scope.spawn(|| hal.open(&req).session);
            let sid = made.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_ne!(sid, 0);
            // the HAL is anyone's while the factory runs
            assert!(hal.state_now().is_some());
            hal.submit(&CmdWriter::new(sid).buf());
            go.send(()).unwrap();
            assert_eq!(opened.join().unwrap(), 0, "the HAL keeps the one backend it has");
        });
        assert_eq!((hal.backend_inits(), hal.backend_info().map(|i| i.backend)), (1, Some(backend_id::HEADLESS)));
    }

    #[test]
    fn a_font_open_never_reads_a_file_under_the_state() {
        use font::FontSource;
        const FONT: &str = "/a-virtual-folder/slow.ttf";
        static FILE: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> = Mutex::new(None);
        set_virtual_reader(|path| (path == FONT).then(|| {
            assert_eq!(HELD.get(), 0);
            let (reads, go) = lock(&FILE).take().expect("one read for every open");
            reads.send(()).unwrap();
            go.recv_timeout(Duration::from_secs(10)).unwrap();
            std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../widgets/resources/IBMPlexSans-Text.ttf"))
        }));
        let ((reads, reading), (go, wait)) = (mpsc::channel(), mpsc::channel());
        *lock(&FILE) = Some((reads, wait));
        let hal = Hal::new();
        let open = |app_key| hal.open(&OpenReq { backend: backend_id::HEADLESS, app_key, ..Default::default() }).session;
        let (a, b) = (open(1), open(2));
        let ask = |sid| {
            let mut w = CmdWriter::new(sid);
            w.open_font(7, 0, &[], FontSource::Path(FONT));
            w.request_glyphs(7, font::request_kind::SLUG, &[(40, 0.0)]);
            hal.submit(&w.buf());
        };
        let answers = |sid| {
            let (mut store, mut got) = (EventStore::new(sid, 64, 1 << 16), Vec::new());
            let end = std::time::Instant::now() + Duration::from_secs(10);
            while got.len() < 2 && std::time::Instant::now() < end {
                let mut out = store.buf();
                let n = hal.pump(20_000_000, &mut out);
                got.extend(store.reader(n, out.arena_len).filter_map(|(_, e)| match e {
                    HalEvent::FontOpened { font, status, .. } => Some((font, status)),
                    HalEvent::GlyphsReady { font, count, .. } => Some((font, count)),
                    _ => None,
                }));
            }
            got
        };
        ask(a);
        reading.recv_timeout(Duration::from_secs(10)).unwrap();
        // the file is slow, and nobody waits for it
        assert!(hal.state_now().is_some());
        hal.submit(&CmdWriter::new(b).buf());
        go.send(()).unwrap();
        let opened = [(7, font::font_status::OPENED), (7, 1)];
        assert_eq!(answers(a), opened, "the glyphs asked for with the open follow it");
        ask(b);
        assert_eq!(answers(b), opened, "the second open finds the font held");
        let stats = hal.font_stats();
        assert_eq!((stats.opens, stats.maps, stats.shared_opens), (2, 1, 1));
    }

    /// A reader has the lists when they change: the next release shows the change.
    #[test]
    fn a_reader_in_the_way_delays_the_board_by_one_release() {
        let hal = Hal::new();
        let read = hal.board.hold_sessions();
        let sid = hal.open(&OpenReq { backend: backend_id::HEADLESS, ..Default::default() }).session;
        drop(read);
        assert!(hal.session_view(sid).is_none());
        hal.now();
        assert!(hal.session_view(sid).is_some());
    }

    #[test]
    fn a_post_during_a_batch_is_applied_by_its_release() {
        let (hal, parent, child, started, release) = busy();
        while_a_batch_runs(&hal, child, &started, &release, || {
            hal.inject(parent, RawEvent::mouse_move(Id::new(1, 1), 3.0, 4.0, 0.0, 0.0, 0));
            hal.post(HostMsg::Close(child));
            assert!(!hal.inbox.is_empty() && hal.session_view(child).is_some_and(|v| v.live.state() == session_state::OPEN));
        });
        assert!(hal.inbox.is_empty());
        let ended = hal.session_view(child).map(|v| v.live.state());
        assert_eq!(ended, Some(session_state::ENDED), "closed with no other call of the HAL");
        let mut store = EventStore::new(parent, 64, 1 << 16);
        let mut out = store.buf();
        let n = hal.pump(0, &mut out);
        assert!(store.reader(n, out.arena_len).any(|(_, e)| matches!(e, HalEvent::MouseMove { x: 3.0, y: 4.0, .. })));
        // with the state free a post is applied when it returns
        hal.post(HostMsg::Close(parent));
        assert_eq!(hal.session_view(parent).map(|v| v.live.state()), Some(session_state::ENDED));
    }

    #[test]
    fn a_domains_result_follows_its_progress() {
        let (hal, parent, child, started, release) = busy();
        let domain = hal.with_world(|w| w.start_domain(parent, 1, "app".into(), String::new())).domain;
        let mut store = EventStore::new(parent, 64, 1 << 16);
        let mut out = store.buf();
        hal.pump(0, &mut out);
        while_a_batch_runs(&hal, child, &started, &release, || {
            for phase in 1..=3 { hal.report_domain(domain, domain_state::COMPILING, phase, 0.0, "load"); }
            hal.report_domain(domain, domain_state::CRASHED, 0, 0.0, "no such app");
            hal.report_domain(domain, domain_state::COMPILING, 9, 0.0, "late");
        });
        hal.report_domain(domain, domain_state::RUNNING, 9, 0.0, "later");
        let n = hal.pump(0, &mut out);
        let told: Vec<_> = store.reader(n, out.arena_len).filter_map(|(_, e)| match e {
            HalEvent::DomainState { domain: d, state, phase, .. } if d == domain => Some((state, phase)),
            _ => None,
        }).collect();
        assert_eq!(told.last(), Some(&(domain_state::CRASHED, 0)), "{told:?}");
        assert!(told.iter().all(|&(_, phase)| phase <= 3), "{told:?}");
        hal.with_world(|w| assert!(w.session(domain).is_none()));
    }

    #[test]
    fn a_wait_for_the_state_counts_for_its_session_and_the_hold_names_its_call() {
        const HOLD: Duration = Duration::from_millis(20);
        let (hal, parent, child, ..) = busy();
        let waited = |sid| hal.session_view(sid).unwrap().live.wait_ns();
        hal.take_longest_hold();
        assert_eq!((waited(parent), waited(child)), (0, 0));
        let start = std::time::Instant::now();
        // (on a busy machine the caller may come only after the release: hold it again)
        for _ in 0..20 {
            let (held, line) = (hal.state(), line!());
            let calling = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let (hal, calling) = (&hal, &calling);
                scope.spawn(move || { calling.wait(); hal.submit(&CmdWriter::new(parent).buf()); });
                calling.wait();
                std::thread::sleep(HOLD);
                drop(held);
            });
            let hold = hal.take_longest_hold().unwrap();
            assert!(hold.ns >= HOLD.as_nanos() as u64);
            assert_eq!((hold.site.file(), hold.site.line()), (file!(), line));
            if waited(parent) > 0 { break; }
        }
        assert!(waited(parent) > 0 && waited(parent) <= start.elapsed().as_nanos() as u64);
        assert_eq!(waited(child), 0);
    }

    /// Every interleaving of [`Hal::post`] and the holder's release, one shared step at a time.
    mod model {
        use std::collections::HashSet;

        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        enum Step { Push, Look, TryLock, Apply, Unlock, Done }

        #[derive(Clone, PartialEq, Eq, Hash, Debug)]
        struct World { boxed: u8, applied: u8, held_by: Option<usize>, at: [Step; 3] }

        /// The holder starts with the state held, the two posters with a message each.
        fn start() -> World {
            World { boxed: 0, applied: 0, held_by: Some(0), at: [Step::Apply, Step::Push, Step::Push] }
        }

        fn step(w: &World, who: usize, look_again: bool) -> World {
            let mut w = w.clone();
            w.at[who] = match w.at[who] {
                Step::Push => { w.boxed += 1; Step::Look }
                Step::Look => if w.boxed == 0 { Step::Done } else { Step::TryLock },
                Step::TryLock => if w.held_by.is_some() { Step::Done } else { w.held_by = Some(who); Step::Apply },
                Step::Apply => { w.applied += w.boxed; w.boxed = 0; Step::Unlock }
                Step::Unlock => { assert_eq!(w.held_by.take(), Some(who)); if look_again { Step::Look } else { Step::Done } }
                Step::Done => unreachable!(),
            };
            w
        }

        /// The end states with a message left behind.
        fn lost(look_again: bool) -> usize {
            let (mut seen, mut open, mut lost, mut ends) = (HashSet::new(), vec![start()], 0, 0);
            while let Some(w) = open.pop() {
                if !seen.insert(w.clone()) { continue; }
                let running: Vec<_> = (0..3).filter(|&who| w.at[who] != Step::Done).collect();
                if running.is_empty() {
                    ends += 1;
                    assert!(w.held_by.is_none());
                    lost += usize::from(w.applied != 2 || w.boxed != 0);
                }
                open.extend(running.into_iter().map(|who| step(&w, who, look_again)));
            }
            assert!(ends > 0);
            lost
        }

        #[test]
        fn no_interleaving_of_posts_and_a_release_leaves_a_message_behind() {
            assert_eq!(lost(true), 0);
            assert_ne!(lost(false), 0, "the model finds what the look after the release is for");
        }
    }

    /// The real thing: posters against holders, with nobody left to take the state afterwards.
    #[test]
    fn posts_under_contention_are_all_applied_once_and_in_order() {
        const POSTERS: u32 = 4;
        const EACH: u32 = 2_000;
        let hal = Hal::new();
        let parent = hal.open(&OpenReq { backend: backend_id::HEADLESS, ..Default::default() }).session;
        let domains: Vec<u32> = (0..POSTERS).map(|n| hal.with_world(|w| w.start_domain(parent, n, String::new(), String::new())).domain).collect();
        std::thread::scope(|scope| {
            for &domain in &domains {
                let hal = &hal;
                scope.spawn(move || for phase in 1..=EACH { hal.report_domain(domain, domain_state::COMPILING, phase, 0.0, ""); });
            }
            scope.spawn(|| for _ in 0..EACH { hal.now(); });
        });
        assert!(hal.inbox.is_empty());
        let world = &hal.state().world;
        for &domain in &domains { assert_eq!(world.domain(domain).unwrap().phase, EACH); }
    }

    #[test]
    fn merged_events_keep_the_queue_rules() {
        let mut published = EventQueue::new();
        let mut queued = EventQueue::new();
        let frame = |q: &mut EventQueue, frame| q.child_frame(Id { index: 1, gen: 1 }, 7, Id { index: 2, gen: 1 }, frame);
        frame(&mut published, 1);
        frame(&mut queued, 2);
        queued.wake();
        published.merge(&mut queued);
        assert!(queued.is_empty());
        let mut store = EventStore::new(1, 8, 1024);
        let mut out = store.buf();
        let n = published.drain_into(&mut out);
        let got: Vec<_> = store.reader(n, out.arena_len).map(|(_, e)| e).collect();
        assert!(matches!(got[..], [HalEvent::ChildFrame { frame: 2, .. }, HalEvent::Wake {}]), "{got:?}");
    }
}

#[cfg(all(test, any(all(target_os = "linux", not(makepad_os)), target_os = "android")))]
mod open_file_limit_tests {
    #[test]
    fn a_hal_lifts_the_soft_open_file_limit_to_the_hard_one() {
        let _hal = super::Hal::new();
        {
            let limits = std::fs::read_to_string("/proc/self/limits").unwrap();
            let line = limits.lines().find(|l| l.starts_with("Max open files")).unwrap();
            let v: Vec<&str> = line.split_whitespace().collect();
            assert_eq!(v[3], v[4], "soft limit not raised: {line}");
            let (open, soft) = super::open_files().unwrap();
            assert!(open > 0 && soft.to_string() == v[3]);
        }
    }
    #[test]
    fn the_file_limit_check_keeps_a_margin() {
        assert!(!super::at_file_limit(200, 1024));
        assert!(super::at_file_limit(1008, 1024), "16 left counts as the limit");
        assert!(super::at_file_limit(1024, 1024));
        assert!(!super::at_file_limit(1024, 524288));
    }
}

/// The backend's capabilities with what the HAL itself adds: a remote headset slot
/// (`xr_remote`) under any GPU backend.
fn backend_info_of(b: &dyn Backend) -> HalInfo {
    let mut info = b.info();
    info.flags |= xr_remote::info_flags();
    info
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The process's Hal ([`Hal::global`]).
static GLOBAL: OnceLock<Arc<Hal>> = OnceLock::new();

/// The process's exit ends the global Hal's backend first ([`Hal::before_exit`]) in every way the
/// process ends, a host that never calls it among them: a test binary exits when its harness's
/// main returns, with the GPU frames of its last sessions still in the driver workers, and
/// exit() then ran the driver's exit handlers under them (a SIGSEGV in a batch's completion).
/// Registered once the backend, and with it the driver, is made: exit() runs the handlers
/// last registered first, so this one runs before those the driver registered as it loaded.
/// The C library's list only, not the process's exit work (`makepad_core_util::process_end`): a
/// process that ends that way stopped the HAL already (a native app's `run_app`), or hosts it
/// (the JIT, whose own exit work still draws and reads the run's window: stopped first, the runs
/// of `makepad run` ended with 1).
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "macos"))]
fn before_exit_at_exit() {
    extern "C" { fn atexit(f: extern "C" fn()) -> i32; }
    extern "C" fn at_exit() { if let Some(hal) = GLOBAL.get() { hal.before_exit(); } }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| { unsafe { atexit(at_exit) }; });
}
#[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "macos")))]
fn before_exit_at_exit() {}

#[relax_api::relax_api(loader = "the loader's HAL: JIT code reaches it through the `hal_*` ops")]
impl Hal {
    #[relax_api::relax_api(loader = "the loader makes the one HAL: JIT code reaches it through the `hal_*` ops (`makepad_hal::hal_open` opens a session)")]
    pub fn new() -> Arc<Hal> {
        raise_open_file_limit();
        Arc::new_cyclic(|me| Hal {
            me: me.clone(),
            state: Mutex::new(State { world: World::new(), backend: None, backend_inits: 0, exited: false, inventory: Arc::new([]), inventory_due: None }),
            sig: Default::default(),
            next_req: AtomicU32::new(1),
            runners: Mutex::new(Default::default()),
            domain_host: Mutex::new(None),
            registered: Mutex::new(Vec::new()),
            making: Default::default(),
            made: Default::default(),
            completions: Default::default(),
            retiring: Default::default(),
            inbox: Default::default(),
            board: Default::default(),
            longest_hold: Default::default(),
            around: AroundHold { taken: |guard| guard.apply_posts(), released: state_released },
        })
    }

    #[relax_api::relax_api(loader = "the loader's one HAL: JIT code reaches it through the `hal_*` ops (`makepad_hal::hal_open` opens a session)")]
    pub fn global() -> &'static Hal {
        GLOBAL.get_or_init(Hal::new)
    }

    /// The state, held until the guard drops.
    #[track_caller]
    pub(crate) fn state(&self) -> StateGuard<'_> {
        StateGuard::new(lock(&self.state), self)
    }

    /// [`Hal::state`] for a call of `session`'s: the time it waits counts as the session's
    /// ([`LiveCounts::wait_ns`]).
    #[track_caller]
    fn state_for(&self, session: u32) -> StateGuard<'_> {
        if let Some(guard) = self.state_now() { return guard; }
        let t0 = std::time::Instant::now();
        let guard = self.state();
        if let Some(s) = guard.world.session(session) { s.published.live.waited(t0.elapsed()); }
        guard
    }

    /// The state, if nobody holds it.
    #[track_caller]
    fn state_now(&self) -> Option<StateGuard<'_>> {
        match self.state.try_lock() {
            Ok(g) => Some(StateGuard::new(g, self)),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(StateGuard::new(e.into_inner(), self)),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Tells the HAL something and never waits for it: applied now when the state is free, else by
    /// who holds it, before it is free for anyone else. One thread's messages are applied in their
    /// order, and a thread that takes the state finds all it posted applied.
    pub fn post(&self, msg: HostMsg) {
        // (the message, and what applying the others makes, outlive a poster that is a program)
        let _host = relax_api::host_op();
        self.inbox.push(msg);
        self.drain_if_free(After::default());
    }

    /// Applies what was posted, unless the state is held: then its release does. The poster puts
    /// its message in the box and then looks at the lock; the holder lets go of the lock and then
    /// looks in the box (here). In the one order of those four steps at least one finds the
    /// other's, so no message stays behind.
    ///
    /// `after` is what the operation before left to do: it goes first, an app's start before the
    /// stop that was posted meanwhile.
    fn drain_if_free(&self, mut after: After) {
        loop {
            fence(Ordering::SeqCst);
            if self.inbox.is_empty() { break; }
            let Some(mut guard) = self.state_now() else { break };
            guard.release();
            after.append(std::mem::take(&mut guard.after));
        }
        self.deliver(after);
    }

    /// The state for `sid`'s pump, or None while another call holds it: the pump is then
    /// registered to look again when that call releases it.
    #[track_caller]
    fn try_state(&self, sid: u32) -> Option<StateGuard<'_>> {
        if let Some(guard) = self.state_now() { return Some(guard); }
        {
            let mut sig = lock(&self.sig.signal);
            if !sig.contended.contains(&sid) {
                sig.contended.push(sid);
            }
        }
        // the holder may have released before this pump was registered
        let guard = self.state_now()?;
        // the host's registration is every host thread's ([`Hal::state_timeout`]): another may
        // still wait on it
        if sid != session::HOST { lock(&self.sig.signal).contended.retain(|&id| id != sid); }
        Some(guard)
    }

    // ---- the four ops

    /// Opens an unprivileged session on the requested backend; `session == 0` in the answer =
    /// refused. A non-zero `app_key` of an already open session closes that session first. A
    /// request naming a `parent` is accepted only as the opening of a domain that parent
    /// started with `DomainStart` (its `app_key` is the proof).
    #[relax_api::relax_api(loader = "JIT code opens a session with `makepad_hal::hal_open`")]
    pub fn open(&self, req: &OpenReq) -> HalInfo {
        self.open_as(req, Caps::default(), false, false)
    }

    /// The host's open: like [`Hal::open`] with capabilities, and `req.parent` taken as given.
    #[relax_api::relax_api(loader = "the host's open of a domain: JIT code opens a session with `makepad_hal::hal_open`")]
    pub fn open_domain(&self, req: &OpenReq, caps: Caps) -> HalInfo {
        self.open_as(req, caps, true, false)
    }

    /// Opens the host's permanent session on the same backend its apps will use.
    /// Session 0 is never lent or closed; only its windows are lent.
    #[relax_api::relax_api(loader = "the host's own session: JIT code opens a session with `makepad_hal::hal_open`")]
    pub fn open_host(&self, req: &OpenReq) -> HalInfo {
        self.open_as(req, Caps { privileged: true }, true, true)
    }

    fn open_as(&self, req: &OpenReq, caps: Caps, trusted: bool, host_session: bool) -> HalInfo {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        backend::linux::atspi::start();
        let mut req_val = *req;
        let auxiliary = !host_session && req_val.flags & open_flags::AUXILIARY != 0;
        if auxiliary {
            req_val.parent = 0;
            req_val.app_key = 0;
            req_val.flags |= open_flags::OFFSCREEN_WINDOWS;
        }
        let req = &req_val;
        let caps = if auxiliary { Caps::default() } else { caps };
        let refused = HalInfo { backend: backend_id::NONE, ..Default::default() };
        // (what is made and not used ends after the state is free, and before the next open looks)
        let mut making = Making::Idle;
        let mut made = Unused(None);
        let mut guard = self.state();
        // The window system's events are the news themselves: the pumps wake without a `Wake`.
        // A GPU result is news for the session it belongs to, and a window frame also for the
        // sessions that hear of that session's window frames.
        let ctx = BackendCtx {
            flags: req.flags,
            wake: Doorbell::all(&self.sig, true),
            notify: Doorbell::all(&self.sig, false),
            sessions: SessionBells::new(&self.sig, &guard.world.listeners),
        };
        if guard.backend.is_none() && !guard.exited {
            drop(guard);
            making = self.making(req.backend);
            if matches!(making, Making::Refused) { return refused; }
            // another open may have made it meanwhile
            let wanted = { let st = self.state(); st.backend.is_none() && !st.exited };
            if wanted { made.0 = self.make_backend(req.backend, &ctx); }
            guard = self.state();
        }
        let st = &mut *guard;
        match &st.backend {
            // AUTO takes the backend the first open selected
            Some((id, _)) if *id != req.backend && req.backend != backend_id::AUTO => return refused,
            Some(_) => {}
            None if st.exited => return refused,
            None => match made.0.take() {
                Some(b) => {
                    // Linux names its shell in `connect`; offscreen (hidden) windows have no shell.
                    #[cfg(not(target_arch = "wasm32"))]
                    if b.info().backend != backend_id::HEADLESS {
                        let offscreen = req.flags & open_flags::OFFSCREEN_WINDOWS != 0;
                        if offscreen || !cfg!(all(target_os = "linux", not(makepad_os))) {
                            *backend::shell::snapshot() = if offscreen {
                                backend::shell::Snapshot::new("offscreen", "hidden windows: no shell or WM".into())
                            } else {
                                backend::shell::Snapshot::new(std::env::consts::OS, String::new())
                            };
                        }
                    }
                    st.world.surfaces = b.embedded_surfaces();
                    st.backend = Some((b.info().backend, b));
                    st.backend_inits += 1;
                    st.inventory_due = None;
                    if GLOBAL.get().is_some_and(|hal| std::ptr::eq(&**hal, self)) { before_exit_at_exit(); }
                    // a remote headset slot's XR window events wake the pumps like the backend's
                    xr_remote::set_wake(ctx.notify.clone());
                }
                None => return refused,
            },
        }
        drop(making);
        // the font service's workers wake the pumps when they have glyphs to deliver
        if st.world.font_notify.is_none() {
            st.world.font_notify = Some(ctx.notify.clone());
        }
        let mut info = backend_info_of(&*st.backend.as_ref().expect("backend").1);
        st.world.max_texture = info.max_texture;
        if req.parent != 0 || req.flags & open_flags::OFFSCREEN_WINDOWS != 0 {
            info.flags &= !info_flags::DIRECT_DISPLAY;
        }
        let parent_dpi = st.world.domain_dpi(req.parent);
        if req.parent != 0 && parent_dpi.is_none() {
            return refused;
        }
        // A child's pixel density belongs to its compositor, not its own DPI hint.
        info.dpi = if req.parent != 0 { parent_dpi.expect("parent checked") }
            else if req.dpi_hint > 0.0 { req.dpi_hint } else { parent_dpi.unwrap_or(info.dpi) };
        let mut replaced = None;
        let id = if host_session {
            session::HOST
        } else if let Some(domain) = st.world.domain_waiting(req.app_key, req.parent) {
            domain
        } else if req.parent != 0 {
            if !trusted { return refused; }
            st.world.open_session(req.app_key, req.parent, false, info.dpi)
        } else {
            // a relaunch of the same app: the old session goes first
            if let Some(old) = st.world.session_with_key(req.app_key) {
                replaced = Some(old);
                st.world.schedule_close(old, CloseAs::Quit);
                for (closed, _) in self.settle(st) {
                    lock(&self.sig.signal).forget(closed);
                }
            }
            st.world.open_session(req.app_key, 0, false, info.dpi)
        };
        if let Some(s) = st.world.session_mut(id) {
            s.privileged = caps.privileged;
            s.auxiliary = auxiliary;
        }
        #[cfg(target_os = "macos")]
        if info.backend == backend_id::METAL && req.flags & (open_flags::QUIET_CLOSE | open_flags::OFFSCREEN_WINDOWS) == open_flags::QUIET_CLOSE {
            backend::apple::shell::Shared::global().set_quiet_close(id);
        }
        let backend = &mut st.backend.as_mut().expect("backend").1;
        backend.session_opened(&mut st.world, id);
        if let Some(mut own) = backend.session_info(&st.world, id) {
            own.flags |= xr_remote::info_flags();
            if req.parent != 0 || req.flags & open_flags::OFFSCREEN_WINDOWS != 0 {
                own.flags &= !info_flags::DIRECT_DISPLAY;
            }
            own.dpi = info.dpi;
            info = own;
        }
        lock(&self.sig.signal).start(id);
        let launched_domain = st.world.domain(id).is_some();
        if launched_domain || st.world.session(id).is_some_and(|s| s.parent != 0) {
            st.world.attach_domain(id, info.dpi);
        }
        // A DomainStart child draws the window controls for its parent. A
        // standalone embedded surface need not belong to a window manager.
        if launched_domain && req.parent != 0 { info.flags |= info_flags::WM_HOSTED; }
        info.session = id;
        info.flags &= !(info_flags::PRIVILEGED | info_flags::EMBEDDED);
        if caps.privileged { info.flags |= info_flags::PRIVILEGED; }
        if req.parent != 0 { info.flags |= info_flags::EMBEDDED; }
        if let Some(s) = st.world.session_mut(id) {
            s.dpi = info.dpi;
            if !auxiliary {
                s.events.startup();
                #[cfg(any(makepad_os, test))]
                if let Some(host) = audio_host::registered() {
                    s.events.audio_devices(&media::pack_audio_devices(&host.list_devices()));
                }
            }
        }
        self.finish(guard, &[id]);
        // (the new app may not run while the old one's audio callback still does)
        if let Some(old) = replaced { self.wait_retired(old); }
        info
    }

    fn factories(&self) -> Vec<(u32, Arc<BackendFactory>)> { lock(&self.registered).clone() }

    /// Makes the backend an open names, with the state free. None says why not.
    fn make_backend(&self, id: u32, ctx: &BackendCtx) -> Option<Box<dyn Backend>> {
        may_wait();
        match id {
            #[cfg(makepad_os)]
            backend_id::AUTO => {
                for (reg_id, factory) in self.factories() {
                    match factory(ctx) {
                        Ok(b) => return Some(b),
                        Err(e) => eprintln!("[hal] backend {reg_id}: {e}"),
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                { *backend::shell::snapshot() = backend::shell::Snapshot::new("headless", "no registered backend available".into()); }
                Some(Box::new(Headless::default()))
            }
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            backend_id::AUTO => match backend::linux::open(ctx.flags, ctx.wake.clone(), ctx.sessions.clone(), ctx.notify.clone()) {
                Ok(b) => Some(b),
                Err(e) => { eprintln!("[hal] {e}"); None }
            },
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            backend_id::GL => match backend::gl::GlBackend::new(ctx.flags, ctx.wake.clone(), ctx.notify.clone()) {
                Ok(gl) => Some(Box::new(gl)),
                Err(e) => {
                    eprintln!("[hal-gl] {e}");
                    if ctx.flags & open_flags::OFFSCREEN_WINDOWS == 0 { backend::linux::stop_main_loop(); }
                    None
                }
            },
            backend_id::HEADLESS => {
                #[cfg(not(target_arch = "wasm32"))]
                { *backend::shell::snapshot() = backend::shell::Snapshot::new("headless", "headless backend requested".into()); }
                Some(Box::new(Headless::default()))
            },
            #[cfg(target_vendor = "apple")]
            backend_id::METAL => backend::apple::Metal::new(ctx.flags, ctx.sessions.clone(), ctx.notify.clone()).map(|m| Box::new(m) as Box<dyn Backend>),
            #[cfg(windows)]
            backend_id::D3D11 => match backend::windows::D3d11::new(ctx.flags, ctx.wake.clone(), ctx.notify.clone()) {
                Ok(d) => Some(Box::new(d)),
                Err(e) => { eprintln!("[hal-d3d11] {e}"); None }
            },
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            backend_id::VULKAN => match backend::vulkan::Vulkan::new(ctx.flags, ctx.sessions.clone(), ctx.notify.clone()) {
                Ok(v) => Some(Box::new(v)),
                Err(e) => { eprintln!("[hal-vulkan] {e}"); None }
            },
            #[cfg(target_os = "android")]
            // the Activity's events and frame callbacks make the pumps look (no `Wake` for every
            // app); a GPU result its own session's
            backend_id::AUTO | backend_id::VULKAN | backend_id::GL => match backend::android::open(id, ctx.flags, ctx.sessions.clone(), ctx.wake.clone(), ctx.notify.clone()) {
                Ok(b) => Some(b),
                Err(e) => { eprintln!("[hal-android] {e}"); None }
            },
            // a backend made outside this crate, by the id it was registered under
            _ => {
                let (_, factory) = self.factories().into_iter().find(|(known, _)| *known == id)?;
                match factory(ctx) {
                    Ok(b) => Some(b),
                    Err(e) => { eprintln!("[hal] backend {id}: {e}"); None }
                }
            }
        }
    }

    /// The right to make the backend, once nobody else does. A factory that opens a session gets
    /// the headless backend only: any other is the one its thread is making.
    fn making(&self, id: u32) -> Making<'_> {
        let mut by = self.wait_made();
        if by.is_some() { return if id == backend_id::HEADLESS { Making::Idle } else { Making::Refused }; }
        *by = Some(this_thread());
        Making::Held(self)
    }

    /// Waits until no other thread makes a backend.
    fn wait_made(&self) -> MutexGuard<'_, Option<usize>> {
        may_wait();
        let me = this_thread();
        let mut by = lock(&self.making);
        while by.is_some_and(|by| by != me) { by = self.made.wait(by).unwrap_or_else(|e| e.into_inner()); }
        by
    }

    /// Runs the queued closes, the backend first so it can free its side; returns (session,
    /// made again by a relaunch).
    fn settle(&self, st: &mut State) -> Vec<(u32, bool)> {
        let mut closed = Vec::new();
        while let Some((id, how)) = st.world.pop_close() {
            if let Some((_, b)) = st.backend.as_mut() {
                b.session_closed(&mut st.world, id);
            }
            #[cfg(any(makepad_os, test))]
            if let Some(host) = audio_host::registered() {
                st.world.entry_changes.extend(host.session_closed(id));
            }
            lock(&self.retiring).extend(st.world.entry_changes.drain(..).map(|entry| (id, entry)));
            self.end_completions(id);
            let relaunched = matches!(how, CloseAs::Relaunch);
            st.world.finish_close(id, how);
            closed.push((id, relaunched));
        }
        closed
    }

    /// Whether no block runs an audio entry of the closed `session` any more; the entries nothing
    /// uses are let go. Never waits.
    pub fn retired(&self, session: u32) -> bool {
        let mut retiring = lock(&self.retiring);
        retiring.retain_mut(|(_, entry)| !entry.try_finish());
        !retiring.iter().any(|(id, _)| *id == session)
    }

    /// Waits until the audio entries of a closed session are done: what they use may then be
    /// freed, down to their code. The one who frees it waits, never who holds the state: the block
    /// that still runs may be calling the HAL. A block that never returns ends with its app's code,
    /// so who ends the app does that first, or closes with [`Hal::begin_close`] and waits elsewhere.
    pub fn wait_retired(&self, session: u32) {
        may_wait();
        while !self.retired(session) { std::thread::sleep(Duration::from_millis(1)); }
    }

    /// Ends an operation on the world and lets the state go ([`Hal::deliver`] does the rest).
    fn finish(&self, mut guard: StateGuard<'_>, notify: &[u32]) {
        guard.settle();
        guard.after.notify.extend_from_slice(notify);
    }

    /// After an operation on the world, with the state free: the sessions that got events are
    /// woken, the host is asked for what the commands requested, finished automation runs report.
    fn deliver(&self, after: After) {
        let After { due, notify, closed, calls } = after;
        if !due { return; }
        self.sig.notify(&notify);
        for (id, relaunched) in closed {
            #[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
            desktop_capture::session_closed(id);
            if !relaunched {
                lock(&self.sig.signal).forget(id);
            }
            self.finish_runner(id);
        }
        if calls.is_empty() { return; }
        // Stopping or relaunching an app waits for its threads and frees its heap: never on the caller's
        // thread (a window manager's render thread would stall for the whole teardown). Starts already
        // run on the host's loader threads.
        let off_thread = relax_api::env::var_os("MAKEPAD_SYNC_STOP").is_none()
            && calls.iter().any(|c| matches!(c, session::HostCall::Stop { .. } | session::HostCall::Relaunch(_)));
        // the thread runs them on this instance (not the process-wide one: a test's or a runner's
        // own Hal has its own domain host)
        if let Some(hal) = self.me.upgrade().filter(|_| off_thread) {
            let _ = std::thread::Builder::new().name("hal-host-calls".into()).spawn(move || {
                let t0 = std::time::Instant::now();
                hal.run_host_calls(calls);
                if relax_api::env::var_os("MAKEPAD_FRAME_LOG").is_some() { eprintln!("[hal] domain stop/relaunch host calls took {:.0} ms (off the caller's thread)", t0.elapsed().as_secs_f64() * 1e3); }
            });
            return;
        }
        let t0 = std::time::Instant::now();
        self.run_host_calls(calls);
        if relax_api::env::var_os("MAKEPAD_FRAME_LOG").is_some() { eprintln!("[hal] host calls took {:.0} ms on the caller's thread", t0.elapsed().as_secs_f64() * 1e3); }
    }

    fn run_host_calls(&self, calls: Vec<session::HostCall>) {
        for mut call in calls {
            // the host frees the ended app's memory
            match &call {
                session::HostCall::Stop { domain, .. } => self.wait_retired(*domain),
                session::HostCall::Relaunch(launch) => self.wait_retired(launch.domain),
                session::HostCall::Start(_) => {}
            }
            let host = lock(&self.domain_host).clone();
            if let session::HostCall::Relaunch(l) = &mut call {
                if host.as_ref().is_some_and(|h| !h.can_reuse_domain(l.domain)) {
                    // Old threads must never pump events or submit commands to
                    // the replacement. Retire the old session and its key too.
                    let previous = l.domain;
                    let mut guard = self.state();
                    guard.world.schedule_close(previous, CloseAs::Exit("relaunch".into()));
                    self.finish(guard, &[]);
                    let mut guard = self.state();
                    if !guard.world.session(l.parent).is_some_and(|parent| !parent.closing) {
                        self.finish(guard, &[]);
                        continue;
                    }
                    *l = guard.world.start_domain(l.parent, l.req, l.app.clone(), l.args.clone());
                    self.finish(guard, &[]);
                    if let Some(h) = &host { h.domain_replaced(previous, l.domain); }
                } else {
                    let mut guard = self.state();
                    guard.world.relaunch_domain(l.domain);
                    self.finish(guard, &[]);
                }
            }
            let (domain, result) = match (call, host) {
                (session::HostCall::Stop { domain, mode }, Some(h)) => {
                    h.stop(domain, mode);
                    continue;
                }
                (session::HostCall::Stop { .. }, None) => continue,
                (session::HostCall::Start(l), Some(h)) => (l.domain, h.start(l)),
                (session::HostCall::Relaunch(l), Some(h)) => (l.domain, h.relaunch(l)),
                (session::HostCall::Start(l) | session::HostCall::Relaunch(l), None) => (l.domain, Err("no domain host is registered".to_string())),
            };
            if let Err(msg) = result {
                self.report_domain(domain, domain_state::CRASHED, 0, 0.0, &msg);
            }
        }
    }

    /// Registers the host that starts, stops and relaunches domains' apps.
    pub fn set_domain_host(&self, host: Arc<dyn DomainHost>) {
        *lock(&self.domain_host) = Some(host);
    }

    /// Registers a backend made outside this crate under `id`: an open that names `id` makes it
    /// with `make` (once: the Hal keeps one backend), and its `info().backend` answers `id`. A
    /// platform's own backend ids are never looked up here; registering an id again replaces
    /// its factory for the opens that follow. The factory runs with the Hal free: only other
    /// opens wait for it. It may open a session itself, on the headless backend: that is then the
    /// Hal's one backend, and what the factory made is dropped.
    pub fn register_backend(&self, id: u32, make: BackendFactory) {
        let mut registered = lock(&self.registered);
        registered.retain(|(known, _)| *known != id);
        registered.push((id, Arc::new(make)));
    }

    /// The host reports a domain's progress (`domain_state::COMPILING` with a phase and percent),
    /// its crash or its exit; the parent hears `DomainState`. A crash or exit frees the session
    /// (its windows leave the parent, children go with it). A [`Hal::post`]: it never waits.
    pub fn report_domain(&self, domain: u32, state: u32, phase: u32, pct: f32, msg: &str) {
        let _host = relax_api::host_op();
        self.post(HostMsg::Report { domain, state, phase, pct, msg: msg.to_string() });
    }

    /// How many backend instances this Hal has created (1 once opened, however many relaunches).
    pub fn backend_inits(&self) -> u32 {
        self.state().backend_inits
    }

    /// The backend this Hal runs (`backend_id`) and its shader dialect, once one is open.
    #[relax_api::relax_api(loader = "the loader's HAL: JIT code reads its backend from the answer of `makepad_hal::hal_open`")]
    pub fn backend_info(&self) -> Option<HalInfo> {
        let mut info = *self.board.inventory().first()?;
        info.flags |= xr_remote::info_flags();
        Some(info)
    }

    /// Ready GPU adapters, the backend's own first, as of the last second the HAL was used.
    /// Querying inventory never powers up a device, and never waits for the HAL.
    pub fn adapter_infos(&self) -> Arc<[HalInfo]> {
        self.board.inventory()
    }

    /// The sessions, in ascending id order: a reader never waits for the HAL.
    pub fn session_views(&self) -> Arc<[SessionView]> {
        self.board.sessions()
    }

    /// One of [`Hal::session_views`].
    pub fn session_view(&self, session: u32) -> Option<SessionView> {
        self.board.session(session)
    }

    /// The longest the state was held since the last call, and by whom.
    pub fn take_longest_hold(&self) -> Option<StateHold> {
        self.longest_hold.take()
    }

    /// Executes a batch. The slices in `buf` are read during this call only.
    pub fn submit(&self, buf: &CmdBuf) {
        let sid = buf.session;
        // SAFETY: the slices are borrowed for this call (hal_submit contract)
        let Some(view) = (unsafe { buf.view() }) else {
            if let Some(s) = self.state_for(sid).world.session_mut(sid) {
                s.stats.bad_bufs += 1;
            }
            return;
        };
        // the batch's long driver work (pipeline variants its frames use first) runs on this
        // session's thread before the batch, without the lock: only this session waits for it
        let ahead = {
            let mut guard = self.state_for(sid);
            let st = &mut *guard;
            st.backend.as_mut().and_then(|(_, b)| b.work_ahead(&st.world, sid, &view))
        };
        if let Some(work) = ahead {
            work();
        }
        let mut guard = self.state_for(sid);
        let st = &mut *guard;
        match st.world.session_mut(sid) {
            None => return,
            // closing, or a domain whose app has not (re)opened it: nothing of this caller counts
            Some(s) if s.closing || !s.attached => {
                s.stats.denied += 1;
                return;
            }
            Some(_) => {}
        }
        let Some((_, b)) = st.backend.as_mut() else { return };
        b.submit(&mut st.world, sid, &view);
        // its windows may have changed: who hears of its window frames
        st.world.update_listeners(sid);
        let (quit, entries) = st.world.session_mut(sid).map_or((false, Vec::new()), |s| (s.quit, std::mem::take(&mut s.entry_changes)));
        // `Quit` ends the session: the same free path as `close`
        if quit {
            st.world.schedule_close(sid, CloseAs::Quit);
        }
        self.finish(guard, &[sid]);
        // when this returns the caller may free what the audio entries it replaced use
        if !entries.is_empty() {
            may_wait();
            for entry in entries { entry.finish(); }
        }
        if quit { self.wait_retired(sid); }
    }

    /// An automation run of the closed session ends here: its summary (what the HAL holds after
    /// the close) goes out, and a failed run ends the process with status 1.
    fn finish_runner(&self, session: u32) {
        let run = lock(&self.runners).remove(&session);
        if let Some(run) = run {
            if !run.finish(self) {
                makepad_core_util::process_end::end(1);
            }
        }
    }

    /// Delivers events for `out.session`, waiting up to `timeout_ns` when there are none (woken
    /// early by [`Hal::wake`], an event for this session, or a due timer). Returns the event
    /// count. A turn steps the backend under the state lock; the pump blocks until there is news
    /// for its own session, so other sessions' traffic costs it no turn and an idle system none.
    /// While another session's call holds the state, a turn delivers the session's published
    /// events or waits for the release, the news or the deadline: never for that call.
    #[relax_api::relax_api(loader = "JIT code pumps with `makepad_hal::hal_pump`")]
    pub fn pump(&self, timeout_ns: u64, out: &mut EventBuf) -> u32 {
        let sid = out.session;
        let t0 = std::time::Instant::now();
        let deadline = t0.checked_add(Duration::from_nanos(timeout_ns)).unwrap_or_else(|| t0 + Duration::from_secs(86400 * 365));
        let cv = {
            let mut sig = lock(&self.sig.signal);
            sig.counts.entry(sid).or_default().calls += 1;
            sig.cv(sid)
        };
        // since when it finds the state held; a wait that ends with events held them up
        let mut held_since: Option<std::time::Instant> = None;
        loop {
            let seen = lock(&self.sig.signal).ticks(sid);
            let Some(mut guard) = self.try_state(sid) else {
                // another session's call holds the state: what was published for this session
                // goes out now, else the pump waits for the release, news or the deadline
                let published = {
                    let mut sig = lock(&self.sig.signal);
                    sig.counts.entry(sid).or_default().contended += 1;
                    sig.published.get(&sid).cloned()
                };
                if let Some(published) = published {
                    let woken = lock(&self.sig.signal).take_wake(sid);
                    let mut q = published.queue();
                    if woken {
                        q.wake();
                    }
                    if !q.is_empty() {
                        lock(&self.sig.signal).counts.entry(sid).or_default().delivered += 1;
                        return q.drain_into(out);
                    }
                }
                let now = std::time::Instant::now();
                let wait = deadline.saturating_duration_since(now);
                if wait.is_zero() {
                    out.arena_len = 0;
                    return 0;
                }
                held_since.get_or_insert(now);
                self.wait_news(sid, &cv, seen, wait);
                continue;
            };
            let held = held_since.take().map(|since| since.elapsed());
            let wait = {
                let st = &mut *guard;
                if let Some((_, b)) = st.backend.as_mut() {
                    b.step(&mut st.world, sid);
                    // embedded surfaces a step's frame completion retired leave the GPU
                    if let Some(gpu) = b.host_gpu() {
                        backend::exec::free_retired_surfaces(gpu, &mut st.world);
                    }
                    xr_remote::drain_events(sid, &mut st.world);
                    #[cfg(all(target_os = "linux", not(makepad_os)))]
                    hosted_native::drain_events(sid, &mut st.world);
                    // glyphs the font workers finished go to the atlas and to the sessions
                    if let Some(gpu) = b.host_gpu() {
                        font::service(gpu, &mut st.world);
                        font::trim(gpu, &mut st.world);
                    }
                }
                #[cfg(any(makepad_os, test))]
                if let Some((game, session)) = st.world.game_session(sid) {
                    game.deliver(session);
                }
                // A completion or a lent window's geometry can notify another session while
                // this pump steps the backend. Wake it now, even when no later submit follows.
                let notified = st.world.take_notified();
                if !notified.is_empty() {
                    self.sig.notify(&notified);
                }
                let woken = {
                    let mut sig = lock(&self.sig.signal);
                    sig.counts.entry(sid).or_default().turns += 1;
                    sig.take_wake(sid)
                };
                let now = st.world.now();
                // embedded windows' frames (no display link of their own) at display rate
                let embedded_due = st.world.deliver_embedded_frames(sid, now);
                let due = st.backend.as_ref().and_then(|(_, b)| b.next_due(&st.world, sid));
                let due = [due, embedded_due, font::trim_at(&st.world)].into_iter().flatten().min();
                if st.world.session(sid).is_none() {
                    // the session was ended under its app (killed, crashed, its parent closed):
                    // the app hears one quit request and ends its run
                    let mut sig = lock(&self.sig.signal);
                    sig.cvs.remove(&sid);
                    sig.counts.remove(&sid);
                    sig.published.remove(&sid);
                    drop(sig);
                    if st.world.take_ended(sid) {
                        let mut q = EventQueue::new();
                        q.set_time(now);
                        q.lifecycle(lifecycle::QUIT_REQUESTED);
                        return q.drain_into(out);
                    }
                    out.arena_len = 0;
                    return 0;
                }
                let Some(s) = st.world.session_mut(sid) else { return 0 };
                if woken {
                    s.events.set_time(now);
                    s.events.wake();
                }
                let mut q = s.published.queue();
                q.merge(&mut s.events);
                if !q.is_empty() {
                    if let Some(held) = held { s.published.live.waited(held); }
                    lock(&self.sig.signal).counts.entry(sid).or_default().delivered += 1;
                    return q.drain_into(out);
                }
                drop(q);
                // nothing yet: sleep until the deadline or the next timer (manual clocks do not
                // advance by sleeping, only by automation)
                let real = std::time::Instant::now();
                let mut wait = deadline.saturating_duration_since(real);
                if let (Some(d), None) = (due, st.world.clock.manual) {
                    wait = wait.min(Duration::from_nanos(d.saturating_sub(now)));
                }
                wait
            };
            drop(guard);
            if wait.is_zero() {
                out.arena_len = 0;
                return 0;
            }
            self.wait_news(sid, &cv, seen, wait);
        }
    }

    /// Blocks `sid`'s pump until it has news since `seen` or `wait` ends. Only its own events, a
    /// wake, an all-sessions look or the release of the state it found held end the wait early;
    /// a spurious condvar return waits on.
    fn wait_news(&self, sid: u32, cv: &Condvar, seen: Ticks, wait: Duration) {
        crate::may_wait();
        let until = std::time::Instant::now() + wait;
        let mut sig = lock(&self.sig.signal);
        loop {
            let now = sig.ticks(sid);
            if now != seen {
                let c = sig.counts.entry(sid).or_default();
                if now.wake_all != seen.wake_all || now.wake_one != seen.wake_one {
                    c.by_wake += 1;
                } else if now.per != seen.per {
                    c.by_event += 1;
                } else if now.all != seen.all {
                    c.by_all += 1;
                }
                // (else the state it found held was released: counted as `contended`)
                break;
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                sig.counts.entry(sid).or_default().by_timeout += 1;
                break;
            }
            sig = cv.wait_timeout(sig, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// What each open session's pump did so far, by cause (`hal pump`; tests).
    pub fn pump_counts(&self) -> Vec<(u32, PumpCounts)> {
        let sig = lock(&self.sig.signal);
        let mut v: Vec<_> = sig.counts.iter().map(|(id, c)| (*id, *c)).collect();
        v.sort_by_key(|(id, _)| *id);
        v
    }

    /// Wakes every session's blocked [`Hal::pump`] (any thread, never waits for the pumping
    /// thread); each gets a `Wake` event.
    pub fn wake(&self) {
        self.sig.notify_all(true);
    }

    /// Tests and automation: the backend handles its device as lost on its next step and replaces
    /// it (sessions hear `DeviceLost`, then `DeviceReset`). No effect on a backend without a
    /// device reset (`info_flags::DEVICE_RESET`: headless has none).
    pub fn simulate_device_loss(&self) {
        {
            let mut guard = self.state();
            if let Some((_, b)) = guard.backend.as_mut() {
                b.simulate_device_loss();
            }
        }
        self.wake();
    }

    /// The host ends the process next (its sessions are done, its app domains stopped): the
    /// backend leaves the Hal -- no call reaches it any more, no backend is made again -- and its
    /// driver threads stop and are joined (work in flight completes or is abandoned), so exit()
    /// never runs the driver's exit handlers under a thread inside the driver. Returns once
    /// they are gone. The last HAL call of every way the process ends: a host calls it where it
    /// ends, and the process's exit calls it for the global Hal (`before_exit_at_exit`); once is
    /// enough.
    pub fn before_exit(&self) {
        // a host may end the process without exit handlers after this (`_exit`, TerminateProcess),
        // which would leave the makepad-remote endpoint's socket and discovery file behind
        #[cfg(not(target_arch = "wasm32"))]
        makepad_remote_core::carrier::unix::withdraw();
        let backend = {
            let mut guard = self.state();
            guard.exited = true;
            guard.inventory_due = None;
            guard.backend.take()
        };
        // (an open that was making one finds that the process ends, and stops its threads)
        drop(self.wait_made());
        // outside the state lock: a worker's last jobs may still deliver to the sessions
        if let Some((_, mut b)) = backend {
            b.before_exit();
            self.end_all_completions();
            // the process ends: its GPU objects go with it (destroying them now would only be
            // more driver calls on the way out)
            std::mem::forget(b);
        }
    }

    /// A quit request waits for `session`'s next pump: queued (a DomainStop, the system's quit,
    /// automation), or the session ended under its app, which that pump tells it.
    pub fn quit_on_its_way(&self, session: u32) -> bool {
        self.board.session(session).is_some_and(|s| s.live.quit())
    }

    /// Wakes one session's pump (a `Wake` event for it alone).
    pub fn wake_session(&self, session: u32) {
        self.sig.wake_session(session)
    }

    /// The pixels of a window of the session as the GPU holds them now (the newest finished
    /// frame), for the host side: automation snapshots. `None` without a raster or a frame.
    /// The HAL is free while this waits for the GPU: other sessions submit and pump on. The frames
    /// it waited for are in the session's queue when it returns: its next pump delivers their
    /// `FrameDone`, whoever holds the HAL then. `None` too when the renderer does not answer in
    /// [`WINDOW_READ_LIMIT`].
    pub fn window_pixels(&self, session: u32, window: Option<Id>) -> Option<backend::Pixels> {
        let read = {
            let mut guard = self.state();
            let st = &mut *guard;
            let (_, b) = st.backend.as_mut()?;
            b.begin_window_read(&mut st.world, session, window)?
        };
        let pixels = read.wait(WINDOW_READ_LIMIT);
        let mut guard = self.state();
        let st = &mut *guard;
        if let Some((_, b)) = st.backend.as_mut() { b.deliver(&mut st.world); }
        let notified = st.world.take_notified();
        drop(guard);
        self.sig.notify(&notified);
        pixels
    }

    /// Capture on a host thread. Release the HAL before waiting for a GPU
    /// worker so other sessions can present and the owner can keep pumping.
    pub fn window_pixels_timeout(&self, session: u32, window: Option<Id>, timeout: Duration) -> Option<backend::Pixels> {
        let start = std::time::Instant::now();
        let read = {
            let mut guard = self.state_timeout(timeout)?;
            let st = &mut *guard;
            let (_, b) = st.backend.as_mut()?;
            b.begin_window_read(&mut st.world, session, window)?
        };
        read.wait(timeout.saturating_sub(start.elapsed()))
    }

    /// Read host metadata without waiting indefinitely behind a guest submit.
    #[track_caller]
    pub fn read_world<R>(&self, timeout: Duration, f: impl FnOnce(&World) -> R) -> Option<R> {
        Some(f(&self.state_timeout(timeout)?.world))
    }

    #[track_caller]
    fn state_timeout(&self, timeout: Duration) -> Option<StateGuard<'_>> {
        let start = std::time::Instant::now();
        loop {
            // A pipeline compile can hold the state longer than the whole
            // capture budget. Wait on releases without consuming app events.
            let released = lock(&self.sig.signal).ticks(session::HOST).released;
            let Some(guard) = self.try_state(session::HOST) else {
                let mut sig = lock(&self.sig.signal);
                let left = timeout.saturating_sub(start.elapsed());
                if left.is_zero() { return None }
                let cv = sig.cv(session::HOST);
                let wait = cv.wait_timeout_while(sig, left, |s| s.ticks(session::HOST).released == released);
                if wait.unwrap_or_else(|e| e.into_inner()).1.timed_out() { return None }
                continue;
            };
            return Some(guard);
        }
    }

    // ---- host / automation API (plain Rust, not relax ops)

    /// Puts an event into the session's queue, as if the OS had delivered it.
    pub fn inject(&self, session: u32, e: RawEvent) {
        self.post(HostMsg::Input { session, event: e });
    }

    /// Sets a manual clock: HAL time stops following the real one until [`Hal::clock_real`].
    pub fn clock_set(&self, ns: u64) {
        self.state().world.clock.manual = Some(ns);
        self.sig.notify_all(false);
    }

    /// Advances the manual clock (starting from now when it was real).
    pub fn clock_advance(&self, ns: u64) {
        let mut st = self.state();
        let now = st.world.now();
        st.world.clock.manual = Some(now + ns);
        drop(st);
        self.sig.notify_all(false);
    }

    pub fn clock_real(&self) {
        self.state().world.clock.manual = None;
        self.sig.notify_all(false);
    }

    pub fn now(&self) -> u64 {
        self.state().world.now()
    }

    /// Pushes events built with the queue's own constructors (those with payloads need its arena).
    pub fn with_events(&self, session: u32, f: impl FnOnce(&mut EventQueue)) {
        if let Some(s) = self.state().world.session_mut(session) {
            f(&mut s.events);
        }
        self.sig.notify(&[session]);
    }

    /// Blocks until `done` holds for the world (checked again at every frame, injected event and
    /// clock change); false on timeout.
    pub fn wait_until(&self, timeout: Duration, mut done: impl FnMut(&World) -> bool) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let seen = lock(&self.sig.signal).epoch;
            {
                let mut guard = self.state();
                let st = &mut *guard;
                if let Some((_, b)) = st.backend.as_mut() {
                    b.deliver(&mut st.world);
                }
                let notified = st.world.take_notified();
                let done = done(&st.world);
                drop(guard);
                if !notified.is_empty() {
                    self.sig.notify(&notified);
                }
                if done {
                    return true;
                }
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            let sig = lock(&self.sig.signal);
            if sig.epoch == seen {
                drop(self.sig.cv.wait_timeout(sig, left).unwrap_or_else(|e| e.into_inner()));
            }
        }
    }

    /// Blocks until the session has finished a frame with id >= `frame`; false on timeout.
    pub fn await_frame_done(&self, session: u32, frame: u64, timeout: Duration) -> bool {
        self.wait_until(timeout, |w| w.session(session).is_some_and(|s| s.last_frame_done >= frame))
    }

    /// Blocks until the session has answered `count` more frames than it had at the call.
    pub fn await_frames(&self, session: u32, count: u64, timeout: Duration) -> bool {
        let start = self.with_world(|w| w.session(session).map_or(0, |s| s.stats.frames));
        self.wait_until(timeout, |w| w.session(session).is_some_and(|s| s.stats.frames >= start + count))
    }

    /// Asks the app: a `Query` event carrying `request`, answered by a `QueryReply` command.
    /// Returns the reply bytes, or `None` when the app did not answer within `timeout`.
    pub fn query(&self, session: u32, request: &[u8], timeout: Duration) -> Option<Vec<u8>> {
        let req = self.next_req.fetch_add(1, Ordering::Relaxed);
        self.with_events(session, |q| q.query(req, request));
        self.wait_until(timeout, |w| w.session(session).is_none_or(|s| s.replies.iter().any(|r| r.0 == req)));
        let mut st = self.state();
        let s = st.world.session_mut(session)?;
        let i = s.replies.iter().position(|r| r.0 == req)?;
        Some(s.replies.swap_remove(i).1)
    }

    /// Closes a session (frees what it owns, returns lent objects to the host, closes its
    /// children first).
    pub fn close(&self, session: u32) -> bool {
        let closed = self.begin_close(session);
        // (its caller may free what the session's audio entries use)
        if closed { self.wait_retired(session); }
        closed
    }

    /// [`Hal::close`] without its wait: no audio entry of the session is called from here on, and
    /// what they use stays until the session is [`Hal::retired`].
    pub fn begin_close(&self, session: u32) -> bool {
        let mut guard = self.state();
        let st = &mut *guard;
        if session == session::HOST || st.world.session(session).is_none_or(|s| s.closing) {
            return false;
        }
        st.world.schedule_close(session, CloseAs::Exit("closed".into()));
        self.finish(guard, &[]);
        true
    }

    /// Runs `f` on the world (tests, the runner's queries), with every session's pending events
    /// in its queue ([`World::unpublish_all`]).
    #[track_caller]
    pub fn with_world<R>(&self, f: impl FnOnce(&mut World) -> R) -> R {
        let mut st = self.state();
        st.world.unpublish_all();
        f(&mut st.world)
    }

    /// What the font service did so far (zeros before the first font command).
    pub fn font_stats(&self) -> font::FontStats {
        self.state().world.fonts.as_ref().map(|f| f.stats()).unwrap_or_default()
    }

    /// What one session used of the font service.
    pub fn font_session_stats(&self, session: u32) -> font::SessionFontStats {
        self.state().world.fonts.as_ref().map(|f| f.session_stats(session)).unwrap_or_default()
    }

    /// The ledger report of one session; groups idle after `idle_frames` frames.
    pub fn report(&self, session: u32, idle_frames: u64) -> Option<ledger::Report> {
        let st = self.state();
        let s = st.world.session(session)?;
        Some(s.ledger.report(session, &s.strings, s.frame, idle_frames))
    }

    /// The reports of every session, merged.
    pub fn report_all(&self, idle_frames: u64) -> ledger::Report {
        let st = self.state();
        let mut all = ledger::Report::default();
        for id in st.world.session_ids() {
            if let Some(s) = st.world.session(id) {
                all.merge(s.ledger.report(id, &s.strings, s.frame, idle_frames));
            }
        }
        all
    }
}

// ------------------------------------------------------------------ the main thread

/// Schedules native host work on the process main thread without blocking the caller.
///
/// macOS integrations (for example an embedded browser) use this for initialization, commands
/// and their message pump. Call `expect_main_loop` before scheduling startup work. The HAL
/// starts AppKit for queued work even before a session opens, and serves it in common modes
/// during live resize and modal loops. Closures run once, in submission order, outside the HAL
/// state lock; they must not wait on a session. Results belong in a non-blocking mailbox.
/// Returns false without running the closure if this host has no main loop or it has stopped.
#[cfg(target_vendor = "apple")]
pub fn dispatch_main<F: FnOnce() + Send + 'static>(f: F) -> bool {
    // Generic over the caller's closure, so it is compiled where the caller is (relax compiles
    // it for JIT code): the closure is boxed here and crosses to the native op as a pointer and
    // two thunks, whichever side compiled it.
    let data = Box::into_raw(Box::new(f)) as usize;
    backend::apple::shell::dispatch_main_raw(data, main_run::<F> as extern "C" fn(usize) as usize, main_discard::<F> as extern "C" fn(usize) as usize)
}

#[cfg(target_vendor = "apple")]
extern "C" fn main_run<F: FnOnce()>(data: usize) {
    let f = unsafe { Box::from_raw(data as *mut F) };
    f()
}

#[cfg(target_vendor = "apple")]
extern "C" fn main_discard<F>(data: usize) {
    drop(unsafe { Box::from_raw(data as *mut F) })
}

/// Keeps the main loop serving native callbacks until asynchronous teardown has completed.
/// Acquire before queuing work, then drop on its final completion. Returns `None` after stop.
#[cfg(target_vendor = "apple")]
pub use backend::apple::shell::{keep_main_loop_alive, MainLoopGuard};

/// Gives the calling thread, which must be the process's main thread, to the HAL: it becomes the
/// window system's thread (on macOS `NSApp`'s event loop) and does not return until
/// [`stop_main_loop`]. Every session's Cx runs on its own thread. A host API; an op, so a
/// standalone app under the JIT runs the host's main loop, not a copy of its state.
/// Until a backend asks for windows (`hal_open` without `OFFSCREEN_WINDOWS`) the thread only
/// serves its run loop (on macOS the main queue the system frameworks finish their work on).
#[relax_api]
pub fn run_main_loop() {
    main_loop::run()
}

/// The app lives in the menu bar (macOS): it starts as an accessory app (no Dock icon, no menu
/// bar) like a bundle whose Info.plist says `LSUIElement`, for a binary that is not such a bundle
/// (a host a launcher bundle starts). Set before the window system starts. A host API.
#[cfg(target_os = "macos")]
#[relax_api::relax_api]
pub fn set_menu_bar_app(on: bool) {
    backend::apple::appkit::MENU_BAR_APP.store(on, std::sync::atomic::Ordering::Release);
}

/// A display: its extent and what is left of it after the menu bar and Dock, as x, y, w, h in the
/// window system's global points (macOS: bottom-left origin, the space window frames are in).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScreenInfo {
    pub bounds: [f64; 4],
    pub work_area: [f64; 4],
    pub is_primary: bool,
}

/// The identity a launcher gave this process (MAKEPAD_APP_ID, set by `makepad app <id>` for the
/// OS entry of an app: its .desktop file names the same id): `nl.makepad.<id>`, which a Linux
/// window takes as its Wayland app_id and X11 WM_CLASS so the desktop groups it with its entry.
/// None without one (the window is named after the executable).
pub fn app_identity() -> Option<String> {
    app_id().map(|id| format!("nl.makepad.{id}"))
}

/// The launcher's app id itself (MAKEPAD_APP_ID when it is a valid one): Windows names the
/// process and its windows `Makepad.<id>`, the AppUserModelID of the app's Start menu entry.
pub fn app_id() -> Option<String> {
    let id = std::env::var("MAKEPAD_APP_ID").ok()?;
    let ok = !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then_some(id)
}

/// The displays attached right now, as the window system last saw them (readable from any
/// thread): the first `out.len()` of them are written to `out`, the number attached is returned
/// (a larger number: call again with room for all). None where there is no window system, or
/// before it is up. An op: the list lives in the shell's state.
#[relax_api]
pub fn hal_screens(out: &mut [ScreenInfo]) -> u32 {
    let all = main_loop::screens();
    for (o, s) in out.iter_mut().zip(&all) {
        *o = *s;
    }
    all.len() as u32
}

/// Whether the system is in dark mode, as the window system last saw it: readable from any
/// thread. `None` where there is no window system, or before it is up.
#[relax_api]
pub fn host_dark() -> Option<bool> {
    main_loop::host_dark()
}

/// How the OS launched this process (`launch::*`), for a session opened with
/// `open_flags::BACKGROUND_LAUNCH`: `PENDING` until the window system says, then `NORMAL` or
/// `BACKGROUND`. A person reopening the app (macOS: its Dock icon) turns a background launch
/// into a normal one, and wakes the sessions. Readable from any thread.
#[relax_api]
pub fn hal_launch() -> u32 {
    main_loop::launch()
}

#[cfg(any(target_os = "ios", target_os = "tvos"))]
pub use backend::apple::uikit::set_will_finish_launching;

/// Announces that the host will run [`run_main_loop`] on its main thread (call it before the
/// threads that open sessions start): a backend that wants windows without it fails at once
/// instead of waiting for a main thread that never comes. An op, as [`run_main_loop`] is.
#[relax_api]
pub fn expect_main_loop() {
    main_loop::expect()
}

/// A run of this process's app ended in place (`makepad run`): what the HAL holds of it outside its
/// session goes, as a fresh process has it. The session's close frees the rest (`free_session`);
/// the window, the GPU device and the host's own session stay.
#[cfg(not(target_arch = "wasm32"))]
#[relax_api::relax_api]
pub fn end_run() {
    #[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os)), target_os = "windows"))]
    desktop_capture::end_run();
    completion::end_run();
    framecap::end_run();
    gpu_prof::end_run();
    inspect::end_run();
    lease::end_run();
    profile::end_run();
    a11y::end_run();
    stream_decode::end_run();
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    stream_encode::end_run();
    #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
    frame_tap::end_run();
    backend::end_run();
}

/// Before this process execs itself in place (a self-update that keeps its pid, from any thread):
/// what the OS holds for the process by its pid and would keep past the exec goes. macOS: the
/// activity an unseen app (menu-bar, no-focus) holds against App Nap, whose power assertion an
/// exec would leave behind while the next image begins another. [`exec_failed`] takes it back.
#[relax_api::relax_api]
pub fn before_exec() {
    #[cfg(target_os = "macos")]
    backend::apple::appkit::end_unseen_activity();
}

/// The exec [`before_exec`] prepared for did not happen: the process goes on as it was.
#[relax_api::relax_api]
pub fn exec_failed() {
    #[cfg(target_os = "macos")]
    backend::apple::appkit::resume_unseen_activity();
}

/// Ends [`run_main_loop`] (any thread), as the app does when it is done. An op, as
/// [`run_main_loop`] is.
#[relax_api]
pub fn stop_main_loop() {
    main_loop::stop()
}

/// [`stop_main_loop`] for a process that ends with `code`. A quit the OS holds for the app
/// (macOS: NSTerminateLater) ends the process with `code` when it is not 0, instead of the OS's
/// exit with 0; without such a quit the main loop returns and its caller exits with the code.
/// An op, as [`run_main_loop`] is.
#[relax_api]
pub fn stop_main_loop_with(code: i32) {
    #[cfg(target_os = "macos")]
    backend::apple::appkit::stop_main_loop_with(code);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = code;
        main_loop::stop()
    }
}

/// Asks the system to quit this app on the path its own quit takes (macOS: NSApp `terminate:`,
/// the call a logout's quit event, Cmd+Q and the Dock's Quit make: the sessions are asked and may
/// hold the quit). False, and nothing asked, where the app has no such path: other platforms, and
/// a macOS run without AppKit's app (an offscreen run). For automation (`makepad-remote ... quit
/// native=1`). An op, as [`run_main_loop`] is: AppKit's app and its run state are the loader's.
#[relax_api]
pub fn ask_native_quit() -> bool {
    #[cfg(target_os = "macos")]
    {
        backend::apple::appkit::ask_terminate()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_vendor = "apple")]
mod main_loop {
    pub use super::backend::apple::shell::{expect_main_loop as expect, screens};
    #[cfg(target_os = "macos")]
    pub use super::backend::apple::appkit::{host_dark, launch, run_main_loop as run, stop_main_loop as stop};
    #[cfg(any(target_os = "ios", target_os = "tvos"))]
    pub use super::backend::apple::uikit::{host_dark, run_main_loop as run, stop_main_loop as stop};
    #[cfg(any(target_os = "ios", target_os = "tvos"))]
    pub fn launch() -> u32 { super::launch::NORMAL }
}

/// The Linux shell owns the display connection and all native window objects.
#[cfg(all(target_os = "linux", not(makepad_os)))]
mod main_loop {
    pub use super::backend::linux::{expect_main_loop as expect, run_main_loop as run, stop_main_loop as stop};
    pub use super::backend::linux::host_dark;
    pub fn screens() -> Vec<super::ScreenInfo> { super::backend::linux::screens() }
    pub fn launch() -> u32 { super::launch::NORMAL }
}

/// The Win32 shell runs the message loop on the main thread and owns every HWND.
#[cfg(windows)]
mod main_loop {
    pub use super::backend::windows::win32::{expect_main_loop as expect, host_dark, launch, run_main_loop as run, screens, stop_main_loop as stop};
}

#[cfg(not(any(target_vendor = "apple", all(target_os = "linux", not(makepad_os)), windows)))]
mod main_loop {
    use std::sync::{Condvar, Mutex};

    static STOP: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

    pub fn expect() {}

    pub fn host_dark() -> Option<bool> {
        None
    }

    pub fn screens() -> Vec<super::ScreenInfo> {
        Vec::new()
    }

    pub fn launch() -> u32 {
        super::launch::NORMAL
    }

    pub fn run() {
        let mut stopped = STOP.0.lock().unwrap_or_else(|e| e.into_inner());
        while !*stopped {
            stopped = STOP.1.wait(stopped).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn stop() {
        *STOP.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        STOP.1.notify_all();
    }
}

// ------------------------------------------------------------------ the synchronous ops

thread_local! {
    static CAPS: std::cell::Cell<Caps> = const { std::cell::Cell::new(Caps { privileged: false }) };
    static LAUNCH: std::cell::Cell<Option<(u32, u64)>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` (the whole run of the window manager app, on this thread) with the capabilities the
/// host grants it: its `hal_open` opens a session that has them. Host code only; the op itself
/// takes none from its caller.
pub fn with_caps<R>(caps: Caps, f: impl FnOnce() -> R) -> R {
    let before = CAPS.with(|c| c.replace(caps));
    let out = f();
    CAPS.with(|c| c.set(before));
    out
}

/// Runs `f` (an app's whole run, on this thread) as the domain `launch` names: its `hal_open`
/// opens the session the parent asked for with `DomainStart`, whatever the app puts in its
/// request. The host calls this around the app it starts in [`DomainHost::start`] / `relaunch`.
pub fn with_launch<R>(launch: &DomainLaunch, f: impl FnOnce() -> R) -> R {
    let before = LAUNCH.with(|l| l.replace(Some((launch.parent, launch.app_key))));
    let out = f();
    LAUNCH.with(|l| l.set(before));
    out
}

/// Opens a session: its id and the backend's capabilities (shader dialect, formats, MSAA, dpi,
/// limits), which select the shader codegen before the first CmdBuf. Once per session.
#[relax_api]
pub fn hal_open(req: &OpenReq) -> HalInfo {
    let hal = Hal::global();
    // a domain's app opens with the parent and key its host launched it with (`with_launch`),
    // so the app itself never names a parent; auxiliary GPU sessions never adopt LAUNCH or CAPS
    let mut req = *req;
    let auxiliary = req.flags & open_flags::AUXILIARY != 0;
    if auxiliary {
        req.parent = 0;
        req.app_key = 0;
        req.flags |= open_flags::OFFSCREEN_WINDOWS;
    } else if req.parent == 0 {
        if let Some((parent, app_key)) = LAUNCH.with(|l| l.get()) {
            req.parent = parent;
            req.app_key = app_key;
        }
    }
    let req = &req;
    // `MAKEPAD_HAL_SCRIPT=<file>`: the HAL runs the automation script next to the app (native
    // and under relax alike); a script that does not parse ends the process with status 2
    let script = if auxiliary {
        None
    } else {
        std::env::var_os("MAKEPAD_HAL_SCRIPT").map(|path| match automation::Script::load(path.as_ref()) {
            Ok(script) => script,
            Err(error) => {
                println!("{{\"summary\":true,\"ok\":false,\"error\":{}}}", automation::json(&error));
                makepad_core_util::process_end::end(2);
            }
        })
    };
    let caps = if auxiliary { Caps::default() } else { CAPS.with(|c| c.get()) };
    let info = hal.open_as(req, caps, false, false);
    // a quit AppKit still waits on from a run that ended in place goes to the new run's app
    #[cfg(target_os = "macos")]
    if !auxiliary && info.session != 0 && req.parent == 0 {
        backend::apple::appkit::ask_if_quit_held(info.session);
    }
    // (the script drives the app the process runs; the domains it starts are driven through it)
    if let (Some(script), true) = (script, !auxiliary && info.session != 0 && req.parent == 0) {
        let mut cfg = automation::Config::new(info.session, info.dpi);
        cfg.snapshot_dir = std::env::var_os("MAKEPAD_HAL_SNAPSHOTS").map(Into::into);
        lock(&hal.runners).insert(info.session, automation::Running::start(hal, script, cfg));
    }
    info
}

/// Closes every session still open when a standalone app returns or unwinds without Quit.
/// An op: the sessions are the host's global HAL's, which JIT-compiled HAL code would not see.
#[relax_api]
pub fn hal_close_all() {
    let hal = Hal::global();
    for session in hal.with_world(|world| world.session_ids()) {
        hal.close(session);
    }
}

/// Stops and joins the global HAL's driver threads before the process exits ([`Hal::before_exit`]).
/// The last HAL call before exit; an op for the same reason as [`hal_close_all`].
#[relax_api]
pub fn hal_before_exit() {
    Hal::global().before_exit()
}

/// The transport: one batch of commands per loop turn. Nothing is returned; borrowed slices in
/// `buf` are valid for this call only and the HAL copies what it keeps before returning.
#[relax_api]
pub fn hal_submit(buf: &CmdBuf) {
    Hal::global().submit(buf)
}

/// The transport back: delivers events into `out`, blocking up to `timeout_ns` when there are
/// none. Returns the number of events; `out.arena_len` is the arena bytes they use. Called by the
/// session's own thread (the HAL has the main thread).
#[relax_api]
pub fn hal_pump(timeout_ns: u64, out: &mut EventBuf) -> u32 {
    Hal::global().pump(timeout_ns, out)
}

/// Wakes every session's blocked `hal_pump`. Callable from any thread; never waits for the main
/// thread.
#[relax_api]
pub fn hal_wake() {
    Hal::global().wake()
}

/// Wakes one session's blocked `hal_pump` (a `Wake` event for it alone): what an app's own
/// threads call, so its signals do not turn every other app's loop. Any thread.
#[relax_api]
pub fn hal_wake_session(session: u32) {
    Hal::global().wake_session(session)
}

/// A quit request waits for `session`'s next `hal_pump` (asked for since its last one: a window
/// manager's DomainStop, the system's quit). The session's own thread asks before it draws, so a
/// quit that came while a handler ran is taken before the next frame.
#[relax_api]
pub fn hal_quit_on_its_way(session: u32) -> bool {
    Hal::global().quit_on_its_way(session)
}

/// One texture or buffer of a session's GPU ledger (`hal_allocations`).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Allocation {
    /// a texture; else a buffer
    pub texture: bool,
    /// a vertex or index buffer (the ledger's "geometry")
    pub geometry: bool,
    pub index: u32,
    pub gen: u32,
    /// the backend's allocated bytes
    pub bytes: u64,
}

/// What `hal_allocations` found besides the list.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Allocations {
    /// the session is open
    pub open: bool,
    /// the textures and buffers it has (more than `out` held: call again with room for all)
    pub count: u32,
    /// the backend reports the device's own allocated total, `device_allocated`
    pub has_device: bool,
    pub device_allocated: u64,
}

/// The textures and buffers of session `session` as its GPU ledger has them (any thread): the
/// first `out.len()` are written to `out`. An op: the ledger is the HAL's state.
#[relax_api]
pub fn hal_allocations(session: u32, out: &mut [Allocation]) -> Allocations {
    let Some(report) = Hal::global().report(session, 0) else {
        return Allocations::default();
    };
    let geometry = backend::exec::buffer_detail(buffer_kind::VERTEX);
    let mut count = 0;
    for item in report.items.iter().filter(|i| matches!(i.kind, ledger::Kind::Texture | ledger::Kind::Buffer)) {
        if let Some(o) = out.get_mut(count) {
            *o = Allocation { texture: item.kind == ledger::Kind::Texture, geometry: item.kind == ledger::Kind::Buffer && item.detail == geometry, index: item.index, gen: item.gen, bytes: item.bytes };
        }
        count += 1;
    }
    Allocations { open: true, count: count as u32, has_device: report.device_allocated.is_some(), device_allocated: report.device_allocated.unwrap_or(0) }
}

/// The directory of the app bundle's resources (Foundation, any thread). Its classes and
/// selectors are looked up on each call, not through `class!` / `msg_send!`, whose caches are
/// statics of this crate: JIT code compiles this fn from source (platform's asset reads, through
/// `bundle_resource`), and a static of a provided crate it reaches is refused. Six runtime
/// lookups per read, tens of ns each.
#[cfg(target_vendor = "apple")]
pub fn bundle_resource_dir() -> Option<String> {
    use makepad_apple_sys::{nil, nsstring_to_string, Class, ObjcId, Sel};
    use makepad_objc_sys::__send_message_or_panic as send;
    let (pool_class, bundle_class) = (Class::get("NSAutoreleasePool")?, Class::get("NSBundle")?);
    unsafe {
        let pool: ObjcId = send(pool_class, Sel::register("new"), ());
        let bundle: ObjcId = send(bundle_class, Sel::register("mainBundle"), ());
        let root: ObjcId = send(bundle, Sel::register("resourcePath"), ());
        let path = (root != nil).then(|| nsstring_to_string(root));
        let () = send(pool, Sel::register("release"), ());
        path
    }
}

/// Reads a file relative to the application's bundle resources (Foundation, no AppKit / UIKit
/// state).
#[cfg(target_vendor = "apple")]
pub fn bundle_resource(path: &str) -> Option<Vec<u8>> {
    std::fs::read(std::path::Path::new(&bundle_resource_dir()?).join(path)).ok()
}

#[cfg(all(test, target_vendor = "apple"))]
mod bundle_resource_tests {
    /// Foundation's resource dir of the running executable, its classes and selectors looked up
    /// per call: the same answer on each call, and its smallest file reads back whole through
    /// `bundle_resource`.
    #[test]
    fn the_bundle_resource_dir_is_read_through_foundation() {
        let dir = super::bundle_resource_dir().expect("the main bundle has a resource path");
        assert_eq!(super::bundle_resource_dir().as_deref(), Some(dir.as_str()), "a second call answers the same");
        let (name, len) = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok())
            .filter_map(|e| Some((e.file_name().into_string().ok()?, e.metadata().ok().filter(|m| m.is_file())?.len())))
            .min_by_key(|(_, len)| *len).expect("a file in the resource dir");
        assert_eq!(super::bundle_resource(&name).map(|b| b.len() as u64), Some(len), "{name} in {dir} reads back through bundle_resource");
    }
}

/// Queues activation of a running process. The OS may decline the request.
#[cfg(target_os = "macos")]
#[relax_api]
pub fn activate_process(pid: u32) -> bool {
    dispatch_main(move || unsafe {
        use makepad_apple_sys::*;
        let app: ObjcId = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid as i32];
        if app != nil {
            let _: BOOL = msg_send![app, activateWithOptions: 2u64];
        }
    })
}

/// Brings a running process's main window to the front; false when it has none or the OS refuses.
#[cfg(windows)]
#[relax_api]
pub fn activate_process(pid: u32) -> bool {
    backend::windows::win32::activate_process(pid)
}

/// Opens an external URL with its registered handler.
#[cfg(windows)]
#[relax_api]
pub fn open_url(url: &str) -> bool {
    backend::windows::win32::open_url(url)
}

/// Opens an external URL on the process main thread. The OS handles the URL scheme.
#[cfg(target_os = "macos")]
#[relax_api]
pub fn open_url(url: &str) -> bool {
    let url = url.to_string();
    dispatch_main(move || unsafe {
        use makepad_apple_sys::*;
        let value: ObjcId = msg_send![class!(NSURL), URLWithString: str_to_nsstring(&url)];
        if value != nil {
            let workspace: ObjcId = msg_send![class!(NSWorkspace), sharedWorkspace];
            let _: BOOL = msg_send![workspace, openURL: value];
        }
    })
}

/// Android: the Activity's parameters as the shell last heard them (its paths, density, the OS's
/// version and build, the app's build, night mode, rotation). An op: Java's callbacks fill them on
/// the loader's side. Read at startup and with each `Display` (a configuration change), not per
/// frame; `run`: its Strings are the program's to keep.
#[cfg(target_os = "android")]
#[relax_api(run)]
pub fn hal_android_params() -> backend::android::AndroidParams {
    backend::android::AndroidBackend::params()
}

/// Android: whether the app's frame requests wait (no XR session, and the Activity has no window
/// or is paused); `resume` and a new surface post them. An op: the window and the Activity's state
/// are the loader's. Allocates nothing (an atomic and two short locks): the main loop asks each turn.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_frame_requests_held() -> bool {
    backend::android::jni::frame_requests_held()
}

/// Reads an APK asset into caller-owned memory. Returns its size, or -1 on failure.
/// A short buffer only queries the size; APK assets are immutable between the two calls.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_read_asset(path: &str, out: &mut [u8]) -> i64 {
    backend::android::assets::read(path, out)
}

/// Socket streams for the app's network stack (Android has no libssl for native code, so TLS is the
/// Activity's `openSocketStream` family). A stream is named by an `id` the caller picks and keeps
/// unique; any thread may call. `flags` bit 0: TLS, bit 1: skip certificate validation.
#[cfg(target_os = "android")]
pub const SOCKET_TLS: u32 = 1;
#[cfg(target_os = "android")]
pub const SOCKET_IGNORE_CERT: u32 = 2;

/// Opens stream `id`. Returns 1 when open, 0 when Java refused.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_socket_open(id: i64, host: &str, port: i32, flags: u32) -> u32 {
    backend::android::socket::open(id, host, port, flags & SOCKET_TLS != 0, flags & SOCKET_IGNORE_CERT != 0) as u32
}

/// Reads into `out`, blocking until bytes arrive or the read timeout passes. Returns the byte count,
/// 0 when the read timed out, -1 when the stream is closed or failed.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_socket_read(id: i64, out: &mut [u8]) -> i64 {
    backend::android::socket::read_into(id, out).map_or(-1, |n| n as i64)
}

/// Writes `data`. Returns the bytes written, or -1.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_socket_write(id: i64, data: &[u8]) -> i64 {
    backend::android::socket::write(id, data) as i64
}

/// Sets the read (`read` != 0) or write timeout in milliseconds (0: none).
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_socket_timeout(id: i64, read: u32, ms: i32) {
    backend::android::socket::set_timeout(id, read != 0, ms)
}

/// Copies the server's leaf certificate DER into `out` when it fits. Returns the required
/// byte length (call with an empty buffer to query it), or -1 when there is no certificate.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_socket_certificate(id: i64, out: &mut [u8]) -> i64 {
    match backend::android::socket::peer_certificate(id) {
        Some(der) => {
            if out.len() >= der.len() {
                out[..der.len()].copy_from_slice(&der);
            }
            der.len() as i64
        }
        None => -1,
    }
}

/// Closes stream `id`.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_socket_close(id: i64) {
    backend::android::socket::close(id)
}

/// The phone's codecs for makepad_video: HEVC stills (the image tile libraries' frames) and
/// the file decoder. A call is named by an `id` the caller picks and keeps unique (a file
/// decoder keeps its open id for its life); its result waits under that id until
/// `hal_media_take`. Any thread may call.
#[cfg(target_os = "android")]
fn media_results() -> &'static std::sync::Mutex<std::collections::HashMap<i64, Result<Vec<u8>, String>>> {
    static RESULTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<i64, Result<Vec<u8>, String>>>> = std::sync::OnceLock::new();
    RESULTS.get_or_init(Default::default)
}

/// Keeps `result` under `id`: its length, or -1 - the length of the error text.
#[cfg(target_os = "android")]
fn media_keep(id: i64, result: Result<Vec<u8>, String>) -> i64 {
    let len = match &result {
        Ok(bytes) => bytes.len() as i64,
        Err(e) => -1 - e.len() as i64,
    };
    media_results().lock().unwrap_or_else(|e| e.into_inner()).insert(id, result);
    len
}

/// World-tracked camera capabilities (`ar_caps`). Zero on a backend without AR.
#[relax_api]
pub fn hal_ar_caps() -> u32 {
    #[cfg(all(target_os = "ios", target_arch = "aarch64"))]
    return backend::apple::media::ar::caps();
    #[cfg(not(all(target_os = "ios", target_arch = "aarch64")))]
    { 0 }
}

/// On a worker thread, waits for a capture newer than the last one this thread read.
/// Writes one `ArFrameInfo` (`buffers::Wire`) and returns its capture time in nanoseconds.
/// Returns zero on timeout or a short buffer. While the camera is unavailable (no session,
/// or one interrupted or stopped) it waits out the timeout too, so a loop on it never spins.
#[relax_api]
pub fn hal_ar_frame_next(timeout_ms: u32, out: &mut [u8]) -> u64 {
    #[cfg(all(target_os = "ios", target_arch = "aarch64"))]
    return backend::apple::media::ar::frame_next(timeout_ms, out);
    #[cfg(not(all(target_os = "ios", target_arch = "aarch64")))]
    {
        // (no camera here: the wait, as for an unavailable one)
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::sleep(std::time::Duration::from_millis(u64::from(timeout_ms)));
        let _ = (timeout_ms, out);
        0
    }
}

/// Picture selection bits for [`hal_ar_frame_pixels`].
pub mod ar_pixels {
    pub const CAMERA: u32 = 1;
    pub const DEPTH: u32 = 2;
    pub const CONFIDENCE: u32 = 4;
}

/// On a worker thread, copies pictures from one of the four newest AR frames into `out`.
/// Pass the `seq` from the [`ArFrameInfo`] written by [`hal_ar_frame_next`].
/// Selected parts follow the bit order in `what`, with rows packed without padding.
/// [`ar_pixels::CAMERA`] writes one luma byte per pixel at the frame's `image` dimensions,
/// followed by interleaved CbCr byte pairs at half the width and half the height.
/// [`ar_pixels::DEPTH`] writes f32 metres and [`ar_pixels::CONFIDENCE`] writes u8 values.
/// Both maps use the frame's `depth.width` and `depth.height`.
/// Returns the byte count, or zero if the frame expired, a requested part is unavailable,
/// the mask contains an unknown bit, or the output is too short. A zero return leaves `out` intact.
#[relax_api]
pub fn hal_ar_frame_pixels(seq: u64, what: u32, out: &mut [u8]) -> usize {
    #[cfg(all(target_os = "ios", target_arch = "aarch64"))]
    return backend::apple::media::ar::frame_pixels(seq, what, out);
    #[cfg(not(all(target_os = "ios", target_arch = "aarch64")))]
    {
        let _ = (seq, what, out);
        0
    }
}

/// Casts through the newest sensor image at normalized (u, v), measured from its top left.
/// On a hit, writes the position in session metres followed by the surface normal.
#[relax_api]
pub fn hal_ar_raycast(u: f32, v: f32, out: &mut [f32; 6]) -> bool {
    #[cfg(all(target_os = "ios", target_arch = "aarch64"))]
    return backend::apple::media::ar::raycast(u, v, out);
    #[cfg(not(all(target_os = "ios", target_arch = "aarch64")))]
    {
        let _ = (u, v, out);
        false
    }
}

/// The headset's pose for a renderer elsewhere, once per display frame (Android XR: published by
/// the XR thread right after xrBeginFrame, located `XrPoseLead` past the display time, whether
/// or not the app draws that frame): waits at most `timeout_ms` for one newer than the last
/// taken, writes its `XrFrame` (`buffers::Wire`) into `out` and returns its display time (ns);
/// 0 when none came (or elsewhere). A thread of the app's own sends it on, so the uplink keeps
/// the display's rate and spacing whatever the app's frames do.
#[relax_api]
pub fn hal_xr_uplink_next(timeout_ms: u32, out: &mut [u8]) -> u64 {
    #[cfg(target_os = "android")]
    return backend::android::xr::uplink_next(timeout_ms, out);
    #[cfg(not(target_os = "android"))]
    {
        let _ = (timeout_ms, out);
        0
    }
}

/// The XR tracking log (Android XR, while the uplink runs): what went upstream (kind 0: the
/// sample time, the display time it was located for, its `XrFrame`) and the poses as tracked
/// (kind 1: a display time already past, located after it, the time it was located, the
/// `XrFrame` without controllers). Entries from absolute index `cursor` on (the oldest kept when
/// older) are written into `out` after an 8-byte count of them (u64 LE), each kind, time, aux
/// (u64 LE) then the `XrFrame` ([`hal_xr_track_entry_size`] bytes each), as many whole ones as
/// fit; returns the index after the last written. Elsewhere nothing (count 0).
#[relax_api]
pub fn hal_xr_track_log(cursor: u64, out: &mut [u8]) -> u64 {
    if out.len() < 8 {
        return cursor;
    }
    #[cfg(target_os = "android")]
    {
        let (next, bytes) = backend::android::xr::track_log(cursor, &mut out[8..]);
        let n = (bytes / backend::android::xr::track_entry_size().max(1)) as u64;
        out[..8].copy_from_slice(&n.to_le_bytes());
        return next;
    }
    #[cfg(not(target_os = "android"))]
    {
        out[..8].copy_from_slice(&0u64.to_le_bytes());
        cursor
    }
}

/// The size of one [`hal_xr_track_log`] entry in bytes.
#[relax_api]
pub fn hal_xr_track_entry_size() -> usize {
    #[cfg(target_os = "android")]
    return backend::android::xr::track_entry_size();
    #[cfg(not(target_os = "android"))]
    0
}

/// Plays a recorded tracking log (entries as [`hal_xr_track_log`] writes them) instead of the
/// runtime's poses, looping: the uplink gets the recorded predictions (moved to the replay's
/// display times along the tracked path), the XR window's frames the tracked path. Empty: the
/// runtime's poses again. Whether a replay runs (Android XR; elsewhere false).
#[relax_api]
pub fn hal_xr_replay(data: &[u8]) -> bool {
    #[cfg(target_os = "android")]
    return backend::android::xr::replay(data);
    #[cfg(not(target_os = "android"))]
    {
        let _ = data;
        false
    }
}

/// The XR window's frames write linear colour (`on`): its projection chains become sRGB images
/// without the mutable format (the GPU keeps their framebuffer compression: the stream pass's
/// fixed cost 1.7 -> 0.1 ms on Quest 3) and the hardware encodes on write; the app's shaders then
/// output linear colour into it ([`hal_xr_linear_frames_active`] says from which frame on).
/// Off: sRGB-encoded colour written through UNORM views, as every app's frames. Android XR;
/// elsewhere nothing.
#[relax_api]
pub fn hal_xr_linear_frames(on: bool) {
    #[cfg(target_os = "android")]
    backend::android::xr::linear_frames(on);
    #[cfg(not(target_os = "android"))]
    let _ = on;
}

/// The XR window's stereo view paused (`on`): no frame is asked of the app and none is shown
/// (only the room: passthrough); the frame loop, the input, the uplink's poses and the depth
/// provider go on. A streamed view whose stream is off. Android XR; elsewhere nothing.
#[relax_api]
pub fn hal_xr_stereo_paused(on: bool) {
    #[cfg(target_os = "android")]
    backend::android::xr::stereo_paused(on);
    #[cfg(not(target_os = "android"))]
    let _ = on;
}

/// The XR panel (the host window as a quad layer in the room): `show` 0 the default rule (shown
/// without an XR window; over one only after a thumbstick click), 1 always, 2 never; it hangs
/// `distance_m` away and is `width_m` wide; `follow`: it stays in front of the person, following
/// the head lazily (it recentres smoothly once the view drifts off it), display only (no
/// pointer). The image is the window's own frames: a window that draws nothing new costs no
/// GPU work. Android XR; elsewhere nothing.
#[relax_api]
pub fn hal_xr_panel(show: u32, distance_m: f32, width_m: f32, follow: bool) {
    #[cfg(target_os = "android")]
    backend::android::xr::panel(show, distance_m, width_m, follow);
    #[cfg(not(target_os = "android"))]
    let _ = (show, distance_m, width_m, follow);
}

/// The near and far planes of every XR eye projection (metres in the room): the app's eye
/// passes, a remote headset's stream (its depth band decoded with them) and its warp. The one
/// definition.
pub const XR_EYE_NEAR_M: f32 = 0.05;
pub const XR_EYE_FAR_M: f32 = 2000.0;

/// The XR window's fixed foveation (Android XR: the runtime's foveation profile in the
/// projection chains' fragment density maps; 0 none, 1 low, 2 medium, 3 high), applied from the
/// next display frame. Elsewhere nothing.
#[relax_api]
pub fn hal_xr_foveation(level: u32) {
    #[cfg(target_os = "android")]
    backend::android::xr::foveation(level);
    #[cfg(not(target_os = "android"))]
    let _ = level;
}

/// The headset's environment depth runs (`on`, the default): the occlusion and the room field
/// read it; off stops the runtime's depth provider (its GPU and camera work). Android XR;
/// elsewhere nothing.
#[relax_api]
pub fn hal_xr_environment_depth(on: bool) {
    #[cfg(target_os = "android")]
    backend::android::xr::environment_depth(on);
    #[cfg(not(target_os = "android"))]
    let _ = on;
}

/// The head at `time_ns` (the HAL clock: OpenXR's on Android), as the runtime tracked or
/// predicts it: a moment a little past (a camera frame's exposure) is interpolated from its
/// history, never the newest pose. None without a running XR session, or when the runtime has
/// no valid pose then (Android XR; elsewhere always None).
#[relax_api]
pub fn hal_xr_locate_head(time_ns: u64) -> Option<XrHeadAt> {
    #[cfg(target_os = "android")]
    return backend::android::xr::locate_head(time_ns);
    #[cfg(not(target_os = "android"))]
    {
        let _ = time_ns;
        None
    }
}

/// The environment depth images are read back to the app for its room field (`on`; off at
/// start: the app gets only the GPU image, no copy and no CPU work). Android XR; elsewhere
/// nothing.
#[relax_api]
pub fn hal_xr_depth_readback(on: bool) {
    #[cfg(target_os = "android")]
    backend::android::xr::depth_readback(on);
    #[cfg(not(target_os = "android"))]
    let _ = on;
}

/// Hands and controllers tracked at once (`on`, the default) or only whichever is in use: with
/// both, the Quest's cameras are shared with the controllers and its hand tracker runs at about
/// 25 Hz instead of its high-frequency mode. Android XR; elsewhere nothing.
#[relax_api]
pub fn hal_xr_hands_and_controllers(on: bool) {
    #[cfg(target_os = "android")]
    backend::android::xr::hands_and_controllers(on);
    #[cfg(not(target_os = "android"))]
    let _ = on;
}

/// The XR window's eye buffers move between `min_percent` and `max_percent` of their start size
/// (40..100; equal: fixed) on the runtime's measured app GPU frame time: a step down (100, 90,
/// 80, 70) when a frame's GPU time nears the display period, back up with headroom, changing
/// rarely; the window's geometry follows (the app renders at the new size). Default 100..100.
/// Android XR (XR_META_performance_metrics); elsewhere nothing.
#[relax_api]
pub fn hal_xr_eye_scale(min_percent: u32, max_percent: u32) {
    #[cfg(target_os = "android")]
    backend::android::xr::eye_scale(min_percent, max_percent);
    #[cfg(not(target_os = "android"))]
    let _ = (min_percent, max_percent);
}

/// The XR window's eye buffer size now (percent of the start size, the high 32 bits) and the app
/// GPU frame time the dynamic scale last measured (µs, the low 32 bits; 0 none). Android XR;
/// elsewhere 100 and 0.
#[relax_api]
pub fn hal_xr_eye_scale_now() -> u64 {
    #[cfg(target_os = "android")]
    return { let (p, us) = backend::android::xr::eye_scale_now(); ((p as u64) << 32) | us as u64 };
    #[cfg(not(target_os = "android"))]
    { 100 << 32 }
}

/// Maximum quad or recommended SpaceWarp texture extent per eye. Width in the high
/// word, height in the low word. Zero when no such compositor is present.
#[relax_api]
pub fn hal_xr_layer_extent(space_warp: bool) -> u64 {
    #[cfg(target_os = "android")]
    return backend::android::xr::layer_extent(space_warp);
    #[cfg(not(target_os = "android"))]
    { let _ = space_warp; 0 }
}

/// The uplink's poses are located `frames` display frames past the headset's newest one (the
/// newest is the runtime's own pipeline ahead of now: a frame located that many past it has
/// `frames` periods from the pose's sample to its frame's start, whatever that pipeline depth
/// does); 0: from the pose lead (`XrPoseLead`) instead. Android XR; elsewhere nothing.
#[relax_api]
pub fn hal_xr_pose_frames_ahead(frames: u32) {
    #[cfg(target_os = "android")]
    backend::android::xr::pose_frames_ahead(frames);
    #[cfg(not(target_os = "android"))]
    let _ = frames;
}

/// Whether the XR window's frames render into linear-output (sRGB-encoding) targets now.
#[relax_api]
pub fn hal_xr_linear_frames_active() -> bool {
    #[cfg(target_os = "android")]
    return backend::android::xr::linear_frames_active();
    #[cfg(not(target_os = "android"))]
    false
}

/// The device's network in its low-latency mode while `on` (Android: a low-latency Wi-Fi lock,
/// no power save or background scans); elsewhere nothing. Whether it was applied.
#[relax_api]
pub fn hal_network_low_latency(on: bool) -> bool {
    #[cfg(target_os = "android")]
    return backend::android::media::network_low_latency(on).map_err(|e| eprintln!("[hal-android] low-latency network: {e}")).is_ok();
    #[cfg(not(target_os = "android"))]
    {
        let _ = on;
        false
    }
}

/// Writes the largest frame the HEVC encoder takes into `out` (width, height: little-endian
/// u32s). Returns 8, or -1 when the phone has no HEVC encoder.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_hevc_encoder_max(out: &mut [u8]) -> i64 {
    match backend::android::media::hevc::encoder_max_size() {
        Some((w, h)) if out.len() >= 8 => {
            out[..4].copy_from_slice(&w.to_le_bytes());
            out[4..8].copy_from_slice(&h.to_le_bytes());
            8
        }
        _ => -1,
    }
}

/// Encodes an NV12 still. The result (`hal_media_take`) is the parameter sets' length (u32 LE),
/// the parameter sets, then the frame, both Annex-B. Returns its length, or -1 - the error's.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_hevc_encode(id: i64, nv12: &[u8], width: u32, height: u32, bitrate: u32) -> i64 {
    let result = backend::android::media::hevc::encode(nv12, width, height, bitrate).map(|(config, frame)| {
        let mut out = Vec::with_capacity(4 + config.len() + frame.len());
        out.extend_from_slice(&(config.len() as u32).to_le_bytes());
        out.extend_from_slice(&config);
        out.extend_from_slice(&frame);
        out
    });
    media_keep(id, result)
}

/// Decodes one Annex-B access unit of a `width` x `height` picture. The result is its NV12.
/// Returns its length, or -1 - the error's.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_hevc_decode(id: i64, annex_b: &[u8], width: u32, height: u32) -> i64 {
    media_keep(id, backend::android::media::hevc::decode(annex_b, width, height))
}

/// Copies the result (or the error text) of call `id` into `out` and forgets it. Returns the
/// bytes copied, -1 when there is none.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_media_take(id: i64, out: &mut [u8]) -> i64 {
    let Some(result) = media_results().lock().unwrap_or_else(|e| e.into_inner()).remove(&id) else { return -1 };
    let bytes = match &result {
        Ok(bytes) => bytes.as_slice(),
        Err(e) => e.as_bytes(),
    };
    let n = bytes.len().min(out.len());
    out[..n].copy_from_slice(&bytes[..n]);
    n as i64
}

/// The open video files, by the id they were opened under. A decoder is locked by the one call
/// using it, never the table, so files decode side by side.
#[cfg(target_os = "android")]
fn video_files() -> &'static std::sync::Mutex<std::collections::HashMap<i64, std::sync::Arc<std::sync::Mutex<backend::android::media::video_file::FileDecoder>>>> {
    static FILES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<i64, std::sync::Arc<std::sync::Mutex<backend::android::media::video_file::FileDecoder>>>>> = std::sync::OnceLock::new();
    FILES.get_or_init(Default::default)
}

#[cfg(target_os = "android")]
fn video_file(id: i64) -> Result<std::sync::Arc<std::sync::Mutex<backend::android::media::video_file::FileDecoder>>, String> {
    video_files().lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned().ok_or_else(|| format!("no open video file {id}"))
}

/// Opens the video file at `path` (`audio_only` != 0: its sound alone) as decoder `id`. The result
/// (`hal_media_take`) is its info: width, height, fps_num, fps_den (u32 LE), duration in
/// microseconds (i64 LE), the picture's MIME type's length (u32 LE) and text, has_audio (u8),
/// sample_rate (u32 LE), channels (u16 LE), then the picture track's MediaFormat colour keys as
/// i32 LE: KEY_COLOR_STANDARD, KEY_COLOR_RANGE, KEY_COLOR_TRANSFER (0: not stated). Returns its
/// length, or -1 - the error's.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_video_file_open(id: i64, path: &str, audio_only: u32) -> i64 {
    let result = backend::android::media::video_file::FileDecoder::open(path, audio_only != 0).map(|decoder| {
        let info = decoder.info().clone();
        video_files().lock().unwrap_or_else(|e| e.into_inner()).insert(id, std::sync::Arc::new(std::sync::Mutex::new(decoder)));
        let mime = info.video_mime.unwrap_or_default();
        let mut out = Vec::new();
        for v in [info.width, info.height, info.fps_num, info.fps_den] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&info.duration_us.to_le_bytes());
        out.extend_from_slice(&(mime.len() as u32).to_le_bytes());
        out.extend_from_slice(mime.as_bytes());
        out.push(info.has_audio as u8);
        out.extend_from_slice(&info.sample_rate.to_le_bytes());
        out.extend_from_slice(&info.channels.to_le_bytes());
        for v in [info.color_standard, info.color_range, info.color_transfer] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    });
    media_keep(id, result)
}

/// The next picture of decoder `id`. The result is its time in microseconds (i64 LE), the
/// KEY_COLOR_RANGE it is delivered in (i32 LE, 0: not stated), then its NV12 (the info's width x
/// height). Returns its length, 0 at the end, or -1 - the error's.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_video_file_next_frame(id: i64) -> i64 {
    let result = video_file(id).and_then(|d| d.lock().unwrap_or_else(|e| e.into_inner()).next_frame());
    match result {
        Ok(None) => 0,
        Ok(Some((time, range, nv12))) => {
            let mut out = Vec::with_capacity(12 + nv12.len());
            out.extend_from_slice(&time.to_le_bytes());
            out.extend_from_slice(&range.to_le_bytes());
            out.extend_from_slice(&nv12);
            media_keep(id, Ok(out))
        }
        Err(e) => media_keep(id, Err(e)),
    }
}

/// The next chunk of sound of decoder `id`. The result is its time in microseconds (i64 LE),
/// sample rate (u32 LE), channels (u16 LE) and interleaved 16-bit samples (LE). Returns its
/// length, 0 at the end, or -1 - the error's.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_video_file_next_audio(id: i64) -> i64 {
    let result = video_file(id).and_then(|d| d.lock().unwrap_or_else(|e| e.into_inner()).next_audio());
    match result {
        Ok(None) => 0,
        Ok(Some((time, rate, channels, samples))) => {
            let mut out = Vec::with_capacity(14 + samples.len() * 2);
            out.extend_from_slice(&time.to_le_bytes());
            out.extend_from_slice(&rate.to_le_bytes());
            out.extend_from_slice(&channels.to_le_bytes());
            for s in samples {
                out.extend_from_slice(&s.to_le_bytes());
            }
            media_keep(id, Ok(out))
        }
        Err(e) => media_keep(id, Err(e)),
    }
}

/// Puts decoder `id` at the sync sample at or before `time_us`. Returns 0, or -1 - the error's
/// length (the text waits for `hal_media_take`).
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_video_file_seek(id: i64, time_us: i64) -> i64 {
    match video_file(id).and_then(|d| d.lock().unwrap_or_else(|e| e.into_inner()).seek(time_us)) {
        Ok(()) => 0,
        Err(e) => media_keep(id, Err(e)),
    }
}

/// Closes decoder `id`.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_video_file_close(id: i64) {
    video_files().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    media_results().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

/// The path prefix naming a stored APK asset in a font open (`apk:<asset path>`).
#[cfg(target_os = "android")]
pub const APK_ASSET_PREFIX: &str = "apk:";

/// Opens a stored APK asset as a file range so the caller can map it without a heap copy: returns
/// an open descriptor the caller owns (-1 for a missing or compressed asset) and writes
/// `out = [start, length]`.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_map_asset(path: &str, out: &mut [i64]) -> i64 {
    backend::android::assets::range(path, out)
}

/// Opens an external URL on the process main thread. The OS handles the URL scheme.
#[cfg(any(target_os = "ios", target_os = "tvos"))]
#[relax_api]
pub fn open_url(url: &str) -> bool {
    let url = url.to_string();
    dispatch_main(move || unsafe {
        use makepad_apple_sys::*;
        let value: ObjcId = msg_send![class!(NSURL), URLWithString: str_to_nsstring(&url)];
        if value != nil {
            let app: ObjcId = msg_send![class!(UIApplication), sharedApplication];
            let options: ObjcId = msg_send![class!(NSDictionary), dictionary];
            let () = msg_send![app, openURL: value options: options completionHandler: nil];
        }
    })
}

/// Fleet identity crypto on Android (native code has no libcrypto/libssl; the platform's Java
/// security providers do the work: backend/android/fleet.rs). Keys are X9.63 (97 bytes), points
/// 65 bytes. Byte results go into `out`; the return is the byte count, or -1 on failure.
#[cfg(target_os = "android")]
fn fleet_out(r: Result<Vec<u8>, String>, out: &mut [u8]) -> i64 {
    match r {
        Ok(v) if v.len() <= out.len() => {
            out[..v.len()].copy_from_slice(&v);
            v.len() as i64
        }
        _ => -1,
    }
}

/// A fresh P-256 key into `out` (97 bytes).
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_generate(out: &mut [u8]) -> i64 {
    fleet_out(backend::android::fleet::generate_p256(), out)
}

/// DER ECDSA-SHA256 of `msg` by `key` into `out` (at most 72 bytes).
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_sign(key: &[u8], msg: &[u8], out: &mut [u8]) -> i64 {
    fleet_out(backend::android::fleet::sign(key, msg), out)
}

/// 1 when `sig` (DER) is `point`'s ECDSA-SHA256 of `msg`.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_verify(point: &[u8], msg: &[u8], sig: &[u8]) -> u32 {
    backend::android::fleet::verify(point, msg, sig) as u32
}

/// The raw P-256 ECDH secret of `key` and `point` into `out` (32 bytes).
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_ecdh(key: &[u8], point: &[u8], out: &mut [u8]) -> i64 {
    fleet_out(backend::android::fleet::ecdh(key, point), out)
}

/// A TLS server context (certificate DER + key): a handle, or -1.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_tls_server(cert: &[u8], key: &[u8]) -> i64 {
    backend::android::fleet::server(cert, key).unwrap_or(-1)
}

/// A new server session of a context: a handle, or -1.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_tls_session(server: i64) -> i64 {
    backend::android::fleet::session(server).unwrap_or(-1)
}

/// Feeds a session ciphertext from the peer (empty: advance the handshake). Returns bit 0 =
/// handshaking, bit 1 = closed, or -1 on failure. Output waits for `hal_fleet_tls_take`.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_tls_feed(session: i64, data: &[u8]) -> i64 {
    match backend::android::fleet::feed(session, data) {
        Ok((hs, closed)) => hs as i64 | (closed as i64) << 1,
        Err(_) => -1,
    }
}

/// Encrypts plaintext (`close` != 0: stages the close_notify instead). 0, or -1 on failure.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_tls_wrap(session: i64, data: &[u8], close: u32) -> i64 {
    if close != 0 {
        backend::android::fleet::close(session);
        return 0;
    }
    backend::android::fleet::wrap(session, data).map_or(-1, |_| 0)
}

/// Moves waiting bytes (`app` != 0: plaintext, else ciphertext to send) into `out`: the count
/// (0: none), -1 for an unknown handle.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_tls_take(session: i64, app: u32, out: &mut [u8]) -> i64 {
    backend::android::fleet::take(session, app != 0, out)
}

/// Frees a server or session handle.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_fleet_tls_free(handle: i64) {
    backend::android::fleet::free(handle)
}

/// The battery: level 0..=100 in bits 0..8, bit 8 = charging; -1 when unknown.
#[cfg(target_os = "android")]
#[relax_api]
pub fn hal_battery() -> i64 {
    backend::android::fleet::battery().map_or(-1, |(level, charging)| level as i64 | (charging as i64) << 8)
}

/// System thermal state from 0 (nominal) through 3 (critical), or -1 when unavailable.
#[relax_api]
pub fn hal_thermal_state() -> i32 {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    unsafe {
        use makepad_apple_sys::*;
        let process: ObjcId = msg_send![class!(NSProcessInfo), processInfo];
        let state: isize = msg_send![process, thermalState];
        state as i32
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    { -1 }
}

/// The host's hook for the Android BACKGROUND lifecycle (the activity stopped): an Android process
/// is killed, never exited, so the makepad run host writes its compile cache from here (the loader's
/// quit write) instead of at an exit that never comes. Set once, before the first stop.
static BACKGROUND_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();
#[relax_api::relax_api(loader = "the quit hook of the loader's run host (its compile cache write): JIT code has no use for it")]
pub fn set_background_hook(f: fn()) {
    let _ = BACKGROUND_HOOK.set(f);
}
#[cfg(target_os = "android")]
pub(crate) fn background_hook() {
    if let Some(f) = BACKGROUND_HOOK.get() {
        f();
    }
}
