//! WHATWG Streams Standard `ReadableStream`, its default and BYOB readers, and
//! the default and byte controllers, wired to Fetch `Request.body` / `Response.body`.
//! The operations follow the standard's abstract operations one for one.
use crate::transform_stream_js::{self as transform, callback, invoke, mark_handled, react, thrown, QueueStrategy};
use crate::fetch_js::{option, AbortState, Capability};
use crate::fetch_worker::{FetchId, ResponseBody, Transfer};
use crate::blob_js::{BlobData, BLOB_CHUNK};
use crate::frames::FrameTask;
use makepad_web_net::{BodyWriter, CancelToken};
use crate::js_host::{accessor, arg, field, internal, method, prop, host_parts, with_host, CachedPromise, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsException, JsValue, ObjId, PropFlags, RealmId};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamStatus {
    Readable,
    Closed,
    Errored,
}

/// What a pending read does with the chunk, the close or the error it gets.
#[derive(Clone, Copy)]
pub(crate) enum ReadRequest {
    Promise(Capability),
    Pipe(u64),
    Tee(ObjId),
    Collect,
}

impl ReadRequest {
    fn trace(self, tr: &mut GcTracer<'_>) {
        match self { Self::Promise(c) => c.trace(tr), Self::Tee(o) => tr.mark_obj(o), _ => {} }
    }
    fn root(self, cx: &mut JsContext) {
        match self { Self::Promise(c) => c.root(cx), Self::Tee(o) => { cx.root(JsValue::from_obj(o)); } _ => {} }
    }
}

struct ByteChunk {
    buffer: ObjId,
    offset: usize,
    len: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PullReader {
    Default,
    Byob,
    /// Its reader released the lock; the bytes go back to the queue.
    Detached,
}

#[derive(Clone, Copy)]
struct PullInto {
    buffer: ObjId,
    buffer_len: usize,
    offset: usize,
    length: usize,
    filled: usize,
    min_fill: usize,
    element: usize,
    /// `None` is a `DataView`.
    kind: Option<TypedArrayKind>,
    reader: PullReader,
}

pub(crate) struct StreamState {
    pub(crate) status: StreamStatus,
    pub(crate) stored_error: JsValue,
    queue: VecDeque<(JsValue, f64)>,
    bytes: VecDeque<ByteChunk>,
    queue_total: f64,
    pub(crate) read_requests: VecDeque<ReadRequest>,
    pub(crate) strategy: QueueStrategy,
    pub(crate) reader_id: Option<u64>,
    reader_obj: Option<ObjId>,
    pub(crate) disturbed: bool,
    pub(crate) close_requested: bool,
    started: bool,
    pulling: bool,
    pull_again: bool,
    pull_fn: Option<ObjId>,
    cancel_fn: Option<ObjId>,
    underlying: JsValue,
    controller_obj: ObjId,
    byte_stream: bool,
    /// `type: "owning"`: enqueued chunks are cloned, and tee branches get their own copies.
    owning: bool,
    /// The window the stream belongs to, where its readers and tee branches are made.
    realm: RealmId,
    auto_allocate: Option<usize>,
    pull_intos: VecDeque<PullInto>,
    byob_request: Option<ObjId>,
    /// Fast path for Fetch byte-backed streams (`Response`/`Request`).
    pub(crate) bytes_source: Option<(Vec<u8>, usize)>,
    fetch_signal: Option<u64>,
    network: Option<NetworkSource>,
    /// `Blob.stream()`: the rest of the blob, read one chunk per pull.
    blob_source: Option<BlobSource>,
    pub(crate) event_source: Option<Box<crate::eventsource_js::Parser>>,
    /// Internal byte-collector consumer (used by `Response.text()/blob()/...` without touching `Object.prototype.then`).
    collector: Option<ByteCollector>,
}

struct ByteCollector {
    chunks: Vec<u8>,
    target: CollectTarget,
}

pub(crate) enum CollectTarget {
    Body { cap: Capability, kind: &'static str, mime: String, realm_doc: Option<makepad_web_dom::NodeId> },
    Cache { batch: u64, index: usize },
    Upload { id: FetchId, writer: Option<BodyWriter> },
}

impl CollectTarget {
    fn finish(self, cx: &mut JsContext, bytes: JsResult<Vec<u8>>) -> JsResult<()> {
        match self {
            Self::Body { cap, kind, mime, realm_doc } => {
                let result = bytes.and_then(|data| finish_body(cx, data, kind, &mime, realm_doc));
                cap.settle(cx, result)?;
                Ok(())
            }
            Self::Cache { batch, index } => crate::cache_js::body_collected(cx, batch, index, bytes),
            Self::Upload { id, writer } => {
                let result = bytes.and_then(|_| writer.unwrap().finish(Vec::new()).map_err(|e| cx.vm.type_error(&e.to_string())));
                crate::fetch_js::upload_ended(cx, id, result)
            }
        }
    }
}

#[path = "stream_tee.rs"]
mod tee;

/// Releasing a lock or erroring a writer rejects its cached promise.
/// If the original is already settled, install a fresh rejected promise.
pub(crate) fn settle_lock(
    cx: &mut JsContext,
    outcome: Result<(), JsValue>,
    slot: impl Fn(&mut WebHost) -> Option<&mut CachedPromise>,
) -> JsResult<()> {
    let Some(current) = slot(host_parts(cx)?.1) else { return Ok(()) };
    let cap = match current.take_resolvers() {
        Some(cap) => {
            cap.root(cx);
            cap
        }
        None if outcome.is_ok() => return Ok(()),
        None => {
            let cap = Capability::new(cx)?;
            if let Some(current) = slot(host_parts(cx)?.1) { *current = CachedPromise::Settled(cap.promise()); }
            cap
        }
    };
    if outcome.is_err() { mark_handled(cx, cap.value())?; }
    cap.settle_stream(cx, outcome.map(|()| JsValue::UNDEFINED).map_err(JsException::Thrown))?;
    Ok(())
}

pub(crate) struct ReaderState {
    tee: Option<Box<tee::Tee>>,
    stream_id: Option<u64>,
    byob: bool,
    pub(crate) closed: CachedPromise,
}

impl StreamState {
    fn new(controller_obj: ObjId, byte_stream: bool, strategy: QueueStrategy) -> Self {
        Self {
            status: StreamStatus::Readable, stored_error: JsValue::UNDEFINED, queue: VecDeque::new(),
            bytes: VecDeque::new(), queue_total: 0., read_requests: VecDeque::new(), strategy,
            reader_id: None, reader_obj: None, disturbed: false, close_requested: false, started: true,
            pulling: false, pull_again: false, pull_fn: None, cancel_fn: None, underlying: JsValue::UNDEFINED,
            controller_obj, byte_stream, owning: false, realm: RealmId(0), auto_allocate: None, pull_intos: VecDeque::new(), byob_request: None,
            bytes_source: None, fetch_signal: None, network: None, blob_source: None, event_source: None, collector: None,
        }
    }

    /// Stop following fetch cancellation as soon as the last byte leaves
    /// this stream, including when a reader cancels or the stream is swept.
    pub(crate) fn take_bytes(&mut self, sid: u64, aborts: &mut HashMap<u64, AbortState>) -> Option<(Vec<u8>, usize)> {
        self.unfollow(sid, aborts);
        self.bytes_source.take()
    }

    fn unfollow(&mut self, sid: u64, aborts: &mut HashMap<u64, AbortState>) {
        self.event_source = None;
        if let Some(signal) = self.fetch_signal.take().and_then(|id| aborts.get_mut(&id)) {
            signal.response_streams.remove(&sid);
        }
    }

    pub(crate) fn remaining_bytes(&mut self, sid: u64, aborts: &mut HashMap<u64, AbortState>) -> Option<Vec<u8>> {
        self.bytes_source.as_ref()?;
        let (bytes, offset) = self.take_bytes(sid, aborts)?;
        Some(if offset == 0 { bytes } else { bytes[offset..].to_vec() })
    }

    /// Moves a Fetch body into the byte queue, the first time something reads it.
    fn materialize(&mut self, vm: &mut Vm) {
        let Some((mut bytes, offset)) = self.bytes_source.take() else { return };
        bytes.drain(..offset);
        let len = bytes.len();
        let buffer = vm.new_array_buffer(bytes);
        self.bytes.push_back(ByteChunk { buffer, offset: 0, len });
        self.queue_total += len as f64;
        self.close_requested = true;
    }

    fn invalidate_byob_request(&mut self, vm: &mut Vm) {
        if let Some(internal) = self.byob_request.take().and_then(|r| vm.host_internal_mut(r)) {
            internal.clear();
        }
    }

    fn discard_source(&mut self, vm: &mut Vm, sid: u64, aborts: &mut HashMap<u64, AbortState>, xhrs: &mut crate::xhr_js::Requests) {
        if let Some(net) = self.network.take() {
            xhrs.reads.remove(&net.id);
            net.cancel.cancel();
        }
        self.unfollow(sid, aborts);
        self.bytes_source = None;
        self.blob_source = None;
        self.reset_queue();
        self.pull_intos.clear();
        self.invalidate_byob_request(vm);
    }

    fn reset_queue(&mut self) {
        self.queue.clear();
        self.bytes.clear();
        self.queue_total = 0.;
    }

    fn clear_algorithms(&mut self) {
        self.pull_fn = None;
        self.cancel_fn = None;
        self.strategy.size = None;
    }

    pub(crate) fn is_starting(&self) -> bool { !self.started && self.status == StreamStatus::Readable }
    pub(crate) fn desired(&self) -> f64 { self.strategy.hwm - self.queue_total }
    pub(crate) fn can_close_or_enqueue(&self) -> bool { self.status == StreamStatus::Readable && !self.close_requested }
    /// `ReadableStreamDefaultControllerShouldCallPull`.
    pub(crate) fn should_pull(&self) -> bool {
        self.can_close_or_enqueue() && self.started && (!self.read_requests.is_empty() || self.desired() > 0.0)
    }
    pub(crate) fn is_locked_or_disturbed(&self) -> bool { self.reader_id.is_some() || self.disturbed }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        self.strategy.trace(tr);
        if let Some(obj) = self.reader_obj { tr.mark_obj(obj); }
        tr.mark_value(self.stored_error);
        for &(v, _) in &self.queue { tr.mark_value(v); }
        for c in &self.bytes { tr.mark_obj(c.buffer); }
        for d in &self.pull_intos { tr.mark_obj(d.buffer); }
        if let Some(obj) = self.byob_request { tr.mark_obj(obj); }
        for r in &self.read_requests { r.trace(tr); }
        if let Some(f) = self.pull_fn { tr.mark_obj(f); }
        if let Some(f) = self.cancel_fn { tr.mark_obj(f); }
        tr.mark_value(self.underlying);
        tr.mark_obj(self.controller_obj);
        if let Some(ByteCollector { target: CollectTarget::Body { cap, .. }, .. }) = &self.collector { cap.trace(tr); }
    }
}

impl ReaderState {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        self.closed.trace(tr);
        if let Some(t) = &self.tee { t.trace(tr); }
    }
}

/// Runs `f` on a live stream.
fn state<R>(cx: &mut JsContext, sid: u64, f: impl FnOnce(&mut Vm, &mut StreamState) -> R) -> JsResult<R> {
    let (vm, h) = host_parts(cx)?;
    let s = h.host_streams.get_mut(&sid).ok_or_else(|| vm.type_error("Invalid ReadableStream"))?;
    Ok(f(vm, s))
}

/// Whether the reader that locks this stream is a BYOB reader.
fn byob_locked(cx: &mut JsContext, sid: u64) -> JsResult<bool> {
    with_host(cx, |_, h| Ok(h.host_streams.get(&sid).and_then(|s| s.reader_id)
        .and_then(|rid| h.host_stream_readers.get(&rid)).is_some_and(|r| r.byob)))
}

fn controller_sid(cx: &mut JsContext, ctrl: JsValue, byte: bool) -> JsResult<u64> {
    let (vm, h) = host_parts(cx)?;
    let sid = h.receiver_id(vm, ctrl, HostClass::ReadableStreamController)?;
    if h.host_streams.get(&sid).is_none_or(|s| s.byte_stream != byte) { return Err(vm.type_error("Illegal invocation")); }
    Ok(sid)
}

pub(crate) fn type_error_value(cx: &mut JsContext, message: &str) -> JsResult<JsValue> {
    let e = cx.vm.type_error(message);
    let e = thrown(e)?;
    Ok(cx.root(e))
}

