//! WHATWG Streams Standard `WritableStream`, `WritableStreamDefaultWriter`,
//! `WritableStreamDefaultController`, and `ReadableStream.prototype.{pipeTo, pipeThrough}`.
use crate::transform_stream_js::{bound, then, promise, QueueStrategy, chunk_size};
use crate::fetch_js::{option, Capability};
use crate::js_host::{accessor, arg, method, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WritableStatus {
    Writable,
    Closed,
    Errored,
}

pub(crate) struct WritableStreamState {
    status: WritableStatus,
    stored_error: JsValue,
    writer_id: Option<u64>,
    writer_obj: Option<ObjId>,
    strategy: QueueStrategy,
    queued_size: f64,
    closing: bool,
    tail: JsValue,
    object: JsValue,
    write_fn: Option<ObjId>,
    close_fn: Option<ObjId>,
    abort_fn: Option<ObjId>,
    underlying: JsValue,
    controller_obj: ObjId,
}

impl WritableStreamState {
    fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_value(self.stored_error);
        if let Some(obj) = self.writer_obj { tr.mark_obj(obj); }
        tr.mark_value(self.tail); tr.mark_value(self.object); self.strategy.trace(tr);
        if let Some(f) = self.write_fn { tr.mark_obj(f); }
        if let Some(f) = self.close_fn { tr.mark_obj(f); }
        if let Some(f) = self.abort_fn { tr.mark_obj(f); }
        tr.mark_value(self.underlying);
        tr.mark_obj(self.controller_obj);
    }
}

pub(crate) struct WritableWriterState {
    stream_id: Option<u64>,
    closed_cap: Capability,
    closed_settled: bool,
    ready_cap: Capability,
    ready_pending: bool,
}

impl WritableWriterState {
    fn trace(&self, tr: &mut GcTracer<'_>) {
        self.closed_cap.trace(tr);
        self.ready_cap.trace(tr);
    }
}

#[derive(Clone, Copy)]
struct PipeJob {
    source: JsValue,
    dest: JsValue,
    signal: JsValue,
    abort_listener: JsValue,
    waiting: bool,
    stopping: bool,
    rs_id: u64,
    ws_id: u64,
    cap: Capability,
    prevent_close: bool,
    prevent_abort: bool,
    prevent_cancel: bool,
}

impl PipeJob {
    fn trace(&self, tr: &mut GcTracer<'_>) {
        for v in [self.source, self.dest, self.signal, self.abort_listener] { tr.mark_value(v); }
        self.cap.trace(tr);
    }
}

#[derive(Default)]
pub(crate) struct WritableStreams {
    streams: HashMap<u64, WritableStreamState>,
    writers: HashMap<u64, WritableWriterState>,
    pipes: HashMap<u64, PipeJob>,
    signal_listeners: Option<[ObjId; 2]>,
}

