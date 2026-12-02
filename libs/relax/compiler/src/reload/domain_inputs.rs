//! The watcher's inputs as domains load and unload, and patch wake-ups.

use super::*;

pub(super) static RESTART_REASON: relax_session::sync::Mutex<String> = relax_session::sync::Mutex::new(String::new());

/// When the edit that asked for the restart was saved (unix ms): the restarted run's report
/// measures save -> back on screen from it (RELAX_RESTART_T0).
pub(super) static RESTART_SAVED_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(super) static DOMAIN_RESTORED: relax_session::sync::Mutex<Option<String>> = relax_session::sync::Mutex::new(None);

pub(super) static DOMAIN_LOADING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) static DOMAIN_INPUTS: relax_session::sync::Mutex<Option<Inputs>> = relax_session::sync::Mutex::new(None);

/// What the watcher watches, also readable while it waits for a live test verdict: its reload
/// inputs and the program's own source files loaded so far (`input_paths`, inspect `inputs`).
/// Read without the owner: asked for the loaded files, an `inputs` waited behind the program's
/// requests (a large app's first edit on a cold start: 0.5 s of its ship, at the first frames, 11-04).
pub(super) struct WatchView {
    pub(super) inputs: std::sync::Arc<Inputs>,
    pub(super) loaded: std::sync::Arc<Vec<String>>,
}

pub(super) static WATCH_INPUTS: relax_session::sync::Mutex<Option<WatchView>> = relax_session::sync::Mutex::new(None);

/// Told when the watcher's inputs are set, or when it ends without them ([`WATCH_GONE`]).
pub(super) static WATCH_READY: relax_session::sync::Condvar = relax_session::sync::Condvar::new();

/// The live session's watcher could not start, or ended: nothing waits for its inputs.
pub(super) static WATCH_GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) type WatchFile = (String, u32, Option<(std::time::SystemTime, u64)>);

pub(super) fn set_watch_inputs(inputs: &Inputs, files: &[WatchFile]) {
    let inputs = crate::zone_alloc::kept_with(|| std::sync::Arc::new(inputs.clone()));
    *WATCH_INPUTS.lock().unwrap_or_else(|e| e.into_inner()) = Some(WatchView { inputs, loaded: loaded_of(files) });
    WATCH_READY.notify_all();
}

/// The watcher's files changed which of them the program loaded (a rewatch, a patch).
pub(super) fn set_watch_loaded(files: &[WatchFile]) {
    let loaded = loaded_of(files);
    if let Some(v) = WATCH_INPUTS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { v.loaded = loaded; }
}

pub(super) fn loaded_of(files: &[WatchFile]) -> std::sync::Arc<Vec<String>> {
    crate::zone_alloc::kept_with(|| std::sync::Arc::new(files.iter().filter(|f| f.1 != u32::MAX).map(|f| f.0.clone()).collect()))
}

/// `inputs`' answer while the host waits for a fix ([`input_paths`]): its first word is what
/// devhub reads ("held"), the rest what the person does.
pub const HELD_NO_RUN: &str = "held: no run: the last one did not compile; the next save or `session relaunch` starts the next one";

/// The host starts to wait for a fix (its build failed before the app started, or a run failed
/// its app check): an `inputs` request waiting for a watcher answers now ([`HELD_NO_RUN`]).
pub fn inputs_wake() {
    let _g = WATCH_INPUTS.lock().unwrap_or_else(|e| e.into_inner());
    WATCH_READY.notify_all();
}

pub(super) fn watch_gone() {
    {
        let _g = WATCH_INPUTS.lock().unwrap_or_else(|e| e.into_inner());
        WATCH_GONE.store(true, std::sync::atomic::Ordering::Release);
        WATCH_READY.notify_all();
    }
    // a module_stream_settled waiter: no watcher will settle its stream now
    let _s = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
    STREAMS_SETTLED.notify_all();
}

pub(super) static DOMAIN_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// End native callbacks into the outgoing domain before its static block can be reclaimed.
pub fn domain_stopping(id: u32) {
    if crate::run::app_domain() != Some(id) { return; }
    DOMAIN_LOADING.store(true, std::sync::atomic::Ordering::Release);
    *PATCH_WAKER.lock().unwrap_or_else(|e| e.into_inner()) = None;
    RESTART_SUPPORTED.store(false, std::sync::atomic::Ordering::SeqCst);
    RESTART_REQUESTED.store(false, std::sync::atomic::Ordering::SeqCst);
    RESTART_ANYWAY.store(false, std::sync::atomic::Ordering::SeqCst);
}

// the first domain of a restarted run gets the state the previous run left
// (RELAX_RESTORE, read once: run_end::run_input)
pub(super) static FIRST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub(crate) fn domain_loaded(inputs: Option<Inputs>) {
    // this run loads the sources as they are: no edit waits for a restart any more
    SOURCES_WAIT.store(false, Ordering::Release);
    clear_restart_pending();
    let mut restored = None;
    if FIRST.swap(false, std::sync::atomic::Ordering::AcqRel) {
        if let Some(path) = crate::run_end::run_input("RELAX_RESTORE") {
            let _k = crate::zone_alloc::kept();
            restored = std::fs::read_to_string(&path).ok();
            let _ = std::fs::remove_file(&path);
        }
    }
    *DOMAIN_RESTORED.lock().unwrap_or_else(|e| e.into_inner()) = restored;
    *DOMAIN_INPUTS.lock().unwrap_or_else(|e| e.into_inner()) = inputs;
    {
        let mut p = PATCHED.lock().unwrap_or_else(|e| e.into_inner());
        p.files.clear();
        p.items.clear();
    }
    DOMAIN_REVISION.fetch_add(1, std::sync::atomic::Ordering::Release);
    DOMAIN_LOADING.store(false, std::sync::atomic::Ordering::Release);
    watch_events::kick();
}

