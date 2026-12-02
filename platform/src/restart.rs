//! App state and window frames across a requested live-session restart.
//!
//! At the app's next event after Relax asks for a restart:
//! 1. `AppMain::can_restart` may postpone it (unsaved work: the app says why, and the restart
//!    waits until the app allows it, or until the person answers the window caption's "new
//!    version ready: restart" with restart: [`postponed`], [`restart_anyway`]);
//! 2. the app's own state (`AppMain::restart_state`) and the window frames are written;
//! 3. Relax starts a fresh run with that state (a rebuilt runner replaces the process);
//! 4. that run's `Startup` gives the app its state back (`AppMain::restore_state`) and opens
//!    the windows at their old frames.
//!
//! Only under Relax (`cfg(relax)`); a rustc build has no live session and none of this runs.

use crate::{cx::Cx, makepad_math::Vec2d};

/// How a kept window was shown: it reopens so (a maximized window maximized, not as a plain
/// window at its maximized frame).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum RestartWindowState {
    #[default]
    Normal,
    Fullscreen,
    Maximized,
}

impl RestartWindowState {
    /// As the window system reports it; maximized first, as a display change re-sends it
    /// (a host can show a maximized window fullscreen).
    fn of(geom: &crate::event::WindowGeom) -> Self {
        if geom.is_maximized {
            Self::Maximized
        } else if geom.is_fullscreen {
            Self::Fullscreen
        } else {
            Self::Normal
        }
    }

    /// The restart text's last window field.
    fn code(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Fullscreen => 1,
            Self::Maximized => 2,
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        match code {
            "0" => Some(Self::Normal),
            "1" => Some(Self::Fullscreen),
            "2" => Some(Self::Maximized),
            _ => None,
        }
    }
}

/// A kept window: its index, position, inner size in the window system's points, and how it
/// was shown.
pub type RestartWindow = (usize, Vec2d, Vec2d, RestartWindowState);

/// What crosses a restart: window frames (by index), the restart reason and the app's own text.
#[derive(Default, Debug, Clone, PartialEq)]
pub struct RestartState {
    pub windows: Vec<RestartWindow>,
    /// why the previous run restarted (Relax's classifier), for the kept/lost report
    pub reason: String,
    pub app: Option<String>,
}

impl RestartState {
    /// Text form: a version, optional length-prefixed reason, window frame lines, then
    /// optional length-prefixed app text.
    pub fn to_text(&self) -> String {
        let mut s = String::from("makepad-restart 3\n");
        if !self.reason.is_empty() {
            s.push_str(&format!("reason {}\n{}\n", self.reason.len(), self.reason));
        }
        for (i, p, z, shown) in &self.windows {
            s.push_str(&format!("window {} {} {} {} {} {}\n", i, p.x, p.y, z.x, z.y, shown.code()));
        }

        if let Some(a) = &self.app {
            s.push_str(&format!("app {}\n{}", a.len(), a));
        }
        s
    }

    pub fn from_text(t: &str) -> Option<RestartState> {
        let head = "makepad-restart 3\n";
        if !t.starts_with(head) {
            return None;
        }
        let mut st = RestartState::default();
        let mut at = head.len();
        while at < t.len() {
            let eol = t[at..].find('\n').map_or(t.len(), |k| at + k);
            let w: Vec<&str> = t[at..eol].split_whitespace().collect();
            at = (eol + 1).min(t.len());
            match w.as_slice() {
                ["window", i, x, y, ww, h, shown] => {
                    let n = |v: &str| v.parse::<f64>().unwrap_or(0.0);
                    st.windows.push((i.parse().ok()?, Vec2d { x: n(x), y: n(y) }, Vec2d { x: n(ww), y: n(h) }, RestartWindowState::from_code(shown)?));
                }
                ["reason", len] => {
                    let len: usize = len.parse().ok()?;
                    st.reason = t.get(at..at + len)?.to_string();
                    at = (at + len + 1).min(t.len());
                }

                ["app", len] => {
                    let len: usize = len.parse().ok()?;
                    st.app = Some(t.get(at..at + len)?.to_string());
                    at += len;
                }
                _ => {}
            }
        }
        Some(st)
    }
}

