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
mod output;
mod script_processor;
mod streams;
mod worklet_glue;
pub(crate) use worklet_glue::pump_offline;
pub(crate) use output::{deliver_sink, Sink};
pub(crate) use script_processor::deliver as deliver_audio_process;

pub(crate) use buffer::{buf_id as buffer_id, is_buffer, new_buffer, snapshot, wrap_buffer};
use buffer::{make_buffer, make_wave, wave_seq};
#[cfg(feature = "rtc")]
pub(crate) use streams::new_stream_from_tracks;
pub(crate) use streams::{clone_track, new_stream};

use crate::audio_host::{
    audio, audio_err, ctx_id, new_target, origin_allowed, set_extra, buffer_limit, BufRec, Classes, Ctx, Decode, Engine,
    Mirror, Note, Owner, Render, StreamRec, TrackRec, WebAudioHost, set_slot, slot_attributes,
};
use crate::audio_nodes_js::{create_node, wrap_node, Kind};
use crate::audio_param_js::{f32_view, idl_seq, new_param, set_param_value, write_typed, write_typed_at, ParamTarget, LISTENER};
use crate::events_js::{event_handlers, idl};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, idl_num, method, own, host_parts, with_host, WebHost};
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

/// The context behind `t`, closed first if its document stopped being fully active.
fn this_ctx(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    let (vm, h) = host_parts(cx)?;
    let id = ctx_id(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation"))?;
    if !h.is_active_doc(h.sub.audio.ctxs[&id].doc) { audio(h).close_ctx(id); }
    Ok(id)
}

fn with_ctx<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Vm, &mut WebHost, u64) -> JsResult<R>) -> JsResult<R> {
    let id = this_ctx(cx, t)?;
    with_host(cx, |vm, h| f(vm, h, id))
}

/// A promise already rejected with `DOMException` `name`.
fn rejected(cx: &mut JsContext, name: &str, msg: &str) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let e = with_host(cx, |vm, h| Ok(h.dom_exception(vm, name, msg)))?;
    cap.settle(cx, Err(e))
}

fn opt_num(cx: &mut JsContext, opts: JsValue, name: &str) -> JsResult<Option<f64>> {
    if !opts.is_object() { return Ok(None); }
    let v = cx.get_named(opts, name)?;
    if v.is_undefined() { Ok(None) } else { Ok(Some(cx.to_number(v)?)) }
}

/// The document a context constructor runs for: its realm's (a frame's constructor), else the
/// calling script's. A document that is not fully active makes no audio.
fn context_doc(vm: &mut Vm, h: &mut WebHost) -> JsResult<makepad_web_dom::NodeId> {
    let doc = crate::frames_nav::realm_doc(vm, h).or_else(|| crate::frames_nav::caller_doc(vm, h)).unwrap_or(h.page.doc);
    if !h.is_active_doc(doc) { return Err(h.dom_exception(vm, "InvalidStateError", "the document is not fully active")); }
    Ok(doc)
}

/// The context record, its wrapper, `destination` and `listener`.
fn make_ctx(vm: &mut Vm, h: &mut WebHost, proto: ObjId, engine: Engine, sample_rate: f32, quantum: usize, doc: makepad_web_dom::NodeId) -> u64 {
    // The destination renders the offline context's channels, a realtime one's stereo.
    let dest_channels = match &engine { Engine::Offline { eng, .. } => eng.number_of_channels(), Engine::Live { .. } => 2 };
    let (tid, obj) = new_target(vm, h, proto, Owner::Ctx);
    vm.temp_roots.push(JsValue::from_obj(obj));
    let state = AudioContextState::Suspended;
    let time_offset = h.sub.wiz.perf.origin_offset(vm.current_realm());
    audio(h).ctxs.insert(tid, Ctx { obj, engine, sample_rate, state, user_suspended: false, interrupted: false, resumes: Vec::new(), nodes: HashMap::new(), doc, quantum, time_offset });
    let dproto = h.proto(vm, "AudioDestinationNode");
    let dest = wrap_node(vm, h, tid, Kind::Destination, NodeId::DESTINATION, dproto, (1, 1), 0.0, Mirror::default());
    if let Some(n) = audio(h).nodes.values_mut().find(|n| n.obj == dest) { n.channels.0 = dest_channels; }
    set_slot(vm, h, obj, "destination", JsValue::from_obj(dest));
    let listener = vm.alloc_host_object(Some(h.proto(vm, "AudioListener")), classes(h).listener, tid, vec![]);
    set_slot(vm, h, obj, "listener", JsValue::from_obj(listener));
    for (i, d) in LISTENER.into_iter().enumerate() {
        let p = new_param(vm, h, tid, ParamTarget::Listener(i as u8), d);
        set_slot(vm, h, listener, d.name, p);
    }
    vm.temp_roots.pop();
    tid
}

