//! Backends: what a session's commands execute against. A backend is chosen at `hal_open`.

pub mod exec;
#[cfg(any(target_os = "macos", windows))]
pub(crate) mod screen;

/// (`hal::end_run`) What the backend of this platform holds of the ended run outside its session.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn end_run() {
    shell::end_run();
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    {
        linux::end_run();
        vulkan::share::copy::end_run();
    }
    #[cfg(target_vendor = "apple")]
    apple::metal::end_run();
    #[cfg(windows)]
    windows::end_run();
}
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod shell;
#[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os))))]
pub mod main_lag;
pub mod headless;
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub mod linux;
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub mod gl;
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub mod vulkan;
#[cfg(target_vendor = "apple")]
pub mod apple;
#[cfg(windows)]
pub mod windows;

use crate::buffers::CmdView;

/// Native window-system work stays outside the GPU core (Vulkan's and GLES's).
#[cfg(target_os = "android")]
pub trait Shell: Send {
    fn command(&mut self, session: u32, cmd: exec::OsCmd) -> bool;
    fn lent(&mut self, session: u32, alias: crate::types::Id, host: crate::types::Id, attach: bool);
    fn auto_adopt(&self) -> bool { false }
}

/// Makes one session's pump look: what a GPU completion calls for the session that owns it
/// (the pump that steps drains every completion; others' pumps sleep on).
/// The flag: a window frame or presentation, news also for the sessions that hear of the owner's
/// window frames (its parent, the host: `World::listeners`).
pub type SessionNotify = std::sync::Arc<dyn Fn(u32, bool) + Send + Sync>;

/// Brackets a window's present so a display server can pace on it: `before` runs right ahead of
/// the swap or queue present, `after` with whether the present went through.
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub trait PresentHook: Send + Sync {
    fn before(&self);
    fn after(&self, presented: bool);
}

/// A frame of `kind` that is a window's (not a texture, pick, capture or snapshot pass): its
/// completion is news for the window's compositor.
#[cfg(any(target_vendor = "apple", all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub fn window_frame(kind: u32) -> bool {
    kind & !(crate::types::target::CAPTURE | crate::types::target::SNAPSHOT) == crate::types::target::WINDOW
}
use crate::session::World;
use crate::types::{HalInfo, Id};

/// Startup/WSI diagnostics, cached so frame paths never read the environment.
#[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
pub(crate) fn log_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| relax_api::env::var_os("MAKEPAD_HAL_LOG").is_some())
}

/// When a device loss is simulated (HAL clock ns): `MAKEPAD_HAL_SIMULATE_DEVICE_LOSS_MS` after
/// now (the backend is being made). With `MAKEPAD_HAL_SIMULATE_DEVICE_LOSS_APP` only the
/// process whose executable has that name simulates it: one hosted app under a host that
/// passes its environment on (the host's own device stays).
#[cfg(any(windows, all(target_os = "linux", not(makepad_os)), target_os = "android", target_vendor = "apple"))]
pub(crate) fn simulated_loss_at() -> Option<u64> {
    let ms = relax_api::env::var("MAKEPAD_HAL_SIMULATE_DEVICE_LOSS_MS").ok()?.parse::<u64>().ok()?;
    if let Ok(app) = relax_api::env::var("MAKEPAD_HAL_SIMULATE_DEVICE_LOSS_APP") {
        let exe = std::env::current_exe().ok()?;
        if exe.file_stem().is_none_or(|stem| stem != app.as_str()) { return None; }
    }
    Some(crate::clock_ns() + ms * 1_000_000)
}