/// Leave an existing promise alone, including a reader's or writer's cached promise.
pub(crate) fn or_rejected(cx: &mut JsContext, result: JsResult<JsValue>) -> JsResult<JsValue> {
    result.or_else(|e| Capability::from_stream_result(cx, Err(e)))
}

fn reader_closed(cx: &mut JsContext, t: JsValue, byob: bool) -> JsResult<JsValue> {
    let found = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::ReadableStreamReader)?;
        match h.host_stream_readers.get(&id) {
            Some(r) if r.byob == byob => Ok(r.closed.value()),
            _ => Err(vm.type_error("Illegal invocation")),
        }
    });
    or_rejected(cx, found)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let rs = h.bootstrap_root_proto("ReadableStream");
    accessor(vm, rs, "locked", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::ReadableStream)?;
        Ok(JsValue::from_bool(h.host_streams[&id].reader_id.is_some()))
    })), None);
    method(vm, rs, "getReader", 0, get_reader);
    method(vm, rs, "cancel", 0, stream_cancel);
    method(vm, rs, "tee", 0, stream_tee);
    method(vm, rs, "values", 0, stream_values);
    let values = crate::js_host::own(vm, rs, "values");
    vm.define_value(rs, Atom::SYM_ASYNC_ITERATOR, values, PropFlags::HIDDEN);
    let ctor = crate::js_host::own(vm, rs, "constructor").as_obj().unwrap();
    method(vm, ctor, "from", 1, stream_from);
    install_strategies(vm, h);

    let rp = h.bootstrap_root_proto("ReadableStreamDefaultReader");
    accessor(vm, rp, "closed", Some(|cx, t, _| reader_closed(cx, t, false)), None);
    method(vm, rp, "read", 0, |cx, t, a| reader_read(cx, t, false, a));
    method(vm, rp, "cancel", 0, reader_cancel);
    method(vm, rp, "releaseLock", 0, reader_release_lock);
    let rp = h.bootstrap_root_proto("ReadableStreamBYOBReader");
    accessor(vm, rp, "closed", Some(|cx, t, _| reader_closed(cx, t, true)), None);
    method(vm, rp, "read", 1, |cx, t, a| reader_read(cx, t, true, a));
    method(vm, rp, "cancel", 0, reader_cancel);
    method(vm, rp, "releaseLock", 0, reader_release_lock);

    let ctrl = h.bootstrap_root_proto("ReadableStreamDefaultController");
    accessor(vm, ctrl, "desiredSize", Some(|cx, t, _| desired_size(cx, t, false)), None);
    method(vm, ctrl, "enqueue", 0, |cx, t, a| {
        let chunk = enqueue_options(cx, t, arg(a, 0), arg(a, 1))?;
        ctrl_enqueue(cx, t, false, chunk)
    });
    method(vm, ctrl, "close", 0, |cx, t, _| ctrl_close(cx, t, false));
    method(vm, ctrl, "error", 0, |cx, t, a| ctrl_error(cx, t, false, arg(a, 0)));
    let ctrl = h.bootstrap_root_proto("ReadableByteStreamController");
    accessor(vm, ctrl, "desiredSize", Some(|cx, t, _| desired_size(cx, t, true)), None);
    method(vm, ctrl, "enqueue", 1, |cx, t, a| ctrl_enqueue(cx, t, true, arg(a, 0)));
    method(vm, ctrl, "close", 0, |cx, t, _| ctrl_close(cx, t, true));
    method(vm, ctrl, "error", 0, |cx, t, a| ctrl_error(cx, t, true, arg(a, 0)));
    install_byob(vm, h);
}

fn desired_size(cx: &mut JsContext, t: JsValue, byte: bool) -> JsResult<JsValue> {
    let sid = controller_sid(cx, t, byte)?;
    state(cx, sid, |_, s| match s.status {
        StreamStatus::Errored => JsValue::NULL,
        StreamStatus::Closed => JsValue::number(0.),
        StreamStatus::Readable => JsValue::number(s.desired()),
    })
}

pub(crate) fn read_result(vm: &mut Vm, value: JsValue, done: bool) -> JsValue {
    let o = vm.new_object();
    field(vm, o, "value", value);
    field(vm, o, "done", JsValue::from_bool(done));
    JsValue::from_obj(o)
}

pub(crate) fn new_stream(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("ReadableStream requires new"));
    }
    let source = arg(a, 0);
    if !source.is_undefined() && !source.is_object() {
        return Err(cx.vm.type_error("underlyingSource must be an object"));
    }
    let strategy = QueueStrategy::dictionary(cx, arg(a, 1))?;
    let (mut auto_allocate, mut cancel_fn, mut pull_fn, mut start_fn, mut byte_stream) = (None, None, None, None, false);
    let mut owning = false;
    if source.is_object() {
        let auto = option(cx, source, "autoAllocateChunkSize")?;
        if !auto.is_undefined() {
            let n = cx.to_number(auto)?.trunc();
            if !n.is_finite() || !(0.0..9007199254740992.0).contains(&n) { return Err(cx.vm.type_error("Invalid autoAllocateChunkSize")); }
            auto_allocate = Some(n as usize);
        }
        cancel_fn = callback(cx, source, "cancel")?.as_obj();
        pull_fn = callback(cx, source, "pull")?.as_obj();
        start_fn = callback(cx, source, "start")?.as_obj();
        let ty = option(cx, source, "type")?;
        if !ty.is_undefined() {
            match &*cx.to_string(ty)? {
                "bytes" => byte_stream = true,
                "owning" => owning = true,
                _ => return Err(cx.vm.type_error("Invalid ReadableStream type")),
            }
        }
    }
    if byte_stream && strategy.1.is_some() { return Err(cx.vm.range_error("Byte streams cannot have a size strategy")); }
    let strategy = QueueStrategy::extract(cx, strategy, if byte_stream { 0. } else { 1. })?;
    if byte_stream && auto_allocate == Some(0) { return Err(cx.vm.type_error("autoAllocateChunkSize must not be 0")); }
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, "ReadableStream")))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let (sid, stream, ctrl) = with_host(cx, |vm, h| Ok(alloc_readable(vm, h, proto, byte_stream, strategy)))?;
    cx.root(stream);
    state(cx, sid, |_, s| {
        s.started = false;
        s.pull_fn = pull_fn;
        s.cancel_fn = cancel_fn;
        s.underlying = source;
        s.auto_allocate = if byte_stream { auto_allocate } else { None };
        s.owning = owning;
    })?;
    let result = match start_fn {
        Some(f) => cx.call(JsValue::from_obj(f), source, &[ctrl])?,
        None => JsValue::UNDEFINED,
    };
    start_readable(cx, ctrl, result)?;
    Ok(stream)
}

fn alloc_readable(vm: &mut Vm, h: &mut WebHost, proto: ObjId, byte_stream: bool, strategy: QueueStrategy) -> (u64, JsValue, JsValue) {
    let id = h.fresh_id();
    let ctrl = h.alloc(vm, HostClass::ReadableStreamController, id, vec![]);
    let ctrl_obj = ctrl.as_obj().unwrap();
    if byte_stream { vm.set_object_proto(ctrl_obj, Some(h.proto(vm, "ReadableByteStreamController"))); }
    let mut s = StreamState::new(ctrl_obj, byte_stream, strategy);
    s.realm = vm.current_realm();
    h.host_streams.insert(id, s);
    let stream = h.alloc_with_proto(vm, HostClass::ReadableStream, proto, id, vec![]);
    if let Some(internal) = vm.host_internal_mut(ctrl_obj) { internal.push(stream); }
    crate::frames::anchor_realm(vm, h, stream.as_obj().unwrap(), vm.current_realm());
    (id, stream, ctrl)
}

/// Marks the stream started once `start`'s result settles.
fn start_readable(cx: &mut JsContext, ctrl: JsValue, result: JsValue) -> JsResult<()> {
    let p = Capability::from_stream_result(cx, Ok(result))?;
    react(cx, p, |cx, _, a| {
        let sid = with_host(cx, |vm, h| h.receiver_id(vm, arg(a, 0), HostClass::ReadableStreamController))?;
        state(cx, sid, |_, s| s.started = true)?;
        pull_if_needed(cx, sid)?;
        Ok(JsValue::UNDEFINED)
    }, source_failed, &[ctrl])?;
    Ok(())
}

fn source_failed(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, arg(a, 0), HostClass::ReadableStreamController))?;
    error_stream(cx, sid, arg(a, 1))?;
    Ok(JsValue::UNDEFINED)
}

/// A stream whose source is native: `pull` and `cancel` are called with `underlying` as `this`.
pub(crate) fn native_readable(cx: &mut JsContext, byte_stream: bool, strategy: QueueStrategy, underlying: JsValue,
    pull_fn: Option<ObjId>, cancel_fn: Option<ObjId>, start: JsValue) -> JsResult<(u64, ObjId)> {
    let (sid, stream, ctrl) = with_host(cx, |vm, h| {
        let proto = h.proto(vm, "ReadableStream");
        Ok(alloc_readable(vm, h, proto, byte_stream, strategy))
    })?;
    cx.root(stream);
    state(cx, sid, |_, s| {
        s.started = false;
        (s.underlying, s.pull_fn, s.cancel_fn) = (underlying, pull_fn, cancel_fn);
    })?;
    start_readable(cx, ctrl, start)?;
    Ok((sid, stream.as_obj().unwrap()))
}

fn alloc_stream(vm: &mut Vm, h: &mut WebHost, state: impl FnOnce(ObjId) -> StreamState) -> ObjId {
    let id = h.fresh_id();
    let ctrl = h.alloc(vm, HostClass::ReadableStreamController, id, vec![]).as_obj().unwrap();
    let mut stream_state = state(ctrl);
    stream_state.realm = vm.current_realm();
    if stream_state.byte_stream { vm.set_object_proto(ctrl, Some(h.proto(vm, "ReadableByteStreamController"))); }
    if let Some(signal) = stream_state.fetch_signal.and_then(|id| h.host_aborts.get_mut(&id)) {
        signal.response_streams.insert(id);
    }
    h.host_streams.insert(id, stream_state);
    let stream = h.alloc(vm, HostClass::ReadableStream, id, vec![]);
    if let Some(internal) = vm.host_internal_mut(ctrl) { internal.push(stream); }
    let stream = stream.as_obj().unwrap();
    crate::frames::anchor_realm(vm, h, stream, vm.current_realm());
    stream
}

fn closed_state(ctrl: ObjId, reader_id: Option<u64>, disturbed: bool, byte_stream: bool) -> StreamState {
    let mut s = StreamState::new(ctrl, byte_stream, QueueStrategy::default());
    (s.status, s.reader_id, s.disturbed, s.close_requested) = (StreamStatus::Closed, reader_id, disturbed, true);
    s
}

pub(crate) fn text_stream_from_bytes(vm: &mut Vm, h: &mut WebHost, bytes: &[u8]) -> JsResult<ObjId> {
    let chunk = if bytes.is_empty() { None } else {
        let s = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
        vm.check_string_len(crate::web_apis::utf8_lossy_len(s))?;
        Some(vm.new_string(&String::from_utf8_lossy(s)))
    };
    Ok(alloc_stream(vm, h, |ctrl| {
        let mut s = closed_state(ctrl, None, false, false);
        if let Some(chunk) = chunk { s.status = StreamStatus::Readable; s.queue.push_back((chunk, 1.)); s.queue_total = 1.; }
        s
    }))
}

pub(crate) fn errored_stream(vm: &mut Vm, h: &mut WebHost, error: JsValue, byte_stream: bool) -> ObjId {
    alloc_stream(vm, h, |ctrl| {
        let mut s = closed_state(ctrl, None, false, byte_stream);
        s.status = StreamStatus::Errored;
        s.stored_error = error;
        s
    })
}

