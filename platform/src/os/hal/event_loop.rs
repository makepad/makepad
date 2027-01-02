//! The HAL client's event loop: open a session, then per turn pump events, feed them to Cx,
//! turn the platform ops into commands, run the frame beat when there is work, and submit.
//!
//! One crossing each way per turn (HAL.md 2): `hal_pump` brings events, `hal_submit` takes the
//! batch. A backend with a display clock (`info_flags::DISPLAY_CLOCK`: windows on a display)
//! announces a frame once per vsync after a `FrameRequest`, and the beat runs on that
//! announcement: an idle app asks for nothing and wakes for nothing. The headless backend and
//! offscreen windows have no display: the beat runs whenever Cx has work, 60 times a second,
//! or, for a batch renderer (`MAKEPAD_PAINT_INTERVAL`), as fast as the GPU completes frames.

use crate::{cx::{Cx, OsType}, event::hal_intake::hal_window_id, event::Event};
use makepad_hal::{hal_open, hal_pump, hal_submit, info_flags, open_flags, EventStore, OpenReq};
use crate::thread::SignalToUI;
use crate::ui_progress::{hold, GLOBAL_UI_PROGRESS};
use crate::pass_load::UiTime;
use super::loop_watch;
use relax_attr::relax;
use std::{cell::RefCell, rc::Rc};

/// Time between beats while the app animates or waits for a frame: 60 Hz. The headless backend
/// has no display to pace it; a window system's `FrameReady` takes this place.
pub(crate) const BEAT: std::time::Duration = std::time::Duration::from_nanos(16_666_667);
/// Backstop for an in-flight frame whose `FrameDone` has not arrived after this long: the
/// stalled serial is logged and retired so the event loop never freezes permanently.
const FRAME_STALL: std::time::Duration = std::time::Duration::from_secs(2);
/// The event store's payload room when nothing larger is asked for.
const EVENT_ARENA_BASE: usize = 1 << 20;
/// Room above the base that no pump used for this long is given back (the lease pool's
/// `BLOCK_IDLE_NS`).
const EVENT_ARENA_IDLE_NS: u64 = 5_000_000_000;

/// Payload room of the event store: the base, the camera's while a slot reads frames, and what
/// an announced payload needs. It grows at once; room above the base goes back once no pump
/// used it for `EVENT_ARENA_IDLE_NS`, so a large paste or an ended camera session does not
/// hold megabytes for the life of the process. Per pump: two compares, and a clock read only
/// while the room is above the base.
#[derive(Default)]
pub(crate) struct EventArena {
    /// the room asked for: an announced payload (`PayloadSize`), a batch of read records
    min: usize,
    /// the room held while a slot reads camera frames
    pub(super) standing: usize,
    /// when a pump last used room above the base (HAL clock ns)
    used_ns: u64,
}

impl EventArena {
    pub(crate) fn ask(&mut self, bytes: usize) {
        self.min = self.min.max(bytes);
    }

    fn base(&self) -> usize {
        EVENT_ARENA_BASE.max(self.standing)
    }

    /// The room a new store starts with.
    fn room(&self) -> usize {
        self.min.max(self.base())
    }

    /// The room the next pump needs when it is not `cap`. `now` (HAL clock ns) is read only
    /// while the room is above the base.
    fn resize(&mut self, cap: usize, now: impl Fn() -> u64) -> Option<ArenaResize> {
        let room = self.room();
        if room > cap {
            self.used_ns = now();
            return Some(ArenaResize::Grow(room));
        }
        let base = self.base();
        if cap > base && now().saturating_sub(self.used_ns) >= EVENT_ARENA_IDLE_NS {
            self.min = 0;
            return Some(ArenaResize::GiveBack { room: base, freed: cap - base });
        }
        None
    }

    /// A pump delivered `used` payload bytes.
    fn used(&mut self, used: usize, now: impl Fn() -> u64) {
        if used > self.base() {
            self.used_ns = now();
        }
    }
}

/// A new room for the event store: more at once, or the base again (the pump logs that).
#[derive(Debug, PartialEq)]
enum ArenaResize {
    Grow(usize),
    GiveBack { room: usize, freed: usize },
}

/// `MAKEPAD_PAINT_INTERVAL` (seconds): a process whose windows are hidden
/// (`MAKEPAD_HIDE_WINDOWS`) and draw offscreen work only (a batch renderer:
/// Stage's export parts) beats at this interval instead of 60 times a second,
/// as fast as the GPU completes frames (`Cx::hal_frames_in_flight` bound the
/// beats ahead of it). Ignored for windows on a display, which pace on it.
fn batch_interval() -> Option<std::time::Duration> {
    static INTERVAL: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *INTERVAL.get_or_init(|| {
        std::env::var_os("MAKEPAD_HIDE_WINDOWS")?;
        let value: f64 = std::env::var("MAKEPAD_PAINT_INTERVAL").ok()?.trim().parse().ok()?;
        (value.is_finite() && value > 0.0).then(|| std::time::Duration::from_secs_f64(value.max(0.0002)))
    })
}

/// A frame request the HAL has not answered for this long is made again.
const REREQUEST: std::time::Duration = std::time::Duration::from_millis(500);
/// How long a window close on its way holds the drawing back for the HAL's answer
/// (`HalClient::close_pending`); it normally comes within a millisecond or two.
const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
/// One budget for all glyph waits and rebuilds of a frame, including newly revealed text.
const GLYPH_WAIT: std::time::Duration = std::time::Duration::from_millis(250);
/// How long a window's first frame, drawn and with all its glyphs, waits in place for the
/// pipelines it draws (`Cx::first_frame_pipeline_wait`) before it is drawn again on a later beat.
const FIRST_FRAME_PIPELINE_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// How a first frame's wait for its pipelines ended (`Cx::first_frame_pipeline_wait`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PipelineHold {
    /// Every pipeline the frame draws answered. `redraw`: the app was told
    /// `Event::DrawShadersReady` meanwhile, so the drawing held may show a fallback and is
    /// drawn once more; otherwise it is the frame.
    Ready { redraw: bool },
    /// The budget ran out with pipelines still compiling: drawn again on a later beat.
    TimedOut,
    /// The app is quitting.
    Quit,
}

impl PipelineHold {
    /// The frame goes on: whether the drawing held is drawn once more first.
    pub(crate) fn ready(self) -> Option<bool> {
        if let Self::Ready { redraw } = self { Some(redraw) } else { None }
    }

    pub(crate) fn quit(self) -> bool {
        self == Self::Quit
    }
}

enum PumpWait {
    Idle,
    Gpu,
    Nested,
}

fn log_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("MAKEPAD_HAL_LOG").is_some())
}

/// Whether touch batch `cur` tells the app nothing the `next` event does not: `next` is a touch
/// batch of the same window with the same contacts in the same order, none starting or stopping
/// in either, and every contact moving in `cur` moves again in `next` (a `STABLE` contact
/// dispatches nothing, so a move it replaced would be lost).
fn touch_superseded(cur: &makepad_hal::HalEvent<'_>, next: &makepad_hal::HalEvent<'_>) -> bool {
    use makepad_hal::{buffers::{read_items, Wire}, input::touch, HalEvent, TouchPoint};
    let (HalEvent::Touch { window, count, touches }, HalEvent::Touch { window: next_window, count: next_count, touches: next_touches }) = (cur, next) else {
        return false;
    };
    let whole = |bytes: &[u8]| bytes.len() >= *count as usize * TouchPoint::SIZE;
    let held = |phase: u32| matches!(phase, touch::MOVE | touch::STABLE);
    window == next_window && *count > 0 && count == next_count && whole(*touches) && whole(*next_touches)
        && read_items::<TouchPoint>(*touches, *count).zip(read_items::<TouchPoint>(*next_touches, *count))
            .all(|(a, b)| a.id == b.id && held(a.phase) && held(b.phase) && (a.phase == touch::STABLE || b.phase == touch::MOVE))
}

fn app_key() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::env::current_exe().ok().hash(&mut h);
    h.finish() | 1
}

impl Cx {
    /// Attach a native context to an already opened HAL session. The embedder is
    /// its sole event consumer and retains responsibility for the session's lifetime.
    /// Call before pumping Startup; window creation and drawing follow the normal path.
    pub fn hal_attach_session(&mut self, info: makepad_hal::HalInfo) {
        assert!(self.hal.info.is_none(), "Cx already attached to a HAL session");
        assert_ne!(info.backend, makepad_hal::backend_id::NONE);
        self.hal.externally_driven = true;
        self.hal_init_session(info);
    }

    fn hal_init_session(&mut self, info: makepad_hal::HalInfo) {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        if info.backend == makepad_hal::backend_id::VULKAN { crate::screen_capture::set_surfaces_supported(); }
        #[cfg(target_os = "linux")]
        { self.os_type = if info.flags & info_flags::DIRECT_DISPLAY != 0 { crate::cx::OsType::LinuxDirect } else { crate::cx::OsType::LinuxWindow(crate::cx::LinuxWindowParams {
            custom_window_chrome: info.flags & info_flags::CLIENT_CHROME != 0,
        }) }; }
        #[cfg(target_os = "linux")]
        crate::screen::set_hal_direct_screens((info.flags & info_flags::DIRECT_DISPLAY != 0).then(Vec::new));
        crate::app_main::set_hal_window_manager(info.flags & info_flags::WM_HOSTED != 0);
        self.hal_take_info(info);
        // `MAKEPAD_PICK_VARIANTS=1`: every shader also compiles its pick variant from the start
        // (backend coverage of the pick emitters without an editor driving picks)
        if std::env::var_os("MAKEPAD_PICK_VARIANTS").is_some() {
            self.enable_pick_variants();
        }
        self.hal.frames.open(info.session, info);
        // MakepadOS delivers controllers to attached and app-owned sessions.
        // Desktop embedders continue to manage their own controller subscriptions.
        #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
        if cfg!(makepad_os) || !self.hal.externally_driven {
            self.hal.frames.w.game_out(0, makepad_hal::media::game_op::ENABLE, 0, 0, 0, 0, &[]);
        }
        self.register_async_load_probe("glyph", Cx::hal_glyph_loads);
        self.hal.events = Some(EventStore::new(info.session, 512, self.hal.event_arena.room()));
        super::register_wake_session(info.session);
    }

