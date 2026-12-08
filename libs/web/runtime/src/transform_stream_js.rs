//! TransformStream and the Encoding Standard's streaming codecs.
#![forbid(unsafe_code)]
use crate::charset::{self, Charset};
use crate::compression_stream_js::Codec;
use crate::fetch_js::{option, Capability};
use crate::js_host::{accessor, arg, internal, method, with_host, HostClass, WebHost};
use crate::streams_js::{self as readable, ReadWaiter, StreamStatus};
use crate::writable_stream_js as writable;
use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectKind};
use std::collections::VecDeque;

pub(crate) struct QueueStrategy {
    pub(crate) hwm: f64,
    pub(crate) size: Option<ObjId>,
    sizes: VecDeque<f64>,
    total: f64,
}

impl Default for QueueStrategy {
    fn default() -> Self { Self::count(1.) }
}

impl QueueStrategy {
    pub(crate) fn count(hwm: f64) -> Self {
        Self { hwm, size: None, sizes: VecDeque::new(), total: 0. }
    }

    pub(crate) fn new(cx: &mut JsContext, strategy: JsValue, default: f64) -> JsResult<Self> {
        let size = callback(cx, strategy, "size")?.as_obj();
        let value = option(cx, strategy, "highWaterMark")?;
        let hwm = if value.is_undefined() { default } else { cx.to_number(value)? };
        if hwm.is_nan() || hwm < 0. { return Err(cx.vm.range_error("Invalid highWaterMark")); }
        Ok(Self { size, ..Self::count(hwm) })
    }

    pub(crate) fn desired(&self, len: usize) -> f64 {
        self.hwm - if self.size.is_some() { self.total } else { len as f64 }
    }
    pub(crate) fn push(&mut self, n: f64) {
        if self.size.is_some() { self.sizes.push_back(n); self.total += n; }
    }
    pub(crate) fn pop(&mut self) {
        if let Some(n) = self.sizes.pop_front() {
            self.total = if self.sizes.is_empty() { 0. } else { (self.total - n).max(0.) };
        }
    }
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(f) = self.size { tr.mark_obj(f); }
    }
}

pub(crate) fn chunk_size(cx: &mut JsContext, f: Option<ObjId>, chunk: JsValue) -> JsResult<f64> {
    let Some(f) = f else { return Ok(1.); };
    let v = cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[chunk])?;
    let n = cx.to_number(v)?;
    if !n.is_finite() || n < 0. { return Err(cx.vm.range_error("Invalid stream chunk size")); }
    Ok(n)
}

pub(crate) fn bound(cx: &mut JsContext, cb: NativeCallback, args: &[JsValue]) -> JsValue {
    let target = cx.vm.new_native_fn("", 1, cb, false);
    let obj = cx.vm.alloc_object(Some(cx.vm.realm.function_proto), ObjectKind::BoundFn {
        target, bound_this: JsValue::UNDEFINED, bound_args: args.to_vec(),
    });
    cx.root(JsValue::from_obj(obj))
}

pub(crate) fn promise(cx: &mut JsContext, result: JsResult<JsValue>) -> JsResult<JsValue> {
    if let Ok(v) = &result { cx.root(*v); }
    if let Err(JsException::Thrown(e)) = &result { cx.root(*e); }
    Capability::new(cx)?.settle(cx, result)
}

pub(crate) fn then(cx: &mut JsContext, p: JsValue, ok: JsValue, err: JsValue) -> JsResult<JsValue> {
    let f = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().promise_then))?;
    let next = cx.call(JsValue::from_obj(f), p, &[ok, err])?;
    Ok(cx.root(next))
}

fn callback(cx: &mut JsContext, obj: JsValue, key: &str) -> JsResult<JsValue> {
    let f = option(cx, obj, key)?;
    if !f.is_undefined() && !cx.vm.is_callable(f) { return Err(cx.vm.type_error(&format!("{key} must be callable"))); }
    Ok(f)
}

pub(crate) enum Algorithm {
    Script { transformer: JsValue, start: JsValue, transform: JsValue, flush: JsValue },
    Encode { high: Option<u16> },
    Decode(TextDecoder),
    Codec(Codec),
    Finished,
}

pub(crate) struct TransformState {
    readable: JsValue,
    writable: JsValue,
    rs: u64,
    ws: u64,
    demand: Option<Capability>,
    failure: Option<JsValue>,
    algorithm: Algorithm,
}

