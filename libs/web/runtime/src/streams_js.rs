//! WHATWG Streams Standard `ReadableStream`, `ReadableStreamDefaultReader`,
//! `ReadableStreamBYOBReader`, and `ReadableStreamDefaultController`, wired to
//! Fetch `Request.body` / `Response.body`.
use crate::transform_stream_js::{self as transform, ByobRequest, QueueStrategy};
use crate::fetch_js::{option, Capability};
use crate::js_host::{accessor, arg, field, method, prop, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectKind};
use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamStatus {
    Readable,
    Closed,
    Errored,
}

pub(crate) struct StreamState {
    pub(crate) status: StreamStatus,
    pub(crate) stored_error: JsValue,
    pub(crate) queue: VecDeque<JsValue>,
    pub(crate) read_requests: VecDeque<ReadWaiter>,
    pub(crate) strategy: QueueStrategy,
    pub(crate) pipe_waiting: bool,
    pub(crate) reader_id: Option<u64>,
    reader_obj: Option<ObjId>,
    pub(crate) disturbed: bool,
    pub(crate) close_requested: bool,
    pub(crate) started: bool,
    pub(crate) pulling: bool,
    pull_again: bool,
    pub(crate) pull_fn: Option<ObjId>,
    cancel_fn: Option<ObjId>,
    pub(crate) underlying: JsValue,
    controller_obj: ObjId,
    byte_stream: bool,
    /// Fast path for Fetch byte-backed streams (`Response`/`Request`).
    pub(crate) bytes_source: Option<(Vec<u8>, usize)>,
    /// Internal byte-collector consumer (used by `Response.text()/blob()/...` without touching `Object.prototype.then`).
    collector: Option<ByteCollector>,
}

pub(crate) enum ReadWaiter {
    Default(Capability),
    Byob(ByobRequest),
}

struct ByteCollector {
    cap: Capability,
    chunks: Vec<u8>,
    kind: &'static str,
    mime: String,
    realm_doc: Option<makepad_web_dom::NodeId>,
}

pub(crate) struct ReaderState {
    stream_id: Option<u64>,
    byob: bool,
    closed_cap: Capability,
    closed_settled: bool,
}

impl StreamState {
    pub(crate) fn has_demand(&self) -> bool { self.collector.is_some() || !self.read_requests.is_empty() || self.pipe_waiting || self.strategy.desired(self.queue.len()) > 0.0 }
    pub(crate) fn pop(&mut self) -> Option<JsValue> { self.strategy.pop(); self.queue.pop_front() }
    pub(crate) fn is_locked_or_disturbed(&self) -> bool { self.reader_id.is_some() || self.disturbed }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        self.strategy.trace(tr);
        if let Some(obj) = self.reader_obj { tr.mark_obj(obj); }
        tr.mark_value(self.stored_error);
        for &v in &self.queue { tr.mark_value(v); }
        for w in &self.read_requests {
            match w {
                ReadWaiter::Default(c) => c.trace(tr),
                ReadWaiter::Byob(r) => r.trace(tr),
            }
        }
        if let Some(f) = self.pull_fn { tr.mark_obj(f); }
        if let Some(f) = self.cancel_fn { tr.mark_obj(f); }
        tr.mark_value(self.underlying);
        tr.mark_obj(self.controller_obj);
        if let Some(col) = &self.collector { col.cap.trace(tr); }
    }
}

impl ReaderState {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        self.closed_cap.trace(tr);
    }
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "ReadableStream" => Some(new_stream),
        "ReadableStreamDefaultReader" => Some(new_default_reader),
        "ReadableStreamBYOBReader" => Some(new_byob_reader),
        _ => None,
    }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let rs = h.protos["ReadableStream"];
    accessor(vm, rs, "locked", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::ReadableStream)?;
        Ok(JsValue::from_bool(h.host_streams[&id].reader_id.is_some()))
    })), None);
    method(vm, rs, "getReader", 0, get_reader);
    method(vm, rs, "cancel", 0, stream_cancel);
    method(vm, rs, "tee", 0, stream_tee);

    for name in ["ReadableStreamDefaultReader", "ReadableStreamBYOBReader"] {
        let rp = h.protos[name];
        accessor(vm, rp, "closed", Some(|cx, t, _| with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::ReadableStreamReader)?;
            Ok(JsValue::from_obj(h.host_stream_readers[&id].closed_cap.promise()))
        })), None);
        method(vm, rp, "read", 0, reader_read);
        method(vm, rp, "cancel", 0, reader_cancel);
        method(vm, rp, "releaseLock", 0, reader_release_lock);
    }

    for ctrl in [h.protos["ReadableStreamDefaultController"], h.protos["ReadableByteStreamController"]] {
        accessor(vm, ctrl, "desiredSize", Some(|cx, t, _| with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::ReadableStreamController)?;
            let s = &h.host_streams[&id];
            Ok(match s.status {
                StreamStatus::Errored => JsValue::NULL,
                StreamStatus::Closed => JsValue::number(0.),
                StreamStatus::Readable => JsValue::number(s.strategy.desired(s.queue.len())),
            })
        })), None);
        method(vm, ctrl, "enqueue", 0, ctrl_enqueue);
        method(vm, ctrl, "close", 0, ctrl_close);
        method(vm, ctrl, "error", 0, ctrl_error);
    }
}