    /// What the HAL's backend draws with: the shader dialect, its formats and the GPU apps size
    /// their work to. Again when the HAL moves to another backend (`BackendChanged`).
    pub(crate) fn hal_take_info(&mut self, info: makepad_hal::HalInfo) {
        let supports = |format| info.formats & (1u64 << format) != 0;
        self.gpu_info.float_color_targets = supports(makepad_hal::format::RGBA32F);
        self.gpu_info.float16_blend_targets = supports(makepad_hal::format::RGBA16F);
        self.gpu_info.mixed_output_passes = info.backend != makepad_hal::backend_id::VULKAN
            || info.flags & info_flags::MIXED_OUTPUT_PASSES != 0;
        self.gpu_info.prefer_sdf_text = info.flags & info_flags::PREFER_SDF_TEXT != 0;
        self.gpu_info.backdrop_blur = info.backend != makepad_hal::backend_id::MALI;
        self.gpu_info.volume = Some(crate::texture::VolumeCaps {
            max_dimension: info.max_volume_dimension,
            r8_unorm: info.volume_formats & (1 << makepad_hal::format::R8) != 0,
            rgba8_unorm: info.volume_formats & (1 << makepad_hal::format::RGBA8) != 0,
        });
        self.gpu_info.texture_bc7 = supports(makepad_hal::format::BC7);
        self.gpu_info.texture_astc4x4 = supports(makepad_hal::format::ASTC4X4);
        self.gpu_info.max_texture_size = info.max_texture as usize;
        // Who the GPU is, for apps that size their work to it (a graphics
        // quality tier): the vendor from its PCI id, the driver's device name.
        let name = info.device_name();
        if !name.is_empty() {
            self.gpu_info.vendor = match info.vendor_id {
                0x10de => "nvidia", 0x1002 | 0x1022 => "amd", 0x8086 => "intel", 0x106b => "apple",
                0x5143 => "qualcomm", 0x13b5 => "arm", 0x1010 => "imagination", 0x14e4 => "broadcom",
                _ => "unknown",
            }.to_string();
            self.gpu_info.renderer = name;
        }
        self.gpu_info.discrete = match info.device_kind {
            makepad_hal::device_kind::DISCRETE => Some(true),
            makepad_hal::device_kind::INTEGRATED | makepad_hal::device_kind::SOFTWARE | makepad_hal::device_kind::VIRTUAL => Some(false),
            _ => None,
        };
        self.gpu_info.device_kind = match info.device_kind {
            makepad_hal::device_kind::INTEGRATED => crate::gpu_info::GpuDeviceKind::Integrated,
            makepad_hal::device_kind::DISCRETE => crate::gpu_info::GpuDeviceKind::Discrete,
            makepad_hal::device_kind::VIRTUAL => crate::gpu_info::GpuDeviceKind::Virtual,
            makepad_hal::device_kind::SOFTWARE => crate::gpu_info::GpuDeviceKind::Software,
            _ => crate::gpu_info::GpuDeviceKind::Unknown,
        };
        crate::gpu_info::set_max_gpu_buffer_bytes(info.max_buffer);
        crate::gpu_info::set_gpu_working_set_bytes(info.working_set);
        self.gpu_info.classify(crate::gpu_info::gpu_working_set_bytes());
        if info.working_set != 0 {
            self.gpu_admission.follow_hardware(&self.hardware_budgets());
            let envelope = crate::retained_instances::retained_device_envelope(
                info.working_set,
                info.working_set,
                false,
            );
            if !self.draw_lists.1.allocations.has_device_limit() {
                self.draw_lists.1.allocations.set_device_limit(envelope);
            }
            if self.publications.envelope() == 0 {
                self.publications.set_envelope(envelope);
            }
        }
        self.hal.info = Some(info);
    }

    /// One externally scheduled turn. Hidden contexts still consume events and
    /// service actions, but leave their draw tree pending. No session is closed here.
    pub fn hal_session_turn(&mut self, timeout_ns: u64, present: bool) -> bool {
        assert!(self.hal.externally_driven);
        if self.hal.info.is_none() { return false; }
        let _turn = GLOBAL_UI_PROGRESS.enter_turn();
        if !self.hal_pump_events(timeout_ns, PumpWait::Idle) { return false; }
        self.hal_service_signals();
        self.call_event_handler(&Event::Signal);
        if !self.hal_handle_platform_ops() { self.hal_submit_batch(); return false; }
        // the caller's loop is held here, in the pump, while its frames fill the GPU: a turn
        // still brings a frame, at the GPU's pace
        while present {
            let Some(wait) = self.hal_frames_wait_ns() else { break };
            if !self.hal_pump_events(wait, PumpWait::Gpu) { return false; }
            if self.hal_frames_room() { break; }
        }
        if present && !self.hal_beat() { self.hal_submit_batch(); return false; }
        let alive = self.hal_handle_platform_ops();
        self.hal_run_tasks();
        self.hal_submit_batch();
        alive
    }

    /// Ends a session attached with [`Cx::hal_attach_session`] as its own loop ends one:
    /// `Quit` in a last batch makes the HAL free what it owns (buffers, textures, pipelines,
    /// windows). The context takes no turn after it (a turn reports the session ended).
    pub fn hal_close_session(&mut self) {
        assert!(self.hal.externally_driven);
        let Some(info) = self.hal.info else { return };
        self.hal.frames.w.quit();
        self.hal_submit_batch();
        super::unregister_wake_session(info.session);
        self.hal.info = None;
        self.hal_cancel_buffer_reads();
        GLOBAL_UI_PROGRESS.mark_exited();
        crate::remote::on_loop_exit();
    }

    pub fn event_loop(cx: Rc<RefCell<Cx>>) {
        // a program that runs the event loop is an app, also one whose entry is written out by
        // hand without `app_main!`'s call (the loader took such an app for a batch program)
        crate::relax_app_main();
        cx.borrow_mut().self_ref = Some(cx.clone());
        cx.borrow_mut().hal_run();
        // A hosted app's domain is torn down when its threads end: the Cx, which owns the senders
        // its workers (the font rasterizer's) wait on, must go. `self_ref` is a cycle that
        // keeps it alive otherwise. The process's own app exits with the process instead.
        if crate::restart::hosted() {
            cx.borrow_mut().self_ref = None;
        }
    }

    /// Runs one turn's work so that a panic inside it is contained, as the deleted macOS backend
    /// contained one per event: the panic hook has reported it, then `Cx` is put back in order
    /// (the draw state, the script VM check, the exploded view that is the usual suspect) and a
    /// full redraw starts from a clean slate. `or` is what the turn reports after a panic.
    pub(super) fn hal_guarded(&mut self, or: bool, f: impl FnOnce(&mut Cx) -> bool) -> bool {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        match catch_unwind(AssertUnwindSafe(|| f(self))) {
            Ok(alive) => alive,
            Err(_) => {
                // an intake that unwound took the event store with it
                if self.hal.events.is_none() {
                    if let Some(info) = self.hal.info {
                        self.hal.events = Some(EventStore::new(info.session, 512, self.hal.event_arena.room()));
                    }
                }
                self.recover_after_caught_panic();
                self.sploded_recover_after_panic();
                crate::error!("hal: a panic was contained; the app goes on with a full redraw");
                or
            }
        }
    }

    /// Runs the futures spawned through `cx.spawner()` until they wait on something (the old
    /// macOS backend did so after every event). A panicking task is contained and reported.
    pub(super) fn hal_run_tasks(&mut self) {
        let _phase = crate::thread::ui_phase(crate::thread::UiPhase::Tasks);
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let Some(executor) = self.executor.take() else { return };
        let stalled = catch_unwind(AssertUnwindSafe(|| executor.run_until_stalled()));
        self.executor = Some(executor);
        if stalled.is_err() {
            crate::error!("hal: a spawned task panicked; it is dropped");
        }
    }

    /// The first-draw watch's round (`first_draw`): once per run, its flight-recorder event when
    /// a run that started and beat paints no window round after round with no frame on its way.
    fn first_draw_round(&mut self, display_clock: bool, reasked: bool) {
        if self.first_draw.done() {
            return;
        }
        let round = crate::first_draw::Round {
            painted: self.window_paints != 0,
            window: self.first_draw_window(),
            hidden: self.frames_held(),
            work: self.hal_has_work(),
            reasked,
        };
        if !self.first_draw.round(round) {
            return;
        }
        let b = |v: bool| v as u8;
        let ids: Vec<_> = self.windows.id_iter().filter(|id| self.windows[*id].is_created).collect();
        let ready = ids.iter().filter(|id| self.hal.window_ready(**id)).count();
        let paused = ids.iter().filter(|id| self.windows[**id].paint_paused).count();
        let shown = ids.iter().filter(|id| self.hal.glyph_wait.presented.contains(&hal_window_id(**id))).count();
        let (dry, beats, live_edits, patches, events) = self.first_draw.counts();
        let state = format!(
            "no window painted: redraw {} dirty {} next {} draws {} hosted {} clock {} lost {}; windows {} ready {} paused {} shown {}; LiveEdit {} patch {}",
            b(self.need_redrawing()), b(self.any_passes_dirty()), b(self.has_pending_next_frames()), b(self.app_draws_now()),
            b(self.hal.hosted.is_some()), b(display_clock), b(self.hal.device_lost), ids.len(), ready, paused, shown, live_edits, patches,
        );
        // (the events first: the state's mark has the recording written)
        crate::makepad_error_log::flight::mark_ab(crate::first_draw::CAT_EVENTS, &format!("before: {}", self.first_draw.events_text()), events as u64, 0);
        crate::makepad_error_log::flight::mark_ab(crate::first_draw::CAT, &state, dry as u64, beats as u64);
    }

    /// A window the first-draw watch waits for: made (a tray dropdown is made on first use) and
    /// not paused by the app.
    fn first_draw_window(&self) -> bool {
        self.windows.id_iter().any(|id| self.windows[id].is_created && !self.windows[id].paint_paused)
    }

    /// The paint clock stands still when nothing needs a frame: it beats for a frame's work
    /// (`hal_frame_work`) and for NextFrame requests to dispatch.
    pub(super) fn hal_has_work(&self) -> bool {
        self.hal_frame_work()
            || (!self.frames_held() && self.has_pending_next_frames() && !crate::remote::app_clock::enabled())
    }

    /// The work a beat has for a frame, NextFrame requests aside: those ask for a beat, which
    /// draws only if a handler asks for a draw. The frame trace's due frame (`hal_trace_turn`).
    fn hal_frame_work(&self) -> bool {
        if self.frames_held() {
            return false;
        }
        #[cfg(target_os = "android")]
        if self.hal.pending_ime_hide {
            return true;
        }
        self.any_passes_dirty()
            || (self.need_redrawing() && self.app_draws_now())
            || self.demo_time_repaint
            // the next beat runs them (`run_live_edit_if_needed`)
            || self.pending_script_reapply
            || self.pending_live_edit_request
            || self.has_pending_live_edit_reload()
            || !self.screenshot_requests.is_empty()
            || !self.draw_shaders.compile_set.is_empty()
            || crate::remote::needs_ticks()
            || self.hal_software_video_active()
            || !self.pick.requests.is_empty()
            || self.staged_uploads_pending()
            || self.hal_time_repaint_due()
    }