impl WritableStreams {
    pub(crate) fn trace_all_pipes(&self, tr: &mut GcTracer<'_>) {
        if let Some(methods) = self.signal_listeners { for f in methods { tr.mark_obj(f); } }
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

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "WritableStream" => Some(new_writable_stream),
        "WritableStreamDefaultWriter" => Some(new_writer),
        _ => None,
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.writable_streams.signal_listeners = Some(["addEventListener", "removeEventListener"]
        .map(|k| crate::js_host::own(vm, h.protos["AbortSignal"], k).as_obj().unwrap()));
    let ws = h.protos["WritableStream"];
    accessor(
        vm,
        ws,
        "locked",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, t, HostClass::WritableStream)?;
                Ok(JsValue::from_bool(
                    h.writable_streams.streams[&id].writer_id.is_some(),
                ))
            })
        }),
        None,
    );
    method(vm, ws, "getWriter", 0, get_writer);
    method(vm, ws, "abort", 0, stream_abort);
    method(vm, ws, "close", 0, stream_close);

    let wr = h.protos["WritableStreamDefaultWriter"];
    accessor(
        vm,
        wr,
        "closed",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, t, HostClass::WritableStreamWriter)?;
                Ok(JsValue::from_obj(
                    h.writable_streams.writers[&id].closed_cap.promise(),
                ))
            })
        }),
        None,
    );
    accessor(
        vm,
        wr,
        "ready",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, t, HostClass::WritableStreamWriter)?;
                Ok(JsValue::from_obj(
                    h.writable_streams.writers[&id].ready_cap.promise(),
                ))
            })
        }),
        None,
    );
    accessor(
        vm,
        wr,
        "desiredSize",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, t, HostClass::WritableStreamWriter)?;
                let Some(sid) = h.writable_streams.writers[&id].stream_id else {
                    return Err(vm.type_error("Writer is not attached to a stream"));
                };
                let s = &h.writable_streams.streams[&sid];
                Ok(match s.status {
                    WritableStatus::Errored => JsValue::NULL,
                    WritableStatus::Closed => JsValue::number(0.0),
                    WritableStatus::Writable => JsValue::number(s.strategy.hwm - s.queued_size),
                })
            })
        }),
        None,
    );
    method(vm, wr, "write", 0, writer_write);
    method(vm, wr, "close", 0, writer_close);
    method(vm, wr, "abort", 0, writer_abort);
    method(vm, wr, "releaseLock", 0, writer_release_lock);

    let ctrl = h.protos["WritableStreamDefaultController"];
    method(vm, ctrl, "error", 0, ctrl_error);

    let rs = h.protos["ReadableStream"];
    method(vm, rs, "pipeTo", 1, pipe_to);
    method(vm, rs, "pipeThrough", 1, pipe_through);
}

fn new_writable_stream(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("WritableStream requires new"));
    }
    let sink = arg(a, 0);
    if !sink.is_undefined() && !sink.is_object() {
        return Err(cx.vm.type_error("underlyingSink must be an object"));
    }
    let strategy = QueueStrategy::new(cx, arg(a, 1), 1.)?;
    let (start_fn, write_fn, close_fn, abort_fn) = if sink.is_object() {
        let get_cb = |cx: &mut JsContext, k: &str| -> JsResult<Option<ObjId>> {
            let v = option(cx, sink, k)?;
            if v.is_undefined() {
                return Ok(None);
            }
            if !cx.vm.is_callable(v) {
                return Err(cx.vm.type_error(&format!("{k} is not callable")));
            }
            Ok(v.as_obj())
        };
        (
            get_cb(cx, "start")?,
            get_cb(cx, "write")?,
            get_cb(cx, "close")?,
            get_cb(cx, "abort")?,
        )
    } else {
        (None, None, None, None)
    };
    let (stream, ctrl, sid) = with_host(cx, |vm, h| Ok(alloc_writable(vm, h, sink, strategy, write_fn, close_fn, abort_fn)))?;
    cx.root(stream);
    if let Some(start) = start_fn {
        let value = cx.call(JsValue::from_obj(start), sink, &[ctrl])?;
        start_writable(cx, sid, stream, value)?;
    }
    Ok(stream)
}

pub(crate) fn alloc_writable(vm: &mut Vm, h: &mut WebHost, sink: JsValue, strategy: QueueStrategy,
    write_fn: Option<ObjId>, close_fn: Option<ObjId>, abort_fn: Option<ObjId>) -> (JsValue, JsValue, u64) {
    let sid = h.fresh_id();
    let stream = h.alloc(vm, HostClass::WritableStream, sid, vec![]);
    let ctrl = h.alloc(vm, HostClass::WritableStreamController, sid, vec![stream]);
    h.writable_streams.streams.insert(sid, WritableStreamState {
        status: WritableStatus::Writable, stored_error: JsValue::UNDEFINED, writer_id: None, writer_obj: None,
        strategy, queued_size: 0., closing: false, tail: JsValue::UNDEFINED, object: stream,
        write_fn, close_fn, abort_fn, underlying: sink, controller_obj: ctrl.as_obj().unwrap(),
    });
    (stream, ctrl, sid)
}

