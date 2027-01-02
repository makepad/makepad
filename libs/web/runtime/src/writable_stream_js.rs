//! WHATWG Streams Standard `WritableStream`, its default writer and controller,
//! and `ReadableStream.prototype.{pipeTo, pipeThrough}`. The operations follow
//! the standard's abstract operations one for one.
use crate::streams_js::{self as readable, or_rejected, settle_lock, type_error_value, ReadRequest, StreamStatus};
use crate::transform_stream_js::{bound, callback, chunk_size, invoke, mark_handled, react, then, thrown, QueueStrategy};
use crate::fetch_js::{option, Capability};
use crate::js_host::{accessor, arg, internal, method, host_parts, with_host, CachedPromise, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsException, JsValue, ObjId};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq)]
enum WritableStatus {
    Writable,
    Erroring,
    Errored,
    Closed,
}

struct PendingAbort {
    cap: Capability,
    reason: JsValue,
    was_erroring: bool,
}

pub(crate) struct WritableStreamState {
    status: WritableStatus,
    stored_error: JsValue,
    writer_id: Option<u64>,
    writer_obj: Option<ObjId>,
    strategy: QueueStrategy,
    /// Chunks waiting for the sink; `None` is the close sentinel.
    queue: VecDeque<(Option<JsValue>, f64)>,
    queue_total: f64,
    started: bool,
    backpressure: bool,
    write_requests: VecDeque<Capability>,
    in_flight_write: Option<Capability>,
    close_request: Option<Capability>,
    in_flight_close: Option<Capability>,
    pending_abort: Option<PendingAbort>,
    /// The abort whose sink callback runs now.
    aborting: Option<Capability>,
    object: JsValue,
    write_fn: Option<ObjId>,
    close_fn: Option<ObjId>,
    abort_fn: Option<ObjId>,
    underlying: JsValue,
    controller_obj: ObjId,
    /// `controller.signal`, made when first needed.
    signal: JsValue,
}

impl WritableStreamState {
    fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_value(self.stored_error);
        tr.mark_value(self.object);
        tr.mark_value(self.signal);
        if let Some(obj) = self.writer_obj { tr.mark_obj(obj); }
        self.strategy.trace(tr);
        for &(chunk, _) in &self.queue { if let Some(v) = chunk { tr.mark_value(v); } }
        for cap in self.write_requests.iter().copied()
            .chain([self.in_flight_write, self.close_request, self.in_flight_close, self.aborting].into_iter().flatten())
        {
            cap.trace(tr);
        }
        if let Some(abort) = &self.pending_abort { abort.cap.trace(tr); tr.mark_value(abort.reason); }
        for f in [self.write_fn, self.close_fn, self.abort_fn].into_iter().flatten() { tr.mark_obj(f); }
        tr.mark_value(self.underlying);
        tr.mark_obj(self.controller_obj);
    }

    fn close_queued_or_in_flight(&self) -> bool { self.close_request.is_some() || self.in_flight_close.is_some() }
    fn desired(&self) -> f64 { self.strategy.hwm - self.queue_total }
    fn clear_algorithms(&mut self) {
        (self.write_fn, self.close_fn, self.abort_fn, self.strategy.size) = (None, None, None, None);
    }
}

pub(crate) struct WritableWriterState {
    stream_id: Option<u64>,
    closed: CachedPromise,
    ready: CachedPromise,
}

impl WritableWriterState {
    fn trace(&self, tr: &mut GcTracer<'_>) {
        self.closed.trace(tr);
        self.ready.trace(tr);
    }
}

#[derive(Clone, Copy)]
enum Action {
    None,
    AbortDest(JsValue),
    CancelSource(JsValue),
    CloseDest,
    /// The pipe's `signal` aborted with this reason.
    Signal(JsValue),
}

#[derive(Clone, Copy)]
struct PipeJob {
    reader: JsValue,
    writer: JsValue,
    rs: u64,
    ws: u64,
    signal: JsValue,
    abort_listener: JsValue,
    cap: Capability,
    prevent_close: bool,
    prevent_abort: bool,
    prevent_cancel: bool,
    current_write: JsValue,
    shutting_down: bool,
    action: Action,
    error: Option<JsValue>,
}

impl PipeJob {
    fn trace(&self, tr: &mut GcTracer<'_>) {
        for v in [self.reader, self.writer, self.signal, self.abort_listener, self.current_write] { tr.mark_value(v); }
        if let Some(e) = self.error { tr.mark_value(e); }
        if let Action::AbortDest(v) | Action::CancelSource(v) | Action::Signal(v) = self.action { tr.mark_value(v); }
        self.cap.trace(tr);
    }
}

/// What the queuing strategy interfaces share.
pub(crate) struct Strategies {
    pub(crate) high_water_mark: Atom,
    /// Each realm's own `size` function per interface, made when its first strategy is.
    pub(crate) sizes: HashMap<(makepad_js::RealmId, usize), ObjId>,
    /// The slot naming a `ReadableStream` async iterator's record.
    pub(crate) iterator_record: Atom,
}

#[derive(Default)]
pub(crate) struct WritableStreams {
    streams: HashMap<u64, WritableStreamState>,
    writers: HashMap<u64, WritableWriterState>,
    pipes: HashMap<u64, PipeJob>,
    signal_listeners: Option<[ObjId; 2]>,
    pub(crate) strategies: Option<Strategies>,
}