    /// Whether it's time to ask for the next `time_fps` frame: a display answers on its next tick,
    /// the one nearest the frame's due, and other backends answer at once.
    fn hal_time_repaint_due(&self) -> bool {
        !self.hal.surface_lost && self.hal_time_repaint_ask_at().is_some_and(|at| self.hal_now() >= at)
    }

    /// How long the loop can sleep before it asks for the next `time_fps` frame, or `None` when
    /// no frame is coming or none can paint (a hosted child that's held, a lost GPU or surface).
    fn hal_time_repaint_wait_ns(&self) -> Option<u64> {
        if self.hal.device_lost || self.hal.surface_lost || self.frames_held() {
            return None;
        }
        let at = self.hal_time_repaint_ask_at()?;
        Some(((at - self.hal_now()).max(0.0) * 1e9).ceil() as u64)
    }

    /// When we ask for the next `time_fps` frame: the first moment it may paint, half a tick before its due.
    fn hal_time_repaint_ask_at(&self) -> Option<f64> {
        let interval = self.hal.frame_interval;
        // Android's Choreographer takes a request through the main thread's looper to SurfaceFlinger, which can
        // take longer than half a tick, so there we ask a quarter tick after the tick before the one it lands on.
        #[cfg(target_os = "android")]
        if self.hal_info_flags() & info_flags::DISPLAY_CLOCK != 0 {
            return self.time_repaint_tick_wake(self.time_fps_clock.frame_time, interval).map(|at| at + interval * 0.25);
        }
        self.time_repaint_request_at(interval)
    }

    fn hal_run(&mut self) {
        let _loop_guard = GLOBAL_UI_PROGRESS.enter_loop();
        #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "macos", target_os = "windows"))]
        fn termination_requested() -> bool {
            crate::os::termination_signal::seen()
        }
        #[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "macos", target_os = "windows")))]
        fn termination_requested() -> bool {
            false
        }
        // before anything reads a relative path or loads a resource
        let dev_launch = dev_launch_begin();
        #[cfg(any(target_os = "ios", target_os = "tvos"))]
        install_panic_log();
        self.os_type = host_os_type();
        let hosted = crate::app_main::should_run_stdin_loop_from_env();
        // a desktop keyboard is physical (hosted children hear it from their host at startup)
        #[cfg(any(target_os = "macos", target_os = "windows", all(target_os = "linux", not(target_os = "android"))))]
        if !hosted {
            self.set_physical_keyboard_state(true);
        }
        if hosted {
            if !Self::has_studio_web_socket() {
                crate::error!("--stdin-loop mode requires a studio websocket");
                return;
            }
            self.in_makepad_studio = true;
            self.hal.hosted = Some(Default::default());
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            if let Err(error) = self.hal_hosted_start_transport() {
                crate::error!("hal hosted transport: {error}");
                return;
            }
            self.studio_backlog = Some(Default::default());
            self.stdin_install_wake();
        }
        let dpi_hint = std::env::var("MAKEPAD_HAL_DPI").ok().and_then(|s| s.parse::<f32>().ok()).filter(|d| *d > 0.0).unwrap_or(1.0);
        // `MAKEPAD_HAL_BACKEND=headless|offscreen|metal|vulkan`: Metal is the macOS default;
        // Linux defaults to desktop Vulkan; hidden/offscreen requests do not start an OS shell.
        let mut windows = 0;
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        if hosted { windows |= open_flags::OFFSCREEN_WINDOWS; }
        // a script (or the remote bridge) reads windows back: they keep their newest frame
        if std::env::var_os("MAKEPAD_HAL_SCRIPT").is_some() || crate::remote::requested() {
            windows |= open_flags::RETAIN_WINDOWS;
        }
        if crate::remote::requested() {
            windows |= open_flags::NO_FOCUS;
        }
        if !Self::log_says_ends() {
            windows |= open_flags::QUIET_CLOSE;
        }
        if crate::launched_hidden_until_first_present() {
            windows |= open_flags::HIDDEN_UNTIL_PRESENT;
        }
        if crate::app_main::is_window_manager() {
            windows |= open_flags::WINDOW_MANAGER;
        }
        if crate::background_launch::background_launch_allowed() {
            windows |= open_flags::BACKGROUND_LAUNCH;
        }
        let req = OpenReq::from_env(app_key(), windows, dpi_hint);
        let mut info = hal_open(&req);
        // a service (it outlives the window manager) never depends on a desktop session: with
        // none it may join, it runs headless, without windows or tray, until it starts again
        if info.session == 0 && crate::app_main::outlives_window_manager() && req.backend != makepad_hal::backend_id::HEADLESS {
            crate::warning!("hal: no desktop session for this service; it runs headless (no windows, no tray)");
            info = hal_open(&OpenReq { backend: makepad_hal::backend_id::HEADLESS, flags: 0, ..req });
        }
        if info.session == 0 {
            crate::error!("hal: the HAL refused to open a session");
            self.hal.hosted.take();
            return;
        }
        self.hal_init_session(info);
        let display_clock = info.flags & info_flags::DISPLAY_CLOCK != 0;
        // a batch renderer beats as the GPU completes frames, not 60 times a second
        let batch = batch_interval().filter(|_| !display_clock && !hosted);
        let period = batch.unwrap_or(BEAT);
        let mut next_beat = std::time::Instant::now();
        // a frame asked for and not yet announced: when, so a lost request is asked again
        let mut requested: Option<std::time::Instant> = None;
        let mut host_poll_due = hosted;
        // a quit came while this turn's handlers ran (hal_quit_on_its_way): the next pump takes it at once
        let mut quit_due = false;
        // the UI thread's time outside the idle wait, from this turn's wake (`pass_load`)
        let mut busy_from = None;
        #[cfg(target_os = "android")]
        let mut performance_hint = if hosted { None } else { makepad_hal::android::PerformanceHint::for_this_thread(period) };
        'turns: loop {
            self.hal_retire_completed_frames();
            // A signal raised with no wake to carry it (before the session opened: its wake
            // reached no pump) is serviced now; `set_*_signal` wakes only on the flag's rising
            // edge, so left pending it silenced every later wake (a hosted child then slept
            // through its host's messages: the cold `makepad run` Browser showed no page).
            let signal_pending = SignalToUI::any_pending();
            let quit_now = std::mem::take(&mut quit_due);
            // Terminated while hosted: the host's Ticks are not what the shutdown waits for
            // (the host may be gone, or hung), so the child runs its own timers until it quits.
            let quitting = hosted && termination_requested();
            // a close on its way: wait for its answer (or the wait's end), not for the next beat
            let close_wait = self.hal.close_pending.filter(|_| !hosted).map(|t| CLOSE_WAIT.saturating_sub(t.elapsed())).filter(|w| !w.is_zero());
            let mut gpu_wait = false;
            let timeout = if let Some(timeout) = self.hal_immediate_timeout(host_poll_due || signal_pending || quit_now) {
                timeout
            } else if let Some(wait) = close_wait {
                wait.as_nanos() as u64
            } else if quitting {
                self.hal.hosted.as_ref().and_then(|hosted| hosted.timers.next_due_in()).map_or(u64::MAX, |secs| (secs * 1e9) as u64)
            } else if hosted || self.hal.device_lost {
                // Host input, GPU completion (`FrameDone`) and worker signals all wake the HAL pump.
                // The host schedules logical timers, so an idle child needs no polling.
                // A lost GPU device draws nothing: the pump sleeps until the HAL's DeviceReset
                // (or input, a signal) wakes it.
                // A child's `time_fps` frame that may paint has a Tick coming, and that wakes it. We ask
                // here too since it may have come due after this turn's demand, and repeats are coalesced.
                match self.hal_time_repaint_wait_ns() {
                    Some(0) => {
                        self.hal_hosted_announce_demand();
                        u64::MAX
                    }
                    Some(wait) => wait,
                    None => u64::MAX,
                }
            } else if let Some(wait) = self.hal_frames_wait_ns() {
                gpu_wait = true;
                // When `hal_frames_in_flight` frames are already on the GPU, the pump waits for the
                // oldest fence's `FrameDone` before starting another beat, bounded by `FRAME_STALL`.
                makepad_hal::profile::count("beat waited: frames on the GPU");
                wait
            } else if display_clock || !self.hal_has_work() {
                // idle: sleep until an event, a timer the app set, a wake or the next `time_fps` frame;
                // a frame asked for and not announced is asked again when its wait runs out
                match requested.filter(|_| display_clock && self.hal_has_work()) {
                    // Android's shell holds a paused app's request till it's back, so it sleeps meanwhile
                    #[cfg(target_os = "android")]
                    Some(_) if makepad_hal::hal_frame_requests_held() => u64::MAX,
                    Some(at) => (at + REREQUEST).saturating_duration_since(std::time::Instant::now()).as_nanos() as u64,
                    // A missing draw wakes to count idle rounds. A held draw already has a wake coming.
                    None if self.first_draw.armed() && self.first_draw_window() => {
                        crate::first_draw::IDLE_ROUND_NS.min(self.hal_time_repaint_wait_ns().unwrap_or(u64::MAX))
                    }
                    None => self.hal_time_repaint_wait_ns().unwrap_or(u64::MAX),
                }
            } else {
                next_beat.saturating_duration_since(std::time::Instant::now()).as_nanos() as u64
            };
            #[cfg(target_os = "android")]
            if let Some(hint) = performance_hint.as_mut() {
                hint.start_turn(!self.hal_has_work() || self.hal.device_lost);
            }
            loop_watch::in_pump(timeout > 0);
            self.pass_load.spent(UiTime::Busy, busy_from.take());
            GLOBAL_UI_PROGRESS.set_hold(hold::GPU_FLIGHT,
                gpu_wait || !self.hal.in_flight.is_empty() || self.pipelines_pending() > 0);
            let alive = self.hal_guarded(true, |cx| cx.hal_pump_events(timeout, if gpu_wait { PumpWait::Gpu } else { PumpWait::Idle }));
            busy_from = self.pass_load.mark();
            loop_watch::in_pump(false);
            if crate::frame_trace::on() {
                self.hal.frame_trace.work_from(makepad_hal::clock_ns() as f64 * 1e-9);
            }
            // (the intake said why: its last window closed, or the window system asked it to quit)
            if !alive {
                break 'turns;
            }

            // what other threads asked for: signals, actions, the control channel
            self.hal_service_pending_wake(signal_pending);
            if !self.hal_handle_platform_ops() {
                if Self::log_says_ends() {
                    crate::log!("hal: the app quit");
                }
                self.call_event_handler(&Event::Shutdown);
                self.hal_submit_batch();
                break 'turns;
            }
            // A window close on its way (the app's close button asked the window system, or a
            // close was accepted): it goes to the HAL now, and nothing is drawn until the HAL
            // answers. A slow frame (seconds under load) never stands between a close and the
            // window going.
            if !hosted && self.hal.close_pending.is_some_and(|t| t.elapsed() < CLOSE_WAIT) {
                self.hal_submit_batch();
                continue 'turns;
            }
            if hosted {
                // Startup and its CreateWindow ops precede any host input. A consumed batch
                // gets another nonblocking pump, including wakes consumed by the glyph wait.
                let Some(received) = self.hal_hosted_poll() else { break 'turns };
                host_poll_due = received;
                if quitting {
                    // Nothing is drawn or announced to the host: timers and signals run.
                    self.hosted_hidden = true;
                    if !self.hal_guarded(true, |cx| cx.hal_beat()) {
                        self.call_event_handler(&Event::Shutdown);
                        self.hal_submit_batch();
                        break 'turns;
                    }
                }
            }
            // a hosted app beats at its host's Ticks, and at once for its XR window's frames, both
            // while its frames on the GPU leave room (an XR frame held keeps its beat for later)
            let xr_beat = std::mem::take(&mut self.hal.xr_beat);
            if hosted && xr_beat && !quitting && !self.hal.device_lost && !self.hal_frames_room() {
                self.hal.xr_beat = true;
            } else if hosted && xr_beat && !quitting && !self.hal.device_lost {
                if !self.hal_guarded(true, |cx| cx.hal_beat()) {
                    self.call_event_handler(&Event::Shutdown);
                    self.hal_submit_batch();
                    break 'turns;
                }
                self.hal_submit_batch();
                self.hal_xr_frame_out();
            }
            // A quit asked for while this turn's handlers ran (a window manager's DomainStop, the
            // system's quit, a termination signal) is taken before anything more is drawn: a cold
            // app asked to quit during its Startup drew its first frame first, which compiled its
            // whole tree's draw code after the quit (5,300 lazy compiles of a counter's 14,600).
            if !hosted {
                #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "macos", target_os = "windows"))]
                if crate::os::termination_signal::requested() {
                    self.handle_termination_signal();
                    if !self.hal_handle_platform_ops() {
                        self.call_event_handler(&Event::Shutdown);
                        self.hal_submit_batch();
                        break 'turns;
                    }
                }
                if makepad_hal::hal_quit_on_its_way(info.session) {
                    quit_due = true;
                    self.hal_submit_batch();
                    continue 'turns;
                }
            }
            let gpu_ready = self.hal_frames_room();
            let announced = gpu_ready && std::mem::take(&mut self.hal.beat);
            if announced { loop_watch::ready(); }
            let due = std::time::Instant::now() >= next_beat && gpu_ready;
            if !hosted && !self.hal.device_lost && (announced || (!display_clock && due && self.hal_has_work())) {
                requested = None;
                if log_enabled() && announced {
                    eprintln!("[hal-client] session={} FrameReady starts draw beat", info.session);
                }
                // XR frames keep the headset's pace, not the beat's
                #[cfg(target_os = "android")]
                if let Some(hint) = performance_hint.as_mut() {
                    match self.hal.xr {
                        Some(_) => hint.skip_frame(),
                        None => hint.start_frame(self.repaint_id, display_clock),
                    }
                }
                if !self.hal_guarded(true, |cx| cx.hal_beat()) {
                    self.call_event_handler(&Event::Shutdown);
                    self.hal_submit_batch();
                    break 'turns;
                }
                // A hide still pending after this draw really hides the keyboard,
                // unless the draw queued a `ShowTextIME` for an input that took focus.
                #[cfg(target_os = "android")]
                if self.hal.pending_ime_hide
                    && !self.platform_ops.iter().any(|queued| matches!(queued, crate::cx_api::CxOsOp::ShowTextIME(..)))
                {
                    self.hal_send_pending_ime_hide();
                }
                // a fixed cadence: the next beat is one period after this one was DUE, not after
                // its work ended (that made the period 16.7 ms + the beat's CPU time: ~48 fps
                // offscreen); a beat more than a period late (idle, a stall) starts a new cadence
                let now = std::time::Instant::now();
                next_beat = if next_beat + period > now { next_beat + period } else { now + period };
                if xr_beat {
                    self.hal_submit_batch();
                    self.hal_xr_frame_out();
                }
            }
            if !self.hal_handle_platform_ops() {
                self.call_event_handler(&Event::Shutdown);
                self.hal_submit_batch();
                break 'turns;
            }
            // No draw is coming to wait for if no window is ready, the surface is gone, the
            // Activity is paused or the GPU device is lost, so a hide goes out now.
            #[cfg(target_os = "android")]
            if self.hal.pending_ime_hide
                && (self.hal.no_surface || self.hal.activity_paused || self.hal.device_lost
                    || !self.windows.id_iter().any(|w| self.hal.window_ready(w)))
            {
                self.hal_send_pending_ime_hide();
            }
            // work for the next vsync: ask each window for a frame
            let mut reasked = false;
            if hosted {
                self.hal_hosted_announce_demand();
            } else if display_clock && !self.hal.device_lost && self.hal_has_work() && !self.hal.beat && requested.is_none_or(|t| t.elapsed() > REREQUEST) {
                let ids: Vec<_> = self.windows.id_iter().filter(|w| self.hal.window_ready(*w)).collect();
                let asked = !ids.is_empty();
                for id in ids {
                    self.hal.frames.w.frame_request(hal_window_id(id));
                }
                reasked = asked && requested.is_some();
                // only a request made waits out REREQUEST: a window that gets ready after a turn
                // that had none to ask is asked on the turn its readiness wakes
                if asked {
                    let now = std::time::Instant::now();
                    requested = Some(now);
                    loop_watch::requested(now);
                }
            }
            self.hal_run_tasks();
            self.hal_submit_batch();
            self.hal_trace_turn(!self.hal.in_flight.is_empty());
            self.first_draw_round(display_clock, reasked);
            // what this turn leaves the loop waiting for, read by `loop` without the UI thread
            loop_watch::publish(display_clock && self.hal_has_work(), self.hal.beat,
                self.hal.in_flight.len(), self.hal.in_flight.front().map(|&(_, at)| at), self.hal_frames_in_flight());
            #[cfg(target_os = "android")]
            if let Some(hint) = performance_hint.as_mut() {
                hint.finish_frame(self.repaint_id);
            }
        }
        GLOBAL_UI_PROGRESS.set_hold(hold::GPU_FLIGHT, false);
        loop_watch::publish(false, false, 0, None, self.hal_frames_in_flight());
        // the session ends: Quit in the last batch makes the HAL free what it owns (textures,
        // buffers, pipelines, windows)
        self.hal.frames.w.quit();
        self.hal_submit_batch();
        super::unregister_wake_session(info.session);
        self.hal.hosted.take();
        if crate::restart::hosted() {
            crate::restart::stop_workers(&self.thread_spawner);
        }
        if let Some(dir) = dev_launch {
            // the app closed its own windows rather than being killed: the only outcome the
            // development runner reads as a clean exit
            let _ = std::fs::write(dir.join("status"), "0\n");
        }
    }

