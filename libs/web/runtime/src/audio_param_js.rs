//! `AudioParam`: the value and the seven automation methods, validated as W3C §1.6 asks and
//! sent to the context's graph; plus the typed-array helpers the WebAudio bindings share.

use crate::audio_host::{audio, audio_err};
use crate::audio_nodes_js::Kind;
use crate::js_host::{accessor, arg, method, with_host, WebHost};
use crate::messaging_js::{define_interface, illegal};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::object::TypedArrayKind;
use makepad_js::{JsContext, JsValue, ObjId, ObjectKind};
use makepad_web_audio::{AudioError, AutomationRate, GraphCommand, NodeId, ParamEvent, ParamIndex};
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
        Kind::Biquad => vec![d("frequency", 350.0, 0.0, nyq), d("detune", 0.0, -153_600.0, 153_600.0), d("Q", 1.0, -M, M), d("gain", 0.0, -M, M)],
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
    let proto = h.protos["AudioParam"];
    JsValue::from_obj(vm.alloc_object(Some(proto), ObjectKind::Host { class_id, data_id: id, internal: vec![] }))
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

/// Sets a param's value as script's `param.value = v` does (also used by node options).
pub(crate) fn set_param_value(vm: &mut Vm, h: &mut WebHost, param: JsValue, v: f64) -> JsResult<()> {
    let Some(id) = param_id(vm, h, param) else { return Ok(()) };
    let v = v as f32;
    let p = audio(h).params.get_mut(&id).unwrap();
    p.value = v.clamp(p.desc.min, p.desc.max);
    send(vm, h, id, |t| set_value_cmd(t, v))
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

fn finite(cx: &mut JsContext, v: JsValue, what: &str) -> JsResult<f64> {
    let n = cx.to_number(v)?;
    if n.is_finite() { Ok(n) } else { Err(cx.vm.type_error(&format!("{what} must be finite"))) }
}

fn time_arg(cx: &mut JsContext, v: JsValue) -> JsResult<f64> {
    let t = finite(cx, v, "time")?;
    if t < 0.0 { return Err(cx.vm.range_error("time must not be negative")); }
    Ok(t)
}

fn this_param(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| param_id(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation")))
}

fn schedule(cx: &mut JsContext, t: JsValue, event: ParamEvent) -> JsResult<JsValue> {
    let id = this_param(cx, t)?;
    with_host(cx, |vm, h| {
        if let ParamEvent::SetValue { value, time } = &event {
            let now = h.sub.audio.ctxs.get(&h.sub.audio.params[&id].ctx).map_or(0.0, |c| c.current_time());
            if *time <= now { audio(h).params.get_mut(&id).unwrap().value = *value; }
        }
        send(vm, h, id, |tg| schedule_cmd(tg, event))?;
        Ok(t)
    })
}

/// A `sequence<float>` or any typed array as `f32`s.
pub(crate) fn f32s(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<f32>> {
    if let Some(o) = v.as_obj() {
        if let ObjectKind::TypedArray { kind, len, .. } = cx.vm.heap.obj(o).kind {
            let bytes = cx.vm.as_bytes_view(v).unwrap_or(&[]);
            let size = kind.elem_size();
            return Ok((0..len.min(bytes.len() / size)).map(|i| {
                let b = &bytes[i * size..(i + 1) * size];
                match kind {
                    TypedArrayKind::Float32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    TypedArrayKind::Float64 => f64::from_le_bytes(b.try_into().unwrap()) as f32,
                    TypedArrayKind::Uint8 | TypedArrayKind::Uint8Clamped => b[0] as f32,
                    TypedArrayKind::Int8 => b[0] as i8 as f32,
                    TypedArrayKind::Int16 => i16::from_le_bytes([b[0], b[1]]) as f32,
                    TypedArrayKind::Uint16 => u16::from_le_bytes([b[0], b[1]]) as f32,
                    TypedArrayKind::Int32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32,
                    TypedArrayKind::Uint32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32,
                    _ => 0.0,
                }
            }).collect());
        }
        let len = cx.get_named(v, "length")?;
        let len = cx.to_number(len)?;
        if len.is_finite() && len >= 0.0 {
            let mut out = Vec::with_capacity((len as usize).min(1 << 20));
            for i in 0..len as usize {
                let e = cx.get_index(v, i)?;
                out.push(cx.to_number(e)? as f32);
            }
            return Ok(out);
        }
    }
    Err(cx.vm.type_error("expected an array of numbers"))
}

/// Writes `src` into the typed array `dst` (as many elements as both hold): `Float32Array`
/// takes floats, `Uint8Array` takes bytes. Answers the elements written.
pub(crate) fn write_typed(vm: &mut Vm, dst: JsValue, f: &[f32], b: &[u8]) -> usize {
    let Some(o) = dst.as_obj() else { return 0 };
    let ObjectKind::TypedArray { kind, buffer, byte_offset, len } = vm.heap.obj(o).kind else { return 0 };
    let ObjectKind::ArrayBuffer { data, detached: false } = &mut vm.heap.obj_mut(buffer).kind else { return 0 };
    match kind {
        TypedArrayKind::Float32 => {
            let n = len.min(f.len()).min(data.len().saturating_sub(byte_offset) / 4);
            for (i, v) in f[..n].iter().enumerate() { data[byte_offset + i * 4..byte_offset + i * 4 + 4].copy_from_slice(&v.to_le_bytes()); }
            n
        }
        TypedArrayKind::Uint8 | TypedArrayKind::Uint8Clamped => {
            let n = len.min(b.len()).min(data.len().saturating_sub(byte_offset));
            data[byte_offset..byte_offset + n].copy_from_slice(&b[..n]);
            n
        }
        _ => 0,
    }
}

/// The `Float32Array` `v` as `(buffer, byte offset, length)`.
pub(crate) fn f32_view(vm: &Vm, v: JsValue) -> Option<(ObjId, usize, usize)> {
    match vm.heap.obj(v.as_obj()?).kind {
        ObjectKind::TypedArray { kind: TypedArrayKind::Float32, buffer, byte_offset, len } => Some((buffer, byte_offset, len)),
        _ => None,
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "AudioParam", "", illegal);
    accessor(vm, proto, "value", Some(|cx, t, _| {
        let id = this_param(cx, t)?;
        with_host(cx, |_, h| Ok(JsValue::number(f64::from(value_of(h, id)))))
    }), Some(|cx, t, a| {
        let v = finite(cx, arg(a, 0), "value")?;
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
        with_host(cx, |vm, h| {
            let p = audio(h).params.get_mut(&id).unwrap();
            if p.desc.fixed && (rate == AutomationRate::KRate) != p.k_rate {
                return Err(h.dom_exception(vm, "InvalidStateError", "this AudioParam's automationRate is fixed"));
            }
            p.k_rate = rate == AutomationRate::KRate;
            if let ParamTarget::Node(node, param) = p.target { send(vm, h, id, |_| GraphCommand::ParamSetRate { node, param, rate })?; }
            Ok(JsValue::UNDEFINED)
        })
    }));
    method(vm, proto, "setValueAtTime", 2, |cx, t, a| {
        let value = finite(cx, arg(a, 0), "value")? as f32;
        let time = time_arg(cx, arg(a, 1))?;
        schedule(cx, t, ParamEvent::SetValue { value, time })
    });
    method(vm, proto, "linearRampToValueAtTime", 2, |cx, t, a| {
        let value = finite(cx, arg(a, 0), "value")? as f32;
        let end_time = time_arg(cx, arg(a, 1))?;
        schedule(cx, t, ParamEvent::LinearRamp { value, end_time })
    });
    method(vm, proto, "exponentialRampToValueAtTime", 2, |cx, t, a| {
        let value = finite(cx, arg(a, 0), "value")? as f32;
        let end_time = time_arg(cx, arg(a, 1))?;
        if value == 0.0 { return Err(cx.vm.range_error("exponentialRampToValueAtTime value must not be 0")); }
        schedule(cx, t, ParamEvent::ExponentialRamp { value, end_time })
    });
    method(vm, proto, "setTargetAtTime", 3, |cx, t, a| {
        let target = finite(cx, arg(a, 0), "target")? as f32;
        let start_time = time_arg(cx, arg(a, 1))?;
        let time_constant = finite(cx, arg(a, 2), "timeConstant")?;
        if time_constant < 0.0 { return Err(cx.vm.range_error("timeConstant must not be negative")); }
        schedule(cx, t, ParamEvent::SetTarget { target, start_time, time_constant })
    });
    method(vm, proto, "setValueCurveAtTime", 3, |cx, t, a| {
        let values = f32s(cx, arg(a, 0))?;
        let start_time = time_arg(cx, arg(a, 1))?;
        let duration = finite(cx, arg(a, 2), "duration")?;
        if duration <= 0.0 { return Err(cx.vm.range_error("duration must be positive")); }
        if values.len() < 2 || values.iter().any(|v| !v.is_finite()) {
            return with_host(cx, |vm, h| Err(audio_err(vm, h, AudioError::InvalidState("the curve needs at least 2 finite values".into()))));
        }
        let values: Arc<[f32]> = values.into();
        schedule(cx, t, ParamEvent::SetValueCurve { values, start_time, duration })
    });
    method(vm, proto, "cancelScheduledValues", 1, |cx, t, a| {
        let cancel_time = time_arg(cx, arg(a, 0))?;
        let id = this_param(cx, t)?;
        with_host(cx, |vm, h| {
            send(vm, h, id, |tg| match tg {
                ParamTarget::Node(node, param) => GraphCommand::ParamCancel { node, param, cancel_time },
                ParamTarget::Listener(param) => GraphCommand::ListenerParamCancel { param, cancel_time },
            })?;
            Ok(t)
        })
    });
    method(vm, proto, "cancelAndHoldAtTime", 1, |cx, t, a| {
        let cancel_time = time_arg(cx, arg(a, 0))?;
        let id = this_param(cx, t)?;
        with_host(cx, |vm, h| {
            send(vm, h, id, |tg| match tg {
                ParamTarget::Node(node, param) => GraphCommand::ParamCancelAndHold { node, param, cancel_time },
                ParamTarget::Listener(param) => GraphCommand::ListenerParamCancelAndHold { param, cancel_time },
            })?;
            Ok(t)
        })
    });
}
