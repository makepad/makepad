//! ScreenCap — CTRL+F10 records the window to an mp4, picture and sound.
//!
//! In a window the keys work while its developer tools are on
//! ([`crate::window::WindowDevTools`]): in an app under development, not in a
//! shipped one that has not asked for them. `hotkey_enabled: false` turns the
//! recording key off alone; an app that wants its own recording key calls
//! [`ScreenCap::toggle`], which always works.
//!
//! One widget, hardcoded into [`crate::window::Window`] the way the tweaker
//! and the nav control are, so every Makepad app can record itself without
//! wiring anything up. Ctrl+F10 starts at up to 60fps; Ctrl+Shift+F10 starts
//! at 120fps. Either shortcut stops the current recording. While it records,
//! a red dot sits in the top-right corner of the window (and therefore in
//! the file — the indicator is drawn into the same pass the recorder reads
//! back).
//!
//! The key sits beside the AI's plain F10 and the tweaker's Shift+F10 on
//! purpose: one assistant key, one designer key, one recorder key.
//!
//! The F10 family: F10 is the AI, Shift+F10 the tweaker, Ctrl+F10 records,
//! Alt+F10 (Option+F10 on the Mac) reports an issue. Alt+F10 captures a
//! full-size PNG still at once and records the window until the second press
//! (both into `repo_screencap_dir()`, `issue` in their names), and hands them
//! to whatever program serves `report` v1 in the remote registry: one read of
//! the registry per press, the most recently started entry, a client
//! connection that works with this app's own remote endpoint off. The first
//! line `{"report":{"app","title","w","h","dpi","still"}}` is answered
//! `{"taken":true}`; the second press sends `{"report_done":{"video",
//! "seconds"}}` once the file is finalized. The registry read, the connect and
//! every send run on one worker; a missing or slow taker never stalls the app.
//! With no taker the files stay in the screencap folder and the window says
//! so. There is never a Ctrl+Alt combination: Ctrl+Alt+F1..F12 switches
//! virtual terminals on the Linux direct backend. One outside clash: GNOME
//! maximizes a window on Alt+F10, which matters only on a GNOME desktop, not
//! under the Makepad WM or on the Mac.
//!
//! Both halves come off platform seams added for this:
//!
//! - picture: `makepad_platform::screen_capture` — a standing sink on the
//!   window's presented frames. On Apple it is a surface sink: the window
//!   pass blits its drawable into a pooled IOSurface-backed pixel buffer on
//!   the GPU and the encoder takes that buffer as is (no readback, no CPU
//!   colour conversion, a frame skipped rather than waited for when the
//!   encoder is behind). Elsewhere it is the byte readback the `--remote`
//!   `/g` grab uses, continuous and without the PNG encode.
//! - sound: `makepad_platform::audio_output_tap` — a fork of the buffers the
//!   app hands its output device, taken right after the app fills them. This
//!   is the app's OWN audio, not a system loopback: no screen-recording
//!   permission, no other app's sound in the file.
//!
//! The mp4 is written by `makepad_platform::video_file::VideoFileEncoder`
//! (VideoToolbox / Media Foundation / GStreamer), H.264 + AAC, on a worker
//! thread — neither the GPU completion thread nor the realtime audio thread
//! ever touches the encoder. Files land in `local/screencap/`, one per
//! recording, named for when it was taken.
//!
//! Video is constant-rate — 60fps by default, with `max_fps` or
//! `MAKEPAD_SCREENCAP_FPS` able to lower that rate. Ctrl+Shift+F10 explicitly
//! opts into 120fps (Studio feedback sessions reserve that shortcut for
//! selecting feedback). The frame index is taken from the wall clock, and
//! the audio position derived from that index —
//! so an encoder that falls behind leaves a gap in both tracks rather than
//! letting sound drift away from picture. A window that has not presented a
//! recorded frame for most of a frame interval is repainted (a re-present of
//! the existing draw lists, no widget redraw), so the file catches up with a
//! still window; an app that animates on its own is never repainted for it.
//!
//! Key events are not scoped to a window in Makepad, so in a multi-window app
//! Ctrl+F10 starts one recording per window, each into its own file. That is
//! the honest reading of "record the window" when there is more than one.

use crate::makepad_draw::audio::AudioBuffer;
use crate::{makepad_derive_widget::*, makepad_draw::*, widget::*};

use makepad_platform::audio_output_tap::{add_audio_output_tap, remove_audio_output_tap};
use makepad_platform::screen_capture::{
    add_screen_capture, remove_screen_capture, FrameCapture, ScreenCaptureOptions,
};
#[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
use makepad_platform::screen_capture::{
    add_screen_capture_surface, surfaces_supported, ScreenCaptureSurface,
};
use makepad_platform::script::timer::script_local_utc_offset_secs;
use makepad_platform::video_file::{
    PcmAudioTrackOptions, VideoFileCodec, VideoFileEncoder, VideoFileEncoderOptions,
};
use makepad_platform::thread::{CancellationToken, TaskHandle, ThreadOptions};

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.draw.KeyCode

    set_type_default() do #(DrawRecDot::script_shader(vm)){
        ..mod.draw.DrawColor
        color: #xff3b30
        // 1.0 while recording, 0.0 while the encoder finalizes the file.
        // Deliberately NOT animated: the dot is redrawn only when that state
        // changes, so a recording costs the app no extra widget redraws.
        armed: 1.0

        pixel: fn() {
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            let c = self.rect_size * 0.5
            let r = min(self.rect_size.x, self.rect_size.y) * 0.5 - 1.5
            sdf.circle(c.x, c.y, r)
            // Recording: a filled dot. Finalizing: the same circle as a ring.
            sdf.fill_keep(mix(vec4(0.0, 0.0, 0.0, 0.0), self.color, self.armed))
            // A dark rim keeps the dot readable over light UI.
            sdf.stroke(mix(self.color, vec4(0.0, 0.0, 0.0, 0.45), self.armed), 1.5)
            return sdf.result
        }
    }

    mod.widgets.ScreenCapBase = #(ScreenCap::register_widget(vm))

    mod.widgets.ScreenCap = set_type_default() do mod.widgets.ScreenCapBase{
        width: Fill
        height: Fill
        hotkey: KeyCode.F10
        hotkey_shift: false
        hotkey_ctrl: true
        hotkey_enabled: true
        dot_size: 24.0
        dot_margin: 7.0
        max_fps: 60.0
        scale: 1.0
        draw_text +: {
            color: #xffffff
            text_style: theme.font_bold{font_size: 11}
        }
        draw_pill +: {
            color: #x000000cc
        }
    }
}

/// Frames per second written to the file, and the ceiling on how often the
/// window is read back. Normal recording is capped at 60; holding Shift
/// with the default Ctrl+F10 shortcut opts into 120 for that session only.
const DEFAULT_FPS: u32 = 60;
const HIGH_FPS: u32 = 120;
const MANAGED_MAX_FPS: u32 = 15;
const MANAGED_MAX_INSPECTION_PIXELS: u64 = 16_777_216;
static MANAGED_RECORDINGS: AtomicUsize = AtomicUsize::new(0);
static CAPTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
/// Used only when the app never opened an output device, so the tap never
/// reported a rate — the track is then silence at a plausible rate.
const FALLBACK_AUDIO_RATE: u32 = 48_000;
/// How long to let the audio device announce its sample rate before the
/// encoder is created with the fallback.
const AUDIO_RATE_GRACE: Duration = Duration::from_millis(300);
/// Tap backlog ceiling. Reaching it means the encoder thread is wedged; drop
/// the oldest rather than grow without bound behind a realtime callback.
const AUDIO_BACKLOG_SECONDS: usize = 4;

/// The video's size against the window, from `MAKEPAD_SCREENCAP_SCALE` or
/// the widget's `scale`, kept within (0.1, 1].
fn capture_scale(scale: f64) -> f64 {
    static ENV: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    let env = *ENV.get_or_init(|| {
        std::env::var("MAKEPAD_SCREENCAP_SCALE")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
    });
    let scale = env.unwrap_or(scale);
    if scale.is_finite() && scale > 0.0 { scale.clamp(0.1, 1.0) } else { 1.0 }
}

/// Even video dimensions for a `width` x `height` window at `scale`.
fn track_size(width: u32, height: u32, scale: f64) -> (u32, u32) {
    let fit = |v: u32| ((((v as f64) * scale).round() as u32) & !1).max(2);
    (fit(width), fit(height))
}

/// The requested normal recording rate. The entry points cap this at 60
/// (15 for managed evidence); the high-rate shortcut selects 120 directly.
fn capture_fps(max_fps: f64) -> u32 {
    static ENV: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    let env = *ENV.get_or_init(|| {
        std::env::var("MAKEPAD_SCREENCAP_FPS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
    });
    let fps = env.unwrap_or(max_fps);
    if fps >= 1.0 {
        (fps.round() as u32).clamp(1, 240)
    } else {
        DEFAULT_FPS
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawRecDot {
    #[deref]
    draw_super: DrawColor,
    #[live]
    pub armed: f32,
}

#[derive(Script, ScriptHook, Widget)]
pub struct ScreenCap {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[redraw]
    #[live]
    draw_dot: DrawRecDot,
    /// The key that starts and stops recording. Seen before key focus, so it
    /// works while a text input has the caret.
    #[live(KeyCode::F10)]
    hotkey: KeyCode,
    /// Whether the normal hotkey needs Shift held. With the default Ctrl
    /// binding, adding Shift selects the high frame rate instead.
    #[live(false)]
    hotkey_shift: bool,
    /// Whether the hotkey needs Ctrl held. Ctrl+F10 by default, so the
    /// recorder sits beside the AI's bare F10 without stealing it.
    #[live(true)]
    hotkey_ctrl: bool,
    /// Whether the hotkey records. An app that uses the key itself sets `screen_cap +:
    /// {hotkey_enabled: false}` on its `Window`; [`ScreenCap::toggle`] still records.
    #[live(true)]
    hotkey_enabled: bool,
    #[live(24.0)]
    dot_size: f64,
    #[live(7.0)]
    dot_margin: f64,
    #[live(60.0)]
    max_fps: f64,
    /// Size of the video against the window's device pixels: 0.5 records a
    /// Retina window at half its resolution (smaller files for progress
    /// videos). `MAKEPAD_SCREENCAP_SCALE` overrides it. The scaling happens
    /// in the encoder (Apple, Windows), not on the app's thread.
    #[live(1.0)]
    scale: f64,
    /// The line shown on the window while an issue is reported, and its backdrop.
    #[live]
    draw_text: DrawText,
    #[live]
    draw_pill: DrawColor,
    /// Only a Studio-managed recording (an absolute directory handed over by
    /// the flow) sets this. Every other recording, in every app of a repo,
    /// lands in that repo's `local/screencap/` (see `repo_screencap_dir`).
    #[live]
    output_dir: String,
    #[rust]
    next_frame: NextFrame,
    /// Set by [`crate::window::Window`] so the sink follows one window in a
    /// multi-window app. `None` records whichever window presents.
    #[rust]
    window_id: Option<usize>,
    #[rust]
    session: Option<Session>,
    /// Set on every frame tick while busy; `Window` drains it and repaints
    /// its pass, which is what makes an otherwise still app keep presenting
    /// frames for the recorder to read back.
    #[rust]
    repaint_requested: bool,
    /// Set when the indicator's state changed. A repaint re-presents the draw
    /// lists as they stand; only a redraw runs `draw_indicator` again, so the
    /// dot appearing and disappearing needs this separate, rare signal.
    #[rust]
    redraw_requested: bool,
    #[rust]
    managed: bool,
    #[rust]
    managed_checked: bool,
    /// The issue being reported (Alt+F10), from the first press to the end of its worker.
    #[rust]
    report: Option<Report>,
    /// A line that stays on the window for a while after a report, such as where the files are.
    #[rust]
    notice: Option<String>,
    #[rust]
    notice_timer: Timer,
    /// Set by [`crate::window::Window`], for the report.
    #[rust]
    window_title: String,
    #[rust]
    window_dpi: f64,
    /// Set on Shift+F10 so `Window` toggles the in-window annotation overlay.
    #[rust]
    annotate_requested: bool,
    /// Whether any of the keys work (`set_shortcuts_enabled`).
    #[rust(true)]
    shortcuts_enabled: bool,
    /// The session was started by a key, so turning the keys off ends it.
    #[rust]
    started_by_key: bool,
}

/// What a key press asks of the recorder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shortcut {
    /// Shift+F10: the in-window annotation overlay.
    Annotate,
    /// Alt+F10: start or stop an issue report.
    Report,
    /// The recording key.
    Record,
    /// The recording key with Shift: 120 fps.
    RecordHighFps,
}

#[derive(Clone, Debug, Default)]
pub enum ScreenCapAction {
    Started(PathBuf),
    Finished(PathBuf),
    Failed(String),
    #[default]
    None,
}

/// Encoded track metadata, available after the worker has finalized the file.
pub struct RecordedWindow {
    pub path: PathBuf,
    pub frames: u64,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
}

/// The completion of a named, silent window recording. Poll on the UI thread.
pub struct WindowRecording {
    receive: std::sync::mpsc::Receiver<Result<RecordedWindow, String>>,
    /// The result `wait` took off the channel, for the next `try_finish`.
    waited: std::cell::RefCell<Option<Result<RecordedWindow, String>>>,
}

impl WindowRecording {
    pub fn try_finish(&self) -> Option<Result<RecordedWindow, String>> {
        use std::sync::mpsc::TryRecvError;
        if let Some(result) = self.waited.borrow_mut().take() { return Some(result); }
        match self.receive.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("The recording worker stopped.".into())),
        }
    }

    /// Block until the encoder has posted its result, which `try_finish` then returns. For a
    /// test or a worker after the recording was stopped; the UI thread polls `try_finish`.
    pub fn wait(&self) {
        let mut waited = self.waited.borrow_mut();
        if waited.is_none() {
            *waited = Some(self.receive.recv().unwrap_or_else(|_| Err("The recording worker stopped.".into())));
        }
    }
}

