//! `BaseAudioContext`, `AudioContext` (and its `webkitAudioContext` alias), `OfflineAudioContext`,
//! `AudioBuffer`, `PeriodicWave`, `AudioListener`, `MediaStream`, `MediaStreamTrack` and
//! `OfflineAudioCompletionEvent`, over the engine state in `audio_host.rs`.
//!
//! Exposure follows `RuntimeConfig::web_audio_policy`: `Disabled` installs none of these
//! interfaces; `PromptPerOrigin` installs them, but a context constructor throws `NotAllowedError`
//! (taking no slot) until the origin is granted; `AllowAll` allows every origin. A new realtime
//! context starts suspended until a user gesture unless `audio_autoplay` is `Allow`.

#[path = "audio_worklet_js.rs"]
pub(crate) mod worklet;

use crate::audio_host::{
    audio, audio_err, ctx_id, new_target, origin_allowed, set_extra, Chan, BufRec, Classes, Ctx, Decode, Engine,
    Mirror, Note, Owner, StreamRec, TrackRec, WebAudioHost,
};
use crate::audio_nodes_js::{create_node, wrap_node, Kind};
use crate::audio_param_js::{f32s, f32_view, new_param, set_param_value, write_typed, ParamTarget, LISTENER};
use crate::events_js::idl;
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, method, own, with_host, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal, new_proto};
use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_audio::{
    AudioBufferData, AudioContextState, AudioError, AudioSampleRing, NodeId, OfflineRenderEngine, PeriodicWaveData,
};
use makepad_web_types::WebAudioPolicy;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
#[cfg(not(feature = "rtc"))]
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::messaging_js::PortHub;
use crate::structured_wire::{PortId, WirePayload};
use makepad_web_audio::{worklet_thread::WorkletThread, WorkletParameter, WorkletProcessorBridge};

use makepad_web_audio::worklet_thread::OfflineWorklet;

enum WorkletOwner { Offline(OfflineWorklet<worklet::Realm>), Live(WorkletThread<Result<worklet::Realm, String>>) }
struct WorkletScope {
    owner: WorkletOwner,
    hub: Arc<PortHub>,
    registry: Arc<std::sync::Mutex<HashMap<String, Vec<WorkletParameter>>>>,
}
fn worklet_scope<'a>(c: &'a mut Ctx, hub: Arc<PortHub>, fuel: u64) -> Result<&'a mut WorkletScope, String> {
    if c.closed() { return Err("Audio context is closed".into()); }
    let rate = c.sample_rate;
    let (capacity, slot) = match &mut c.engine {
        Engine::Live { ctrl, .. } => (Some(ctrl.limits().max_commands_per_quantum), &mut ctrl.worklet_scope),
        Engine::Offline { eng, .. } => (None, &mut eng.worklet_scope),
    };
    if slot.is_none() {
        let host = hub.clone();
        let owner = if let Some(capacity) = capacity {
            WorkletOwner::Live(WorkletThread::spawn(capacity,
                move |stop| worklet::Realm::new(rate, host, fuel).map(|mut r| { r.set_abort(stop); r }),
                |realm, id, pipe| pipe.drain(|frame, inputs, outputs, params| {
                    let Ok(r) = realm else { return false };
                    let active = r.process(id, frame, inputs, outputs, params);
                    if !active { r.remove(id); }
                    active
                }),
                |realm, id| if let Ok(r) = realm { r.remove(id); },
            ).map_err(|e| e.to_string())?)
        } else {
            WorkletOwner::Offline(OfflineWorklet::new(worklet::Realm::new(rate, host, fuel)?))
        };
        *slot = Some(Box::new(WorkletScope { owner, hub, registry: Default::default() }));
    }
    slot.as_deref_mut().and_then(|s| s.downcast_mut()).ok_or_else(|| "Invalid worklet scope".into())
}