/// `renderSizeHint` as WebIDL converts it: a category name or an `unsigned long` of frames.
#[derive(Clone, Copy)]
enum SizeHint { Default, Frames(u32) }

fn size_hint(cx: &mut JsContext, o: JsValue) -> JsResult<SizeHint> {
    let v = cx.get_named(o, "renderSizeHint")?;
    if v.is_undefined() { return Ok(SizeHint::Default); }
    if v.is_number() { return Ok(SizeHint::Frames(cx.to_uint32(v)?)); }
    let s = cx.to_string(v)?;
    if !["default", "hardware"].contains(&&*s) { return Err(cx.vm.type_error(&format!("'{s}' is not a valid renderSizeHint"))); }
    Ok(SizeHint::Default)
}

/// The render quantum for a hint: 1 frame up to 6 seconds of audio at `sample_rate`.
fn render_quantum(vm: &mut Vm, h: &WebHost, hint: SizeHint, sample_rate: f64) -> JsResult<usize> {
    let SizeHint::Frames(frames) = hint else { return Ok(128) };
    if frames == 0 || f64::from(frames) > (6.0 * sample_rate).floor() {
        return Err(h.dom_exception(vm, "NotSupportedError", &format!("renderSizeHint {frames} is out of range")));
    }
    Ok(frames as usize)
}

/// `AudioContextOptions` (WebIDL): a non-dictionary, an unknown `latencyHint` category, or a
/// non-finite number is a `TypeError`; a `sampleRate` outside [3000, 768000] is `NotSupportedError`.
fn context_options(cx: &mut JsContext, o: JsValue) -> JsResult<(Option<f64>, SizeHint, Option<Sink>)> {
    if o.is_nullish() { return Ok((None, SizeHint::Default, None)); }
    if !o.is_object() { return Err(cx.vm.type_error("AudioContextOptions must be an object")); }
    let hint = cx.get_named(o, "latencyHint")?;
    if hint.is_number() {
        idl_num(cx, hint, false, "latencyHint")?;
    } else if !hint.is_undefined() {
        let s = cx.to_string(hint)?;
        if !["balanced", "interactive", "playback"].contains(&&*s) { return Err(cx.vm.type_error(&format!("'{s}' is not a valid latencyHint"))); }
    }
    let size = size_hint(cx, o)?;
    let sr = cx.get_named(o, "sampleRate")?;
    let sr = if sr.is_undefined() { None } else {
        let sr = idl_num(cx, sr, true, "sampleRate")?;
        if !(3000.0..=768_000.0).contains(&sr) {
            return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", &format!("sampleRate {sr} is outside [3000, 768000]"))));
        }
        Some(sr)
    };
    let sink = cx.get_named(o, "sinkId")?;
    let sink = if sink.is_undefined() { None } else { Some(output::sink_value(cx, sink)?) };
    Ok((sr, size, sink))
}