impl ScreenCap {
    pub fn is_managed(&self) -> bool { self.managed }

    pub fn managed_recordings_pending() -> bool {
        MANAGED_RECORDINGS.load(Ordering::Acquire) != 0
    }

    /// Studio supplies an owned per-run directory. Environment lookup and
    /// filename construction do no filesystem I/O; the encoder owns writes.
    pub fn start_managed_once(&mut self, cx: &mut Cx) {
        if self.managed_checked || self.window_id.is_none() { return; }
        self.managed_checked = true;
        let Some(directory) = std::env::var_os("MAKEPAD_STUDIO_RECORDING_DIR") else { return; };
        let directory = PathBuf::from(directory);
        if !directory.is_absolute() || directory.as_os_str().len() > 4096 {
            cx.widget_action(self.uid, ScreenCapAction::Failed("Studio recording directory must be absolute and at most 4096 bytes".into()));
            return;
        }
        let Some(directory) = directory.to_str() else {
            cx.widget_action(self.uid, ScreenCapAction::Failed("Studio recording directory must be UTF-8".into()));
            return;
        };
        self.managed = true;
        self.output_dir = directory.into();
        self.start(cx);
    }

    pub fn is_recording(&self) -> bool {
        self.session.as_ref().map(|s| !s.stopping).unwrap_or(false)
    }

    /// True while recording OR while the encoder is finalizing — either way
    /// the indicator is on screen and the window must keep presenting.
    pub fn is_busy(&self) -> bool {
        self.session.is_some()
    }

    /// Bind the recorder to one window. Called by `Window` before it forwards
    /// events; a standalone `ScreenCap` leaves it unset and takes any window.
    pub fn set_window_id(&mut self, window_id: usize) {
        self.window_id = Some(window_id);
    }

    /// True once per frame tick while a recording is running or finalizing.
    /// The owner must answer it by repainting the window's pass: redrawing
    /// this widget alone would not make the window present a new frame.
    pub fn take_repaint_request(&mut self) -> bool {
        std::mem::take(&mut self.repaint_requested)
    }

    /// True when the indicator needs to be drawn again — recording started,
    /// stopped, or finished finalizing. The owner must answer it with a real
    /// redraw of its content; a pass repaint would just re-present the frame
    /// that has no dot in it.
    pub fn take_redraw_request(&mut self) -> bool {
        std::mem::take(&mut self.redraw_requested)
    }

    /// True after Shift+F10 is pressed; `Window` drains this to toggle its
    /// in-window annotation overlay.
    pub fn take_annotate_request(&mut self) -> bool {
        std::mem::take(&mut self.annotate_requested)
    }