pub(crate) fn start_writable(cx: &mut JsContext, sid: u64, stream: JsValue, start: JsValue) -> JsResult<()> {
    let p = promise(cx, Ok(start))?;
    let fail = bound(cx, operation_failed, &[stream]);
    let tail = then(cx, p, JsValue::UNDEFINED, fail)?;
    with_host(cx, |_, h| { h.writable_streams.streams.get_mut(&sid).unwrap().tail = tail; Ok(()) })
}

fn attach_writer(cx: &mut JsContext, sid: u64) -> JsResult<JsValue> {
    let closed_cap = Capability::new(cx)?;
    let ready_cap = Capability::new(cx)?;
    let mark = cx.root_mark();
    closed_cap.root(cx);
    ready_cap.root(cx);
    let (writer_val, status, stored_error, backpressure) = with_host(cx, |vm, h| {
        if h.writable_streams.streams[&sid].writer_id.is_some() {
            return Err(vm.type_error("WritableStream is already locked"));
        }
        let wid = h.fresh_id();
        let s = h.writable_streams.streams.get_mut(&sid).unwrap();
        s.writer_id = Some(wid);
        let status = s.status;
        let err = s.stored_error;
        let backpressure = status == WritableStatus::Writable && !s.closing && s.queued_size >= s.strategy.hwm;
        h.writable_streams.writers.insert(
            wid,
            WritableWriterState {
                stream_id: Some(sid),
                closed_cap,
                closed_settled: status != WritableStatus::Writable,
                ready_cap, ready_pending: backpressure,
            },
        );
        let obj = h.alloc(vm, HostClass::WritableStreamWriter, wid, vec![h.writable_streams.streams[&sid].object]);
        h.writable_streams.streams.get_mut(&sid).unwrap().writer_obj = obj.as_obj();
        Ok((obj, status, err, backpressure))
    })?;
    cx.root(writer_val);
    match status {
        WritableStatus::Writable => {
            if !backpressure { ready_cap.settle(cx, Ok(JsValue::UNDEFINED))?; }
        }
        WritableStatus::Closed => {
            ready_cap.settle(cx, Ok(JsValue::UNDEFINED))?;
            closed_cap.settle(cx, Ok(JsValue::UNDEFINED))?;
        }
        WritableStatus::Errored => {
            ready_cap.settle(cx, Err(JsException::Thrown(stored_error)))?;
            closed_cap.settle(cx, Err(JsException::Thrown(stored_error)))?;
        }
    }
    cx.root_reset(mark);
    Ok(writer_val)
}

fn new_writer(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("WritableStreamDefaultWriter requires new"));
    }
    let sid = with_host(cx, |vm, h| {
        h.receiver_id(vm, arg(a, 0), HostClass::WritableStream)
    })?;
    attach_writer(cx, sid)
}

fn get_writer(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::WritableStream))?;
    attach_writer(cx, sid)
}

fn ctrl_error(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let reason = arg(a, 0);
    let sid = with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::WritableStreamController)
    })?;
    error_writable(cx, sid, reason)?;
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn error_writable(cx: &mut JsContext, sid: u64, err: JsValue) -> JsResult<()> {
    let wid = with_host(cx, |_, h| {
        let Some(s) = h.writable_streams.streams.get_mut(&sid) else {
            return Ok(None);
        };
        if s.status != WritableStatus::Writable {
            return Ok(None);
        }
        s.status = WritableStatus::Errored;
        s.stored_error = err;
        Ok(s.writer_id)
    })?;
    if let Some(wid) = wid {
        let cap = with_host(cx, |_, h| {
            let Some(w) = h.writable_streams.writers.get_mut(&wid) else {
                return Ok(None);
            };
            if w.closed_settled {
                return Ok(None);
            }
            w.closed_settled = true;
            Ok(Some((w.closed_cap, w.ready_pending.then_some(w.ready_cap))))
        })?;
        if let Some((closed, ready)) = cap {
            closed.settle(cx, Err(JsException::Thrown(err)))?;
            if let Some(cap) = ready { cap.settle(cx, Err(JsException::Thrown(err)))?; }
        }
        let source = with_host(cx, |_, h| Ok(h.writable_streams.pipes.get(&wid).map(|p| p.rs_id)))?;
        if let Some(rs) = source { wake_pipe(cx, rs)?; }
    }
    Ok(())
}

