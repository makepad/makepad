//! What crosses between a document and its dedicated workers: messages built on the structured
//! clone IR (`WirePayload`), the shared memory of `SharedArrayBuffer`s, and the two mailboxes a
//! worker's threads talk through.
//!
//! A `SharedArrayBuffer` is not copied: its `Arc<SharedBlock>` travels beside the payload, and
//! the receiving realm gets a buffer over the same memory. The structured clone writer treats a
//! shared buffer as an `ArrayBuffer`, so for the length of one serialization every shared buffer
//! of the sending heap holds a marker (a per-message nonce and its index) as its bytes; the
//! marked nodes of the payload then name the blocks. The receiver walks the fresh graph once
//! and turns each marked buffer into a shared one over its block.
//!
//! Cost: serialization as `structured_wire`, plus one write per shared buffer of the heap (most
//! heaps have none). Deserialization walks the new graph only when blocks came with it.
use crate::js_host::with_host;
use crate::structured_wire::{deserialize_wire, deserialize_wire_for_worker, serialize_with_transfer, WireNode, WirePayload, MAX_WIRE_NODES};
use crate::WakeFn;
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::{JsContext, JsException, JsValue, ObjId, ObjectClass, SharedBlock};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

const MARKER_TAG: [u8; 8] = *b"\0mpSAB\x01\0";
const MARKER_LEN: usize = 8 + 16 + 4;

/// One message: the clone, and the shared memory its buffers name.
pub(crate) struct WorkerPayload {
    pub wire: WirePayload,
    pub shared: Vec<Arc<SharedBlock>>,
    nonce: [u8; 16],
}

/// What a document sends its worker.
pub(crate) enum MainToWorker {
    Message(WorkerPayload),
    Terminate,
}

/// What a worker sends its document.
pub(crate) enum WorkerToMain {
    Message(WorkerPayload),
    /// An uncaught exception, or a script that failed to load: `error` at the `Worker` object.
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

    pub fn clear(&self) { self.lock().0.clear(); }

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

fn clone_error<T>(cx: &mut JsContext, message: &str) -> JsResult<T> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "DataCloneError", message)))
}

fn marker(nonce: &[u8; 16], index: usize) -> Vec<u8> {
    let mut m = Vec::with_capacity(MARKER_LEN);
    m.extend_from_slice(&MARKER_TAG);
    m.extend_from_slice(nonce);
    m.extend_from_slice(&(index as u32).to_le_bytes());
    m
}

fn marker_index(bytes: &[u8], nonce: &[u8; 16]) -> Option<usize> {
    if bytes.len() != MARKER_LEN || bytes[..8] != MARKER_TAG || bytes[8..24] != nonce[..] { return None; }
    Some(u32::from_le_bytes(bytes[24..28].try_into().ok()?) as usize)
}

fn swap_bytes(cx: &mut JsContext, buffer: ObjId, bytes: Vec<u8>) -> Vec<u8> {
    if let Some(data) = cx.vm.shared_buffer_placeholder_mut(buffer) {
        std::mem::replace(data, bytes)
    } else {
        Vec::new()
    }
}

