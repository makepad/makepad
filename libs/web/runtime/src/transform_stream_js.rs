//! TransformStream and the Encoding Standard's streaming codecs.
#![forbid(unsafe_code)]
use crate::charset::{self, Charset};
use crate::compression_stream_js::Codec;
use crate::fetch_js::{option, Capability};
use crate::js_host::{accessor, arg, internal, method, host_parts, with_host, HostClass, WebHost};
use crate::streams_js::{self as readable, StreamStatus};
use crate::writable_stream_js as writable;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId};

/// A converted `QueuingStrategy`; the queue itself keeps the sizes.
pub(crate) struct QueueStrategy {
    pub(crate) hwm: f64,
    pub(crate) size: Option<ObjId>,
}

impl Default for QueueStrategy {
    fn default() -> Self { Self::count(1.) }
}

/// The members of a `QueuingStrategy` dictionary, before the defaults apply.
pub(crate) type StrategyDictionary = (Option<f64>, Option<ObjId>);

impl QueueStrategy {
    pub(crate) fn count(hwm: f64) -> Self {
        Self { hwm, size: None }
    }

    pub(crate) fn dictionary(cx: &mut JsContext, strategy: JsValue) -> JsResult<StrategyDictionary> {
        if strategy.is_nullish() { return Ok((None, None)); }
        if !strategy.is_object() { return Err(cx.vm.type_error("A queuing strategy must be an object")); }
        let value = option(cx, strategy, "highWaterMark")?;
        let hwm = if value.is_undefined() { None } else { Some(cx.to_number(value)?) };
        let size = callback(cx, strategy, "size")?.as_obj();
        Ok((hwm, size))
    }

    pub(crate) fn extract(cx: &mut JsContext, (hwm, size): StrategyDictionary, default: f64) -> JsResult<Self> {
        let hwm = hwm.unwrap_or(default);
        if hwm.is_nan() || hwm < 0. { return Err(cx.vm.range_error("Invalid highWaterMark")); }
        Ok(Self { hwm, size })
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
    let obj = cx.vm.alloc_bound_fn(Some(cx.vm.realm.function_proto), target, JsValue::UNDEFINED, args.to_vec());
    cx.root(JsValue::from_obj(obj))
}

pub(crate) fn then(cx: &mut JsContext, p: JsValue, ok: JsValue, err: JsValue) -> JsResult<JsValue> {
    let f = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().promise_then))?;
    let next = cx.call(JsValue::from_obj(f), p, &[ok, err])?;
    Ok(cx.root(next))
}

/// Reacts to `p`; both callbacks get `args` followed by the value or reason.
pub(crate) fn react(cx: &mut JsContext, p: JsValue, ok: NativeCallback, err: NativeCallback, args: &[JsValue]) -> JsResult<JsValue> {
    cx.root(p);
    let ok = bound(cx, ok, args);
    let err = bound(cx, err, args);
    then(cx, p, ok, err)
}

/// Calls an algorithm that returns a promise: a throw becomes a rejection.
pub(crate) fn invoke(cx: &mut JsContext, f: Option<ObjId>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let result = match f {
        Some(f) => cx.call(JsValue::from_obj(f), this, args),
        None => Ok(JsValue::UNDEFINED),
    };
    let p = Capability::from_stream_result(cx, result)?;
    Ok(cx.root(p))
}

pub(crate) fn mark_handled(cx: &mut JsContext, p: JsValue) -> JsResult<()> {
    cx.root(p);
    let noop = JsValue::from_obj(cx.vm.new_native_fn("", 0, |_, _, _| Ok(JsValue::UNDEFINED), false));
    cx.root(noop);
    then(cx, p, JsValue::UNDEFINED, noop)?;
    Ok(())
}

/// The script value of a thrown error; budget exhaustion keeps unwinding.
pub(crate) fn thrown(e: JsException) -> JsResult<JsValue> {
    match e { JsException::Thrown(v) => Ok(v), other => Err(other) }
}

