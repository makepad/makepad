//! What an `AudioContext` tells script about its output: `AudioPlaybackStats` over the engine's
//! per-callback telemetry, and the sink (`sinkId`, `setSinkId()`, `AudioSinkInfo`). The host has
//! one output, the default (id ""); a `{type: "none"}` sink renders into nothing.

use super::{audio, classes, rejected, this_ctx, WebHost};
use crate::audio_host::{fire, set_slot, slot, Engine, Note};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, field, method, host_parts, with_host};
use crate::messaging_js::{define_interface, dyn_id, illegal};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_audio::{AudioContextState, PlaybackStats};
use std::sync::atomic::Ordering;

/// The sink a context asks for.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Sink {
    Default,
    None,
    /// A device id the host does not know.
    Unknown,
}

/// `(DOMString or AudioSinkOptions)` as WebIDL converts it.
pub(super) fn sink_value(cx: &mut JsContext, v: JsValue) -> JsResult<Sink> {
    if v.is_object() {
        let kind = cx.get_named(v, "type")?;
        if kind.is_undefined() || &*cx.to_string(kind)? != "none" { return Err(cx.vm.type_error("AudioSinkOptions.type must be \"none\"")); }
        return Ok(Sink::None);
    }
    Ok(if cx.to_string(v)?.is_empty() { Sink::Default } else { Sink::Unknown })
}

/// The `sinkId` and `playbackStats` of a new realtime context.
pub(super) fn init_live(vm: &mut Vm, h: &mut WebHost, id: u64) {
    let obj = h.sub.audio.ctxs[&id].obj;
    let default = vm.new_string("");
    set_slot(vm, h, obj, "sinkId", default);
    let stats = vm.alloc_host_object(Some(h.proto(vm, "AudioPlaybackStats")), classes(h).stats, id, vec![JsValue::from_obj(obj)]);
    set_slot(vm, h, obj, "playbackStats", JsValue::from_obj(stats));
}

/// Moves a realtime context to `sink`, which is not [`Sink::Unknown`].
pub(super) fn apply_sink(vm: &mut Vm, h: &mut WebHost, id: u64, sink: &Sink) {
    let c = &h.sub.audio.ctxs[&id];
    let Engine::Live { no_output, .. } = &c.engine else { return };
    no_output.store(*sink == Sink::None, Ordering::Release);
    let obj = c.obj;
    let value = match sink {
        Sink::None => {
            let info = vm.alloc_ordinary(Some(h.proto(vm, "AudioSinkInfo")));
            vm.temp_roots.push(JsValue::from_obj(info));
            let kind = vm.new_string("none");
            set_slot(vm, h, info, "type", kind);
            vm.temp_roots.pop();
            JsValue::from_obj(info)
        }
        Sink::Default | Sink::Unknown => vm.new_string(""),
    };
    set_slot(vm, h, obj, "sinkId", value);
}

pub(super) fn set_sink_id(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, t)?;
    let Some(&value) = a.first() else { return Err(cx.vm.type_error("setSinkId() needs a sink id")) };
    let sink = sink_value(cx, value)?;
    let Some((closed, current)) = with_host(cx, |_, h| {
        let c = &h.sub.audio.ctxs[&id];
        Ok(match &c.engine {
            Engine::Live { no_output, .. } => Some((c.closed(), if no_output.load(Ordering::Acquire) { Sink::None } else { Sink::Default })),
            Engine::Offline { .. } => None,
        })
    })? else { return Err(cx.vm.type_error("Illegal invocation")) };
    if closed { return rejected(cx, "InvalidStateError", "the AudioContext is closed"); }
    if sink == Sink::Unknown { return rejected(cx, "NotFoundError", "there is no such audio output device"); }
    let cap = Capability::new(cx)?;
    let promise = cap.value();
    if sink == current {
        cap.settle(cx, Ok(JsValue::UNDEFINED))?;
    } else {
        // The switch is a later task.
        with_host(cx, |_, h| {
            let obj = h.sub.audio.ctxs[&id].obj;
            audio(h).notes.push_back(Note::Sink(obj, id, cap, sink));
            Ok(())
        })?;
    }
    Ok(promise)
}

