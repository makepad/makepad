use super::shell::{lock, Shared};
use super::state::FrameHelpers;
use super::xr::sys::ModuleLoader;
use std::ffi::c_void;
use std::time::Duration;

type GetManagerFn = unsafe extern "C" fn() -> *mut c_void;
type CreateSessionFn = unsafe extern "C" fn(*mut c_void, *const i32, usize, i64) -> *mut c_void;
type SetThreadsFn = unsafe extern "C" fn(*mut c_void, *const i32, usize) -> i32;
type UpdateTargetFn = unsafe extern "C" fn(*mut c_void, i64) -> i32;
type ReportActualFn = unsafe extern "C" fn(*mut c_void, i64) -> i32;
type CloseSessionFn = unsafe extern "C" fn(*mut c_void);

unsafe extern "C" {
    fn gettid() -> i32;
}

const CLOCK_THREAD_CPUTIME_ID: i32 = 3;

static FRAME_HELPERS: FrameHelpers = FrameHelpers::new();

/// Held by a thread that works on each frame besides the one that draws (the GLES render thread). While it is
/// held, the drawing thread's session hints for this thread too and counts its CPU time into the frame's.
pub(crate) struct FrameHelper(i32);

impl FrameHelper {
    pub(crate) fn register() -> Self {
        unsafe extern "C" {
            fn pthread_self() -> std::ffi::c_long;
            fn pthread_getcpuclockid(thread: std::ffi::c_long, clock: *mut i32) -> i32;
        }
        // SAFETY: gettid takes nothing; pthread_self is this running thread and `clock` a live local.
        let thread = unsafe { gettid() };
        let mut clock = 0;
        if unsafe { pthread_getcpuclockid(pthread_self(), &mut clock) } == 0 {
            FRAME_HELPERS.add(thread, clock);
        }
        Self(thread)
    }
}

impl Drop for FrameHelper {
    fn drop(&mut self) {
        FRAME_HELPERS.remove(self.0);
    }
}

/// A performance hint session (ADPF, API 33+) for the thread that draws and its frame helpers. Each cycle that
/// drew a frame reports their CPU time against the time a frame has, so Android can raise clocks or move the
/// threads to bigger cores in time.
pub struct PerformanceHint {
    manager: *mut c_void,
    session: *mut c_void,
    create_session: CreateSessionFn,
    /// API 34+. Before it a session keeps the threads it was made with.
    set_threads: Option<SetThreadsFn>,
    update_target: UpdateTargetFn,
    report_actual: ReportActualFn,
    close_session: CloseSessionFn,
    _lib: ModuleLoader,
    target: Duration,
    cycle_start: Option<Duration>,
    beat: Option<(u64, Duration)>,
    thread: i32,
    /// The frame helpers the session covers, and the `FRAME_HELPERS` changes they were read at.
    helpers: Vec<(i32, i32)>,
    helper_changes: u32,
}

impl PerformanceHint {
    /// Returns `None` below API 33, and on devices that don't support performance hints.
    pub fn for_this_thread(beat_period: Duration) -> Option<Self> {
        // SAFETY: gettid takes nothing and cannot fail.
        let thread = unsafe { gettid() };
        let lib = ModuleLoader::load("libandroid.so").ok()?;
        let get_manager: GetManagerFn = lib.get_symbol("APerformanceHint_getManager").ok()?;
        let create_session: CreateSessionFn = lib.get_symbol("APerformanceHint_createSession").ok()?;
        let update_target = lib.get_symbol("APerformanceHint_updateTargetWorkDuration").ok()?;
        let report_actual = lib.get_symbol("APerformanceHint_reportActualWorkDuration").ok()?;
        let close_session = lib.get_symbol("APerformanceHint_closeSession").ok()?;
        let set_threads = lib.get_symbol("APerformanceHint_setThreads").ok();
        // SAFETY: each symbol has the NDK's prototype (android/performance_hint.h) and `lib` keeps it loaded;
        // the manager is checked for null, and the one thread id is read during the call only.
        let manager = unsafe { get_manager() };
        if manager.is_null() {
            return None;
        }
        let session = unsafe { create_session(manager, &thread, 1, beat_period.as_nanos() as i64) };
        if session.is_null() {
            return None;
        }
        let mut hint = Self {
            manager,
            session,
            create_session,
            set_threads,
            update_target,
            report_actual,
            close_session,
            _lib: lib,
            target: beat_period,
            cycle_start: None,
            beat: None,
            thread,
            helpers: Vec::new(),
            helper_changes: 0,
        };
        hint.update_helpers();
        Some(hint)
    }

