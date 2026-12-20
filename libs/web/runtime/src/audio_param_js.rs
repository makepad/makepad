//! `AudioParam`: the value and the seven automation methods, validated as W3C §1.6 asks and
//! sent to the context's graph; plus the typed-array helpers the WebAudio bindings share.

use crate::audio_host::{audio, audio_err, slot_attributes};
use crate::audio_nodes_js::Kind;
use crate::js_host::{accessor, arg, idl_num, method, restricted, host_parts, with_host, WebHost};
use crate::messaging_js::{define_interface, illegal};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::object::TypedArrayKind;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_audio::{AudioError, AudioParamState, AutomationRate, GraphCommand, NodeId, ParamEvent, ParamIndex};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(crate) struct ParamDesc { pub name: &'static str, pub default: f32, pub min: f32, pub max: f32, pub k_rate: bool, pub fixed: bool }

#[derive(Clone, Copy)]
pub(crate) enum ParamTarget { Node(NodeId, ParamIndex), Listener(u8) }

pub(crate) struct ParamRec { pub ctx: u64, pub target: ParamTarget, pub desc: ParamDesc, pub value: f32, pub k_rate: bool }

const M: f32 = f32::MAX;
const fn d(name: &'static str, default: f32, min: f32, max: f32) -> ParamDesc { ParamDesc { name, default, min, max, k_rate: false, fixed: false } }
const fn k(name: &'static str, default: f32, min: f32, max: f32) -> ParamDesc { ParamDesc { name, default, min, max, k_rate: true, fixed: true } }

pub(crate) const LISTENER: [ParamDesc; 9] = [
    d("positionX", 0.0, -M, M), d("positionY", 0.0, -M, M), d("positionZ", 0.0, -M, M),
    d("forwardX", 0.0, -M, M), d("forwardY", 0.0, -M, M), d("forwardZ", -1.0, -M, M),
    d("upX", 0.0, -M, M), d("upY", 1.0, -M, M), d("upZ", 0.0, -M, M),
];

/// The `AudioParam`s of a node kind, in the engine's parameter order.
pub(crate) fn descs(kind: Kind, sample_rate: f32, max_delay: f64) -> Vec<ParamDesc> {
    let nyq = sample_rate / 2.0;
    match kind {
        Kind::Gain => vec![d("gain", 1.0, -M, M)],
        Kind::Oscillator => vec![d("frequency", 440.0, -nyq, nyq), d("detune", 0.0, -153_600.0, 153_600.0)],
        Kind::BufferSource => vec![k("playbackRate", 1.0, -M, M), k("detune", 0.0, -M, M)],
        Kind::Constant => vec![d("offset", 1.0, -M, M)],
        Kind::Biquad => vec![d("frequency", 350.0, 0.0, nyq), d("detune", 0.0, -153_600.0, 153_600.0), d("Q", 1.0, -M, M), d("gain", 0.0, -M, makepad_web_audio::BIQUAD_GAIN_MAX)],
        Kind::Delay => vec![d("delayTime", 0.0, 0.0, max_delay as f32)],
        Kind::StereoPanner => vec![d("pan", 0.0, -1.0, 1.0)],
        Kind::Panner => vec![
            d("positionX", 0.0, -M, M), d("positionY", 0.0, -M, M), d("positionZ", 0.0, -M, M),
            d("orientationX", 1.0, -M, M), d("orientationY", 0.0, -M, M), d("orientationZ", 0.0, -M, M),
        ],
        Kind::Compressor => vec![
            k("threshold", -24.0, -100.0, 0.0), k("knee", 30.0, 0.0, 40.0), k("ratio", 12.0, 1.0, 20.0),
            k("attack", 0.003, 0.0, 1.0), k("release", 0.25, 0.0, 1.0),
        ],
        _ => Vec::new(),
    }
}

/// A new `AudioParam` wrapper for `target` of context `ctx`.
pub(crate) fn new_param(vm: &mut Vm, h: &mut WebHost, ctx: u64, target: ParamTarget, desc: ParamDesc) -> JsValue {
    let id = h.fresh_id();
    let a = audio(h);
    a.params.insert(id, ParamRec { ctx, target, desc, value: desc.default, k_rate: desc.k_rate });
    let class_id = a.classes.expect("audio installed").param;
    let proto = h.proto(vm, "AudioParam");
    JsValue::from_obj(vm.alloc_host_object(Some(proto), class_id, id, vec![]))
}

fn param_id(vm: &Vm, h: &WebHost, t: JsValue) -> Option<u64> {
    let class = h.sub.audio.classes?.param;
    crate::messaging_js::dyn_id(vm, t, class).filter(|id| h.sub.audio.params.contains_key(id))
}

/// Sends what `make` builds for this param to its context's graph.
fn send(vm: &mut Vm, h: &mut WebHost, id: u64, make: impl FnOnce(ParamTarget) -> GraphCommand) -> JsResult<()> {
    let (ctx, target) = { let p = &h.sub.audio.params[&id]; (p.ctx, p.target) };
    let res = match audio(h).ctxs.get_mut(&ctx) { Some(c) if !c.closed() => c.send(make(target)), _ => Ok(()) };
    res.map_err(|e| audio_err(vm, h, e))
}

fn set_value_cmd(t: ParamTarget, value: f32) -> GraphCommand {
    match t {
        ParamTarget::Node(node, param) => GraphCommand::ParamSetValue { node, param, value },
        ParamTarget::Listener(param) => GraphCommand::ListenerParamSet { param, value },
    }
}

fn schedule_cmd(t: ParamTarget, event: ParamEvent) -> GraphCommand {
    match t {
        ParamTarget::Node(node, param) => GraphCommand::ParamSchedule { node, param, event },
        ParamTarget::Listener(param) => GraphCommand::ListenerParamSchedule { param, event },
    }
}

/// Runs `f` on the param's timeline when its context renders offline: that graph lives on this
/// thread, so its checks (an event inside a `setValueCurveAtTime` interval is `NotSupportedError`)
/// answer synchronously. `None` for a realtime or closed context, whose commands queue instead.
fn offline_param<R>(h: &mut WebHost, id: u64, f: impl FnOnce(&mut AudioParamState, f64) -> R) -> Option<R> {
    let (ctx, target) = { let p = &h.sub.audio.params[&id]; (p.ctx, p.target) };
    let g = audio(h).ctxs.get_mut(&ctx).filter(|c| !c.closed())?.offline_graph()?;
    let now = g.current_time();
    let state = match target {
        ParamTarget::Node(n, i) => g.node_mut(n)?.kind.param_mut(i)?,
        ParamTarget::Listener(i) => g.listener.param_mut(i)?,
    };
    Some(f(state, now))
}

/// Sets a param's value as script's `param.value = v` does (also used by node options).
pub(crate) fn set_param_value(vm: &mut Vm, h: &mut WebHost, param: JsValue, v: f64) -> JsResult<()> {
    let Some(id) = param_id(vm, h, param) else { return Ok(()) };
    let v = v as f32;
    match offline_param(h, id, |p, _| p.try_set_value(v)) {
        Some(res) => res.map_err(|e| audio_err(vm, h, e))?,
        None => send(vm, h, id, |t| set_value_cmd(t, v))?,
    }
    let p = audio(h).params.get_mut(&id).unwrap();
    p.value = v.clamp(p.desc.min, p.desc.max);
    Ok(())
}

/// The param's value: the offline graph's when it has one, else the last value script set.
fn value_of(h: &mut WebHost, id: u64) -> f32 {
    let p = &h.sub.audio.params[&id];
    let (ctx, target, mirror) = (p.ctx, p.target, p.value);
    let Some(g) = audio(h).ctxs.get_mut(&ctx).and_then(|c| c.offline_graph()) else { return mirror };
    let state = match target {
        ParamTarget::Node(n, i) => g.node_mut(n).and_then(|n| n.kind.param_mut(i)),
        ParamTarget::Listener(i) => g.listener.param_mut(i),
    };
    state.map_or(mirror, |s| s.value())
}

fn float(cx: &mut JsContext, v: JsValue, what: &str) -> JsResult<f32> { Ok(idl_num(cx, v, true, what)? as f32) }

fn time_arg(cx: &mut JsContext, v: JsValue) -> JsResult<f64> {
    let t = idl_num(cx, v, false, "time")?;
    if t < 0.0 { return Err(cx.vm.range_error("time must not be negative")); }
    Ok(t)
}

fn this_param(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| param_id(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation")))
}

fn schedule(cx: &mut JsContext, t: JsValue, event: ParamEvent) -> JsResult<JsValue> {
    let id = this_param(cx, t)?;
    let (vm, h) = host_parts(cx)?;
    let set_now = match &event {
        ParamEvent::SetValue { value, time } => {
            let now = h.sub.audio.ctxs.get(&h.sub.audio.params[&id].ctx).map_or(0.0, |c| c.current_time());
            (*time <= now).then_some(*value)
        }
        _ => None,
    };
    match offline_param(h, id, |p, now| p.schedule_event(event.clone(), now)) {
        Some(res) => res.map_err(|e| audio_err(vm, h, e))?,
        None => send(vm, h, id, |tg| schedule_cmd(tg, event))?,
    }
    if let Some(v) = set_now { audio(h).params.get_mut(&id).unwrap().value = v; }
    Ok(t)
}

/// A `sequence<double>` / `sequence<float>` or any typed array as `f64`s, unchecked.
pub(crate) fn f64s(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<f64>> {
    const MAX_SEQ_LEN: usize = 1 << 20;
    cx.with_temp_roots(|cx| {
        cx.root(v);
        let Some(o) = v.as_obj() else { return Err(cx.vm.type_error("expected an array of numbers")); };
        if let Some(makepad_js::TypedArrayInfo { kind, len, .. }) = cx.vm.typed_array_info(o) {
            if matches!(kind, TypedArrayKind::BigInt64 | TypedArrayKind::BigUint64) {
                return Err(cx.vm.type_error("Cannot convert a BigInt value to a number"));
            }
            let size = kind.elem_size();
            let byte_len = cx.vm.as_bytes_view(v).map_or(0, |b| b.len());
            let count = len.min(byte_len / size);
            cx.vm.check_alloc(count.saturating_mul(8))?;
            let bytes = cx.vm.as_bytes_view(v).unwrap_or(&[]);
            return Ok((0..count).map(|i| {
                let b = &bytes[i * size..(i + 1) * size];
                match kind {
                    TypedArrayKind::Float32 => f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
                    TypedArrayKind::Float64 => f64::from_le_bytes(b.try_into().unwrap()),
                    TypedArrayKind::Uint8 | TypedArrayKind::Uint8Clamped => f64::from(b[0]),
                    TypedArrayKind::Int8 => f64::from(b[0] as i8),
                    TypedArrayKind::Int16 => f64::from(i16::from_le_bytes([b[0], b[1]])),
                    TypedArrayKind::Uint16 => f64::from(u16::from_le_bytes([b[0], b[1]])),
                    TypedArrayKind::Int32 => f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])),
                    TypedArrayKind::Uint32 => f64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
                    _ => 0.0,
                }
            }).collect());
        }
        let iter_method = cx.get_v(v, makepad_js::Atom::SYM_ITERATOR)?;
        if !iter_method.is_undefined() {
            let mut out = Vec::new();
            crate::web_apis::for_each_iterable(cx, v, |cx, item| {
                if out.len() >= MAX_SEQ_LEN { return Err(cx.vm.range_error("sequence exceeds maximum length")); }
                cx.vm.check_alloc(8)?;
                out.push(cx.to_number(item)?);
                Ok(())
            })?;
            return Ok(out);
        }
        let len = cx.get_named(v, "length")?;
        let len = cx.to_number(len)?;
        if len.is_finite() && len >= 0.0 {
            let count = len as usize;
            if count > MAX_SEQ_LEN { return Err(cx.vm.range_error("sequence exceeds maximum length")); }
            cx.vm.check_alloc(count.saturating_mul(8))?;
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                cx.vm.tick()?;
                let e = cx.get_index(v, i)?;
                out.push(cx.to_number(e)?);
            }
            return Ok(out);
        }
        Err(cx.vm.type_error("expected an array of numbers"))
    })
}

/// A `sequence<float>` or any typed array as `f32`s, unchecked.
pub(crate) fn f32s(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<f32>> {
    Ok(f64s(cx, v)?.into_iter().map(|x| x as f32).collect())
}


/// A restricted `sequence<float>` (`single`) or `sequence<double>`.
pub(crate) fn idl_seq(cx: &mut JsContext, v: JsValue, single: bool, what: &str) -> JsResult<Vec<f64>> {
    let vals = f64s(cx, v)?;
    for &n in &vals { restricted(cx, n, single, what)?; }
    Ok(vals)
}

/// A new `Float32Array` holding `v`.
pub(crate) fn new_f32_array(vm: &mut Vm, v: &[f32]) -> JsValue {
    let bytes: Vec<u8> = v.iter().flat_map(|s| s.to_le_bytes()).collect();
    let buffer = vm.new_array_buffer(bytes);
    JsValue::from_obj(vm.alloc_typed_array(TypedArrayKind::Float32, buffer, 0, v.len()))
}

/// Writes `src` into the typed array `dst` at `elem_offset` (as many elements as both hold):
/// `Float32Array` takes floats, `Uint8Array` takes bytes. Answers the elements written.
pub(crate) fn write_typed_at(vm: &mut Vm, dst: JsValue, elem_offset: usize, f: &[f32], b: &[u8]) -> usize {
    let Some(o) = dst.as_obj() else { return 0 };
    let Some(makepad_js::TypedArrayInfo { kind, buffer, byte_offset, len }) = vm.typed_array_info(o) else { return 0 };
    if elem_offset >= len { return 0; }
    let Some(data) = vm.array_buffer_bytes_mut(buffer) else { return 0 };
    let elem_size = match kind {
        TypedArrayKind::Float32 => 4,
        TypedArrayKind::Uint8 | TypedArrayKind::Uint8Clamped => 1,
        _ => return 0,
    };
    let Some(start) = byte_offset.checked_add(elem_offset.saturating_mul(elem_size)) else { return 0 };
    let Some(avail) = data.len().checked_sub(start) else { return 0 };
    match kind {
        TypedArrayKind::Float32 => {
            let n = (len - elem_offset).min(f.len()).min(avail / 4);
            let Some(slice) = data.get_mut(start..start + n * 4) else { return 0 };
            for (chunk, v) in slice.chunks_exact_mut(4).zip(&f[..n]) { chunk.copy_from_slice(&v.to_le_bytes()); }
            n
        }
        TypedArrayKind::Uint8 | TypedArrayKind::Uint8Clamped => {
            let n = (len - elem_offset).min(b.len()).min(avail);
            let Some(slice) = data.get_mut(start..start + n) else { return 0 };
            slice.copy_from_slice(&b[..n]);
            n
        }
        _ => 0,
    }
}

/// Writes `src` into the typed array `dst` (as many elements as both hold).
pub(crate) fn write_typed(vm: &mut Vm, dst: JsValue, f: &[f32], b: &[u8]) -> usize {
    write_typed_at(vm, dst, 0, f, b)
}

/// The `Float32Array` `v` as `(buffer, byte offset, length)`.
pub(crate) fn f32_view(vm: &Vm, v: JsValue) -> Option<(ObjId, usize, usize)> {
    let view = vm.typed_array_info(v.as_obj()?)?;
    (view.kind == TypedArrayKind::Float32).then_some((view.buffer, view.byte_offset, view.len))
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "AudioParam", "", illegal);
    accessor(vm, proto, "value", Some(|cx, t, _| {
        let id = this_param(cx, t)?;
        with_host(cx, |_, h| Ok(JsValue::number(f64::from(value_of(h, id)))))
    }), Some(|cx, t, a| {
        let v = f64::from(float(cx, arg(a, 0), "value")?);
        this_param(cx, t)?;
        with_host(cx, |vm, h| set_param_value(vm, h, t, v).map(|_| JsValue::UNDEFINED))
    }));
    for (name, get) in [("defaultValue", 0u8), ("minValue", 1), ("maxValue", 2)] {
        let cb: makepad_js::vm::NativeCallback = match get {
            0 => |cx, t, _| { let id = this_param(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.sub.audio.params[&id].desc.default)))) },
            1 => |cx, t, _| { let id = this_param(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.sub.audio.params[&id].desc.min)))) },
            _ => |cx, t, _| { let id = this_param(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.sub.audio.params[&id].desc.max)))) },
        };
        accessor(vm, proto, name, Some(cb), None);
    }
    accessor(vm, proto, "automationRate", Some(|cx, t, _| {
        let id = this_param(cx, t)?;
        let k = with_host(cx, |_, h| Ok(h.sub.audio.params[&id].k_rate))?;
        Ok(cx.vm.new_string(if k { "k-rate" } else { "a-rate" }))
    }), Some(|cx, t, a| {
        let id = this_param(cx, t)?;
        let rate = match &*cx.to_string(arg(a, 0))? { "a-rate" => AutomationRate::ARate, "k-rate" => AutomationRate::KRate, _ => return Ok(JsValue::UNDEFINED) };
        let (vm, h) = host_parts(cx)?;
        let p = audio(h).params.get_mut(&id).unwrap();
        let target_k = rate == AutomationRate::KRate;
        if p.desc.fixed && target_k != p.k_rate {
            return Err(h.dom_exception(vm, "InvalidStateError", "this AudioParam's automationRate is fixed"));
        }
        send(vm, h, id, |tg| match tg {
            ParamTarget::Node(node, param) => GraphCommand::ParamSetRate { node, param, rate },
            ParamTarget::Listener(param) => GraphCommand::ListenerParamSetRate { param, rate },
        })?;
        audio(h).params.get_mut(&id).unwrap().k_rate = target_k;
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, proto, "setValueAtTime", 2, |cx, t, a| {
        let value = float(cx, arg(a, 0), "value")?;
        let time = time_arg(cx, arg(a, 1))?;
        schedule(cx, t, ParamEvent::SetValue { value, time })
    });
    method(vm, proto, "linearRampToValueAtTime", 2, |cx, t, a| {
        let value = float(cx, arg(a, 0), "value")?;
        let end_time = time_arg(cx, arg(a, 1))?;
        schedule(cx, t, ParamEvent::LinearRamp { value, end_time })
    });
    method(vm, proto, "exponentialRampToValueAtTime", 2, |cx, t, a| {
        let value = float(cx, arg(a, 0), "value")?;
        let end_time = time_arg(cx, arg(a, 1))?;
        if value == 0.0 { return Err(cx.vm.range_error("exponentialRampToValueAtTime value must not be 0")); }
        schedule(cx, t, ParamEvent::ExponentialRamp { value, end_time })
    });
    method(vm, proto, "setTargetAtTime", 3, |cx, t, a| {
        let target = float(cx, arg(a, 0), "target")?;
        let start_time = time_arg(cx, arg(a, 1))?;
        let time_constant = idl_num(cx, arg(a, 2), false, "timeConstant")?;
        if time_constant < 0.0 { return Err(cx.vm.range_error("timeConstant must not be negative")); }
        schedule(cx, t, ParamEvent::SetTarget { target, start_time, time_constant })
    });
    method(vm, proto, "setValueCurveAtTime", 3, |cx, t, a| {
        let values = idl_seq(cx, arg(a, 0), true, "a curve value")?;
        let start_time = time_arg(cx, arg(a, 1))?;
        let duration = idl_num(cx, arg(a, 2), false, "duration")?;
        if duration <= 0.0 { return Err(cx.vm.range_error("duration must be positive")); }
        if values.len() < 2 {
            return with_host(cx, |vm, h| Err(audio_err(vm, h, AudioError::InvalidState("the curve needs at least 2 values".into()))));
        }
        let values: Arc<[f32]> = values.into_iter().map(|v| v as f32).collect();
        schedule(cx, t, ParamEvent::SetValueCurve { values, start_time, duration })
    });
    method(vm, proto, "cancelScheduledValues", 1, |cx, t, a| {
        let cancel_time = time_arg(cx, arg(a, 0))?;
        let id = this_param(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        send(vm, h, id, |tg| match tg {
            ParamTarget::Node(node, param) => GraphCommand::ParamCancel { node, param, cancel_time },
            ParamTarget::Listener(param) => GraphCommand::ListenerParamCancel { param, cancel_time },
        })?;
        Ok(t)
    });
    method(vm, proto, "cancelAndHoldAtTime", 1, |cx, t, a| {
        let cancel_time = time_arg(cx, arg(a, 0))?;
        let id = this_param(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        send(vm, h, id, |tg| match tg {
            ParamTarget::Node(node, param) => GraphCommand::ParamCancelAndHold { node, param, cancel_time },
            ParamTarget::Listener(param) => GraphCommand::ListenerParamCancelAndHold { param, cancel_time },
        })?;
        Ok(t)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_js::JsRuntime;

    #[test]
    fn write_typed_handles_shrunk_resizable_buffer_without_panic() {
        let mut js = JsRuntime::new();
        let v = js.eval("const b = new ArrayBuffer(32, { maxByteLength: 64 }); const v = new Uint8Array(b, 16, 8); b.resize(8); v", "test").unwrap();
        let written = js.with_context(None, |cx| Ok(write_typed(cx.vm, v, &[], &[1, 2, 3, 4]))).unwrap();
        assert_eq!(written, 0);
    }
}

/// The nodes' and the listener's `AudioParam` attributes, on their interface prototypes as WebIDL
/// attributes are. Each instance holds its params in slots, which the getter answers.
pub(crate) fn install_param_attributes(vm: &mut Vm, h: &mut WebHost) {
    macro_rules! attributes {
        ($($interface:literal: $($name:literal)+;)+) => {$(
            slot_attributes!(vm, h.bootstrap_root_proto($interface), $($name)+);
        )+};
    }
    attributes! {
        "GainNode": "gain";
        "OscillatorNode": "frequency" "detune";
        "AudioBufferSourceNode": "playbackRate" "detune";
        "ConstantSourceNode": "offset";
        "BiquadFilterNode": "frequency" "detune" "Q" "gain";
        "DelayNode": "delayTime";
        "StereoPannerNode": "pan";
        "PannerNode": "positionX" "positionY" "positionZ" "orientationX" "orientationY" "orientationZ";
        "DynamicsCompressorNode": "threshold" "knee" "ratio" "attack" "release";
        "AudioListener": "positionX" "positionY" "positionZ" "forwardX" "forwardY" "forwardZ" "upX" "upY" "upZ";
    }
}