pub(crate) fn text_stream_from_stream(vm: &mut Vm, h: &mut WebHost, stream: ObjId) -> JsResult<ObjId> {
    let sid = h.receiver_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)?;
    if h.host_streams[&sid].is_locked_or_disturbed() {
        return Err(vm.type_error("Body is unusable"));
    }
    let lock_id = h.fresh_id();
    let s = h.host_streams.get_mut(&sid).unwrap();
    s.disturbed = true;
    s.reader_id = Some(lock_id);
    if s.status == StreamStatus::Errored {
        let error = s.stored_error;
        return Ok(errored_stream(vm, h, error, false));
    }
    if let Some(mut net) = s.network.take() {
        let signal = s.fetch_signal;
        s.unfollow(sid, &mut h.host_aborts);
        s.status = StreamStatus::Closed;
        net.text = Some(Box::new(transform::TextDecoder::new(crate::charset::Charset::Utf8, false, false)));
        return Ok(alloc_stream(vm, h, |ctrl| {
            let mut s = StreamState::new(ctrl, false, QueueStrategy::count(0.));
            s.fetch_signal = signal;
            s.network = Some(net);
            s
        }));
    }
    let mut raw = s.remaining_bytes(sid, &mut h.host_aborts).unwrap_or_default();
    for (chunk, _) in s.queue.drain(..) {
        if let Some(bytes) = extract_uint8_chunk(vm, chunk) { raw.extend_from_slice(bytes); }
    }
    for c in s.bytes.drain(..) {
        if let Some(bytes) = vm.as_bytes_view(JsValue::from_obj(c.buffer)) { raw.extend_from_slice(&bytes[c.offset..c.offset + c.len]); }
    }
    s.queue_total = 0.;
    s.status = StreamStatus::Closed;
    s.close_requested = true;
    if let Some(rest) = take_blob_rest(vm, h, sid)? {
        if raw.is_empty() { raw = rest; } else { raw.extend_from_slice(&rest); }
    }
    text_stream_from_bytes(vm, h, &raw)
}

struct NetworkSource {
    id: FetchId,
    owner: FrameTask,
    cancel: CancelToken,
    // None while a worker owns the only outstanding pull.
    body: Option<Box<ResponseBody>>,
    text: Option<Box<transform::TextDecoder>>,
}

impl Drop for NetworkSource {
    fn drop(&mut self) {
        // A worker can still own the reader when its realm goes away.
        if self.body.is_none() { self.cancel.cancel(); }
    }
}

pub(crate) fn network_stream(vm: &mut Vm, h: &mut WebHost, body: Box<ResponseBody>, owner: FrameTask, signal: Option<u64>) -> ObjId {
    let id = FetchId(h.worker.handle());
    alloc_stream(vm, h, |ctrl| {
        let mut s = StreamState::new(ctrl, true, QueueStrategy::count(0.));
        s.network = Some(NetworkSource { id, owner, cancel: body.cancel_token(), body: Some(body), text: None });
        s.fetch_signal = signal;
        s
    })
}

struct BlobSource {
    blob: BlobData,
    offset: u64,
}

impl BlobSource {
    fn rest(&self) -> BlobData { self.blob.slice(self.offset, self.blob.byte_len()) }
}

/// `Blob.stream()`, or a body over a paged blob: a byte stream that reads one chunk of the blob
/// per pull from its shared backing, so the stream never holds the whole blob or a copy of it.
pub(crate) fn blob_stream(vm: &mut Vm, h: &mut WebHost, blob: BlobData) -> ObjId {
    alloc_stream(vm, h, |ctrl| {
        if blob.byte_len() == 0 { return closed_state(ctrl, None, false, true); }
        let mut s = StreamState::new(ctrl, true, QueueStrategy::count(0.));
        s.blob_source = Some(BlobSource { blob, offset: 0 });
        s
    })
}

/// Reads the rest of a `blob_stream` whole, for consumers that need every byte at once.
fn take_blob_rest(vm: &mut Vm, h: &mut WebHost, sid: u64) -> JsResult<Option<Vec<u8>>> {
    let Some(rest) = h.host_streams.get_mut(&sid).and_then(|s| s.blob_source.take()).map(|src| src.rest()) else {
        return Ok(None);
    };
    vm.check_alloc(rest.len())?;
    rest.read_all_bytes().map(Some).map_err(|e| crate::blob_js::read_error(vm, h, e))
}

enum BlobPull {
    Chunk(Vec<u8>, bool),
    Failed(makepad_web_idb::paged_store::StoreError),
}

/// A `blob_stream` pull: the next chunk is read and enqueued for each read the consumer is
/// waiting on. A pull asked for while one is enqueueing continues this loop, never recursing.
fn pull_blob(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let start = state(cx, sid, |_, s| {
        if !s.should_pull() { return false; }
        if s.pulling { s.pull_again = true; return false; }
        s.pulling = true;
        true
    })?;
    if !start { return Ok(()); }
    loop {
        let pulled = state(cx, sid, |_, s| {
            let src = s.blob_source.as_mut()?;
            let n = (src.blob.byte_len() - src.offset).min(BLOB_CHUNK as u64) as usize;
            let mut chunk = vec![0; n];
            Some(match src.blob.read_range(src.offset, &mut chunk) {
                Ok(_) => {
                    src.offset += n as u64;
                    let last = src.offset == src.blob.byte_len();
                    if last { s.blob_source = None; }
                    BlobPull::Chunk(chunk, last)
                }
                Err(e) => {
                    s.blob_source = None;
                    BlobPull::Failed(e)
                }
            })
        })?;
        match pulled {
            None => break,
            Some(BlobPull::Chunk(bytes, last)) => {
                if let Err(e) = cx.vm.check_alloc(bytes.len()) {
                    state(cx, sid, |_, s| s.blob_source = None)?;
                    let e = thrown(e)?;
                    error_stream(cx, sid, e)?;
                    break;
                }
                let chunk = JsValue::from_obj(cx.vm.new_uint8_array(bytes));
                enqueue_chunk(cx, sid, chunk)?;
                if last {
                    close_stream(cx, sid)?;
                    if byob_locked(cx, sid)? { respond_internal(cx, sid, 0)?; }
                    break;
                }
            }
            Some(BlobPull::Failed(e)) => {
                let e = with_host(cx, |vm, h| Ok(crate::blob_js::read_error(vm, h, e)))?;
                let e = thrown(e)?;
                error_stream(cx, sid, e)?;
                break;
            }
        }
        let again = state(cx, sid, |_, s| std::mem::take(&mut s.pull_again) && s.should_pull())?;
        if !again { break; }
    }
    state(cx, sid, |_, s| (s.pulling, s.pull_again) = (false, false))
}

/// Whether some stream still reads a response body from the network (an `EventSource`, a
/// streamed `fetch()` answer).
pub(crate) fn has_network_bodies(h: &WebHost) -> bool {
    h.host_streams.values().any(|s| s.network.is_some())
}

pub(crate) fn drop_stale_network(h: &mut WebHost) {
    let stale: Vec<_> = h.host_streams.iter().filter_map(|(&sid, s)|
        s.network.as_ref().filter(|net| !h.frame_task_live(net.owner)).map(|_| sid)).collect();
    for sid in stale {
        let s = h.host_streams.get_mut(&sid).unwrap();
        let net = s.network.take().unwrap();
        net.cancel.cancel();
        h.xhrs.reads.remove(&net.id);
        s.unfollow(sid, &mut h.host_aborts);
        s.reset_queue();
        s.collector = None;
        s.read_requests.clear();
        s.pull_intos.clear();
        s.status = StreamStatus::Closed;
    }
}

pub(crate) fn transfer_ready(cx: &mut JsContext, sid: u64, transfer: Transfer) -> JsResult<()> {
    match transfer {
        Transfer::Written { writer, result, .. } => {
            let waiting = state(cx, sid, |_, s| {
                let Some(ByteCollector { target: CollectTarget::Upload { writer: slot, .. }, .. }) = &mut s.collector else { return false };
                *slot = Some(writer);
                true
            })?;
            if !waiting { return Ok(()); }
            if let Err(e) = result {
                let error = type_error_value(cx, &e.to_string())?;
                return finish_collector(cx, sid, Err(JsException::Thrown(error)));
            }
            drive_collector(cx, sid)
        }
        Transfer::Read { id, body, result } => {
            let active = state(cx, sid, |_, s| s.network.as_ref().is_some_and(|net| net.id == id))?;
            if !active { return Ok(()); }
            let bytes = match result {
                Err(e) => {
                    let reason = type_error_value(cx, &e.to_string())?;
                    return error_stream(cx, sid, reason);
                }
                Ok(bytes) => bytes,
            };
            let done = bytes.is_none();
            let chunk = state(cx, sid, |vm, s| {
                let net = s.network.as_mut().unwrap();
                net.body = Some(body);
                let chunk = if let Some(bytes) = bytes {
                    vm.check_alloc(bytes.len())?;
                    Some(JsValue::from_obj(vm.new_uint8_array(bytes.to_vec())))
                } else { None };
                let Some(text) = &mut net.text else { return Ok(chunk) };
                let decoded = text.decode(vm, chunk, done)?;
                Ok::<_, JsException>((!decoded.is_empty()).then(|| vm.new_string(&decoded)))
            })??;
            if done { state(cx, sid, |_, s| s.network = None)?; }
            if let Some(chunk) = chunk { enqueue_chunk(cx, sid, chunk)?; }
            if done {
                close_stream(cx, sid)?;
                if byob_locked(cx, sid)? { respond_internal(cx, sid, 0)?; }
                Ok(())
            } else {
                pull_if_needed(cx, sid)
            }
        }
    }
}

pub(crate) fn stream_from_bytes(vm: &mut Vm, h: &mut WebHost, bytes: Vec<u8>) -> ObjId {
    response_stream(vm, h, bytes, None)
}

pub(crate) fn response_stream(vm: &mut Vm, h: &mut WebHost, bytes: Vec<u8>, signal: Option<u64>) -> ObjId {
    alloc_stream(vm, h, |ctrl| {
        let mut s = closed_state(ctrl, None, false, true);
        s.strategy = QueueStrategy::count(0.);
        if !bytes.is_empty() {
            s.status = StreamStatus::Readable;
            s.close_requested = false;
            s.bytes_source = Some((bytes, 0));
            s.fetch_signal = signal;
        }
        s
    })
}

pub(crate) fn stream_consumed(vm: &mut Vm, h: &mut WebHost) -> ObjId {
    let lock_id = h.fresh_id();
    alloc_stream(vm, h, |ctrl| closed_state(ctrl, Some(lock_id), true, true))
}

/// Transfers an unlocked, undisturbed stream's body to a brand-new `ReadableStream` object
/// while keeping the original `src` object intact and marking it disturbed & locked.
pub(crate) fn transfer_stream(vm: &mut Vm, h: &mut WebHost, src: ObjId) -> ObjId {
    let Some(old_id) = h.try_id(vm, JsValue::from_obj(src), HostClass::ReadableStream) else {
        return stream_from_bytes(vm, h, Vec::new());
    };
    let lock_id = h.fresh_id();
    // The producer, pending pulls and fetch abort hooks already refer to old_id.
    // Give that stream a new wrapper and leave the old wrapper locked.
    let dest = h.alloc(vm, HostClass::ReadableStream, old_id, vec![]);
    let active = &h.host_streams[&old_id];
    let byte_stream = active.byte_stream;
    vm.host_internal_mut(active.controller_obj).unwrap()[0] = dest;
    let consumed = h.fresh_id();
    let ctrl = h.alloc(vm, HostClass::ReadableStreamController, consumed, vec![JsValue::from_obj(src)]);
    h.host_streams.insert(consumed, closed_state(ctrl.as_obj().unwrap(), Some(lock_id), true, byte_stream));
    vm.set_host_data_id(src, consumed);
    dest.as_obj().unwrap()
}

pub(crate) fn is_locked_or_disturbed(vm: &Vm, h: &WebHost, stream: ObjId) -> bool {
    h.try_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)
        .and_then(|id| h.host_streams.get(&id))
        .is_some_and(|s| s.is_locked_or_disturbed())
}

pub(crate) fn is_disturbed(vm: &Vm, h: &WebHost, stream: ObjId) -> bool {
    h.try_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)
        .and_then(|id| h.host_streams.get(&id))
        .is_some_and(|s| s.disturbed)
}

fn finish_byte_source(h: &mut WebHost, id: u64) -> Vec<u8> {
    let lock_id = h.fresh_id();
    let s = h.host_streams.get_mut(&id).unwrap();
    s.reader_id = Some(lock_id);
    s.disturbed = true;
    if s.status != StreamStatus::Errored { s.status = StreamStatus::Closed; }
    s.close_requested = true;
    s.remaining_bytes(id, &mut h.host_aborts).unwrap_or_default()
}