impl WritableStreams {
    pub(crate) fn trace_all_pipes(&self, tr: &mut GcTracer<'_>) {
        if let Some(methods) = self.signal_listeners { for f in methods { tr.mark_obj(f); } }
        if let Some(s) = &self.strategies { for &f in s.sizes.values() { tr.mark_obj(f); } }
        for p in self.pipes.values() {
            p.trace(tr);
        }
    }
    pub(crate) fn trace_stream(&self, id: u64, tr: &mut GcTracer<'_>) {
        if let Some(s) = self.streams.get(&id) {
            s.trace(tr);
        }
    }
    pub(crate) fn trace_writer(&self, id: u64, tr: &mut GcTracer<'_>) {
        if let Some(w) = self.writers.get(&id) {
            w.trace(tr);
        }
    }
    pub(crate) fn remove_stream(&mut self, id: u64) {
        self.streams.remove(&id);
    }
    pub(crate) fn remove_writer(&mut self, id: u64) {
        self.writers.remove(&id);
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.writable_streams.signal_listeners = Some(["addEventListener", "removeEventListener"]
        .map(|k| crate::js_host::own(vm, h.bootstrap_root_proto("EventTarget"), k).as_obj().unwrap()));
    let ws = h.bootstrap_root_proto("WritableStream");
    accessor(vm, ws, "locked", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::WritableStream)?;
        Ok(JsValue::from_bool(h.writable_streams.streams[&id].writer_id.is_some()))
    })), None);
    method(vm, ws, "getWriter", 0, get_writer);
    method(vm, ws, "abort", 0, stream_abort);
    method(vm, ws, "close", 0, stream_close);

    let wr = h.bootstrap_root_proto("WritableStreamDefaultWriter");
    accessor(vm, wr, "closed", Some(|cx, t, _| writer_promise(cx, t, |w| w.closed)), None);
    accessor(vm, wr, "ready", Some(|cx, t, _| writer_promise(cx, t, |w| w.ready)), None);
    accessor(vm, wr, "desiredSize", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::WritableStreamWriter)?;
        let Some(sid) = h.writable_streams.writers[&id].stream_id else {
            return Err(vm.type_error("Writer is not attached to a stream"));
        };
        let s = &h.writable_streams.streams[&sid];
        Ok(match s.status {
            WritableStatus::Errored | WritableStatus::Erroring => JsValue::NULL,
            WritableStatus::Closed => JsValue::number(0.0),
            WritableStatus::Writable => JsValue::number(s.desired()),
        })
    })), None);
    method(vm, wr, "write", 0, writer_write);
    method(vm, wr, "close", 0, writer_close);
    method(vm, wr, "abort", 0, writer_abort);
    method(vm, wr, "releaseLock", 0, writer_release_lock);

    let ctrl = h.bootstrap_root_proto("WritableStreamDefaultController");
    method(vm, ctrl, "error", 0, ctrl_error);
    accessor(vm, ctrl, "signal", Some(|cx, t, _| {
        let sid = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::WritableStreamController))?;
        controller_signal(cx, sid)
    }), None);

    let rs = h.bootstrap_root_proto("ReadableStream");
    method(vm, rs, "pipeTo", 1, pipe_to);
    method(vm, rs, "pipeThrough", 1, pipe_through);
}

/// Runs `f` on a live stream.
fn state<R>(cx: &mut JsContext, sid: u64, f: impl FnOnce(&mut Vm, &mut WritableStreamState) -> R) -> JsResult<R> {
    let (vm, h) = host_parts(cx)?;
    let s = h.writable_streams.streams.get_mut(&sid).ok_or_else(|| vm.type_error("Invalid WritableStream"))?;
    Ok(f(vm, s))
}

fn stream_id(cx: &mut JsContext, stream: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| h.receiver_id(vm, stream, HostClass::WritableStream))
}

fn resolved(cx: &mut JsContext) -> JsResult<JsValue> { Capability::from_stream_result(cx, Ok(JsValue::UNDEFINED)) }
fn rejected(cx: &mut JsContext, reason: JsValue) -> JsResult<JsValue> { Capability::from_stream_result(cx, Err(JsException::Thrown(reason))) }

fn settle(cx: &mut JsContext, cap: Option<Capability>, outcome: Result<(), JsValue>) -> JsResult<()> {
    if let Some(cap) = cap {
        cap.root(cx);
        cap.settle_stream(cx, outcome.map(|()| JsValue::UNDEFINED).map_err(JsException::Thrown))?;
    }
    Ok(())
}

// ----- Construction -----

pub(crate) fn new_writable_stream(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("WritableStream requires new"));
    }
    let sink = arg(a, 0);
    if !sink.is_undefined() && !sink.is_object() {
        return Err(cx.vm.type_error("underlyingSink must be an object"));
    }
    let strategy = QueueStrategy::dictionary(cx, arg(a, 1))?;
    let (mut abort_fn, mut close_fn, mut start_fn, mut write_fn, mut typed) = (None, None, None, None, false);
    if sink.is_object() {
        abort_fn = callback(cx, sink, "abort")?.as_obj();
        close_fn = callback(cx, sink, "close")?.as_obj();
        start_fn = callback(cx, sink, "start")?.as_obj();
        typed = !option(cx, sink, "type")?.is_undefined();
        write_fn = callback(cx, sink, "write")?.as_obj();
    }
    if typed { return Err(cx.vm.range_error("WritableStream sinks have no type")); }
    let strategy = QueueStrategy::extract(cx, strategy, 1.)?;
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, "WritableStream")))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let (stream, ctrl, _) = with_host(cx, |vm, h| Ok(alloc_writable(vm, h, sink, strategy, write_fn, close_fn, abort_fn)))?;
    cx.root(stream);
    cx.vm.set_object_proto(stream.as_obj().unwrap(), Some(proto));
    let start = match start_fn {
        Some(start) => cx.call(JsValue::from_obj(start), sink, &[ctrl])?,
        None => JsValue::UNDEFINED,
    };
    start_writable(cx, stream, start)?;
    Ok(stream)
}

pub(crate) fn alloc_writable(vm: &mut Vm, h: &mut WebHost, sink: JsValue, strategy: QueueStrategy,
    write_fn: Option<ObjId>, close_fn: Option<ObjId>, abort_fn: Option<ObjId>) -> (JsValue, JsValue, u64) {
    let sid = h.fresh_id();
    let stream = h.alloc(vm, HostClass::WritableStream, sid, vec![]);
    let ctrl = h.alloc(vm, HostClass::WritableStreamController, sid, vec![stream]);
    let backpressure = strategy.hwm <= 0.;
    h.writable_streams.streams.insert(sid, WritableStreamState {
        status: WritableStatus::Writable, stored_error: JsValue::UNDEFINED, writer_id: None, writer_obj: None,
        strategy, queue: VecDeque::new(), queue_total: 0., started: false, backpressure,
        write_requests: VecDeque::new(), in_flight_write: None, close_request: None, in_flight_close: None,
        pending_abort: None, aborting: None, object: stream,
        write_fn, close_fn, abort_fn, underlying: sink, controller_obj: ctrl.as_obj().unwrap(), signal: JsValue::UNDEFINED,
    });
    (stream, ctrl, sid)
}