pub(crate) fn callback(cx: &mut JsContext, obj: JsValue, key: &str) -> JsResult<JsValue> {
    let f = option(cx, obj, key)?;
    if !f.is_undefined() && !cx.vm.is_callable(f) { return Err(cx.vm.type_error(&format!("{key} must be callable"))); }
    Ok(f)
}

pub(crate) enum Algorithm {
    Script { transformer: JsValue, start: JsValue, transform: JsValue, flush: JsValue, cancel: JsValue },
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
    backpressure: bool,
    backpressure_change: Option<Capability>,
    /// Set once `flush` or `cancel` has started; every later end waits for it.
    finish: Option<Capability>,
    /// A large codec write can satisfy many reads. Keep one write promise
    /// and one private input suffix until the reader asks for more.
    codec_write: Option<(JsValue, usize, Capability)>,
    algorithm: Algorithm,
}

impl TransformState {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_value(self.readable);
        tr.mark_value(self.writable);
        for cap in [self.backpressure_change, self.finish].into_iter().flatten() { cap.trace(tr); }
        if let Some((bytes, _, cap)) = self.codec_write {
            tr.mark_value(bytes);
            cap.trace(tr);
        }
        if let Algorithm::Script { transformer, start, transform, flush, cancel } = self.algorithm {
            for v in [transformer, start, transform, flush, cancel] { tr.mark_value(v); }
        }
    }
}

pub(crate) fn new_encoder(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    create(cx, HostClass::TextEncoderStream, Algorithm::Encode { high: None }, QueueStrategy::default(), QueueStrategy::count(0.))
}

pub(crate) fn new_transform(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let obj = arg(a, 0);
    if !obj.is_undefined() && !obj.is_object() { return Err(cx.vm.type_error("Expected a transformer object")); }
    let write = QueueStrategy::dictionary(cx, arg(a, 1))?;
    let read = QueueStrategy::dictionary(cx, arg(a, 2))?;
    let (mut start, mut transform, mut flush, mut cancel) = (JsValue::UNDEFINED, JsValue::UNDEFINED, JsValue::UNDEFINED, JsValue::UNDEFINED);
    let mut typed = false;
    if obj.is_object() {
        cancel = callback(cx, obj, "cancel")?;
        flush = callback(cx, obj, "flush")?;
        typed |= !option(cx, obj, "readableType")?.is_undefined();
        start = callback(cx, obj, "start")?;
        transform = callback(cx, obj, "transform")?;
        typed |= !option(cx, obj, "writableType")?.is_undefined();
    }
    if typed { return Err(cx.vm.range_error("Unsupported transform stream type")); }
    let read = QueueStrategy::extract(cx, read, 0.)?;
    let write = QueueStrategy::extract(cx, write, 1.)?;
    let algorithm = Algorithm::Script { transformer: obj, start, transform, flush, cancel };
    create(cx, HostClass::TransformStream, algorithm, write, read)
}