    /// Puts the frame helpers there are now on the session. Where the system takes no such list, the session
    /// stays as it is and only this thread's time counts.
    fn update_helpers(&mut self) {
        let (changes, helpers) = FRAME_HELPERS.list();
        self.helper_changes = changes;
        if helpers == self.helpers {
            return;
        }
        let threads: Vec<i32> = std::iter::once(self.thread).chain(helpers.iter().map(|&(thread, _)| thread)).collect();
        // SAFETY: `session` is live and `manager` non-null; `threads` is read during each call only; the old
        // session is closed once, after the new one took its place.
        let set = self.set_threads.is_some_and(|set_threads| unsafe { set_threads(self.session, threads.as_ptr(), threads.len()) } == 0) || {
            // a session that can't change its threads makes way for a new one
            let session = unsafe { (self.create_session)(self.manager, threads.as_ptr(), threads.len(), self.target.as_nanos() as i64) };
            if !session.is_null() {
                unsafe { (self.close_session)(std::mem::replace(&mut self.session, session)) };
            }
            !session.is_null()
        };
        self.helpers = if set { helpers } else { Vec::new() };
        // another set of threads is counted from here on, so their time before now is no part of the next cycle
        self.cycle_start = None;
    }

    /// Called at the start of each loop turn. After one that begins with nothing to draw, or while the app is
    /// paused, the next frame's cycle starts at its own beat, so nothing from before that beat counts.
    pub fn start_turn(&mut self, idle: bool) {
        if FRAME_HELPERS.changes() != self.helper_changes {
            self.update_helpers();
        }
        if idle || !lock(&Shared::global().state).active {
            self.cycle_start = None;
        }
    }

    /// Called on each beat, before its drawing, with the app's `repaint_id`.
    pub fn start_frame(&mut self, repaint_id: u64, display_paced: bool) {
        // a frame paced by the display has its frame interval, which a switch to 120 Hz halves
        if display_paced {
            let refresh = lock(&Shared::global().state).refresh as f64;
            if let Ok(target) = Duration::try_from_secs_f64(1.0 / refresh) {
                if target.abs_diff(self.target) > self.target / 20 {
                    self.target = target;
                    unsafe { (self.update_target)(self.session, target.as_nanos() as i64) };
                }
            }
        }
        self.beat = self.cycle_start.or_else(|| self.cpu_time()).map(|cycle_start| (repaint_id, cycle_start));
    }

    /// Called instead of `start_frame` for a beat whose frame isn't reported, so its work never counts toward
    /// a later frame.
    pub fn skip_frame(&mut self) {
        self.cycle_start = None;
    }

    /// Called at the end of each loop turn. Once a frame went out to the GPU, reports its cycle's CPU time.
    pub fn finish_frame(&mut self, repaint_id: u64) {
        let Some((beat_repaint_id, cycle_start)) = self.beat.take() else { return };
        // a helper that ended took its clock along: this cycle has no measure, and the next starts at its own beat
        let Some(now) = self.cpu_time() else {
            self.cycle_start = None;
            return;
        };
        // a beat that painted nothing (video polling, shader compiles) drew no frame
        if repaint_id != beat_repaint_id {
            let work = now.saturating_sub(cycle_start);
            unsafe { (self.report_actual)(self.session, work.as_nanos().max(1) as i64) };
        }
        // The events handled until the next beat compete for its frame, so the whole cycle counts.
        self.cycle_start = Some(now);
    }

    /// The CPU time of the session's threads, which leaves out any time they spent blocked, like waiting on a
    /// free buffer. `None` when a helper's clock is gone: its thread ended, and the next turn takes it off.
    fn cpu_time(&self) -> Option<Duration> {
        self.helpers.iter().try_fold(thread_cpu_time(CLOCK_THREAD_CPUTIME_ID)?, |total, &(_, clock)| Some(total + thread_cpu_time(clock)?))
    }
}

impl Drop for PerformanceHint {
    fn drop(&mut self) {
        unsafe { (self.close_session)(self.session) };
    }
}

/// The CPU time of the thread `clock` is of; `None` when there is no such clock (any more).
fn thread_cpu_time(clock: i32) -> Option<Duration> {
    #[repr(C)]
    struct Timespec {
        tv_sec: std::ffi::c_long,
        tv_nsec: std::ffi::c_long,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
    }
    let mut time = Timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `time` is a live local; the clock of a thread that ended is an error return, not undefined.
    (unsafe { clock_gettime(clock, &mut time) } == 0).then(|| Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
}
