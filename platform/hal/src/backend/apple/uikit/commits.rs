//! The submit thread's commits wait while the app is in the background: iOS and tvOS refuse its
//! GPU work there, and what a refused command buffer uploads is lost.

use super::lock;
use makepad_apple_sys::*;
use std::sync::{Condvar, Mutex, MutexGuard};

static COMMITS: Mutex<Commits> = Mutex::new(Commits { is_held: false, is_stopping: false, last: None });
/// notified when held commits may go out
static RELEASED: Condvar = Condvar::new();

pub struct Commits {
    is_held: bool,
    /// a submit thread is being joined, so what it holds goes out right away
    is_stopping: bool,
    last: Option<RcObjcId>,
}

/// Waits while commits are held. The caller commits `buffer` before it drops the guard.
pub fn wait_to_commit(buffer: &RcObjcId) -> MutexGuard<'static, Commits> {
    let mut commits = RELEASED.wait_while(lock(&COMMITS), |c| c.is_held && !c.is_stopping).unwrap_or_else(|e| e.into_inner());
    commits.last = Some(buffer.clone());
    commits
}

/// Commits wait from here on. Returns once Metal has scheduled the ones before, which would be
/// refused too if it only got to them in the background.
pub fn hold() {
    let last = {
        let mut commits = lock(&COMMITS);
        commits.is_held = true;
        commits.last.take()
    };
    if let Some(buffer) = last {
        // SAFETY: it's committed, and so is every command buffer before it in its queue
        let () = unsafe { msg_send![buffer.as_id(), waitUntilScheduled] };
    }
}

pub fn release() {
    lock(&COMMITS).is_held = false;
    RELEASED.notify_all();
}

pub fn set_submitter_stopping(is_stopping: bool) {
    lock(&COMMITS).is_stopping = is_stopping;
    RELEASED.notify_all();
}
