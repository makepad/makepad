//! `BaseAudioContext`, `AudioContext`, `OfflineAudioContext`,
//! `AudioBuffer`, `PeriodicWave`, `AudioListener`, `MediaStream`, `MediaStreamTrack` and
//! `OfflineAudioCompletionEvent`, over the engine state in `audio_host.rs`.
//!
//! Exposure follows `RuntimeConfig::web_audio_policy`: `Disabled` installs none of these
//! interfaces; `PromptPerOrigin` installs them, but a context constructor throws `NotAllowedError`
//! (taking no slot) until the origin is granted; `AllowAll` allows every origin. A new realtime
//! context starts suspended until a user gesture unless `audio_autoplay` is `Allow`.

#[path = "../audio_worklet_js.rs"]
pub(crate) mod worklet;
mod buffer;
mod streams;
mod worklet_glue;
pub(crate) use worklet_glue::pump_offline;

pub(crate) use buffer::{buf_id as buffer_id, is_buffer, new_buffer, snapshot};
use buffer::{make_buffer, make_wave, wave_seq};
#[cfg(feature = "rtc")]
pub(crate) use streams::new_stream_from_tracks;
pub(crate) use streams::new_stream;

use crate::audio_host::{
    audio, audio_err, ctx_id, new_target, origin_allowed, set_extra, Chan, BufRec, Classes, Ctx, Decode, Engine,
    Mirror, Note, Owner, StreamRec, TrackRec, WebAudioHost,
};
use crate::audio_nodes_js::{create_node, wrap_node, Kind};
use crate::audio_param_js::{f32s, f32_view, idl_num, idl_seq, new_param, set_param_value, write_typed, write_typed_at, ParamTarget, LISTENER};
use crate::events_js::idl;
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, method, own, with_host, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal, new_proto};
use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId, ObjectClass, PropFlags};
use makepad_web_audio::{
    AudioBufferData, AudioContextState, AudioError, AudioSampleRing, NodeId, OfflineRenderEngine, PeriodicWaveData,
};
use makepad_web_types::WebAudioPolicy;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
#[cfg(not(feature = "rtc"))]
use std::sync::atomic::Ordering;
use std::sync::Arc;

fn classes(h: &WebHost) -> Classes { h.sub.audio.classes.expect("audio installed") }

fn this_ctx(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| ctx_id(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation")))
}

fn with_ctx<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Vm, &mut WebHost, u64) -> JsResult<R>) -> JsResult<R> {
    let id = this_ctx(cx, t)?;
    with_host(cx, |vm, h| f(vm, h, id))
}

/// A promise already rejected with `DOMException` `name`.
fn rejected(cx: &mut JsContext, name: &str, msg: &str) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let e = with_host(cx, |vm, h| Ok(h.dom_exception(vm, name, msg)))?;
    cap.settle(cx, Err(e))?;
    Ok(JsValue::from_obj(cap.promise()))
}

fn opt_num(cx: &mut JsContext, opts: JsValue, name: &str) -> JsResult<Option<f64>> {
    if !opts.is_object() { return Ok(None); }
    let v = cx.get_named(opts, name)?;
    if v.is_undefined() { Ok(None) } else { Ok(Some(cx.to_number(v)?)) }
}

/// The context record, its wrapper, `destination` and `listener`.
fn make_ctx(vm: &mut Vm, h: &mut WebHost, proto: ObjId, engine: Engine, sample_rate: f32) -> u64 {
    // The destination renders the offline context's channels, a realtime one's stereo.
    let dest_channels = match &engine { Engine::Offline { eng, .. } => eng.number_of_channels(), Engine::Live { .. } => 2 };
    let (tid, obj) = new_target(vm, h, proto, Owner::Ctx);
    vm.temp_roots.push(JsValue::from_obj(obj));
    let state = AudioContextState::Suspended;
    let doc = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
    audio(h).ctxs.insert(tid, Ctx { obj, engine, sample_rate, state, user_suspended: false, resumes: Vec::new(), nodes: HashMap::new(), doc });
    let dproto = h.protos["AudioDestinationNode"];
    let dest = wrap_node(vm, h, tid, Kind::Destination, NodeId::DESTINATION, dproto, (1, 1), 0.0, Mirror::default());
    if let Some(n) = audio(h).nodes.values_mut().find(|n| n.obj == dest) { n.channels.0 = dest_channels; }
    field(vm, obj, "destination", JsValue::from_obj(dest));
    let listener = vm.alloc_host_object(Some(h.protos["AudioListener"]), classes(h).listener, tid, vec![]);
    field(vm, obj, "listener", JsValue::from_obj(listener));
    for (i, d) in LISTENER.into_iter().enumerate() {
        let p = new_param(vm, h, tid, ParamTarget::Listener(i as u8), d);
        field(vm, listener, d.name, p);
    }
    vm.temp_roots.pop();
    tid
}