pub(crate) fn take_simple_body(vm: &mut Vm, h: &mut WebHost, stream: ObjId) -> JsResult<Option<Vec<u8>>> {
    let id = h.receiver_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)?;
    let s = &h.host_streams[&id];
    if s.is_locked_or_disturbed() { return Err(vm.type_error("Body already used")); }
    if s.status == StreamStatus::Errored { return Err(JsException::Thrown(s.stored_error)); }
    if s.blob_source.is_some() {
        // A replayable body: the blob is read whole, as a byte body would already be.
        let bytes = take_blob_rest(vm, h, id);
        finish_byte_source(h, id);
        return bytes.map(|bytes| Some(bytes.unwrap_or_default()));
    }
    if s.bytes_source.is_some() || (s.status == StreamStatus::Closed && s.queue.is_empty() && s.bytes.is_empty()) {
        return Ok(Some(finish_byte_source(h, id)));
    }
    Ok(None)
}

// ----- Readers -----

pub(crate) fn new_default_reader(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("ReadableStreamDefaultReader requires new"));
    }
    acquire_reader(cx, arg(a, 0), false)
}

pub(crate) fn new_byob_reader(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("ReadableStreamBYOBReader requires new"));
    }
    acquire_reader(cx, arg(a, 0), true)
}

fn get_reader(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::ReadableStream))?;
    let opts = arg(a, 0);
    let byob = if opts.is_nullish() {
        false
    } else {
        if !opts.is_object() { return Err(cx.vm.type_error("getReader options must be an object")); }
        let m = option(cx, opts, "mode")?;
        if m.is_undefined() { false }
        else if &*cx.to_string(m)? == "byob" { true }
        else { return Err(cx.vm.type_error("Invalid getReader mode")); }
    };
    in_stream_realm(cx, t, |cx| acquire_reader(cx, t, byob))
}

/// Runs a stream method in the window the stream belongs to, whichever window's function
/// was called on it.
fn in_stream_realm<R>(cx: &mut JsContext, stream: JsValue, f: impl FnOnce(&mut JsContext) -> JsResult<R>) -> JsResult<R> {
    let realm = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, stream, HostClass::ReadableStream)?;
        Ok(h.host_streams[&sid].realm)
    })?;
    cx.in_realm(realm, f)
}

pub(crate) fn acquire_reader(cx: &mut JsContext, stream: JsValue, byob: bool) -> JsResult<JsValue> {
    let closed = CachedPromise::new(cx)?;
    let (reader, rid, status, stored_error) = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, stream, HostClass::ReadableStream)?;
        let s = &h.host_streams[&sid];
        if s.reader_id.is_some() {
            return Err(vm.type_error("ReadableStream is already locked"));
        }
        if byob && !s.byte_stream {
            return Err(vm.type_error("Cannot get a BYOB reader for a non-byte stream"));
        }
        let (status, stored_error) = (s.status, s.stored_error);
        let rid = h.fresh_id();
        h.host_stream_readers.insert(rid, ReaderState { stream_id: Some(sid), byob, closed, tee: None });
        let proto = h.proto(vm, if byob { "ReadableStreamBYOBReader" } else { "ReadableStreamDefaultReader" });
        let reader = h.alloc_with_proto(vm, HostClass::ReadableStreamReader, proto, rid, vec![stream]);
        let s = h.host_streams.get_mut(&sid).unwrap();
        s.reader_id = Some(rid);
        s.reader_obj = reader.as_obj();
        Ok((reader, rid, status, stored_error))
    })?;
    cx.root(reader);
    match status {
        StreamStatus::Closed => settle_reader_closed(cx, rid, Ok(()))?,
        StreamStatus::Errored => settle_reader_closed(cx, rid, Err(stored_error))?,
        StreamStatus::Readable => {}
    }
    Ok(reader)
}

fn settle_reader_closed(cx: &mut JsContext, rid: u64, outcome: Result<(), JsValue>) -> JsResult<()> {
    settle_lock(cx, outcome, |h| {
        let closed = &mut h.host_stream_readers.get_mut(&rid)?.closed;
        matches!(closed, CachedPromise::Pending(_)).then_some(closed)
    })
}

fn reader_read(cx: &mut JsContext, t: JsValue, byob: bool, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| {
        if byob { byob_read(cx, t, cap, arg(a, 0), arg(a, 1)) } else { default_read(cx, t, cap) }
    })
}

/// The stream behind a reader of the given kind that still holds its lock.
fn locked_stream(cx: &mut JsContext, reader: JsValue, byob: bool) -> JsResult<u64> {
    let (vm, h) = host_parts(cx)?;
    let rid = h.receiver_id(vm, reader, HostClass::ReadableStreamReader)?;
    match h.host_stream_readers.get(&rid) {
        Some(r) if r.byob == byob => r.stream_id.ok_or_else(|| vm.type_error("Reader has released its lock")),
        _ => Err(vm.type_error("Illegal invocation")),
    }
}

fn default_read(cx: &mut JsContext, reader: JsValue, cap: Capability) -> JsResult<()> {
    let sid = locked_stream(cx, reader, false)?;
    read_stream(cx, sid, ReadRequest::Promise(cap))
}

/// `ReadableStreamDefaultReaderRead`, for whoever holds the stream's lock.
pub(crate) fn read_stream(cx: &mut JsContext, sid: u64, request: ReadRequest) -> JsResult<()> {
    let (status, error) = state(cx, sid, |vm, s| {
        s.disturbed = true;
        if s.status == StreamStatus::Readable { s.materialize(vm); }
        (s.status, s.stored_error)
    })?;
    match status {
        StreamStatus::Closed => fulfill_read(cx, sid, request, JsValue::UNDEFINED, true),
        StreamStatus::Errored => error_steps(cx, request, error),
        StreamStatus::Readable => pull_steps(cx, sid, request),
    }
}

fn fulfill_read(cx: &mut JsContext, sid: u64, request: ReadRequest, value: JsValue, done: bool) -> JsResult<()> {
    cx.root(value);
    request.root(cx);
    match request {
        ReadRequest::Promise(cap) => {
            let result = read_result(cx.vm, value, done);
            cx.root(result);
            cap.settle_stream(cx, Ok(result))?;
        }
        // The pipe watches the reader's `closed` promise.
        ReadRequest::Pipe(_) if done => {}
        ReadRequest::Pipe(pid) => crate::writable_stream_js::pipe_chunk(cx, pid, value)?,
        ReadRequest::Tee(holder) if done => tee::close_steps(cx, holder, value)?,
        ReadRequest::Tee(holder) => tee::chunk_steps(cx, holder, value)?,
        ReadRequest::Collect if done => finish_collector(cx, sid, Ok(()))?,
        ReadRequest::Collect => collect_chunk(cx, sid, value)?,
    }
    Ok(())
}

fn error_steps(cx: &mut JsContext, request: ReadRequest, error: JsValue) -> JsResult<()> {
    cx.root(error);
    request.root(cx);
    match request {
        ReadRequest::Promise(cap) => { cap.settle_stream(cx, Err(JsException::Thrown(error)))?; }
        ReadRequest::Tee(holder) => tee::error_steps(cx, holder)?,
        ReadRequest::Pipe(_) | ReadRequest::Collect => {}
    }
    Ok(())
}

fn take_requests(cx: &mut JsContext, sid: u64) -> JsResult<Vec<ReadRequest>> {
    let requests: Vec<_> = state(cx, sid, |_, s| s.read_requests.drain(..).collect())?;
    for r in &requests { r.root(cx); }
    Ok(requests)
}

fn shift_request(cx: &mut JsContext, sid: u64) -> JsResult<Option<ReadRequest>> {
    let request = state(cx, sid, |_, s| s.read_requests.pop_front())?;
    if let Some(r) = request { r.root(cx); }
    Ok(request)
}

fn release_lock(cx: &mut JsContext, rid: u64) -> JsResult<()> {
    let released = with_host(cx, |_, h| {
        let Some(r) = h.host_stream_readers.get_mut(&rid) else { return Ok(None) };
        let Some(sid) = r.stream_id.take() else { return Ok(None) };
        if let Some(s) = h.host_streams.get_mut(&sid) {
            s.reader_id = None;
            s.reader_obj = None;
            // `[[ReleaseSteps]]`: a BYOB fill in progress stays with the stream.
            if let Some(first) = s.pull_intos.front_mut() {
                first.reader = PullReader::Detached;
                s.pull_intos.truncate(1);
            }
        }
        Ok(Some(sid))
    })?;
    let Some(sid) = released else { return Ok(()) };
    let requests = take_requests(cx, sid)?;
    let error = type_error_value(cx, "Reader lock released")?;
    settle_lock(cx, Err(error), |h| Some(&mut h.host_stream_readers.get_mut(&rid)?.closed))?;
    for request in requests { error_steps(cx, request, error)?; }
    Ok(())
}

pub(crate) fn release_reader(cx: &mut JsContext, reader: JsValue) -> JsResult<()> {
    let rid = with_host(cx, |vm, h| h.receiver_id(vm, reader, HostClass::ReadableStreamReader))?;
    release_lock(cx, rid)
}

fn reader_release_lock(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    release_reader(cx, t)?;
    Ok(JsValue::UNDEFINED)
}

// ----- Cancel, close, error -----

fn stream_cancel(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let result = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, t, HostClass::ReadableStream)?;
        if h.host_streams[&sid].reader_id.is_some() {
            return Err(vm.type_error("Cannot cancel a locked stream"));
        }
        Ok(sid)
    }).and_then(|sid| cancel_stream(cx, sid, arg(a, 0)));
    or_rejected(cx, result)
}

fn reader_cancel(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let result = with_host(cx, |vm, h| {
        let rid = h.receiver_id(vm, t, HostClass::ReadableStreamReader)?;
        h.host_stream_readers[&rid].stream_id.ok_or_else(|| vm.type_error("Reader has released its lock"))
    }).and_then(|sid| cancel_stream(cx, sid, arg(a, 0)));
    or_rejected(cx, result)
}

/// `ReadableStreamCancel`: a promise for `undefined` once the source has cancelled.
pub(crate) fn cancel_stream(cx: &mut JsContext, sid: u64, reason: JsValue) -> JsResult<JsValue> {
    cx.root(reason);
    let (status, error) = state(cx, sid, |_, s| {
        s.disturbed = true;
        (s.status, s.stored_error)
    })?;
    match status {
        StreamStatus::Closed => return Capability::from_stream_result(cx, Ok(JsValue::UNDEFINED)),
        StreamStatus::Errored => return Capability::from_stream_result(cx, Err(JsException::Thrown(error))),
        StreamStatus::Readable => {}
    }
    let byob = byob_locked(cx, sid)?;
    let requests = if byob { take_requests(cx, sid)? } else { Vec::new() };
    let (cancel_fn, underlying) = with_host(cx, |vm, h| {
        let s = h.host_streams.get_mut(&sid).unwrap();
        s.discard_source(vm, sid, &mut h.host_aborts, &mut h.xhrs);
        Ok((s.cancel_fn, s.underlying))
    })?;
    if let Some(f) = cancel_fn { cx.root(JsValue::from_obj(f)); }
    cx.root(underlying);
    close_state(cx, sid)?;
    for request in requests { fulfill_read(cx, sid, request, JsValue::UNDEFINED, true)?; }
    state(cx, sid, |_, s| s.clear_algorithms())?;
    let result = invoke(cx, cancel_fn, underlying, &[reason])?;
    let done = JsValue::from_obj(cx.vm.new_native_fn("", 0, |_, _, _| Ok(JsValue::UNDEFINED), false));
    cx.root(done);
    transform::then(cx, result, done, JsValue::UNDEFINED)
}

/// `ReadableStreamClose`.
fn close_state(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let rid = with_host(cx, |_, h| {
        let s = h.host_streams.get_mut(&sid).unwrap();
        s.status = StreamStatus::Closed;
        s.close_requested = true;
        s.unfollow(sid, &mut h.host_aborts);
        Ok(s.reader_id)
    })?;
    if let Some(rid) = rid { settle_reader_closed(cx, rid, Ok(()))?; }
    if !byob_locked(cx, sid)? {
        // A pending collector read finishes the body here; an idle
        // collector finishes once its last chunk is in.
        for request in take_requests(cx, sid)? { fulfill_read(cx, sid, request, JsValue::UNDEFINED, true)?; }
    }
    Ok(())
}