    /// Hand an annotated PNG still (and optional note) from the in-window
    /// annotation overlay to the running `report` taker via the existing `Taker`
    /// worker path, or keep it in `repo_screencap_dir()` with a notice if no
    /// taker is listening.
    pub fn submit_annotated_issue(&mut self, cx: &mut Cx, png: Vec<u8>, note: Option<String>) {
        if self.report.is_some() {
            log!("ScreenCap: annotated issue ignored, a report is already in flight");
            return;
        }
        let dir = repo_screencap_dir();
        let still_path = capture_path_as(&dir, self.window_id, "issue", "png");
        let (to_worker, from_ui) = channel();
        let (to_ui, events) = channel();
        let info = ReportInfo {
            app: std::env::current_exe()
                .ok()
                .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "app".into()),
            title: self.window_title.clone(),
            dpi: self.window_dpi,
        };
        let worker_still = still_path.clone();
        let worker = cx.thread_spawner().spawn_worker(
            ThreadOptions {
                name: Some("makepad-issue-report".into()),
                ..Default::default()
            },
            move || report_worker_with_note(None, info, worker_still, note, from_ui, to_ui),
        );
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                error!("ScreenCap: cannot start annotated issue report: {error:?}");
                return;
            }
        };
        let _ = to_worker.send(ReportMsg::Still(png));
        drop(to_worker);
        log!("ScreenCap: filing annotated issue still {}", still_path.display());
        self.report = Some(Report {
            still: None,
            still_sent: true,
            to_worker: None,
            events,
            worker,
            started: makepad_platform::monotonic_seconds(),
            stopped: true,
            still_only: true,
            no_taker: false,
            seconds: 0.0,
            folder: dir,
        });
        self.notice = None;
        self.next_frame = cx.new_next_frame();
        self.redraw_requested = true;
    }

    /// The hotkey, whatever Shift says (it picks the frame rate).
    fn is_record_key(&self, ke: &KeyEvent) -> bool {
        self.hotkey_enabled && ke.key_code == self.hotkey && ke.modifiers.control == self.hotkey_ctrl && !ke.is_repeat
    }

    /// The shortcut `ke` is, if any; none while the keys are off.
    fn shortcut(&self, ke: &KeyEvent) -> Option<Shortcut> {
        if !self.shortcuts_enabled {
            return None;
        }
        // Shift+F10 is seen first, so a hotkey set up without Ctrl never takes it for recording.
        if is_annotate_key(ke.key_code, &ke.modifiers, ke.is_repeat) {
            return Some(Shortcut::Annotate);
        }
        if is_report_key(ke.key_code, &ke.modifiers, ke.is_repeat) {
            return Some(Shortcut::Report);
        }
        if !self.is_record_key(ke) {
            return None;
        }
        if ke.modifiers.shift == self.hotkey_shift {
            return Some(Shortcut::Record);
        }
        let high_fps = !self.hotkey_shift && ke.modifiers.shift && ke.modifiers.control && !ke.modifiers.alt && !ke.modifiers.logo;
        high_fps.then_some(Shortcut::RecordHighFps)
    }

    /// Turn the keys on or off; `Window` follows its developer tools. Turning them off ends a
    /// recording or report a key started, which no key could stop any more. What the app
    /// started itself goes on.
    pub fn set_shortcuts_enabled(&mut self, cx: &mut Cx, enabled: bool) {
        if self.shortcuts_enabled == enabled {
            return;
        }
        self.shortcuts_enabled = enabled;
        if !enabled && self.started_by_key {
            if self.report.as_ref().is_some_and(|report| !report.stopped) {
                self.toggle_report(cx);
            } else if self.is_recording() {
                self.stop(cx);
            }
        }
    }

    pub fn toggle(&mut self, cx: &mut Cx) {
        self.toggle_at_fps(cx, capture_fps(self.max_fps).min(DEFAULT_FPS));
    }

    fn toggle_at_fps(&mut self, cx: &mut Cx, fps: u32) {
        // Studio owns the lifetime of automatic evidence. The manual shortcut
        // remains unchanged for ordinary app launches without the managed env.
        if self.managed || self.report.is_some() || self.session.as_ref().is_some_and(|s| s.picture_only) { return; }
        if self.is_recording() {
            self.stop(cx);
        } else if self.session.is_none() {
            self.start_at_fps(cx, fps);
        }
        // While a file is still finalizing, either shortcut is a no-op;
        // never race a second encoder onto the same directory.
    }

    pub fn start(&mut self, cx: &mut Cx) {
        self.start_at_fps(cx, capture_fps(self.max_fps).min(DEFAULT_FPS));
    }

    fn start_at_fps(&mut self, cx: &mut Cx, fps: u32) {
        if self.session.is_some() {
            return;
        }
        let dir = if self.managed && !self.output_dir.is_empty() {
            PathBuf::from(&self.output_dir)
        } else {
            repo_screencap_dir()
        };
        let path = capture_path(&dir, self.window_id);
        let fps = if self.managed { fps.min(MANAGED_MAX_FPS) } else { fps };
        let scale = if self.managed { 1.0 } else { capture_scale(self.scale) };
        let session = Session::start(cx, path.clone(), self.window_id, fps, scale, self.managed, None);
        log!("ScreenCap: recording to {}", path.display());
        self.session = Some(session);
        self.next_frame = cx.new_next_frame();
        self.redraw_requested = true;
        cx.widget_action(self.uid, ScreenCapAction::Started(path));
    }

    /// Write only the window picture, without an indicator or an output-audio tap.
    pub fn record_to(&mut self, cx: &mut Cx, path: PathBuf) -> Result<WindowRecording, String> {
        if self.is_busy() { return Err("This window is already recording.".into()); }
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        self.session = Some(Session::start(cx, path, self.window_id, capture_fps(self.max_fps).min(DEFAULT_FPS),
            1.0, false, Some(send)));
        self.next_frame = cx.new_next_frame();
        Ok(WindowRecording { receive, waited: Default::default() })
    }

    pub fn stop_file_recording(&mut self, cx: &mut Cx) {
        if self.session.as_ref().is_some_and(|s| s.picture_only) { self.stop(cx); }
    }

    /// Stop capturing and let the encoder finalize in the background. The
    /// indicator stays up (as a ring) until the file is closed; the result is
    /// reported from `handle_event`.
    pub fn stop(&mut self, cx: &mut Cx) {
        if let Some(session) = &mut self.session {
            session.begin_stop();
            self.next_frame = cx.new_next_frame();
            self.redraw_requested = true;
        }
    }

    /// Reap a finished encoder thread. Returns the action to emit, if any.
    fn poll_finish(&mut self) -> Option<ScreenCapAction> {
        let session = self.session.as_mut()?;
        if !session.is_finished() {
            return None;
        }
        let result = session.try_finish()?;
        self.session = None;
        self.started_by_key = false;
        self.redraw_requested = true;
        Some(match result {
            Ok(path) => {
                log!("ScreenCap: wrote {}", path.display());
                ScreenCapAction::Finished(path)
            }
            Err(err) => {
                error!("ScreenCap: {}", err);
                ScreenCapAction::Failed(err)
            }
        })
    }

    /// Draw the indicator pinned to the top-right of `rect`. Split out so
    /// `Window` can draw it last, over everything, without giving it a slot
    /// in the layout.
    pub fn draw_indicator(&mut self, cx: &mut Cx2d, rect: Rect) {
        let size = self.dot_size.max(4.0);
        if rect.size.x < size * 2.0 || rect.size.y < size * 2.0 {
            return;
        }
        let m = self.dot_margin;
        if self.is_busy() && !self.managed && !self.session.as_ref().is_some_and(|s| s.picture_only) {
            self.draw_dot.armed = if self.is_recording() { 1.0 } else { 0.0 };
            // Center vertically in the standard 28 pt caption row (y = 14) so a larger recording
            // circle sits concentrically beneath the 10 pt JIT reload dot and sticks out cleanly
            // around all four sides.
            let y_top = (14.0 - size * 0.5).max(2.0);
            let dot_rect = Rect {
                pos: dvec2(rect.pos.x + rect.size.x - m - size, rect.pos.y + y_top),
                size: dvec2(size, size),
            };
            self.draw_dot.draw_abs(cx, dot_rect);
        }
        if let Some(line) = self.status_line() {
            let width = crate::badge::advance(&self.draw_text, cx, &line);
            let pad = 8.0;
            let height = self.draw_text.text_style.font_size as f64 * 1.6 + pad;
            let room = (rect.size.x - m * 3.0 - size).max(0.0);
            let pill = Rect {
                pos: dvec2(rect.pos.x + m, rect.pos.y + m),
                size: dvec2((width + pad * 2.0).min(room), height),
            };
            if pill.size.x > pad * 2.0 {
                self.draw_pill.draw_abs(cx, pill);
                self.draw_text.draw_abs(cx, dvec2(pill.pos.x + pad, pill.pos.y + pad * 0.5), &line);
            }
        }
    }

    /// The report's line on the window: its notice, else that it is recording and how to stop.
    fn status_line(&self) -> Option<String> {
        if let Some(notice) = &self.notice {
            return Some(notice.clone());
        }
        self.report.as_ref().filter(|r| !r.stopped && !r.no_taker).map(|_| REPORTING_LINE.to_string())
    }

    /// The window's title and pixel density, for the report (see `Window`).
    pub fn set_window_info(&mut self, title: &str, dpi: f64) {
        if self.window_title != title {
            self.window_title = title.to_string();
        }
        self.window_dpi = dpi;
    }

    /// Alt+F10. The first press takes a still and starts a recording and a worker that hands
    /// both to the taker; the second ends the recording, and its file goes over when it is
    /// finalized.
    fn toggle_report(&mut self, cx: &mut Cx) {
        if let Some(report) = &mut self.report {
            if !report.stopped {
                report.stopped = true;
                report.seconds = (makepad_platform::monotonic_seconds() - report.started).max(0.0);
                self.stop(cx);
                self.redraw_requested = true;
            }
            return;
        }
        if self.managed || self.session.is_some() {
            log!("ScreenCap: Alt+F10 ignored, this window is already recording");
            return;
        }
        let dir = repo_screencap_dir();
        let still_path = capture_path_as(&dir, self.window_id, "issue", "png");
        let video_path = capture_path_as(&dir, self.window_id, "issue", "mp4");
        let (to_worker, from_ui) = channel();
        let (to_ui, events) = channel();
        let info = ReportInfo {
            app: std::env::current_exe().ok().and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned())).unwrap_or_else(|| "app".into()),
            title: self.window_title.clone(),
            dpi: self.window_dpi,
        };
        let worker_still = still_path.clone();
        let worker = cx.thread_spawner().spawn_worker(
            ThreadOptions { name: Some("makepad-issue-report".into()), ..Default::default() },
            move || report_worker(None, info, worker_still, from_ui, to_ui),
        );
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                error!("ScreenCap: cannot start the issue report: {error:?}");
                return;
            }
        };
        let still = cx.capture_next_frame();
        let fps = capture_fps(self.max_fps).min(DEFAULT_FPS);
        let session = Session::start(cx, video_path.clone(), self.window_id, fps, capture_scale(self.scale), false, None);
        log!("ScreenCap: reporting an issue, still {} and recording {}", still_path.display(), video_path.display());
        self.session = Some(session);
        self.report = Some(Report {
            still: Some(still), still_sent: false, to_worker: Some(to_worker), events, worker, started: makepad_platform::monotonic_seconds(),
            stopped: false, still_only: false, no_taker: false, seconds: 0.0, folder: dir,
        });
        self.notice = None;
        self.next_frame = cx.new_next_frame();
        self.redraw_requested = true;
        cx.widget_action(self.uid, ScreenCapAction::Started(video_path));
    }

    /// Hands the still to the worker when it arrives, takes what the worker says, and ends the
    /// report once its worker has.
    fn poll_report(&mut self, cx: &mut Cx) {
        let Some(report) = &mut self.report else { return };
        if !report.still_sent {
            if let Some(result) = report.still.as_ref().and_then(FrameCapture::take) {
                report.still_sent = true;
                match result {
                    Ok(png) => { if let Some(tx) = &report.to_worker { let _ = tx.send(ReportMsg::Still(png)); } }
                    Err(why) => {
                        error!("ScreenCap: no still for the issue: {why}");
                        report.to_worker = None;
                    }
                }
            }
        }
        loop {
            match report.events.try_recv() {
                Ok(ReportEvent::Taken) => {
                    if report.still_only {
                        self.notice = Some("Issue sent".to_string());
                        self.redraw_requested = true;
                        self.notice_timer = cx.start_timeout(4.0);
                    }
                }
                Ok(ReportEvent::NoTaker) => {
                    report.no_taker = true;
                    self.notice = Some(no_taker_line(&report.folder));
                    self.redraw_requested = true;
                    self.notice_timer = cx.start_timeout(NOTICE_SECS);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        if report.worker.is_finished() && (report.still_only || self.session.is_none()) {
            self.report = None;
            self.redraw_requested = true;
        } else {
            self.next_frame = cx.new_next_frame();
        }
    }

    /// The recorder of a report finished: its file goes to the taker, or nothing does when it
    /// failed (the still stays).
    fn report_recording_ended(&mut self, cx: &mut Cx, action: &ScreenCapAction) {
        let Some(report) = &mut self.report else { return };
        let Some(tx) = report.to_worker.take() else { return };
        if let ScreenCapAction::Finished(video) = action {
            let _ = tx.send(ReportMsg::Done { video: video.clone(), seconds: report.seconds });
        }
        self.next_frame = cx.new_next_frame();
    }
}

impl Widget for ScreenCap {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Image;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if let Event::KeyDown(ke) = event {
            let was_busy = self.is_busy();
            match self.shortcut(ke) {
                Some(Shortcut::Annotate) => self.annotate_requested = true,
                Some(Shortcut::Report) => self.toggle_report(cx),
                Some(Shortcut::Record) => self.toggle(cx),
                Some(Shortcut::RecordHighFps) => {
                    if !cx.global::<crate::widget_hooks::AiSlotRequests>().feedback_enabled {
                        self.toggle_at_fps(cx, HIGH_FPS);
                    }
                }
                None => {}
            }
            self.started_by_key |= !was_busy && self.is_busy();
        }
        if self.notice_timer.is_event(event).is_some() {
            self.notice = None;
            self.redraw_requested = true;
        }
        if self.next_frame.is_event(event).is_some() {
            if let Some(action) = self.poll_finish() {
                self.report_recording_ended(cx, &action);
                cx.widget_action(self.uid, action);
            }
            self.poll_report(cx);
            if let Some(session) = &self.session {
                // Keep the window presenting: a still app presents nothing,
                // and a recorder with no frames is an empty file. Only when
                // no recorded frame came for most of an interval: an app
                // that animates by itself feeds the recorder already.
                self.next_frame = cx.new_next_frame();
                if session.frame_overdue() {
                    self.repaint_requested = true;
                }
            }
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(walk);
        self.draw_indicator(cx, rect);
        DrawStep::done()
    }
}

// ---------------------------------------------------------------------------
// Reporting an issue (Alt+F10)
// ---------------------------------------------------------------------------

/// The line on the window while a report records.
const REPORTING_LINE: &str = "Reporting an issue \u{b7} Alt+F10 stops";
/// How long a notice stays on the window.
const NOTICE_SECS: f64 = 8.0;

/// Shift + F10, with no Ctrl, Alt or logo, and not a key repeat.
fn is_annotate_key(key: KeyCode, modifiers: &KeyModifiers, is_repeat: bool) -> bool {
    key == KeyCode::F10 && modifiers.shift && !modifiers.control && !modifiers.alt && !modifiers.logo && !is_repeat
}

/// Alt (Option) + F10, with no Ctrl, Shift or logo, and not a key repeat.
fn is_report_key(key: KeyCode, modifiers: &KeyModifiers, is_repeat: bool) -> bool {
    key == KeyCode::F10 && modifiers.alt && !modifiers.control && !modifiers.shift && !modifiers.logo && !is_repeat
}

fn no_taker_line(folder: &Path) -> String {
    format!("No issue taker running: saved to {}", folder.display())
}

struct Report {
    /// The still the platform is taking of the next presented frame (`None` when already provided).
    still: Option<FrameCapture>,
    still_sent: bool,
    /// To the worker; dropped when nothing more goes over, which ends the worker.
    to_worker: Option<Sender<ReportMsg>>,
    events: Receiver<ReportEvent>,
    worker: TaskHandle<()>,
    started: f64,
    /// The second press happened (or still-only issue).
    stopped: bool,
    /// True when filed as an annotated still without an attached recording.
    still_only: bool,
    no_taker: bool,
    seconds: f64,
    folder: PathBuf,
}

enum ReportMsg {
    Still(Vec<u8>),
    Done { video: PathBuf, seconds: f64 },
}

enum ReportEvent {
    Taken,
    /// Nobody took the report: the files stay where they are.
    NoTaker,
}

struct ReportInfo {
    app: String,
    title: String,
    dpi: f64,
}

/// Width and height from a PNG's IHDR.
fn png_size(png: &[u8]) -> (u32, u32) {
    let field = |at: usize| png.get(at..at + 4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    (field(16), field(20))
}

fn write_still(path: &Path, png: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let temporary = path.with_extension("png.tmp");
    std::fs::write(&temporary, png).map_err(|e| e.to_string())?;
    std::fs::rename(&temporary, path).map_err(|e| e.to_string())
}

/// The report's worker: saves the still, looks for a taker once, and hands it the still and
/// then the video. `registry` is the folder to read (the user's registry when `None`).
fn report_worker(registry: Option<PathBuf>, info: ReportInfo, still: PathBuf, from_ui: Receiver<ReportMsg>, events: Sender<ReportEvent>) {
    report_worker_with_note(registry, info, still, None, from_ui, events);
}

fn report_worker_with_note(
    registry: Option<PathBuf>,
    info: ReportInfo,
    still: PathBuf,
    note: Option<String>,
    from_ui: Receiver<ReportMsg>,
    events: Sender<ReportEvent>,
) {
    let Ok(ReportMsg::Still(png)) = from_ui.recv() else { return };
    let outcome = write_still(&still, &png)
        .and_then(|()| Taker::open(registry.as_deref(), report_line_with_note(&info, &still, png_size(&png), note.as_deref())))
        .and_then(|taker| {
            let _ = events.send(ReportEvent::Taken);
            match from_ui.recv() {
                Ok(ReportMsg::Done { video, seconds }) => taker.finish(done_line(&video, seconds)),
                _ => Ok(()),
            }
        });
    if let Err(why) = outcome {
        log!("ScreenCap: no issue taker: {why}");
        let _ = events.send(ReportEvent::NoTaker);
    }
}

/// The report's first line: `{"report":{"app","title","w","h","dpi","still"}}` (plus optional `"note"`).
fn report_line_with_note(info: &ReportInfo, still: &Path, size: (u32, u32), note: Option<&str>) -> String {
    use crate::makepad_micro_serde::SerJson;
    let dpi = if info.dpi.is_finite() { info.dpi } else { 1.0 };
    let note_field = match note.map(str::trim).filter(|s| !s.is_empty()) {
        Some(text) => format!(",\"note\":{}", text.serialize_json()),
        None => String::new(),
    };
    format!("{{\"report\":{{\"app\":{},\"title\":{},\"w\":{},\"h\":{},\"dpi\":{},\"still\":{}{note_field}}}}}\n",
        info.app.serialize_json(), info.title.serialize_json(), size.0, size.1, dpi,
        still.to_string_lossy().into_owned().serialize_json())
}

/// The report's second line, once the video is finalized: `{"report_done":{"video","seconds"}}`.
fn done_line(video: &Path, seconds: f64) -> String {
    use crate::makepad_micro_serde::SerJson;
    let seconds = if seconds.is_finite() { seconds } else { 0.0 };
    format!("{{\"report_done\":{{\"video\":{},\"seconds\":{seconds:.2}}}}}\n",
        video.to_string_lossy().into_owned().serialize_json())
}

/// The program that took a report. The web has no registry of running apps, so never one.
#[cfg(target_arch = "wasm32")]
enum Taker {}

#[cfg(target_arch = "wasm32")]
impl Taker {
    fn open(_registry: Option<&Path>, _line: String) -> Result<Self, String> {
        Err("this platform has no registry of running apps".into())
    }
    fn finish(self, _line: String) -> Result<(), String> {
        match self {}
    }
}

/// The program that took a report: the `report` channel and the client connection under it.
#[cfg(not(target_arch = "wasm32"))]
struct Taker {
    channel: makepad_remote::conn::Channel,
    _client: makepad_remote::link::Client,
}

#[cfg(not(target_arch = "wasm32"))]
impl Taker {
    /// How long the worker waits for the taker's answer to `report`, and for it to close the
    /// channel after `report_done`. The worker is its own thread: the app never waits on either.
    const ANSWER: Duration = Duration::from_secs(5);
    const CLOSE: Duration = Duration::from_secs(10);

    /// Sends `line` to the most recently started program serving `report` v1 and waits for its
    /// `{"taken":true}`.
    fn open(registry: Option<&Path>, line: String) -> Result<Self, String> {
        use makepad_remote::{conn::Event, discovery, link::{Client, Target}};
        let apps = match registry {
            Some(dir) => discovery::apps_in(dir),
            None => discovery::apps(),
        };
        let taker = apps.into_iter()
            .filter(|a| a.unreachable().is_none() && a.caps.iter().any(|c| c == "report/1"))
            .max_by_key(|a| (a.started_ms, a.pid))
            .ok_or("no running program serves `report`")?;
        let client = Client::new(Target::of(&taker), "issue-report");
        client.conn().map_err(|e| format!("cannot connect to pid {}: {e}", taker.pid))?;
        let channel = client.open("report", "").map_err(|e| format!("pid {} refused `report`: {e}", taker.pid))?;
        channel.send(line.into_bytes()).map_err(|e| e.to_string())?;
        loop {
            match channel.recv_timeout(Self::ANSWER) {
                Ok(Event::Data(data)) if String::from_utf8_lossy(&data).contains("\"taken\":true") => break,
                Ok(Event::Data(_)) | Ok(Event::Opened(_)) => {}
                Ok(Event::Closed(_, why)) => return Err(format!("the taker closed without taking it: {why}")),
                Err(_) => return Err("the taker did not answer".into()),
            }
        }
        Ok(Self { channel, _client: client })
    }

    /// Sends `line`, then lets the taker finish with the channel before the connection goes.
    fn finish(self, line: String) -> Result<(), String> {
        use makepad_remote::conn::Event;
        self.channel.send(line.into_bytes()).map_err(|e| e.to_string())?;
        while let Ok(event) = self.channel.recv_timeout(Self::CLOSE) {
            if matches!(event, Event::Closed(..)) { break; }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Recording session
// ---------------------------------------------------------------------------

struct CapturedFrame {
    width: u32,
    height: u32,
    pixels: FramePixels,
}

enum FramePixels {
    /// Tightly packed RGBA8 (the byte readback).
    Rgba(Vec<u8>),
    /// The GPU surface itself; holding it holds one capture buffer.
    #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
    Surface(ScreenCaptureSurface),
}

impl CapturedFrame {
    /// The frame as RGBA bytes: its own, or read out of the surface into
    /// `scratch` (PNG evidence and letterboxing only, never per frame).
    #[cfg_attr(
        not(any(target_vendor = "apple", target_os = "windows", target_os = "linux")),
        allow(unused_variables)
    )]
    fn rgba<'a>(&'a self, scratch: &'a mut Vec<u8>) -> &'a [u8] {
        match &self.pixels {
            FramePixels::Rgba(rgba) => rgba,
            #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
            FramePixels::Surface(surface) => {
                surface.read_rgba(scratch);
                scratch
            }
        }
    }
}

#[derive(Default)]
struct FrameSlot {
    /// Only the NEWEST presented frame is kept. The encoder samples on its own
    /// recording clock, so queueing every 120Hz present would just buy latency and
    /// tens of megabytes of backlog.
    pending: Option<CapturedFrame>,
    /// Buffer handed back by the encoder thread, reused by the capture
    /// callback so a steady-state recording allocates nothing per frame.
    spare: Vec<u8>,
    dropped: u64,
    wake_generation: u64,
}

#[derive(Default)]
struct AudioQueue {
    /// 0 until the first tapped buffer says what the device runs at.
    rate: u32,
    /// Interleaved stereo, the shape the encoder's AAC input wants.
    samples: VecDeque<i16>,
    /// Samples thrown away because the encoder could not keep up.
    dropped: u64,
}

struct Session {
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    /// When the sink last took a frame (`Cx::monotonic_now` nanoseconds, 0 =
    /// none yet), and the recording's frame interval.
    last_frame_ns: Arc<AtomicU64>,
    interval_ns: u64,
    stop: Arc<AtomicBool>,
    /// Cleared by the encoder thread on exit, so the UI can poll for the
    /// finalize without blocking on a join.
    running: Arc<AtomicBool>,
    join: Option<TaskHandle<Result<PathBuf, String>>>,
    stopping: bool,
    picture_only: bool,
}

impl Session {
    fn start(cx: &Cx, path: PathBuf, window_id: Option<usize>, fps: u32, scale: f64, managed: bool,
        finished: Option<std::sync::mpsc::SyncSender<Result<RecordedWindow, String>>>) -> Self {
        let picture_only = finished.is_some();
        let slot = Arc::new((Mutex::new(FrameSlot::default()), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let audio = Arc::new(Mutex::new(AudioQueue::default()));
        let running = Arc::new(AtomicBool::new(true));
        let last_frame_ns = Arc::new(AtomicU64::new(0));
        let sink_last_frame_ns = last_frame_ns.clone();

        let thread_slot = slot.clone();
        let thread_audio = audio.clone();
        let thread_stop = stop.clone();
        let thread_running = running.clone();
        let pending = ManagedRecording::new(managed);
        let join = cx
            .thread_spawner()
            .spawn_worker(
                ThreadOptions { name: Some("makepad-screencap".into()), ..Default::default() },
                move || {
                    let _pending = pending;
                    let capture_slot = thread_slot.clone();
                    let capture_stop = thread_stop.clone();
                    let options = ScreenCaptureOptions {
                        window_id,
                        max_fps: fps as f64,
                    };
                    let capture_id = install_sink(options, capture_slot, capture_stop, sink_last_frame_ns);

                    let tap_id = if picture_only {
                        None
                    } else {
                        let tap_audio = thread_audio.clone();
                        let id = add_audio_output_tap(move |info, buffer| {
                            let Ok(mut queue) = tap_audio.try_lock() else { return; };
                            if queue.rate == 0 {
                                queue.rate = info.sample_rate.round().max(1.0) as u32;
                            }
                            let cap = queue.rate as usize * 2 * AUDIO_BACKLOG_SECONDS;
                            append_interleaved_i16(&mut queue.samples, buffer);
                            if queue.samples.len() > cap {
                                let excess = queue.samples.len() - cap;
                                queue.samples.drain(..excess);
                                queue.dropped += excess as u64;
                            }
                        });
                        if id.is_none() { log!("ScreenCap: every audio tap is taken; recording without sound"); }
                        id
                    };
                    let attachments = CaptureAttachments { capture_id, tap_id };
                    let mut info = RecordingInfo::default();
                    let result = (|| {
                        let parent = path.parent().ok_or("Capture has no output directory")?;
                        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                        // Reserve only this generated name; never overwrite a
                        // previous run if a filesystem/clock collision occurs.
                        std::fs::OpenOptions::new().write(true).create_new(true).open(&path)
                            .map_err(|error| error.to_string())?;
                        encode_loop(&path, thread_slot, thread_audio, thread_stop, fps, scale, managed, picture_only, window_id, &mut info)
                    })();
                    drop(attachments);
                    if managed {
                        if let Err(error) = write_managed_result(&path, window_id, fps, &info, false, Some(&result)) {
                            error!("ScreenCap: capture evidence could not be saved: {}", error);
                        }
                    }
                    if let Some(done) = finished {
                        let _ = done.try_send(result.clone().map(|()| RecordedWindow { path: path.clone(),
                            frames: info.frames, width: info.width, height: info.height, duration_ms: info.duration_ms }));
                        SignalToUI::set_ui_signal();
                    }
                    thread_running.store(false, Ordering::Release);
                    result.map(|_| path)
                },
            )
            .ok();
        if join.is_none() {
            running.store(false, Ordering::Release);
        }

        Self {
            slot,
            last_frame_ns,
            interval_ns: 1_000_000_000 / fps.max(1) as u64,
            stop,
            running,
            join,
            stopping: false,
            picture_only,
        }
    }

    /// No recorded frame for three quarters of a frame interval (the sink's
    /// own due gate): the window should present one.
    fn frame_overdue(&self) -> bool {
        if self.stopping {
            return false;
        }
        let last = self.last_frame_ns.load(Ordering::Acquire);
        let now = (Cx::monotonic_now() * 1_000_000_000.0) as u64;
        last == 0 || now.saturating_sub(last) >= self.interval_ns / 4 * 3
    }

    /// Detach from the live streams and tell the encoder to finalize. The
    /// file is not closed yet — `is_finished` reports that.
    fn begin_stop(&mut self) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        // Under the slot's lock: the encoder checks `stop` and starts its wait
        // while holding it, so a stop between the two is never missed. The
        // worker holds this lock only to take a frame; never across encoding.
        let (lock, cvar) = &*self.slot;
        let guard = lock.lock();
        self.stop.store(true, Ordering::Release);
        drop(guard);
        cvar.notify_all();
    }

    fn is_finished(&self) -> bool {
        !self.running.load(Ordering::Acquire) || self.join.as_ref().is_some_and(TaskHandle::is_finished)
    }

    /// Reap the encoder's result — never a blocking join, which
    /// `TaskHandle` refuses from the UI thread. `is_finished` already told
    /// the caller the worker set `running` false, so `try_take` normally
    /// answers at once; `None` here just means the completion has not
    /// posted yet and the caller polls again next frame.
    fn try_finish(&mut self) -> Option<Result<PathBuf, String>> {
        match self.join.take() {
            Some(mut handle) => match handle.try_take() {
                Some(result) => Some(match result {
                    Ok(outcome) => outcome,
                    Err(task_error) => Err(format!("encoder thread panicked: {task_error}")),
                }),
                None => {
                    self.join = Some(handle);
                    None
                }
            },
            None => Some(Err("encoder thread could not be started".to_string())),
        }
    }
}

/// Attach the recorder to the window's presented frames: as GPU surfaces
/// where the renderer delivers them (the frame is never read back or copied
/// on the render thread; the sink keeps a handle to the newest), as bytes
/// elsewhere. Only the newest frame waits in the slot either way.
fn install_sink(
    options: ScreenCaptureOptions,
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    stop: Arc<AtomicBool>,
    last_frame_ns: Arc<AtomicU64>,
) -> u64 {
    // Hand a frame to the encoder thread, replacing (and dropping) one it has
    // not taken yet. `try_lock`: never wait on the encoder from here.
    fn offer(slot: &(Mutex<FrameSlot>, Condvar), make: impl FnOnce(&mut FrameSlot) -> CapturedFrame) {
        let (lock, cvar) = slot;
        let Ok(mut slot) = lock.try_lock() else {
            return;
        };
        let frame = make(&mut slot);
        slot.pending = Some(frame);
        slot.wake_generation = slot.wake_generation.wrapping_add(1);
        drop(slot);
        cvar.notify_one();
    }
    #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
    if surfaces_supported() {
        let (slot, stop, last_frame_ns) = (slot.clone(), stop.clone(), last_frame_ns.clone());
        return add_screen_capture_surface(options, move |surface| {
            if stop.load(Ordering::Acquire) {
                return;
            }
            last_frame_ns.store(surface.time_ns.max(1), Ordering::Release);
            offer(&slot, |slot| {
                // The one it replaces goes back to the capture ring.
                if slot.pending.take().is_some() {
                    slot.dropped += 1;
                }
                CapturedFrame {
                    width: surface.width,
                    height: surface.height,
                    pixels: FramePixels::Surface(surface.clone()),
                }
            });
        });
    }
    add_screen_capture(options, move |frame| {
        if stop.load(Ordering::Acquire) {
            return;
        }
        last_frame_ns.store(frame.time_ns.max(1), Ordering::Release);
        offer(&slot, |slot| {
            let mut buf = match slot.pending.take() {
                Some(CapturedFrame { pixels: FramePixels::Rgba(old), .. }) => {
                    slot.dropped += 1;
                    old
                }
                #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
                Some(_) => {
                    slot.dropped += 1;
                    std::mem::take(&mut slot.spare)
                }
                None => std::mem::take(&mut slot.spare),
            };
            buf.clear();
            buf.extend_from_slice(frame.rgba);
            CapturedFrame {
                width: frame.width,
                height: frame.height,
                pixels: FramePixels::Rgba(buf),
            }
        });
    })
}

/// `tap_id` is `None` when every output tap was taken at start: the
/// recording then has picture and no sound, and said so in the log.
struct CaptureAttachments { capture_id: u64, tap_id: Option<u64> }
impl Drop for CaptureAttachments {
    fn drop(&mut self) {
        // Registry locks belong to the encoder worker, never the window/UI.
        remove_screen_capture(self.capture_id);
        // Asking to remove a tap that was never added is not a no-op it can
        // be trusted with.
        if let Some(tap_id) = self.tap_id {
            remove_audio_output_tap(tap_id);
        }
    }
}

struct ManagedRecording(bool);
impl ManagedRecording {
    fn new(managed: bool) -> Self {
        if managed { MANAGED_RECORDINGS.fetch_add(1, Ordering::AcqRel); }
        Self(managed)
    }
}
impl Drop for ManagedRecording {
    fn drop(&mut self) {
        if self.0 { MANAGED_RECORDINGS.fetch_sub(1, Ordering::AcqRel); }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // A window closed mid-recording still gets a playable file: detach,
        // signal, and let the encoder finalize on its own thread.
        self.begin_stop();
    }
}

/// Planar f32 (makepad's `AudioBuffer` layout) to interleaved stereo i16.
/// Mono is duplicated; anything wider than stereo keeps its first two
/// channels, which is what the AAC track carries.
fn append_interleaved_i16(out: &mut VecDeque<i16>, buffer: &AudioBuffer) {
    let frames = buffer.frame_count();
    let channels = buffer.channel_count();
    if frames == 0 || channels == 0 {
        return;
    }
    let left = buffer.channel(0);
    let right = if channels > 1 {
        buffer.channel(1)
    } else {
        left
    };
    let frames = frames.min(left.len()).min(right.len());
    out.reserve(frames * 2);
    for i in 0..frames {
        out.push_back(to_i16(left[i]));
        out.push_back(to_i16(right[i]));
    }
}

fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// `<makepad>/local/screencap`: the Makepad checkout the running binary is in, else the one the
/// working directory is in (a binary built into a target dir outside it), else the fixed
/// `~/makepad`. A linked git worktree records into its main checkout's folder, so an agent's
/// scratch worktree never keeps a recording of its own. Without a checkout (an installed app)
/// the app data folder. Only a real checkout counts: another `local` or `.git` up the tree
/// (a home folder, say) is not where recordings go, wherever the app was launched from.
pub fn repo_screencap_dir() -> PathBuf {
    // Not on Android: there the checkout is the APK's read-only source pack.
    #[cfg(not(target_os = "android"))]
    let starts = [std::env::current_exe().ok(), std::env::current_dir().ok(), std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|home| PathBuf::from(home).join("makepad"))];
    #[cfg(target_os = "android")]
    let starts: [Option<PathBuf>; 0] = [];
    screencap_dir_in(starts.into_iter().flatten()).unwrap_or_else(|| {
        crate::makepad_platform::home::app_data_dir("screencap").unwrap_or_else(|| {
            #[cfg(target_arch = "wasm32")]
            { PathBuf::from("/tmp/makepad-screencap") }
            #[cfg(not(target_arch = "wasm32"))]
            { std::env::temp_dir().join("makepad-screencap") }
        })
    })
}

/// `local/screencap` of the first Makepad checkout at or above one of `starts`.
fn screencap_dir_in(starts: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    for start in starts {
        for root in start.ancestors() {
            if root.join("platform/Cargo.toml").is_file() && root.join("widgets/Cargo.toml").is_file() {
                return Some(main_checkout(root).join("local").join("screencap"));
            }
        }
    }
    None
}

/// The main checkout of `dir` when it is a linked git worktree (its `.git`
/// is a file naming `<main>/.git/worktrees/<name>`, whose `commondir` leads
/// to `<main>/.git`); otherwise `dir` itself.
fn main_checkout(dir: &Path) -> PathBuf {
    let linked = std::fs::read_to_string(dir.join(".git")).ok().and_then(|text| {
        let gitdir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        let gitdir = if gitdir.is_absolute() { gitdir } else { dir.join(gitdir) };
        let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
        let common = gitdir.join(common.trim());
        std::fs::canonicalize(common).ok()?.parent().map(Path::to_path_buf)
    });
    linked.unwrap_or_else(|| dir.to_path_buf())
}

fn capture_path(dir: &Path, window: Option<usize>) -> PathBuf {
    capture_path_as(dir, window, "", "mp4")
}

/// A new file name in `dir` for this app and window: `tag` (`"issue"` for a report) goes into the
/// name after the app's.
fn capture_path_as(dir: &Path, window: Option<usize>, tag: &str, extension: &str) -> PathBuf {
    let app = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "app".into());
    let stamp = local_timestamp();
    let sequence = CAPTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    #[cfg(target_arch = "wasm32")]
    let nanos = (Cx::time_now().max(0.0) * 1e9) as u128;
    #[cfg(not(target_arch = "wasm32"))]
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let tag = if tag.is_empty() { String::new() } else { format!("-{tag}") };
    dir.join(format!("screencap-{app}{tag}-{stamp}-p{}-w{}-{nanos}-{sequence}.{extension}", std::process::id(), window.unwrap_or(0)))
}

/// `YYYYmmdd-HHMMSS`, so the files sort by when they were taken. Local time
/// when the host has told the platform its zone offset
/// (`set_script_local_utc_offset_secs`), UTC otherwise — the same convention
/// every other timestamp the platform formats follows.
fn local_timestamp() -> String {
    let now = Cx::time_now().max(0.0) as i64;
    let (y, mo, d, h, mi, s) = civil_from_unix(now.saturating_add(script_local_utc_offset_secs()));
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// Epoch seconds to (year, month, day, hour, minute, second), via Howard
/// Hinnant's civil_from_days.
fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (
        if m <= 2 { y + 1 } else { y },
        m,
        d,
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    )
}

/// The encoder thread. Owns the file for its whole life; nothing else here
/// ever blocks on it.
fn encode_loop(
    path: &Path,
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    audio: Arc<Mutex<AudioQueue>>,
    stop: Arc<AtomicBool>,
    fps: u32,
    scale: f64,
    save_final_frame: bool,
    picture_only: bool,
    window_id: Option<usize>,
    info: &mut RecordingInfo,
) -> Result<(), String> {
    let fps = fps.max(1);
    let wait = CancellationToken::new();
    // Wait for the window's first presented frame: it fixes the resolution
    // for the whole file (an mp4 track cannot change size mid-stream).
    let Some(first) = take_frame(&slot, &stop, &wait, None) else {
        return Err("stopped before the window presented a frame".to_string());
    };
    let (width, height) = track_size(first.width, first.height, scale);
    // Frames that reach the encoder as bytes are fitted onto this canvas.
    // Windows' encoder reads the capture textures at the window's size and
    // scales them itself, so its canvas (uploaded the same way) is that size.
    #[cfg(target_os = "windows")]
    let d3d11_source = match &first.pixels {
        FramePixels::Surface(surface) => Some((surface.width, surface.height)),
        _ => None,
    };
    #[cfg(target_os = "windows")]
    let canvas_size = d3d11_source.unwrap_or((width, height));
    #[cfg(not(target_os = "windows"))]
    let canvas_size = (width, height);
    info.width = width;
    info.height = height;
    info.original_width = first.width;
    info.original_height = first.height;

    // Let the audio device announce its rate before the AAC track is created.
    let grace_until = Cx::monotonic_now() + AUDIO_RATE_GRACE.as_secs_f64();
    let audio_rate = loop {
        if picture_only { break 0; }
        let rate = audio.lock().map(|q| q.rate).unwrap_or(0);
        if rate != 0 {
            break rate;
        }
        if Cx::monotonic_now() >= grace_until || stopped(&stop) {
            break FALLBACK_AUDIO_RATE;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !wait_for_capture_wake(&slot, &stop) {
            break FALLBACK_AUDIO_RATE;
        }
        #[cfg(target_arch = "wasm32")]
        let _ = wait.wait_until((Cx::monotonic_now() + 0.010).min(grace_until));
    };

    let options = VideoFileEncoderOptions {
        codec: VideoFileCodec::H264,
        width,
        height,
        fps_num: fps,
        fps_den: 1,
        video_bitrate_bps: bitrate_for(width, height, fps),
        audio: (!picture_only).then_some(PcmAudioTrackOptions {
            sample_rate: audio_rate,
            channels: 2,
            aac_bitrate_bps: 128_000,
        }),
        keyframe_only: false,
        ..Default::default()
    };
    log!("ScreenCap: {}x{} at {}fps, H.264 target {:.1}Mbps, {}",
        width, height, fps, options.video_bitrate_bps as f64 / 1_000_000.0,
        if picture_only { "picture only" } else { "app audio AAC 128kbps" });
    let path_str = path.to_string_lossy().to_string();
    #[cfg(target_os = "windows")]
    let encoder = match (&first.pixels, d3d11_source) {
        (FramePixels::Surface(surface), Some((source_width, source_height))) => {
            VideoFileEncoder::new_d3d11(&path_str, options, surface.d3d11_device(), source_width, source_height)
        }
        _ => VideoFileEncoder::new(&path_str, options),
    };
    #[cfg(not(target_os = "windows"))]
    let encoder = VideoFileEncoder::new(&path_str, options);
    let mut encoder = encoder.map_err(|err| format!("{path_str}: {err}"))?;

    // RGBA canvas for byte frames and for surfaces that no longer match the
    // track (a resized window); a matching surface goes to the encoder as is.
    let mut canvas = Vec::new();
    let mut scratch = Vec::new();
    let mut shown = show(&first, canvas_size, &mut canvas, &mut scratch);
    // Retain only the latest original drawable for pixel-accurate inspection;
    // the fixed MP4 canvas may have padding or scaling after a window resize.
    let mut latest_frame = first;

    let start = Cx::monotonic_now();
    let mut frame_index: u64 = 0;
    let mut audio_pushed: u64 = 0;
    let mut encode_error: Option<String> = None;
    let mut encoded: u64 = 0;
    let mut push_time = 0.0;
    // Pushes (video + its audio) that took longer than a frame: the encoder
    // pushing back, which is what leaves gaps.
    let mut slow_pushes = 0u64;
    let mut slowest_push: f64 = 0.0;
    let mut last_preview = 0.0;

    loop {
        // Video frame `frame_index` covers [n/fps, (n+1)/fps).
        let pts_100ns = (frame_index as u128 * 10_000_000u128 / fps as u128) as i64;
        let t0 = Cx::monotonic_now();
        let push = match &shown {
            // SAFETY: the surface retains its pixel buffer for the call.
            #[cfg(target_vendor = "apple")]
            Shown::Surface(surface) => unsafe {
                encoder.push_frame_pixel_buffer(surface.pixel_buffer(), Some(pts_100ns))
            },
            #[cfg(target_os = "windows")]
            Shown::Surface(surface) => encoder.push_frame_d3d11_texture(surface.d3d11_texture(), Some(pts_100ns)),
            #[cfg(target_os = "windows")]
            Shown::Canvas if d3d11_source.is_some() => encoder.push_frame_d3d11_rgba8(&canvas, Some(pts_100ns)),
            Shown::Canvas => encoder.push_frame_rgba8(&canvas, Some(pts_100ns)),
        };
        encoded += 1;
        if let Err(err) = push {
            encode_error = Some(format!("video frame {frame_index}: {err}"));
            break;
        }
        let audio_target = ((frame_index + 1) as u128 * audio_rate as u128 / fps as u128) as u64;
        if !picture_only {
            if let Err(err) = push_audio_through(&mut encoder, &audio, audio_target, &mut audio_pushed) {
                encode_error = Some(err);
                break;
            }
        }
        let took = Cx::monotonic_now() - t0;
        push_time += took;
        slowest_push = slowest_push.max(took);
        if took * fps as f64 > 1.0 {
            slow_pushes += 1;
        }
        info.frames = encoded;
        info.duration_ms = (frame_index + 1) * 1000 / u64::from(fps);
        info.elapsed_ms = ((Cx::monotonic_now() - start).max(0.0) * 1000.0) as u64;
        if save_final_frame && (!info.preview_written || Cx::monotonic_now() - last_preview >= 1.0) {
            let published = (|| {
                let (rgba, rgba_width, rgba_height) = match &shown {
                    #[cfg(any(target_vendor = "apple", target_os = "windows"))]
                    Shown::Surface(surface) => {
                        surface.read_rgba(&mut scratch);
                        (&scratch, surface.width, surface.height)
                    }
                    Shown::Canvas => (&canvas, canvas_size.0, canvas_size.1),
                };
                write_live_preview(path, rgba_width, rgba_height, rgba)?;
                info.preview_written = true;
                info.current_written = write_inspection_frame(path, "current.png", &latest_frame)?;
                info.current_width = latest_frame.width;
                info.current_height = latest_frame.height;
                info.frame_sequence = encoded;
                write_managed_result(path, window_id, fps, info, true, None)
            })();
            if let Err(error) = published {
                // Finalize an otherwise playable MP4 even if its evidence
                // sidecar or image could not be published.
                encode_error = Some(format!("publishing recording evidence: {error}"));
                break;
            }
            last_preview = Cx::monotonic_now();
        }

        // Sleep to the next tick, then take whatever the window presented
        // meanwhile. Nothing new = the screen did not change; the frame is
        // repeated so the file keeps real time.
        let deadline = start + tick_duration(frame_index + 1, fps).as_secs_f64();
        // Take-frame returns immediately when a newer presentation is queued.
        // Pace independently so a fast display cannot exceed the MP4 rate.
        let _ = wait.wait_until(deadline);
        let next = take_frame(&slot, &stop, &wait, Some(deadline));
        if let Some(frame) = next {
            info.original_width = frame.width;
            info.original_height = frame.height;
            shown = show(&frame, canvas_size, &mut canvas, &mut scratch);
            let previous = std::mem::replace(&mut latest_frame, frame);
            #[allow(irrefutable_let_patterns)] // no surfaces on this platform
            if let FramePixels::Rgba(rgba) = previous.pixels {
                recycle(&slot, rgba);
            }
        } else if stopped(&stop) {
            break;
        }

        // Wall clock decides the next index, so an encoder that fell behind
        // leaves a gap instead of stretching the recording.
        let elapsed = Cx::monotonic_now() - start;
        let wanted = (elapsed * fps as f64).round() as u64;
        frame_index = wanted.max(frame_index + 1);
    }

    // The one line that says whether the requested rate was actually held.
    // `encode ms/frame` over the frame budget (1000/fps) is the ceiling; when
    // it exceeds the budget the wall clock leaves gaps and `gaps` counts them.
    let wall = (Cx::monotonic_now() - start).max(1e-6);
    let dropped = slot.0.lock().map(|s| s.dropped).unwrap_or(0);
    let audio_dropped = audio.lock().map(|q| q.dropped).unwrap_or(0);
    log!(
        "ScreenCap: {}x{} asked {}fps, held {:.1}fps over {:.1}s          ({} encoded, {} gaps, {} presents coalesced, {} audio samples dropped);          encode {:.2}ms/frame of {:.2}ms budget ({} over it, slowest {:.1}ms)",
        width,
        height,
        fps,
        encoded as f64 / wall,
        wall,
        encoded,
        frame_index.saturating_sub(encoded.saturating_sub(1)),
        dropped,
        audio_dropped,
        push_time * 1000.0 / encoded.max(1) as f64,
        1000.0 / fps as f64,
        slow_pushes,
        slowest_push * 1000.0,
    );

    encoder
        .finish()
        .map_err(|err| format!("finalizing {path_str}: {err}"))?;
    if save_final_frame {
        info.final_written = write_inspection_frame(path, "png", &latest_frame)?;
        info.current_written = info.final_written;
        info.current_width = latest_frame.width;
        info.current_height = latest_frame.height;
        info.frame_sequence = encoded;
    }
    match encode_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[derive(Default)]
struct RecordingInfo {
    width: u32,
    height: u32,
    original_width: u32,
    original_height: u32,
    frames: u64,
    elapsed_ms: u64,
    duration_ms: u64,
    preview_written: bool,
    current_written: bool,
    current_width: u32,
    current_height: u32,
    frame_sequence: u64,
    final_written: bool,
}

/// What the file shows until the window presents another frame.
enum Shown {
    /// A GPU surface, pushed to the encoder as is.
    #[cfg(any(target_vendor = "apple", target_os = "windows"))]
    Surface(ScreenCaptureSurface),
    /// The RGBA canvas.
    Canvas,
}

/// Put `frame` on the recording. A GPU surface the encoder can take goes to
/// it as is: on Apple any size (VideoToolbox fits it into the track, keeping
/// its aspect), on Windows the size its encoder was opened with. Bytes, and
/// surfaces the encoder cannot take (Linux; a resized window on Windows),
/// are fitted onto the RGBA canvas on this thread.
fn show(frame: &CapturedFrame, canvas_size: (u32, u32), canvas: &mut Vec<u8>, scratch: &mut Vec<u8>) -> Shown {
    let (width, height) = canvas_size;
    #[cfg(target_vendor = "apple")]
    if let FramePixels::Surface(surface) = &frame.pixels {
        return Shown::Surface(surface.clone());
    }
    #[cfg(target_os = "windows")]
    if let FramePixels::Surface(surface) = &frame.pixels {
        if (surface.width, surface.height) == canvas_size {
            return Shown::Surface(surface.clone());
        }
    }
    canvas.resize(width as usize * height as usize * 4, 0);
    blit_into(canvas, width, height, frame.rgba(scratch), frame.width, frame.height);
    Shown::Canvas
}

fn write_inspection_frame(path: &Path, extension: &str, frame: &CapturedFrame) -> Result<bool, String> {
    let pixels = u64::from(frame.width) * u64::from(frame.height);
    if pixels == 0 || pixels > MANAGED_MAX_INSPECTION_PIXELS {
        return Ok(false);
    }
    let mut scratch = Vec::new();
    let png = Cx::encode_rgba_as_png(frame.width, frame.height, frame.rgba(&mut scratch))?;
    let temporary = path.with_extension(format!("{extension}.tmp"));
    std::fs::write(&temporary, png).map_err(|error| error.to_string())?;
    std::fs::rename(temporary, path.with_extension(extension)).map_err(|error| error.to_string())?;
    Ok(true)
}

fn write_live_preview(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let scale = (640.0 / width.max(1) as f64).min(480.0 / height.max(1) as f64).min(1.0);
    let preview_width = (width as f64 * scale).round().max(1.0) as u32;
    let preview_height = (height as f64 * scale).round().max(1.0) as u32;
    let mut preview = vec![0; preview_width as usize * preview_height as usize * 4];
    blit_into(&mut preview, preview_width, preview_height, rgba, width, height);
    let png = Cx::encode_rgba_as_png(preview_width, preview_height, &preview)?;
    let temporary = path.with_extension("preview.png.tmp");
    std::fs::write(&temporary, png).map_err(|error| error.to_string())?;
    std::fs::rename(temporary, path.with_extension("preview.png")).map_err(|error| error.to_string())
}

fn write_managed_result(path: &Path, window: Option<usize>, fps: u32, info: &RecordingInfo, active: bool, result: Option<&Result<(), String>>) -> Result<(), String> {
    use crate::makepad_micro_serde::SerJson;
    let identity = |name| std::env::var(name).unwrap_or_default().serialize_json();
    let video = path.to_string_lossy().to_string().serialize_json();
    let final_frame = if info.final_written { path.with_extension("png").to_string_lossy().to_string().serialize_json() } else { "null".into() };
    let preview = if info.final_written { final_frame.clone() } else if info.preview_written { path.with_extension("preview.png").to_string_lossy().to_string().serialize_json() } else { "null".into() };
    let current_frame = if info.final_written { final_frame.clone() } else if info.current_written { path.with_extension("current.png").to_string_lossy().to_string().serialize_json() } else { "null".into() };
    let inspection_error = if info.frames != 0 && !info.current_written {
        "Original drawable exceeds the 16-megapixel inspection limit".to_owned().serialize_json()
    } else { "null".into() };
    let error = result.and_then(|result| result.as_ref().err()).map(|error| error.serialize_json()).unwrap_or_else(|| "null".into());
    let complete = result.is_some_and(Result::is_ok);
    let body = format!("{{\"kind\":\"studio_recording\",\"flow\":{},\"artifact\":{},\"run\":{},\"commit\":{},\"pid\":{},\"window\":{},\"fps\":{fps},\"width\":{},\"height\":{},\"original_width\":{},\"original_height\":{},\"frames\":{},\"elapsed_ms\":{},\"current_width\":{},\"current_height\":{},\"frame_sequence\":{},\"active\":{active},\"complete\":{complete},\"video\":{video},\"preview\":{preview},\"current_frame\":{current_frame},\"final_frame\":{final_frame},\"inspection_error\":{inspection_error},\"error\":{error}}}",
        identity("MAKEPAD_STUDIO_FLOW_ID"), identity("MAKEPAD_STUDIO_ARTIFACT_ID"), identity("MAKEPAD_STUDIO_RUN_ID"), identity("MAKEPAD_STUDIO_REVISION"), std::process::id(), window.unwrap_or(0),
        info.width, info.height, info.original_width, info.original_height, info.frames, info.elapsed_ms, info.current_width, info.current_height, info.frame_sequence);
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, body).map_err(|error| error.to_string())?;
    std::fs::rename(temporary, path.with_extension("json")).map_err(|error| error.to_string())
}

fn tick_duration(index: u64, fps: u32) -> Duration {
    Duration::from_nanos(index * 1_000_000_000 / fps as u64)
}

/// A quarter bit per pixel per frame preserves fine text and map outlines
/// during motion. Scale with both native resolution and capture rate;
/// the previous 40 Mbps ceiling starved large high-refresh drawables.
fn bitrate_for(width: u32, height: u32, fps: u32) -> u32 {
    let pixels = width as u64 * height as u64;
    let bps = pixels * fps as u64 / 4;
    bps.clamp(8_000_000, 160_000_000) as u32
}

fn stopped(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Acquire)
}

fn recycle(slot: &Arc<(Mutex<FrameSlot>, Condvar)>, buffer: Vec<u8>) {
    if let Ok(mut slot) = slot.0.lock() {
        if slot.spare.capacity() < buffer.capacity() {
            slot.spare = buffer;
        }
    }
}

/// Block the encoder worker until the UI's next presented frame or stop.
#[cfg(not(target_arch = "wasm32"))]
fn wait_for_capture_wake(
    slot: &Arc<(Mutex<FrameSlot>, Condvar)>,
    stop: &AtomicBool,
) -> bool {
    let (lock, cvar) = &**slot;
    let Ok(guard) = lock.lock() else {
        return false;
    };
    if stopped(stop) {
        return false;
    }
    let generation = guard.wake_generation;
    cvar.wait_while(guard, |slot| {
        !stopped(stop) && slot.wake_generation == generation
    })
    .map(|_| !stopped(stop))
    .unwrap_or(false)
}

/// The next presented frame, or `None` at `deadline` / on stop. `deadline`
/// of `None` waits until a frame or stop without using a std timed wait.
fn take_frame(
    slot: &Arc<(Mutex<FrameSlot>, Condvar)>,
    stop: &AtomicBool,
    wait: &CancellationToken,
    deadline: Option<f64>,
) -> Option<CapturedFrame> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = wait;
        let (lock, cvar) = &**slot;
        let mut guard = lock.lock().ok()?;
        loop {
            if let Some(frame) = guard.pending.take() {
                return Some(frame);
            }
            if stopped(stop) {
                return None;
            }
            if let Some(deadline) = deadline {
                if Cx::monotonic_now() >= deadline {
                    return None;
                }
            }
            let generation = guard.wake_generation;
            guard = cvar
                .wait_while(guard, |slot| {
                    !stopped(stop) && slot.wake_generation == generation
                })
                .ok()?;
        }
    }

    #[cfg(target_arch = "wasm32")]
    loop {
        {
            let mut guard = slot.0.lock().ok()?;
            if let Some(frame) = guard.pending.take() {
                return Some(frame);
            }
            if stopped(stop) {
                return None;
            }
        }
        match deadline {
            Some(deadline) => {
                let now = Cx::monotonic_now();
                if now >= deadline {
                    return None;
                }
                let _ = wait.wait_until((now + 0.005).min(deadline));
            }
            None => {
                let _ = wait.wait_until(Cx::monotonic_now() + 0.005);
            }
        }
    }
}

/// Feed the AAC track up to `target` frames of audio, padding with silence
/// when the tap has not produced enough (a muted or closed output device).
/// Audio position is derived from the same frame clock as the video, so the
/// two tracks cannot drift apart.
fn push_audio_through(
    encoder: &mut VideoFileEncoder,
    audio: &Arc<Mutex<AudioQueue>>,
    target: u64,
    pushed: &mut u64,
) -> Result<(), String> {
    if target <= *pushed {
        return Ok(());
    }
    let want = (target - *pushed) as usize;
    let mut block: Vec<i16> = Vec::with_capacity(want * 2);
    if let Ok(mut queue) = audio.lock() {
        let have = (queue.samples.len() / 2).min(want);
        block.extend(queue.samples.drain(..have * 2));
    }
    // Silence for whatever the device did not supply, so the track stays
    // exactly as long as the picture.
    block.resize(want * 2, 0);
    encoder
        .push_audio_i16(&block)
        .map_err(|err| format!("audio at frame {target}: {err}"))?;
    *pushed = target;
    Ok(())
}

/// Center every frame on the recording's fixed canvas. Keep native pixels
/// when they fit; proportionally shrink larger frames instead of cropping.
/// Portrait and landscape changes therefore leave opaque black padding, with
/// no stretch, clipped content, or pixels left from the previous dimensions.
/// Runs only on the encoder worker.
fn blit_into(
    canvas: &mut [u8], width: u32, height: u32,
    src: &[u8], src_width: u32, src_height: u32,
) {
    if src_width == width && src_height == height && src.len() >= canvas.len() {
        canvas.copy_from_slice(&src[..canvas.len()]);
        return;
    }
    for pixel in canvas.chunks_exact_mut(4) { pixel.copy_from_slice(&[0, 0, 0, 255]); }
    if width == 0 || height == 0 || src_width == 0 || src_height == 0
        || src.len() < src_width as usize * src_height as usize * 4
        || canvas.len() < width as usize * height as usize * 4 { return; }
    let scale = (width as f64 / src_width as f64)
        .min(height as f64 / src_height as f64).min(1.0);
    let fit_w = ((src_width as f64 * scale).round() as usize).clamp(1, width as usize);
    let fit_h = ((src_height as f64 * scale).round() as usize).clamp(1, height as usize);
    let left = (width as usize - fit_w) / 2;
    let top = (height as usize - fit_h) / 2;
    let dst_stride = width as usize * 4;
    let src_stride = src_width as usize * 4;
    if fit_w == src_width as usize && fit_h == src_height as usize {
        // Desktop -> phone normally needs only a centered row copy.
        for y in 0..fit_h {
            let d = (top + y) * dst_stride + left * 4;
            canvas[d..d + fit_w * 4].copy_from_slice(&src[y * src_stride..y * src_stride + fit_w * 4]);
        }
        return;
    }
    // Bilinear sampling avoids jagged type when a resized window is larger
    // than the fixed movie. The center-to-center mapping preserves aspect.
    for y in 0..fit_h {
        let sy = ((y as f64 + 0.5) * src_height as f64 / fit_h as f64 - 0.5)
            .clamp(0.0, (src_height - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(src_height as usize - 1);
        let fy = sy - y0 as f64;
        for x in 0..fit_w {
            let sx = ((x as f64 + 0.5) * src_width as f64 / fit_w as f64 - 0.5)
                .clamp(0.0, (src_width - 1) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(src_width as usize - 1);
            let fx = sx - x0 as f64;
            let d = (top + y) * dst_stride + (left + x) * 4;
            for c in 0..4 {
                let a = src[y0 * src_stride + x0 * 4 + c] as f64;
                let b = src[y0 * src_stride + x1 * 4 + c] as f64;
                let c0 = src[y1 * src_stride + x0 * 4 + c] as f64;
                let d0 = src[y1 * src_stride + x1 * 4 + c] as f64;
                canvas[d + c] = ((a + (b - a) * fx) * (1.0 - fy) + (c0 + (d0 - c0) * fx) * fy).round() as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_linked_worktree_records_into_its_main_checkout() {
        let base = std::env::temp_dir().join(format!("screencap-worktree-{}", std::process::id()));
        let main = base.join("main");
        let gitdir = main.join(".git/worktrees/wt");
        let worktree = base.join("wt");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(worktree.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let main = std::fs::canonicalize(&main).unwrap();
        assert_eq!(super::main_checkout(&worktree), main);
        // The main checkout and a directory without git are their own.
        assert_eq!(super::main_checkout(&main), main);
        assert_eq!(super::main_checkout(&base), base);
        std::fs::remove_dir_all(&base).unwrap();
    }

    use super::*;

    #[test]
    fn blit_centers_portrait_then_landscape_without_stale_pixels() {
        let black = [0, 0, 0, 255];
        let white = [255, 255, 255, 255];
        let mut canvas = vec![9; 10 * 6 * 4];
        blit_into(&mut canvas, 10, 6, &white.repeat(4 * 6), 4, 6);
        for y in 0..6 { for x in 0..10 {
            assert_eq!(&canvas[(y * 10 + x) * 4..(y * 10 + x + 1) * 4],
                if (3..7).contains(&x) { &white } else { &black });
        }}
        blit_into(&mut canvas, 10, 6, &white.repeat(6 * 4), 6, 4);
        for y in 0..6 { for x in 0..10 {
            assert_eq!(&canvas[(y * 10 + x) * 4..(y * 10 + x + 1) * 4],
                if (2..8).contains(&x) && (1..5).contains(&y) { &white } else { &black });
        }}
    }

    #[test]
    fn blit_fits_a_larger_window_without_cropping_its_far_edge() {
        let mut source = vec![0; 8 * 4 * 4];
        for y in 0..4 { for x in 0..8 {
            let pixel = if x < 4 { [255, 0, 0, 255] } else { [0, 0, 255, 255] };
            source[(y * 8 + x) * 4..(y * 8 + x + 1) * 4].copy_from_slice(&pixel);
        }}
        let mut canvas = vec![9; 4 * 4 * 4];
        blit_into(&mut canvas, 4, 4, &source, 8, 4);
        assert_eq!(&canvas[..16], &[0, 0, 0, 255].repeat(4));
        assert_eq!(&canvas[16..20], &[255, 0, 0, 255]);
        assert_eq!(&canvas[28..32], &[0, 0, 255, 255]);
        assert_eq!(&canvas[48..], &[0, 0, 0, 255].repeat(4));
    }

    #[test]
    fn track_size_is_even_and_scaled() {
        assert_eq!(track_size(3360, 2080, 1.0), (3360, 2080));
        assert_eq!(track_size(3360, 2080, 0.5), (1680, 1040));
        assert_eq!(track_size(1921, 1081, 1.0), (1920, 1080));
        assert_eq!(track_size(3, 3, 0.1), (2, 2));
        assert_eq!(capture_scale(0.0), 1.0);
        assert_eq!(capture_scale(0.01), 0.1);
    }

    #[test]
    fn bitrate_stays_in_band() {
        assert_eq!(bitrate_for(64, 64, 30), 8_000_000);
        assert_eq!(bitrate_for(7680, 4320, 60), 160_000_000);
        assert_eq!(bitrate_for(2048, 1536, 30), 2048 * 1536 * 30 / 4);
    }

    #[test]
    fn timestamps_round_trip_a_known_instant() {
        // 2026-08-30T12:34:56Z
        assert_eq!(civil_from_unix(1_788_093_296), (2026, 8, 30, 12, 34, 56));
        // Leap day, and the year boundary just after it.
        assert_eq!(civil_from_unix(1_709_208_000), (2024, 2, 29, 12, 0, 0));
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0, 0));
    }
    #[test]
    fn shift_f10_is_the_annotate_key_and_nothing_with_ctrl_alt_or_logo() {
        let shift = KeyModifiers { shift: true, ..Default::default() };
        assert!(is_annotate_key(KeyCode::F10, &shift, false), "Shift+F10 annotates");
        assert!(!is_annotate_key(KeyCode::F10, &shift, true), "a key repeat does not");
        assert!(!is_annotate_key(KeyCode::F11, &shift, false), "another key does not");
        for (name, modifiers) in [
            ("Ctrl+F10", KeyModifiers { control: true, ..Default::default() }),
            ("Ctrl+Shift+F10", KeyModifiers { control: true, shift: true, ..Default::default() }),
            ("Alt+F10", KeyModifiers { alt: true, ..Default::default() }),
            ("Shift+Alt+F10", KeyModifiers { shift: true, alt: true, ..Default::default() }),
            ("Shift+logo+F10", KeyModifiers { logo: true, shift: true, ..Default::default() }),
            ("F10", KeyModifiers::default()),
        ] {
            assert!(!is_annotate_key(KeyCode::F10, &modifiers, false), "{name} is not the annotate key");
        }
    }

    #[test]
    fn alt_f10_is_the_report_key_and_nothing_with_ctrl_shift_or_logo() {
        let alt = KeyModifiers { alt: true, ..Default::default() };
        assert!(is_report_key(KeyCode::F10, &alt, false), "Alt+F10 reports");
        assert!(!is_report_key(KeyCode::F10, &alt, true), "a key repeat does not");
        assert!(!is_report_key(KeyCode::F11, &alt, false), "another key does not");
        for (name, modifiers) in [
            ("Ctrl+F10", KeyModifiers { control: true, ..Default::default() }),
            ("Ctrl+Shift+F10", KeyModifiers { control: true, shift: true, ..Default::default() }),
            ("Ctrl+Alt+F10", KeyModifiers { control: true, alt: true, ..Default::default() }),
            ("Shift+Alt+F10", KeyModifiers { shift: true, alt: true, ..Default::default() }),
            ("Alt+logo+F10", KeyModifiers { logo: true, alt: true, ..Default::default() }),
            ("F10", KeyModifiers::default()),
        ] {
            assert!(!is_report_key(KeyCode::F10, &modifiers, false), "{name} is not the report key");
        }
    }

    #[test]
    fn an_app_can_turn_the_record_key_off() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        let ctrl = KeyModifiers { control: true, ..Default::default() };
        let press = |is_repeat| KeyEvent { key_code: KeyCode::F10, is_repeat, modifiers: ctrl, time: 0.0 };
        let [stock, off] = cx.with_vm(|vm| {
            let stock = crate::script_eval!(vm, {use mod.widgets.* ScreenCap{}});
            let off = crate::script_eval!(vm, {use mod.widgets.* ScreenCap{hotkey_enabled: false}});
            [stock, off].map(|value| ScreenCap::script_from_value(vm, value))
        });
        assert!(stock.is_record_key(&press(false)));
        assert!(!stock.is_record_key(&press(true)), "held down");
        assert!(!off.is_record_key(&press(false)));
    }

    #[test]
    fn the_keys_are_shortcuts_only_while_enabled() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        let mut cap = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {use mod.widgets.* ScreenCap{}});
            ScreenCap::script_from_value(vm, value)
        });
        let press = |shift, control, alt| KeyEvent {
            key_code: KeyCode::F10, is_repeat: false, time: 0.0,
            modifiers: KeyModifiers { shift, control, alt, ..Default::default() },
        };
        let keys = [
            (press(true, false, false), Some(Shortcut::Annotate)),
            (press(false, false, true), Some(Shortcut::Report)),
            (press(false, true, false), Some(Shortcut::Record)),
            (press(true, true, false), Some(Shortcut::RecordHighFps)),
            (press(false, false, false), None),
        ];
        for (key, shortcut) in &keys {
            assert_eq!(cap.shortcut(key), *shortcut, "{:?}", key.modifiers);
        }
        cap.set_shortcuts_enabled(&mut cx, false);
        for (key, _) in &keys {
            assert_eq!(cap.shortcut(key), None, "off: {:?}", key.modifiers);
        }
    }

    #[test]
    fn report_names_carry_issue_and_the_png_size_reads_back() {
        let dir = Path::new("shots");
        for extension in ["png", "mp4"] {
            let name = capture_path_as(dir, Some(1), "issue", extension);
            let file = name.file_name().unwrap().to_string_lossy().into_owned();
            assert!(file.contains("-issue-") && file.ends_with(extension), "{file}");
        }
        assert!(!capture_path(dir, Some(1)).to_string_lossy().contains("issue"), "a plain recording is not an issue");
        let png = Cx::encode_rgba_as_png(3, 2, &[0; 3 * 2 * 4]).unwrap();
        assert_eq!(png_size(&png), (3, 2));
        assert_eq!(png_size(&[1, 2, 3]), (0, 0), "a short buffer is no size, and no panic");
    }

    /// A fake taker in a test registry folder, and the report client against it: the first line
    /// names a still that exists, the second a video that exists; with no taker both stay.
    #[cfg(unix)]
    #[test]
    fn a_report_reaches_the_taker_and_without_one_the_files_stay() {
        use makepad_remote::{conn::Event, endpoint::Endpoint};
        let root = std::env::temp_dir().join(format!("mpiss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let registry = root.join("registry");
        let shots = root.join("shots");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::create_dir_all(&shots).unwrap();
        let png = Cx::encode_rgba_as_png(4, 2, &[200; 4 * 2 * 4]).unwrap();
        let info = || ReportInfo { app: "ana-app".into(), title: "Ana's \"window\"".into(), dpi: 2.0 };
        let run = |registry: &Path, shots: &Path, name: &str| {
            let still = shots.join(format!("{name}.png"));
            let video = shots.join(format!("{name}.mp4"));
            let (to_worker, from_ui) = channel();
            let (to_ui, events) = channel();
            let (registry, worker_still) = (registry.to_path_buf(), still.clone());
            let worker = std::thread::spawn(move || report_worker(Some(registry), info(), worker_still, from_ui, to_ui));
            to_worker.send(ReportMsg::Still(png.clone())).unwrap();
            (still, video, to_worker, events, worker)
        };

        // No entry in the registry at all: nothing is taken, nothing is lost.
        let (still, video, to_worker, events, worker) = run(&registry, &shots, "none");
        assert!(matches!(events.recv().unwrap(), ReportEvent::NoTaker), "an empty registry has no taker");
        std::fs::write(&video, b"mp4").unwrap();
        let _ = to_worker.send(ReportMsg::Done { video: video.clone(), seconds: 1.5 });
        worker.join().unwrap();
        assert!(still.is_file() && video.is_file(), "both files stay with no taker");
        assert_eq!(no_taker_line(&shots), format!("No issue taker running: saved to {}", shots.display()));

        // The fake taker. A newer entry that serves `report` but whose socket is dead sits
        // beside an older live one: the most recently started is the one tried.
        let seen: Arc<Mutex<Vec<String>>> = Default::default();
        let taker = Endpoint::new("fake-taker");
        let log = seen.clone();
        taker.register("report", 1, Arc::new(move |_, open| {
            let (log, channel) = (log.clone(), open.channel);
            std::thread::spawn(move || {
                while let Some(event) = channel.recv() {
                    let Event::Data(data) = event else { if matches!(event, Event::Closed(..)) { break } else { continue } };
                    let line = String::from_utf8_lossy(&data).into_owned();
                    let first = line.contains("\"report\":");
                    let done = line.contains("\"report_done\":");
                    log.lock().unwrap().push(line);
                    if first { let _ = channel.send(b"{\"taken\":true}\n".to_vec()); }
                    if done { channel.close(makepad_remote::conn::CLOSE_NORMAL, "done"); break; }
                }
            });
            Ok(())
        }));
        let socket = root.join("t.sock");
        makepad_remote::carrier::unix::listen_at(&taker, &socket).unwrap();
        let entry = |pid: u32, socket: &Path, started: u64, caps: &str| std::fs::write(
            registry.join(format!("makepad-remote-{pid}.json")),
            format!("{{\"pid\":{pid},\"app\":\"fake\",\"socket\":{},\"started_ms\":{started},\"caps\":[{caps}]}}\n", makepad_remote::json_str(&socket.to_string_lossy()))).unwrap();
        entry(std::process::id(), &socket, 5, "\"report/1\"");
        entry(std::os::unix::process::parent_id(), &root.join("dead.sock"), 9, "\"cmd/1\"");

        let (still, video, to_worker, events, worker) = run(&registry, &shots, "taken");
        assert!(matches!(events.recv().unwrap(), ReportEvent::Taken), "an entry without `report` is not asked");
        assert!(still.is_file(), "the still exists when the taker is told of it");
        std::fs::write(&video, b"mp4").unwrap();
        to_worker.send(ReportMsg::Done { video: video.clone(), seconds: 1.5 }).unwrap();
        worker.join().unwrap();
        let lines = seen.lock().unwrap().clone();
        assert_eq!(lines.len(), 2, "report, then report_done: {lines:?}");
        assert!(lines[0].contains(&format!("\"still\":{}", makepad_remote::json_str(&still.to_string_lossy())))
            && lines[0].contains("\"w\":4,\"h\":2,\"dpi\":2") && lines[0].contains("\"app\":\"ana-app\"")
            && lines[0].contains("Ana's \\\"window\\\""), "{}", lines[0]);
        assert!(lines[1].contains(&makepad_remote::json_str(&video.to_string_lossy())) && lines[1].contains("\"seconds\":1.50"), "{}", lines[1]);

        // The newer entry now serves `report` too, but nobody listens at its socket: it is the
        // one tried, it fails, and the files stay.
        entry(std::os::unix::process::parent_id(), &root.join("dead.sock"), 9, "\"report/1\"");
        let (still, _video, to_worker, events, worker) = run(&registry, &shots, "dead");
        assert!(matches!(events.recv().unwrap(), ReportEvent::NoTaker), "a failed connect is no taker");
        drop(to_worker);
        worker.join().unwrap();
        assert!(still.is_file(), "the still stays when the connect fails");
        assert_eq!(seen.lock().unwrap().len(), 2, "the live taker was not asked");
        let _ = std::fs::remove_dir_all(&root);
    }
}