/// `AudioContextOptions` (WebIDL): a non-dictionary, an unknown `latencyHint` category, or a
/// non-finite number is a `TypeError`; a `sampleRate` outside [3000, 768000] is `NotSupportedError`.
fn context_options(cx: &mut JsContext, o: JsValue) -> JsResult<Option<f64>> {
    if o.is_nullish() { return Ok(None); }
    if !o.is_object() { return Err(cx.vm.type_error("AudioContextOptions must be an object")); }
    let hint = cx.get_named(o, "latencyHint")?;
    if hint.is_number() {
        idl_num(cx, hint, false, "latencyHint")?;
    } else if !hint.is_undefined() {
        let s = cx.to_string(hint)?;
        if !["balanced", "interactive", "playback"].contains(&&*s) { return Err(cx.vm.type_error(&format!("'{s}' is not a valid latencyHint"))); }
    }
    let sr = cx.get_named(o, "sampleRate")?;
    if sr.is_undefined() { return Ok(None); }
    let sr = idl_num(cx, sr, true, "sampleRate")?;
    if !(3000.0..=768_000.0).contains(&sr) {
        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", &format!("sampleRate {sr} is outside [3000, 768000]"))));
    }
    Ok(Some(sr))
}

fn audio_context_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "AudioContext")?;
    let sr = context_options(cx, arg(a, 0))?;
    let obj = with_host(cx, |vm, h| {
        if !origin_allowed(vm, h) { return Err(h.dom_exception(vm, "NotAllowedError", "WebAudio is not enabled for this origin")); }
        let limit = h.config.audio_limits.max_contexts_per_origin;
        if h.sub.audio.ctxs.values().filter(|c| !c.closed() && !c.is_offline()).count() >= limit {
            return Err(audio_err(vm, h, AudioError::QuotaExceeded(format!("at most {limit} AudioContexts per document"))));
        }
        let sr = sr.unwrap_or(48_000.0) as f32;
        let engine = WebAudioHost::new_live(h, sr).map_err(|e| audio_err(vm, h, e))?;
        let tid = make_ctx(vm, h, proto, engine, sr);
        if h.sub.audio.may_autoplay(h.config.audio_autoplay) {
            // W3C: the context is "suspended" until a later task reports it running.
            let a = audio(h);
            let c = &a.ctxs[&tid];
            if let Engine::Live { ctrl, .. } = &c.engine {
                if ctrl.set_running(true).is_ok() { a.notes.push_back(Note::Started(c.obj, tid)); }
            }
        }
        Ok(h.sub.audio.ctxs[&tid].obj)
    })?;
    Ok(JsValue::from_obj(obj))
}

/// Runs a realtime context and queues its `statechange`.
fn start_live(h: &mut WebHost, id: u64) -> bool {
    let a = audio(h);
    let Some(c) = a.ctxs.get_mut(&id) else { return false };
    let Engine::Live { ctrl, .. } = &c.engine else { return false };
    if ctrl.set_running(true).is_err() { return false; }
    (c.state, c.user_suspended) = (AudioContextState::Running, false);
    a.notes.push_back(Note::Event(c.obj, "statechange"));
    true
}