use std::sync::Mutex;

static REPORT: Mutex<Option<Report>> = Mutex::new(None);

/// Window frames and app state kept by a restart (logged after app state restoration).
#[derive(Default, Debug, Clone)]
pub struct Report {
    pub reason: String,
    pub windows: usize,
    pub app_state: Option<bool>,
}

/// At `Startup` of a restarted run: the app's state was given back (or there was none).
pub fn restored_app(app: bool) {
    let mut g = REPORT.lock().unwrap();
    if let Some(r) = g.as_mut() {
        r.app_state = Some(app);
        crate::log!("{}", r.text());
        log_report(r);
    }
}

/// At this run's first frame on screen: a restarted run logs save -> back on screen to the live
/// session log (Relax's scoreboard).
pub fn first_present() {
    #[cfg(relax)]
    {
        if REPORT.lock().unwrap().is_some() {
            if let Some(t0) = std::relax::restart_saved_ms() {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1e3);
                std::relax::live_log(&format!("{{\"event\":\"restart_present\",\"pid\":{},\"ms\":{:.0}}}", std::process::id(), now - t0));
            }
        }
    }
}

fn log_report(r: &Report) {
    #[cfg(relax)]
    {
        std::relax::live_log(&format!(
            "{{\"event\":\"restart_report\",\"pid\":{},\"kept\":{{\"windows\":{},\"app_state\":{}}},\"lost\":{{\"app_fields_fresh\":{}}}}}",
            std::process::id(),
            r.windows,
            r.app_state == Some(true),
            r.app_state == Some(false)
        ));
    }
    #[cfg(not(relax))]
    let _ = r;
}

/// The last restart's kept/lost report (None in a run that was not a restart).
pub fn restart_report() -> Option<Report> {
    REPORT.lock().unwrap().clone()
}

impl Report {
    pub fn text(&self) -> String {
        let app = match self.app_state {
            Some(true) => "app state kept",
            Some(false) => "app fields start fresh (the app kept no state)",
            None => "no app state",
        };
        format!(
            "restart ({}): kept {} window frame(s), {}",
            if self.reason.is_empty() { "live edit".to_string() } else { self.reason.lines().next().unwrap_or("").chars().take(160).collect::<String>() },
            self.windows,
            app
        )
    }
}

impl Cx {
    /// The created windows' frames (a restart reopens them there), as a window is created: its
    /// size in the window system's points (a `dpi_override` lays out in points of its own). A
    /// headset's XR window is no frame of the desktop's: the HAL sizes it.
    pub fn restart_window_frames(&self) -> Vec<RestartWindow> {
        let mut out = Vec::new();
        for id in self.windows.id_iter() {
            let i = id.id();
            let w = &self.windows[id];
            if w.is_created && !w.is_popup && !w.window_geom.xr_is_presenting {
                let shown = RestartWindowState::of(&w.window_geom);
                let restored = match shown {
                    RestartWindowState::Normal => None,
                    RestartWindowState::Fullscreen | RestartWindowState::Maximized => {
                        w.windowed_frame.or_else(|| w.create_position.zip(w.create_inner_size))
                    }
                };
                let (position, size) = restored.unwrap_or_else(|| {
                    (w.get_position(), w.layout_vec2d_to_native_points(w.get_inner_size()))
                });
                out.push((i, position, size, shown));
            }
        }
        out
    }

    /// Seeds the windows not created yet with the frames a restart carried over.
    pub fn restart_apply_window_frames(&mut self, frames: &[RestartWindow]) {
        let ids: Vec<_> = self.windows.id_iter().collect();
        for &(i, pos, size, shown) in frames {
            if let Some(&id) = ids.iter().find(|id| id.id() == i) {
                let w = &mut self.windows[id];
                if !w.is_created && !w.is_popup {
                    w.create_position = Some(pos);
                    w.create_inner_size = Some(size);
                    w.is_fullscreen = shown == RestartWindowState::Fullscreen;
                    w.create_maximized = shown == RestartWindowState::Maximized;
                }
            }
        }
    }
}