pub(crate) fn read_result(vm: &mut Vm, value: JsValue, done: bool) -> JsValue {
    let o = vm.new_object();
    field(vm, o, "value", value);
    field(vm, o, "done", JsValue::from_bool(done));
    JsValue::from_obj(o)
}

fn new_stream(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("ReadableStream requires new"));
    }
    let source = arg(a, 0);
    if !source.is_undefined() && !source.is_object() {
        return Err(cx.vm.type_error("underlyingSource must be an object"));
    }
    let (byte_stream, start_fn, pull_fn, cancel_fn) = if source.is_object() {
        let ty = option(cx, source, "type")?;
        let byte_stream = if ty.is_undefined() {
            false
        } else {
            let s = cx.to_string(ty)?;
            if &*s == "bytes" { true } else { return Err(cx.vm.range_error("Invalid ReadableStream type")); }
        };
        let get_cb = |cx: &mut JsContext, k: &str| -> JsResult<Option<ObjId>> {
            let v = option(cx, source, k)?;
            if v.is_undefined() { return Ok(None); }
            if !cx.vm.is_callable(v) { return Err(cx.vm.type_error(&format!("{k} is not callable"))); }
            Ok(v.as_obj())
        };
        (byte_stream, get_cb(cx, "start")?, get_cb(cx, "pull")?, get_cb(cx, "cancel")?)
    } else {
        (false, None, None, None)
    };
    let strategy = QueueStrategy::new(cx, arg(a, 1), if byte_stream { 0. } else { 1. })?;
    if byte_stream && strategy.size.is_some() { return Err(cx.vm.range_error("Byte streams cannot have a size strategy")); }
    let fallback = with_host(cx, |_, h| Ok(h.protos["ReadableStream"]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let (id, stream_val, ctrl_val) = with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let ctrl = h.alloc(vm, HostClass::ReadableStreamController, id, vec![]);
        let ctrl_obj = ctrl.as_obj().unwrap();
        if byte_stream { vm.set_object_proto(ctrl_obj, Some(h.protos["ReadableByteStreamController"])); }
        h.host_streams.insert(id, StreamState {
            status: StreamStatus::Readable,
            stored_error: JsValue::UNDEFINED,
            queue: VecDeque::new(),
            read_requests: VecDeque::new(), strategy, pipe_waiting: false,
            reader_id: None, reader_obj: None,
            disturbed: false,
            close_requested: false,
            started: false,
            pulling: false,
            pull_again: false,
            pull_fn,
            cancel_fn,
            underlying: if source.is_object() { source } else { JsValue::UNDEFINED },
            controller_obj: ctrl_obj,
            byte_stream,
            bytes_source: None,
            collector: None,
        });
        let stream = h.alloc_with_proto(vm, HostClass::ReadableStream, proto, id, vec![]);
        if let ObjectKind::Host { internal, .. } = &mut vm.heap.obj_mut(ctrl_obj).kind { internal.push(stream); }
        Ok((id, stream, ctrl))
    })?;
    let mark = cx.root_mark();
    cx.root(stream_val);
    cx.root(ctrl_val);
    let init_res = (|| -> JsResult<()> {
        if let Some(start) = start_fn {
            let ret = cx.call(JsValue::from_obj(start), source, &[ctrl_val])?;
            let then = if ret.is_object() { prop(cx, ret, "then")? } else { JsValue::UNDEFINED };
            if cx.vm.is_callable(then) {
                let on_ok = bound_stream_cb(cx.vm, id, 1);
                let on_err = bound_stream_cb(cx.vm, id, 2);
                cx.call(then, ret, &[on_ok, on_err])?;
                return Ok(());
            }
        }
        with_host(cx, |_, h| {
            if let Some(s) = h.host_streams.get_mut(&id) { s.started = true; }
            Ok(())
        })?;
        pull_if_needed(cx, id)?;
        Ok(())
    })();
    cx.root_reset(mark);
    init_res?;
    Ok(stream_val)
}