fn update_ready(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let update = with_host(cx, |_, h| {
        let s = &h.writable_streams.streams[&sid];
        let pending = !s.closing && s.status == WritableStatus::Writable && s.queued_size >= s.strategy.hwm;
        let writer = s.writer_id.and_then(|id| h.writable_streams.writers.get_mut(&id).map(|w| (id, w)));
        Ok(writer.and_then(|(id, w)| {
            if w.ready_pending == pending { return None; }
            w.ready_pending = pending;
            Some((id, pending, w.ready_cap))
        }))
    })?;
    if let Some((id, pending, cap)) = update {
        if pending {
            let next = Capability::new(cx)?;
            with_host(cx, |_, h| { h.writable_streams.writers.get_mut(&id).unwrap().ready_cap = next; Ok(()) })?;
        } else { cap.settle(cx, Ok(JsValue::UNDEFINED))?; }
    }
    Ok(())
}

fn operation_failed(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, arg(a, 0), HostClass::WritableStream))?;
    let reason = arg(a, 1);
    error_writable(cx, sid, reason)?;
    Err(JsException::Thrown(reason))
}

// Every operation follows its predecessor, including the sink's start promise.
fn schedule(cx: &mut JsContext, sid: u64, chunk: Option<JsValue>) -> JsResult<JsValue> {
    let measure = with_host(cx, |_, h| Ok(h.writable_streams.streams[&sid].strategy.size))?;
    let size = match chunk { Some(v) => chunk_size(cx, measure, v)?, None => 0. };
    let (stream, tail) = with_host(cx, |vm, h| {
        let s = h.writable_streams.streams.get_mut(&sid).unwrap();
        if s.status == WritableStatus::Errored { return Err(JsException::Thrown(s.stored_error)); }
        if s.closing || s.status == WritableStatus::Closed { return Err(vm.type_error("WritableStream is closing or closed")); }
        s.closing = chunk.is_none();
        s.queued_size += size;
        Ok((s.object, s.tail))
    })?;
    update_ready(cx, sid)?;
    let tail = if tail.is_undefined() { promise(cx, Ok(tail))? } else { tail };
    let close = JsValue::from_bool(chunk.is_none());
    let run = bound(cx, run_operation, &[stream, close, chunk.unwrap_or(JsValue::UNDEFINED)]);
    let result = then(cx, tail, run, JsValue::UNDEFINED)?;
    let done = bound(cx, operation_done, &[stream, close, JsValue::number(size)]);
    let fail = bound(cx, operation_failed, &[stream]);
    let result = then(cx, result, done, fail)?;
    with_host(cx, |_, h| { h.writable_streams.streams.get_mut(&sid).unwrap().tail = result; Ok(()) })?;
    Ok(result)
}

fn run_operation(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let close = cx.vm.truthy(arg(a, 1));
    let (cb, sink, ctrl) = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, arg(a, 0), HostClass::WritableStream)?;
        let s = &h.writable_streams.streams[&id];
        if s.status == WritableStatus::Errored { return Err(JsException::Thrown(s.stored_error)); }
        Ok((if close { s.close_fn } else { s.write_fn }, s.underlying, s.controller_obj))
    })?;
    let args = [arg(a, 2), JsValue::from_obj(ctrl)];
    match cb {
        Some(cb) => cx.call(JsValue::from_obj(cb), sink, if close { &[] } else { &args }),
        None => Ok(JsValue::UNDEFINED),
    }
}