pub(crate) fn create(cx: &mut JsContext, class: HostClass, algorithm: Algorithm,
    write: QueueStrategy, read: QueueStrategy) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Stream constructor requires new")); }
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, match class {
        HostClass::TextEncoderStream => "TextEncoderStream",
        HostClass::TextDecoderStream => "TextDecoderStream",
        HostClass::CompressionStream => "CompressionStream",
        HostClass::DecompressionStream => "DecompressionStream",
        _ => "TransformStream",
    })))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let start = match &algorithm {
        Algorithm::Script { start, transformer, .. } if !start.is_undefined() => Some((*start, *transformer)),
        _ => None,
    };
    let started = Capability::new(cx)?;
    let started_value = started.value();
    let (id, ctrl, writable_value, ws) = with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let ctrl = h.alloc(vm, HostClass::TransformStreamDefaultController, id, vec![]);
        h.transforms.insert(id, TransformState { readable: JsValue::UNDEFINED, writable: JsValue::UNDEFINED, rs: 0, ws: 0,
            backpressure: false, backpressure_change: None, finish: None, codec_write: None, algorithm });
        let write_fn = vm.new_native_fn("write", 1, sink_write, false);
        let close_fn = vm.new_native_fn("close", 0, sink_close, false);
        let abort_fn = vm.new_native_fn("abort", 1, sink_abort, false);
        let (w, _, ws) = writable::alloc_writable(vm, h, ctrl, write, Some(write_fn), Some(close_fn), Some(abort_fn));
        Ok((id, ctrl, w, ws))
    })?;
    cx.root(ctrl);
    cx.root(writable_value);
    writable::start_writable(cx, writable_value, started_value)?;
    let pull = JsValue::from_obj(cx.vm.new_native_fn("pull", 0, source_pull, false));
    cx.root(pull);
    let cancel = JsValue::from_obj(cx.vm.new_native_fn("cancel", 1, source_cancel, false));
    cx.root(cancel);
    let (rs, readable_obj) = readable::native_readable(cx, false, read, ctrl, pull.as_obj(), cancel.as_obj(), started_value)?;
    let readable_value = JsValue::from_obj(readable_obj);
    let obj = with_host(cx, |vm, h| {
        let obj = h.alloc_with_proto(vm, class, proto, id, vec![readable_value, writable_value, ctrl]);
        // The controller keeps both sides alive.
        if let Some(internal) = vm.host_internal_mut(ctrl.as_obj().unwrap()) { internal.extend([readable_value, writable_value]); }
        let s = h.transforms.get_mut(&id).unwrap();
        (s.readable, s.writable, s.rs, s.ws) = (readable_value, writable_value, rs, ws);
        Ok(obj)
    })?;
    cx.root(obj);
    set_backpressure(cx, id, true)?;
    let result = match start {
        Some((start, transformer)) => cx.call(start, transformer, &[ctrl])?,
        None => JsValue::UNDEFINED,
    };
    started.settle_stream(cx, Ok(result))?;
    Ok(obj)
}

/// A `TransformStream` over two sides made elsewhere, as a transferred one is.
pub(crate) fn alloc_pair(vm: &mut Vm, h: &mut WebHost, sides: [JsValue; 2]) -> JsValue {
    let id = h.fresh_id();
    let proto = h.proto(vm, "TransformStream");
    h.alloc_with_proto(vm, HostClass::TransformStream, proto, id, sides.to_vec())
}