impl TransformState {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_value(self.readable);
        tr.mark_value(self.writable);
        if let Some(cap) = self.demand { cap.trace(tr); }
        if let Some(e) = self.failure { tr.mark_value(e); }
        if let Algorithm::Script { transformer, start, transform, flush } = self.algorithm {
            for v in [transformer, start, transform, flush] { tr.mark_value(v); }
        }
    }
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "TransformStream" => Some(new_transform),
        "TextEncoderStream" => Some(|cx, _, _| create(cx, HostClass::TextEncoderStream,
            Algorithm::Encode { high: None }, QueueStrategy::default(), QueueStrategy::count(0.))),
        "TextDecoderStream" => Some(new_decoder),
        _ => None,
    }
}

fn new_transform(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let obj = arg(a, 0);
    if !obj.is_nullish() && !obj.is_object() { return Err(cx.vm.type_error("Expected a transformer object")); }
    for k in ["readableType", "writableType"] {
        if !option(cx, obj, k)?.is_undefined() { return Err(cx.vm.range_error("Unsupported transform stream type")); }
    }
    let write = QueueStrategy::new(cx, arg(a, 1), 1.)?;
    let read = QueueStrategy::new(cx, arg(a, 2), 0.)?;
    let algorithm = Algorithm::Script { transformer: obj, start: callback(cx, obj, "start")?,
        transform: callback(cx, obj, "transform")?, flush: callback(cx, obj, "flush")? };
    create(cx, HostClass::TransformStream, algorithm, write, read)
}

pub(crate) fn create(cx: &mut JsContext, class: HostClass, algorithm: Algorithm,
    write: QueueStrategy, read: QueueStrategy) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Stream constructor requires new")); }
    let (obj, ctrl, stream, ws, start_call) = with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let ctrl = h.alloc(vm, HostClass::TransformStreamDefaultController, id, vec![]);
        let rs_obj = readable::transform_readable(vm, h, ctrl, read);
        let rs_val = JsValue::from_obj(rs_obj);
        let rs = h.receiver_id(vm, rs_val, HostClass::ReadableStream)?;
        let write_fn = vm.new_native_fn("write", 1, sink_write, false);
        let close_fn = vm.new_native_fn("close", 0, sink_close, false);
        let abort_fn = vm.new_native_fn("abort", 1, sink_abort, false);
        let (w, _, ws) = writable::alloc_writable(vm, h, ctrl, write, Some(write_fn), Some(close_fn), Some(abort_fn));
        let obj = h.alloc(vm, class, id, vec![rs_val, w, ctrl]);
        let start = match &algorithm {
            Algorithm::Script { start, transformer, .. } if !start.is_undefined() => Some((*start, *transformer)),
            _ => None,
        };
        h.transforms.insert(id, TransformState { readable: rs_val, writable: w, rs, ws, demand: None, failure: None, algorithm });
        Ok((obj, ctrl, w, ws, start))
    })?;
    cx.root(obj);
    let proto = cx.vm.object_proto(obj.as_obj().unwrap()).unwrap();
    let proto = cx.prototype_for_new(cx.vm.native_new_target, proto)?;
    cx.vm.set_object_proto(obj.as_obj().unwrap(), Some(proto));
    if let Some((start, transformer)) = start_call {
        let value = cx.call(start, transformer, &[ctrl])?;
        let p = promise(cx, Ok(value))?;
        let fail = bound(cx, fail_callback, &[ctrl]);
        let result = then(cx, p, JsValue::UNDEFINED, fail)?;
        writable::start_writable(cx, ws, stream, result)?;
    }
    Ok(obj)
}