fn bound_stream_cb(vm: &mut Vm, stream_id: u64, tag: u32) -> JsValue {
    let cb = vm.new_native_fn("streamHook", 1, |cx, _, a| {
        let sid = arg(a, 0).as_number().unwrap_or(0.) as u64;
        let tag = arg(a, 1).as_number().unwrap_or(0.) as u32;
        let val = arg(a, 2);
        match tag {
            1 => {
                with_host(cx, |_, h| { if let Some(s) = h.host_streams.get_mut(&sid) { s.started = true; } Ok(()) })?;
                pull_if_needed(cx, sid)?;
            }
            2 => { error_stream(cx, sid, val)?; }
            3 => {
                let again = with_host(cx, |_, h| {
                    let Some(s) = h.host_streams.get_mut(&sid) else { return Ok(false); };
                    s.pulling = false;
                    let again = s.pull_again;
                    s.pull_again = false;
                    Ok(again)
                })?;
                if again { pull_if_needed(cx, sid)?; }
            }
            _ => {}
        }
        Ok(JsValue::UNDEFINED)
    }, false);
    JsValue::from_obj(vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::BoundFn {
        target: cb,
        bound_this: JsValue::UNDEFINED,
        bound_args: vec![JsValue::number(stream_id as f64), JsValue::number(f64::from(tag))],
    }))
}

fn alloc_stream(vm: &mut Vm, h: &mut WebHost, state: impl FnOnce(ObjId) -> StreamState) -> ObjId {
    let id = h.fresh_id();
    let ctrl = h.alloc(vm, HostClass::ReadableStreamController, id, vec![]).as_obj().unwrap();
    h.host_streams.insert(id, state(ctrl));
    let stream = h.alloc(vm, HostClass::ReadableStream, id, vec![]);
    if let ObjectKind::Host { internal, .. } = &mut vm.heap.obj_mut(ctrl).kind { internal.push(stream); }
    stream.as_obj().unwrap()
}

fn closed_state(ctrl: ObjId, reader_id: Option<u64>, disturbed: bool, byte_stream: bool) -> StreamState {
    StreamState {
        status: StreamStatus::Closed, stored_error: JsValue::UNDEFINED, queue: VecDeque::new(),
        read_requests: VecDeque::new(), strategy: QueueStrategy::default(), pipe_waiting: false, reader_id, reader_obj: None, disturbed, close_requested: true, started: true,
        pulling: false, pull_again: false, pull_fn: None, cancel_fn: None, underlying: JsValue::UNDEFINED,
        controller_obj: ctrl, byte_stream, bytes_source: None, collector: None,
    }
}

pub(crate) fn transform_readable(vm: &mut Vm, h: &mut WebHost, owner: JsValue, strategy: QueueStrategy) -> ObjId {
    alloc_stream(vm, h, |ctrl| {
        let mut s = closed_state(ctrl, None, false, false);
        s.status = StreamStatus::Readable;
        s.close_requested = false;
        s.underlying = owner;
        s.strategy = strategy;
        s
    })
}

pub(crate) fn stream_from_text_chunks(vm: &mut Vm, h: &mut WebHost, chunks: Vec<JsValue>) -> ObjId {
    alloc_stream(vm, h, |ctrl| {
        let mut s = closed_state(ctrl, None, false, false);
        if !chunks.is_empty() { s.status = StreamStatus::Readable; s.queue = VecDeque::from(chunks); }
        s
    })
}

pub(crate) fn text_stream_from_stream(vm: &mut Vm, h: &mut WebHost, stream: ObjId) -> JsResult<ObjId> {
    let sid = h.receiver_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)?;
    if { let s = &h.host_streams[&sid]; s.reader_id.is_some() || s.disturbed } {
        return Err(vm.type_error("Body is unusable"));
    }
    let lock_id = h.fresh_id();
    let s = h.host_streams.get_mut(&sid).unwrap();
    s.disturbed = true;
    s.reader_id = Some(lock_id);
    let mut raw = Vec::new();
    if let Some((b, o)) = s.bytes_source.take() { raw.extend_from_slice(&b[o..]); }
    while let Some(chunk) = s.pop() {
        if let Some(bytes) = extract_uint8_chunk(vm, chunk) { raw.extend_from_slice(&bytes); }
    }
    s.status = StreamStatus::Closed;
    s.close_requested = true;
    let chunks = if raw.is_empty() { vec![] } else { vec![vm.new_string(&String::from_utf8_lossy(&raw))] };
    Ok(stream_from_text_chunks(vm, h, chunks))
}