/// The task of a `setSinkId()`: a running context is suspended across the switch.
pub(crate) fn deliver_sink(cx: &mut JsContext, obj: ObjId, id: u64, cap: Capability, sink: Sink) -> JsResult<()> {
    let mark = cx.root_mark();
    cap.root(cx);
    let was_running = with_host(cx, |_, h| Ok(audio(h).ctxs.get_mut(&id).filter(|c| !c.closed()).map(|c| {
        let running = c.state == AudioContextState::Running;
        if running { c.state = AudioContextState::Suspended; }
        running
    })))?;
    let result = match was_running {
        None => {
            let e = with_host(cx, |vm, h| Ok(h.dom_exception(vm, "InvalidStateError", "the AudioContext was closed")))?;
            cap.settle(cx, Err(e)).map(|_| ())
        }
        Some(running) => (|| {
            if running { fire(cx, obj, "statechange", "Event", None)?; }
            with_host(cx, |vm, h| { apply_sink(vm, h, id, &sink); Ok(()) })?;
            cap.settle(cx, Ok(JsValue::UNDEFINED))?;
            let (_, h) = host_parts(cx)?;
            let notes = &mut audio(h).notes;
            notes.push_back(Note::Event(obj, "sinkchange"));
            if running { notes.push_back(Note::Started(obj, id)); }
            Ok(())
        })(),
    };
    cx.root_reset(mark);
    result
}

/// The context behind a stats object.
fn stats_ctx(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    let (vm, h) = host_parts(cx)?;
    dyn_id(vm, t, classes(h).stats).filter(|id| h.sub.audio.ctxs.contains_key(id)).ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// The stats as of this turn: they do not change under a running script.
fn snapshot(h: &mut WebHost, id: u64) -> PlaybackStats {
    let a = audio(h);
    let ctxs = &a.ctxs;
    *a.stats.entry(id).or_insert_with(|| match &ctxs[&id].engine {
        Engine::Live { ctrl, .. } => ctrl.playback_stats(),
        Engine::Offline { .. } => PlaybackStats::default(),
    })
}

const STATS: [(&str, fn(&PlaybackStats) -> f64); 6] = [
    ("underrunDuration", |s| s.underrun_duration),
    ("underrunEvents", |s| f64::from(s.underrun_events)),
    ("totalDuration", |s| s.total_duration),
    ("averageLatency", |s| s.average_latency),
    ("minimumLatency", |s| s.minimum_latency),
    ("maximumLatency", |s| s.maximum_latency),
];

fn stat(cx: &mut JsContext, t: JsValue, index: usize) -> JsResult<JsValue> {
    let id = stats_ctx(cx, t)?;
    with_host(cx, |_, h| Ok(JsValue::number(STATS[index].1(&snapshot(h, id)))))
}

pub(super) fn install(vm: &mut Vm, h: &mut WebHost) {
    let info = define_interface(vm, h, "AudioSinkInfo", "", illegal);
    crate::audio_host::slot_attributes!(vm, info, "type");
    let stats = define_interface(vm, h, "AudioPlaybackStats", "", illegal);
    accessor(vm, stats, STATS[0].0, Some(|cx, t, _| stat(cx, t, 0)), None);
    accessor(vm, stats, STATS[1].0, Some(|cx, t, _| stat(cx, t, 1)), None);
    accessor(vm, stats, STATS[2].0, Some(|cx, t, _| stat(cx, t, 2)), None);
    accessor(vm, stats, STATS[3].0, Some(|cx, t, _| stat(cx, t, 3)), None);
    accessor(vm, stats, STATS[4].0, Some(|cx, t, _| stat(cx, t, 4)), None);
    accessor(vm, stats, STATS[5].0, Some(|cx, t, _| stat(cx, t, 5)), None);
    method(vm, stats, "resetLatency", 0, |cx, t, _| {
        let id = stats_ctx(cx, t)?;
        let (_, h) = host_parts(cx)?;
        let a = audio(h);
        let Engine::Live { ctrl, .. } = &a.ctxs[&id].engine else { return Ok(JsValue::UNDEFINED) };
        ctrl.reset_latency();
        // Only the latencies change under the running script.
        let now = ctrl.playback_stats();
        if let Some(s) = a.stats.get_mut(&id) {
            (s.average_latency, s.minimum_latency, s.maximum_latency) = (now.average_latency, now.minimum_latency, now.maximum_latency);
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, stats, "toJSON", 0, |cx, t, _| {
        let id = stats_ctx(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        let s = snapshot(h, id);
        let o = vm.new_object();
        for (name, get) in STATS { field(vm, o, name, JsValue::number(get(&s))); }
        Ok(JsValue::from_obj(o))
    });
}

/// `AudioContext.sinkId` and `.playbackStats`.
pub(super) fn install_context_attributes(vm: &mut Vm, context: ObjId) {
    accessor(vm, context, "sinkId", Some(|cx, t, _| { this_ctx(cx, t)?; with_host(cx, |vm, h| slot(vm, h, t, "sinkId")) }), None);
    accessor(vm, context, "playbackStats", Some(|cx, t, _| { this_ctx(cx, t)?; with_host(cx, |vm, h| slot(vm, h, t, "playbackStats")) }), None);
}
