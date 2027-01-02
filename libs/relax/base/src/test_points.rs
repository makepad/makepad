//! Named places in the runtime where a test holds a thread (`test_point!`), so that it chooses the
//! order of an edit, a callback, a run's end and a build instead of racing for it. From `begin` on
//! the heaps and static blocks of ended runs are poisoned as well: they stay reserved, no access to
//! them works, and no later run gets their addresses.
//!
//! Compiled into this crate's own tests and, by the feature `test-points`, the tests of
//! relax-compiler (a dev-dependency). In any other build `test_point!` expands to nothing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// What a freed record is filled with.
pub const POISON: u8 = 0xDE;

/// How long a test waits for a thread, and a held thread for its release. No test's order depends
/// on it: it turns a hang into a failure.
const PATIENCE: Duration = Duration::from_secs(60);

thread_local! {
    static NO_WORKERS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with every pool worker its thread asks for refused, idle ones included, as the OS
/// refuses threads under a limit.
pub fn without_workers<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) { NO_WORKERS.set(self.0); }
    }
    let _reset = Reset(NO_WORKERS.replace(true));
    f()
}

pub(crate) fn workers_refused() -> bool { NO_WORKERS.get() }

static ON: AtomicBool = AtomicBool::new(false);
static CHANGED: Condvar = Condvar::new();
static POINTS: Mutex<Points> = Mutex::new(Points { holds: Vec::new(), seen: Vec::new(), next: 0 });

struct Points {
    holds: Vec<Armed>,
    seen: Vec<(&'static str, usize)>,
    next: u64,
}

struct Armed {
    id: u64,
    point: &'static str,
    /// None: whichever thread comes first
    thread: Option<ThreadId>,
    arrived: bool,
}

fn points() -> MutexGuard<'static, Points> {
    POINTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Turns the points and the poisoning on, for the rest of the process.
pub fn begin() {
    ON.store(true, Ordering::Release);
}

pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

/// How often threads came to `point` since `begin`.
pub fn seen(point: &str) -> usize {
    points().seen.iter().find(|s| s.0 == point).map_or(0, |s| s.1)
}

/// A place where the next thread to come stops, until this is released or dropped.
pub struct Hold {
    id: u64,
    point: &'static str,
}

/// Holds the next thread that comes to `point`; with `thread`, only that one.
pub fn hold(point: &'static str, thread: Option<ThreadId>) -> Hold {
    assert!(on(), "test_points::begin comes first");
    let mut p = points();
    p.next += 1;
    let id = p.next;
    p.holds.push(Armed { id, point, thread, arrived: false });
    Hold { id, point }
}

impl Hold {
    /// Until the thread is there.
    pub fn wait(&self) {
        let end = Instant::now() + PATIENCE;
        let mut p = points();
        while !p.holds.iter().any(|h| h.id == self.id && h.arrived) {
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no thread came to the test point `{}`", self.point);
            p = CHANGED.wait_timeout(p, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Lets the thread go on.
    pub fn release(self) {}
}

impl Drop for Hold {
    fn drop(&mut self) {
        points().holds.retain(|h| h.id != self.id);
        CHANGED.notify_all();
    }
}

/// `test_point!`'s call. The caller holds no lock another thread needs to get to its own point.
pub fn reach(point: &'static str) {
    if !on() { return; }
    let mut p = points();
    match p.seen.iter_mut().find(|s| s.0 == point) {
        Some(s) => s.1 += 1,
        None => p.seen.push((point, 1)),
    }
    let Some(h) = p.holds.iter_mut().find(|h| h.point == point && !h.arrived && h.thread.is_none_or(|t| t == std::thread::current().id())) else { return };
    h.arrived = true;
    let id = h.id;
    CHANGED.notify_all();
    let end = Instant::now() + PATIENCE;
    while p.holds.iter().any(|h| h.id == id) {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            // (a panic here would unwind the runtime, which may take it for the app's)
            eprintln!("the thread at the test point `{point}` was never released");
            std::process::abort();
        }
        p = CHANGED.wait_timeout(p, left).unwrap_or_else(|e| e.into_inner()).0;
    }
}