pub(crate) fn stream_from_bytes(vm: &mut Vm, h: &mut WebHost, bytes: Vec<u8>) -> ObjId {
    alloc_stream(vm, h, |ctrl| {
        let mut s = closed_state(ctrl, None, false, true);
        if !bytes.is_empty() {
            s.status = StreamStatus::Readable;
            s.close_requested = false;
            s.bytes_source = Some((bytes, 0));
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
    let old_ctrl = h.host_streams[&old_id].controller_obj;
    let mut moved = std::mem::replace(h.host_streams.get_mut(&old_id).unwrap(), closed_state(old_ctrl, Some(lock_id), true, true));
    alloc_stream(vm, h, |new_ctrl| { moved.controller_obj = new_ctrl; moved })
}

pub(crate) fn is_locked_or_disturbed(vm: &Vm, h: &WebHost, stream: ObjId) -> bool {
    h.try_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)
        .and_then(|id| h.host_streams.get(&id))
        .is_some_and(|s| s.reader_id.is_some() || s.disturbed)
}

pub(crate) fn is_disturbed(vm: &Vm, h: &WebHost, stream: ObjId) -> bool {
    h.try_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)
        .and_then(|id| h.host_streams.get(&id))
        .is_some_and(|s| s.disturbed)
}

pub(crate) fn stream_bytes_if_simple(vm: &Vm, h: &WebHost, stream: ObjId) -> Option<Vec<u8>> {
    let id = h.try_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)?;
    let s = h.host_streams.get(&id)?;
    if s.disturbed || s.reader_id.is_some() || s.pull_fn.is_some() { return None; }
    if let Some((bytes, off)) = &s.bytes_source {
        return Some(bytes[*off..].to_vec());
    }
    if s.status == StreamStatus::Closed && s.queue.is_empty() {
        return Some(Vec::new());
    }
    None
}

fn new_default_reader(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("ReadableStreamDefaultReader requires new"));
    }
    acquire_reader(cx, arg(a, 0), false)
}

fn new_byob_reader(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("ReadableStreamBYOBReader requires new"));
    }
    acquire_reader(cx, arg(a, 0), true)
}

fn get_reader(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let opts = arg(a, 0);
    let byob = if opts.is_nullish() {
        false
    } else {
        let m = option(cx, opts, "mode")?;
        if m.is_undefined() { false }
        else if &*cx.to_string(m)? == "byob" { true }
        else { return Err(cx.vm.type_error("Invalid getReader mode")); }
    };
    acquire_reader(cx, t, byob)
}

fn acquire_reader(cx: &mut JsContext, stream: JsValue, byob: bool) -> JsResult<JsValue> {
    let closed_cap = Capability::new(cx)?;
    let mark = cx.root_mark();
    closed_cap.root(cx);
    let res = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, stream, HostClass::ReadableStream)?;
        let (byte_stream, locked) = {
            let s = &h.host_streams[&sid];
            (s.byte_stream, s.reader_id.is_some())
        };
        if byob && !byte_stream {
            return Err(vm.type_error("Cannot get a BYOB reader for a non-byte stream"));
        }
        if locked {
            return Err(vm.type_error("ReadableStream is already locked"));
        }
        let rid = h.fresh_id();
        let (status, stored_error) = {
            let s = h.host_streams.get_mut(&sid).unwrap();
            s.reader_id = Some(rid);
            (s.status, s.stored_error)
        };
        h.host_stream_readers.insert(rid, ReaderState {
            stream_id: Some(sid),
            byob,
            closed_cap,
            closed_settled: false,
        });
        let proto = h.protos[if byob { "ReadableStreamBYOBReader" } else { "ReadableStreamDefaultReader" }];
        let reader = h.alloc_with_proto(vm, HostClass::ReadableStreamReader, proto, rid, vec![stream]);
        h.host_streams.get_mut(&sid).unwrap().reader_obj = reader.as_obj();
        Ok((reader, rid, status, stored_error))
    });
    let (reader, rid, status, stored_error) = match res {
        Ok(v) => v,
        Err(e) => { cx.root_reset(mark); return Err(e); }
    };
    if status == StreamStatus::Closed {
        settle_reader_closed(cx, rid, Ok(JsValue::UNDEFINED))?;
    } else if status == StreamStatus::Errored {
        settle_reader_closed(cx, rid, Err(JsException::Thrown(stored_error)))?;
    }
    cx.root_reset(mark);
    Ok(reader)
}