fn side(cx: &mut JsContext, t: JsValue, class: HostClass, index: usize) -> JsResult<JsValue> {
    with_host(cx, |vm, h| { h.receiver_id(vm, t, class)?; Ok(internal(vm, t, index)) })
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    macro_rules! sides { ($name:ident) => {{
        let proto = h.protos[stringify!($name)];
        accessor(vm, proto, "readable", Some(|cx,t,_| side(cx,t,HostClass::$name,0)), None);
        accessor(vm, proto, "writable", Some(|cx,t,_| side(cx,t,HostClass::$name,1)), None);
    }} }
    sides!(TransformStream);
    sides!(TextEncoderStream);
    sides!(TextDecoderStream);
    sides!(CompressionStream);
    sides!(DecompressionStream);
    install_byob(vm, h);
    let encoder = h.protos["TextEncoderStream"];
    accessor(vm, encoder, "encoding", Some(|cx,t,_| {
        side(cx, t, HostClass::TextEncoderStream, 0)?; Ok(cx.vm.new_string("utf-8"))
    }), None);
    let decoder = h.protos["TextDecoderStream"];
    accessor(vm, decoder, "encoding", Some(|cx,t,_| decoder_property(cx,t,"encoding")), None);
    accessor(vm, decoder, "fatal", Some(|cx,t,_| decoder_property(cx,t,"fatal")), None);
    accessor(vm, decoder, "ignoreBOM", Some(|cx,t,_| decoder_property(cx,t,"ignoreBOM")), None);
    let p = h.protos["TransformStreamDefaultController"];
    accessor(vm, p, "desiredSize", Some(|cx,t,_| with_host(cx, |vm,h| {
        let id = h.receiver_id(vm,t,HostClass::TransformStreamDefaultController)?;
        let s = &h.host_streams[&h.transforms[&id].rs];
        Ok(match s.status {
            StreamStatus::Readable => JsValue::number(s.strategy.desired(s.queue.len())),
            StreamStatus::Closed => JsValue::number(0.),
            StreamStatus::Errored => JsValue::NULL,
        })
    })), None);
    method(vm, p, "enqueue", 0, |cx,t,a| enqueue(cx, t, arg(a, 0)));
    method(vm, p, "error", 0, |cx,t,a| fail(cx, t, arg(a, 0)));
    method(vm, p, "terminate", 0, |cx,t,_| {
        close_readable(cx, t)?;
        let JsException::Thrown(e) = cx.vm.type_error("TransformStream terminated") else { unreachable!() };
        fail_sides(cx, t, e, false)
    });
}

fn controller_id(cx: &mut JsContext, ctrl: JsValue) -> JsResult<u64> {
    with_host(cx, |vm,h| h.receiver_id(vm, ctrl, HostClass::TransformStreamDefaultController))
}

fn enqueue(cx: &mut JsContext, ctrl: JsValue, chunk: JsValue) -> JsResult<JsValue> {
    let id = controller_id(cx, ctrl)?;
    let rs = with_host(cx, |_,h| Ok(h.transforms[&id].rs))?;
    if let Err(e) = readable::enqueue_chunk(cx, rs, chunk) {
        if let JsException::Thrown(v) = e { fail(cx, ctrl, v)?; }
        return Err(e);
    }
    Ok(JsValue::UNDEFINED)
}

fn close_readable(cx: &mut JsContext, ctrl: JsValue) -> JsResult<()> {
    let id = controller_id(cx, ctrl)?;
    let rs = with_host(cx, |_,h| {
        let rs = h.transforms[&id].rs;
        let s = &h.host_streams[&rs];
        Ok((s.status == StreamStatus::Readable && !s.close_requested).then_some(rs))
    })?;
    if let Some(rs) = rs { readable::close_stream(cx, rs)?; }
    Ok(())
}

pub(crate) fn notify_demand(cx: &mut JsContext, rs: u64) -> JsResult<()> {
    let cap = with_host(cx, |vm,h| {
        let Some(s) = h.host_streams.get(&rs) else { return Ok(None); };
        if !s.has_demand() { return Ok(None); }
        let id = h.try_id(vm, s.underlying, HostClass::TransformStreamDefaultController);
        Ok(id.and_then(|id| h.transforms.get_mut(&id)).filter(|t| t.rs == rs).and_then(|t| t.demand.take()))
    })?;
    if let Some(cap) = cap { cap.settle(cx, Ok(JsValue::UNDEFINED))?; }
    Ok(())
}

fn fail(cx: &mut JsContext, ctrl: JsValue, reason: JsValue) -> JsResult<JsValue> {
    fail_sides(cx, ctrl, reason, true)
}

fn fail_sides(cx: &mut JsContext, ctrl: JsValue, reason: JsValue, error_readable: bool) -> JsResult<JsValue> {
    cx.root(reason);
    let id = controller_id(cx, ctrl)?;
    let change = with_host(cx, |_, h| {
        let s = h.transforms.get_mut(&id).unwrap();
        if s.failure.is_some() { return Ok(None); }
        s.failure = Some(reason);
        if !matches!(s.algorithm, Algorithm::Decode(_)) { s.algorithm = Algorithm::Finished; }
        Ok(Some((s.rs, s.ws, s.demand.take())))
    })?;
    let Some((rs, ws, demand)) = change else { return Ok(JsValue::UNDEFINED); };
    if error_readable { readable::error_stream(cx, rs, reason)?; }
    writable::error_writable(cx, ws, reason)?;
    if let Some(cap) = demand { cap.settle(cx, Ok(JsValue::UNDEFINED))?; }
    Ok(JsValue::UNDEFINED)
}