fn operation_done(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, arg(a, 0), HostClass::WritableStream))?;
    let closed = with_host(cx, |vm, h| {
        let s = h.writable_streams.streams.get_mut(&sid).unwrap();
        s.queued_size -= arg(a, 2).as_number().unwrap();
        if vm.truthy(arg(a, 1)) && s.status == WritableStatus::Writable {
            s.status = WritableStatus::Closed;
            if let Some(w) = s.writer_id.and_then(|id| h.writable_streams.writers.get_mut(&id)) {
                w.closed_settled = true;
                return Ok(Some(w.closed_cap));
            }
        }
        Ok(None)
    })?;
    update_ready(cx, sid)?;
    if let Some(cap) = closed { cap.settle(cx, Ok(JsValue::UNDEFINED))?; }
    Ok(JsValue::UNDEFINED)
}

fn invoke_abort(cx: &mut JsContext, sid: u64, reason: JsValue) -> JsResult<JsValue> {
    let sink = with_host(cx, |vm, h| {
        let s = h
            .writable_streams
            .streams
            .get(&sid)
            .ok_or_else(|| vm.type_error("Invalid WritableStream"))?;
        Ok((s.status == WritableStatus::Writable).then_some((s.abort_fn, s.underlying)))
    })?;
    let Some((abort_fn, underlying)) = sink else { return Ok(JsValue::UNDEFINED); };
    error_writable(cx, sid, reason)?;
    if let Some(f) = abort_fn {
        return cx.call(JsValue::from_obj(f), underlying, &[reason]);
    }
    Ok(JsValue::UNDEFINED)
}

fn stream_close(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let res = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, t, HostClass::WritableStream)?;
        if h.writable_streams.streams[&sid].writer_id.is_some() {
            return Err(vm.type_error("Cannot close a locked WritableStream"));
        }
        Ok(sid)
    })
    .and_then(|sid| schedule(cx, sid, None));
    cap.settle(cx, res)
}

fn stream_abort(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let reason = arg(a, 0);
    let res = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, t, HostClass::WritableStream)?;
        if h.writable_streams.streams[&sid].writer_id.is_some() {
            return Err(vm.type_error("Cannot abort a locked WritableStream"));
        }
        Ok(sid)
    })
    .and_then(|sid| invoke_abort(cx, sid, reason));
    cap.settle(cx, res)
}

fn writer_write(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let chunk = arg(a, 0);
    let res = with_host(cx, |vm, h| {
        let wid = h.receiver_id(vm, t, HostClass::WritableStreamWriter)?;
        h.writable_streams.writers[&wid]
            .stream_id
            .ok_or_else(|| vm.type_error("Writer has been released"))
    })
    .and_then(|sid| schedule(cx, sid, Some(chunk)));
    cap.settle(cx, res)
}

fn writer_close(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let res = with_host(cx, |vm, h| {
        let wid = h.receiver_id(vm, t, HostClass::WritableStreamWriter)?;
        h.writable_streams.writers[&wid]
            .stream_id
            .ok_or_else(|| vm.type_error("Writer has been released"))
    })
    .and_then(|sid| schedule(cx, sid, None));
    cap.settle(cx, res)
}

fn writer_abort(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let reason = arg(a, 0);
    let res = with_host(cx, |vm, h| {
        let wid = h.receiver_id(vm, t, HostClass::WritableStreamWriter)?;
        h.writable_streams.writers[&wid]
            .stream_id
            .ok_or_else(|| vm.type_error("Writer has been released"))
    })
    .and_then(|sid| invoke_abort(cx, sid, reason));
    cap.settle(cx, res)
}

