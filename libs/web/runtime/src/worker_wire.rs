//! Dedicated worker messages use the common structured clone graph. Shared buffers
//! are cluster-checked when writing and reading the graph, including nested views.
use crate::structured_wire::{deserialize_wire, serialize_for_worker, WirePayload};
use crate::WakeFn;
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

pub(crate) struct WorkerPayload {
    pub wire: WirePayload,
}

/// What a document sends its worker.
pub(crate) enum MainToWorker {
    Connect {
        port: std::sync::Arc<crate::messaging_js::PortEndpoint>,
        client: std::sync::Weak<crate::worker_js::WorkerLink>,
    },
    Message(WorkerPayload),
    SetJitEnabled(bool),
    Terminate,
}

/// What a worker sends its document.
pub(crate) enum WorkerToMain {
    Message(WorkerPayload),
    /// Fetch, parse and shared connection failures fire a plain event.
    ConnectionFailed,
    /// A refusal while fetching the worker's initial module graph with the outside settings.
    PolicyViolation {
        policy: std::sync::Arc<crate::csp::Policy>,
        url: Box<makepad_web_net::Url>,
        redirected_to: Option<Box<makepad_web_net::Url>>,
    },
    /// An uncaught exception in a dedicated worker.
    Error { message: String, filename: String, lineno: u32, colno: u32 },
    Console { level: u8, message: String },
    /// The worker closed itself or its script failed to load; its thread is ending.
    Closed,
}

/// A queue one thread fills and another drains, with a wakeup that needs no item.
pub(crate) struct Mailbox<T> {
    inner: Mutex<(VecDeque<T>, bool)>,
    ready: Condvar,
}

impl<T> Default for Mailbox<T> {
    fn default() -> Self { Self { inner: Mutex::new((VecDeque::new(), false)), ready: Condvar::new() } }
}

impl<T> Mailbox<T> {
    fn lock(&self) -> MutexGuard<'_, (VecDeque<T>, bool)> { self.inner.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Queues `item`; the queue's new length.
    pub fn push(&self, item: T) -> usize {
        let mut g = self.lock();
        g.0.push_back(item);
        self.ready.notify_all();
        g.0.len()
    }

    pub fn pop(&self) -> Option<T> {
        let mut g = self.lock();
        let item = g.0.pop_front();
        if item.is_some() { self.ready.notify_all(); }
        item
    }

    pub fn is_empty(&self) -> bool { self.lock().0.is_empty() }

    /// Drops the queued items that `keep` refuses.
    pub fn retain(&self, keep: impl FnMut(&T) -> bool) {
        self.lock().0.retain(keep);
        self.ready.notify_all();
    }

    pub fn clear(&self) {
        self.lock().0.clear();
        self.ready.notify_all();
    }

    /// Wakes a `wait` without an item: a fetch answer, a port message or a timer.
    pub fn notify(&self) {
        self.lock().1 = true;
        self.ready.notify_all();
    }

    /// Waits for an item or a `notify`, at most `timeout` (`None`: until one comes).
    pub fn wait(&self, timeout: Option<Duration>) {
        let mut g = self.lock();
        if g.0.is_empty() && !g.1 {
            g = match timeout {
                Some(t) => self.ready.wait_timeout(g, t).unwrap_or_else(|e| e.into_inner()).0,
                None => self.ready.wait(g).unwrap_or_else(|e| e.into_inner()),
            };
        }
        g.1 = false;
    }

    /// Back-pressure for a producer that may block (a worker thread): waits while `max` items
    /// are queued, until the consumer drains or `stop` is set. Nothing is dropped.
    pub fn wait_room(&self, max: usize, stop: &AtomicBool) {
        let mut g = self.lock();
        while g.0.len() >= max && !stop.load(Ordering::Acquire) {
            g = self.ready.wait_timeout(g, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

pub(crate) fn serialize(cx: &mut JsContext, value: JsValue, transfer: Vec<JsValue>, allow_shared: bool) -> JsResult<WorkerPayload> {
    // Getters may drop the last script reference and collect during this send.
    // Keep the worker's shared wrappers alive for exactly the serialization turn.
    let mark = cx.root_mark();
    for buffer in cx.vm.shared_buffers() { cx.root(JsValue::from_obj(buffer)); }
    let wire = serialize_for_worker(cx, value, &transfer, allow_shared);
    cx.root_reset(mark);
    Ok(WorkerPayload { wire: wire? })
}

pub(crate) fn deserialize(cx: &mut JsContext, payload: WorkerPayload) -> JsResult<(JsValue, Vec<JsValue>)> {
    deserialize_wire(cx, payload.wire)
}

/// Calls `wake` if there is one.
pub(crate) fn wake(w: &Option<WakeFn>) {
    if let Some(w) = w { w(); }
}