    /// Pump font answers, including a final nonblocking drain when the deadline expires.
    /// The OS wake is consumed by the pump. Leave its signal work for the outer turn.
    fn hal_wait_for_glyphs(&mut self, end: std::time::Instant, mut pump: impl FnMut(&mut Cx, u64) -> bool) -> bool {
        while !self.hal.glyph_wait.pending.is_empty() {
            self.hal_submit_batch();
            let remaining = end.saturating_duration_since(std::time::Instant::now());
            if !pump(self, remaining.as_nanos() as u64) || !self.hal_handle_platform_ops() {
                return false;
            }
            if remaining.is_zero() {
                break;
            }
        }
        true
    }

    /// A nested pump can have already consumed the OS notification for an outstanding wake.
    fn hal_immediate_timeout(&self, work_due: bool) -> Option<u64> {
        (work_due || self.hal.wake).then_some(0)
    }

    fn hal_service_pending_wake(&mut self, signal_pending: bool) {
        if std::mem::take(&mut self.hal.wake) || signal_pending {
            self.hal_service_signals();
        }
    }

    /// The normal session pump, also used while a built draw waits for its glyphs. Input,
    /// media, close and wake events keep their usual order and handling during that wait.
    fn hal_pump_events(&mut self, timeout_ns: u64, wait: PumpWait) -> bool {
        self.hal_pump_events_answered(timeout_ns, wait).0
    }