/// `ReadableStreamDefaultControllerError` / `ReadableByteStreamControllerError`.
pub(crate) fn error_stream(cx: &mut JsContext, sid: u64, err: JsValue) -> JsResult<()> {
    cx.root(err);
    let rid = with_host(cx, |vm, h| {
        let Some(s) = h.host_streams.get_mut(&sid) else { return Ok(None) };
        if s.status != StreamStatus::Readable { return Ok(None); }
        s.status = StreamStatus::Errored;
        s.stored_error = err;
        s.discard_source(vm, sid, &mut h.host_aborts, &mut h.xhrs);
        s.clear_algorithms();
        Ok(Some(s.reader_id))
    })?;
    let Some(rid) = rid else { return Ok(()) };
    if let Some(rid) = rid { settle_reader_closed(cx, rid, Err(err))?; }
    for request in take_requests(cx, sid)? { error_steps(cx, request, err)?; }
    finish_collector(cx, sid, Err(JsException::Thrown(err)))
}

// ----- Controllers -----

fn ctrl_enqueue(cx: &mut JsContext, t: JsValue, byte: bool, chunk: JsValue) -> JsResult<JsValue> {
    let sid = controller_sid(cx, t, byte)?;
    if byte {
        let Some((buffer, _, len, _)) = view_parts(cx.vm, chunk) else { return Err(cx.vm.type_error("Byte stream requires an ArrayBufferView")) };
        if len == 0 || cx.vm.as_bytes_view(JsValue::from_obj(buffer)).is_none_or(|b| b.is_empty()) {
            return Err(cx.vm.type_error("Byte stream requires a nonempty attached view"));
        }
    }
    if !state(cx, sid, |_, s| s.can_close_or_enqueue())? { return Err(cx.vm.type_error("Stream cannot enqueue")); }
    enqueue_chunk(cx, sid, chunk)?;
    Ok(JsValue::UNDEFINED)
}

/// `enqueue(chunk, { transfer })`: the chunk to queue. An owning stream queues a copy that
/// holds the transferred values; other streams take no transfer list.
fn enqueue_options(cx: &mut JsContext, t: JsValue, chunk: JsValue, options: JsValue) -> JsResult<JsValue> {
    let sid = controller_sid(cx, t, false)?;
    if !options.is_nullish() && !options.is_object() { return Err(cx.vm.type_error("enqueue options must be an object")); }
    let transfer = option(cx, options, "transfer")?;
    cx.root(transfer);
    let (owning, open) = state(cx, sid, |_, s| (s.owning, s.can_close_or_enqueue()))?;
    if !owning {
        if !transfer.is_undefined() {
            let mut any = false;
            crate::web_apis::for_each_iterable(cx, transfer, |_, _| { any = true; Ok(()) })?;
            if any { return Err(cx.vm.type_error("Only an owning stream takes a transfer list")); }
        }
        return Ok(chunk);
    }
    if !open { return Ok(chunk); }
    match owned_copy(cx, chunk, transfer) {
        Err(JsException::Thrown(e)) => {
            cx.root(e);
            error_stream(cx, sid, e)?;
            Err(JsException::Thrown(e))
        }
        copy => copy,
    }
}

/// A structured clone of `chunk` in the current window, moving the values of `transfer`.
fn owned_copy(cx: &mut JsContext, chunk: JsValue, transfer: JsValue) -> JsResult<JsValue> {
    let (copy, ports) = crate::structured_wire::clone_with_ports(cx, chunk, transfer)?;
    cx.root(copy);
    with_host(cx, |_, h| { crate::messaging_js::take_ports(h, &ports); Ok(()) })?;
    Ok(copy)
}

pub(crate) fn enqueue_chunk(cx: &mut JsContext, sid: u64, chunk: JsValue) -> JsResult<()> {
    cx.root(chunk);
    let (open, byte) = state(cx, sid, |_, s| (s.can_close_or_enqueue(), s.byte_stream))?;
    if !open { return Ok(()); }
    if byte { byte_enqueue(cx, sid, chunk)?; } else { default_enqueue(cx, sid, chunk)?; }
    drive_collector(cx, sid)
}

fn default_enqueue(cx: &mut JsContext, sid: u64, chunk: JsValue) -> JsResult<()> {
    let (direct, size) = state(cx, sid, |_, s| (!s.read_requests.is_empty(), s.strategy.size))?;
    if direct {
        let request = shift_request(cx, sid)?.unwrap();
        fulfill_read(cx, sid, request, chunk, false)?;
    } else {
        let n = match transform::chunk_size(cx, size, chunk) {
            Ok(n) => n,
            Err(JsException::Thrown(e)) => {
                cx.root(e);
                error_stream(cx, sid, e)?;
                return Err(JsException::Thrown(e));
            }
            Err(e) => return Err(e),
        };
        state(cx, sid, |_, s| {
            if s.status == StreamStatus::Readable {
                s.queue.push_back((chunk, n));
                s.queue_total += n;
            }
        })?;
    }
    pull_if_needed(cx, sid)
}

fn ctrl_close(cx: &mut JsContext, t: JsValue, byte: bool) -> JsResult<JsValue> {
    let sid = controller_sid(cx, t, byte)?;
    if !state(cx, sid, |_, s| s.can_close_or_enqueue())? { return Err(cx.vm.type_error("Cannot close a closed or errored stream")); }
    close_stream(cx, sid)?;
    Ok(JsValue::UNDEFINED)
}

/// The controller's `close()`: queued chunks are still delivered.
pub(crate) fn close_stream(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let (now, partial) = state(cx, sid, |_, s| {
        if !s.can_close_or_enqueue() { return (false, false); }
        let drained = s.queue.is_empty() && s.bytes.is_empty();
        if drained && s.pull_intos.front().is_some_and(|d| d.filled % d.element != 0) { return (false, true); }
        s.close_requested = true;
        (drained, false)
    })?;
    if partial {
        let error = type_error_value(cx, "Byte stream closed with a partial element")?;
        error_stream(cx, sid, error)?;
        return Err(JsException::Thrown(error));
    }
    if now {
        state(cx, sid, |_, s| s.clear_algorithms())?;
        close_state(cx, sid)?;
    }
    Ok(())
}