/// HTML StructuredSerializeWithTransfer for `postMessage` to or from a worker. Shared buffers
/// travel as their blocks when `allow_shared` (the two sides are one agent cluster); otherwise
/// sending one is a `DataCloneError`, as is listing one for transfer.
pub(crate) fn serialize(cx: &mut JsContext, value: JsValue, transfer: JsValue, allow_shared: bool) -> JsResult<WorkerPayload> {
    let mark = cx.root_mark();
    let result = (|| {
        let shared = cx.vm.shared_buffers();
        for &b in &shared { cx.root(JsValue::from_obj(b)); }
        if let Some(elements) = transfer.as_obj().and_then(|t| cx.vm.array_elements(t)) {
            if elements.iter().any(|e| e.as_obj().is_some_and(|o| shared.contains(&o))) {
                return clone_error(cx, "A SharedArrayBuffer cannot be transferred");
            }
        }
        let mut nonce = [0u8; 16];
        let random = with_host(cx, |_, h| Ok(h.config.random_bytes))?;
        if random(&mut nonce).is_err() { return clone_error(cx, "No entropy for the message"); }
        let saved: Vec<Vec<u8>> = shared.iter().enumerate()
            .map(|(i, &b)| swap_bytes(cx, b, marker(&nonce, i)))
            .collect();
        let result = serialize_with_transfer(cx, value, transfer, None);
        for (&b, prev) in shared.iter().zip(saved) { swap_bytes(cx, b, prev); }
        let mut wire = result?;
        let mut blocks: Vec<Arc<SharedBlock>> = Vec::new();
        for node in &mut wire.nodes {
            let WireNode::ArrayBuffer(bytes) = node else { continue };
            let Some(i) = marker_index(bytes, &nonce) else { continue };
            if !allow_shared { return clone_error(cx, "A SharedArrayBuffer cannot cross agent clusters"); }
            let Some(block) = shared.get(i).and_then(|&b| cx.vm.shared_block(b)) else { continue };
            let at = blocks.iter().position(|x| Arc::ptr_eq(x, &block)).unwrap_or_else(|| { blocks.push(block); blocks.len() - 1 });
            *bytes = marker(&nonce, at);
        }
        Ok(WorkerPayload { wire, shared: blocks, nonce })
    })();
    cx.root_reset(mark);
    result
}

/// HTML StructuredDeserializeWithTransfer into the current realm, shared buffers over the
/// blocks that came with the message. The ports stay pinned until the caller takes them.
pub(crate) fn deserialize(cx: &mut JsContext, payload: WorkerPayload) -> JsResult<(JsValue, Vec<JsValue>)> {
    let WorkerPayload { wire, shared, nonce } = payload;
    if shared.is_empty() {
        return deserialize_wire(cx, wire);
    }
    let (value, ports, views) = deserialize_wire_for_worker(cx, wire)?;
    adopt_shared(cx, value, &shared, &nonce)?;
    for v in views {
        if !cx.vm.view_range_valid(v) {
            return Err(cx.vm.type_error("Corrupt view"));
        }
    }
    Ok((value, ports))
}

/// Turns the marked buffers reachable from `root` (a graph just built, so only data
/// properties) into shared buffers.
fn adopt_shared(cx: &mut JsContext, root: JsValue, shared: &[Arc<SharedBlock>], nonce: &[u8; 16]) -> JsResult<()> {
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    while let Some(v) = stack.pop() {
        let Some(o) = v.as_obj() else { continue };
        if !seen.insert(o) { continue; }
        if seen.len() > MAX_WIRE_NODES * 2 { return Err(JsException::BudgetExceeded); }
        match cx.vm.object_class(o) {
            ObjectClass::ArrayBuffer => {
                let data: &[u8] = if cx.vm.is_array_buffer(o) {
                    cx.vm.array_buffer_raw(o).unwrap().0
                } else {
                    cx.vm.shared_buffer_placeholder_mut(o).unwrap()
                };
                if let Some(block) = marker_index(data, nonce).and_then(|i| shared.get(i)) { cx.vm.adopt_shared_block(o, block.clone()); }
                continue;
            }
            ObjectClass::TypedArray => stack.push(JsValue::from_obj(cx.vm.typed_array_info(o).unwrap().buffer)),
            ObjectClass::DataView => stack.push(JsValue::from_obj(cx.vm.data_view_info(o).unwrap().buffer)),
            ObjectClass::Array => stack.extend(cx.vm.array_elements(o).unwrap().iter().copied()),
            ObjectClass::Map | ObjectClass::Set => stack.extend(cx.vm.collection_entries(o).unwrap().iter().flatten().flat_map(|&(k, v)| [k, v])),
            _ => {}
        }
        for key in cx.vm.own_keys(o) {
            if let Some((SlotValue::Data(v), _)) = cx.vm.get_own(o, key) { stack.push(v); }
        }
    }
    Ok(())
}

/// Calls `wake` if there is one.
pub(crate) fn wake(w: &Option<WakeFn>) {
    if let Some(w) = w { w(); }
}