fn writer_release_lock(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let released = with_host(cx, |vm, h| {
        let wid = h.receiver_id(vm, t, HostClass::WritableStreamWriter)?;
        let w = h.writable_streams.writers.get_mut(&wid).unwrap();
        let Some(sid) = w.stream_id.take() else { return Ok(None); };
        let s = h.writable_streams.streams.get_mut(&sid).unwrap();
        s.writer_id = None;
        s.writer_obj = None;
        Ok(Some((wid, w.ready_pending.then_some(w.ready_cap), (!w.closed_settled).then_some(w.closed_cap))))
    })?;
    if let Some((wid, ready, closed)) = released {
        let ready = match ready { Some(cap) => cap, None => Capability::new(cx)? };
        let closed = match closed { Some(cap) => cap, None => Capability::new(cx)? };
        with_host(cx, |_,h| {
            let w = h.writable_streams.writers.get_mut(&wid).unwrap();
            w.ready_cap = ready; w.closed_cap = closed; w.closed_settled = true; w.ready_pending = false;
            Ok(())
        })?;
        for cap in [ready, closed] {
            let ignore = cx.vm.new_native_fn("", 0, |_,_,_| Ok(JsValue::UNDEFINED), false);
            then(cx, JsValue::from_obj(cap.promise()), JsValue::UNDEFINED, JsValue::from_obj(ignore))?;
            let err = cx.vm.type_error("Writer lock released");
            cap.settle(cx, Err(err))?;
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn pipe_to(cx: &mut JsContext, source: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let result = start_pipe(cx, source, arg(a, 0), arg(a, 1));
    match result { Ok(p) => Ok(p), Err(e) => promise(cx, Err(e)) }
}

fn pipe_through(cx: &mut JsContext, source: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let pair = arg(a, 0);
    let readable = option(cx, pair, "readable")?;
    let writable = option(cx, pair, "writable")?;
    with_host(cx, |vm, h| h.receiver_id(vm, readable, HostClass::ReadableStream))?;
    let p = start_pipe(cx, source, writable, arg(a, 1))?;
    let ignore = cx.vm.new_native_fn("", 0, |_, _, _| Ok(JsValue::UNDEFINED), false);
    then(cx, p, JsValue::UNDEFINED, JsValue::from_obj(ignore))?;
    Ok(readable)
}

fn start_pipe(cx: &mut JsContext, source: JsValue, dest: JsValue, opts: JsValue) -> JsResult<JsValue> {
    let mut flag = |k| option(cx, opts, k).map(|v| cx.vm.truthy(v));
    let (prevent_close, prevent_abort, prevent_cancel) = (flag("preventClose")?, flag("preventAbort")?, flag("preventCancel")?);
    let signal = option(cx, opts, "signal")?;
    let cap = Capability::new(cx)?;
    let (pid, aborted) = with_host(cx, |vm, h| {
        let rs_id = h.receiver_id(vm, source, HostClass::ReadableStream)?;
        let ws_id = h.receiver_id(vm, dest, HostClass::WritableStream)?;
        let aborted = if signal.is_undefined() { false } else {
            let id = h.receiver_id(vm, signal, HostClass::AbortSignal)?;
            h.host_aborts[&id].aborted
        };
        if h.host_streams[&rs_id].reader_id.is_some() || h.writable_streams.streams[&ws_id].writer_id.is_some() {
            return Err(vm.type_error("Cannot pipe a locked stream"));
        }
        let pid = h.fresh_id();
        let rs = h.host_streams.get_mut(&rs_id).unwrap();
        rs.reader_id = Some(pid);
        rs.disturbed = true;
        h.writable_streams.streams.get_mut(&ws_id).unwrap().writer_id = Some(pid);
        h.writable_streams.pipes.insert(pid, PipeJob {
            source, dest, signal, abort_listener: JsValue::UNDEFINED, rs_id, ws_id, cap,
            prevent_close, prevent_abort, prevent_cancel, waiting: false, stopping: false,
        });
        Ok((JsValue::number(pid as f64), aborted))
    })?;
    if !signal.is_undefined() {
        let listener = bound(cx, abort_pipe, &[pid]);
        with_host(cx, |_, h| { h.writable_streams.pipes.get_mut(&(pid.as_number().unwrap() as u64)).unwrap().abort_listener = listener; Ok(()) })?;
        if aborted { abort_pipe(cx, signal, &[pid])?; return Ok(JsValue::from_obj(cap.promise())); }
        signal_listener(cx, signal, listener, true)?;
    }
    queue_step(cx, pid)?;
    Ok(JsValue::from_obj(cap.promise()))
}

fn signal_listener(cx: &mut JsContext, signal: JsValue, cb: JsValue, add: bool) -> JsResult<()> {
    let f = with_host(cx, |_, h| Ok(h.writable_streams.signal_listeners.unwrap()[usize::from(!add)]))?;
    let event = cx.vm.new_string("abort");
    cx.call(JsValue::from_obj(f), signal, &[event, cb])?;
    Ok(())
}

fn queue_step(cx: &mut JsContext, pid: JsValue) -> JsResult<()> {
    let cb = bound(cx, pipe_step, &[pid]);
    let queue = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().queue_microtask))?;
    cx.call(JsValue::from_obj(queue), JsValue::UNDEFINED, &[cb])?;
    Ok(())
}

// An idle source wakes its pipe exactly once when data, EOF, or an error arrives.
pub(crate) fn wake_pipe(cx: &mut JsContext, rs_id: u64) -> JsResult<()> {
    let pid = with_host(cx, |_, h| {
        let s = h.host_streams.get_mut(&rs_id).unwrap();
        let job = s.reader_id.and_then(|pid| h.writable_streams.pipes.get_mut(&pid));
        if let Some(job) = job.filter(|j| j.waiting && !j.stopping) {
            job.waiting = false;
            s.pipe_waiting = false;
            return Ok(s.reader_id);
        }
        Ok(None)
    })?;
    if let Some(pid) = pid { queue_step(cx, JsValue::number(pid as f64))?; }
    Ok(())
}

enum PipeStep { Write(JsValue), Close, Abort(JsValue), Cancel(JsValue), Wait, Finished }

fn pipe_step(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    use crate::streams_js::StreamStatus;
    let key = arg(a, 0);
    let pid = key.as_number().unwrap() as u64;
    let (step, job) = with_host(cx, |vm, h| {
        let Some(job) = h.writable_streams.pipes.get_mut(&pid).filter(|j| !j.stopping) else { return Ok((PipeStep::Finished, None)); };
        let ws = &h.writable_streams.streams[&job.ws_id];
        let rs = h.host_streams.get_mut(&job.rs_id).unwrap();
        let step = if rs.status == StreamStatus::Errored { PipeStep::Abort(rs.stored_error) }
        else if ws.status == WritableStatus::Errored { PipeStep::Cancel(ws.stored_error) }
        else if ws.status == WritableStatus::Closed || ws.closing {
            let JsException::Thrown(e) = vm.type_error("Pipe destination is closed") else { unreachable!() };
            PipeStep::Cancel(e)
        } else if ws.strategy.hwm == 0. && rs.status == StreamStatus::Readable {
            job.waiting = true;
            PipeStep::Finished
        } else if let Some(chunk) = rs.pop() {
            if rs.close_requested && rs.queue.is_empty() { rs.status = StreamStatus::Closed; }
            PipeStep::Write(chunk)
        } else if let Some((bytes, offset)) = rs.bytes_source.take() {
            rs.status = StreamStatus::Closed;
            rs.close_requested = true;
            let data = if offset == 0 { bytes } else { bytes[offset..].to_vec() };
            vm.check_alloc(data.len())?;
            PipeStep::Write(JsValue::from_obj(vm.new_uint8_array(data)))
        } else if rs.status == StreamStatus::Closed || rs.close_requested { PipeStep::Close }
        else {
            job.waiting = true;
            rs.pipe_waiting = true;
            PipeStep::Wait
        };
        Ok((step, Some(*job)))
    })?;
    let Some(job) = job else { return Ok(JsValue::UNDEFINED); };
    match step {
        PipeStep::Write(chunk) => {
            cx.root(chunk);
            let result = schedule(cx, job.ws_id, Some(chunk));
            let success = bound(cx, pipe_step, &[key]);
            let fail = bound(cx, pipe_write_failed, &[key]);
            let p = promise(cx, result)?;
            then(cx, p, success, fail)?;
        }
        PipeStep::Wait => crate::streams_js::pull_if_needed(cx, job.rs_id)?,
        PipeStep::Close => {
            let result = if job.prevent_close { Ok(JsValue::UNDEFINED) } else { schedule(cx, job.ws_id, None) };
            stop_pipe(cx, key, result, None)?;
        }
        PipeStep::Abort(e) => {
            let result = if job.prevent_abort { Ok(JsValue::UNDEFINED) } else { invoke_abort(cx, job.ws_id, e) };
            stop_pipe(cx, key, result, Some(e))?;
        }
        PipeStep::Cancel(e) => { pipe_write_failed(cx, JsValue::UNDEFINED, &[key, e])?; }
        PipeStep::Finished => {}
    }
    Ok(JsValue::UNDEFINED)
}

fn pipe_write_failed(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (key, reason) = (arg(a, 0), arg(a, 1));
    let job = with_host(cx, |_, h| Ok(h.writable_streams.pipes.get(&(key.as_number().unwrap() as u64)).copied()))?;
    if let Some(job) = job.filter(|j| !j.stopping) {
        let result = if job.prevent_cancel { Ok(JsValue::UNDEFINED) }
            else { crate::streams_js::cancel_stream(cx, job.rs_id, reason) };
        stop_pipe(cx, key, result, Some(reason))?;
    }
    Ok(JsValue::UNDEFINED)
}

fn abort_pipe(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let key = arg(a, 0);
    let job = with_host(cx, |_, h| Ok(h.writable_streams.pipes.get(&(key.as_number().unwrap() as u64)).copied()))?;
    if let Some(job) = job.filter(|j| !j.stopping) {
        let reason = with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, job.signal, HostClass::AbortSignal)?;
            Ok(h.host_aborts[&id].reason)
        })?;
        if let Some(reason) = reason {
            let abort = if job.prevent_abort { Ok(JsValue::UNDEFINED) } else { invoke_abort(cx, job.ws_id, reason) };
            let abort = promise(cx, abort)?;
            let cancel = if job.prevent_cancel { Ok(JsValue::UNDEFINED) } else { crate::streams_js::cancel_stream(cx, job.rs_id, reason) };
            let cancel = promise(cx, cancel)?;
            let both = JsValue::from_obj(cx.vm.new_array(vec![abort, cancel]));
            let all = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().promise_all))?;
            let result = cx.call(JsValue::from_obj(all), JsValue::from_obj(cx.vm.realm.promise_ctor), &[both]);
            stop_pipe(cx, key, result, Some(reason))?;
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn stop_pipe(cx: &mut JsContext, key: JsValue, result: JsResult<JsValue>, reason: Option<JsValue>) -> JsResult<()> {
    with_host(cx, |_, h| {
        if let Some(j) = h.writable_streams.pipes.get_mut(&(key.as_number().unwrap() as u64)) { j.stopping = true; }
        Ok(())
    })?;
    let ok = bound(cx, finish_pipe, &[key, JsValue::from_bool(reason.is_some()), reason.unwrap_or(JsValue::UNDEFINED)]);
    let fail = bound(cx, finish_pipe, &[key, JsValue::TRUE]);
    let p = promise(cx, result)?;
    then(cx, p, ok, fail)?;
    Ok(())
}

fn finish_pipe(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let pid = arg(a, 0).as_number().unwrap() as u64;
    let job = with_host(cx, |_, h| {
        let job = h.writable_streams.pipes.remove(&pid);
        if let Some(j) = job {
            let rs = h.host_streams.get_mut(&j.rs_id).unwrap();
            rs.reader_id = None;
            rs.pipe_waiting = false;
            h.writable_streams.streams.get_mut(&j.ws_id).unwrap().writer_id = None;
        }
        Ok(job)
    })?;
    if let Some(job) = job {
        job.cap.root(cx);
        if !job.signal.is_undefined() { signal_listener(cx, job.signal, job.abort_listener, false)?; }
        let result = if cx.vm.truthy(arg(a, 1)) { Err(JsException::Thrown(arg(a, 2))) } else { Ok(JsValue::UNDEFINED) };
        job.cap.settle(cx, result)?;
    }
    Ok(JsValue::UNDEFINED)
}