    /// `hal_pump_events`, and whether it told the app `Event::DrawShadersReady` (a pipeline
    /// answered while a caller with a fallback waited on it).
    fn hal_pump_events_answered(&mut self, timeout_ns: u64, wait: PumpWait) -> (bool, bool) {
        let mut store = self.hal.events.take().expect("event store");
        let mut buf = store.buf();
        if let Some(resize) = self.hal.event_arena.resize(buf.arena_cap as usize, makepad_hal::clock_ns) {
            let room = match resize {
                ArenaResize::Grow(room) => room,
                ArenaResize::GiveBack { room, freed } => {
                    crate::log!("hal: the event arena gives back {} MB unused for {} s", freed >> 20, EVENT_ARENA_IDLE_NS / 1_000_000_000);
                    room
                }
            };
            store = EventStore::new(buf.session, buf.cap as usize, room);
            buf = store.buf();
        }
        let n = match wait {
            PumpWait::Idle => {
                let _g = crate::thread::ui_idle();
                if timeout_ns > 0 { GLOBAL_UI_PROGRESS.set_in_pump(); }
                let n = hal_pump(timeout_ns, &mut buf);
                GLOBAL_UI_PROGRESS.leave_pump_and_begin_turn();
                n
            }
            PumpWait::Gpu => {
                let _g = crate::thread::ui_phase(crate::thread::UiPhase::GpuWait);
                let _hold = GLOBAL_UI_PROGRESS.hold(hold::GPU_FLIGHT);
                let from = makepad_hal::clock_ns();
                if timeout_ns > 0 { GLOBAL_UI_PROGRESS.set_in_pump(); }
                let n = hal_pump(timeout_ns, &mut buf);
                GLOBAL_UI_PROGRESS.leave_pump_and_begin_turn();
                // the next beat's `gpu-wait` phase: from the first such wait to the last
                let waited = &mut self.hal.gpu_waited;
                if waited[0] == 0 { waited[0] = from; }
                waited[1] = makepad_hal::clock_ns();
                n
            }
            PumpWait::Nested => hal_pump(timeout_ns, &mut buf),
        };
        self.hal.event_arena.used(buf.arena_len as usize, makepad_hal::clock_ns);
        let intake_start = makepad_hal::profile::on().then(makepad_hal::clock_ns);
        let mut alive = true;
        // Pointer moves are coalesced per batch: a move directly followed by another move of
        // the same window and modifiers is dropped and its delta carried into the next, so a
        // fast pointer costs the app one move per pump, not one per hardware sample. Touch
        // batches likewise give way to a next batch that moves the same contacts again.
        let mut events = store.reader(n, buf.arena_len).peekable();
        let mut carry = (0.0, 0.0);
        while let Some((time_ns, mut event)) = events.next() {
            use makepad_hal::HalEvent;
            if events.peek().is_some_and(|(_, next)| touch_superseded(&event, next)) {
                continue;
            }
            if let HalEvent::MouseMove { window, dx, dy, mods, .. } = event {
                if let Some((_, HalEvent::MouseMove { window: next_window, mods: next_mods, .. })) = events.peek() {
                    if *next_window == window && *next_mods == mods {
                        carry = (carry.0 + dx, carry.1 + dy);
                        continue;
                    }
                }
                if let HalEvent::MouseMove { dx, dy, .. } = &mut event {
                    *dx += carry.0;
                    *dy += carry.1;
                }
                carry = (0.0, 0.0);
            }
            if log_enabled() {
                use makepad_hal::HalEvent;
                match event {
                    HalEvent::Geom { .. }
                    | HalEvent::SafeArea { .. }
                    | HalEvent::Display { .. }
                    | HalEvent::Lifecycle { .. }
                    | HalEvent::Focus { .. }
                    | HalEvent::ImeAnimate { .. }
                    | HalEvent::ImeResize { .. }
                    | HalEvent::ImeState { .. }
                    | HalEvent::PhysicalKeyboard { .. }
                    | HalEvent::FrameReady { .. }
                    | HalEvent::PipelineReady { .. }
                    | HalEvent::FrameDone { .. } => {
                        eprintln!("[hal-client] session={} received {event:?}", buf.session);
                    }
                    HalEvent::FontOpened { font, status, .. } => {
                        eprintln!("[hal-client] session={} FontOpened font={font} status={status}", buf.session);
                    }
                    HalEvent::GlyphsReady { font, count, .. } => {
                        eprintln!("[hal-client] session={} GlyphsReady font={font} count={count}", buf.session);
                    }
                    _ => {}
                }
            }
            if !self.hal_intake(time_ns, event) {
                alive = false;
                break;
            }
        }
        self.hal.events = Some(store);
        // a pipeline was made or failed while an app waited on `draw_shader_ready`: it asks again
        let answered = alive && self.hal.frames.take_answer();
        if answered {
            self.call_event_handler(&Event::DrawShadersReady);
        }
        if let Some(start) = intake_start { self.hal.profile_input_ns += makepad_hal::clock_ns() - start; }
        (alive, answered)
    }

    /// The HAL pipelines of the shaders queued for compilation go into the next batch. Whether
    /// any were queued.
    pub(crate) fn hal_compile_queued_shaders(&mut self) -> bool {
        if self.draw_shaders.compile_set.is_empty() {
            return false;
        }
        let mut fb = std::mem::take(&mut self.hal.frames);
        {
            let _phase = crate::thread::ui_phase(crate::thread::UiPhase::PipelineUpload);
            self.fb_compile_shaders(&mut fb);
        }
        self.hal.frames = fb;
        true
    }

    /// The app's Startup handler returned: the pipelines of the shaders it instantiated go to the
    /// HAL now, not after the first draw walk, so they compile while the windows open and the
    /// first frame is drawn, and that frame is held for less. The set is the one the first beat
    /// would send (no prediction list); shaders the first draw adds follow from the beat as before.
    pub(crate) fn hal_startup_shaders(&mut self) {
        if self.hal_compile_queued_shaders() {
            self.hal_submit_batch();
        }
    }

