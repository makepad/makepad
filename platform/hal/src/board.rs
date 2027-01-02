//! What the HAL shows without its state: the GPU inventory and the sessions, for telemetry, remote
//! inspection and a UI thread's own questions.
//!
//! Whoever holds the state publishes here when it lets go. The numbers that move with every frame
//! are atomics ([`LiveCounts`]); a list is made again only when it changed. A reader holds a
//! list's lock while it clones an `Arc`, and a publisher that finds it taken tries again at the
//! next release: neither waits for the other, and a reader never for a submit.
use crate::buffers::EventQueue;
use crate::types::{HalInfo, Id};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Where a session stands ([`LiveCounts::state`]).
pub mod session_state {
    /// its app has not opened it yet (a domain that is still compiling)
    pub const WAITING: u32 = 0;
    pub const OPEN: u32 = 1;
    /// it takes no more commands; its close is queued
    pub const CLOSING: u32 = 2;
    /// the HAL ended it and its app has not heard so yet
    pub const ENDED: u32 = 3;
}

/// One session's numbers, as of the last release of the state.
#[derive(Debug, Default)]
pub struct LiveCounts {
    frame: AtomicU64,
    last_done: AtomicU64,
    state: AtomicU32,
    quit: AtomicBool,
    wait_ns: AtomicU64,
}

impl LiveCounts {
    /// The newest frame it submitted.
    pub fn frame(&self) -> u64 {
        self.frame.load(Ordering::Relaxed)
    }

    /// The newest of its frames that finished.
    pub fn last_done(&self) -> u64 {
        self.last_done.load(Ordering::Relaxed)
    }

    /// One of [`session_state`].
    pub fn state(&self) -> u32 {
        self.state.load(Ordering::Acquire)
    }

    /// A quit request waits for its next pump: queued, or the session ended under its app.
    pub fn quit(&self) -> bool {
        self.quit.load(Ordering::Acquire)
    }

    /// How long its calls have waited for the HAL's state, in all.
    pub fn wait_ns(&self) -> u64 {
        self.wait_ns.load(Ordering::Relaxed)
    }

    pub(crate) fn set_frames(&self, frame: u64, last_done: u64) {
        self.frame.store(frame, Ordering::Relaxed);
        self.last_done.store(last_done, Ordering::Relaxed);
    }

    pub(crate) fn set_state(&self, state: u32) {
        self.state.store(state, Ordering::Release);
    }

    pub(crate) fn set_quit(&self, quit: bool) {
        self.quit.store(quit, Ordering::Release);
    }

    pub(crate) fn waited(&self, time: std::time::Duration) {
        self.wait_ns.fetch_add(time.as_nanos() as u64, Ordering::Relaxed);
    }
}

/// A session's events on their way to its pump, which takes them without the state
/// ([`crate::session::World::publish_all`]), with the numbers its views share.
#[derive(Default)]
pub(crate) struct Published {
    queue: Mutex<EventQueue>,
    pub live: Arc<LiveCounts>,
}

impl Published {
    pub fn queue(&self) -> PublishedQueue<'_> {
        PublishedQueue { queue: crate::lock(&self.queue), live: &self.live }
    }
}

/// The queue, held: what it holds when it is let go says whether a quit is on its way.
pub(crate) struct PublishedQueue<'a> {
    queue: MutexGuard<'a, EventQueue>,
    live: &'a LiveCounts,
}

impl std::ops::Deref for PublishedQueue<'_> {
    type Target = EventQueue;
    fn deref(&self) -> &EventQueue {
        &self.queue
    }
}

impl std::ops::DerefMut for PublishedQueue<'_> {
    fn deref_mut(&mut self) -> &mut EventQueue {
        &mut self.queue
    }
}

impl Drop for PublishedQueue<'_> {
    fn drop(&mut self) {
        self.live.set_quit(self.queue.quit_queued());
    }
}

/// One window of a [`SessionView`].
#[derive(Clone, Debug)]
pub struct WindowView {
    pub id: Id,
    /// its own scale; None: the session's
    pub dpi: Option<f32>,
    pub(crate) presented: Arc<AtomicU64>,
}

impl WindowView {
    /// The newest frame shown in it, 0 before the first.
    pub fn presented_frame(&self) -> u64 {
        self.presented.load(Ordering::Relaxed)
    }
}

/// A session as the board shows it.
#[derive(Clone, Debug)]
pub struct SessionView {
    pub id: u32,
    pub parent: u32,
    pub privileged: bool,
    /// an app the domain host runs
    pub domain: bool,
    pub dpi: f32,
    /// in ascending index order
    pub windows: Arc<[WindowView]>,
    pub live: Arc<LiveCounts>,
}

impl SessionView {
    pub fn window(&self, id: Id) -> Option<&WindowView> {
        self.windows.iter().find(|w| w.id == id)
    }

    /// The newest frame shown in any of its windows.
    pub fn presented_frame(&self) -> u64 {
        self.windows.iter().map(WindowView::presented_frame).max().unwrap_or(0)
    }
}

/// See the module's text.
pub(crate) struct Board {
    /// the ready adapters, the backend's own first; empty while there is no backend
    inventory: Mutex<Arc<[HalInfo]>>,
    /// in ascending id order, the ended ones whose app has not heard so among them
    sessions: Mutex<Arc<[SessionView]>>,
}

impl Default for Board {
    fn default() -> Board {
        Board { inventory: Mutex::new(Arc::new([])), sessions: Mutex::new(Arc::new([])) }
    }
}

impl Board {
    pub fn inventory(&self) -> Arc<[HalInfo]> {
        crate::lock(&self.inventory).clone()
    }

    pub fn sessions(&self) -> Arc<[SessionView]> {
        crate::lock(&self.sessions).clone()
    }

    pub fn session(&self, id: u32) -> Option<SessionView> {
        let sessions = self.sessions();
        sessions.binary_search_by_key(&id, |s| s.id).ok().map(|i| sessions[i].clone())
    }

    /// False: a reader has the list now.
    pub fn set_inventory(&self, inventory: &Arc<[HalInfo]>) -> bool {
        put(&self.inventory, inventory)
    }

    /// False: a reader has the list now.
    pub fn set_sessions(&self, sessions: &Arc<[SessionView]>) -> bool {
        put(&self.sessions, sessions)
    }
}

#[cfg(test)]
impl Board {
    /// A reader at work.
    pub fn hold_sessions(&self) -> MutexGuard<'_, Arc<[SessionView]>> {
        crate::lock(&self.sessions)
    }
}

fn put<T: ?Sized>(slot: &Mutex<Arc<T>>, value: &Arc<T>) -> bool {
    let old = match slot.try_lock() {
        Ok(mut shown) => std::mem::replace(&mut *shown, value.clone()),
        Err(std::sync::TryLockError::Poisoned(e)) => std::mem::replace(&mut *e.into_inner(), value.clone()),
        Err(std::sync::TryLockError::WouldBlock) => return false,
    };
    // (the last user of the old list frees it, outside the lock)
    drop(old);
    true
}