/// Whether Relax asks for a restart (one atomic load).
pub fn requested() -> bool {
    #[cfg(relax)]
    {
        std::relax::restart_requested()
    }
    #[cfg(not(relax))]
    {
        false
    }
}

/// Whether the restart Relax asks for skips the app's say (`session relaunch anyway=1`, asked
/// from outside the app by whoever drives its run), as the caption's restart does
/// ([`restart_anyway`]).
fn requested_anyway() -> bool {
    #[cfg(relax)]
    {
        std::relax::restart_anyway()
    }
    #[cfg(not(relax))]
    {
        false
    }
}

/// Whether this app runs hosted in a Relax domain (started by a window manager) rather than as the
/// process's own app. A hosted app leaves process-wide resources (signal handlers) to the process and
/// ends its background workers with itself (`stop_workers`): domain teardown waits for every thread.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn hosted() -> bool {
    #[cfg(relax)]
    {
        std::relax::domain() != 0
    }
    #[cfg(not(relax))]
    {
        false
    }
}

/// A hosted app ends: close every pool and cancel every dedicated worker of
/// its runtime, including handles held in statics, then stop service workers.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn stop_workers(spawner: &crate::thread::ThreadSpawner) {
    spawner.close_runtime();
    #[cfg(relax)]
    STOP_WAKER.store(true, std::sync::atomic::Ordering::Release);
    #[cfg(not(target_arch = "wasm32"))]
    crate::log::stop_sink();
    crate::remote::stop_encoder();
    #[cfg(not(target_arch = "wasm32"))]
    crate::audio_mute::stop();
}

#[cfg(relax)]
static STOP_WAKER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tells Relax this app restarts with its state (called once at startup).
pub fn announce() {
    #[cfg(relax)]
    std::relax::restart_supported();
}

/// Relax asks for a restart: it wakes the event loop (`std::relax::on_patch`, which runs this from
/// `poll_control_channel`), and this sends the app `Event::Signal`s until the restart happens, so
/// `after_event` asks again while it is postponed (every 420 ms, `try_restart` throttles to 1 s).
/// The watcher thread lives only while a restart is requested: an idle app has no poller.
#[cfg(relax)]
pub(crate) fn poll_requested() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WAKER: AtomicBool = AtomicBool::new(false);
    if !requested() || STOP_WAKER.load(Ordering::Acquire) || WAKER.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("restart-waker".into()).spawn(|| {
        while requested() && !STOP_WAKER.load(Ordering::Acquire) {
            crate::thread::SignalToUI::set_ui_signal();
            std::thread::sleep(std::time::Duration::from_millis(420));
        }
        WAKER.store(false, Ordering::Release);
    });
    if spawned.is_err() {
        WAKER.store(false, Ordering::Release);
    }
}

/// The state the previous run left, if this run is a restart.
pub fn restored() -> Option<RestartState> {
    #[cfg(relax)]
    {
        let st = std::relax::restored_state().and_then(|t| RestartState::from_text(&t))?;
        *REPORT.lock().unwrap() = Some(Report { reason: st.reason.clone(), windows: st.windows.len(), app_state: None });
        Some(st)
    }
    #[cfg(not(relax))]
    {
        None
    }
}

/// Restarts with `state`: Relax starts a fresh run. Returns only if that failed.
pub fn restart_now(state: &RestartState) {
    #[cfg(relax)]
    std::relax::restart_now(&state.to_text());
    #[cfg(not(relax))]
    let _ = state;
}

/// Why a due restart waits (the app's `can_restart` answer), while it waits: a new version (a
/// landed change the JIT could not patch in, or a rebuilt JIT) is ready and the app has unsaved
/// work. The window's caption offers to restart now (`restart_anyway`).
static POSTPONED: Mutex<Option<String>> = Mutex::new(None);
static IS_POSTPONED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The person chose to restart although the app said it has unsaved work.
static ANYWAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The app's reason while a ready restart waits for it (None: no restart is waiting). One
/// atomic load when none waits.
pub fn postponed() -> Option<String> {
    if !IS_POSTPONED.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    POSTPONED.lock().unwrap().clone()
}