type ModuleResult = Result<(), (String, String)>;
struct WorkletCompletion<F: FnOnce(ModuleResult)>(Option<F>);
impl<F: FnOnce(ModuleResult)> WorkletCompletion<F> {
    fn finish(mut self, result: ModuleResult) { (self.0.take().unwrap())(result); }
}
impl<F: FnOnce(ModuleResult)> Drop for WorkletCompletion<F> {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() { done(Err(("AbortError".into(), "Audio worklet closed".into()))); }
    }
}
// A queued construction owns its peer until the realm has successfully adopted it.
struct PendingWorkletPort(Arc<PortHub>, Option<PortId>);
impl PendingWorkletPort {
    fn adopted(&mut self) { self.1 = None; }
    fn completion(hub: Arc<PortHub>, wake: Option<crate::WakeFn>) -> (PortId, Self) {
        let (page, worker) = hub.create_entangled_pair(wake, None);
        (page, Self(hub, Some(worker)))
    }
    fn reply(self, result: ModuleResult) {
        let text = result.err().map(|(name, message)| format!("{name}\n{message}")).unwrap_or_default();
        let payload = WirePayload { root: crate::structured_wire::WireValue::Str(text), nodes: Vec::new(), ports: Vec::new() };
        if let Some(port) = self.1 { self.0.post(port, crate::messaging_js::PortEnvelope::new(payload, String::new())); }
    }
}
impl Drop for PendingWorkletPort {
    fn drop(&mut self) { if let Some(id) = self.1 { self.0.close(id); } }
}
impl WorkletScope {
    fn load(&mut self, source: String, url: String, deps: HashMap<String, (String, String)>,
        done: impl FnOnce(ModuleResult) + Send + 'static) {
        let completion = WorkletCompletion(Some(done));
        let registry = self.registry.clone();
        let load = move |realm: Result<&mut worklet::Realm, String>| {
            let result = realm.map_err(|e| ("AbortError".to_owned(), e)).and_then(|r| {
                let defs = r.load_graph(&source, &url, |req| deps.get(req).cloned().ok_or_else(|| format!("Missing module {req}")))?;
                registry.lock().unwrap_or_else(|e| e.into_inner()).extend(defs);
                Ok(())
            });
            completion.finish(result);
        };
        match &self.owner {
            WorkletOwner::Offline(id) => { id.with(|r| load(Ok(r))); }
            WorkletOwner::Live(worker) => { worker.submit(move |r, _| load(r.as_mut().map_err(|e| e.clone()))); }
        }
    }
    fn processor(&mut self, id: u64, name: String, opts: WirePayload, port: PortId, inputs: usize,
        channels: &[usize], params: Vec<String>) -> Result<Box<dyn WorkletProcessorBridge>, String> {
        let mut pending = PendingWorkletPort(self.hub.clone(), Some(port));
        let create = move |r: &mut worklet::Realm| -> Result<(), String> {
            r.create(id, &name, opts, port)?;
            pending.adopted();
            Ok(())
        };
        match &self.owner {
            WorkletOwner::Offline(realm) => {
                realm.with(create).ok_or("Audio worklet closed")??;
                Ok(realm.processor(id, worklet::Realm::process, worklet::Realm::remove))
            }
            WorkletOwner::Live(worker) => {
                let (bridge, endpoint) = makepad_web_audio::worklet_pipeline::pipeline(inputs, channels, params, worker.thread());
                if !worker.submit(move |r, nodes| {
                    if let Ok(r) = r {
                        if !endpoint.closed() && create(r).is_ok() { nodes.push((id, endpoint)); }
                    }
                }) { return Err("Audio worklet closed".into()); }
                Ok(bridge)
            }
        }
    }
}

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
    let (tid, obj) = new_target(vm, h, proto, Owner::Ctx);
    vm.temp_roots.push(JsValue::from_obj(obj));
    let state = AudioContextState::Suspended;
    audio(h).ctxs.insert(tid, Ctx { obj, engine, sample_rate, state, user_suspended: false, resumes: Vec::new(), nodes: HashMap::new() });
    let dproto = h.protos["AudioDestinationNode"];
    let dest = wrap_node(vm, h, tid, Kind::Destination, NodeId::DESTINATION, dproto, (1, 0), 0.0, Mirror::default());
    if let Some(n) = audio(h).nodes.values_mut().find(|n| n.obj == dest) { n.channels.1 = makepad_web_audio::ChannelCountMode::Explicit; }
    field(vm, obj, "destination", JsValue::from_obj(dest));
    let listener = vm.alloc_object(Some(h.protos["AudioListener"]), ObjectKind::Host { class_id: classes(h).listener, data_id: tid, internal: vec![] });
    field(vm, obj, "listener", JsValue::from_obj(listener));
    for (i, d) in LISTENER.into_iter().enumerate() {
        let p = new_param(vm, h, tid, ParamTarget::Listener(i as u8), d);
        field(vm, listener, d.name, p);
    }
    vm.temp_roots.pop();
    tid
}