/// Marks the sink started once `start`'s result settles.
pub(crate) fn start_writable(cx: &mut JsContext, stream: JsValue, start: JsValue) -> JsResult<()> {
    let p = Capability::from_stream_result(cx, Ok(start))?;
    react(cx, p, |cx, _, a| {
        let sid = stream_id(cx, arg(a, 0))?;
        state(cx, sid, |_, s| s.started = true)?;
        advance_queue(cx, sid)?;
        Ok(JsValue::UNDEFINED)
    }, |cx, _, a| {
        let sid = stream_id(cx, arg(a, 0))?;
        state(cx, sid, |_, s| s.started = true)?;
        deal_with_rejection(cx, sid, arg(a, 1))?;
        Ok(JsValue::UNDEFINED)
    }, &[stream])?;
    Ok(())
}

fn controller_signal(cx: &mut JsContext, sid: u64) -> JsResult<JsValue> {
    let signal = state(cx, sid, |_, s| s.signal)?;
    if !signal.is_undefined() { return Ok(signal); }
    let controller = crate::abort_js::new_abort_controller(cx, JsValue::UNDEFINED, &[])?;
    let signal = internal(cx.vm, controller, 0);
    cx.root(signal);
    state(cx, sid, |_, s| s.signal = signal)?;
    Ok(signal)
}

fn signal_controller(cx: &mut JsContext, sid: u64, reason: JsValue) -> JsResult<()> {
    let signal = controller_signal(cx, sid)?;
    let (id, reason) = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, signal, HostClass::AbortSignal)?;
        let reason = if reason.is_undefined() { thrown(h.dom_exception(vm, "AbortError", "The operation was aborted"))? } else { reason };
        Ok((id, reason))
    })?;
    crate::abort_js::trigger_abort(cx, id, signal, reason)
}

// ----- Stream operations -----

/// `WritableStreamAbort`.
fn abort_stream(cx: &mut JsContext, sid: u64, reason: JsValue) -> JsResult<JsValue> {
    cx.root(reason);
    let over = |cx: &mut JsContext| state(cx, sid, |_, s| matches!(s.status, WritableStatus::Closed | WritableStatus::Errored));
    if over(cx)? { return resolved(cx); }
    signal_controller(cx, sid, reason)?;
    // Abort listeners can have moved the stream on.
    if over(cx)? { return resolved(cx); }
    if let Some(p) = state(cx, sid, |_, s| s.pending_abort.as_ref().map(|a| a.cap.promise()))? {
        return Ok(JsValue::from_obj(p));
    }
    let cap = Capability::new(cx)?;
    let was_erroring = state(cx, sid, |_, s| {
        let was_erroring = s.status == WritableStatus::Erroring;
        s.pending_abort = Some(PendingAbort { cap, reason: if was_erroring { JsValue::UNDEFINED } else { reason }, was_erroring });
        was_erroring
    })?;
    if !was_erroring { start_erroring(cx, sid, reason)?; }
    Ok(cap.value())
}

/// `WritableStreamClose`.
fn close_writable(cx: &mut JsContext, sid: u64) -> JsResult<JsValue> {
    let status = state(cx, sid, |_, s| (s.status, s.close_queued_or_in_flight()))?;
    if matches!(status.0, WritableStatus::Closed | WritableStatus::Errored) || status.1 {
        let e = type_error_value(cx, "WritableStream is closing or closed")?;
        return rejected(cx, e);
    }
    let cap = Capability::new(cx)?;
    let ready = state(cx, sid, |_, s| {
        s.close_request = Some(cap);
        s.queue.push_back((None, 0.));
        (s.backpressure && s.status == WritableStatus::Writable).then_some(s.writer_id).flatten()
    })?;
    if let Some(wid) = ready { settle_ready(cx, wid, Ok(()))?; }
    advance_queue(cx, sid)?;
    Ok(cap.value())
}

pub(crate) fn error_if_needed(cx: &mut JsContext, sid: u64, error: JsValue) -> JsResult<()> {
    cx.root(error);
    let writable = state(cx, sid, |_, s| {
        if s.status != WritableStatus::Writable { return false; }
        s.clear_algorithms();
        true
    })?;
    if writable { start_erroring(cx, sid, error)?; }
    Ok(())
}

/// The stored error of a stream on its way to `errored`.
pub(crate) fn erroring_reason(cx: &mut JsContext, sid: u64) -> JsResult<Option<JsValue>> {
    state(cx, sid, |_, s| (s.status == WritableStatus::Erroring).then_some(s.stored_error))
}

pub(crate) fn abort_pending(cx: &mut JsContext, sid: u64) -> JsResult<bool> {
    state(cx, sid, |_, s| s.pending_abort.as_ref().is_some_and(|a| !a.was_erroring))
}

pub(crate) fn errored_reason(cx: &mut JsContext, sid: u64) -> JsResult<Option<JsValue>> {
    state(cx, sid, |_, s| (s.status == WritableStatus::Errored).then_some(s.stored_error))
}

fn start_erroring(cx: &mut JsContext, sid: u64, reason: JsValue) -> JsResult<()> {
    let (writer, finish, writing) = state(cx, sid, |_, s| {
        s.status = WritableStatus::Erroring;
        s.stored_error = reason;
        let in_flight = s.in_flight_write.is_some() || s.in_flight_close.is_some();
        (s.writer_id, !in_flight && s.started, s.in_flight_write.map(|_| s.underlying))
    })?;
    if let Some(wid) = writer { settle_ready(cx, wid, Err(reason))?; }
    if let Some(ctrl) = writing { crate::transform_stream_js::interrupt_write(cx, ctrl, sid, reason)?; }
    if finish { finish_erroring(cx, sid)?; }
    Ok(())
}

