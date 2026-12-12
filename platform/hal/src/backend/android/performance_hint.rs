use super::shell::{lock, Shared};
use super::xr::sys::ModuleLoader;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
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

/// The threads that do the rest of each frame's work for the one that draws (GLES' render thread),
/// by thread id and CPU clock. `FRAME_HELPER_CHANGES` counts the changes.
static FRAME_HELPERS: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());
static FRAME_HELPER_CHANGES: AtomicU32 = AtomicU32::new(0);

/// Puts the calling thread in the drawing thread's performance hint session for as long as it's kept.
pub(crate) struct FrameHelper(i32);

impl FrameHelper {
    pub(crate) fn register() -> Self {
        unsafe extern "C" {
            fn pthread_self() -> std::ffi::c_long;
            fn pthread_getcpuclockid(thread: std::ffi::c_long, clock: *mut i32) -> i32;
        }
        let thread = unsafe { gettid() };
        let mut clock = 0;
        if unsafe { pthread_getcpuclockid(pthread_self(), &mut clock) } == 0 {
            let mut helpers = lock(&FRAME_HELPERS);
            helpers.push((thread, clock));
            FRAME_HELPER_CHANGES.fetch_add(1, Ordering::Release);
        }
        Self(thread)
    }
}

impl Drop for FrameHelper {
    fn drop(&mut self) {
        let mut helpers = lock(&FRAME_HELPERS);
        helpers.retain(|&(thread, _)| thread != self.0);
        FRAME_HELPER_CHANGES.fetch_add(1, Ordering::Release);
    }
}

/// The frame helpers now, and the change count they're from.
fn frame_helpers() -> (u32, Vec<(i32, i32)>) {
    let helpers = lock(&FRAME_HELPERS);
    (FRAME_HELPER_CHANGES.load(Ordering::Acquire), helpers.clone())
}

fn session_threads(thread: i32, helpers: &[(i32, i32)]) -> Vec<i32> {
    std::iter::once(thread).chain(helpers.iter().map(|&(helper, _)| helper)).collect()
}

/// A performance hint session (ADPF, API 33+) for the thread that draws and its frame helpers. Each cycle that drew a
/// frame reports their CPU time against the time a frame has, so Android can raise clocks or move them to bigger cores in time.
pub struct PerformanceHint {
    manager: *mut c_void,
    session: *mut c_void,
    create_session: CreateSessionFn,
    set_threads: Option<SetThreadsFn>,
    update_target: UpdateTargetFn,
    report_actual: ReportActualFn,
    close_session: CloseSessionFn,
    _lib: ModuleLoader,
    target: Duration,
    cycle_start: Option<Duration>,
    beat: Option<(u64, Duration)>,
    thread: i32,
    helpers: Vec<(i32, i32)>,
    helper_changes: u32,
}

impl PerformanceHint {
    /// Returns `None` below API 33, and on devices that don't support performance hints.
    pub fn for_this_thread(beat_period: Duration) -> Option<Self> {
        let lib = ModuleLoader::load("libandroid.so").ok()?;
        let get_manager: GetManagerFn = lib.get_symbol("APerformanceHint_getManager").ok()?;
        let create_session: CreateSessionFn = lib.get_symbol("APerformanceHint_createSession").ok()?;
        let update_target = lib.get_symbol("APerformanceHint_updateTargetWorkDuration").ok()?;
        let report_actual = lib.get_symbol("APerformanceHint_reportActualWorkDuration").ok()?;
        let close_session = lib.get_symbol("APerformanceHint_closeSession").ok()?;
        // API 34+
        let set_threads = lib.get_symbol("APerformanceHint_setThreads").ok();
        let manager = unsafe { get_manager() };
        if manager.is_null() {
            return None;
        }
        let thread = unsafe { gettid() };
        let (helper_changes, helpers) = frame_helpers();
        let threads = session_threads(thread, &helpers);
        let session = unsafe { create_session(manager, threads.as_ptr(), threads.len(), beat_period.as_nanos() as i64) };
        if session.is_null() {
            return None;
        }
        Some(Self {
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
            helpers,
            helper_changes,
        })
    }

    /// Called at the start of each loop turn. After one that begins with nothing to draw, or while the app is
    /// paused, the next frame's cycle starts at its own beat, so nothing from before that beat counts.
    pub fn start_turn(&mut self, idle: bool) {
        if FRAME_HELPER_CHANGES.load(Ordering::Acquire) != self.helper_changes {
            self.update_helpers();
        }
        if idle || !lock(&Shared::global().state).active {
            self.cycle_start = None;
        }
    }

    /// Moves the session to the frame helpers there are now.
    fn update_helpers(&mut self) {
        let (changes, helpers) = frame_helpers();
        let threads = session_threads(self.thread, &helpers);
        match self.set_threads {
            Some(set_threads) => unsafe { set_threads(self.session, threads.as_ptr(), threads.len()); },
            // API 33 can't change a session's threads, so a new session takes over
            None => {
                let session = unsafe { (self.create_session)(self.manager, threads.as_ptr(), threads.len(), self.target.as_nanos() as i64) };
                if !session.is_null() {
                    unsafe { (self.close_session)(self.session) };
                    self.session = session;
                }
            }
        }
        self.helper_changes = changes;
        self.helpers = helpers;
        // the cycle's start counted the old threads
        self.cycle_start = None;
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
        self.beat = Some((repaint_id, self.cycle_start.unwrap_or_else(|| self.cpu_time())));
    }

    /// Called instead of `start_frame` for a beat whose frame isn't reported, so its work never counts toward
    /// a later frame.
    pub fn skip_frame(&mut self) {
        self.cycle_start = None;
    }

    /// Called at the end of each loop turn. Once a frame went out to the GPU, reports its cycle's CPU time.
    pub fn finish_frame(&mut self, repaint_id: u64) {
        let Some((beat_repaint_id, cycle_start)) = self.beat.take() else { return };
        let now = self.cpu_time();
        // a beat that painted nothing (video polling, shader compiles) drew no frame
        if repaint_id != beat_repaint_id {
            let work = now.saturating_sub(cycle_start);
            unsafe { (self.report_actual)(self.session, work.as_nanos().max(1) as i64) };
        }
        // The events handled until the next beat compete for its frame, so the whole cycle counts.
        self.cycle_start = Some(now);
    }

    /// The session's threads' CPU time, which leaves out any time they spent blocked, like waiting on a free
    /// buffer. A frame's work passes from the drawing thread to its helpers, so their times add up.
    fn cpu_time(&self) -> Duration {
        self.helpers.iter().map(|&(_, clock)| cpu_time(clock)).sum::<Duration>() + cpu_time(CLOCK_THREAD_CPUTIME_ID)
    }
}

impl Drop for PerformanceHint {
    fn drop(&mut self) {
        unsafe { (self.close_session)(self.session) };
    }
}

/// The CPU time on a thread's CPU clock.
fn cpu_time(clock: i32) -> Duration {
    #[repr(C)]
    struct Timespec {
        tv_sec: std::ffi::c_long,
        tv_nsec: std::ffi::c_long,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
    }
    let mut time = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(clock, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}