fn audio_context_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "AudioContext")?;
    let sr = opt_num(cx, arg(a, 0), "sampleRate")?;
    let obj = with_host(cx, |vm, h| {
        if !origin_allowed(h) { return Err(h.dom_exception(vm, "NotAllowedError", "WebAudio is not enabled for this origin")); }
        let limit = h.config.audio_limits.max_contexts_per_origin;
        if h.sub.audio.ctxs.values().filter(|c| !c.closed() && !c.is_offline()).count() >= limit {
            return Err(audio_err(vm, h, AudioError::QuotaExceeded(format!("at most {limit} AudioContexts per document"))));
        }
        let sr = sr.unwrap_or(48_000.0) as f32;
        let engine = WebAudioHost::new_live(h, sr).map_err(|e| audio_err(vm, h, e))?;
        let tid = make_ctx(vm, h, proto, engine, sr);
        if h.sub.audio.may_autoplay(h.config.audio_autoplay) { start_live(h, tid); }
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
    let (ch, len, sr) = if arg(a, 0).is_object() {
        let o = arg(a, 0);
        (opt_num(cx, o, "numberOfChannels")?.unwrap_or(1.0), opt_num(cx, o, "length")?, opt_num(cx, o, "sampleRate")?)
    } else {
        (cx.to_number(arg(a, 0))?, Some(cx.to_number(arg(a, 1))?), Some(cx.to_number(arg(a, 2))?))
    };
    let (Some(len), Some(sr)) = (len, sr) else { return Err(cx.vm.type_error("OfflineAudioContext needs a length and a sampleRate")) };
    let obj = with_host(cx, |vm, h| {
        if !origin_allowed(h) { return Err(h.dom_exception(vm, "NotAllowedError", "WebAudio is not enabled for this origin")); }
        let policy = crate::audio_host::engine_policy(h.config.web_audio_policy);
        let eng = OfflineRenderEngine::new_with_policy(ch as usize, len as usize, sr as f32, h.config.audio_limits, policy)
            .map_err(|e| audio_err(vm, h, e))?;
        let tid = make_ctx(vm, h, proto, Engine::Offline { eng, render: None, suspends: Vec::new() }, sr as f32);
        field(vm, h.sub.audio.ctxs[&tid].obj, "length", JsValue::number(len.floor()));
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
        let (ch, len, sr) = (cx.to_number(arg(a, 0))?, cx.to_number(arg(a, 1))?, cx.to_number(arg(a, 2))?);
        make_buffer(cx, ch, len, sr)
    });
    method(vm, base, "createPeriodicWave", 2, |cx, t, a| {
        this_ctx(cx, t)?;
        let disable = if arg(a, 2).is_object() { let v = cx.get_named(a[2], "disableNormalization")?; cx.vm.truthy(v) } else { false };
        let (real, imag) = (f32s(cx, arg(a, 0))?, f32s(cx, arg(a, 1))?);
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
    let ctor = own(vm, ac, "constructor");
    let key = vm.atoms.intern("webkitAudioContext");
    vm.define_value(vm.global, key, ctor, PropFlags::HIDDEN);
    h.frames.intrinsic_keys.push(key);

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
    let bytes = match data.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
        Some(ObjectKind::ArrayBuffer { detached: false, data: d }) => d.clone(),
        Some(ObjectKind::ArrayBuffer { .. }) => return rejected(cx, "DataCloneError", "the ArrayBuffer is detached"),
        _ => return Err(cx.vm.type_error("decodeAudioData needs an ArrayBuffer")),
    };
    if !cx.vm.detach_array_buffer(data.as_obj().unwrap()) {
        return rejected(cx, "DataCloneError", "the ArrayBuffer cannot be detached");
    }
    let cap = Capability::new(cx)?;
    with_host(cx, |_, h| {
        let job = h.fresh_id();
        let (sr, max, wake) = (h.sub.audio.ctxs[&id].sample_rate, h.config.audio_limits.max_decoded_buffer_bytes, h.config.wake.clone());
        let a = audio(h);
        a.decodes.insert(job, Decode { cap, ok, err });
        a.submit_decode(wake, job, bytes.to_vec(), sr, max);
        Ok(())
    })?;
    Ok(JsValue::from_obj(cap.promise()))
}

// ----- AudioBuffer -----

fn buf_id(vm: &Vm, h: &WebHost, v: JsValue) -> Option<u64> {
    dyn_id(vm, v, h.sub.audio.classes?.buffer).filter(|id| h.sub.audio.bufs.contains_key(id))
}

fn this_buf(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| buf_id(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation")))
}

/// The wrapper of a new `AudioBuffer` holding `data` (counted against the buffer quota).
pub(crate) fn new_buffer(vm: &mut Vm, h: &mut WebHost, data: AudioBufferData) -> JsValue {
    let id = h.fresh_id();
    let chans = (0..data.number_of_channels()).map(|c| Chan::Rust(data.channel_data(c).map(<[f32]>::to_vec).unwrap_or_default())).collect();
    let bytes = data.byte_size();
    let a = audio(h);
    a.buffer_bytes += bytes;
    a.bufs.insert(id, BufRec { sample_rate: data.sample_rate(), length: data.length(), chans, bytes });
    let class_id = classes(h).buffer;
    JsValue::from_obj(vm.alloc_object(Some(h.protos["AudioBuffer"]), ObjectKind::Host { class_id, data_id: id, internal: vec![] }))
}

fn make_buffer(cx: &mut JsContext, ch: f64, len: f64, sr: f64) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let max = h.config.audio_limits.max_decoded_buffer_bytes;
        let data = AudioBufferData::new(ch as usize, len as usize, sr as f32, max).map_err(|e| audio_err(vm, h, e))?;
        if h.sub.audio.buffer_bytes + data.byte_size() > max {
            return Err(audio_err(vm, h, AudioError::QuotaExceeded(format!("AudioBuffers exceed {max} bytes"))));
        }
        Ok(new_buffer(vm, h, data))
    })
}

/// A channel's samples, wherever they live (a detached `Float32Array` reads as silence).
fn read_chan(vm: &Vm, c: &Chan, len: usize) -> Vec<f32> {
    match c {
        Chan::Rust(v) => v.clone(),
        Chan::Js(o) => {
            let bytes = vm.as_bytes_view(JsValue::from_obj(*o)).unwrap_or(&[]);
            let mut v: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            v.resize(len, 0.0);
            v
        }
    }
}

/// An immutable copy of the `AudioBuffer` `v` for the engine (W3C "acquire the content").
pub(crate) fn snapshot(vm: &Vm, h: &WebHost, v: JsValue) -> Option<Arc<AudioBufferData>> {
    let b = &h.sub.audio.bufs[&buf_id(vm, h, v)?];
    let chans = b.chans.iter().map(|c| read_chan(vm, c, b.length)).collect();
    AudioBufferData::from_planar(b.sample_rate, chans).ok().map(Arc::new)
}

fn chan_index(cx: &mut JsContext, id: u64, v: JsValue) -> JsResult<usize> {
    let ch = cx.to_number(v)?;
    with_host(cx, |vm, h| {
        let n = h.sub.audio.bufs[&id].chans.len();
        if !(0.0..n as f64).contains(&ch) { return Err(h.dom_exception(vm, "IndexSizeError", "channel index out of range")); }
        Ok(ch as usize)
    })
}

