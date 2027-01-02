//! The runs of a supervised app that were replaced by a newer one (`app_boot::supervisor`).
//!
//! A replaced run's threads go on for the moment its main takes to return (`domain::end_app`). The
//! devices are the new run's from the moment the old one is retired, so the calls that reach them
//! ask here first.

use makepad_hal::Hal;
use relax_compiler::{domain, zone_alloc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// Each retired run's static block. A run's block is never used again.
static RETIRED: Mutex<Vec<u64>> = Mutex::new(Vec::new());
/// Whether there is any: until the first restart the calls below are one load.
static ANY: AtomicBool = AtomicBool::new(false);

/// The static block of the app the calling thread runs, None on a thread of the host. The block
/// alone does not tell: a native thread names the default one, the running app's, but it is in
/// no app's heap.
pub fn app_base() -> Option<u64> {
    let base = domain::current();
    (base != 0 && !zone_alloc::domain::current().is_null()).then_some(base)
}

/// The run whose static block is `base` has no device from now on.
pub fn retire(base: u64) {
    let _kept = zone_alloc::kept();
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push(base);
    ANY.store(true, Ordering::Release);
}

/// Closes the session of app `id` and never waits: nothing calls into the app from here on. Its code
/// and memory stay until an audio callback under way has returned. One that never does ends with the
/// app's code (`domain::end_app`), which so must not wait for the session.
pub fn close_session(id: u32) {
    let _kept = zone_alloc::kept();
    let hold = domain::hold(id, "its audio callback");
    // (a reported crash or exit has closed it already, and its callback may still be under way)
    let _ = Hal::global().begin_close(id);
    if Hal::global().retired(id) { return; }
    // (without the thread the app's memory stays: the callback may still be in there)
    let hold = std::mem::ManuallyDrop::new(hold);
    let spawned = std::thread::Builder::new().name("session-close".into()).spawn(move || {
        let _kept = zone_alloc::kept();
        Hal::global().wait_retired(id);
        drop(std::mem::ManuallyDrop::into_inner(hold));
    });
    if let Err(e) = spawned { eprintln!("[app] session {id}: no thread for its close ({e})"); }
}

/// Whether the calling thread runs a retired app.
pub fn is_retired() -> bool {
    ANY.load(Ordering::Acquire)
        && app_base().is_some_and(|base| RETIRED.lock().unwrap_or_else(|e| e.into_inner()).contains(&base))
}