pub(crate) fn settle_reader_closed(cx: &mut JsContext, rid: u64, outcome: JsResult<JsValue>) -> JsResult<()> {
    let cap = with_host(cx, |_, h| {
        let Some(r) = h.host_stream_readers.get_mut(&rid) else { return Ok(None) };
        if r.closed_settled { return Ok(None); }
        r.closed_settled = true;
        Ok(Some(r.closed_cap))
    })?;
    if let Some(cap) = cap {
        if outcome.is_err() {
            let then_fn = crate::js_host::own(cx.vm, cx.vm.realm.promise_proto, "then");
            if cx.vm.is_callable(then_fn) {
                let noop = cx.vm.new_native_fn("", 0, |_, _, _| Ok(JsValue::UNDEFINED), false);
                let _ = cx.call(then_fn, JsValue::from_obj(cap.promise()), &[JsValue::UNDEFINED, JsValue::from_obj(noop)]);
            }
        }
        cap.settle(cx, outcome)?;
    }
    Ok(())
}

fn reader_read(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let mark = cx.root_mark();
    cap.root(cx);
    let view_arg = arg(a, 0);
    let step = with_host(cx, |vm, h| {
        let rid = h.receiver_id(vm, t, HostClass::ReadableStreamReader)?;
        let (sid, byob) = {
            let r = &h.host_stream_readers[&rid];
            (r.stream_id, r.byob)
        };
        let Some(sid) = sid else {
            return Ok(Err(vm.type_error("Reader has released its lock")));
        };
        let s = h.host_streams.get_mut(&sid).unwrap();
        s.disturbed = true;
        if byob {
            let req = ByobRequest::new(vm, view_arg, cap)?;
            if s.status == StreamStatus::Errored { return Ok(Err(JsException::Thrown(s.stored_error))); }
            s.read_requests.push_back(ReadWaiter::Byob(req));
            return Ok(Ok((None, Some(sid))));
        }
        // Default reader
        if let Some((ref mut src, ref mut off)) = s.bytes_source {
            let chunk = src[*off..].to_vec();
            s.bytes_source = None;
            s.status = StreamStatus::Closed;
            s.close_requested = true;
            let u8arr = JsValue::from_obj(vm.new_uint8_array(chunk));
            return Ok(Ok((Some((read_result(vm, u8arr, false), Some(rid))), None)));
        }
        if let Some(chunk) = s.pop() {
            let close_now = s.close_requested && s.queue.is_empty();
            if close_now { s.status = StreamStatus::Closed; }
            return Ok(Ok((Some((read_result(vm, chunk, false), close_now.then_some(rid))), (!close_now).then_some(sid))));
        }
        match s.status {
            StreamStatus::Closed => Ok(Ok((Some((read_result(vm, JsValue::UNDEFINED, true), None)), None))),
            StreamStatus::Errored => Ok(Err(JsException::Thrown(s.stored_error))),
            StreamStatus::Readable => {
                s.read_requests.push_back(ReadWaiter::Default(cap));
                Ok(Ok((None, Some(sid))))
            }
        }
    });
    let out = match step {
        Ok(Ok((immediate, pull_sid))) => {
            if let Some((res_val, close_rid)) = immediate {
                cx.root(res_val);
                if let Some(crid) = close_rid { settle_reader_closed(cx, crid, Ok(JsValue::UNDEFINED))?; }
                if let Some(psid) = pull_sid { pull_if_needed(cx, psid)?; }
                cap.settle(cx, Ok(res_val))
            } else {
                if let Some(psid) = pull_sid { transform::drive_byob(cx, psid)?; pull_if_needed(cx, psid)?; }
                Ok(JsValue::from_obj(cap.promise()))
            }
        }
        Ok(Err(e)) => cap.settle(cx, Err(e)),
        Err(e) => cap.settle(cx, Err(e)),
    };
    cx.root_reset(mark);
    out
}

fn reader_release_lock(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (waiters, rid) = with_host(cx, |vm, h| {
        let rid = h.receiver_id(vm, t, HostClass::ReadableStreamReader)?;
        let Some(sid) = h.host_stream_readers.get_mut(&rid).and_then(|r| r.stream_id.take()) else {
            return Ok((Vec::new(), None));
        };
        let mut waiters = Vec::new();
        if let Some(s) = h.host_streams.get_mut(&sid) {
            s.reader_id = None; s.reader_obj = None;
            while let Some(w) = s.read_requests.pop_front() {
                match w { ReadWaiter::Default(c) | ReadWaiter::Byob(ByobRequest { cap: c, .. }) => waiters.push(c) }
            }
        }
        Ok((waiters, Some(rid)))
    })?;
    for w in waiters {
        let err = cx.vm.type_error("Reader lock released");
        w.settle(cx, Err(err))?;
    }
    if let Some(rid) = rid {
        let err = cx.vm.type_error("Reader lock released");
        settle_reader_closed(cx, rid, Err(err))?;
    }
    Ok(JsValue::UNDEFINED)
}