fn set_postponed(why: Option<String>) {
    IS_POSTPONED.store(why.is_some(), std::sync::atomic::Ordering::Release);
    *POSTPONED.lock().unwrap() = why;
}

/// Unsaved work the app registered (`set_unsaved`): what it is, by a key of the app's own (a
/// file path). A due restart waits while any is registered, as when `can_restart` says no.
static UNSAVED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Registers (`Some(what)`) or clears (`None`) unsaved work under `key`: an app with documents
/// calls it when one gets edits nobody saved and when they are saved or dropped, and a restart
/// for a new version then waits and asks the person (the caption's "new version ready").
pub fn set_unsaved(key: &str, what: Option<&str>) {
    let mut unsaved = UNSAVED.lock().unwrap();
    let before = unsaved.len();
    unsaved.retain(|(k, _)| k != key);
    let changed = before != unsaved.len() || what.is_some();
    if let Some(what) = what {
        unsaved.push((key.to_string(), what.to_string()));
    }
    if changed {
        publish_unsaved(&unsaved);
    }
}

/// The process's unsaved work for the machine (Unix): `$XDG_RUNTIME_DIR/makepad-unsaved/<pid>`,
/// one line per piece of work, gone when nothing is unsaved. What restarts a whole session
/// (devhub's WM restart: `makepad_app_registry::machine::unsaved_work`) reads it and waits.
fn publish_unsaved(unsaved: &[(String, String)]) {
    #[cfg(unix)]
    {
        let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) else { return };
        let dir = std::path::PathBuf::from(dir).join("makepad-unsaved");
        let file = dir.join(std::process::id().to_string());
        if unsaved.is_empty() {
            let _ = std::fs::remove_file(&file);
            return;
        }
        let text: String = unsaved.iter().map(|(_, what)| format!("{}\n", what.replace('\n', " "))).collect();
        let tmp = dir.join(format!("{}.new", std::process::id()));
        let _ = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&tmp, text)).and_then(|_| std::fs::rename(&tmp, &file));
    }
    #[cfg(not(unix))]
    let _ = unsaved;
}

/// The registered unsaved work, as a reason (None: nothing unsaved).
pub fn unsaved() -> Option<String> {
    let unsaved = UNSAVED.lock().unwrap();
    (!unsaved.is_empty()).then(|| format!("unsaved: {}", unsaved.iter().map(|(_, w)| w.as_str()).collect::<Vec<_>>().join(", ")))
}

/// How a person uses this process now, by a key of the process's own (`set_in_use`).
static IN_USE: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Registers (`Some(how)`: "an XR headset (Quest 3)") or clears (`None`) a person's use of this
/// process under `key`: a part of an app that a person uses from elsewhere (a headset streaming
/// its XR view) says so while that use lasts. A node's devhub hub reads it and puts no other work
/// on the machine meanwhile: their frames would share its CPU and GPU (`makepad_devhub`'s
/// `lease::hand`).
pub fn set_in_use(key: &str, how: Option<&str>) {
    let mut in_use = IN_USE.lock().unwrap();
    let before = in_use.clone();
    in_use.retain(|(k, _)| k != key);
    if let Some(how) = how {
        in_use.push((key.to_string(), how.to_string()));
    }
    if *in_use != before {
        publish_in_use(&in_use);
    }
}

/// The process's uses (Unix): `<dir>/<pid>`, one line per use, gone when none lasts. `<dir>` is
/// `$XDG_RUNTIME_DIR/makepad-in-use`, else `$HOME/.makepad/in-use` (a Mac has no runtime dir);
/// `makepad_app_registry::machine::in_use_dir` names the same one for its readers.
fn publish_in_use(in_use: &[(String, String)]) {
    #[cfg(unix)]
    {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(|d| std::path::PathBuf::from(d).join("makepad-in-use"));
        let Some(dir) = runtime.or_else(|| std::env::var_os("HOME").filter(|d| !d.is_empty()).map(|h| std::path::PathBuf::from(h).join(".makepad").join("in-use"))) else { return };
        let file = dir.join(std::process::id().to_string());
        if in_use.is_empty() {
            let _ = std::fs::remove_file(&file);
            return;
        }
        let text: String = in_use.iter().map(|(_, how)| format!("{}\n", how.replace('\n', " "))).collect();
        let tmp = dir.join(format!("{}.new", std::process::id()));
        let _ = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&tmp, text)).and_then(|_| std::fs::rename(&tmp, &file));
    }
    #[cfg(not(unix))]
    let _ = in_use;
}