fn finish_erroring(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let (error, requests, abort, stream) = state(cx, sid, |_, s| {
        s.status = WritableStatus::Errored;
        s.queue.clear();
        s.queue_total = 0.;
        (s.stored_error, s.write_requests.drain(..).collect::<Vec<_>>(), s.pending_abort.take(), s.object)
    })?;
    cx.root(error);
    cx.root(stream);
    for cap in &requests { cap.root(cx); }
    if let Some(abort) = &abort { abort.cap.root(cx); cx.root(abort.reason); }
    for cap in requests { settle(cx, Some(cap), Err(error))?; }
    let Some(abort) = abort else { return reject_close_and_closed(cx, sid) };
    if abort.was_erroring {
        settle(cx, Some(abort.cap), Err(error))?;
        return reject_close_and_closed(cx, sid);
    }
    let (f, underlying) = state(cx, sid, |_, s| {
        s.aborting = Some(abort.cap);
        (s.abort_fn, s.underlying)
    })?;
    let p = invoke(cx, f, underlying, &[abort.reason])?;
    state(cx, sid, |_, s| s.clear_algorithms())?;
    react(cx, p, |cx, _, a| {
        let sid = stream_id(cx, arg(a, 0))?;
        let cap = state(cx, sid, |_, s| s.aborting.take())?;
        settle(cx, cap, Ok(()))?;
        reject_close_and_closed(cx, sid)?;
        Ok(JsValue::UNDEFINED)
    }, |cx, _, a| {
        let sid = stream_id(cx, arg(a, 0))?;
        let cap = state(cx, sid, |_, s| s.aborting.take())?;
        settle(cx, cap, Err(arg(a, 1)))?;
        reject_close_and_closed(cx, sid)?;
        Ok(JsValue::UNDEFINED)
    }, &[stream])?;
    Ok(())
}

fn reject_close_and_closed(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let (error, close, writer) = state(cx, sid, |_, s| (s.stored_error, s.close_request.take(), s.writer_id))?;
    settle(cx, close, Err(error))?;
    if let Some(wid) = writer { settle_closed(cx, wid, Err(error))?; }
    Ok(())
}

fn deal_with_rejection(cx: &mut JsContext, sid: u64, error: JsValue) -> JsResult<()> {
    match state(cx, sid, |_, s| s.status)? {
        WritableStatus::Writable => start_erroring(cx, sid, error),
        WritableStatus::Erroring => finish_erroring(cx, sid),
        _ => Ok(()),
    }
}

fn update_backpressure(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let change = state(cx, sid, |_, s| {
        let backpressure = s.desired() <= 0.;
        let changed = backpressure != s.backpressure;
        s.backpressure = backpressure;
        s.writer_id.filter(|_| changed).map(|w| (w, backpressure))
    })?;
    match change {
        Some((wid, true)) => {
            let next = CachedPromise::new(cx)?;
            with_host(cx, |_, h| {
                if let Some(w) = h.writable_streams.writers.get_mut(&wid) { w.ready = next; }
                Ok(())
            })
        }
        Some((wid, false)) => settle_ready(cx, wid, Ok(())),
        None => Ok(()),
    }
}

fn advance_queue(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let next = state(cx, sid, |_, s| {
        if !s.started || s.in_flight_write.is_some() || s.in_flight_close.is_some()
            || matches!(s.status, WritableStatus::Closed | WritableStatus::Errored) { return None; }
        if s.status == WritableStatus::Erroring { return Some(None); }
        s.queue.front().map(|&(chunk, _)| Some(chunk))
    })?;
    match next {
        None => Ok(()),
        Some(None) => finish_erroring(cx, sid),
        Some(Some(None)) => process_close(cx, sid),
        Some(Some(Some(chunk))) => process_write(cx, sid, chunk),
    }
}

fn process_close(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let (f, underlying, stream) = state(cx, sid, |_, s| {
        s.in_flight_close = s.close_request.take();
        s.queue.pop_front();
        (s.close_fn, s.underlying, s.object)
    })?;
    cx.root(stream);
    let p = invoke(cx, f, underlying, &[])?;
    state(cx, sid, |_, s| s.clear_algorithms())?;
    react(cx, p, |cx, _, a| {
        let sid = stream_id(cx, arg(a, 0))?;
        let (cap, abort, writer) = state(cx, sid, |_, s| {
            let cap = s.in_flight_close.take();
            let mut abort = None;
            if s.status == WritableStatus::Erroring {
                s.stored_error = JsValue::UNDEFINED;
                abort = s.pending_abort.take().map(|a| a.cap);
            }
            s.status = WritableStatus::Closed;
            (cap, abort, s.writer_id)
        })?;
        if let Some(cap) = abort { cap.root(cx); }
        settle(cx, cap, Ok(()))?;
        settle(cx, abort, Ok(()))?;
        if let Some(wid) = writer { settle_closed(cx, wid, Ok(()))?; }
        Ok(JsValue::UNDEFINED)
    }, |cx, _, a| {
        let sid = stream_id(cx, arg(a, 0))?;
        let (cap, abort) = state(cx, sid, |_, s| (s.in_flight_close.take(), s.pending_abort.take().map(|a| a.cap)))?;
        if let Some(cap) = abort { cap.root(cx); }
        settle(cx, cap, Err(arg(a, 1)))?;
        settle(cx, abort, Err(arg(a, 1)))?;
        deal_with_rejection(cx, sid, arg(a, 1))?;
        Ok(JsValue::UNDEFINED)
    }, &[stream])?;
    Ok(())
}