/// The live watcher looks now (it sleeps on file events while nothing else is in flight).
pub(crate) fn watch_kick() {
    watch_events::kick();
}

/// An embedder wrote sources the watcher cannot hear (files of a mounted store's edits folder: a
/// JIT host's devhub push): the live watcher looks now.
pub fn sources_changed() {
    watch_events::kick();
}

pub extern "C" fn __relax_live_edit_enabled() -> bool {
    crate::jit::host_boundary("__relax_live_edit_enabled", move || {
        crate::layout::LIVE_SESSION.load(std::sync::atomic::Ordering::Relaxed)
    })
}

/// A WM dock app's watcher gate. A dock app runs from a machine's synced checkout of landed work
/// (`RELAX_DOCK_REVISION` names its `FLEET-REVISION.txt`, which only devhub's sync writes,
/// after it moved the files): a change of its sources is applied (patched, or the app restarts
/// with its state) only in the watch round that follows a new revision. Anything else that
/// writes into that tree -- a lane's build or checkout there, a hand edit -- never reaches the
/// running app: it keeps the synced code and the change waits for the next sync.
pub(crate) struct DockGate {
    pub(super) revision: std::path::PathBuf,
    pub(super) applied: String,
    pub(super) warned: bool,
    /// how long files seen before their revision are given to be a sync's (`held`)
    pub(super) grace: std::time::Duration,
}

impl DockGate {
    pub(crate) fn from_env() -> Option<DockGate> {
        Some(DockGate::new(std::path::PathBuf::from(std::env::var_os("RELAX_DOCK_REVISION").filter(|p| !p.is_empty())?)))
    }

    /// The gate of a checkout whose revision file is `revision`, open for what it says now.
    pub(crate) fn new(revision: std::path::PathBuf) -> DockGate {
        let applied = std::fs::read_to_string(&revision).unwrap_or_default();
        DockGate { revision, applied, warned: false, grace: std::time::Duration::from_secs(10) }
    }

    /// The checkout's revision moved since the last applied one (taken now): this round applies.
    pub(crate) fn synced(&mut self) -> bool {
        let now = std::fs::read_to_string(&self.revision).unwrap_or_default();
        if now.is_empty() || now == self.applied {
            return false;
        }
        self.applied = now;
        self.warned = false;
        true
    }

    /// Files changed outside a sync: reported once per revision, not applied. A sync writes
    /// the files first and its revision last, so files seen before their revision are given
    /// that long to be a sync's: true when the revision moved (the next watch round, due at once,
    /// applies them).
    pub(crate) fn held<'a>(&mut self, paths: impl Iterator<Item = &'a str>) -> bool {
        if self.warned {
            return false;
        }
        let until = std::time::Instant::now() + self.grace;
        while std::time::Instant::now() < until {
            let now = std::fs::read_to_string(&self.revision).unwrap_or_default();
            if !now.is_empty() && now != self.applied {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        self.warned = true;
        let paths: Vec<&str> = paths.take(3).collect();
        let message = format!("dock app: {} changed outside a devhub sync of landed work; not applied: the app keeps running the synced code", paths.join(", "));
        eprintln!("relax live: {message}");
        live_log(&format!("{{\"event\":\"dock_held\",\"message\":{}}}", json_str(&message)));
        false
    }
}

/// The program's wake for its event loop (std::relax::on_patch): called from the watcher
/// thread after a patch is installed, off the unit, so an idle app polls the new
/// generation at once instead of at its next idle tick.
pub(super) static PATCH_WAKER: relax_session::sync::Mutex<Option<(crate::domain::Callback, extern "C" fn())>> = relax_session::sync::Mutex::new(None);

pub extern "C" fn __relax_on_patch(f: usize) {
    crate::jit::host_boundary("__relax_on_patch", move || {
        let wake = if f == 0 { None } else { crate::domain::callback().map(|scope| (scope, unsafe { std::mem::transmute(f) })) };
        *PATCH_WAKER.lock().unwrap_or_else(|e| e.into_inner()) = wake;
    })
}

pub(super) fn wake_program() {
    let wake = *PATCH_WAKER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((scope, wake)) = wake { let _ = scope.call(|| wake()); }
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&RESTART_REASON, relax_session::sync::Mutex::new(String::new()));
    reset(&RESTART_SAVED_MS, std::sync::atomic::AtomicU64::new(0));
    reset(&DOMAIN_RESTORED, relax_session::sync::Mutex::new(None));
    reset(&DOMAIN_LOADING, std::sync::atomic::AtomicBool::new(false));
    reset(&DOMAIN_INPUTS, relax_session::sync::Mutex::new(None));
    reset(&WATCH_INPUTS, relax_session::sync::Mutex::new(None));
    reset(&WATCH_GONE, std::sync::atomic::AtomicBool::new(false));
    reset(&FIRST, std::sync::atomic::AtomicBool::new(true));
    reset(&PATCH_WAKER, relax_session::sync::Mutex::new(None));
}