fn side(cx: &mut JsContext, t: JsValue, class: HostClass, index: usize) -> JsResult<JsValue> {
    with_host(cx, |vm, h| { h.receiver_id(vm, t, class)?; Ok(internal(vm, t, index)) })
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    macro_rules! sides { ($name:ident) => {{
        let proto = h.bootstrap_root_proto(stringify!($name));
        accessor(vm, proto, "readable", Some(|cx,t,_| side(cx,t,HostClass::$name,0)), None);
        accessor(vm, proto, "writable", Some(|cx,t,_| side(cx,t,HostClass::$name,1)), None);
    }} }
    sides!(TransformStream);
    sides!(TextEncoderStream);
    sides!(TextDecoderStream);
    sides!(CompressionStream);
    sides!(DecompressionStream);
    let encoder = h.bootstrap_root_proto("TextEncoderStream");
    accessor(vm, encoder, "encoding", Some(|cx,t,_| {
        side(cx, t, HostClass::TextEncoderStream, 0)?; Ok(cx.vm.new_string("utf-8"))
    }), None);
    let decoder = h.bootstrap_root_proto("TextDecoderStream");
    accessor(vm, decoder, "encoding", Some(|cx,t,_| decoder_property(cx,t,"encoding")), None);
    accessor(vm, decoder, "fatal", Some(|cx,t,_| decoder_property(cx,t,"fatal")), None);
    accessor(vm, decoder, "ignoreBOM", Some(|cx,t,_| decoder_property(cx,t,"ignoreBOM")), None);
    let p = h.bootstrap_root_proto("TransformStreamDefaultController");
    accessor(vm, p, "desiredSize", Some(|cx,t,_| with_host(cx, |vm,h| {
        let id = h.receiver_id(vm,t,HostClass::TransformStreamDefaultController)?;
        let s = &h.host_streams[&h.transforms[&id].rs];
        Ok(match s.status {
            StreamStatus::Readable => JsValue::number(s.desired()),
            StreamStatus::Closed => JsValue::number(0.),
            StreamStatus::Errored => JsValue::NULL,
        })
    })), None);
    method(vm, p, "enqueue", 0, |cx,t,a| {
        let id = controller_id(cx, t)?;
        enqueue(cx, id, arg(a, 0))?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, p, "error", 0, |cx,t,a| {
        let id = controller_id(cx, t)?;
        stream_error(cx, id, arg(a, 0))?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, p, "terminate", 0, |cx,t,_| {
        let id = controller_id(cx, t)?;
        let ends = ends(cx, id)?;
        if ends.readable_open { readable::close_stream(cx, ends.rs)?; }
        let e = thrown(cx.vm.type_error("TransformStream terminated"))?;
        error_writable_and_unblock(cx, id, e)?;
        Ok(JsValue::UNDEFINED)
    });
}

fn controller_id(cx: &mut JsContext, ctrl: JsValue) -> JsResult<u64> {
    with_host(cx, |vm,h| h.receiver_id(vm, ctrl, HostClass::TransformStreamDefaultController))
}

/// The two sides of a transform as they are now.
struct Ends {
    rs: u64,
    ws: u64,
    readable_open: bool,
    readable_error: Option<JsValue>,
}

fn ends(cx: &mut JsContext, id: u64) -> JsResult<Ends> {
    let (_, h) = host_parts(cx)?;
    let t = &h.transforms[&id];
    let s = &h.host_streams[&t.rs];
    Ok(Ends { rs: t.rs, ws: t.ws, readable_open: s.can_close_or_enqueue(),
        readable_error: (s.status == StreamStatus::Errored).then_some(s.stored_error) })
}

fn set_backpressure(cx: &mut JsContext, id: u64, backpressure: bool) -> JsResult<()> {
    let next = Capability::new(cx)?;
    let previous = with_host(cx, |_, h| {
        let t = h.transforms.get_mut(&id).unwrap();
        t.backpressure = backpressure;
        Ok(t.backpressure_change.replace(next))
    })?;
    if let Some(cap) = previous {
        cap.root(cx);
        cap.settle_stream(cx, Ok(JsValue::UNDEFINED))?;
    }
    Ok(())
}

fn unblock_write(cx: &mut JsContext, id: u64) -> JsResult<()> {
    if with_host(cx, |_, h| Ok(h.transforms[&id].backpressure))? { set_backpressure(cx, id, false)?; }
    Ok(())
}

fn clear_algorithms(cx: &mut JsContext, id: u64) -> JsResult<()> {
    let (_, h) = host_parts(cx)?;
    let t = h.transforms.get_mut(&id).unwrap();
    // The decoder's attributes stay readable.
    if !matches!(t.algorithm, Algorithm::Decode(_)) { t.algorithm = Algorithm::Finished; }
    Ok(())
}

/// `TransformStreamDefaultControllerEnqueue`.
fn enqueue(cx: &mut JsContext, id: u64, chunk: JsValue) -> JsResult<()> {
    let Ends { rs, readable_open, .. } = ends(cx, id)?;
    if !readable_open { return Err(cx.vm.type_error("The readable side cannot enqueue")); }
    if let Err(e) = readable::enqueue_chunk(cx, rs, chunk) {
        let e = thrown(e)?;
        cx.root(e);
        error_writable_and_unblock(cx, id, e)?;
        return Err(JsException::Thrown(ends(cx, id)?.readable_error.unwrap_or(e)));
    }
    let (full, was_full) = with_host(cx, |_, h| {
        let t = &h.transforms[&id];
        Ok((!h.host_streams[&t.rs].should_pull(), t.backpressure))
    })?;
    if full != was_full && full { set_backpressure(cx, id, true)?; }
    Ok(())
}

/// `TransformStreamError`.
fn stream_error(cx: &mut JsContext, id: u64, reason: JsValue) -> JsResult<()> {
    cx.root(reason);
    let rs = ends(cx, id)?.rs;
    readable::error_stream(cx, rs, reason)?;
    error_writable_and_unblock(cx, id, reason)
}

fn error_writable_and_unblock(cx: &mut JsContext, id: u64, reason: JsValue) -> JsResult<()> {
    cx.root(reason);
    let ws = ends(cx, id)?.ws;
    clear_algorithms(cx, id)?;
    writable::error_if_needed(cx, ws, reason)?;
    unblock_write(cx, id)
}

fn source_pull(cx: &mut JsContext, ctrl: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = controller_id(cx, ctrl)?;
    set_backpressure(cx, id, false)?;
    let (change, pending) = with_host(cx, |_, h| {
        let t = h.transforms.get_mut(&id).unwrap();
        Ok((t.backpressure_change.unwrap().promise(), t.codec_write.take()))
    })?;
    let promise = cx.root(JsValue::from_obj(change));
    if let Some((input, offset, cap)) = pending {
        cx.root(input);
        cap.root(cx);
        match pump_codec(cx, id, Some(input), offset) {
            Ok(Some(next)) => with_host(cx, |_, h| {
                h.transforms.get_mut(&id).unwrap().codec_write = Some((input, next, cap));
                Ok(())
            })?,
            result => { cap.settle_stream(cx, result.map(|_| JsValue::UNDEFINED))?; }
        }
    }
    Ok(promise)
}

/// Abort must wake a transform waiting on demand, including a partially
/// consumed write. Its sink's abort algorithm waits for that write to settle.
pub(crate) fn interrupt_write(cx: &mut JsContext, ctrl: JsValue, ws: u64, reason: JsValue) -> JsResult<()> {
    let pending = with_host(cx, |vm, h| {
        let Some(id) = h.try_id(vm, ctrl, HostClass::TransformStreamDefaultController) else { return Ok(None); };
        let Some(t) = h.transforms.get_mut(&id) else { return Ok(None); };
        Ok((t.ws == ws).then(|| (id, t.codec_write.take())))
    })?;
    if let Some((id, write)) = pending {
        if let Some((_, _, cap)) = write {
            cap.root(cx);
            cap.settle_stream(cx, Err(JsException::Thrown(reason)))?;
        }
        unblock_write(cx, id)?;
    }
    Ok(())
}

fn sink_write(cx: &mut JsContext, ctrl: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = controller_id(cx, ctrl)?;
    let wait = with_host(cx, |_, h| {
        let t = &h.transforms[&id];
        Ok(t.backpressure.then(|| t.backpressure_change.unwrap().promise()))
    })?;
    let Some(wait) = wait else { return perform(cx, ctrl, arg(a, 0)) };
    let run = bound(cx, |cx, _, a| {
        let id = controller_id(cx, arg(a, 0))?;
        let ws = ends(cx, id)?.ws;
        if let Some(e) = writable::erroring_reason(cx, ws)? { return Err(JsException::Thrown(e)); }
        perform(cx, arg(a, 0), arg(a, 1))
    }, &[ctrl, arg(a, 0)]);
    then(cx, JsValue::from_obj(wait), run, JsValue::UNDEFINED)
}

/// `TransformStreamDefaultControllerPerformTransform`.
fn perform(cx: &mut JsContext, ctrl: JsValue, chunk: JsValue) -> JsResult<JsValue> {
    let result = run_algorithm(cx, ctrl, Some(chunk));
    let p = Capability::from_stream_result(cx, result)?;
    let fail = bound(cx, |cx, _, a| {
        let id = controller_id(cx, arg(a, 0))?;
        // The sink's pending abort owns cancellation of the readable. A
        // terminate() with queued output still leaves the readable open to
        // transform failures until the last chunk drains.
        let ws = ends(cx, id)?.ws;
        if !writable::abort_pending(cx, ws)? {
            stream_error(cx, id, arg(a, 1))?;
        }
        Err(JsException::Thrown(arg(a, 1)))
    }, &[ctrl]);
    then(cx, p, JsValue::UNDEFINED, fail)
}

/// `transform` for a chunk, `flush` without one.
fn run_algorithm(cx: &mut JsContext, ctrl: JsValue, chunk: Option<JsValue>) -> JsResult<JsValue> {
    let id = controller_id(cx, ctrl)?;
    enum Action { Script(JsValue, JsValue), Encode, Codec, Output(Option<JsValue>) }
    let action = with_host(cx, |vm,h| {
        let s = h.transforms.get_mut(&id).unwrap();
        Ok(match &mut s.algorithm {
            Algorithm::Script { transformer, transform, flush, .. } => {
                let f = if chunk.is_some() { *transform } else { *flush };
                if f.is_undefined() { Action::Output(chunk) } else { Action::Script(f, *transformer) }
            }
            Algorithm::Encode { .. } => Action::Encode,
            Algorithm::Decode(d) => Action::Output(d.process(vm, chunk)?),
            Algorithm::Codec(_) => Action::Codec,
            Algorithm::Finished => Action::Output(None),
        })
    })?;
    let output = match action {
        Action::Script(f, this) => return match chunk {
            Some(v) => cx.call(f, this, &[v, ctrl]),
            None => cx.call(f, this, &[ctrl]),
        },
        Action::Encode => encode(cx, id, chunk)?,
        Action::Codec => {
            let Some(offset) = pump_codec(cx, id, chunk, 0)? else { return Ok(JsValue::UNDEFINED); };
            let cap = Capability::new(cx)?;
            let chunk = chunk.unwrap();
            let Some(tail) = cx.vm.as_bytes_view(chunk).and_then(|b| b.get(offset..)) else {
                return Err(cx.vm.type_error("Detached BufferSource"));
            };
            let len = tail.len();
            cx.reserve_alloc(len, "Cannot copy codec input")?;
            cx.vm.check_alloc(len)?;
            let tail = cx.vm.as_bytes_view(chunk).unwrap()[offset..].to_vec();
            let input = JsValue::from_obj(cx.vm.new_uint8_array(tail));
            with_host(cx, |_, h| {
                h.transforms.get_mut(&id).unwrap().codec_write = Some((input, 0, cap));
                Ok(())
            })?;
            return Ok(cap.value());
        }
        Action::Output(v) => v,
    };
    if let Some(v) = output { enqueue(cx, id, v)?; }
    Ok(JsValue::UNDEFINED)
}

fn pump_codec(cx: &mut JsContext, id: u64, chunk: Option<JsValue>, mut offset: usize) -> JsResult<Option<usize>> {
    loop {
        let (output, next) = with_host(cx, |vm, h| {
            let Algorithm::Codec(codec) = &mut h.transforms.get_mut(&id).unwrap().algorithm else {
                return Err(vm.type_error("Codec has already finished"));
            };
            codec.process(vm, chunk, offset)
        })?;
        if let Some(v) = output {
            let mark = cx.root_mark();
            enqueue(cx, id, v)?;
            cx.root_reset(mark);
        }
        let Some(next) = next else { return Ok(None); };
        if output.is_some() && with_host(cx, |_, h| Ok(h.transforms[&id].backpressure))? {
            return Ok(Some(next));
        }
        offset = next;
    }
}

/// The finish promise if `flush` or `cancel` already runs, else a new one.
fn begin_finish(cx: &mut JsContext, id: u64) -> JsResult<(Capability, bool)> {
    if let Some(cap) = with_host(cx, |_, h| Ok(h.transforms[&id].finish))? { return Ok((cap, false)); }
    let cap = Capability::new(cx)?;
    with_host(cx, |_, h| { h.transforms.get_mut(&id).unwrap().finish = Some(cap); Ok(()) })?;
    Ok((cap, true))
}

fn finish_cap(cx: &mut JsContext, ctrl: JsValue) -> JsResult<(u64, Capability)> {
    let id = controller_id(cx, ctrl)?;
    let cap = with_host(cx, |_, h| Ok(h.transforms[&id].finish.unwrap()))?;
    cap.root(cx);
    Ok((id, cap))
}

/// Runs the transformer's `cancel` callback.
fn cancel_algorithm(cx: &mut JsContext, id: u64, reason: JsValue) -> JsResult<JsValue> {
    let (f, this) = with_host(cx, |_, h| Ok(match h.transforms[&id].algorithm {
        Algorithm::Script { cancel, transformer, .. } => (cancel.as_obj(), transformer),
        _ => (None, JsValue::UNDEFINED),
    }))?;
    invoke(cx, f, this, &[reason])
}

fn sink_abort(cx: &mut JsContext, ctrl: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = controller_id(cx, ctrl)?;
    let (cap, new) = begin_finish(cx, id)?;
    if new {
        let p = cancel_algorithm(cx, id, arg(a, 0))?;
        clear_algorithms(cx, id)?;
        react(cx, p, |cx, _, a| {
            let (id, cap) = finish_cap(cx, arg(a, 0))?;
            let ends = ends(cx, id)?;
            let outcome = match ends.readable_error {
                Some(e) => Err(JsException::Thrown(e)),
                None => { readable::error_stream(cx, ends.rs, arg(a, 1))?; Ok(JsValue::UNDEFINED) }
            };
            cap.settle_stream(cx, outcome)?;
            Ok(JsValue::UNDEFINED)
        }, |cx, _, a| {
            let (id, cap) = finish_cap(cx, arg(a, 0))?;
            let rs = ends(cx, id)?.rs;
            readable::error_stream(cx, rs, arg(a, 2))?;
            cap.settle_stream(cx, Err(JsException::Thrown(arg(a, 2))))?;
            Ok(JsValue::UNDEFINED)
        }, &[ctrl, arg(a, 0)])?;
    }
    Ok(cap.value())
}

fn sink_close(cx: &mut JsContext, ctrl: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = controller_id(cx, ctrl)?;
    let (cap, new) = begin_finish(cx, id)?;
    if new {
        let result = run_algorithm(cx, ctrl, None);
        let p = Capability::from_stream_result(cx, result)?;
        cx.root(p);
        clear_algorithms(cx, id)?;
        react(cx, p, |cx, _, a| {
            let (id, cap) = finish_cap(cx, arg(a, 0))?;
            let ends = ends(cx, id)?;
            let outcome = match ends.readable_error {
                Some(e) => Err(JsException::Thrown(e)),
                None => {
                    if ends.readable_open { readable::close_stream(cx, ends.rs)?; }
                    Ok(JsValue::UNDEFINED)
                }
            };
            cap.settle_stream(cx, outcome)?;
            Ok(JsValue::UNDEFINED)
        }, |cx, _, a| {
            let (id, cap) = finish_cap(cx, arg(a, 0))?;
            let rs = ends(cx, id)?.rs;
            readable::error_stream(cx, rs, arg(a, 1))?;
            cap.settle_stream(cx, Err(JsException::Thrown(arg(a, 1))))?;
            Ok(JsValue::UNDEFINED)
        }, &[ctrl])?;
    }
    Ok(cap.value())
}

fn source_cancel(cx: &mut JsContext, ctrl: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = controller_id(cx, ctrl)?;
    let (cap, new) = begin_finish(cx, id)?;
    if new {
        let p = cancel_algorithm(cx, id, arg(a, 0))?;
        clear_algorithms(cx, id)?;
        react(cx, p, |cx, _, a| {
            let (id, cap) = finish_cap(cx, arg(a, 0))?;
            let ws = ends(cx, id)?.ws;
            let outcome = match writable::errored_reason(cx, ws)? {
                Some(e) => Err(JsException::Thrown(e)),
                None => {
                    writable::error_if_needed(cx, ws, arg(a, 1))?;
                    unblock_write(cx, id)?;
                    Ok(JsValue::UNDEFINED)
                }
            };
            cap.settle_stream(cx, outcome)?;
            Ok(JsValue::UNDEFINED)
        }, |cx, _, a| {
            let (id, cap) = finish_cap(cx, arg(a, 0))?;
            let ws = ends(cx, id)?.ws;
            writable::error_if_needed(cx, ws, arg(a, 2))?;
            unblock_write(cx, id)?;
            cap.settle_stream(cx, Err(JsException::Thrown(arg(a, 2))))?;
            Ok(JsValue::UNDEFINED)
        }, &[ctrl, arg(a, 0)])?;
    }
    Ok(cap.value())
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
        Ok(match &mut s.algorithm { Algorithm::Encode { high } => std::mem::replace(high, last_high), _ => None })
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
    jis: charset::Iso2022Jp,
}

pub(crate) fn new_decoder(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let label = arg(a, 0);
    let charset = if label.is_undefined() { Charset::Utf8 } else {
        charset::from_label(&cx.to_string(label)?)
            .filter(|c| c.supports_text_decoder())
            .ok_or_else(|| cx.vm.range_error("Unsupported encoding"))?
    };
    let opts = arg(a, 1);
    let mut flag = |k| option(cx, opts, k).map(|v| cx.vm.truthy(v));
    let decoder = TextDecoder::new(charset, flag("fatal")?, flag("ignoreBOM")?);
    create(cx, HostClass::TextDecoderStream, Algorithm::Decode(decoder), QueueStrategy::default(), QueueStrategy::count(0.))
}

fn decoder_property(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm,t,HostClass::TextDecoderStream)?;
    let Algorithm::Decode(d) = &h.transforms[&id].algorithm else { unreachable!() };
    Ok(match key {
        "fatal" => JsValue::from_bool(d.fatal), "ignoreBOM" => JsValue::from_bool(d.ignore_bom),
        _ => vm.new_string(d.charset.encoding_name()),
    })
}

impl TextDecoder {
    pub(crate) fn new(charset: Charset, fatal: bool, ignore_bom: bool) -> Self {
        TextDecoder { charset, fatal, ignore_bom, first: true, pending: vec![], jis: Default::default() }
    }

    pub(crate) fn charset(&self) -> Charset { self.charset }
    pub(crate) fn fatal(&self) -> bool { self.fatal }
    pub(crate) fn ignore_bom(&self) -> bool { self.ignore_bom }

    /// The text of the next chunk of one stream; `last` flushes it, after which (or after
    /// invalid data) the decoder starts a new stream.
    pub(crate) fn decode(&mut self, vm: &mut Vm, chunk: Option<JsValue>, last: bool) -> JsResult<String> {
        let result = self.decode_chunk(vm, chunk, last);
        if last || result.is_err() {
            self.first = true;
            self.pending = Vec::new();
            self.jis = Default::default();
        }
        result
    }

    fn decode_chunk(&mut self, vm: &mut Vm, chunk: Option<JsValue>, last: bool) -> JsResult<String> {
        let mut bytes = std::mem::take(&mut self.pending);
        if let Some(v) = chunk {
            vm.append_fixed_buffer_source(v, &mut bytes)?;
        }
        vm.check_string_len(match self.charset {
            Charset::Utf8 => crate::web_apis::utf8_lossy_len(&bytes),
            Charset::Utf16Le | Charset::Utf16Be => bytes.len().saturating_mul(2).saturating_add(3),
            _ => bytes.len().saturating_mul(3),
        })?;
        let skip = if self.first && !self.ignore_bom && bytes.starts_with(self.charset.bom()) { self.charset.bom().len() } else { 0 };
        let (s, used) = charset::decode_chunk(&bytes[skip..], self.charset, &mut self.jis, last, self.fatal)
            .map_err(|_| vm.type_error("The encoded data was not valid"))?;
        if skip + used != 0 { self.first = false; }
        self.pending = bytes.split_off(skip + used);
        Ok(s)
    }

    /// `TransformStream` side: the chunk's text as a string value, or nothing for none.
    fn process(&mut self, vm: &mut Vm, chunk: Option<JsValue>) -> JsResult<Option<JsValue>> {
        let s = self.decode(vm, chunk, chunk.is_none())?;
        Ok((!s.is_empty()).then(|| vm.new_string(&s)))
    }
}