fn process_write(cx: &mut JsContext, sid: u64, chunk: JsValue) -> JsResult<()> {
    cx.root(chunk);
    let (f, underlying, ctrl, stream) = state(cx, sid, |_, s| {
        s.in_flight_write = s.write_requests.pop_front();
        (s.write_fn, s.underlying, JsValue::from_obj(s.controller_obj), s.object)
    })?;
    cx.root(stream);
    let p = invoke(cx, f, underlying, &[chunk, ctrl])?;
    react(cx, p, |cx, _, a| {
        let sid = stream_id(cx, arg(a, 0))?;
        let cap = state(cx, sid, |_, s| s.in_flight_write.take())?;
        settle(cx, cap, Ok(()))?;
        let writable = state(cx, sid, |_, s| {
            if let Some((_, size)) = s.queue.pop_front() {
                // Rounding may leave a remainder; only a negative one is cleared.
                s.queue_total = (s.queue_total - size).max(0.);
            }
            !s.close_queued_or_in_flight() && s.status == WritableStatus::Writable
        })?;
        if writable { update_backpressure(cx, sid)?; }
        advance_queue(cx, sid)?;
        Ok(JsValue::UNDEFINED)
    }, |cx, _, a| {
        let sid = stream_id(cx, arg(a, 0))?;
        let cap = state(cx, sid, |_, s| {
            if s.status == WritableStatus::Writable { s.clear_algorithms(); }
            s.in_flight_write.take()
        })?;
        settle(cx, cap, Err(arg(a, 1)))?;
        deal_with_rejection(cx, sid, arg(a, 1))?;
        Ok(JsValue::UNDEFINED)
    }, &[stream])?;
    Ok(())
}

// ----- Writers -----

fn settle_ready(cx: &mut JsContext, wid: u64, outcome: Result<(), JsValue>) -> JsResult<()> {
    settle_lock(cx, outcome, |h| Some(&mut h.writable_streams.writers.get_mut(&wid)?.ready))
}

fn settle_closed(cx: &mut JsContext, wid: u64, outcome: Result<(), JsValue>) -> JsResult<()> {
    settle_lock(cx, outcome, |h| Some(&mut h.writable_streams.writers.get_mut(&wid)?.closed))
}

/// `SetUpWritableStreamDefaultWriter`.
fn attach_writer(cx: &mut JsContext, sid: u64) -> JsResult<JsValue> {
    let closed = CachedPromise::new(cx)?;
    let ready = CachedPromise::new(cx)?;
    let (writer, wid, status, error, ready) = with_host(cx, |vm, h| {
        if h.writable_streams.streams[&sid].writer_id.is_some() {
            return Err(vm.type_error("WritableStream is already locked"));
        }
        let wid = h.fresh_id();
        h.writable_streams.writers.insert(wid, WritableWriterState {
            stream_id: Some(sid), closed, ready,
        });
        let s = h.writable_streams.streams.get_mut(&sid).unwrap();
        s.writer_id = Some(wid);
        let (status, error, stream) = (s.status, s.stored_error, s.object);
        let ready = s.close_queued_or_in_flight() || !s.backpressure;
        let writer = h.alloc(vm, HostClass::WritableStreamWriter, wid, vec![stream]);
        h.writable_streams.streams.get_mut(&sid).unwrap().writer_obj = writer.as_obj();
        Ok((writer, wid, status, error, ready))
    })?;
    cx.root(writer);
    match status {
        WritableStatus::Writable => if ready { settle_ready(cx, wid, Ok(()))?; },
        WritableStatus::Erroring => settle_ready(cx, wid, Err(error))?,
        WritableStatus::Closed => { settle_ready(cx, wid, Ok(()))?; settle_closed(cx, wid, Ok(()))?; }
        WritableStatus::Errored => { settle_ready(cx, wid, Err(error))?; settle_closed(cx, wid, Err(error))?; }
    }
    Ok(writer)
}

pub(crate) fn new_writer(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("WritableStreamDefaultWriter requires new"));
    }
    let sid = stream_id(cx, arg(a, 0))?;
    attach_writer(cx, sid)
}

fn get_writer(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let sid = stream_id(cx, t)?;
    attach_writer(cx, sid)
}

fn writer_promise(cx: &mut JsContext, t: JsValue, pick: fn(&WritableWriterState) -> CachedPromise) -> JsResult<JsValue> {
    let found = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::WritableStreamWriter)?;
        Ok(pick(&h.writable_streams.writers[&id]).value())
    });
    or_rejected(cx, found)
}

/// The writer's id and the stream it still locks.
fn writer_stream(cx: &mut JsContext, writer: JsValue) -> JsResult<(u64, u64)> {
    let (vm, h) = host_parts(cx)?;
    let wid = h.receiver_id(vm, writer, HostClass::WritableStreamWriter)?;
    let sid = h.writable_streams.writers[&wid].stream_id.ok_or_else(|| vm.type_error("Writer has been released"))?;
    Ok((wid, sid))
}

/// `WritableStreamDefaultWriterWrite`.
fn write_chunk(cx: &mut JsContext, writer: JsValue, chunk: JsValue) -> JsResult<JsValue> {
    let (_, sid) = writer_stream(cx, writer)?;
    cx.root(chunk);
    let measure = state(cx, sid, |_, s| s.strategy.size)?;
    let size = match chunk_size(cx, measure, chunk) {
        Ok(n) => n,
        Err(e) => {
            let e = thrown(e)?;
            error_if_needed(cx, sid, e)?;
            1.
        }
    };
    // The size function can have released this writer.
    if writer_stream(cx, writer).map_or(true, |(_, now)| now != sid) {
        return Err(cx.vm.type_error("Writer has been released"));
    }
    let (status, error, closing) = state(cx, sid, |_, s| (s.status, s.stored_error, s.close_queued_or_in_flight()))?;
    if status == WritableStatus::Errored { return Err(JsException::Thrown(error)); }
    if closing || status == WritableStatus::Closed { return Err(cx.vm.type_error("WritableStream is closing or closed")); }
    if status == WritableStatus::Erroring { return Err(JsException::Thrown(error)); }
    let cap = Capability::new(cx)?;
    state(cx, sid, |_, s| {
        s.write_requests.push_back(cap);
        s.queue.push_back((Some(chunk), size));
        s.queue_total += size;
    })?;
    update_backpressure(cx, sid)?;
    advance_queue(cx, sid)?;
    Ok(cap.value())
}