fn stream_cancel(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let reason = arg(a, 0);
    let sid = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, t, HostClass::ReadableStream)?;
        if h.host_streams[&sid].reader_id.is_some() {
            return Ok(Err(vm.type_error("Cannot cancel a locked stream")));
        }
        Ok(Ok(sid))
    })?;
    match sid {
        Ok(sid) => {
            let res = cancel_stream(cx, sid, reason);
            cap.settle(cx, res)
        }
        Err(e) => cap.settle(cx, Err(e)),
    }
}

fn reader_cancel(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let reason = arg(a, 0);
    let sid = with_host(cx, |vm, h| {
        let rid = h.receiver_id(vm, t, HostClass::ReadableStreamReader)?;
        Ok(h.host_stream_readers[&rid].stream_id)
    })?;
    match sid {
        Some(sid) => {
            let res = cancel_stream(cx, sid, reason);
            cap.settle(cx, res)
        }
        None => {
            let err = cx.vm.type_error("Reader has released its lock");
            cap.settle(cx, Err(err))
        }
    }
}

pub(crate) fn cancel_stream(cx: &mut JsContext, sid: u64, reason: JsValue) -> JsResult<JsValue> {
    let (cancel_fn, underlying, waiters, rid, already_err) = with_host(cx, |_, h| {
        let s = h.host_streams.get_mut(&sid).unwrap();
        s.disturbed = true;
        if s.status == StreamStatus::Closed {
            return Ok((None, JsValue::UNDEFINED, Vec::new(), None, None));
        }
        if s.status == StreamStatus::Errored {
            return Ok((None, JsValue::UNDEFINED, Vec::new(), None, Some(s.stored_error)));
        }
        s.status = StreamStatus::Closed;
        s.close_requested = true;
        s.queue.clear();
        s.bytes_source = None;
        let waiters: Vec<ReadWaiter> = s.read_requests.drain(..).collect();
        let rid = s.reader_id;
        let cancel_fn = s.cancel_fn.take();
        let underlying = s.underlying;
        Ok((cancel_fn, underlying, waiters, rid, None))
    })?;
    if let Some(e) = already_err { return Err(JsException::Thrown(e)); }
    for w in waiters {
        let done_val = read_result(cx.vm, JsValue::UNDEFINED, true);
        match w {
            ReadWaiter::Default(c) | ReadWaiter::Byob(ByobRequest { cap: c, .. }) => { c.settle(cx, Ok(done_val))?; }
        }
    }
    if let Some(rid) = rid { settle_reader_closed(cx, rid, Ok(JsValue::UNDEFINED))?; }
    transform::cancel_readable(cx, sid, underlying, reason)?;
    if let Some(cb) = cancel_fn {
        return cx.call(JsValue::from_obj(cb), underlying, &[reason]);
    }
    Ok(JsValue::UNDEFINED)
}

fn ctrl_enqueue(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let chunk = arg(a, 0);
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::ReadableStreamController))?;
    let chunk = with_host(cx, |vm, h| {
        let s = &h.host_streams[&sid];
        if s.close_requested || s.status != StreamStatus::Readable { return Err(vm.type_error("Stream cannot enqueue")); }
        if s.byte_stream { transform::transfer_chunk(vm, chunk) } else { Ok(chunk) }
    })?;
    enqueue_chunk(cx, sid, chunk)?;
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn enqueue_chunk(cx: &mut JsContext, sid: u64, chunk: JsValue) -> JsResult<()> {
    cx.root(chunk);
    let measure = with_host(cx, |_, h| {
        let s = &h.host_streams[&sid];
        Ok(s.read_requests.is_empty().then_some(s.strategy.size).flatten())
    })?;
    let size = transform::chunk_size(cx, measure, chunk)?;
    let waiter = with_host(cx, |vm, h| {
        let s = h.host_streams.get_mut(&sid).unwrap();
        if s.status != StreamStatus::Readable || s.close_requested {
            return Err(vm.type_error("Cannot enqueue into a closed or errored stream"));
        }
        if matches!(s.read_requests.front(), Some(ReadWaiter::Default(_))) {
            if let Some(ReadWaiter::Default(cap)) = s.read_requests.pop_front() { return Ok(Some(cap)); }
        }
        s.queue.push_back(chunk);
        s.strategy.push(size);
        Ok(None)
    })?;
    if let Some(cap) = waiter {
        let val = read_result(cx.vm, chunk, false);
        cap.settle(cx, Ok(val))?;
    }
    transform::drive_byob(cx, sid)?;
    crate::writable_stream_js::wake_pipe(cx, sid)?;
    drive_collector(cx, sid)
}