fn ctrl_error(cx: &mut JsContext, t: JsValue, byte: bool, error: JsValue) -> JsResult<JsValue> {
    let sid = controller_sid(cx, t, byte)?;
    error_stream(cx, sid, error)?;
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn pull_if_needed(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    if state(cx, sid, |_, s| s.blob_source.is_some())? { return pull_blob(cx, sid); }
    if with_host(cx, |_, h| {
        let s = h.host_streams.get_mut(&sid).unwrap();
        if !s.should_pull() { return Ok(true); }
        let Some(net) = &mut s.network else { return Ok(false) };
        if let Some(body) = net.body.take() {
            h.xhrs.reads.insert(net.id, (sid, s.controller_obj, net.owner));
            h.worker.pull(net.id, body);
        }
        Ok(true)
    })? { return Ok(()); }
    let job = state(cx, sid, |_, s| {
        if !s.should_pull() { return None; }
        let pull_fn = s.pull_fn?;
        if s.pulling { s.pull_again = true; return None; }
        s.pulling = true;
        Some((pull_fn, s.underlying, JsValue::from_obj(s.controller_obj)))
    })?;
    let Some((pull_fn, underlying, ctrl)) = job else { return Ok(()) };
    cx.root(ctrl);
    let p = invoke(cx, Some(pull_fn), underlying, &[ctrl])?;
    react(cx, p, |cx, _, a| {
        let sid = with_host(cx, |vm, h| h.receiver_id(vm, arg(a, 0), HostClass::ReadableStreamController))?;
        let again = state(cx, sid, |_, s| {
            s.pulling = false;
            std::mem::take(&mut s.pull_again)
        })?;
        if again { pull_if_needed(cx, sid)?; }
        Ok(JsValue::UNDEFINED)
    }, source_failed, &[ctrl])?;
    Ok(())
}

/// `[[PullSteps]]` of both controllers.
fn pull_steps(cx: &mut JsContext, sid: u64, request: ReadRequest) -> JsResult<()> {
    let (byte, queued, auto) = state(cx, sid, |_, s| (s.byte_stream, !s.queue.is_empty() || !s.bytes.is_empty(), s.auto_allocate))?;
    if byte {
        if queued { return fill_request_from_queue(cx, sid, request); }
        if let Some(size) = auto {
            if let Err(e) = cx.vm.check_alloc(size) {
                let e = thrown(e)?;
                return error_steps(cx, request, e);
            }
            state(cx, sid, |vm, s| {
                let buffer = vm.new_array_buffer(vec![0; size]);
                s.pull_intos.push_back(PullInto { buffer, buffer_len: size, offset: 0, length: size, filled: 0, min_fill: 1,
                    element: 1, kind: Some(TypedArrayKind::Uint8), reader: PullReader::Default });
            })?;
        }
    } else if queued {
        let (chunk, drained) = state(cx, sid, |_, s| {
            let (chunk, size) = s.queue.pop_front().unwrap();
            // Rounding may leave a remainder; only a negative one is cleared.
            s.queue_total = (s.queue_total - size).max(0.);
            (chunk, s.close_requested && s.queue.is_empty())
        })?;
        cx.root(chunk);
        if drained {
            state(cx, sid, |_, s| s.clear_algorithms())?;
            close_state(cx, sid)?;
        } else {
            pull_if_needed(cx, sid)?;
        }
        return fulfill_read(cx, sid, request, chunk, false);
    }
    state(cx, sid, |_, s| s.read_requests.push_back(request))?;
    pull_if_needed(cx, sid)
}

// ----- Byte controller -----

fn view_parts(vm: &Vm, v: JsValue) -> Option<(ObjId, usize, usize, Option<TypedArrayKind>)> {
    let obj = v.as_obj()?;
    if let Some(view) = vm.typed_array_info(obj) {
        Some((view.buffer, view.byte_offset, view.len.checked_mul(view.kind.elem_size())?, Some(view.kind)))
    } else {
        let view = vm.data_view_info(obj)?;
        Some((view.buffer, view.byte_offset, view.byte_len, None))
    }
}

fn make_view(vm: &mut Vm, buffer: ObjId, offset: usize, bytes: usize, kind: Option<TypedArrayKind>) -> ObjId {
    match kind {
        Some(kind) => vm.alloc_typed_array(kind, buffer, offset, bytes / kind.elem_size()),
        None => vm.alloc_data_view(buffer, offset, bytes),
    }
}

/// `TransferArrayBuffer`.
fn transfer(vm: &mut Vm, buffer: ObjId) -> JsResult<ObjId> {
    let bytes = vm.take_transferable_array_buffer(buffer).ok_or_else(|| vm.type_error("Cannot transfer the ArrayBuffer"))?;
    Ok(vm.new_array_buffer(bytes))
}

fn copy_bytes(vm: &Vm, buffer: ObjId, offset: usize, len: usize) -> Vec<u8> {
    vm.as_bytes_view(JsValue::from_obj(buffer)).and_then(|b| b.get(offset..offset + len)).map_or_else(Vec::new, <[u8]>::to_vec)
}

fn queue_copy(vm: &mut Vm, s: &mut StreamState, buffer: ObjId, offset: usize, len: usize) {
    let data = copy_bytes(vm, buffer, offset, len);
    let buffer = vm.new_array_buffer(data);
    s.bytes.push_back(ByteChunk { buffer, offset: 0, len });
    s.queue_total += len as f64;
}

/// `ReadableByteStreamControllerFillPullIntoDescriptorFromQueue`.
fn fill_from_queue(vm: &mut Vm, s: &mut StreamState, d: &mut PullInto) -> bool {
    let max_copy = (s.queue_total as usize).min(d.length - d.filled);
    let max_filled = d.filled + max_copy;
    let aligned = max_filled - max_filled % d.element;
    let (mut remaining, ready) = if aligned >= d.min_fill { (aligned - d.filled, true) } else { (max_copy, false) };
    while remaining > 0 {
        let head = s.bytes.front_mut().expect("queued bytes");
        let n = remaining.min(head.len);
        let data = copy_bytes(vm, head.buffer, head.offset, n);
        let start = d.offset + d.filled;
        vm.array_buffer_bytes_mut(d.buffer).expect("owned BYOB buffer")[start..start + n].copy_from_slice(&data);
        head.offset += n;
        head.len -= n;
        if head.len == 0 { s.bytes.pop_front(); }
        s.queue_total -= n as f64;
        d.filled += n;
        remaining -= n;
    }
    ready
}

fn process_pull_intos(vm: &mut Vm, s: &mut StreamState) -> Vec<PullInto> {
    let mut done = Vec::new();
    while s.queue_total > 0. {
        let Some(mut d) = s.pull_intos.pop_front() else { break };
        if fill_from_queue(vm, s, &mut d) {
            done.push(d);
        } else {
            s.pull_intos.push_front(d);
            break;
        }
    }
    done
}

fn convert(cx: &mut JsContext, d: PullInto) -> JsResult<JsValue> {
    let buffer = transfer(cx.vm, d.buffer)?;
    let view = JsValue::from_obj(make_view(cx.vm, buffer, d.offset, d.filled, d.kind));
    Ok(cx.root(view))
}

/// `ReadableByteStreamControllerCommitPullIntoDescriptor`.
fn commit(cx: &mut JsContext, sid: u64, d: PullInto) -> JsResult<()> {
    let done = state(cx, sid, |_, s| s.status == StreamStatus::Closed)?;
    let view = convert(cx, d)?;
    let Some(request) = shift_request(cx, sid)? else { return Ok(()) };
    fulfill_read(cx, sid, request, view, done)
}

fn commit_all(cx: &mut JsContext, sid: u64, descriptors: Vec<PullInto>) -> JsResult<()> {
    for d in &descriptors { cx.root(JsValue::from_obj(d.buffer)); }
    for d in descriptors { commit(cx, sid, d)?; }
    Ok(())
}

/// `ReadableByteStreamControllerHandleQueueDrain`.
fn queue_drained(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    if state(cx, sid, |_, s| s.queue_total == 0. && s.close_requested)? {
        state(cx, sid, |_, s| s.clear_algorithms())?;
        close_state(cx, sid)
    } else {
        pull_if_needed(cx, sid)
    }
}

fn fill_request_from_queue(cx: &mut JsContext, sid: u64, request: ReadRequest) -> JsResult<()> {
    request.root(cx);
    let chunk = state(cx, sid, |vm, s| {
        let c = s.bytes.pop_front().expect("queued bytes");
        s.queue_total -= c.len as f64;
        JsValue::from_obj(make_view(vm, c.buffer, c.offset, c.len, Some(TypedArrayKind::Uint8)))
    })?;
    cx.root(chunk);
    queue_drained(cx, sid)?;
    fulfill_read(cx, sid, request, chunk, false)
}

/// `ReadableByteStreamControllerEnqueue`.
fn byte_enqueue(cx: &mut JsContext, sid: u64, chunk: JsValue) -> JsResult<()> {
    let Some((buffer, offset, len, _)) = view_parts(cx.vm, chunk) else { return Err(cx.vm.type_error("Byte stream requires an ArrayBufferView")) };
    let buffer = transfer(cx.vm, buffer)?;
    cx.root(JsValue::from_obj(buffer));
    let detached = state(cx, sid, |vm, s| {
        if let Some(first) = s.pull_intos.front().copied() {
            let buffer = transfer(vm, first.buffer)?;
            s.pull_intos[0].buffer = buffer;
            s.invalidate_byob_request(vm);
            if first.reader == PullReader::Detached {
                if first.filled > 0 { queue_copy(vm, s, buffer, first.offset, first.filled); }
                s.pull_intos.pop_front();
            }
        }
        Ok::<_, JsException>(())
    })?;
    detached?;
    let push = move |s: &mut StreamState| {
        s.bytes.push_back(ByteChunk { buffer, offset, len });
        s.queue_total += len as f64;
    };
    let byob = byob_locked(cx, sid)?;
    let locked = state(cx, sid, |_, s| s.reader_id.is_some())?;
    if locked && !byob {
        // Reads that were already waiting are served from the queue first.
        while state(cx, sid, |_, s| s.queue_total > 0. && !s.read_requests.is_empty())? {
            let request = shift_request(cx, sid)?.unwrap();
            fill_request_from_queue(cx, sid, request)?;
        }
        if !state(cx, sid, |_, s| !s.read_requests.is_empty())? {
            state(cx, sid, |_, s| push(s))?;
        } else {
            let request = shift_request(cx, sid)?.unwrap();
            state(cx, sid, |_, s| { s.pull_intos.pop_front(); })?;
            let view = JsValue::from_obj(make_view(cx.vm, buffer, offset, len, Some(TypedArrayKind::Uint8)));
            cx.root(view);
            fulfill_read(cx, sid, request, view, false)?;
        }
    } else if byob {
        let done = state(cx, sid, |vm, s| {
            push(s);
            process_pull_intos(vm, s)
        })?;
        commit_all(cx, sid, done)?;
    } else {
        state(cx, sid, |_, s| push(s))?;
    }
    pull_if_needed(cx, sid)
}

/// The BYOB reader's `read(view, {min})`, which is `ReadableByteStreamControllerPullInto`.
fn byob_read(cx: &mut JsContext, reader: JsValue, cap: Capability, view: JsValue, options: JsValue) -> JsResult<()> {
    with_host(cx, |vm, h| h.receiver_id(vm, reader, HostClass::ReadableStreamReader))?;
    let Some((buffer, offset, length, kind)) = view_parts(cx.vm, view) else { return Err(cx.vm.type_error("BYOB read requires an ArrayBufferView")) };
    let buffer_len = cx.vm.as_bytes_view(JsValue::from_obj(buffer)).map_or(0, <[u8]>::len);
    if length == 0 || buffer_len == 0 { return Err(cx.vm.type_error("Invalid BYOB view")); }
    if !options.is_nullish() && !options.is_object() { return Err(cx.vm.type_error("read options must be an object")); }
    let min = option(cx, options, "min")?;
    let min = if min.is_undefined() { 1. } else { cx.to_number(min)?.trunc() };
    if !min.is_finite() || !(0.0..9007199254740992.0).contains(&min) || min == 0. { return Err(cx.vm.type_error("Invalid minimum")); }
    let element = kind.map_or(1, |k| k.elem_size());
    if min as usize > length / element { return Err(cx.vm.range_error("Minimum exceeds the view")); }
    let sid = locked_stream(cx, reader, true)?;
    let (status, error) = state(cx, sid, |vm, s| {
        s.disturbed = true;
        if s.status == StreamStatus::Readable { s.materialize(vm); }
        (s.status, s.stored_error)
    })?;
    let request = ReadRequest::Promise(cap);
    if status == StreamStatus::Errored { return error_steps(cx, request, error); }
    pull_into(cx, sid, request, PullInto { buffer, buffer_len, offset, length, filled: 0, min_fill: min as usize * element,
        element, kind, reader: PullReader::Byob })
}

/// `ReadableStreamBYOBReaderRead` with a minimum of one element.
fn read_into(cx: &mut JsContext, sid: u64, request: ReadRequest, view: JsValue) -> JsResult<()> {
    let Some((buffer, offset, length, kind)) = view_parts(cx.vm, view) else { return Err(cx.vm.type_error("BYOB read requires an ArrayBufferView")) };
    let buffer_len = cx.vm.as_bytes_view(JsValue::from_obj(buffer)).map_or(0, <[u8]>::len);
    let element = kind.map_or(1, |k| k.elem_size());
    let (status, error) = state(cx, sid, |_, s| { s.disturbed = true; (s.status, s.stored_error) })?;
    if status == StreamStatus::Errored { return error_steps(cx, request, error); }
    pull_into(cx, sid, request, PullInto { buffer, buffer_len, offset, length, filled: 0, min_fill: element, element, kind, reader: PullReader::Byob })
}

fn pull_into(cx: &mut JsContext, sid: u64, request: ReadRequest, mut d: PullInto) -> JsResult<()> {
    request.root(cx);
    d.buffer = match transfer(cx.vm, d.buffer) {
        Ok(b) => b,
        Err(e) => { let e = thrown(e)?; return error_steps(cx, request, e); }
    };
    cx.root(JsValue::from_obj(d.buffer));
    enum Next { Wait, Pull, Closed, Filled(PullInto), Partial }
    let next = state(cx, sid, |vm, s| {
        if !s.pull_intos.is_empty() {
            s.pull_intos.push_back(d);
            s.read_requests.push_back(request);
            return Next::Wait;
        }
        if s.status == StreamStatus::Closed { return Next::Closed; }
        if s.queue_total > 0. {
            if fill_from_queue(vm, s, &mut d) { return Next::Filled(d); }
            if s.close_requested { return Next::Partial; }
        }
        s.pull_intos.push_back(d);
        s.read_requests.push_back(request);
        Next::Pull
    })?;
    match next {
        Next::Wait => Ok(()),
        Next::Pull => pull_if_needed(cx, sid),
        Next::Closed => {
            let view = convert(cx, d)?;
            fulfill_read(cx, sid, request, view, true)
        }
        Next::Filled(d) => {
            let view = convert(cx, d)?;
            queue_drained(cx, sid)?;
            fulfill_read(cx, sid, request, view, false)
        }
        Next::Partial => {
            let error = type_error_value(cx, "Byte stream closed with a partial element")?;
            error_stream(cx, sid, error)?;
            error_steps(cx, request, error)
        }
    }
}

fn install_byob(vm: &mut Vm, h: &WebHost) {
    accessor(vm, h.bootstrap_root_proto("ReadableByteStreamController"), "byobRequest", Some(byob_request), None);
    let proto = h.bootstrap_root_proto("ReadableStreamBYOBRequest");
    accessor(vm, proto, "view", Some(|cx, t, _| with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::ReadableStreamBYOBRequest)?;
        let view = internal(vm, t, 1);
        Ok(if view.is_undefined() { JsValue::NULL } else { view })
    })), None);
    method(vm, proto, "respond", 1, |cx, t, a| {
        with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::ReadableStreamBYOBRequest))?;
        let n = cx.to_number(arg(a, 0))?.trunc();
        if !n.is_finite() || !(0.0..9007199254740992.0).contains(&n) { return Err(cx.vm.type_error("Invalid bytesWritten")); }
        respond(cx, t, Some(n as usize), JsValue::UNDEFINED)
    });
    method(vm, proto, "respondWithNewView", 1, |cx, t, a| respond(cx, t, None, arg(a, 0)));
}

fn byob_request(cx: &mut JsContext, ctrl: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let sid = controller_sid(cx, ctrl, true)?;
    let (vm, h) = host_parts(cx)?;
    let s = &h.host_streams[&sid];
    if let Some(obj) = s.byob_request { return Ok(JsValue::from_obj(obj)); }
    let Some(d) = s.pull_intos.front().copied() else { return Ok(JsValue::NULL) };
    let view = make_view(vm, d.buffer, d.offset + d.filled, d.length - d.filled, Some(TypedArrayKind::Uint8));
    let obj = h.alloc(vm, HostClass::ReadableStreamBYOBRequest, sid, vec![ctrl, JsValue::from_obj(view)]);
    h.host_streams.get_mut(&sid).unwrap().byob_request = obj.as_obj();
    Ok(obj)
}

/// `respond(bytesWritten)` when `count` is given, else `respondWithNewView(view)`.
fn respond(cx: &mut JsContext, request: JsValue, count: Option<usize>, view: JsValue) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, request, HostClass::ReadableStreamBYOBRequest))?;
    let parts = if count.is_none() {
        let Some(parts) = view_parts(cx.vm, view) else { return Err(cx.vm.type_error("Expected an ArrayBufferView")) };
        Some(parts)
    } else { None };
    if internal(cx.vm, request, 0).is_undefined() { return Err(cx.vm.type_error("Inactive BYOB request")); }
    respond_stream(cx, sid, count, parts)?;
    Ok(JsValue::UNDEFINED)
}