fn audio_context_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "AudioContext")?;
    let (sr, size, sink) = context_options(cx, arg(a, 0))?;
    let obj = with_host(cx, |vm, h| {
        let doc = context_doc(vm, h)?;
        if !origin_allowed(vm, h) { return Err(h.dom_exception(vm, "NotAllowedError", "WebAudio is not enabled for this origin")); }
        let limit = h.config.audio_limits.max_contexts_per_origin;
        if h.sub.audio.ctxs.values().filter(|c| !c.closed() && !c.is_offline()).count() >= limit {
            return Err(audio_err(vm, h, AudioError::QuotaExceeded(format!("at most {limit} AudioContexts per document"))));
        }
        let sr = sr.unwrap_or(48_000.0);
        let quantum = render_quantum(vm, h, size, sr)?;
        let sr = sr as f32;
        let engine = WebAudioHost::new_live(h, sr, quantum).map_err(|e| audio_err(vm, h, e))?;
        let tid = make_ctx(vm, h, proto, engine, sr, quantum, doc);
        output::init_live(vm, h, tid);
        match &sink {
            // The context is made all the same; `error` tells of the device there is not.
            Some(Sink::Unknown) => { let a = audio(h); a.notes.push_back(Note::Event(a.ctxs[&tid].obj, "error")); }
            Some(sink) => output::apply_sink(vm, h, tid, sink),
            None => {}
        }
        if h.sub.audio.may_autoplay(h.config.audio_autoplay) {
            // W3C: the context is "suspended" until a later task reports it running.
            let a = audio(h);
            let c = a.ctxs.get_mut(&tid).unwrap();
            if let Engine::Live { io: Some(io), .. } = &mut c.engine {
                io.set_running(true);
                a.notes.push_back(Note::Started(c.obj, tid));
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
    let Engine::Live { io: Some(io), .. } = &mut c.engine else { return false };
    io.set_running(true);
    (c.state, c.user_suspended, c.interrupted) = (AudioContextState::Running, false, false);
    a.notes.push_back(Note::Event(c.obj, "statechange"));
    true
}

fn offline_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "OfflineAudioContext")?;
    // WebIDL overloads by argument count: (OfflineAudioContextOptions) or (channels, length, rate).
    let (ch, len, sr, size) = match a.len() {
        1 => {
            let o = a[0];
            if !o.is_object() { return Err(cx.vm.type_error("OfflineAudioContext needs an OfflineAudioContextOptions dictionary")); }
            let len = cx.get_named(o, "length")?;
            // A null length (incremental rendering) renders one render quantum per startRendering().
            let len = if len.is_nullish() { None } else { Some(f64::from(cx.to_uint32(len)?)) };
            let ch = cx.get_named(o, "numberOfChannels")?;
            let ch = if ch.is_undefined() { 1.0 } else { f64::from(cx.to_uint32(ch)?) };
            let size = size_hint(cx, o)?;
            let sr = cx.get_named(o, "sampleRate")?;
            if sr.is_undefined() { return Err(cx.vm.type_error("OfflineAudioContextOptions needs a sampleRate")); }
            (ch, len, idl_num(cx, sr, true, "sampleRate")?, size)
        }
        n if n >= 3 => {
            let ch = f64::from(cx.to_uint32(a[0])?);
            let len = f64::from(cx.to_uint32(a[1])?);
            (ch, Some(len), idl_num(cx, a[2], true, "sampleRate")?, SizeHint::Default)
        }
        _ => return Err(cx.vm.type_error("OfflineAudioContext takes an options dictionary or (numberOfChannels, length, sampleRate)")),
    };
    let len_attr = len.map_or(JsValue::NULL, JsValue::number);
    let obj = with_host(cx, |vm, h| {
        let doc = context_doc(vm, h)?;
        if !origin_allowed(vm, h) { return Err(h.dom_exception(vm, "NotAllowedError", "WebAudio is not enabled for this origin")); }
        let policy = crate::audio_host::engine_policy(h.config.web_audio_policy);
        if policy == makepad_web_audio::WebAudioPolicy::Disabled {
            return Err(h.dom_exception(vm, "NotSupportedError", "WebAudio is disabled by runtime opt-in policy"));
        }
        let mut limits = h.config.audio_limits;
        limits.max_decoded_buffer_bytes = buffer_limit(&h.config);
        let eng = match len {
            Some(len) => OfflineRenderEngine::new(ch as usize, len as usize, sr as f32, limits),
            None => OfflineRenderEngine::new_unbounded(ch as usize, sr as f32, limits),
        };
        let mut eng = eng.map_err(|e| audio_err(vm, h, e))?;
        let quantum = render_quantum(vm, h, size, sr)?;
        eng.set_quantum(quantum);
        let tid = make_ctx(vm, h, proto, Engine::Offline { eng, renders: Default::default(), suspends: Vec::new() }, sr as f32, quantum, doc);
        set_slot(vm, h, h.sub.audio.ctxs[&tid].obj, "length", len_attr);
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
    slot_attributes!(vm, base, "destination" "listener");
    accessor(vm, base, "sampleRate", Some(|cx, t, _| with_ctx(cx, t, |_, h, id| Ok(JsValue::number(f64::from(h.sub.audio.ctxs[&id].sample_rate))))), None);
    accessor(vm, base, "renderQuantumSize", Some(|cx, t, _| with_ctx(cx, t, |_, h, id| Ok(JsValue::number(h.sub.audio.ctxs[&id].quantum as f64)))), None);
    accessor(vm, base, "currentTime", Some(|cx, t, _| with_ctx(cx, t, |_, h, id| Ok(JsValue::number(h.sub.audio.ctxs[&id].current_time())))), None);
    accessor(vm, base, "state", Some(|cx, t, _| {
        let s = with_ctx(cx, t, |_, h, id| Ok(h.sub.audio.ctxs[&id].state_str()))?;
        Ok(cx.vm.new_string(s))
    }), None);
    event_handlers!(vm, base; "statechange");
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
    method(vm, base, "createScriptProcessor", 0, script_processor::create);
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
    method(vm, base, "decodeAudioData", 1, |cx, t, a| Capability::catch(cx, |cx| decode_audio_data(cx, t, a)));

    let ac = define_interface(vm, h, "AudioContext", "BaseAudioContext", audio_context_ctor);
    accessor(vm, ac, "baseLatency", Some(|cx, t, _| with_ctx(cx, t, |_, h, id| {
        let c = &h.sub.audio.ctxs[&id];
        Ok(JsValue::number(c.quantum as f64 / f64::from(c.sample_rate)))
    })), None);
    accessor(vm, ac, "outputLatency", Some(|cx, t, _| { this_ctx(cx, t)?; Ok(JsValue::number(0.02)) }), None);
    method(vm, ac, "createMediaElementSource", 1, |cx, t, a| factory(cx, t, a, Kind::ElementSource, &["mediaElement"]));
    method(vm, ac, "createMediaStreamSource", 1, |cx, t, a| factory(cx, t, a, Kind::StreamSource, &["mediaStream"]));
    method(vm, ac, "createMediaStreamTrackSource", 1, |cx, t, a| factory(cx, t, a, Kind::TrackSource, &["mediaStreamTrack"]));
    method(vm, ac, "createMediaStreamDestination", 0, |cx, t, a| factory(cx, t, a, Kind::StreamDestination, &[]));
    method(vm, ac, "getOutputTimestamp", 0, |cx, t, _| {
        let (now, performance) = with_ctx(cx, t, |_, h, id| {
            let c = &h.sub.audio.ctxs[&id];
            Ok((c.current_time(), (h.clock.coarsened_now() - c.time_offset).max(0.0)))
        })?;
        let o = cx.vm.new_object();
        field(cx.vm, o, "contextTime", JsValue::number(now));
        field(cx.vm, o, "performanceTime", JsValue::number(performance));
        Ok(JsValue::from_obj(o))
    });
    method(vm, ac, "resume", 0, |cx, t, a| Capability::catch(cx, |cx| resume_live(cx, t, a)));
    method(vm, ac, "suspend", 0, |cx, t, a| Capability::catch(cx, |cx| suspend_live(cx, t, a)));
    method(vm, ac, "close", 0, |cx, t, a| Capability::catch(cx, |cx| close(cx, t, a)));
    event_handlers!(vm, ac, |cx: &mut JsContext, t, kind, set| {
        this_ctx(cx, t)?;
        idl(cx, t, kind, set)
    }; "error", "sinkchange");
    output::install_context_attributes(vm, ac);
    method(vm, ac, "setSinkId", 1, |cx, t, a| Capability::catch(cx, |cx| output::set_sink_id(cx, t, a)));

    let oc = define_interface(vm, h, "OfflineAudioContext", "BaseAudioContext", offline_ctor);
    slot_attributes!(vm, oc, "length");
    event_handlers!(vm, oc; "complete");
    method(vm, oc, "close", 0, |cx, t, a| Capability::catch(cx, |cx| close(cx, t, a)));
    method(vm, oc, "startRendering", 0, |cx, t, a| Capability::catch(cx, |cx| start_rendering(cx, t, a)));
    method(vm, oc, "resume", 0, |cx, t, a| Capability::catch(cx, |cx| resume_offline(cx, t, a)));
    method(vm, oc, "suspend", 1, |cx, t, a| Capability::catch(cx, |cx| suspend_offline(cx, t, a)));
}

fn resume_live(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, t)?;
    let cap = Capability::new(cx)?;
    let ready = with_host(cx, |vm, h| {
        let c = &h.sub.audio.ctxs[&id];
        if c.closed() { return Err(h.dom_exception(vm, "InvalidStateError", "the AudioContext is closed")); }
        if c.state == AudioContextState::Running { return Ok(true); }
        if h.playback_barred(c.doc) {
            // A frame out of sight cannot start: the context waits, interrupted, for it to be shown.
            let a = audio(h);
            let c = a.ctxs.get_mut(&id).unwrap();
            if !std::mem::replace(&mut c.interrupted, true) {
                a.notes.push_back(Note::Event(c.obj, "statechange"));
            }
            return Err(h.dom_exception(vm, "InvalidStateError", "the AudioContext's frame is not visible"));
        }
        if h.sub.audio.may_autoplay(h.config.audio_autoplay) && start_live(h, id) { return Ok(true); }
        // Held until a user gesture (autoplay gating).
        audio(h).ctxs.get_mut(&id).unwrap().resumes.push(cap);
        Ok(false)
    });
    match ready {
        Ok(false) => Ok(cap.value()),
        result => cap.settle(cx, result.map(|_| JsValue::UNDEFINED)),
    }
}

fn suspend_live(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, t)?;
    Capability::run(cx, |cx| {
        let (vm, h) = host_parts(cx)?;
        let a = audio(h);
        let c = a.ctxs.get_mut(&id).unwrap();
        if c.closed() { return Err(h.dom_exception(vm, "InvalidStateError", "the AudioContext is closed")); }
        if let Engine::Live { io: Some(io), .. } = &mut c.engine { io.set_running(false); }
        c.user_suspended = true;
        if std::mem::take(&mut c.interrupted) { a.notes.push_back(Note::Event(c.obj, "statechange")); }
        if c.state == AudioContextState::Running {
            c.state = AudioContextState::Suspended;
            a.notes.push_back(Note::Event(c.obj, "statechange"));
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn start_rendering(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, t)?;
    let chunk = if arg(a, 0).is_undefined() { None } else { Some(cx.to_uint32(a[0])? as usize) };
    Capability::start(cx, |cx, cap| {
        let (vm, h) = host_parts(cx)?;
        if !h.is_active_doc(h.sub.audio.ctxs[&id].doc) {
            return Err(h.dom_exception(vm, "InvalidStateError", "the document is not fully active"));
        }
        let c = &h.sub.audio.ctxs[&id];
        let Engine::Offline { eng, renders, .. } = &c.engine else { return Err(vm.type_error("Illegal invocation")) };
        let first = eng.current_frame() == 0 && renders.is_empty();
        let whole = chunk.is_none() && first && eng.length().is_some();
        // Reserve the entire result before the engine allocates it, including queued
        // chunks. Only the last chunk of a finite render can end inside a quantum.
        let start = renders.back().map_or(eng.current_frame() as usize, |r| r.end);
        let remaining = eng.length().map(|n| n.saturating_sub(start));
        let frames = chunk.map_or_else(|| remaining.unwrap_or(c.quantum), |n| n.div_ceil(c.quantum).saturating_mul(c.quantum));
        let frames = frames.min(remaining.unwrap_or(usize::MAX));
        let bytes = frames.saturating_mul(eng.number_of_channels() * 4);
        let max = buffer_limit(&h.config);
        let a = audio(h);
        if !a.ctxs[&id].closed() && bytes > a.available_bytes(max, bytes) {
            return Err(audio_err(vm, h, AudioError::QuotaExceeded(format!("AudioBuffers exceed {max} bytes"))));
        }
        let c = a.ctxs.get_mut(&id).unwrap();
        let obj = c.obj;
        let Engine::Offline { eng, renders, .. } = &mut c.engine else { unreachable!() };
        if let Err(e) = eng.queue_render(chunk) { return Err(audio_err(vm, h, e)); }
        a.buffer_bytes += bytes;
        vm.heap.note_alloc(bytes);
        renders.push_back(Render { cap, whole, end: start.saturating_add(frames), bytes });
        if eng.state() == AudioContextState::Running && c.state != AudioContextState::Running {
            c.state = AudioContextState::Running;
            a.notes.push_back(Note::Event(obj, "statechange"));
        }
        Ok(())
    })
}

fn resume_offline(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, t)?;
    Capability::run(cx, |cx| {
        let (vm, h) = host_parts(cx)?;
        let a = audio(h);
        let c = a.ctxs.get_mut(&id).unwrap();
        let Engine::Offline { eng, .. } = &mut c.engine else { return Err(vm.type_error("Illegal invocation")) };
        if let Err(e) = eng.resume() { return Err(audio_err(vm, h, e)); }
        if c.state != AudioContextState::Running {
            c.state = AudioContextState::Running;
            a.notes.push_back(Note::Event(c.obj, "statechange"));
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn suspend_offline(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, t)?;
    let when = cx.to_number(arg(a, 0))?;
    Capability::start(cx, |cx, cap| {
        let (vm, h) = host_parts(cx)?;
        let c = audio(h).ctxs.get_mut(&id).unwrap();
        let Engine::Offline { eng, suspends, .. } = &mut c.engine else { return Err(vm.type_error("Illegal invocation")) };
        let frame = match eng.add_suspend(when) {
            Ok(frame) => frame,
            Err(e) => return Err(audio_err(vm, h, e)),
        };
        suspends.push((frame, cap));
        Ok(())
    })
}

/// `close()` of either context. A realtime context closes once; so does an offline one.
fn close(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, t)?;
    Capability::run(cx, |cx| {
        let (vm, h) = host_parts(cx)?;
        if h.sub.audio.ctxs[&id].closed() { return Err(h.dom_exception(vm, "InvalidStateError", "the AudioContext is already closed")); }
        audio(h).close_ctx(id);
        Ok(JsValue::UNDEFINED)
    })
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
        if let Some(e) = err {
            let then = cx.get_named(p, "then")?;
            cx.call(then, p, &[JsValue::UNDEFINED, JsValue::from_obj(e)])?;
        }
        Ok(p)
    };
    if crate::js_host::buffer_or_shared_placeholder(cx.vm, obj).is_none() {
        return refuse(cx, "the ArrayBuffer is detached");
    }
    let Some(bytes) = cx.vm.take_transferable_array_buffer(obj) else {
        return refuse(cx, "the ArrayBuffer cannot be detached");
    };
    if !with_host(cx, |_, h| Ok(h.is_active_doc(h.sub.audio.ctxs[&id].doc)))? {
        return rejected(cx, "InvalidStateError", "the document is not fully active");
    }
    let cap = Capability::new(cx)?;
    with_host(cx, |_, h| {
        let job = h.fresh_id();
        let a = &mut h.sub.audio;
        let sr = a.ctxs[&id].sample_rate;
        a.decodes.insert(job, Decode { cap, ok, err });
        a.submit_decode(&h.config, job, bytes, sr);
        Ok(())
    })?;
    Ok(cap.value())
}

/// Installs the WebAudio interfaces when the policy exposes them.
pub(crate) fn install(cx: &mut JsContext) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    if h.config.web_audio_policy == WebAudioPolicy::Disabled { return Ok(()); }
    audio(h).classes = Some(Classes::register(vm));
    crate::audio_param_js::install(vm, h);
    buffer::install_buffer(vm, h);
    buffer::install_wave_listener(vm, h);
    #[cfg(not(feature = "rtc"))] // with rtc, media_devices_js installs the one MediaStream
    streams::install_streams(vm, h);
    let event = define_interface(vm, h, "OfflineAudioCompletionEvent", "Event", completion_event_ctor);
    slot_attributes!(vm, event, "renderedBuffer");
    crate::audio_nodes_js::install(vm, h);
    crate::audio_param_js::install_param_attributes(vm, h);
    script_processor::install(vm, h);
    output::install(vm, h);
    install_contexts(vm, h);
    worklet_glue::install_worklet(vm, h);
    // The interface objects' `length`: the required arguments of their shortest constructor.
    let length = vm.atoms.intern("length");
    for (name, required) in [
        ("OfflineAudioContext", 1), ("OfflineAudioCompletionEvent", 2), ("AudioProcessingEvent", 2), ("AudioBuffer", 1),
        ("PeriodicWave", 1), ("AnalyserNode", 1), ("AudioBufferSourceNode", 1), ("AudioWorkletNode", 2), ("BiquadFilterNode", 1),
        ("ChannelMergerNode", 1), ("ChannelSplitterNode", 1), ("ConstantSourceNode", 1), ("ConvolverNode", 1), ("DelayNode", 1),
        ("DynamicsCompressorNode", 1), ("GainNode", 1), ("IIRFilterNode", 2), ("MediaElementAudioSourceNode", 2),
        ("MediaStreamAudioDestinationNode", 1), ("MediaStreamAudioSourceNode", 2), ("MediaStreamTrackAudioSourceNode", 2), ("OscillatorNode", 1), ("PannerNode", 1),
        ("StereoPannerNode", 1), ("WaveShaperNode", 1),
    ] {
        if let Some(ctor) = own(vm, h.bootstrap_root_proto(name), "constructor").as_obj() {
            vm.define_value(ctor, length, JsValue::from_i32(required), PropFlags(PropFlags::CONFIGURABLE));
        }
    }
    worklet_glue::install_bindings(cx)
}

/// A member of an event init dictionary that must hold an `AudioBuffer`.
fn required_buffer(cx: &mut JsContext, init: JsValue, name: &str) -> JsResult<JsValue> {
    let v = cx.get_named(init, name)?;
    if !with_host(cx, |vm, h| Ok(is_buffer(vm, h, v)))? { return Err(cx.vm.type_error(&format!("{name} must be an AudioBuffer"))); }
    Ok(v)
}

/// The `Event` part of `new <subclass>(type, init)`, with the subclass's prototype.
fn construct_event(cx: &mut JsContext, a: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.vm.native_new_target;
    if target.is_undefined() { return Err(cx.vm.type_error("the constructor requires 'new'")); }
    let event = with_host(cx, |vm, h| { let proto = h.proto(vm, "Event"); Ok(own(vm, proto, "constructor")) })?;
    cx.construct(event, &[arg(a, 0), arg(a, 1)], target)
}

fn completion_event_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let init = arg(a, 1);
    if a.len() < 2 || !init.is_object() { return Err(cx.vm.type_error("OfflineAudioCompletionEvent needs a type and a renderedBuffer")); }
    let buffer = required_buffer(cx, init, "renderedBuffer")?;
    let event = construct_event(cx, a)?;
    let (vm, h) = host_parts(cx)?;
    let o = event.as_obj().ok_or_else(|| vm.type_error("Illegal invocation"))?;
    set_slot(vm, h, o, "renderedBuffer", buffer);
    Ok(event)
}