fn unlocked_stream(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    let sid = stream_id(cx, t)?;
    if state(cx, sid, |_, s| s.writer_id.is_some())? { return Err(cx.vm.type_error("WritableStream is locked")); }
    Ok(sid)
}

fn stream_close(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let result = unlocked_stream(cx, t).and_then(|sid| close_writable(cx, sid));
    or_rejected(cx, result)
}

fn stream_abort(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let result = unlocked_stream(cx, t).and_then(|sid| abort_stream(cx, sid, arg(a, 0)));
    or_rejected(cx, result)
}

fn writer_write(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let result = write_chunk(cx, t, arg(a, 0));
    or_rejected(cx, result)
}

fn writer_close(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let result = writer_stream(cx, t).and_then(|(_, sid)| close_writable(cx, sid));
    or_rejected(cx, result)
}

fn writer_abort(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let result = writer_stream(cx, t).and_then(|(_, sid)| abort_stream(cx, sid, arg(a, 0)));
    or_rejected(cx, result)
}

fn release_writer(cx: &mut JsContext, writer: JsValue) -> JsResult<()> {
    let released = with_host(cx, |vm, h| {
        let wid = h.receiver_id(vm, writer, HostClass::WritableStreamWriter)?;
        let Some(sid) = h.writable_streams.writers.get_mut(&wid).and_then(|w| w.stream_id.take()) else { return Ok(None) };
        if let Some(s) = h.writable_streams.streams.get_mut(&sid) {
            s.writer_id = None;
            s.writer_obj = None;
        }
        Ok(Some(wid))
    })?;
    let Some(wid) = released else { return Ok(()) };
    let error = type_error_value(cx, "Writer lock released")?;
    settle_ready(cx, wid, Err(error))?;
    settle_closed(cx, wid, Err(error))
}

fn writer_release_lock(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    release_writer(cx, t)?;
    Ok(JsValue::UNDEFINED)
}

fn ctrl_error(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::WritableStreamController))?;
    error_if_needed(cx, sid, arg(a, 0))?;
    Ok(JsValue::UNDEFINED)
}

// ----- Piping -----

struct PipeOptions {
    prevent_abort: bool,
    prevent_cancel: bool,
    prevent_close: bool,
    signal: JsValue,
}

fn pipe_options(cx: &mut JsContext, opts: JsValue) -> JsResult<PipeOptions> {
    if !opts.is_nullish() && !opts.is_object() { return Err(cx.vm.type_error("pipe options must be an object")); }
    let mut flag = |k| option(cx, opts, k).map(|v| cx.vm.truthy(v));
    let (prevent_abort, prevent_cancel, prevent_close) = (flag("preventAbort")?, flag("preventCancel")?, flag("preventClose")?);
    let signal = option(cx, opts, "signal")?;
    if !signal.is_undefined() { with_host(cx, |vm, h| h.receiver_id(vm, signal, HostClass::AbortSignal))?; }
    Ok(PipeOptions { prevent_abort, prevent_cancel, prevent_close, signal })
}

/// Whether both ends of a pipe are free to be locked by it.
fn check_unlocked(cx: &mut JsContext, source: JsValue, dest: JsValue) -> JsResult<(u64, u64)> {
    let (vm, h) = host_parts(cx)?;
    let rs = h.receiver_id(vm, source, HostClass::ReadableStream)?;
    let ws = h.receiver_id(vm, dest, HostClass::WritableStream)?;
    if h.host_streams[&rs].reader_id.is_some() || h.writable_streams.streams[&ws].writer_id.is_some() {
        return Err(vm.type_error("Cannot pipe a locked stream"));
    }
    Ok((rs, ws))
}

fn pipe_to(cx: &mut JsContext, source: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let result = (|| {
        with_host(cx, |vm, h| {
            h.receiver_id(vm, source, HostClass::ReadableStream)?;
            h.receiver_id(vm, arg(a, 0), HostClass::WritableStream)
        })?;
        let options = pipe_options(cx, arg(a, 1))?;
        start_pipe(cx, source, arg(a, 0), options)
    })();
    or_rejected(cx, result)
}

fn pipe_through(cx: &mut JsContext, source: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| h.receiver_id(vm, source, HostClass::ReadableStream))?;
    let pair = arg(a, 0);
    if !pair.is_object() { return Err(cx.vm.type_error("pipeThrough needs a { readable, writable } pair")); }
    let readable = option(cx, pair, "readable")?;
    with_host(cx, |vm, h| h.receiver_id(vm, readable, HostClass::ReadableStream))?;
    cx.root(readable);
    let writable = option(cx, pair, "writable")?;
    with_host(cx, |vm, h| h.receiver_id(vm, writable, HostClass::WritableStream))?;
    cx.root(writable);
    let options = pipe_options(cx, arg(a, 1))?;
    let p = start_pipe(cx, source, writable, options)?;
    mark_handled(cx, p)?;
    Ok(readable)
}

fn start_pipe(cx: &mut JsContext, source: JsValue, dest: JsValue, options: PipeOptions) -> JsResult<JsValue> {
    let (rs, ws) = check_unlocked(cx, source, dest)?;
    let cap = Capability::new(cx)?;
    let reader = readable::acquire_reader(cx, source, false)?;
    let writer = attach_writer(cx, ws)?;
    with_host(cx, |_, h| { h.host_streams.get_mut(&rs).unwrap().disturbed = true; Ok(()) })?;
    let current_write = resolved(cx)?;
    cx.root(current_write);
    let pid = with_host(cx, |_, h| {
        let pid = h.fresh_id();
        h.writable_streams.pipes.insert(pid, PipeJob {
            reader, writer, rs, ws, signal: options.signal, abort_listener: JsValue::UNDEFINED, cap,
            prevent_close: options.prevent_close, prevent_abort: options.prevent_abort, prevent_cancel: options.prevent_cancel,
            current_write, shutting_down: false, action: Action::None, error: None,
        });
        Ok(pid)
    })?;
    let key = JsValue::number(pid as f64);
    if !options.signal.is_undefined() {
        if signal_reason(cx, options.signal)?.is_some() {
            abort_pipe(cx, JsValue::UNDEFINED, &[key])?;
            return Ok(cap.value());
        }
        let listener = bound(cx, abort_pipe, &[key]);
        with_host(cx, |_, h| { h.writable_streams.pipes.get_mut(&pid).unwrap().abort_listener = listener; Ok(()) })?;
        signal_listener(cx, options.signal, listener, true)?;
    }
    watch_ends(cx, pid)?;
    let starting = with_host(cx, |_, h| Ok(h.host_streams[&rs].is_starting()))?;
    match job(cx, pid)?.filter(|j| !j.shutting_down) {
        // No source code can run from this read, and it is then the one `start` pulls for.
        Some(_) if starting && state(cx, ws, |_, s| s.status == WritableStatus::Writable && !s.backpressure)? => {
            readable::read_stream(cx, rs, ReadRequest::Pipe(pid))?;
        }
        _ => pipe_next(cx, pid)?,
    }
    Ok(cap.value())
}