fn install_buffer(vm: &mut Vm, h: &mut WebHost) {
    let p = define_interface(vm, h, "AudioBuffer", "", |cx, _, a| {
        new_proto(cx, "AudioBuffer")?;
        let o = arg(a, 0);
        if !o.is_object() { return Err(cx.vm.type_error("AudioBuffer needs an options object")); }
        let ch = opt_num(cx, o, "numberOfChannels")?.unwrap_or(1.0);
        let (Some(len), Some(sr)) = (opt_num(cx, o, "length")?, opt_num(cx, o, "sampleRate")?) else {
            return Err(cx.vm.type_error("AudioBuffer needs a length and a sampleRate"));
        };
        make_buffer(cx, ch, len, sr)
    });
    accessor(vm, p, "sampleRate", Some(|cx, t, _| { let id = this_buf(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.sub.audio.bufs[&id].sample_rate)))) }), None);
    accessor(vm, p, "length", Some(|cx, t, _| { let id = this_buf(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(h.sub.audio.bufs[&id].length as f64))) }), None);
    accessor(vm, p, "duration", Some(|cx, t, _| {
        let id = this_buf(cx, t)?;
        with_host(cx, |_, h| { let b = &h.sub.audio.bufs[&id]; Ok(JsValue::number(b.length as f64 / f64::from(b.sample_rate))) })
    }), None);
    accessor(vm, p, "numberOfChannels", Some(|cx, t, _| { let id = this_buf(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(h.sub.audio.bufs[&id].chans.len() as f64))) }), None);
    method(vm, p, "getChannelData", 1, |cx, t, a| {
        let id = this_buf(cx, t)?;
        let ch = chan_index(cx, id, arg(a, 0))?;
        with_host(cx, |vm, h| {
            let b = audio(h).bufs.get_mut(&id).unwrap();
            let len = b.length;
            let Chan::Rust(samples) = &mut b.chans[ch] else { let Chan::Js(o) = b.chans[ch] else { unreachable!() }; return Ok(JsValue::from_obj(o)) };
            let bytes: Vec<u8> = std::mem::take(samples).iter().flat_map(|s| s.to_le_bytes()).collect();
            let buffer = vm.new_array_buffer(bytes);
            let kind = TypedArrayKind::Float32;
            let arr = vm.alloc_object(Some(vm.realm.typed_protos[kind as usize]), ObjectKind::TypedArray { kind, buffer, byte_offset: 0, len });
            audio(h).bufs.get_mut(&id).unwrap().chans[ch] = Chan::Js(arr);
            Ok(JsValue::from_obj(arr))
        })
    });
    method(vm, p, "copyFromChannel", 2, |cx, t, a| {
        let id = this_buf(cx, t)?;
        let ch = chan_index(cx, id, arg(a, 1))?;
        let start = if arg(a, 2).is_undefined() { 0 } else { cx.to_uint32(a[2])? as usize };
        with_host(cx, |vm, h| {
            if f32_view(vm, arg(a, 0)).is_none() { return Err(vm.type_error("destination must be a Float32Array")); }
            let b = &h.sub.audio.bufs[&id];
            let src = read_chan(vm, &b.chans[ch], b.length);
            write_typed(vm, arg(a, 0), src.get(start..).unwrap_or(&[]), &[]);
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, p, "copyToChannel", 2, |cx, t, a| {
        let id = this_buf(cx, t)?;
        let ch = chan_index(cx, id, arg(a, 1))?;
        let start = if arg(a, 2).is_undefined() { 0 } else { cx.to_uint32(a[2])? as usize };
        if with_host(cx, |vm, _| Ok(f32_view(vm, arg(a, 0)).is_none()))? { return Err(cx.vm.type_error("source must be a Float32Array")); }
        let src = f32s(cx, arg(a, 0))?;
        with_host(cx, |vm, h| {
            let b = audio(h).bufs.get_mut(&id).unwrap();
            let len = b.length;
            let n = src.len().min(len.saturating_sub(start));
            match &mut b.chans[ch] {
                Chan::Rust(v) => v[start..start + n].copy_from_slice(&src[..n]),
                Chan::Js(o) => {
                    let mut cur = read_chan(vm, &Chan::Js(*o), len);
                    cur[start..start + n].copy_from_slice(&src[..n]);
                    write_typed(vm, JsValue::from_obj(*o), &cur, &[]);
                }
            }
            Ok(JsValue::UNDEFINED)
        })
    });
}

// ----- PeriodicWave and AudioListener -----

fn make_wave(cx: &mut JsContext, real: Option<Vec<f32>>, imag: Option<Vec<f32>>, disable: bool) -> JsResult<JsValue> {
    let (real, imag) = match (real, imag) {
        (Some(r), Some(i)) => (r, i),
        (Some(r), None) => { let n = r.len(); (r, vec![0.0; n]) }
        (None, Some(i)) => (vec![0.0; i.len()], i),
        (None, None) => (vec![0.0, 0.0], vec![0.0, 1.0]),
    };
    with_host(cx, |vm, h| {
        let wave = PeriodicWaveData::from_fourier(&real, &imag, disable, h.config.audio_limits.max_periodic_wave_len).map_err(|e| audio_err(vm, h, e))?;
        let id = h.fresh_id();
        audio(h).waves.insert(id, Arc::new(wave));
        let class_id = classes(h).wave;
        Ok(JsValue::from_obj(vm.alloc_object(Some(h.protos["PeriodicWave"]), ObjectKind::Host { class_id, data_id: id, internal: vec![] })))
    })
}

fn set_params(cx: &mut JsContext, t: JsValue, a: &[JsValue], names: &[&str]) -> JsResult<JsValue> {
    let mut vals = Vec::with_capacity(names.len());
    for i in 0..names.len() { vals.push(cx.to_number(arg(a, i))?); }
    with_host(cx, |vm, h| {
        if h.sub.audio.classes.and_then(|c| dyn_id(vm, t, c.listener)).is_none() { return Err(vm.type_error("Illegal invocation")); }
        for (n, v) in names.iter().zip(vals) {
            let p = own(vm, t.as_obj().unwrap(), n);
            set_param_value(vm, h, p, v)?;
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn install_wave_listener(vm: &mut Vm, h: &mut WebHost) {
    define_interface(vm, h, "PeriodicWave", "", |cx, _, a| {
        new_proto(cx, "PeriodicWave")?;
        if with_host(cx, |vm, h| Ok(ctx_id(vm, h, arg(a, 0))))?.is_none() { return Err(cx.vm.type_error("the first argument must be a BaseAudioContext")); }
        let o = arg(a, 1);
        let (mut real, mut imag, mut disable) = (None, None, false);
        if o.is_object() {
            let r = cx.get_named(o, "real")?;
            if !r.is_undefined() { real = Some(f32s(cx, r)?); }
            let i = cx.get_named(o, "imag")?;
            if !i.is_undefined() { imag = Some(f32s(cx, i)?); }
            let d = cx.get_named(o, "disableNormalization")?;
            disable = cx.vm.truthy(d);
        }
        make_wave(cx, real, imag, disable)
    });
    let l = define_interface(vm, h, "AudioListener", "", illegal);
    method(vm, l, "setPosition", 3, |cx, t, a| set_params(cx, t, a, &["positionX", "positionY", "positionZ"]));
    method(vm, l, "setOrientation", 6, |cx, t, a| set_params(cx, t, a, &["forwardX", "forwardY", "forwardZ", "upX", "upY", "upZ"]));
}

// ----- MediaStream and MediaStreamTrack -----

/// A new `MediaStream`; with `ring`, one audio track carrying it.
pub(crate) fn new_stream(vm: &mut Vm, h: &mut WebHost, ring: Option<Arc<AudioSampleRing>>) -> JsValue {
    let (sproto, tproto) = (h.protos["MediaStream"], h.protos["MediaStreamTrack"]);
    let (sid, obj) = new_target(vm, h, sproto, Owner::Stream);
    vm.temp_roots.push(JsValue::from_obj(obj));
    let mut tracks = Vec::new();
    if ring.is_some() {
        let (tid, tobj) = new_target(vm, h, tproto, Owner::Track);
        let flag = |b| Arc::new(AtomicBool::new(b));
        audio(h).tracks.insert(tid, TrackRec { obj: tobj, enabled: flag(true), muted: flag(false), ended: flag(false), id: format!("audio-track-{tid}") });
        tracks.push(tid);
    }
    set_stream(vm, h, sid, obj, StreamRec { ring, tracks, id: format!("audio-stream-{sid}") });
    vm.temp_roots.pop();
    JsValue::from_obj(obj)
}

/// Records `rec` and keeps its track wrappers alive through the stream's `extra` slot.
fn set_stream(vm: &mut Vm, h: &mut WebHost, sid: u64, obj: ObjId, rec: StreamRec) {
    let objs: Vec<JsValue> = rec.tracks.iter().filter_map(|t| h.sub.audio.tracks.get(t)).map(|t| JsValue::from_obj(t.obj)).collect();
    let arr = vm.new_array(objs);
    set_extra(vm, obj, JsValue::from_obj(arr));
    audio(h).streams.insert(sid, rec);
}

/// `new MediaStream(tracks)` (and `clone()`) over WebAudio tracks, for `media_devices_js`, which
/// owns the one `MediaStream` interface when the `rtc` feature is on.
#[cfg(feature = "rtc")]
pub(crate) fn new_stream_from_tracks(vm: &mut Vm, h: &mut WebHost, proto: ObjId, ids: Vec<u64>) -> JsValue {
    let ring = ids.first()
        .and_then(|t| h.sub.audio.streams.values().find(|s| s.tracks.contains(t)))
        .and_then(|s| s.ring.clone());
    let (sid, obj) = new_target(vm, h, proto, Owner::Stream);
    vm.temp_roots.push(JsValue::from_obj(obj));
    set_stream(vm, h, sid, obj, StreamRec { ring, tracks: ids, id: format!("audio-stream-{sid}") });
    vm.temp_roots.pop();
    JsValue::from_obj(obj)
}

#[cfg(not(feature = "rtc"))]
fn this_stream(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| h.try_id(vm, t, crate::js_host::HostClass::EventTargetObj).filter(|id| h.sub.audio.streams.contains_key(id))
        .ok_or_else(|| vm.type_error("Illegal invocation")))
}

#[cfg(not(feature = "rtc"))]
fn this_track(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| h.try_id(vm, t, crate::js_host::HostClass::EventTargetObj).filter(|id| h.sub.audio.tracks.contains_key(id))
        .ok_or_else(|| vm.type_error("Illegal invocation")))
}

#[cfg(not(feature = "rtc"))]
fn stream_tracks(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let sid = this_stream(cx, t)?;
    with_host(cx, |vm, h| {
        let objs: Vec<JsValue> = h.sub.audio.streams[&sid].tracks.iter().filter_map(|t| h.sub.audio.tracks.get(t)).map(|t| JsValue::from_obj(t.obj)).collect();
        Ok(JsValue::from_obj(vm.new_array(objs)))
    })
}

#[cfg(not(feature = "rtc"))]
fn track_flag(cx: &mut JsContext, t: JsValue, f: fn(&TrackRec) -> &AtomicBool) -> JsResult<bool> {
    let id = this_track(cx, t)?;
    with_host(cx, |_, h| Ok(f(&h.sub.audio.tracks[&id]).load(Ordering::Acquire)))
}

#[cfg(not(feature = "rtc"))]
fn install_streams(vm: &mut Vm, h: &mut WebHost) {
    let s = define_interface(vm, h, "MediaStream", "EventTarget", |cx, _, a| {
        let proto = new_proto(cx, "MediaStream")?;
        let src = arg(a, 0);
        let mut tracks: Vec<JsValue> = Vec::new();
        if src.is_object() {
            let len = cx.get_named(src, "length")?;
            if len.is_undefined() {
                let list = cx.get_named(src, "getTracks")?;
                let arr = cx.call(list, src, &[])?;
                let n = cx.get_named(arr, "length")?;
                for i in 0..cx.to_uint32(n)? as usize { tracks.push(cx.get_index(arr, i)?); }
            } else {
                for i in 0..cx.to_uint32(len)? as usize { tracks.push(cx.get_index(src, i)?); }
            }
        }
        with_host(cx, |vm, h| {
            let ids: Vec<u64> = tracks.iter().filter_map(|&t| h.try_id(vm, t, crate::js_host::HostClass::EventTargetObj)).filter(|id| h.sub.audio.tracks.contains_key(id)).collect();
            let ring = ids.first().and_then(|t| h.sub.audio.streams.values().find(|s| s.tracks.contains(t))).and_then(|s| s.ring.clone());
            let (sid, obj) = new_target(vm, h, proto, Owner::Stream);
            vm.temp_roots.push(JsValue::from_obj(obj));
            set_stream(vm, h, sid, obj, StreamRec { ring, tracks: ids, id: format!("audio-stream-{sid}") });
            vm.temp_roots.pop();
            Ok(JsValue::from_obj(obj))
        })
    });
    accessor(vm, s, "id", Some(|cx, t, _| { let id = this_stream(cx, t)?; let s = with_host(cx, |_, h| Ok(h.sub.audio.streams[&id].id.clone()))?; Ok(cx.vm.new_string(&s)) }), None);
    accessor(vm, s, "active", Some(|cx, t, _| {
        let id = this_stream(cx, t)?;
        with_host(cx, |_, h| Ok(JsValue::from_bool(h.sub.audio.streams[&id].tracks.iter().any(|t| h.sub.audio.tracks.get(t).is_some_and(|t| !t.ended.load(Ordering::Acquire))))))
    }), None);
    method(vm, s, "getTracks", 0, |cx, t, _| stream_tracks(cx, t));
    method(vm, s, "getAudioTracks", 0, |cx, t, _| stream_tracks(cx, t));
    method(vm, s, "getVideoTracks", 0, |cx, t, _| { this_stream(cx, t)?; Ok(JsValue::from_obj(cx.vm.new_array(Vec::new()))) });

    let tr = define_interface(vm, h, "MediaStreamTrack", "EventTarget", illegal);
    accessor(vm, tr, "kind", Some(|cx, t, _| { this_track(cx, t)?; Ok(cx.vm.new_string("audio")) }), None);
    accessor(vm, tr, "label", Some(|cx, t, _| { this_track(cx, t)?; Ok(cx.vm.new_string("")) }), None);
    accessor(vm, tr, "id", Some(|cx, t, _| { let id = this_track(cx, t)?; let s = with_host(cx, |_, h| Ok(h.sub.audio.tracks[&id].id.clone()))?; Ok(cx.vm.new_string(&s)) }), None);
    accessor(vm, tr, "enabled", Some(|cx, t, _| Ok(JsValue::from_bool(track_flag(cx, t, |r| &r.enabled)?))), Some(|cx, t, a| {
        let id = this_track(cx, t)?;
        let on = cx.vm.truthy(arg(a, 0));
        with_host(cx, |_, h| { h.sub.audio.tracks[&id].enabled.store(on, Ordering::Release); Ok(JsValue::UNDEFINED) })
    }));
    accessor(vm, tr, "muted", Some(|cx, t, _| Ok(JsValue::from_bool(track_flag(cx, t, |r| &r.muted)?))), None);
    accessor(vm, tr, "readyState", Some(|cx, t, _| {
        let ended = track_flag(cx, t, |r| &r.ended)?;
        Ok(cx.vm.new_string(if ended { "ended" } else { "live" }))
    }), None);
    method(vm, tr, "stop", 0, |cx, t, _| {
        let id = this_track(cx, t)?;
        with_host(cx, |_, h| { h.sub.audio.tracks[&id].ended.store(true, Ordering::Release); Ok(JsValue::UNDEFINED) })
    });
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
    install_buffer(vm, h);
    install_wave_listener(vm, h);
    #[cfg(not(feature = "rtc"))] // with rtc, media_devices_js installs the one MediaStream
    install_streams(vm, h);
    define_interface(vm, h, "OfflineAudioCompletionEvent", "Event", illegal);
    crate::audio_nodes_js::install(vm, h);
    install_contexts(vm, h);
    install_worklet(vm, h);
}

fn install_worklet(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "AudioWorklet", "", illegal);
    method(vm, proto, "contextBase", 1, |cx, _, a| {
        this_ctx(cx, arg(a, 0))?;
        with_host(cx, |vm, h| Ok(vm.new_string(&h.page.base.to_string())))
    });
    method(vm, proto, "moduleRequests", 3, worklet::module_requests);
    method(vm, proto, "submitModule", 3, submit_module);
    method(vm, proto, "armClose", 1, |cx, _, args| with_ctx(cx, arg(args, 0), |vm, h, id| {
        let Engine::Live { ctrl, .. } = &mut h.sub.audio.ctxs.get_mut(&id).unwrap().engine else { return Ok(JsValue::UNDEFINED) };
        let Some(scope) = ctrl.worklet_scope.as_deref_mut().and_then(|s| s.downcast_mut::<WorkletScope>()) else { return Ok(JsValue::UNDEFINED) };
        let WorkletOwner::Live(worker) = &mut scope.owner else { return Ok(JsValue::UNDEFINED) };
        let (page, reply) = PendingWorkletPort::completion(scope.hub.clone(), h.sub.wiz.msg.wake.clone());
        worker.on_joined(move || reply.reply(Ok(())));
        Ok(completion_port(vm, h, page))
    }));
    define_interface(vm, h, "AudioParamMap", "", illegal);
    let node = define_interface(vm, h, "AudioWorkletNode", "AudioNode", worklet_node);
    method(vm, node, "paramMap", 0, |cx, t, _| with_host(cx, |vm, h| {
        let obj = t.as_obj().ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let map = crate::audio_host::extra(vm, obj);
        if crate::audio_host::node_id(vm, h, t).is_none() || !map.as_obj().is_some_and(|o| matches!(vm.heap.obj(o).kind, ObjectKind::Map(_))) {
            return Err(vm.type_error("Illegal invocation"));
        }
        Ok(map)
    }));
    let mut cx = JsContext::new(vm, Some(h));
    crate::worker_scope::eval_classic(&mut cx, include_str!("../../audio/src/worklet_bindings.js"), "AudioWorklet")
        .expect("install AudioWorklet WebIDL wrappers");
}

fn worklet_node(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    use crate::audio_param_js::ParamDesc;
    use makepad_web_audio::{AutomationRate, NodeSpec, ParamIndex, MAX_CHANNELS};
    let proto = new_proto(cx, "AudioWorkletNode")?;
    let ctx = this_ctx(cx, arg(a, 0))?;
    let name = cx.to_string(arg(a, 1))?.to_string();
    let supplied = arg(a, 2);
    if !supplied.is_nullish() && !supplied.is_object() { return Err(cx.vm.type_error("Expected AudioWorkletNodeOptions")); }
    let dict = cx.vm.new_object();
    let opts = cx.root(JsValue::from_obj(dict));
    for key in ["channelCount", "channelCountMode", "channelInterpretation", "numberOfInputs",
        "numberOfOutputs", "outputChannelCount", "processorOptions", "parameterData"] {
        let v = if supplied.is_object() { cx.get_named(supplied, key)? } else { JsValue::UNDEFINED };
        if !v.is_undefined() { field(cx.vm, dict, key, v); }
    }
    let get = |cx: &mut JsContext, k| -> JsResult<_> { Ok(own(cx.vm, dict, k)) };
    let count = |cx: &mut JsContext, k| -> JsResult<usize> {
        let v = get(cx, k)?;
        let n = if v.is_undefined() { 1 } else { cx.to_uint32(v)? };
        if n > u8::MAX as u32 {
            return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", "Audio port count out of range")));
        }
        Ok(n as usize)
    };
    let inputs = count(cx, "numberOfInputs")?;
    let outputs = count(cx, "numberOfOutputs")?;
    let layout = get(cx, "outputChannelCount")?;
    let mut channels = Vec::new();
    if layout.is_undefined() {
        channels.resize(outputs, if inputs == 1 && outputs == 1 { 0 } else { 1 });
    } else {
        crate::web_apis::for_each_iterable(cx, layout, |cx, item| {
            let count = cx.to_uint32(item)? as usize;
            if !(1..=MAX_CHANNELS).contains(&count) {
                return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", "Invalid output channel count")));
            }
            channels.push(count);
            Ok(())
        })?;
    }
    if channels.len() != outputs || inputs + outputs == 0 {
        return with_host(cx, |vm,h| Err(h.dom_exception(vm, "IndexSizeError", "Invalid worklet port configuration")));
    }
    field(cx.vm, dict, "numberOfInputs", JsValue::number(inputs as f64));
    field(cx.vm, dict, "numberOfOutputs", JsValue::number(outputs as f64));
    if !layout.is_undefined() {
        let counts = cx.vm.new_array(channels.iter().map(|&n| JsValue::number(n as f64)).collect());
        field(cx.vm, dict, "outputChannelCount", JsValue::from_obj(counts));
    }
    let wire = crate::structured_wire::serialize_with_transfer(cx, opts, JsValue::UNDEFINED, None)?;
    let (obj, map, descriptors, node_id) = with_host(cx, |vm,h| {
        let hub = h.config.port_hub.clone().expect("messaging installed");
        let wake = h.config.wake.clone();
        let fuel = h.config.turn_ops_budget;
        let instance = h.fresh_id();
        let c = audio(h).ctxs.get_mut(&ctx).unwrap();
        if c.closed() { return Err(h.dom_exception(vm, "InvalidStateError", "AudioContext is closed")); }
        let scope = worklet_scope(c, hub.clone(), fuel).map_err(|e| vm.type_error(&e))?;
        let descriptors = scope.registry.lock().unwrap_or_else(|e| e.into_inner()).get(&name).cloned();
        let Some(descriptors) = descriptors else { return Err(h.dom_exception(vm, "InvalidStateError", "Unknown processor")); };
        let (page_port, render_port) = hub.create_entangled_pair(wake, None);
        let names = descriptors.iter().map(|p| p.name.clone()).collect();
        let result = scope.processor(instance, name, wire, render_port, inputs, &channels, names);
        let processor = result.map_err(|e| { hub.close(page_port); hub.close(render_port); vm.type_error(&e) })?;
        let spec = NodeSpec::Worklet { number_of_inputs: inputs, output_channels: channels, parameters: descriptors.clone(), processor };
        let node_id = c.create_node(spec).map_err(|e| { hub.close(page_port); hub.close(render_port); audio_err(vm,h,e) })?;
        // Analyser selects the ordinary AudioNode channel layout and zero built-in parameters.
        // The graph uses the worklet kind, and the wrapper has the AudioWorkletNode prototype.
        let obj = wrap_node(vm,h,ctx,Kind::Analyser,node_id,proto,(inputs,outputs),0.,Mirror::default());
        vm.temp_roots.push(JsValue::from_obj(obj));
        let port = crate::messaging_js::adopt_port(vm, h, page_port);
        crate::messaging_js::take_ports(h, &[page_port]);
        let key = vm.atoms.intern("port");
        vm.define_value(obj, key, port, PropFlags(PropFlags::ENUMERABLE));
        let map = vm.alloc_object(Some(vm.realm.collection_protos[0]), ObjectKind::Map(Default::default()));
        set_extra(vm, obj, JsValue::from_obj(map));
        vm.temp_roots.pop();
        Ok((obj, JsValue::from_obj(map), descriptors, node_id))
    })?;
    let node = cx.root(JsValue::from_obj(obj));
    let data = get(cx, "parameterData")?;
    cx.root(data);
    for (i,d) in descriptors.into_iter().enumerate() {
        let k = cx.vm.new_string(&d.name);
        cx.root(k);
        let (param, set) = with_host(cx, |vm,h| {
            let param = new_param(vm,h,ctx,ParamTarget::Node(node_id,ParamIndex(i as u8)),ParamDesc {
                name: "", default: d.default_value, min: d.min_value, max: d.max_value,
                k_rate: d.automation_rate == AutomationRate::KRate, fixed: false,
            });
            Ok((param, h.intrinsics.unwrap().map_set))
        })?;
        cx.root(param);
        cx.call(JsValue::from_obj(set), map, &[k,param])?;
        if data.is_object() {
            let v = cx.get_named(data, &d.name)?;
            if !v.is_undefined() {
                let v = cx.to_number(v)?;
                with_host(cx, |vm,h| set_param_value(vm,h,param,v))?;
            }
        }
    }
    for key in ["channelCount", "channelCountMode", "channelInterpretation"] {
        let value = get(cx, key)?;
        if !value.is_undefined() { let k = cx.vm.atoms.intern(key); cx.set_v(node,k,value)?; }
    }
    Ok(node)
}

fn completion_port(vm: &mut Vm, h: &mut WebHost, page: PortId) -> JsValue {
    let port = crate::messaging_js::adopt_port(vm, h, page);
    crate::messaging_js::take_ports(h, &[page]);
    port
}

fn submit_module(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, arg(args, 0))?;
    let root = cx.to_string(arg(args, 1))?;
    let rows = arg(args, 2).as_obj().and_then(|o| cx.vm.dense_elements(o));
    let Some(rows) = rows else { return Err(cx.vm.type_error("Expected a dense module graph array")); };
    let mut entries = HashMap::with_capacity(rows.len());
    for &row in rows {
        let Some([key, source, url]) = row.as_obj().and_then(|o| cx.vm.dense_elements(o)).map(Vec::as_slice)
            else { return Err(cx.vm.type_error("Expected a module graph entry")); };
        let (Some(key), Some(source), Some(url)) = (key.as_str_id(), source.as_str_id(), url.as_str_id())
            else { return Err(cx.vm.type_error("Module graph entries must contain strings")); };
        entries.insert(cx.vm.str_of(key).to_string(), (cx.vm.str_of(source).to_string(), cx.vm.str_of(url).to_string()));
    }
    let Some((source, url)) = entries.get(root.as_ref()).cloned()
        else { return Err(cx.vm.type_error("Missing worklet root module")); };
    with_host(cx, |vm, h| {
        let hub = h.config.port_hub.clone().ok_or_else(|| vm.type_error("Message ports unavailable"))?;
        let wake = h.sub.wiz.msg.wake.clone();
        let fuel = h.config.script_ops_budget;
        let Some(c) = h.sub.audio.ctxs.get_mut(&id).filter(|c| !c.closed()) else {
            return Err(h.dom_exception(vm, "InvalidStateError", "Audio context is closed"));
        };
        let scope = worklet_scope(c, hub.clone(), fuel).map_err(|msg| vm.type_error(&msg))?;
        let (page, reply) = PendingWorkletPort::completion(hub, wake);
        scope.load(source, url, entries, move |result| reply.reply(result));
        Ok(completion_port(vm, h, page))
    })
}