fn fail_callback(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let reason = arg(a, 1);
    fail(cx, arg(a, 0), reason)?;
    Err(JsException::Thrown(reason))
}

pub(crate) fn cancel_readable(cx: &mut JsContext, sid: u64, owner: JsValue, reason: JsValue) -> JsResult<()> {
    if with_host(cx, |vm,h| Ok(h.try_id(vm, owner, HostClass::TransformStreamDefaultController).is_some_and(|id| h.transforms[&id].rs == sid)))? {
        fail(cx, owner, reason)?;
    }
    Ok(())
}

fn sink_abort(cx: &mut JsContext, ctrl: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    fail(cx, ctrl, arg(a, 0))
}

fn sink_write(cx: &mut JsContext, ctrl: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = controller_id(cx, ctrl)?;
    let ready = with_host(cx, |_,h| Ok(h.host_streams[&h.transforms[&id].rs].has_demand()))?;
    let chunk = arg(a, 0);
    if ready { return process(cx, ctrl, Some(chunk)); }
    let cap = Capability::new(cx)?;
    with_host(cx, |_,h| { h.transforms.get_mut(&id).unwrap().demand = Some(cap); Ok(()) })?;
    let run = bound(cx, |cx,_,a| process(cx, arg(a,0), Some(arg(a,1))), &[ctrl, chunk]);
    then(cx, JsValue::from_obj(cap.promise()), run, JsValue::UNDEFINED)
}

fn sink_close(cx: &mut JsContext, ctrl: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    process(cx, ctrl, None)
}

fn process(cx: &mut JsContext, ctrl: JsValue, chunk: Option<JsValue>) -> JsResult<JsValue> {
    let id = controller_id(cx, ctrl)?;
    let result = (|| {
        enum Action { Script(JsValue, JsValue), Encode, Output(Option<JsValue>) }
        let action = with_host(cx, |vm,h| {
            let s = h.transforms.get_mut(&id).unwrap();
            if let Some(e) = s.failure { return Err(JsException::Thrown(e)); }
            Ok(match &mut s.algorithm {
                Algorithm::Script { transformer, transform, flush, .. } => {
                    let f = if chunk.is_some() { *transform } else { *flush };
                    if f.is_undefined() { Action::Output(chunk) } else { Action::Script(f, *transformer) }
                }
                Algorithm::Encode { .. } => Action::Encode,
                Algorithm::Decode(d) => Action::Output(d.process(vm, chunk)?),
                Algorithm::Codec(c) => Action::Output(c.process(vm, chunk)?),
                Algorithm::Finished => Action::Output(None),
            })
        })?;
        let output = match action {
            Action::Script(f, this) => return match chunk {
                Some(v) => cx.call(f, this, &[v, ctrl]),
                None => cx.call(f, this, &[ctrl]),
            },
            Action::Encode => encode(cx, id, chunk)?,
            Action::Output(v) => v,
        };
        if let Some(v) = output { enqueue(cx, ctrl, v)?; }
        Ok(JsValue::UNDEFINED)
    })();
    let p = promise(cx, result)?;
    let done = if chunk.is_some() { JsValue::UNDEFINED } else {
        bound(cx, |cx,_,a| {
            let ctrl = arg(a,0);
            let id = controller_id(cx, ctrl)?;
            with_host(cx, |_,h| {
                let s = h.transforms.get_mut(&id).unwrap();
                if let Some(e) = s.failure { return Err(JsException::Thrown(e)); }
                if !matches!(s.algorithm, Algorithm::Decode(_)) { s.algorithm = Algorithm::Finished; }
                Ok(())
            })?;
            close_readable(cx, ctrl)?;
            Ok(JsValue::UNDEFINED)
        }, &[ctrl])
    };
    let err = bound(cx, fail_callback, &[ctrl]);
    then(cx, p, done, err)
}