fn ctrl_close(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::ReadableStreamController))?;
    close_stream(cx, sid)?;
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn close_stream(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    let (waiters, rid) = with_host(cx, |vm, h| {
        let s = h.host_streams.get_mut(&sid).unwrap();
        if s.status != StreamStatus::Readable || s.close_requested {
            return Err(vm.type_error("Cannot close a closed or errored stream"));
        }
        s.close_requested = true;
        if s.queue.is_empty() && !matches!(s.read_requests.front(), Some(ReadWaiter::Byob(_))) {
            s.status = StreamStatus::Closed;
            let waiters: Vec<ReadWaiter> = s.read_requests.drain(..).collect();
            return Ok((waiters, s.reader_id));
        }
        Ok((Vec::new(), None))
    })?;
    for w in waiters {
        let val = read_result(cx.vm, JsValue::UNDEFINED, true);
        match w { ReadWaiter::Default(c) | ReadWaiter::Byob(ByobRequest { cap: c, .. }) => { c.settle(cx, Ok(val))?; } }
    }
    if let Some(rid) = rid { settle_reader_closed(cx, rid, Ok(JsValue::UNDEFINED))?; }
    transform::drive_byob(cx, sid)?;
    crate::writable_stream_js::wake_pipe(cx, sid)?;
    drive_collector(cx, sid)
}

fn ctrl_error(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::ReadableStreamController))?;
    error_stream(cx, sid, arg(a, 0))?;
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn error_stream(cx: &mut JsContext, sid: u64, err: JsValue) -> JsResult<()> {
    let (waiters, rid, collector) = with_host(cx, |_, h| {
        let Some(s) = h.host_streams.get_mut(&sid) else { return Ok((Vec::new(), None, None)) };
        if s.status != StreamStatus::Readable { return Ok((Vec::new(), None, None)); }
        s.status = StreamStatus::Errored;
        s.stored_error = err;
        s.queue.clear();
        s.bytes_source = None;
        let waiters: Vec<ReadWaiter> = s.read_requests.drain(..).collect();
        let col = s.collector.take();
        Ok((waiters, s.reader_id, col))
    })?;
    for w in waiters {
        match w { ReadWaiter::Default(c) | ReadWaiter::Byob(ByobRequest { cap: c, .. }) => { c.settle(cx, Err(JsException::Thrown(err)))?; } }
    }
    if let Some(rid) = rid { settle_reader_closed(cx, rid, Err(JsException::Thrown(err)))?; }
    if let Some(col) = collector { col.cap.settle(cx, Err(JsException::Thrown(err)))?; }
    crate::writable_stream_js::wake_pipe(cx, sid)
}

pub(crate) fn pull_if_needed(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    transform::notify_demand(cx, sid)?;
    let job = with_host(cx, |_, h| {
        let Some(s) = h.host_streams.get_mut(&sid) else { return Ok(None) };
        if s.status != StreamStatus::Readable || s.close_requested || !s.started { return Ok(None); }
        let want = s.has_demand();
        if !want { return Ok(None); }
        let Some(pull_fn) = s.pull_fn else { return Ok(None); };
        if s.pulling { s.pull_again = true; return Ok(None); }
        s.pulling = true;
        Ok(Some((pull_fn, s.underlying, JsValue::from_obj(s.controller_obj))))
    })?;
    let Some((pull_fn, underlying, ctrl)) = job else { return Ok(()) };
    let res = cx.call(JsValue::from_obj(pull_fn), underlying, &[ctrl]);
    let p = transform::promise(cx, res)?;
    let on_ok = bound_stream_cb(cx.vm, sid, 3);
    let on_err = bound_stream_cb(cx.vm, sid, 2);
    transform::then(cx, p, on_ok, on_err)?;
    Ok(())
}