fn respond_stream(cx: &mut JsContext, sid: u64, count: Option<usize>, parts: Option<(ObjId, usize, usize, Option<TypedArrayKind>)>) -> JsResult<()> {
    let n = state(cx, sid, |vm, s| {
        let Some(d) = s.pull_intos.front().copied() else { return Err(vm.type_error("Inactive BYOB request")) };
        let closed = s.status == StreamStatus::Closed;
        let (buffer, n) = match parts {
            None => {
                let n = count.unwrap();
                if vm.as_bytes_view(JsValue::from_obj(d.buffer)).is_none() { return Err(vm.type_error("The BYOB buffer is detached")); }
                if closed != (n == 0) { return Err(vm.type_error("Invalid bytesWritten for the stream state")); }
                if n > d.length - d.filled { return Err(vm.range_error("bytesWritten exceeds the view")); }
                (d.buffer, n)
            }
            Some((buffer, offset, n, _)) => {
                let Some(len) = vm.as_bytes_view(JsValue::from_obj(buffer)).map(<[u8]>::len) else { return Err(vm.type_error("The view is detached")) };
                if closed != (n == 0) { return Err(vm.type_error("Invalid view length for the stream state")); }
                if offset != d.offset + d.filled || len != d.buffer_len || n > d.length - d.filled {
                    return Err(vm.range_error("Incompatible BYOB view"));
                }
                (buffer, n)
            }
        };
        let buffer = transfer(vm, buffer)?;
        s.pull_intos[0].buffer = buffer;
        Ok(n)
    })??;
    respond_internal(cx, sid, n)?;
    drive_collector(cx, sid)
}

fn respond_internal(cx: &mut JsContext, sid: u64, n: usize) -> JsResult<()> {
    let byob = byob_locked(cx, sid)?;
    let done = state(cx, sid, |vm, s| {
        s.invalidate_byob_request(vm);
        if s.status == StreamStatus::Closed {
            if s.pull_intos.front().is_some_and(|d| d.reader == PullReader::Detached) { s.pull_intos.pop_front(); }
            let count = if byob { s.read_requests.len().min(s.pull_intos.len()) } else { 0 };
            return s.pull_intos.drain(..count).collect();
        }
        let Some(d) = s.pull_intos.front_mut() else { return Vec::new() };
        d.filled += n;
        let mut d = *d;
        if d.reader == PullReader::Detached {
            if d.filled > 0 { queue_copy(vm, s, d.buffer, d.offset, d.filled); }
            s.pull_intos.pop_front();
            return process_pull_intos(vm, s);
        }
        if d.filled < d.min_fill { return Vec::new(); }
        s.pull_intos.pop_front();
        let rest = d.filled % d.element;
        if rest > 0 {
            queue_copy(vm, s, d.buffer, d.offset + d.filled - rest, rest);
            d.filled -= rest;
        }
        let mut done = vec![d];
        done.extend(process_pull_intos(vm, s));
        done
    })?;
    commit_all(cx, sid, done)?;
    pull_if_needed(cx, sid)
}

// ----- Tee -----

/// Split a byte-backed body without retaining the original stream's
/// allocation. Each branch follows the same fetch signal independently.
fn split_buffered(vm: &mut Vm, h: &mut WebHost, stream: ObjId) -> JsResult<Option<(ObjId, ObjId)>> {
    let sid = h.receiver_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)?;
    let source = &h.host_streams[&sid];
    if source.reader_id.is_some() { return Err(vm.type_error("Cannot tee a locked stream")); }
    // An untouched blob body: both branches read the same backing.
    if let Some(blob) = source.blob_source.as_ref().filter(|_| !source.disturbed && source.queue_total == 0.).map(BlobSource::rest) {
        h.host_streams.get_mut(&sid).unwrap().blob_source = None;
        finish_byte_source(h, sid);
        return Ok(Some((blob_stream(vm, h, blob.clone()), blob_stream(vm, h, blob))));
    }
    // An untouched or aborted Fetch body splits at once, so a text stream made
    // from a branch sees its bytes or its error. Script streams use the standard's tee.
    if source.bytes_source.is_none() && !(source.status == StreamStatus::Errored && source.byte_stream) { return Ok(None); }
    if let Some((bytes, off)) = &source.bytes_source { vm.check_alloc(bytes.len() - *off)?; }
    let signal = source.fetch_signal;
    let error = (source.status == StreamStatus::Errored).then_some((source.stored_error, source.byte_stream));
    let bytes = finish_byte_source(h, sid);
    let mut branch = |data| {
        if let Some((e, byte_stream)) = error {
            errored_stream(vm, h, e, byte_stream)
        } else {
            response_stream(vm, h, data, signal)
        }
    };
    Ok(Some((branch(bytes.clone()), branch(bytes))))
}

pub(crate) fn split_body(cx: &mut JsContext, stream: ObjId, clone_second: bool) -> JsResult<(ObjId, ObjId)> {
    if let Some(pair) = with_host(cx, |vm, h| split_buffered(vm, h, stream))? {
        return Ok(pair);
    }
    tee::split(cx, stream, clone_second)
}

fn stream_tee(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    in_stream_realm(cx, t, |cx| {
        let (a, b) = split_body(cx, t.as_obj().unwrap(), false)?;
        Ok(JsValue::from_obj(cx.vm.new_array(vec![JsValue::from_obj(a), JsValue::from_obj(b)])))
    })
}

// ----- Async iteration -----
//
// The iterator's `next` and `return` are bound to its reader and to a state object no script
// can reach, which holds the operation in flight and whether iteration is over.

/// The prototype table's name for `ReadableStream`'s async iterator prototype.
const ASYNC_ITERATOR: &str = "ReadableStream AsyncIterator";

fn stream_values(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let options = arg(a, 0);
    let prevent = option(cx, options, "preventCancel")?;
    let prevent = JsValue::from_bool(cx.vm.truthy(prevent));
    let reader = acquire_reader(cx, t, false)?;
    cx.root(reader);
    let state = JsValue::from_obj(cx.vm.new_object());
    cx.root(state);
    let target = state.as_obj().unwrap();
    field(cx.vm, target, "reader", reader);
    field(cx.vm, target, "preventCancel", prevent);
    let (proto, record) = with_host(cx, |vm, h| {
        Ok((h.proto(vm, ASYNC_ITERATOR), h.writable_streams.strategies.as_ref().unwrap().iterator_record))
    })?;
    let iterator = cx.vm.alloc_ordinary(Some(proto));
    cx.vm.define_value(iterator, record, state, PropFlags::NONE);
    Ok(JsValue::from_obj(iterator))
}

/// Runs `step` after the iterator's previous operation and returns its promise.
fn after_ongoing(cx: &mut JsContext, state: JsValue, step: JsValue) -> JsResult<JsValue> {
    let ongoing = prop(cx, state, "ongoing")?;
    let p = if ongoing.is_undefined() {
        let result = cx.call(step, JsValue::UNDEFINED, &[]);
        Capability::from_stream_result(cx, result)?
    } else {
        transform::then(cx, ongoing, step, step)?
    };
    cx.root(p);
    field(cx.vm, state.as_obj().unwrap(), "ongoing", p);
    Ok(p)
}

/// The reader and record behind the async iterator `this`.
fn iterator_slots(cx: &mut JsContext, this: JsValue) -> JsResult<(JsValue, JsValue)> {
    let record = with_host(cx, |_, h| Ok(h.writable_streams.strategies.as_ref().unwrap().iterator_record))?;
    let state = match this.as_obj().and_then(|o| cx.vm.get_own(o, record)) {
        Some((makepad_js::object::SlotValue::Data(state), _)) => Some(state),
        _ => None,
    };
    let Some(state) = state else { return Err(cx.vm.type_error("Not a ReadableStream async iterator")) };
    Ok((prop(cx, state, "reader")?, state))
}

fn iterator_next(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (reader, state) = match iterator_slots(cx, this) {
        Ok(slots) => slots,
        Err(e) => return Capability::from_stream_result(cx, Err(e)),
    };
    let step = transform::bound(cx, iterator_next_step, &[reader, state]);
    after_ongoing(cx, state, step)
}

fn iterator_next_step(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (reader, state) = (arg(a, 0), arg(a, 1));
    let finished = prop(cx, state, "finished")?;
    if cx.vm.truthy(finished) { return Ok(read_result(cx.vm, JsValue::UNDEFINED, true)); }
    let read = reader_read(cx, reader, false, &[])?;
    cx.root(read);
    let ok = transform::bound(cx, iterator_read, &[reader, state]);
    let failed = transform::bound(cx, iterator_read_failed, &[reader, state]);
    transform::then(cx, read, ok, failed)
}

fn end_iteration(cx: &mut JsContext, reader: JsValue, state: JsValue) -> JsResult<()> {
    field(cx.vm, state.as_obj().unwrap(), "finished", JsValue::TRUE);
    release_reader(cx, reader)?;
    Ok(())
}

fn iterator_read(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let result = arg(a, 2);
    let done = prop(cx, result, "done")?;
    if cx.vm.truthy(done) { end_iteration(cx, arg(a, 0), arg(a, 1))?; }
    Ok(result)
}

fn iterator_read_failed(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    end_iteration(cx, arg(a, 0), arg(a, 1))?;
    Err(JsException::Thrown(arg(a, 2)))
}

fn iterator_return(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let value = arg(a, 0);
    let (reader, state) = match iterator_slots(cx, this) {
        Ok(slots) => slots,
        Err(e) => return Capability::from_stream_result(cx, Err(e)),
    };
    let prevent = prop(cx, state, "preventCancel")?;
    let step = transform::bound(cx, iterator_return_step, &[reader, state, prevent, value]);
    after_ongoing(cx, state, step)
}

fn iterator_return_step(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (reader, state, value) = (arg(a, 0), arg(a, 1), arg(a, 3));
    let finished = prop(cx, state, "finished")?;
    if cx.vm.truthy(finished) { return Ok(read_result(cx.vm, value, true)); }
    let canceled = if cx.vm.truthy(arg(a, 2)) { None } else { Some(reader_cancel(cx, reader, &[value])?) };
    if let Some(p) = canceled { cx.root(p); }
    end_iteration(cx, reader, state)?;
    let Some(p) = canceled else { return Ok(read_result(cx.vm, value, true)) };
    let give = transform::bound(cx, |cx, _, a| Ok(read_result(cx.vm, arg(a, 0), true)), &[value]);
    transform::then(cx, p, give, JsValue::UNDEFINED)
}

// ----- ReadableStream.from -----

fn method_of(cx: &mut JsContext, obj: JsValue, key: Atom) -> JsResult<Option<JsValue>> {
    let f = cx.get_v(obj, key)?;
    if f.is_nullish() { return Ok(None); }
    if !cx.vm.is_callable(f) { return Err(cx.vm.type_error("Iterator method is not callable")); }
    cx.root(f);
    Ok(Some(f))
}

fn stream_from(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let source = arg(a, 0);
    if !source.is_object() { return Err(cx.vm.type_error("ReadableStream.from needs an iterable object")); }
    let (method, sync) = match method_of(cx, source, Atom::SYM_ASYNC_ITERATOR)? {
        Some(f) => (f, false),
        None => match method_of(cx, source, Atom::SYM_ITERATOR)? {
            Some(f) => (f, true),
            None => return Err(cx.vm.type_error("ReadableStream.from needs an iterable")),
        },
    };
    let iterator = cx.call(method, source, &[])?;
    if !iterator.is_object() { return Err(cx.vm.type_error("The iterator is not an object")); }
    cx.root(iterator);
    let next = prop(cx, iterator, "next")?;
    cx.root(next);
    let sync = JsValue::from_bool(sync);
    let pull = transform::bound(cx, from_pull, &[iterator, next, sync]).as_obj();
    let cancel = transform::bound(cx, from_cancel, &[iterator]).as_obj();
    let (_, stream) = native_readable(cx, false, QueueStrategy::count(0.), JsValue::UNDEFINED, pull, cancel, JsValue::UNDEFINED)?;
    Ok(JsValue::from_obj(stream))
}

/// Hands an iterator result's value to the stream, unless it stopped accepting meanwhile.
fn from_deliver(cx: &mut JsContext, ctrl: JsValue, done: bool, value: JsValue) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, ctrl, HostClass::ReadableStreamController))?;
    if state(cx, sid, |_, s| s.can_close_or_enqueue())? {
        if done { close_stream(cx, sid)?; } else { enqueue_chunk(cx, sid, value)?; }
    }
    Ok(JsValue::UNDEFINED)
}

fn iterator_result(cx: &mut JsContext, result: JsValue) -> JsResult<(bool, JsValue)> {
    if !result.is_object() { return Err(cx.vm.type_error("The iterator result is not an object")); }
    let done = prop(cx, result, "done")?;
    let done = cx.vm.truthy(done);
    let value = prop(cx, result, "value")?;
    cx.root(value);
    Ok((done, value))
}