fn encode(cx: &mut JsContext, id: u64, chunk: Option<JsValue>) -> JsResult<Option<JsValue>> {
    // The VM's Rust string projection replaces lone surrogates. Only the two
    // chunk boundaries can pair across writes, so inspect their original JS
    // code units before using the UTF-8 projection for the interior.
    let mut first_low = None;
    let mut last_high = None;
    let text = if let Some(chunk) = chunk {
        let v = cx.to_string_value(chunk)?;
        cx.root(v);
        let text = cx.to_string(v)?;
        let char_code = with_host(cx, |_,h| Ok(h.intrinsics.unwrap().char_code_at))?;
        let mut unit = |index| cx.call(JsValue::from_obj(char_code), v, &[JsValue::number(index)])
            .map(|n| n.as_number().unwrap() as u16);
        if text.starts_with(char::REPLACEMENT_CHARACTER) {
            let code = unit(0.)?;
            first_low = (0xdc00..=0xdfff).contains(&code).then_some(code);
        }
        if text.ends_with(char::REPLACEMENT_CHARACTER) {
            let code = unit((text.encode_utf16().count() - 1) as f64)?;
            last_high = (0xd800..=0xdbff).contains(&code).then_some(code);
        }
        if text.is_empty() { return Ok(None); }
        Some(text)
    } else { None };
    let previous = with_host(cx, |_,h| {
        let s = h.transforms.get_mut(&id).unwrap();
        if let Some(e) = s.failure { return Err(JsException::Thrown(e)); }
        let Algorithm::Encode { high } = &mut s.algorithm else { unreachable!() };
        Ok(std::mem::replace(high, last_high))
    })?;
    let text = text.as_deref().unwrap_or("");
    let mut from = 0;
    let mut bytes = Vec::with_capacity(text.len() + 4);
    if let Some(high) = previous {
        let ch = if let Some(low) = first_low {
            from = char::REPLACEMENT_CHARACTER.len_utf8();
            char::decode_utf16([high, low]).next().unwrap().unwrap()
        } else { char::REPLACEMENT_CHARACTER };
        bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
    }
    let end = text.len() - if last_high.is_some() { char::REPLACEMENT_CHARACTER.len_utf8() } else { 0 };
    bytes.extend_from_slice(&text.as_bytes()[from..end]);
    if bytes.is_empty() { return Ok(None); }
    cx.vm.check_alloc(bytes.len())?;
    Ok(Some(JsValue::from_obj(cx.vm.new_uint8_array(bytes))))
}

pub(crate) struct TextDecoder {
    charset: Charset,
    fatal: bool,
    ignore_bom: bool,
    first: bool,
    pending: Vec<u8>,
}

fn new_decoder(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let label = arg(a, 0);
    let charset = if label.is_undefined() { Charset::Utf8 } else {
        charset::from_label(&cx.to_string(label)?).ok_or_else(|| cx.vm.range_error("Unsupported encoding"))?
    };
    let opts = arg(a, 1);
    let mut flag = |k| option(cx, opts, k).map(|v| cx.vm.truthy(v));
    let decoder = TextDecoder { charset, fatal: flag("fatal")?, ignore_bom: flag("ignoreBOM")?, first: true, pending: vec![] };
    create(cx, HostClass::TextDecoderStream, Algorithm::Decode(decoder), QueueStrategy::default(), QueueStrategy::count(0.))
}

fn decoder_property(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm,h| {
        let id = h.receiver_id(vm,t,HostClass::TextDecoderStream)?;
        let Algorithm::Decode(d) = &h.transforms[&id].algorithm else { unreachable!() };
        Ok(match key {
            "fatal" => JsValue::from_bool(d.fatal), "ignoreBOM" => JsValue::from_bool(d.ignore_bom),
            _ => vm.new_string(d.charset.encoding_name()),
        })
    })
}

impl TextDecoder {
    fn process(&mut self, vm: &mut Vm, chunk: Option<JsValue>) -> JsResult<Option<JsValue>> {
        let mut bytes = std::mem::take(&mut self.pending);
        if let Some(v) = chunk {
            let Some(input) = vm.as_bytes_view(v) else { return Err(vm.type_error("Expected a BufferSource")); };
            bytes.extend_from_slice(input);
            self.pending = bytes.split_off(self.complete_prefix(&bytes));
        }
        if bytes.is_empty() { return Ok(None); }
        let skip = if self.first && !self.ignore_bom && bytes.starts_with(self.charset.bom()) { self.charset.bom().len() } else { 0 };
        self.first = false;
        let s = charset::decode_with_fatal(&bytes[skip..], self.charset, self.fatal)
            .map_err(|_| vm.type_error("Invalid encoded data"))?;
        if s.is_empty() { return Ok(None); }
        vm.check_string_len(s.len())?;
        Ok(Some(vm.new_string(&s)))
    }