fn job(cx: &mut JsContext, pid: u64) -> JsResult<Option<PipeJob>> {
    with_host(cx, |_, h| Ok(h.writable_streams.pipes.get(&pid).copied()))
}

fn pipe_id(key: JsValue) -> u64 { key.as_number().unwrap_or(0.) as u64 }

/// Errors and closes travel between the ends, checked in the standard's order.
fn watch_ends(cx: &mut JsContext, pid: u64) -> JsResult<()> {
    let Some(j) = job(cx, pid)? else { return Ok(()) };
    let key = JsValue::number(pid as f64);
    let (source, source_error) = with_host(cx, |_, h| {
        let s = &h.host_streams[&j.rs];
        Ok((s.status, s.stored_error))
    })?;
    let reader_closed = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, j.reader, HostClass::ReadableStreamReader)?;
        Ok(h.host_stream_readers[&id].closed.value())
    })?;
    let writer_closed = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, j.writer, HostClass::WritableStreamWriter)?;
        Ok(h.writable_streams.writers[&id].closed.value())
    })?;
    if source == StreamStatus::Errored {
        source_errored(cx, pid, source_error)?;
    } else {
        let failed = bound(cx, |cx, _, a| {
            source_errored(cx, pipe_id(arg(a, 0)), arg(a, 1))?;
            Ok(JsValue::UNDEFINED)
        }, &[key]);
        then(cx, reader_closed, JsValue::UNDEFINED, failed)?;
    }
    let (dest, dest_error) = state(cx, j.ws, |_, s| (s.status, s.stored_error))?;
    if dest == WritableStatus::Errored {
        dest_errored(cx, pid, dest_error)?;
    } else {
        let failed = bound(cx, |cx, _, a| {
            dest_errored(cx, pipe_id(arg(a, 0)), arg(a, 1))?;
            Ok(JsValue::UNDEFINED)
        }, &[key]);
        then(cx, writer_closed, JsValue::UNDEFINED, failed)?;
    }
    if source == StreamStatus::Closed {
        source_closed(cx, pid)?;
    } else {
        let closed = bound(cx, |cx, _, a| {
            source_closed(cx, pipe_id(arg(a, 0)))?;
            Ok(JsValue::UNDEFINED)
        }, &[key]);
        let noop = bound(cx, |_, _, _| Ok(JsValue::UNDEFINED), &[]);
        then(cx, reader_closed, closed, noop)?;
    }
    if state(cx, j.ws, |_, s| s.close_queued_or_in_flight() || s.status == WritableStatus::Closed)? {
        let error = type_error_value(cx, "Pipe destination is closed")?;
        let action = if j.prevent_cancel { Action::None } else { Action::CancelSource(error) };
        shutdown(cx, pid, action, Some(error))?;
    }
    Ok(())
}

fn source_errored(cx: &mut JsContext, pid: u64, error: JsValue) -> JsResult<()> {
    let Some(j) = job(cx, pid)? else { return Ok(()) };
    shutdown(cx, pid, if j.prevent_abort { Action::None } else { Action::AbortDest(error) }, Some(error))
}

fn dest_errored(cx: &mut JsContext, pid: u64, error: JsValue) -> JsResult<()> {
    let Some(j) = job(cx, pid)? else { return Ok(()) };
    shutdown(cx, pid, if j.prevent_cancel { Action::None } else { Action::CancelSource(error) }, Some(error))
}

fn source_closed(cx: &mut JsContext, pid: u64) -> JsResult<()> {
    let Some(j) = job(cx, pid)? else { return Ok(()) };
    shutdown(cx, pid, if j.prevent_close { Action::None } else { Action::CloseDest }, None)
}

/// Waits for the destination to want a chunk, then reads one.
fn pipe_next(cx: &mut JsContext, pid: u64) -> JsResult<()> {
    let Some(j) = job(cx, pid)?.filter(|j| !j.shutting_down) else { return Ok(()) };
    let ready = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, j.writer, HostClass::WritableStreamWriter)?;
        Ok(h.writable_streams.writers[&id].ready.value())
    })?;
    let read = bound(cx, |cx, _, a| {
        let pid = pipe_id(arg(a, 0));
        if let Some(j) = job(cx, pid)?.filter(|j| !j.shutting_down) {
            readable::read_stream(cx, j.rs, ReadRequest::Pipe(pid))?;
        }
        Ok(JsValue::UNDEFINED)
    }, &[JsValue::number(pid as f64)]);
    let noop = bound(cx, |_, _, _| Ok(JsValue::UNDEFINED), &[]);
    then(cx, ready, read, noop)?;
    Ok(())
}