/// The person answered "restart" to the new version: the waiting restart happens at the next
/// event without asking the app again (its state is still carried over).
pub fn restart_anyway() {
    if IS_POSTPONED.load(std::sync::atomic::Ordering::Acquire) {
        ANYWAY.store(true, std::sync::atomic::Ordering::Release);
        crate::thread::SignalToUI::set_ui_signal();
    }
}

/// At an event after a restart request: asks the app, then snapshots and restarts.
pub fn try_restart(app: &mut dyn crate::app_main::AppMain, cx: &mut Cx) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_ASK_MS: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let last = LAST_ASK_MS.load(Ordering::Relaxed);
    let anyway = ANYWAY.load(Ordering::Acquire) || requested_anyway();
    if last != 0 && now < last + 1000 && !anyway {
        return;
    }
    LAST_ASK_MS.store(now, Ordering::Relaxed);
    let asked = if anyway { Ok(()) } else { app.can_restart(cx).and_then(|()| unsaved().map_or(Ok(()), Err)) };
    match asked {
        Err(why) => {
            if last == 0 {
                crate::log!("restart postponed ({}): {}", reason(), why);
            }
            if postponed().as_deref() != Some(why.as_str()) {
                // the live session log: what follows the edit (devhub's "restart to apply" toast)
                #[cfg(relax)]
                std::relax::live_log(&format!("{{\"event\":\"restart_postponed\",\"pid\":{},\"why\":\"{}\"}}", std::process::id(), why.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " ")));
                set_postponed(Some(why));
                cx.redraw_all();
            }
        }
        Ok(()) => {
            let st = RestartState { windows: cx.restart_window_frames(), reason: reason(), app: app.restart_state(cx) };
            set_postponed(None);
            ANYWAY.store(false, Ordering::Release);
            restart_now(&st);
        }
    }
}