    fn complete_prefix(&self, bytes: &[u8]) -> usize {
        match self.charset {
            Charset::Utf8 => {
                // A possible incomplete code point starts in the last three bytes.
                let start = bytes.len().saturating_sub(3);
                for i in start..bytes.len() {
                    if bytes[i] >= 0xc2 && std::str::from_utf8(&bytes[i..])
                        .is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none()) { return i; }
                }
                bytes.len()
            }
            Charset::Utf16Le | Charset::Utf16Be => {
                let n = bytes.len() & !1;
                if n < 2 { return n; }
                let pair = [bytes[n-2], bytes[n-1]];
                let unit = if self.charset == Charset::Utf16Le { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) };
                if (0xd800..=0xdbff).contains(&unit) { n-2 } else { n }
            }
            Charset::ShiftJis => {
                let mut i = 0;
                while i < bytes.len() {
                    if matches!(bytes[i], 0x81..=0x9f | 0xe0..=0xfc) {
                        if i + 1 == bytes.len() { return i; }
                        if bytes[i+1] >= 0x80 || matches!(bytes[i+1], 0x40..=0x7e) { i += 1; }
                    }
                    i += 1;
                }
                i
            }
            _ => bytes.len(),
        }
    }
}

// A BYOB request owns the transferred view from read() until settlement.
// Incomplete elements stay in that view across enqueues. A surplus is kept
// as a subview of the queued buffer without repeatedly copying its tail.
pub(crate) struct ByobRequest {
    pub(crate) cap: Capability,
    pub(crate) view: ObjId,
    buffer: ObjId,
    buffer_len: usize,
    exposed: Option<ObjId>,
    offset: usize,
    capacity: usize,
    filled: usize,
    element: usize,
}

fn view_parts(vm: &Vm, v: JsValue) -> Option<(ObjId, usize, usize, Option<TypedArrayKind>)> {
    match &vm.heap.obj(v.as_obj()?).kind {
        ObjectKind::TypedArray { buffer, byte_offset, len, kind } => Some((*buffer, *byte_offset, len.checked_mul(kind.elem_size())?, Some(*kind))),
        ObjectKind::DataView { buffer, byte_offset, byte_len } => Some((*buffer, *byte_offset, *byte_len, None)),
        _ => None,
    }
}

fn view(vm: &mut Vm, buffer: ObjId, offset: usize, bytes: usize, kind: Option<TypedArrayKind>) -> ObjId {
    match kind {
        Some(kind) => vm.alloc_object(Some(vm.realm.typed_protos[kind as usize]), ObjectKind::TypedArray {
            buffer, byte_offset: offset, len: bytes / kind.elem_size(), kind,
        }),
        None => vm.alloc_object(Some(vm.realm.data_view_proto), ObjectKind::DataView { buffer, byte_offset: offset, byte_len: bytes }),
    }
}

pub(crate) fn transfer_chunk(vm: &mut Vm, chunk: JsValue) -> JsResult<JsValue> {
    let Some((buf, offset, length, _)) = view_parts(vm, chunk) else { return Err(vm.type_error("Byte stream requires an ArrayBufferView")); };
    if length == 0 || vm.as_bytes_view(chunk).is_none() { return Err(vm.type_error("Byte stream requires a nonempty attached view")); }
    let bytes = vm.take_transferable_array_buffer(buf).ok_or_else(|| vm.type_error("Cannot transfer byte stream chunk"))?;
    let buffer = vm.new_array_buffer(bytes);
    Ok(JsValue::from_obj(view(vm, buffer, offset, length, Some(TypedArrayKind::Uint8))))
}