    /// A window's first frame is drawn, all its glyphs are there, and the HAL still compiles
    /// pipelines it draws: waits for them in place, until `end`, instead of drawing the frame
    /// again on every beat until they answer. `turn(cx, timeout_ns)` is one turn of the wait
    /// (`hal_first_frame_pipeline_turn`: the batch out, the HAL's events in, signals and platform
    /// ops served): `None` when the app quits, else whether the app heard
    /// `Event::DrawShadersReady` in it. Never a partial first frame: the frame goes on only once
    /// nothing it draws is pending, and a drawing that may hold a fallback is drawn again.
    // A slow launch finds its pipelines ready by the first frame, a fast one often does not.
    #[relax(keep_reachable)]
    pub(crate) fn first_frame_pipeline_wait(&mut self, end: std::time::Instant, mut turn: impl FnMut(&mut Cx, u64) -> Option<bool>) -> PipelineHold {
        let mut redraw = false;
        loop {
            let remaining = end.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return PipelineHold::TimedOut;
            }
            let Some(answered) = turn(self, remaining.as_nanos() as u64) else { return PipelineHold::Quit };
            redraw |= answered;
            let mut fb = std::mem::take(&mut self.hal.frames);
            let pending = self.fb_frame_pipelines_pending(&mut fb);
            self.hal.frames = fb;
            if pending == 0 {
                return PipelineHold::Ready { redraw };
            }
        }
    }

    /// One turn of the first frame's wait for its pipelines, with the glyph wait's primitives.
    /// No FramePacket exists yet: the batch carries the pipeline requests and wants only.
    fn hal_first_frame_pipeline_turn(&mut self, timeout_ns: u64) -> Option<bool> {
        self.hal_submit_batch();
        let (alive, answered) = self.hal_pump_events_answered(timeout_ns, PumpWait::Nested);
        if !alive {
            return None;
        }
        if std::mem::take(&mut self.hal.wake) {
            self.hal_service_signals();
        }
        if !self.hal_handle_platform_ops() {
            return None;
        }
        Some(answered)
    }

    /// One batch to the HAL, then the memory its slices pointed at is ours again.
    pub(super) fn hal_submit_batch(&mut self) {
        let from = self.pass_load.mark();
        self.hal_submit_batch_now();
        self.pass_load.spent(UiTime::Submit, from);
    }

    fn hal_submit_batch_now(&mut self) {
        let _phase = crate::thread::ui_phase(crate::thread::UiPhase::Submit);
        // Readback callbacks and pipeline readiness can enqueue compute without
        // a Draw/NextFrame event. Flush it on this turn, even with paint withheld.
        let mut fb = std::mem::take(&mut self.hal.frames);
        self.fb_compute(&mut fb);
        fb.want_probed();
        self.hal.frames = fb;
        #[cfg(relax)]
        self.hal_audio_waiting_ready();
        #[cfg(target_os = "linux")]
        {
            self.hal.direct_display.flush(&mut self.hal.frames.w);
            if self.hal.direct_display.window.is_some() { crate::linux_input::flush(&mut self.hal.frames.w); }
        }
        let reclaim = self.gpu_admission.take_reclaim();
        if reclaim != 0 { self.hal.frames.w.gpu_reclaim(reclaim); }
        // instance rows still queued go with this batch: their bytes are valid until it is sent
        self.hal.frames.flush_inst_runs();
        if self.hal.frames.w.is_empty() {
            self.fb_after_submit();
            return;
        }
        let has_frames = self.hal.frames.w.buf().has_frames();
        let epoch = self.gpu_admission.submitted(has_frames);
        self.hal.frames.w.gpu_budget(epoch);
        let buf = self.hal.frames.w.buf();
        if log_enabled() && !self.hal.frames.window_frames.is_empty() {
            eprintln!("[hal-client] session={} submitting window FramePackets targets={:?}", self.hal.frames.w.session(), self.hal.frames.window_frames);
        }
        if !self.hal.frames.window_frames.is_empty() {
            makepad_hal::profile::submitted();
        }
        hal_submit(&buf);
        self.hal.glyph_wait.presented.extend(self.hal.frames.window_frames.drain(..));
        self.hal.frames.submitted();
        self.fb_after_submit();
        // the HAL no longer calls the audio entries this batch replaced
        self.hal.retired_ctx.clear();
        if let Some(hosted) = self.hal.hosted.as_mut() {
            hosted.batch_submitted();
        }
    }

    /// After an XR frame's beat is submitted: what its drawing signalled (the XR frame sink's
    /// picture, packed) is serviced at once, so the picture goes on to its encoder and the next
    /// pose is asked for in this turn, not after a desktop frame's turn.
    fn hal_xr_frame_out(&mut self) {
        if SignalToUI::any_pending() {
            self.hal_service_signals();
            self.hal_submit_batch();
        }
    }

    /// Frames this session keeps in flight on the GPU at once before a beat waits for the oldest
    /// to complete (`FrameDone`), on every path that beats (`Cx::hal_frames_room`): the one bound
    /// that keeps a producer from running ahead of the GPU, as deep as the backend's swapchain
    /// queues (`HalInfo::frames_in_flight`). The wait is the pump's (`PumpWait::Gpu`), never a
    /// submit's: the backend records a beat's batches without waiting for room.
    pub(super) fn hal_frames_in_flight(&self) -> usize {
        self.hal.info.map_or(2, |info| info.frames_in_flight())
    }

    /// Retires the beats whose frames the GPU completed and says whether another beat may start:
    /// fewer than `hal_frames_in_flight` of them on the GPU.
    fn hal_retire_completed_frames(&mut self) -> bool {
        if self.hal.device_lost {
            self.hal.in_flight.clear();
            return true;
        }
        let completed = self.frame_completed_serial();
        let depth = self.hal_frames_in_flight();
        let in_flight = &mut self.hal.in_flight;
        while in_flight.front().is_some_and(|&(s, _)| completed >= s) {
            in_flight.pop_front();
        }
        in_flight.len() < depth
    }

    /// `hal_retire_completed_frames`, which past `FRAME_STALL` retires a stalled oldest beat too.
    /// Every path that beats asks first (the loop's display or clock beat, a host's Tick, a hosted
    /// XR frame, an externally driven turn), so a producer is held in its pump, not in a submit.
    /// Asked after a pump: until one ran, a `FrameDone` that came while this thread was busy is
    /// still queued, and its frame looks stalled.
    pub(super) fn hal_frames_room(&mut self) -> bool {
        if self.hal_retire_completed_frames() { return true; }
        let depth = self.hal_frames_in_flight();
        let in_flight = &mut self.hal.in_flight;
        while in_flight.len() >= depth && in_flight.front().is_some_and(|&(_, at)| at.elapsed() >= FRAME_STALL) {
            let (serial, _) = in_flight.pop_front().unwrap();
            crate::warning!("hal: frame serial {serial} did not complete within {:?}; retiring stalled in-flight slot", FRAME_STALL);
        }
        in_flight.len() < depth
    }

    /// With no room for another beat: how long the pump may wait for the oldest frame's
    /// `FrameDone` before `hal_frames_room` retires it (0: it only takes what is queued).
    fn hal_frames_wait_ns(&mut self) -> Option<u64> {
        if self.hal_retire_completed_frames() { return None; }
        let at = self.hal.in_flight.front().map_or_else(std::time::Instant::now, |&(_, at)| at);
        Some((at + FRAME_STALL).saturating_duration_since(std::time::Instant::now()).as_nanos() as u64)
    }

    /// The frame beat (what macOS ran on its paint clock): services, next-frame callbacks, the
    /// draw event, shader compiles, then the passes into commands. A beat that submitted frames
    /// is one in flight until the GPU completes them (`hal_frames_room`).
    pub(super) fn hal_beat(&mut self) -> bool {
        let before = self.frame_submission_serial();
        let alive = self.hal_beat_frames();
        let after = self.frame_submission_serial();
        if after > before {
            self.hal.in_flight.push_back((after, std::time::Instant::now()));
        }
        alive
    }

    fn hal_beat_frames(&mut self) -> bool {
        let _phase = crate::thread::ui_phase(crate::thread::UiPhase::Beat);
        self.first_draw.note_beat();
        self.hal.beat_phases = [[0; 2]; 6];
        // the wait for the GPU that held this beat (`PumpWait::Gpu`): its frames' `gpu-wait`
        self.hal.beat_phases[5] = std::mem::take(&mut self.hal.gpu_waited);
        let wake = makepad_hal::clock_ns();
        self.hal.beat_phases[0][0] = wake;
        self.hal_trace_beat(wake);
        frame_log::beat();
        crate::frame_sources::beat();
        if makepad_hal::profile::on() {
            use makepad_hal::profile::{record, Metric};
            let now = makepad_hal::clock_ns();
            let last = std::mem::replace(&mut self.hal.profile_beat, now);
            if last != 0 { record(Metric::Beat, now - last); }
            record(Metric::CpuInput, std::mem::take(&mut self.hal.profile_input_ns));
            // what this beat had to do (a beat with nothing to draw names its reason)
            let count = makepad_hal::profile::count;
            if self.any_passes_dirty() { count("beat: dirty pass"); }
            if self.need_redrawing() { count("beat: redraw"); }
            if self.has_pending_next_frames() { count("beat: next frame"); }
            if self.demo_time_repaint { count("beat: demo repaint"); }
            if self.pending_script_reapply || self.pending_live_edit_request || self.has_pending_live_edit_reload() { count("beat: live edit"); }
            if !self.screenshot_requests.is_empty() { count("beat: screenshot"); }
            if !self.draw_shaders.compile_set.is_empty() { count("beat: shaders"); }
            if crate::remote::needs_ticks() { count("beat: remote ticks"); }
            if self.hal_software_video_active() { count("beat: video"); }
            if !self.pick.requests.is_empty() { count("beat: pick"); }
            if self.hal.compute.beat { count("beat: compute"); }
            if self.staged_uploads_pending() { count("beat: staged upload"); }
            if self.hal_time_repaint_due() { count("beat: time_fps"); }
        }
        self.hal_service_signals();
        if let Some(hosted) = self.hal.hosted.as_mut() {
            let timers = hosted.timers.get_dispatch();
            for event in timers {
                self.handle_script_timer(&event);
                self.call_event_handler(&Event::Timer(event));
            }
        }
        if !self.hosted_frames_held() {
            self.hal_poll_software_videos();
        }
        self.run_live_edit_if_needed("hal");
        if !self.frames_held() {
            // a frame drawn only to answer a tree request is the request's CPU, not the app's
            let answering = self.a11y_answer_frame.is_some().then(makepad_hal::clock::thread_cpu_ns);
            let drawn = self.hal_draw_frame();
            let answered = std::mem::take(&mut self.a11y_answer_drawn);
            if let Some(start) = answering.filter(|_| answered) {
                crate::remote::charge_answered(makepad_hal::clock::thread_cpu_ns().saturating_sub(start));
            }
            if !drawn {
                return false;
            }
        }
        // Garbage collection also runs on hidden Ticks that serviced signals and timers.
        let gc_start = self.hal.hosted.is_some().then(|| self.hal_now());
        let mut gc_heap_live = None;
        let perf_gc = self.perf_monitor.enabled().then(std::time::Instant::now);
        let mut did_gc = false;
        // (a design re-run's garbage: collected after the draw that shows the edit)
        let rerun = std::mem::take(&mut self.gc_after_draw);
        if rerun {
            self.report_live_shader_switches();
        }
        let t_gc = rerun.then(Cx::time_now);
        self.with_vm(|vm| {
            if rerun || vm.heap().needs_gc() {
                let _phase = crate::thread::ui_phase(crate::thread::UiPhase::ScriptGc);
                vm.gc();
                did_gc = true;
                if gc_start.is_some() { gc_heap_live = Some(vm.heap().gc_live_len() as u64); }
            }
        });
        if let Some(t0) = t_gc {
            crate::trace!("design", "re-run gc after the draw {:.1} ms", (Cx::time_now() - t0) * 1e3);
        }
        if let (true, Some(t0)) = (did_gc, perf_gc) {
            self.perf_monitor.add(crate::perf_monitor::PERF_CHANNEL_GC, t0.elapsed().as_micros() as u64);
        }
        if let (Some(start), Some(heap_live)) = (gc_start, gc_heap_live) {
            Self::send_studio_message(crate::studio::AppToStudio::GCSample(
                crate::studio::GCSample { start, end: self.hal_now(), heap_live },
            ));
        }
        true
    }

    /// `MAKEPAD_TRACE=frames`: this turn of the loop is over. `on_its_way`: a frame is on the GPU.
    /// It leaves a frame while one is on its way or the loop has a frame's work; NextFrame
    /// requests alone are told apart (`frame_trace::Left`).
    fn hal_trace_turn(&mut self, on_its_way: bool) {
        if crate::frame_trace::on() {
            use crate::frame_trace::Left;
            let on_its_way = on_its_way || self.hal.hosted.as_ref().is_some_and(|hosted| hosted.frame_on_its_way());
            let left = if on_its_way || self.hal_frame_work() {
                Left::Frame
            } else if self.hal_has_work() {
                Left::NextFrame
            } else {
                Left::Nothing
            };
            self.hal.frame_trace.turn_over(left, makepad_hal::clock_ns() as f64 * 1e-9);
        }
    }

    /// `MAKEPAD_TRACE=frames`: what woke this beat (at `wake`, HAL ns), and the histograms every
    /// two seconds.
    fn hal_trace_beat(&mut self, wake: u64) {
        use crate::frame_trace::TickSource;
        let (source, flip) = match self.hal.ready_flip.take() {
            Some(flip) => (TickSource::Display, (flip != 0).then(|| flip as f64 * 1e-9)),
            None if self.hal.hosted.is_some() || self.hal.externally_driven => (TickSource::Host, None),
            None => (TickSource::Cadence, None),
        };
        let trace = &mut self.hal.frame_trace;
        trace.tick(source, wake as f64 * 1e-9, flip);
        trace.maybe_print(wake as f64 * 1e-9);
    }

    /// Whether the app's draw walk may run on this beat. Under the virtual clock it runs for a
    /// remote request (a `/step` frame or a grab: `remote_present_owed`; a resize or an input
    /// that waits for its frame: `remote::frame_awaited`) and until each window shows its first
    /// frame. A redraw asked for between two steps (an injected pointer move that waits for
    /// nothing) waits for the next step: drawn on a beat of the HAL's own in between, it drew the
    /// previous frame's time, and whether the next frame showed that or its own drawing went by
    /// the machine's load.
    fn app_draws_now(&self) -> bool {
        !crate::remote::app_clock::enabled()
            || self.remote_present_owed
            || crate::remote::frame_awaited()
            || self.windows.id_iter().any(|id| !self.hal.glyph_wait.presented.contains(&hal_window_id(id)))
    }

    /// Visible frame work: hidden hosted children keep callbacks and dirty passes pending.
    fn hal_draw_frame(&mut self) -> bool {
        // `time_fps` frames go by the tick that started the beat, not when it runs, which keeps their dues on
        // the display's ticks and a late beat from painting one a tick early (the virtual clock has no ticks).
        let tick = self.hal.frame_tick.take().filter(|_| !crate::remote::app_clock::enabled());
        // the GPU device is lost: nothing is drawn until the HAL's DeviceReset (dirty passes
        // stay dirty and paint then)
        if self.hal.device_lost {
            return true;
        }
        // A hosted app none of whose windows has a free shared image runs no frame beat at all:
        // like a native swapchain acquire, it waits (next-frame callbacks and dirty passes stay
        // pending, the Tick's demand asks the host again). This skips the app's NextFrame and
        // draw walk, which a game ran on every 240 Hz host Tick for frames nobody could see.
        // While any window can show a frame the beat runs: `fb_pass` holds the passes of a
        // window still waiting for an image, and the other windows draw on.
        if self.hal.hosted.as_ref().is_some_and(|h| h.all_blocked()) {
            makepad_hal::profile::count("beat: hosted images busy");
            return true;
        }
        let time_now = self.hal_now();
        let draw_start = makepad_hal::profile::on().then(makepad_hal::clock_ns);
        let next_start = makepad_hal::clock_ns();
        self.hal.beat_phases[0][1] = next_start;
        if self.has_pending_next_frames() {
            self.hal.frame_trace.next_frame(time_now);
            self.call_next_frame_event(time_now);
            // the frame saw this beat's game input taps (held for it); later frames see them released
            #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
            self.hal.game.frame_end();
            self.hal.beat_phases[1] = [next_start, makepad_hal::clock_ns()];
        }
        let walk_start = makepad_hal::clock_ns();
        let draws = self.app_draws_now();
        self.remote_present_owed = false;
        let mut deadline = None;
        let mut pipeline_hold = None;
        loop {
            // A control-channel visibility message may arrive during the glyph wait.
            if self.hosted_frames_held() {
                return true;
            }
            self.hal.glyph_wait.pending.clear();
            self.hal.glyph_wait.drawn_blank = 0;
            let drew = self.need_redrawing() && draws;
            if drew {
                // (a frame drawn again below still paints what an earlier drawing of it recorded
                // and this one did not: `call_draw_event` keeps it)
                self.call_draw_event(time_now);
            }
            self.hal_compile_queued_shaders();
            // Embedders must remain responsive while resources arrive. Keep the last
            // complete frame until every glyph of this draw and every pipeline it draws is
            // ready (pipelines nothing draws compile on behind it); submit just
            // requests/resources, then rebuild on a later turn. In particular, never display
            // a partial first frame or a timeout fallback.
            let first_frame = self.windows.id_iter().any(|id| self.hal.window_ready(id)
                && !self.hal.glyph_wait.presented.contains(&hal_window_id(id)));
            if self.hal.externally_driven || first_frame {
                let pending_glyphs = self.hal.glyph_wait.pending.len();
                // Later glyph waits already hold the gate; only the first frame needs both counts.
                let pending_pipelines = if first_frame || pending_glyphs == 0 {
                    let mut fb = std::mem::take(&mut self.hal.frames);
                    let pending = self.fb_frame_pipelines_pending(&mut fb);
                    self.hal.frames = fb;
                    pending
                } else { 0 };
                if pending_glyphs != 0 || pending_pipelines != 0 {
                    // On a launch whose pipeline cache started cold, the Activity's cover explains this wait.
                    // No frame has sent it the app's background color yet, so we send that first, for the screen to match.
                    #[cfg(target_os = "android")]
                    if !self.hal.shader_compile_screen_requested && first_frame && pending_pipelines != 0
                        && self.hal_info_flags() & makepad_hal::info_flags::PIPELINE_CACHE_COLD != 0 {
                        self.hal.shader_compile_screen_requested = true;
                        let main_passes: Vec<_> = self.windows.id_iter().filter(|id| self.hal.window_ready(*id))
                            .filter_map(|id| self.windows[id].main_pass_id).collect();
                        let mut fb = std::mem::take(&mut self.hal.frames);
                        for pass_id in main_passes {
                            self.fb_send_app_background(&mut fb, pass_id);
                        }
                        fb.w.mobile_ui(makepad_hal::mobile_ui::SHADER_COMPILE_SCREEN, 0);
                        self.hal.frames = fb;
                    }
                    if first_frame {
                        crate::cx::first_frame_hold::deferred(pending_glyphs, pending_pipelines);
                        self.first_draw.note_deferred();
                        if log_enabled() {
                            eprintln!("[hal-client] first window FramePacket deferred: pending_glyphs={} pending_pipelines={}; waiting for resources before submission",
                                pending_glyphs, pending_pipelines);
                        }
                    }
                    // A new drawing uses the glyphs that answer, so it is made once they all have
                    // (one budget per beat), not on every beat until then.
                    if first_frame && !self.hal.externally_driven && pending_glyphs != 0 {
                        let end = *deadline.get_or_insert_with(|| std::time::Instant::now() + GLYPH_WAIT);
                        let _phase = crate::thread::ui_phase(crate::thread::UiPhase::GlyphWait);
                        if !self.hal_wait_for_glyphs(end, |cx, ns| cx.hal_pump_events(ns, PumpWait::Nested)) {
                            return false;
                        }
                        if self.hal.glyph_wait.pending.is_empty() {
                            self.frame_drawn_again();
                            self.redraw_all();
                            continue;
                        }
                        // (timed out: drawn again on the next beat, as below)
                    }
                    // Only pipelines are missing: the drawing is whole, so it waits here for them
                    // (one budget per beat) and is not drawn again on every beat until they
                    // answer. An embedder pumps its session's events itself: it keeps the beat's
                    // return.
                    if first_frame && !self.hal.externally_driven && pending_glyphs == 0 {
                        let end = *pipeline_hold.get_or_insert_with(|| std::time::Instant::now() + FIRST_FRAME_PIPELINE_WAIT);
                        let hold = {
                            let _phase = crate::thread::ui_phase(crate::thread::UiPhase::PipelineUpload);
                            self.first_frame_pipeline_wait(end, Cx::hal_first_frame_pipeline_turn)
                        };
                        if hold.quit() {
                            return false;
                        }
                        if let Some(redraw) = hold.ready() {
                            // (a redraw the app asked for in the wait is drawn as the hold's
                            // redraws always were: whole, keeping what it does not record again)
                            if redraw || self.need_redrawing() {
                                self.frame_drawn_again();
                                self.redraw_all();
                            }
                            continue;
                        }
                        // (timed out: drawn again on the next beat, as below)
                        if log_enabled() {
                            eprintln!("[hal-client] first window FramePacket: pipelines still compiling after {} ms in place; drawn again on the next beat",
                                FIRST_FRAME_PIPELINE_WAIT.as_millis());
                        }
                    }
                    self.frame_drawn_again();
                    self.redraw_all();
                    return true;
                }
                if first_frame {
                    crate::cx::first_frame_hold::passed();
                }
            }
            if self.hal.glyph_wait.pending.is_empty() {
                if drew && self.hal.glyph_wait.drawn_blank == 0 {
                    self.hal.glyph_wait.timed_out = false;
                }
                break;
            }
            let end = *deadline.get_or_insert_with(|| std::time::Instant::now() + GLYPH_WAIT);
            if std::time::Instant::now() >= end {
                if !std::mem::replace(&mut self.hal.glyph_wait.timed_out, true) {
                    crate::warning!("hal: presenting after 250 ms with {} glyph requests still pending", self.hal.glyph_wait.pending.len());
                }
                break;
            }
            // No FramePacket exists yet: submitting here sends font requests and resources,
            // never the incomplete text. The next draw consumes the font events we pump.
            {
                let _phase = crate::thread::ui_phase(crate::thread::UiPhase::GlyphWait);
                if !self.hal_wait_for_glyphs(end, |cx, ns| cx.hal_pump_events(ns, PumpWait::Nested)) {
                    return false;
                }
            }
            // Rebuild even on timeout, so every glyph that arrived within the budget is used.
            self.frame_drawn_again();
            self.redraw_all();
        }
        self.hal.beat_phases[2] = [walk_start, makepad_hal::clock_ns()];
        let build_start = draw_start.map(|start| {
            let now = makepad_hal::clock_ns();
            makepad_hal::profile::record(makepad_hal::profile::Metric::CpuDraw, now - start);
            now
        });
        let build_phase = crate::thread::ui_phase(crate::thread::UiPhase::FrameBuild);
        let build_from = self.pass_load.mark();
        let mut fb = std::mem::take(&mut self.hal.frames);
        let mut passes = Vec::new();
        self.compute_pass_repaint_order(&mut passes, tick.unwrap_or(time_now), self.hal.frame_interval);
        if !passes.is_empty() {
            self.repaint_id += 1;
            GLOBAL_UI_PROGRESS.note_repaint(self.repaint_id);
            fb.stats.repaints += 1;
            if self.hal.glyph_wait.drawn_blank > 0 {
                self.hal.glyph_wait.blank_frames += 1;
            }
        }
        let input_ns = std::mem::take(&mut self.hal.input_ns);
        // Also drain freed pool entries on a tick that produces no passes.
        let pass_time = self.pass_time(time_now);
        // PerfMonitor: a beat that paints a pass is a presented frame; the
        // build (pass encode) is its "draw" channel.
        let perf_encode = self.perf_monitor.enabled().then(std::time::Instant::now);
        if !passes.is_empty() {
            self.perf_monitor.frame_boundary(time_now);
        }
        let built = self.fb_build(&mut fb, &passes, pass_time, input_ns);
        if input_ns != 0 {
            self.hal.frame_trace.built(&built, input_ns as f64 * 1e-9);
        }
        self.fb_picks(&mut fb);
        if let Some(t0) = perf_encode {
            self.perf_monitor.add(
                crate::perf_monitor::PERF_CHANNEL_DRAW,
                t0.elapsed().as_micros() as u64,
            );
        }
        self.hal.frames = fb;
        self.release_painted_recordings();
        self.pass_load.spent(UiTime::Build, build_from);
        drop(build_phase);
        if let Some(start) = build_start {
            makepad_hal::profile::since(makepad_hal::profile::Metric::CpuBuild, start);
            if passes.is_empty() { makepad_hal::profile::count("beat: no pass painted"); }
        }
        true
    }

    pub(crate) fn handle_networking_events(&mut self) {
        self.dispatch_network_runtime_events();
    }
}