pub(crate) fn pipe_chunk(cx: &mut JsContext, pid: u64, chunk: JsValue) -> JsResult<()> {
    let Some(j) = job(cx, pid)? else { return Ok(()) };
    // The write runs in a microtask so `enqueue()` never calls the sink itself.
    let write = bound(cx, |cx, _, a| write_chunk(cx, arg(a, 0), arg(a, 1)), &[j.writer, chunk]);
    let start = resolved(cx)?;
    let write = then(cx, start, write, JsValue::UNDEFINED)?;
    cx.root(write);
    let noop = bound(cx, |_, _, _| Ok(JsValue::UNDEFINED), &[]);
    let settled = then(cx, write, JsValue::UNDEFINED, noop)?;
    with_host(cx, |_, h| {
        if let Some(j) = h.writable_streams.pipes.get_mut(&pid) { j.current_write = settled; }
        Ok(())
    })?;
    let next = bound(cx, |cx, _, a| {
        pipe_next(cx, pipe_id(arg(a, 0)))?;
        Ok(JsValue::UNDEFINED)
    }, &[JsValue::number(pid as f64)]);
    let done = resolved(cx)?;
    then(cx, done, next, JsValue::UNDEFINED)?;
    Ok(())
}

/// `shutdownWithAction`: accepted chunks are written before the action runs.
fn shutdown(cx: &mut JsContext, pid: u64, action: Action, error: Option<JsValue>) -> JsResult<()> {
    let ws = with_host(cx, |_, h| {
        let Some(j) = h.writable_streams.pipes.get_mut(&pid).filter(|j| !j.shutting_down) else { return Ok(None) };
        (j.shutting_down, j.action, j.error) = (true, action, error);
        Ok(Some(j.ws))
    })?;
    let Some(ws) = ws else { return Ok(()) };
    if state(cx, ws, |_, s| s.status == WritableStatus::Writable && !s.close_queued_or_in_flight())? {
        await_writes(cx, pid)
    } else {
        run_action(cx, pid)
    }
}

fn await_writes(cx: &mut JsContext, pid: u64) -> JsResult<()> {
    let Some(j) = job(cx, pid)? else { return Ok(()) };
    let check = bound(cx, |cx, _, a| {
        let pid = pipe_id(arg(a, 0));
        if let Some(j) = job(cx, pid)? {
            if j.current_write == arg(a, 1) { run_action(cx, pid)?; } else { await_writes(cx, pid)?; }
        }
        Ok(JsValue::UNDEFINED)
    }, &[JsValue::number(pid as f64), j.current_write]);
    then(cx, j.current_write, check, check)?;
    Ok(())
}

fn run_action(cx: &mut JsContext, pid: u64) -> JsResult<()> {
    let Some(j) = job(cx, pid)? else { return Ok(()) };
    let p = match j.action {
        Action::None => return finalize(cx, pid, j.error),
        Action::AbortDest(e) => abort_stream(cx, j.ws, e)?,
        Action::CancelSource(e) => readable::cancel_stream(cx, j.rs, e)?,
        Action::CloseDest => {
            let (status, error, closing) = state(cx, j.ws, |_, s| (s.status, s.stored_error, s.close_queued_or_in_flight()))?;
            if closing || status == WritableStatus::Closed { resolved(cx)? }
            else if status == WritableStatus::Errored { rejected(cx, error)? }
            else { close_writable(cx, j.ws)? }
        }
        Action::Signal(reason) => {
            let abort = if !j.prevent_abort && state(cx, j.ws, |_, s| s.status == WritableStatus::Writable)? {
                abort_stream(cx, j.ws, reason)?
            } else { resolved(cx)? };
            cx.root(abort);
            let readable_open = with_host(cx, |_, h| Ok(h.host_streams[&j.rs].status == StreamStatus::Readable))?;
            let cancel = if !j.prevent_cancel && readable_open { readable::cancel_stream(cx, j.rs, reason)? } else { resolved(cx)? };
            cx.root(cancel);
            let both = JsValue::from_obj(cx.vm.new_array(vec![abort, cancel]));
            cx.root(both);
            let all = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().promise_all))?;
            cx.call(JsValue::from_obj(all), JsValue::from_obj(cx.vm.realm.promise_ctor), &[both])?
        }
    };
    react(cx, p, |cx, _, a| {
        let pid = pipe_id(arg(a, 0));
        let error = job(cx, pid)?.and_then(|j| j.error);
        finalize(cx, pid, error)?;
        Ok(JsValue::UNDEFINED)
    }, |cx, _, a| {
        finalize(cx, pipe_id(arg(a, 0)), Some(arg(a, 1)))?;
        Ok(JsValue::UNDEFINED)
    }, &[JsValue::number(pid as f64)])?;
    Ok(())
}

fn finalize(cx: &mut JsContext, pid: u64, error: Option<JsValue>) -> JsResult<()> {
    let Some(j) = with_host(cx, |_, h| Ok(h.writable_streams.pipes.remove(&pid)))? else { return Ok(()) };
    j.cap.root(cx);
    for v in [j.reader, j.writer, j.signal, j.abort_listener].into_iter().chain(error) { cx.root(v); }
    release_writer(cx, j.writer)?;
    readable::release_reader(cx, j.reader)?;
    if !j.abort_listener.is_undefined() { signal_listener(cx, j.signal, j.abort_listener, false)?; }
    let result = match error { Some(e) => Err(JsException::Thrown(e)), None => Ok(JsValue::UNDEFINED) };
    j.cap.settle_stream(cx, result)?;
    Ok(())
}

fn signal_reason(cx: &mut JsContext, signal: JsValue) -> JsResult<Option<JsValue>> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, signal, HostClass::AbortSignal)?;
    let s = &h.host_aborts[&id];
    Ok(if s.aborted { Some(s.reason.unwrap_or(JsValue::UNDEFINED)) } else { None })
}

fn abort_pipe(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let pid = pipe_id(arg(a, 0));
    if let Some(j) = job(cx, pid)? {
        if let Some(reason) = signal_reason(cx, j.signal)? {
            cx.root(reason);
            shutdown(cx, pid, Action::Signal(reason), Some(reason))?;
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn signal_listener(cx: &mut JsContext, signal: JsValue, cb: JsValue, add: bool) -> JsResult<()> {
    let f = with_host(cx, |_, h| Ok(h.writable_streams.signal_listeners.unwrap()[usize::from(!add)]))?;
    let event = cx.vm.new_string("abort");
    cx.call(JsValue::from_obj(f), signal, &[event, cb])?;
    Ok(())
}