/// Why the restart is due (for a postponed-restart notice).
pub fn reason() -> String {
    #[cfg(relax)]
    {
        std::relax::restart_reason()
    }
    #[cfg(not(relax))]
    {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_round_trip() {
        let st = RestartState {
            windows: vec![
                (0, Vec2d { x: 10.0, y: 20.5 }, Vec2d { x: 800.0, y: 600.0 }, RestartWindowState::Normal),
                (1, Vec2d { x: 0.0, y: 0.0 }, Vec2d { x: 1920.0, y: 1080.0 }, RestartWindowState::Fullscreen),
                (2, Vec2d { x: 0.0, y: 25.0 }, Vec2d { x: 1512.0, y: 900.0 }, RestartWindowState::Maximized),
            ],
            reason: "struct `App` changed:\nits layout".to_string(),
            app: Some("a b\nc".to_string()),
        };
        assert_eq!(RestartState::from_text(&st.to_text()), Some(st));
        assert_eq!(RestartState::from_text("makepad-restart 2\n"), None, "old restart state is not restored");
    }

    #[test]
    fn a_restart_while_fullscreen_carries_the_windowed_place() {
        use crate::{event::Event, makepad_math::dvec2, window::{WindowHandle, WindowId}};
        use makepad_hal::window_state;
        use RestartWindowState::{Fullscreen, Maximized, Normal};

        let carried = |cx: &Cx, id: WindowId| {
            cx.restart_window_frames().into_iter().find(|frame| frame.0 == id.id())
                .expect("a created window has a restart frame")
        };
        let mut cx = Cx::new(Box::new(|_: &mut Cx, _: &Event| {}));
        let window = WindowHandle::new(&mut cx);
        let id = window.window_id();
        cx.windows[id].is_created = true;
        let origin = dvec2(0.0, 0.0);
        let screen = dvec2(1920.0, 1080.0);
        let position = dvec2(10.0, 20.0);
        let size = dvec2(800.0, 600.0);
        cx.hal_window_geom(id, position, size, 1.0, window_state::RESTORE);
        cx.hal_window_geom(id, origin, screen, 1.0, window_state::FULLSCREEN);
        assert_eq!(carried(&cx, id), (id.id(), position, size, Fullscreen),
            "a fullscreen window carries the last restored frame");

        cx.hal_window_geom(id, dvec2(0.0, 25.0), dvec2(1512.0, 900.0), 1.0, window_state::MAXIMIZE);
        assert_eq!(carried(&cx, id), (id.id(), position, size, Maximized),
            "a maximized window carries the same restored frame");

        let position = dvec2(30.0, 40.0);
        let size = dvec2(640.0, 480.0);
        cx.hal_window_geom(id, position, size, 1.0, window_state::RESTORE);
        assert_eq!(carried(&cx, id), (id.id(), position, size, Normal),
            "a normal window carries its current frame");

        cx.windows[id].hosted_fullscreen = true;
        cx.hal_window_geom(id, origin, screen, 1.0, window_state::RESTORE);
        assert_eq!(carried(&cx, id), (id.id(), position, size, Fullscreen),
            "a hosted fullscreen report preserves the restored frame");

        let second = WindowHandle::new(&mut cx);
        let second_id = second.window_id();
        let seeded = (second_id.id(), dvec2(5.0, 6.0), dvec2(700.0, 500.0), Fullscreen);
        cx.restart_apply_window_frames(&[seeded]);
        cx.windows[second_id].is_created = true;
        cx.hal_window_geom(second_id, origin, screen, 1.0, window_state::FULLSCREEN);
        assert_eq!(carried(&cx, second_id), seeded, "a window reopened fullscreen carries its seeded create frame");

        let position = dvec2(50.0, 60.0);
        let size = dvec2(720.0, 510.0);
        cx.hal_window_geom(second_id, position, size, 1.0, window_state::RESTORE);
        cx.hal_window_geom(second_id, origin, screen, 1.0, window_state::FULLSCREEN);
        assert_eq!(carried(&cx, second_id), (second_id.id(), position, size, Fullscreen),
            "a later restored report replaces the create frame");

        drop(second);
        let reused = WindowHandle::new(&mut cx);
        let reused_id = reused.window_id();
        cx.windows[reused_id].is_created = true;
        cx.hal_window_geom(reused_id, origin, screen, 1.0, window_state::FULLSCREEN);
        assert_eq!((cx.windows[reused_id].windowed_frame, carried(&cx, reused_id)),
            (None, (second_id.id(), origin, screen, Fullscreen)),
            "a reused window slot does not inherit the closed window's windowed frame");
    }
}

/// Named fields for `restart_state` / `restore_state`, so an edit that adds, removes or retypes a
/// field keeps every other field, and reports the ones it could not give back. Hand-written
/// hooks (what fields cannot express) add their own named entries to the same set.
#[derive(Default, Debug, Clone, PartialEq)]
pub struct RestartFields {
    pub entries: Vec<(String, String)>,
}

impl RestartFields {
    pub fn put<T: RestartValue + ?Sized>(&mut self, name: &str, value: &T) {
        self.entries.push((name.to_string(), value.to_restart()));
    }

    /// The value kept under `name`, if there is one of type `T`.
    pub fn get<T: RestartValue>(&self, name: &str) -> Option<T> {
        self.entries.iter().find(|(n, _)| n == name).and_then(|(_, v)| T::from_restart(v))
    }

    /// Restores `name` into `slot`; `false` (kept as it is) when missing or of another type.
    pub fn restore<T: RestartValue>(&self, name: &str, slot: &mut T) -> bool {
        match self.get::<T>(name) {
            Some(v) => {
                *slot = v;
                true
            }
            None => false,
        }
    }

    /// `<name length> <name><value length> <value>` records, back to back.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        for (n, v) in &self.entries {
            s.push_str(&format!("{} {}{} {}", n.len(), n, v.len(), v));
        }
        s
    }

    pub fn from_text(t: &str) -> RestartFields {
        let mut f = RestartFields::default();
        let mut rest = t;
        let take = |rest: &mut &str| -> Option<String> {
            let (len, after) = rest.split_once(' ')?;
            let len: usize = len.parse().ok()?;
            let v = after.get(..len)?.to_string();
            *rest = &after[len..];
            Some(v)
        };
        while !rest.is_empty() {
            match (take(&mut rest), take(&mut rest)) {
                (Some(n), Some(v)) => f.entries.push((n, v)),
                _ => break,
            }
        }
        f
    }
}