fn stream_tee(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, t, HostClass::ReadableStream)?;
        let s = h.host_streams.get_mut(&sid).unwrap();
        if s.reader_id.is_some() { return Err(vm.type_error("Cannot tee a locked stream")); }
        let bytes = if let Some((src, off)) = s.bytes_source.take() {
            s.status = StreamStatus::Closed;
            s.close_requested = true;
            s.disturbed = true;
            src[off..].to_vec()
        } else {
            s.disturbed = true;
            Vec::new()
        };
        let b1 = stream_from_bytes(vm, h, bytes.clone());
        let b2 = stream_from_bytes(vm, h, bytes);
        Ok(JsValue::from_obj(vm.new_array(vec![JsValue::from_obj(b1), JsValue::from_obj(b2)])))
    })
}

/// Consumes a `ReadableStream` for Fetch `Body` methods (`text`, `json`, `arrayBuffer`,
/// `bytes`, `blob`, `formData`) without ever going through `Object.prototype.then`.
pub(crate) fn consume_stream(
    cx: &mut JsContext,
    stream: ObjId,
    kind: &'static str,
    mime: String,
    realm_doc: Option<makepad_web_dom::NodeId>,
    cap: Capability,
) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, JsValue::from_obj(stream), HostClass::ReadableStream)?;
        if {
            let s = &h.host_streams[&sid];
            s.reader_id.is_some() || s.disturbed
        } {
            return Err(vm.type_error("Body is unusable"));
        }
        // Lock the stream while consuming so no external getReader() can race it.
        let lock_id = h.fresh_id();
        let s = h.host_streams.get_mut(&sid).unwrap();
        s.disturbed = true;
        s.reader_id = Some(lock_id);
        let initial = s.bytes_source.take().map(|(b, o)| b[o..].to_vec());
        if let Some(bytes) = initial {
            s.status = StreamStatus::Closed;
            s.close_requested = true;
            s.collector = Some(ByteCollector { cap, chunks: bytes, kind, mime, realm_doc });
        } else {
            s.collector = Some(ByteCollector { cap, chunks: Vec::new(), kind, mime, realm_doc });
        }
        Ok(sid)
    })?;
    transform::notify_demand(cx, sid)?;
    drive_collector(cx, sid)?;
    Ok(JsValue::from_obj(cap.promise()))
}

fn extract_uint8_chunk(vm: &Vm, chunk: JsValue) -> Option<Vec<u8>> {
    let obj = chunk.as_obj()?;
    match &vm.heap.obj(obj).kind {
        ObjectKind::TypedArray { buffer, byte_offset, len, kind: TypedArrayKind::Uint8 } => {
            match &vm.heap.obj(*buffer).kind {
                ObjectKind::ArrayBuffer { data, detached } if !*detached => {
                    let end = byte_offset.checked_add(*len)?;
                    data.get(*byte_offset..end).map(|s| s.to_vec())
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn drive_collector(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    enum Action { Done(ByteCollector), Err(ByteCollector, JsException), Pull, Wait }
    let action = with_host(cx, |vm, h| {
        let Some(s) = h.host_streams.get_mut(&sid) else { return Ok(Action::Wait) };
        if s.collector.is_none() { return Ok(Action::Wait); }
        while let Some(chunk) = s.pop() {
            match extract_uint8_chunk(vm, chunk) {
                Some(bytes) => {
                    let col = s.collector.as_mut().unwrap();
                    col.chunks.extend_from_slice(&bytes);
                }
                None => {
                    let col = s.collector.take().unwrap();
                    s.status = StreamStatus::Errored;
                    let err = vm.type_error("Stream chunk must be a Uint8Array");
                    return Ok(Action::Err(col, err));
                }
            }
        }
        if s.status == StreamStatus::Readable && s.close_requested && s.queue.is_empty() { s.status = StreamStatus::Closed; }
        match s.status {
            StreamStatus::Closed => Ok(Action::Done(s.collector.take().unwrap())),
            StreamStatus::Errored => {
                let e = s.stored_error;
                Ok(Action::Err(s.collector.take().unwrap(), JsException::Thrown(e)))
            }
            StreamStatus::Readable => Ok(if s.pull_fn.is_some() && s.started { Action::Pull } else { Action::Wait }),
        }
    })?;
    match action {
        Action::Done(col) => {
            let res = finish_body(cx, col.chunks, col.kind, &col.mime, col.realm_doc);
            col.cap.settle(cx, res)?;
        }
        Action::Err(col, e) => {
            col.cap.settle(cx, Err(e))?;
        }
        Action::Pull => {
            pull_if_needed(cx, sid)?;
        }
        Action::Wait => {}
    }
    Ok(())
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
    let parse = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().json_parse))?;
    cx.call(JsValue::from_obj(parse), JsValue::UNDEFINED, &[text])
}