/// The OS this client runs on, as widgets read it (`Cx::os_type`): the caption bar, window buttons
/// and keyboard conventions follow it.
fn host_os_type() -> OsType {
    #[cfg(target_os = "macos")]
    return OsType::Macos;
    #[cfg(target_os = "windows")]
    return OsType::Windows;
    #[cfg(any(target_os = "ios", target_os = "tvos"))]
    return OsType::Ios(ios_params());
    #[cfg(not(any(target_vendor = "apple", target_os = "windows")))]
    return OsType::Unknown;
}

#[cfg(target_os = "android")]
impl Cx {
    /// Android's `OsType` carries the Activity's paths, density and versions, which can come after
    /// the app starts and come again with each configuration change (followed by a `Display`).
    pub(crate) fn hal_update_android_os_type(&mut self) {
        let params = makepad_hal::hal_android_params();
        if params.data_path.is_empty() {
            return;
        }
        self.os_type = OsType::Android(crate::cx::AndroidParams {
            cache_path: params.cache_path,
            data_path: params.data_path,
            density: params.density as f64,
            is_emulator: params.emulator,
            has_xr_mode: self.xr_display(),
            android_version: params.android_version,
            build_number: params.build_number,
            night_mode: params.night_mode,
        });
    }
}

/// The app's data directory (Application Support), the device model and the system version.
#[cfg(any(target_os = "ios", target_os = "tvos"))]
fn ios_params() -> crate::cx::IosParams {
    use makepad_apple_sys::*;
    /// NSApplicationSupportDirectory, NSUserDomainMask
    const APPLICATION_SUPPORT: u64 = 14;
    const USER_DOMAIN: u64 = 1;
    let text = |s: ObjcId| if s == nil { String::new() } else { nsstring_to_string(s) };
    unsafe {
        let pool: ObjcId = msg_send![class!(NSAutoreleasePool), new];
        let manager: ObjcId = msg_send![class!(NSFileManager), defaultManager];
        let urls: ObjcId = msg_send![manager, URLsForDirectory: APPLICATION_SUPPORT inDomains: USER_DOMAIN];
        let url: ObjcId = if urls == nil { nil } else { msg_send![urls, firstObject] };
        let data_path = if url == nil { String::new() } else { text(msg_send![url, path]) };
        let device: ObjcId = msg_send![class!(UIDevice), currentDevice];
        let params = crate::cx::IosParams { data_path, device_model: text(msg_send![device, model]), system_version: text(msg_send![device, systemVersion]) };
        let () = msg_send![pool, release];
        params
    }
}

/// The default panic hook writes to stderr, which goes nowhere on an iOS device: panics also go
/// through `error!` (NSLog) while the panicking frame is still on the stack.
#[cfg(any(target_os = "ios", target_os = "tvos"))]
fn install_panic_log() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_else(|| "non-string panic payload".to_string());
        let location = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_else(|| "<unknown>".to_string());
        let thread = std::thread::current();
        crate::error!("panic: thread={} location={location} payload={payload}\n{}", thread.name().unwrap_or("<unnamed>"), std::backtrace::Backtrace::force_capture());
        previous(info);
    }));
}