fn from_pull(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (iterator, next, ctrl) = (arg(a, 0), arg(a, 1), arg(a, 3));
    let result = cx.call(next, iterator, &[])?;
    cx.root(result);
    if cx.vm.truthy(arg(a, 2)) {
        // A sync iterator's values are awaited, its results are not.
        let (done, value) = iterator_result(cx, result)?;
        let value = Capability::from_stream_result(cx, Ok(value))?;
        let deliver = transform::bound(cx, |cx, _, a| {
            let done = cx.vm.truthy(arg(a, 1));
            from_deliver(cx, arg(a, 0), done, arg(a, 2))
        }, &[ctrl, JsValue::from_bool(done)]);
        transform::then(cx, value, deliver, JsValue::UNDEFINED)
    } else {
        let result = Capability::from_stream_result(cx, Ok(result))?;
        let deliver = transform::bound(cx, |cx, _, a| {
            let (done, value) = iterator_result(cx, arg(a, 1))?;
            from_deliver(cx, arg(a, 0), done, value)
        }, &[ctrl]);
        transform::then(cx, result, deliver, JsValue::UNDEFINED)
    }
}

fn from_cancel(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (iterator, reason) = (arg(a, 0), arg(a, 1));
    let key = cx.vm.atoms.intern("return");
    let Some(finish) = method_of(cx, iterator, key)? else { return Ok(JsValue::UNDEFINED) };
    let result = cx.call(finish, iterator, &[reason])?;
    let result = Capability::from_stream_result(cx, Ok(result))?;
    let check = transform::bound(cx, |cx, _, a| iterator_result_object(cx, arg(a, 0)), &[]);
    transform::then(cx, result, check, JsValue::UNDEFINED)
}

fn iterator_result_object(cx: &mut JsContext, result: JsValue) -> JsResult<JsValue> {
    if !result.is_object() { return Err(cx.vm.type_error("The iterator result is not an object")); }
    Ok(JsValue::UNDEFINED)
}

// ----- Queuing strategies -----

fn install_strategies(vm: &mut Vm, h: &mut WebHost) {
    let high_water_mark = vm.atoms.new_private("highWaterMark".into());
    let count = crate::messaging_js::define_interface(vm, h, "CountQueuingStrategy", "", |cx, _, a| {
        new_strategy(cx, "CountQueuingStrategy", arg(a, 0))
    });
    let bytes = crate::messaging_js::define_interface(vm, h, "ByteLengthQueuingStrategy", "", |cx, _, a| {
        new_strategy(cx, "ByteLengthQueuingStrategy", arg(a, 0))
    });
    let iterator_proto = vm.alloc_ordinary(Some(vm.realm.async_iterator_proto));
    method(vm, iterator_proto, "next", 0, iterator_next);
    method(vm, iterator_proto, "return", 1, iterator_return);
    h.install_proto(ASYNC_ITERATOR, iterator_proto);
    let iterator_record = vm.atoms.new_private("asyncIterator".into());
    h.writable_streams.strategies = Some(crate::writable_stream_js::Strategies {
        high_water_mark, sizes: Default::default(), iterator_record,
    });
    for proto in [count, bytes] {
        let ctor = crate::js_host::own(vm, proto, "constructor").as_obj().unwrap();
        vm.define_value(ctor, Atom::LENGTH, JsValue::number(1.), PropFlags(PropFlags::CONFIGURABLE));
    }
    accessor(vm, count, "highWaterMark", Some(|cx, t, _| strategy_slot(cx, t, 0).map(|(v, _)| v)), None);
    accessor(vm, count, "size", Some(|cx, t, _| strategy_slot(cx, t, 0).map(|(_, f)| f)), None);
    accessor(vm, bytes, "highWaterMark", Some(|cx, t, _| strategy_slot(cx, t, 1).map(|(v, _)| v)), None);
    accessor(vm, bytes, "size", Some(|cx, t, _| strategy_slot(cx, t, 1).map(|(_, f)| f)), None);
}

/// The brand-checked `highWaterMark` and `size` of a strategy object of kind `kind`.
fn strategy_slot(cx: &mut JsContext, t: JsValue, kind: usize) -> JsResult<(JsValue, JsValue)> {
    let (vm, h) = host_parts(cx)?;
    let s = h.writable_streams.strategies.as_ref().unwrap();
    let slot = t.as_obj().and_then(|o| vm.get_own(o, s.high_water_mark));
    match slot {
        Some((makepad_js::object::SlotValue::Data(v), _)) => {
            match v.as_obj().and_then(|a| vm.array_elements(a)) {
                Some(&[k, hwm, size]) if k.as_number() == Some(kind as f64) => Ok((hwm, size)),
                _ => Err(vm.type_error("Illegal invocation")),
            }
        }
        _ => Err(vm.type_error("Illegal invocation")),
    }
}

fn new_strategy(cx: &mut JsContext, name: &'static str, init: JsValue) -> JsResult<JsValue> {
    let proto = crate::messaging_js::new_proto(cx, name)?;
    cx.root(JsValue::from_obj(proto));
    let hwm = if init.is_object() { prop(cx, init, "highWaterMark")? } else { JsValue::UNDEFINED };
    if hwm.is_undefined() { return Err(cx.vm.type_error(&format!("{name} needs a highWaterMark"))); }
    let hwm = JsValue::number(cx.to_number(hwm)?);
    let kind = usize::from(name != "CountQueuingStrategy");
    let strategy = cx.vm.alloc_ordinary(Some(proto));
    let size = size_function(cx, kind)?;
    let slot = JsValue::from_obj(cx.vm.new_array(vec![JsValue::number(kind as f64), hwm, size]));
    let key = with_host(cx, |_, h| Ok(h.writable_streams.strategies.as_ref().unwrap().high_water_mark))?;
    cx.vm.define_value(strategy, key, slot, PropFlags::NONE);
    Ok(JsValue::from_obj(strategy))
}

/// The one `size` function of interface `kind` in the constructing realm, as the standard requires.
fn size_function(cx: &mut JsContext, kind: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let realm = vm.current_realm();
    let sizes = &mut h.writable_streams.strategies.as_mut().unwrap().sizes;
    let size = *sizes.entry((realm, kind)).or_insert_with(|| if kind == 0 {
        vm.new_native_fn("size", 0, |_, _, _| Ok(JsValue::number(1.)), false)
    } else {
        vm.new_native_fn("size", 1, |cx, _, a| prop(cx, arg(a, 0), "byteLength"), false)
    });
    Ok(JsValue::from_obj(size))
}

// ----- Internal consumer -----

/// Collect a Fetch body or upload without going through Object.prototype.then.
pub(crate) fn consume_stream(cx: &mut JsContext, stream: ObjId, target: CollectTarget) -> JsResult<()> {
    let sid = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)?;
        if h.host_streams[&sid].is_locked_or_disturbed() {
            return Err(vm.type_error("Body is unusable"));
        }
        // Lock the stream while consuming so no external getReader() can race it.
        let lock_id = h.fresh_id();
        let s = h.host_streams.get_mut(&sid).unwrap();
        s.disturbed = true;
        s.reader_id = Some(lock_id);
        let initial = if matches!(target, CollectTarget::Upload { .. }) { None } else {
            s.remaining_bytes(sid, &mut h.host_aborts)
        };
        if initial.is_some() {
            s.status = StreamStatus::Closed;
            s.close_requested = true;
        }
        s.collector = Some(ByteCollector { chunks: initial.unwrap_or_default(), target });
        Ok(sid)
    })?;
    drive_collector(cx, sid)
}

pub(crate) fn forget_upload(h: &mut WebHost, sid: u64) {
    if let Some(s) = h.host_streams.get_mut(&sid) {
        s.collector = None;
    }
}

pub(crate) fn cancel_upload(cx: &mut JsContext, sid: u64, reason: JsValue) -> JsResult<()> {
    with_host(cx, |_, h| { forget_upload(h, sid); Ok(()) })?;
    // The producer may throw or return a rejected promise. Fetch always
    // rejects with the abort reason and does not wait on cancellation.
    let p = cancel_stream(cx, sid, reason)?;
    mark_handled(cx, p)
}

fn extract_uint8_chunk(vm: &Vm, chunk: JsValue) -> Option<&[u8]> {
    if vm.typed_array_info(chunk.as_obj()?)?.kind != TypedArrayKind::Uint8 { return None; }
    vm.as_bytes_view(chunk)
}

fn collect_chunk(cx: &mut JsContext, sid: u64, chunk: JsValue) -> JsResult<()> {
    let error = with_host(cx, |vm, h| {
        let Some(col) = h.host_streams.get_mut(&sid).unwrap().collector.as_mut() else { return Ok(()) };
        let Some(bytes) = extract_uint8_chunk(vm, chunk) else { return Err(vm.type_error("Stream chunk must be a Uint8Array")) };
        if let CollectTarget::Upload { id, writer } = &mut col.target {
            let mut sender = writer.take().unwrap();
            let sent = match sender.try_write(bytes) {
                Ok(sent) => sent,
                Err(_) => return Err(vm.type_error("Upload aborted")),
            };
            if sent == bytes.len() { *writer = Some(sender); } else {
                vm.check_alloc(bytes.len() - sent)?;
                let rest = vm.as_bytes_view(chunk).unwrap()[sent..].to_vec();
                h.worker.write_upload(*id, sender, rest);
            }
            return Ok(());
        }
        let len = col.chunks.len().saturating_add(bytes.len());
        vm.check_alloc(len)?;
        let bytes = vm.as_bytes_view(chunk).unwrap();
        if col.chunks.try_reserve(bytes.len()).is_err() { return Err(vm.range_error("Body allocation failed")); }
        col.chunks.extend_from_slice(bytes);
        Ok(())
    });
    if let Err(e) = error {
        // The stream may have closed with this chunk, so the collector fails first.
        let e = thrown(e)?;
        cx.root(e);
        finish_collector(cx, sid, Err(JsException::Thrown(e)))?;
        error_stream(cx, sid, e)?;
    }
    Ok(())
}

fn finish_collector(cx: &mut JsContext, sid: u64, outcome: JsResult<()>) -> JsResult<()> {
    let Some(col) = state(cx, sid, |_, s| s.collector.take())? else { return Ok(()) };
    if let CollectTarget::Body { cap, .. } = &col.target { cap.root(cx); }
    col.target.finish(cx, outcome.map(|()| col.chunks))
}

/// Keeps one read outstanding for the collector until the stream ends.
fn drive_collector(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    loop {
        let (idle, status, error) = state(cx, sid, |_, s| {
            let waiting = matches!(&s.collector, Some(ByteCollector { target: CollectTarget::Upload { writer: None, .. }, .. }));
            (s.collector.is_some() && !waiting && s.read_requests.is_empty(), s.status, s.stored_error)
        })?;
        if !idle { return Ok(()); }
        match status {
            StreamStatus::Closed => return finish_collector(cx, sid, Ok(())),
            StreamStatus::Errored => return finish_collector(cx, sid, Err(JsException::Thrown(error))),
            StreamStatus::Readable => read_stream(cx, sid, ReadRequest::Collect)?,
        }
    }
}

pub(crate) fn finish_body(cx: &mut JsContext, bytes: Vec<u8>, k: &str, mime: &str, realm_doc: Option<makepad_web_dom::NodeId>) -> JsResult<JsValue> {
    if k == "formData" { return with_host(cx, |vm, h| crate::form_data::decode(vm, h, mime, &bytes)); }
    if k == "blob" { return with_host(cx, |vm, h| Ok(crate::blob_js::alloc_blob(vm, h, crate::blob_js::BlobData::new(bytes, mime)))); }
    if k == "arrayBuffer" || k == "bytes" {
        cx.vm.check_alloc(bytes.len())?;
        let obj = if k == "bytes" { cx.vm.new_uint8_array(bytes) } else { cx.vm.new_array_buffer(bytes) };
        if let Some(doc) = realm_doc {
            let proto_name = if k == "bytes" { "Uint8Array" } else { "ArrayBuffer" };
            let _ = with_host(cx, |vm, h| {
                if let Some(&proto) = h.frames.frame_protos.get(&(doc, proto_name)) {
                    vm.set_object_proto(obj, Some(proto));
                }
                Ok(())
            });
        }
        return Ok(JsValue::from_obj(obj));
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    cx.vm.check_string_len(crate::web_apis::utf8_lossy_len(bytes))?;
    let text = cx.vm.new_string(&String::from_utf8_lossy(bytes));
    if k == "text" { return Ok(text); }
    let parse = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).json_parse))?;
    cx.call(JsValue::from_obj(parse), JsValue::UNDEFINED, &[text])
}