fn offline_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "OfflineAudioContext")?;
    // WebIDL overloads by argument count: (OfflineAudioContextOptions) or (channels, length, rate).
    let (ch, len, sr) = match a.len() {
        1 => {
            let o = a[0];
            if !o.is_object() { return Err(cx.vm.type_error("OfflineAudioContext needs an OfflineAudioContextOptions dictionary")); }
            let len = cx.get_named(o, "length")?;
            // A null length (incremental rendering) renders one render quantum per startRendering().
            let len = if len.is_nullish() { None } else { Some(f64::from(cx.to_uint32(len)?)) };
            let ch = cx.get_named(o, "numberOfChannels")?;
            let ch = if ch.is_undefined() { 1.0 } else { f64::from(cx.to_uint32(ch)?) };
            let sr = cx.get_named(o, "sampleRate")?;
            if sr.is_undefined() { return Err(cx.vm.type_error("OfflineAudioContextOptions needs a sampleRate")); }
            (ch, len, idl_num(cx, sr, true, "sampleRate")?)
        }
        n if n >= 3 => {
            let ch = f64::from(cx.to_uint32(a[0])?);
            let len = f64::from(cx.to_uint32(a[1])?);
            (ch, Some(len), idl_num(cx, a[2], true, "sampleRate")?)
        }
        _ => return Err(cx.vm.type_error("OfflineAudioContext takes an options dictionary or (numberOfChannels, length, sampleRate)")),
    };
    let (len_attr, len) = match len { Some(l) => (JsValue::number(l), l), None => (JsValue::NULL, 128.0) };
    let obj = with_host(cx, |vm, h| {
        if !origin_allowed(vm, h) { return Err(h.dom_exception(vm, "NotAllowedError", "WebAudio is not enabled for this origin")); }
        let policy = crate::audio_host::engine_policy(h.config.web_audio_policy);
        let eng = OfflineRenderEngine::new_with_policy(ch as usize, len as usize, sr as f32, h.config.audio_limits, policy)
            .map_err(|e| audio_err(vm, h, e))?;
        let tid = make_ctx(vm, h, proto, Engine::Offline { eng, render: None, suspends: Vec::new() }, sr as f32);
        field(vm, h.sub.audio.ctxs[&tid].obj, "length", len_attr);
        Ok(h.sub.audio.ctxs[&tid].obj)
    })?;
    Ok(JsValue::from_obj(obj))
}

/// `ctx.createX(a0, a1)` as `new XNode(ctx, {names[0]: a0, names[1]: a1})`.
fn factory(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: Kind, names: &[&str]) -> JsResult<JsValue> {
    let opts = if names.is_empty() { JsValue::UNDEFINED } else {
        let o = JsValue::from_obj(cx.vm.new_object());
        for (i, n) in names.iter().enumerate() {
            if !arg(a, i).is_undefined() { field(cx.vm, o.as_obj().unwrap(), n, arg(a, i)); }
        }
        o
    };
    let mark = cx.root_mark();
    cx.root(opts);
    let r = create_node(cx, t, kind, opts, None);
    cx.root_reset(mark);
    r
}