/// A field's value as text for a restart (`RestartFields`). The generator derives it for the
/// app's own plain types; these cover the standard ones.
pub trait RestartValue: Sized {
    fn to_restart(&self) -> String;
    fn from_restart(s: &str) -> Option<Self>;
}

macro_rules! restart_value_parse {
    ($($t:ty),*) => {$(
        impl RestartValue for $t {
            fn to_restart(&self) -> String {
                self.to_string()
            }
            fn from_restart(s: &str) -> Option<Self> {
                s.parse().ok()
            }
        }
    )*};
}
restart_value_parse!(u8, u16, u32, u64, usize, i8, i16, i32, i64, isize, f32, f64, bool, char);

impl RestartValue for String {
    fn to_restart(&self) -> String {
        self.clone()
    }
    fn from_restart(s: &str) -> Option<Self> {
        Some(s.to_string())
    }
}

impl<T: RestartValue> RestartValue for Option<T> {
    fn to_restart(&self) -> String {
        match self {
            Some(v) => format!("S{}", v.to_restart()),
            None => "N".to_string(),
        }
    }
    fn from_restart(s: &str) -> Option<Self> {
        match s.as_bytes().first() {
            Some(b'N') if s.len() == 1 => Some(None),
            Some(b'S') => T::from_restart(&s[1..]).map(Some),
            _ => None,
        }
    }
}

impl<T: RestartValue> RestartValue for Vec<T> {
    fn to_restart(&self) -> String {
        let mut f = RestartFields::default();
        for v in self {
            f.entries.push((String::new(), v.to_restart()));
        }
        f.to_text()
    }
    fn from_restart(s: &str) -> Option<Self> {
        RestartFields::from_text(s).entries.iter().map(|(_, v)| T::from_restart(v)).collect()
    }
}

#[cfg(test)]
mod fields_tests {
    use super::*;

    #[test]
    fn fields_round_trip() {
        let mut f = RestartFields::default();
        f.put("query", &"a b\nc".to_string());
        f.put("count", &7u32);
        f.put("sel", &Some(3i64));
        f.put("none", &None::<f64>);
        f.put("list", &vec!["x".to_string(), "y 2".to_string()]);
        let g = RestartFields::from_text(&f.to_text());
        assert_eq!(g.get::<String>("query").as_deref(), Some("a b\nc"));
        assert_eq!(g.get::<u32>("count"), Some(7));
        assert_eq!(g.get::<Option<i64>>("sel"), Some(Some(3)));
        assert_eq!(g.get::<Option<f64>>("none"), Some(None));
        assert_eq!(g.get::<Vec<String>>("list"), Some(vec!["x".to_string(), "y 2".to_string()]));
        // a field that changed type is not given back
        assert_eq!(g.get::<u32>("query"), None);
        let mut slot = 1u32;
        assert!(!g.restore("missing", &mut slot));
        assert_eq!(slot, 1);
    }
}

/// Called by the Splash app entrypoint after each application event.
pub fn after_event(app: &mut dyn crate::app_main::AppMain, cx: &mut Cx, event: &crate::event::Event) {
    #[cfg(relax)]
    {
        if matches!(event, crate::event::Event::Startup) {
            announce();
            if let Some(state) = restored() {
                cx.restart_apply_window_frames(&state.windows);
                if let Some(text) = &state.app { app.restore_state(cx, text); }
                restored_app(state.app.is_some());
            }
        }
        if requested() { try_restart(app, cx); }
    }
    #[cfg(not(relax))]
    let _ = (app, cx, event);
}