/// `MAKEPAD_DEV_LAUNCH_DIR`: a development runner launched this app; it moves into
/// `MAKEPAD_DEV_WORKING_DIR` and reports its pid there (the runner waits on that pid).
fn dev_launch_begin() -> Option<std::path::PathBuf> {
    let dir = std::path::PathBuf::from(std::env::var_os("MAKEPAD_DEV_LAUNCH_DIR")?);
    let report = || -> std::io::Result<()> {
        let working_dir = std::env::var_os("MAKEPAD_DEV_WORKING_DIR").ok_or_else(|| {
            std::io::Error::other("the development runner supplied no working directory")
        })?;
        std::env::set_current_dir(working_dir)?;
        std::fs::write(dir.join("pid"), format!("{}\n", std::process::id()))
    };
    if let Err(error) = report() {
        // the runner is waiting on that pid: fail here rather than leave it watching a
        // process it cannot see
        eprintln!("makepad: could not complete the development launch: {error}");
        let _ = std::fs::write(dir.join("status"), "1\n");
        makepad_core_util::process_end::end(1);
    }
    Some(dir)
}

/// `MAKEPAD_FRAME_LOG=1`: the beat gaps over 24 ms, one line each (frame
/// pacing measurements; costs one clock read per beat when off).
mod frame_log {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static ON: OnceLock<bool> = OnceLock::new();
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    pub fn beat() {
        if !*ON.get_or_init(|| std::env::var_os("MAKEPAD_FRAME_LOG").is_some()) { return; }
        let now = Instant::now();
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = *last {
            let gap = now - prev;
            if gap > Duration::from_millis(24) { eprintln!("[frames] beat gap {:.1} ms", gap.as_secs_f64() * 1e3); }
        }
        *last = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::{ArenaResize, EventArena, EVENT_ARENA_BASE, EVENT_ARENA_IDLE_NS};
    use makepad_hal::{input, EventQueue, EventStore, HalEvent, Id};

    #[test]
    fn glyph_wait_defers_wake_signal_until_after_frame_present() {
        use super::{Cx, Event};
        use std::{cell::Cell, rc::Rc, time::Instant};

        let signals = Rc::new(Cell::new(0));
        let observed = signals.clone();
        let mut cx = Cx::new(Box::new(move |_, event| {
            if matches!(event, Event::Signal) {
                observed.set(observed.get() + 1);
            }
        }));
        // A per-context pending source change makes signal delivery observable without
        // changing the process-wide SignalToUI flags shared with other tests.
        cx.hal.sources_seen = makepad_hal::sources::sources_generation().wrapping_sub(1);
        let glyph = (1, 23, 0, 0);
        cx.hal.glyph_wait.note(&[glyph]);
        let mut pumps = 0;
        assert!(cx.hal_wait_for_glyphs(Instant::now() + super::GLYPH_WAIT, |cx, _| {
            pumps += 1;
            match pumps {
                1 => assert!(cx.hal_intake(0, HalEvent::Wake {})),
                2 => {
                    assert!(cx.hal.wake && cx.hal.glyph_wait.pending.contains(&glyph));
                    assert_eq!(signals.get(), 0, "signal work ran before the glyph answer");
                    cx.hal.glyph_wait.pending.remove(&glyph);
                }
                _ => panic!("glyph wait continued after its answer"),
            }
            true
        }));
        assert_eq!(pumps, 2);
        assert_eq!(signals.get(), 0, "frame can proceed to presentation before signal work");
        assert_eq!(cx.hal_immediate_timeout(false), Some(0), "the deferred wake skips the outer wait");
        cx.hal_service_pending_wake(false);
        assert_eq!(signals.get(), 1);
        assert_eq!(cx.hal_immediate_timeout(false), None, "servicing the wake allows sleeping again");
    }

    #[test]
    fn a_busy_ui_thread_takes_queued_completions_before_it_calls_a_frame_stalled() {
        use super::{Cx, FRAME_STALL};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let depth = cx.hal_frames_in_flight() as u64;
        let drawn = std::time::Instant::now();
        let long_ago = drawn.checked_sub(FRAME_STALL * 2).unwrap();
        let first = cx.frame_completed_serial() + 1;
        cx.hal.in_flight.extend((first..first + depth).map(|serial| (serial, long_ago)));
        assert_eq!(cx.hal_frames_wait_ns(), Some(0), "the pump looks at its queue without a wait");
        assert_eq!(cx.hal.in_flight.len() as u64, depth, "nothing is stalled before that look");
        // The pump brought no completion.
        assert!(cx.hal_frames_room());
        assert_eq!(cx.hal.in_flight.front().map(|f| f.0), Some(first + 1), "only the oldest makes room");
        // The pump brought them all.
        cx.hal.in_flight.push_front((first, long_ago));
        cx.textures.1.serials.completed.store(first + depth - 1, std::sync::atomic::Ordering::Release);
        assert!(cx.hal_frames_room());
        assert!(cx.hal.in_flight.is_empty());
        cx.hal.in_flight.extend((first + depth..first + 2 * depth).map(|serial| (serial, drawn)));
        assert!(cx.hal_frames_wait_ns().is_some_and(|ns| ns <= FRAME_STALL.as_nanos() as u64));
        assert!(!cx.hal_frames_room(), "a fresh frame holds its slot");
    }

    /// A paste over the base room: announced (`PayloadSize`), the store grows at once and the
    /// paste arrives whole; the room above the base goes back once, after `EVENT_ARENA_IDLE_NS`
    /// with no pump using it, on an injected clock.
    #[test]
    fn an_oversized_paste_grows_the_event_arena_and_its_room_goes_back_once() {
        let paste = vec![7u8; 3 << 20];
        let mut q = EventQueue::new();
        q.text(Id::new(1, 1), input::text::PASTE, &paste, 0);
        let mut arena = EventArena::default();
        let mut store = EventStore::new(1, 8, arena.room());
        let mut gave_back = Vec::new();
        // one pump at `t` s: resize as the event loop does, drain, hand the payloads to the arena
        let mut pump = |t: u64, q: &mut EventQueue, store: &mut EventStore| -> (usize, Vec<String>) {
            let now = || t * 1_000_000_000;
            let mut buf = store.buf();
            if let Some(resize) = arena.resize(buf.arena_cap as usize, now) {
                let room = match resize {
                    ArenaResize::Grow(room) => room,
                    ArenaResize::GiveBack { room, freed } => {
                        gave_back.push((t, freed));
                        room
                    }
                };
                *store = EventStore::new(buf.session, buf.cap as usize, room);
                buf = store.buf();
            }
            let n = q.drain_into(&mut buf);
            let seen = store.reader(n, buf.arena_len).map(|(_, e)| match e {
                HalEvent::PayloadSize { bytes } => {
                    arena.ask(bytes as usize);
                    format!("size {bytes}")
                }
                HalEvent::Text { text, .. } => format!("text {} bytes{}", text.len(), if text.iter().all(|&b| b == 7) { "" } else { " WRONG" }),
                e => format!("{e:?}"),
            }).collect();
            arena.used(buf.arena_len as usize, now);
            (buf.arena_cap as usize, seen)
        };
        assert_eq!(pump(1, &mut q, &mut store), (EVENT_ARENA_BASE, vec![format!("size {}", 3 << 20)]), "announced at the base room");
        assert_eq!(pump(1, &mut q, &mut store), (3 << 20, vec![format!("text {} bytes", 3 << 20)]), "grown at once: the paste whole");
        let idle_s = EVENT_ARENA_IDLE_NS / 1_000_000_000;
        assert_eq!(pump(1 + idle_s - 1, &mut q, &mut store), (3 << 20, vec![]), "kept while it was used less than the idle time ago");
        assert_eq!(pump(1 + idle_s, &mut q, &mut store), (EVENT_ARENA_BASE, vec![]), "given back after the idle time");
        assert_eq!(pump(1 + 10 * idle_s, &mut q, &mut store), (EVENT_ARENA_BASE, vec![]), "stays at the base");
        drop(pump);
        assert_eq!(gave_back, [(1 + idle_s, (3 << 20) - EVENT_ARENA_BASE)], "the room above the base goes back (and is logged) once");
    }

    /// A touch batch gives way only to a next batch of the same window that moves the same
    /// contacts again: starts, stops, other counts, ids, orders and windows, and moves the next
    /// batch would report as `STABLE`, all reach the app.
    #[test]
    fn touch_moves_coalesce_only_into_a_batch_moving_the_same_contacts() {
        use super::touch_superseded;
        use makepad_hal::{buffers::{read_items, Wire}, input::touch::{MOVE, STABLE, START, STOP}, TouchPoint};
        let (a, b) = (Id::new(1, 1), Id::new(2, 1));
        let batches: [(Id, &[(u32, u32)]); 13] = [
            (a, &[(0, START)]),
            (a, &[(0, MOVE)]),
            (a, &[(0, MOVE)]),
            (a, &[(0, MOVE)]),
            (a, &[(0, MOVE), (1, START)]),
            (a, &[(0, MOVE), (1, STABLE)]),
            (a, &[(0, MOVE), (1, MOVE)]),
            (a, &[(0, MOVE), (1, STABLE)]),
            (a, &[(1, MOVE), (0, MOVE)]),
            (b, &[(1, MOVE), (0, MOVE)]),
            (a, &[(1, MOVE), (0, MOVE)]),
            (a, &[(1, STOP), (0, MOVE)]),
            (a, &[(0, MOVE)]),
        ];
        let mut q = EventQueue::new();
        for (label, (window, points)) in batches.iter().enumerate() {
            let mut bytes = Vec::new();
            for &(id, phase) in points.iter() {
                TouchPoint { id, phase, x: 0.0, y: label as f32, force: 1.0 }.write(&mut bytes);
            }
            q.touch(*window, points.len() as u32, &bytes);
        }
        let mut store = EventStore::new(1, 64, 1 << 16);
        let mut buf = store.buf();
        let n = q.drain_into(&mut buf);
        let mut events = store.reader(n, buf.arena_len).peekable();
        let mut kept = Vec::new();
        while let Some((_, event)) = events.next() {
            if events.peek().is_some_and(|(_, next)| touch_superseded(&event, next)) {
                continue;
            }
            let HalEvent::Touch { count, touches, .. } = event else { panic!("{event:?}") };
            kept.push(read_items::<TouchPoint>(touches, count).next().unwrap().y as usize);
        }
        assert_eq!(kept, [0, 3, 4, 6, 7, 8, 9, 10, 11, 12]);
    }
}