fn install_contexts(vm: &mut Vm, h: &mut WebHost) {
    let base = define_interface(vm, h, "BaseAudioContext", "EventTarget", illegal);
    accessor(vm, base, "sampleRate", Some(|cx, t, _| with_ctx(cx, t, |_, h, id| Ok(JsValue::number(f64::from(h.sub.audio.ctxs[&id].sample_rate))))), None);
    // The engine renders fixed 128-frame quanta; a renderSizeHint is not honoured yet.
    accessor(vm, base, "renderQuantumSize", Some(|cx, t, _| { this_ctx(cx, t)?; Ok(JsValue::number(128.0)) }), None);
    accessor(vm, base, "currentTime", Some(|cx, t, _| with_ctx(cx, t, |_, h, id| Ok(JsValue::number(h.sub.audio.ctxs[&id].current_time())))), None);
    accessor(vm, base, "state", Some(|cx, t, _| {
        let s = with_ctx(cx, t, |_, h, id| Ok(h.sub.audio.ctxs[&id].state))?;
        Ok(cx.vm.new_string(s.as_str()))
    }), None);
    accessor(vm, base, "onstatechange", Some(|cx, t, _| idl(cx, t, "statechange", None)), Some(|cx, t, a| idl(cx, t, "statechange", Some(arg(a, 0)))));
    method(vm, base, "createGain", 0, |cx, t, a| factory(cx, t, a, Kind::Gain, &[]));
    method(vm, base, "createOscillator", 0, |cx, t, a| factory(cx, t, a, Kind::Oscillator, &[]));
    method(vm, base, "createBufferSource", 0, |cx, t, a| factory(cx, t, a, Kind::BufferSource, &[]));
    method(vm, base, "createConstantSource", 0, |cx, t, a| factory(cx, t, a, Kind::Constant, &[]));
    method(vm, base, "createBiquadFilter", 0, |cx, t, a| factory(cx, t, a, Kind::Biquad, &[]));
    method(vm, base, "createIIRFilter", 2, |cx, t, a| factory(cx, t, a, Kind::Iir, &["feedforward", "feedback"]));
    method(vm, base, "createDelay", 0, |cx, t, a| factory(cx, t, a, Kind::Delay, &["maxDelayTime"]));
    method(vm, base, "createStereoPanner", 0, |cx, t, a| factory(cx, t, a, Kind::StereoPanner, &[]));
    method(vm, base, "createPanner", 0, |cx, t, a| factory(cx, t, a, Kind::Panner, &[]));
    method(vm, base, "createDynamicsCompressor", 0, |cx, t, a| factory(cx, t, a, Kind::Compressor, &[]));
    method(vm, base, "createWaveShaper", 0, |cx, t, a| factory(cx, t, a, Kind::WaveShaper, &[]));
    method(vm, base, "createConvolver", 0, |cx, t, a| factory(cx, t, a, Kind::Convolver, &[]));
    method(vm, base, "createChannelSplitter", 0, |cx, t, a| factory(cx, t, a, Kind::Splitter, &["numberOfOutputs"]));
    method(vm, base, "createChannelMerger", 0, |cx, t, a| factory(cx, t, a, Kind::Merger, &["numberOfInputs"]));
    method(vm, base, "createAnalyser", 0, |cx, t, a| factory(cx, t, a, Kind::Analyser, &[]));
    method(vm, base, "createBuffer", 3, |cx, t, a| {
        this_ctx(cx, t)?;
        let (ch, len, sr) = (cx.to_number(arg(a, 0))?, cx.to_number(arg(a, 1))?, idl_num(cx, arg(a, 2), true, "sampleRate")?);
        make_buffer(cx, ch, len, sr)
    });
    method(vm, base, "createPeriodicWave", 2, |cx, t, a| {
        this_ctx(cx, t)?;
        let disable = if arg(a, 2).is_object() { let v = cx.get_named(a[2], "disableNormalization")?; cx.vm.truthy(v) } else { false };
        let (real, imag) = (wave_seq(cx, arg(a, 0))?, wave_seq(cx, arg(a, 1))?);
        make_wave(cx, Some(real), Some(imag), disable)
    });
    method(vm, base, "decodeAudioData", 1, decode_audio_data);

    let ac = define_interface(vm, h, "AudioContext", "BaseAudioContext", audio_context_ctor);
    accessor(vm, ac, "baseLatency", Some(|cx, t, _| { this_ctx(cx, t)?; Ok(JsValue::number(128.0 / 48_000.0)) }), None);
    accessor(vm, ac, "outputLatency", Some(|cx, t, _| { this_ctx(cx, t)?; Ok(JsValue::number(0.02)) }), None);
    method(vm, ac, "createMediaElementSource", 1, |cx, t, a| factory(cx, t, a, Kind::ElementSource, &["mediaElement"]));
    method(vm, ac, "createMediaStreamSource", 1, |cx, t, a| factory(cx, t, a, Kind::StreamSource, &["mediaStream"]));
    method(vm, ac, "createMediaStreamDestination", 0, |cx, t, a| factory(cx, t, a, Kind::StreamDestination, &[]));
    method(vm, ac, "getOutputTimestamp", 0, |cx, t, _| {
        let now = with_ctx(cx, t, |_, h, id| Ok(h.sub.audio.ctxs[&id].current_time()))?;
        let o = cx.vm.new_object();
        field(cx.vm, o, "contextTime", JsValue::number(now));
        field(cx.vm, o, "performanceTime", JsValue::number(0.0));
        Ok(JsValue::from_obj(o))
    });
    method(vm, ac, "resume", 0, |cx, t, _| {
        let id = this_ctx(cx, t)?;
        let cap = Capability::new(cx)?;
        let res = with_host(cx, |vm, h| {
            let c = &h.sub.audio.ctxs[&id];
            if c.closed() { return Ok(Err(h.dom_exception(vm, "InvalidStateError", "the AudioContext is closed"))); }
            if c.state == AudioContextState::Running { return Ok(Ok(true)); }
            if h.sub.audio.may_autoplay(h.config.audio_autoplay) && start_live(h, id) { return Ok(Ok(true)); }
            // Held until a user gesture (autoplay gating).
            audio(h).ctxs.get_mut(&id).unwrap().resumes.push(cap);
            Ok(Ok(false))
        })?;
        match res {
            Ok(true) => { cap.settle(cx, Ok(JsValue::UNDEFINED))?; }
            Ok(false) => {}
            Err(e) => { cap.settle(cx, Err(e))?; }
        }
        Ok(JsValue::from_obj(cap.promise()))
    });
    method(vm, ac, "suspend", 0, |cx, t, _| {
        let id = this_ctx(cx, t)?;
        let cap = Capability::new(cx)?;
        let res = with_host(cx, |vm, h| {
            let a = audio(h);
            let c = a.ctxs.get_mut(&id).unwrap();
            if c.closed() { return Ok(Err(h.dom_exception(vm, "InvalidStateError", "the AudioContext is closed"))); }
            if let Engine::Live { ctrl, .. } = &c.engine { let _ = ctrl.set_running(false); }
            c.user_suspended = true;
            if c.state == AudioContextState::Running {
                c.state = AudioContextState::Suspended;
                a.notes.push_back(Note::Event(c.obj, "statechange"));
            }
            Ok(Ok(()))
        })?;
        cap.settle(cx, res.map(|_| JsValue::UNDEFINED))?;
        Ok(JsValue::from_obj(cap.promise()))
    });
    method(vm, ac, "close", 0, |cx, t, _| {
        let id = this_ctx(cx, t)?;
        let cap = Capability::new(cx)?;
        let res = with_host(cx, |vm, h| {
            let a = audio(h);
            let c = a.ctxs.get_mut(&id).unwrap();
            if c.closed() { return Ok(Err(h.dom_exception(vm, "InvalidStateError", "the AudioContext is already closed"))); }
            c.close();
            let obj = c.obj;
            for cap in c.resumes.drain(..) { a.notes.push_back(Note::Settle(cap, Err(("InvalidStateError", "the AudioContext was closed".into())))); }
            a.notes.push_back(Note::Event(obj, "statechange"));
            Ok(Ok(()))
        })?;
        cap.settle(cx, res.map(|_| JsValue::UNDEFINED))?;
        Ok(JsValue::from_obj(cap.promise()))
    });

    let oc = define_interface(vm, h, "OfflineAudioContext", "BaseAudioContext", offline_ctor);
    accessor(vm, oc, "oncomplete", Some(|cx, t, _| idl(cx, t, "complete", None)), Some(|cx, t, a| idl(cx, t, "complete", Some(arg(a, 0)))));
    method(vm, oc, "startRendering", 0, |cx, t, _| {
        let id = this_ctx(cx, t)?;
        let cap = Capability::new(cx)?;
        let err = with_host(cx, |vm, h| {
            let a = audio(h);
            let c = a.ctxs.get_mut(&id).unwrap();
            let obj = c.obj;
            let Engine::Offline { eng, render, .. } = &mut c.engine else { return Ok(Some(vm.type_error("Illegal invocation"))) };
            if let Err(e) = eng.start_rendering() { return Ok(Some(audio_err(vm, h, e))); }
            *render = Some(cap);
            c.state = AudioContextState::Running;
            a.notes.push_back(Note::Event(obj, "statechange"));
            Ok(None)
        })?;
        if let Some(e) = err { cap.settle(cx, Err(e))?; }
        Ok(JsValue::from_obj(cap.promise()))
    });
    method(vm, oc, "resume", 0, |cx, t, _| {
        let id = this_ctx(cx, t)?;
        let cap = Capability::new(cx)?;
        let res = with_host(cx, |vm, h| {
            let a = audio(h);
            let c = a.ctxs.get_mut(&id).unwrap();
            let obj = c.obj;
            let Engine::Offline { eng, .. } = &mut c.engine else { return Ok(Err(vm.type_error("Illegal invocation"))) };
            if let Err(e) = eng.resume() { return Ok(Err(audio_err(vm, h, e))); }
            if c.state != AudioContextState::Running {
                c.state = AudioContextState::Running;
                a.notes.push_back(Note::Event(obj, "statechange"));
            }
            Ok(Ok(JsValue::UNDEFINED))
        })?;
        cap.settle(cx, res)?;
        Ok(JsValue::from_obj(cap.promise()))
    });
    method(vm, oc, "suspend", 1, |cx, t, a| {
        let id = this_ctx(cx, t)?;
        let when = cx.to_number(arg(a, 0))?;
        let cap = Capability::new(cx)?;
        let err = with_host(cx, |vm, h| {
            let c = audio(h).ctxs.get_mut(&id).unwrap();
            let Engine::Offline { eng, suspends, .. } = &mut c.engine else { return Ok(Some(vm.type_error("Illegal invocation"))) };
            match eng.add_suspend(when) {
                Ok(frame) => { suspends.push((frame, cap)); Ok(None) }
                Err(e) => Ok(Some(audio_err(vm, h, e))),
            }
        })?;
        if let Some(e) = err { cap.settle(cx, Err(e))?; }
        Ok(JsValue::from_obj(cap.promise()))
    });
}