/// A window's pixels for the host: `w` x `h` RGBA8 rows, top row first.
pub struct Pixels {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// One host capture. A worker replies directly to its caller, outside the
/// session's event queue, even when the caller has stopped waiting.
pub enum WindowRead {
    Ready(Pixels),
    Pending(std::sync::mpsc::Receiver<Option<Pixels>>),
}

impl WindowRead {
    pub fn wait(self, timeout: std::time::Duration) -> Option<Pixels> {
        match self {
            Self::Ready(pixels) => Some(pixels),
            Self::Pending(rx) => rx.recv_timeout(timeout).ok().flatten(),
        }
    }
}

/// Every backend reports completed frames through `World::frame_done`, including asynchronous
/// GPU completions, so presenters and parent compositors receive the same notifications.
pub trait Backend: Send {
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    fn dmabuf(&mut self) -> Option<&mut dyn crate::dmabuf::Api> { None }
    /// The completion of everything `session` submitted so far, for a reader outside this
    /// backend (an encoder, another process): [`crate::completion`]. `notify` when it answers.
    fn frame_completion(&mut self, _session: u32, _notify: std::sync::Arc<dyn Fn() + Send + Sync>) -> Result<crate::completion::Completion, String> {
        Err("this renderer has no frame completion".into())
    }
    /// The capabilities `hal_open` answers with (session id filled in by the caller).
    fn info(&self) -> HalInfo;
    /// Ready adapters in this backend, starting with the default adapter.
    fn adapter_infos(&self) -> Vec<HalInfo> { vec![self.info()] }
    /// Optional per-session capability override (e.g. a composite backend routing each session
    /// to a different adapter/shader dialect). `None` keeps [`Backend::info`].
    fn session_info(&self, _world: &World, _session: u32) -> Option<HalInfo> {
        None
    }
    /// Executes one batch of commands. Borrowed slices in `view` are valid for this call only.
    fn submit(&mut self, world: &mut World, session: u32, view: &CmdView);
    /// Long driver work the batch's frames will need that can be done before it runs and
    /// without the HAL's lock (pipeline variants a frame uses first): `Hal::submit` runs it on
    /// the submitting session's thread with the lock released, so only that session waits for it.
    fn work_ahead(&mut self, _world: &World, _session: u32, _view: &CmdView) -> Option<Box<dyn FnOnce() + Send>> {
        None
    }
    /// One non-blocking step of the backend's loop: due timers, OS events, vsync, into the
    /// session's event queue. Blocking waits are the caller's (`Hal::pump`).
    fn step(&mut self, world: &mut World, session: u32);
    /// The nearest time (HAL clock ns) the backend has something due, if any (timers).
    fn next_due(&self, world: &World, session: u32) -> Option<u64>;
    /// The pixels of a window of the session (its newest finished frame), for the host side
    /// (automation snapshots). `None` when the backend has no raster or the window has no frame.
    /// Waits for the GPU: never called from the app's thread, only by the host.
    fn window_pixels(&mut self, _world: &mut World, _session: u32, _window: Option<Id>) -> Option<Pixels> {
        None
    }
    /// Begin a host read while the session and window are pinned by the HAL.
    /// Asynchronous backends enqueue the copy here and leave the wait to the host.
    fn begin_window_read(&mut self, world: &mut World, session: u32, window: Option<Id>) -> Option<WindowRead> {
        self.window_pixels(world, session, window).map(WindowRead::Ready)
    }
    /// The device side of the host's own objects (the font service's atlas textures, which belong
    /// to session 0): the hooks the executor uses for a session's commands, for the HAL itself.
    fn host_gpu(&mut self) -> Option<&mut dyn exec::Gpu> {
        None
    }
    /// How children's embedded windows' render targets are made: how many per window (a ring
    /// lets a child draw while its parent samples its last frame) and in which colour format.
    /// The default, one RGBA8 target, suits a backend that keeps one storage per window.
    fn embedded_surfaces(&self) -> crate::session::SurfaceSpec {
        crate::session::SurfaceSpec::default()
    }
    /// A session was opened: the backend sets up per-session state (the world has the session).
    fn session_opened(&mut self, _world: &mut World, _session: u32) {}
    /// A session is closing (also a relaunch of the same app key): free exactly the objects this
    /// session owns in the backend (headless: its table entries; the world frees them right
    /// after this call). Device-level state (device, queues, swapchains) and objects lent from
    /// the host stay.
    fn session_closed(&mut self, _world: &mut World, _session: u32) {}
    /// The host ends the process next ([`crate::Hal::before_exit`]; the backend already left the
    /// Hal): every thread of the backend's own that calls the driver (submits, presents, fence
    /// waits, pipeline compiles) is stopped and joined before this returns -- exit() runs the
    /// driver's exit handlers, which fault a thread still inside it. The last call a backend
    /// gets; no wait with a time limit (a thread that is gone is the only proof).
    fn before_exit(&mut self) {}
    /// The HAL drops this backend for another one while the process goes on (Android moves to
    /// GLES): like [`Backend::before_exit`], and what it still owed its sessions is delivered.
    #[cfg(target_os = "android")]
    fn retire(&mut self, _world: &mut World) { self.before_exit(); }
    /// Tests and automation: the next step handles the device as lost (removed by the OS) and
    /// replaces it as a real loss does (`exec::device_reset`). Backends without a device reset
    /// ignore it.
    fn simulate_device_loss(&mut self) {}
}

#[cfg(any(target_os = "android", test))]
pub mod android;