impl ByobRequest {
    pub(crate) fn new(vm: &mut Vm, v: JsValue, cap: Capability) -> JsResult<Self> {
        let Some((buf, offset, capacity, kind)) = view_parts(vm, v) else { return Err(vm.type_error("BYOB read requires an ArrayBufferView")); };
        if capacity == 0 || vm.as_bytes_view(v).is_none() { return Err(vm.type_error("Invalid BYOB view")); }
        let bytes = vm.take_transferable_array_buffer(buf).ok_or_else(|| vm.type_error("Cannot transfer BYOB buffer"))?;
        let buffer_len = bytes.len();
        let buffer = vm.new_array_buffer(bytes);
        Ok(Self { cap, view: view(vm, buffer, offset, capacity, kind), buffer, offset, capacity, filled: 0, buffer_len, exposed: None,
            element: kind.map_or(1, |k| k.elem_size()) })
    }

    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        self.cap.trace(tr);
        tr.mark_obj(self.view);
        if let Some(obj) = self.exposed { tr.mark_obj(obj); }
    }

    fn transfer(&mut self, vm: &mut Vm, from: ObjId) -> JsResult<()> {
        let kind = view_parts(vm, JsValue::from_obj(self.view)).unwrap().3;
        let bytes = vm.take_transferable_array_buffer(from).ok_or_else(|| vm.type_error("Detached BYOB buffer"))?;
        self.buffer = vm.new_array_buffer(bytes);
        self.view = view(vm, self.buffer, self.offset, self.capacity, kind);
        if let Some(obj) = self.exposed.take() {
            if let ObjectKind::Host { internal, .. } = &mut vm.heap.obj_mut(obj).kind { internal.clear(); }
        }
        Ok(())
    }

    fn take(&self, available: usize) -> usize {
        let total = self.capacity.min(self.filled + available);
        let aligned = total - total % self.element;
        if aligned >= self.element { aligned - self.filled } else { total - self.filled }
    }

    fn write(&mut self, vm: &mut Vm, bytes: &[u8]) {
        let ObjectKind::ArrayBuffer { data, .. } = &mut vm.heap.obj_mut(self.buffer).kind else { unreachable!() };
        let start = self.offset + self.filled;
        data[start..start + bytes.len()].copy_from_slice(bytes);
        self.filled += bytes.len();
    }

    fn finish(&self, vm: &mut Vm) -> JsValue {
        match &mut vm.heap.obj_mut(self.view).kind {
            ObjectKind::TypedArray { len, .. } => *len = self.filled / self.element,
            ObjectKind::DataView { byte_len, .. } => *byte_len = self.filled,
            _ => unreachable!(),
        }
        readable::read_result(vm, JsValue::from_obj(self.view), self.filled == 0)
    }
}

pub(crate) fn drive_byob(cx: &mut JsContext, sid: u64) -> JsResult<()> {
    enum Step { Read(Capability, JsValue, Option<u64>), Error(JsValue), Wait }
    loop {
        let step = with_host(cx, |vm,h| {
            let s = h.host_streams.get_mut(&sid).unwrap();
            if !matches!(s.read_requests.front(), Some(ReadWaiter::Byob(_))) { return Ok(Step::Wait); }
            let Some(ReadWaiter::Byob(mut r)) = s.read_requests.pop_front() else { unreachable!() };
            if r.exposed.is_some() {
                if s.queue.is_empty() {
                    if s.close_requested && r.filled == 0 { s.status = StreamStatus::Closed; }
                    if !s.close_requested || r.filled == 0 {
                        s.read_requests.push_front(ReadWaiter::Byob(r));
                        return Ok(Step::Wait);
                    }
                }
                if let Err(JsException::Thrown(e)) = r.transfer(vm, r.buffer) {
                    s.read_requests.push_front(ReadWaiter::Byob(r));
                    return Ok(Step::Error(e));
                }
            }
            if let Some((bytes, offset)) = &mut s.bytes_source {
                let n = r.take(bytes.len() - *offset);
                r.write(vm, &bytes[*offset..*offset+n]);
                *offset += n;
                if *offset == bytes.len() { s.bytes_source = None; s.close_requested = true; }
            }
            // Sum only the prefix that can fit. A large queue is visited once
            // as it drains, and an aligned read never consumes a partial element.
            let mut available = 0;
            for &chunk in &s.queue {
                available += vm.as_bytes_view(chunk).unwrap().len();
                if available >= r.capacity - r.filled { break; }
            }
            let mut remaining = r.take(available);
            while remaining != 0 {
                let chunk = s.queue.pop_front().unwrap();
                let (buffer, offset, len, _) = view_parts(vm, chunk).expect("transferred byte stream chunk");
                let n = remaining.min(len);
                let bytes = vm.as_bytes_view(chunk).unwrap()[..n].to_vec();
                r.write(vm, &bytes);
                remaining -= n;
                if n < len {
                    s.queue.push_front(JsValue::from_obj(view(vm, buffer, offset+n, len-n, Some(TypedArrayKind::Uint8))));
                }
            }
            let eof = s.close_requested && s.queue.is_empty() && s.bytes_source.is_none();
            if r.filled < r.element && (!eof || r.filled != 0) {
                s.read_requests.push_front(ReadWaiter::Byob(r));
                return Ok(if eof {
                    let JsException::Thrown(e) = vm.type_error("Byte stream closed with a partial BYOB element") else { unreachable!() };
                    Step::Error(e)
                } else { Step::Wait });
            }
            if eof { s.status = StreamStatus::Closed; }
            Ok(Step::Read(r.cap, r.finish(vm), if eof { s.reader_id } else { None }))
        })?;
        match step {
            Step::Read(cap, value, rid) => {
                cap.settle(cx, Ok(value))?;
                if let Some(rid) = rid { readable::settle_reader_closed(cx, rid, Ok(JsValue::UNDEFINED))?; }
            }
            Step::Error(e) => {
                readable::error_stream(cx, sid, e)?;
                return Ok(());
            }
            Step::Wait => return Ok(()),
        }
    }
}