/// `decodeAudioData(audioData, successCallback?, errorCallback?)`: the bytes move to the decode
/// worker (the `ArrayBuffer` is detached); the promise and callbacks settle on a later turn.
fn decode_audio_data(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, t)?;
    let (data, ok, err) = (arg(a, 0), arg(a, 1), arg(a, 2));
    let cb = |cx: &JsContext, v: JsValue| v.as_obj().filter(|_| cx.vm.is_callable(v));
    let (ok, err) = (cb(cx, ok), cb(cx, err));
    let Some(obj) = data.as_obj().filter(|&o| cx.vm.object_class(o) == ObjectClass::ArrayBuffer) else { return Err(cx.vm.type_error("decodeAudioData needs an ArrayBuffer")) };
    // W3C: an undetachable buffer rejects with DataCloneError, and the error callback gets the
    // same DOMException (its reaction runs the callback).
    let refuse = |cx: &mut JsContext, msg: &str| -> JsResult<JsValue> {
        let p = rejected(cx, "DataCloneError", msg)?;
        let mark = cx.root_mark();
        cx.root(p);
        let r = match err {
            Some(e) => cx.get_named(p, "then").and_then(|then| cx.call(then, p, &[JsValue::UNDEFINED, JsValue::from_obj(e)])),
            None => Ok(JsValue::UNDEFINED),
        };
        cx.root_reset(mark);
        r.map(|_| p)
    };
    let Some(bytes) = crate::js_host::buffer_or_shared_placeholder(cx.vm, obj).map(<[u8]>::to_vec) else {
        return refuse(cx, "the ArrayBuffer is detached");
    };
    if !cx.vm.detach_array_buffer(obj) {
        return refuse(cx, "the ArrayBuffer cannot be detached");
    }
    let cap = Capability::new(cx)?;
    with_host(cx, |_, h| {
        let job = h.fresh_id();
        let (sr, max, wake) = (h.sub.audio.ctxs[&id].sample_rate, h.config.audio_limits.max_decoded_buffer_bytes, h.config.wake.clone());
        let a = audio(h);
        a.decodes.insert(job, Decode { cap, ok, err });
        a.submit_decode(wake, job, bytes, sr, max);
        Ok(())
    })?;
    Ok(JsValue::from_obj(cap.promise()))
}

/// Installs the WebAudio interfaces when the policy exposes them.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.web_audio_policy == WebAudioPolicy::Disabled { return; }
    let reg = |vm: &mut Vm, n| WebHost::register_dynamic_class(vm, n);
    let c = Classes {
        token: reg(vm, "AudioWrapperToken"), param: reg(vm, "AudioParam"), buffer: reg(vm, "AudioBuffer"),
        wave: reg(vm, "PeriodicWave"), listener: reg(vm, "AudioListener"),
    };
    audio(h).classes = Some(c);
    crate::audio_param_js::install(vm, h);
    buffer::install_buffer(vm, h);
    buffer::install_wave_listener(vm, h);
    #[cfg(not(feature = "rtc"))] // with rtc, media_devices_js installs the one MediaStream
    streams::install_streams(vm, h);
    define_interface(vm, h, "OfflineAudioCompletionEvent", "Event", illegal);
    crate::audio_nodes_js::install(vm, h);
    install_contexts(vm, h);
    worklet_glue::install_worklet(vm, h);
}