fn install_byob(vm: &mut Vm, h: &WebHost) {
    accessor(vm, h.protos["ReadableByteStreamController"], "byobRequest", Some(byob_request), None);
    let proto = h.protos["ReadableStreamBYOBRequest"];
    accessor(vm, proto, "view", Some(|cx,t,_| with_host(cx, |vm,h| {
        let sid = h.receiver_id(vm,t,HostClass::ReadableStreamBYOBRequest)?;
        let request = h.host_streams.get(&sid).and_then(|s| s.read_requests.front());
        if matches!(request, Some(ReadWaiter::Byob(r)) if r.exposed == t.as_obj()) {
            Ok(internal(vm, t, 1))
        } else { Ok(JsValue::NULL) }
    })), None);
    method(vm, proto, "respond", 1, |cx,t,a| {
        let n = cx.to_number(arg(a,0))?.trunc();
        if !n.is_finite() || n < 0. || n >= u64::MAX as f64 { return Err(cx.vm.type_error("Invalid bytesWritten")); }
        respond(cx, t, Some(n as usize), JsValue::UNDEFINED)
    });
    method(vm, proto, "respondWithNewView", 1, |cx,t,a| respond(cx, t, None, arg(a,0)));
}

fn byob_request(cx: &mut JsContext, ctrl: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm,h| {
        let sid = h.receiver_id(vm,ctrl,HostClass::ReadableStreamController)?;
        let request = h.host_streams[&sid].read_requests.front();
        let Some(ReadWaiter::Byob(r)) = request else { return Ok(JsValue::NULL); };
        if let Some(obj) = r.exposed { return Ok(JsValue::from_obj(obj)); }
        let bytes = view(vm, r.buffer, r.offset+r.filled, r.capacity-r.filled, Some(TypedArrayKind::Uint8));
        let obj = h.alloc(vm, HostClass::ReadableStreamBYOBRequest, sid, vec![ctrl, JsValue::from_obj(bytes)]);
        if let Some(ReadWaiter::Byob(r)) = h.host_streams.get_mut(&sid).unwrap().read_requests.front_mut() {
            r.exposed = obj.as_obj();
        }
        Ok(obj)
    })
}

fn respond(cx: &mut JsContext, request: JsValue, count: Option<usize>, replacement: JsValue) -> JsResult<JsValue> {
    let sid = with_host(cx, |vm,h| {
        let sid = h.receiver_id(vm, request, HostClass::ReadableStreamBYOBRequest)?;
        let s = h.host_streams.get_mut(&sid).ok_or_else(|| vm.type_error("Inactive BYOB request"))?;
        let Some(ReadWaiter::Byob(r)) = s.read_requests.front_mut() else { return Err(vm.type_error("Inactive BYOB request")); };
        if r.exposed != request.as_obj() { return Err(vm.type_error("Inactive BYOB request")); }
        let (buffer, n) = if let Some(n) = count { (r.buffer, n) } else {
            let Some((buf, offset, n, _)) = view_parts(vm, replacement) else { return Err(vm.type_error("Expected a BYOB view")); };
            if vm.as_bytes_view(JsValue::from_obj(buf)).map(|b| b.len()) != Some(r.buffer_len) || offset != r.offset+r.filled {
                return Err(vm.range_error("Incompatible BYOB view"));
            }
            (buf, n)
        };
        if (n == 0) != (s.status == StreamStatus::Closed) { return Err(vm.type_error("Invalid BYOB response size for stream state")); }
        if n > r.capacity - r.filled { return Err(vm.range_error("BYOB response exceeds the view")); }
        r.transfer(vm, buffer)?;
        r.filled += n;
        if r.filled >= r.element {
            let aligned = r.filled - r.filled % r.element;
            if aligned < r.filled {
                let start = r.offset + aligned;
                let data = vm.as_bytes_view(JsValue::from_obj(r.buffer)).unwrap()[start..r.offset+r.filled].to_vec();
                s.queue.push_front(JsValue::from_obj(vm.new_uint8_array(data)));
                r.filled = aligned;
            }
        }
        Ok(sid)
    })?;
    drive_byob(cx, sid)?;
    readable::pull_if_needed(cx, sid)?;
    Ok(JsValue::UNDEFINED)
}
