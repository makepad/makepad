#![forbid(unsafe_code)]
//! YouTube player platform APIs (Slice 4):
//! - `Performance`: `timeOrigin`, `now()`, `mark()`, `measure()`, `getEntries()`,
//!   `getEntriesByName()`, `getEntriesByType()`, `clearMarks()`, `clearMeasures()`
//! - Live `document.visibilityState` / `document.hidden` + `visibilitychange`
//! - Fullscreen API (`fullscreenEnabled`, `fullscreenElement`, `exitFullscreen`,
//!   `Element.prototype.requestFullscreen` + `webkit*` aliases + `fullscreenchange`)
//! - Picture-in-Picture (`pictureInPictureEnabled = false`, `pictureInPictureElement = null`,
//!   `video.requestPictureInPicture()` -> rejected `NotSupportedError`)
//! - `navigator.mediaSession` (`MediaMetadata`, `metadata`, `playbackState`,
//!   `setActionHandler`, `setPositionState`)
//! - Minimal safe `AudioContext` / `webkitAudioContext` stub
//! - Minimal `TextTrackList` (`video.textTracks`, `addTextTrack`)

use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, method, prop, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsValue, ObjId, PropFlags};
#[cfg(not(feature = "audio"))]
use makepad_js::ObjectKind;
use makepad_web_dom::NodeId;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub(crate) struct PerfEntry {
    pub name: String,
    pub entry_type: &'static str,
    pub start_time: f64,
    pub duration: f64,
}

pub(crate) struct YoutubePlatformState {
    pub page_visible: bool,
    pub perf_entries: Vec<PerfEntry>,
    pub fullscreen_element: Option<NodeId>,
    pub media_session_metadata: Option<ObjId>,
    pub media_session_playback_state: String,
    pub media_session_handlers: HashMap<String, ObjId>,
    pub text_track_lists: HashMap<NodeId, ObjId>,
}

impl Default for YoutubePlatformState {
    fn default() -> Self {
        Self {
            page_visible: true,
            perf_entries: Vec::new(),
            fullscreen_element: None,
            media_session_metadata: None,
            media_session_playback_state: "none".to_string(),
            media_session_handlers: HashMap::new(),
            text_track_lists: HashMap::new(),
        }
    }
}

impl YoutubePlatformState {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(o) = self.media_session_metadata {
            tr.mark_obj(o);
        }
        for &o in self.media_session_handlers.values() {
            tr.mark_obj(o);
        }
        for &o in self.text_track_lists.values() {
            tr.mark_obj(o);
        }
    }

    pub fn prune(&mut self, freed: &HashSet<NodeId>) {
        if self.fullscreen_element.is_some_and(|n| freed.contains(&n)) {
            self.fullscreen_element = None;
        }
        self.text_track_lists.retain(|n, _| !freed.contains(n));
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    install_performance(vm, h);
    install_fullscreen_and_pip(vm, h);
    install_media_session(vm, h);
    #[cfg(not(feature = "audio"))]
    install_audio_context(vm, h);
}

// ----- Performance (User Timing L2/L3) -----

fn install_performance(vm: &mut Vm, h: &mut WebHost) {
    let perf_id = h.fresh_id();
    h.host_event_targets.insert(perf_id, Vec::new());
    let perf_proto = h.protos["Performance"];
    let perf_val = h.alloc_with_proto(vm, HostClass::EventTargetObj, perf_proto, perf_id, Vec::new());
    let perf = perf_val.as_obj().unwrap();

    accessor(vm, perf_proto, "timeOrigin", Some(|cx, _, _| {
        with_host(cx, |_, h| Ok(JsValue::number(h.clock.date_now() - h.clock.now())))
    }), None);
    method(vm, perf_proto, "now", 0, |cx, _, _| {
        with_host(cx, |_, h| Ok(JsValue::number(h.clock.coarsened_now())))
    });
    method(vm, perf_proto, "mark", 1, perf_mark);
    method(vm, perf_proto, "measure", 1, perf_measure);
    method(vm, perf_proto, "getEntries", 0, |cx, _, _| perf_get_entries(cx, None, None));
    method(vm, perf_proto, "getEntriesByType", 1, |cx, _, a| {
        let ty = cx.to_string(arg(a, 0))?.to_string();
        perf_get_entries(cx, None, Some(ty))
    });
    method(vm, perf_proto, "getEntriesByName", 1, |cx, _, a| {
        let name = cx.to_string(arg(a, 0))?.to_string();
        let ty = if arg(a, 1).is_undefined() { None } else { Some(cx.to_string(a[1])?.to_string()) };
        perf_get_entries(cx, Some(name), ty)
    });
    method(vm, perf_proto, "clearMarks", 0, |cx, _, a| perf_clear(cx, a, "mark"));
    method(vm, perf_proto, "clearMeasures", 0, |cx, _, a| perf_clear(cx, a, "measure"));
    // Also expose `now` directly on the instance for backwards compatibility.
    method(vm, perf, "now", 0, |cx, _, _| {
        with_host(cx, |_, h| Ok(JsValue::number(h.clock.coarsened_now())))
    });
    field(vm, vm.global, "performance", perf_val);
}

fn entry_to_js(vm: &mut Vm, e: &PerfEntry) -> JsValue {
    let o = vm.new_object();
    let name = vm.new_string(&e.name);
    let ty = vm.new_string(e.entry_type);
    field(vm, o, "name", name);
    field(vm, o, "entryType", ty);
    field(vm, o, "startTime", JsValue::number(e.start_time));
    field(vm, o, "duration", JsValue::number(e.duration));
    JsValue::from_obj(o)
}

fn perf_mark(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() {
        return Err(cx.vm.type_error("performance.mark requires a name"));
    }
    let name = cx.to_string(a[0])?.to_string();
    let opts = arg(a, 1);
    let custom_start = if opts.is_object() {
        let s = prop(cx, opts, "startTime")?;
        if s.is_undefined() { None } else { Some(cx.to_number(s)?) }
    } else {
        None
    };
    with_host(cx, |vm, h| {
        let start_time = custom_start.unwrap_or_else(|| h.clock.coarsened_now());
        if start_time < 0.0 || !start_time.is_finite() {
            return Err(vm.type_error("Invalid mark startTime"));
        }
        let entry = PerfEntry { name, entry_type: "mark", start_time, duration: 0.0 };
        crate::perf_observer_js::queue_entry(h, crate::perf_observer_js::PerfEntryRecord::user_timing(&entry));
        if h.media_playback.yt.perf_entries.len() < 4096 {
            h.media_playback.yt.perf_entries.push(entry.clone());
        }
        Ok(entry_to_js(vm, &entry))
    })
}

fn resolve_mark_time(cx: &mut JsContext, v: JsValue) -> JsResult<Option<f64>> {
    if v.is_nullish() {
        return Ok(None);
    }
    if let Some(n) = v.as_number() {
        return Ok(Some(n));
    }
    let name = cx.to_string(v)?.to_string();
    with_host(cx, |vm, h| {
        if let Some(e) = h
            .media_playback
            .yt
            .perf_entries
            .iter()
            .rev()
            .find(|e| e.entry_type == "mark" && e.name == name)
        {
            Ok(Some(e.start_time))
        } else {
            Err(h.dom_exception(vm, "SyntaxError", &format!("The mark '{name}' does not exist.")))
        }
    })
}

fn perf_measure(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() {
        return Err(cx.vm.type_error("performance.measure requires a name"));
    }
    let name = cx.to_string(a[0])?.to_string();
    let second = arg(a, 1);
    let (start_val, end_val, dur_val) = if second.is_object() {
        let s = prop(cx, second, "start")?;
        let e = prop(cx, second, "end")?;
        let d = prop(cx, second, "duration")?;
        (s, e, d)
    } else {
        (second, arg(a, 2), JsValue::UNDEFINED)
    };
    let start_opt = resolve_mark_time(cx, start_val)?;
    let end_opt = resolve_mark_time(cx, end_val)?;
    let dur_opt = if dur_val.is_nullish() { None } else { Some(cx.to_number(dur_val)?) };
    with_host(cx, |vm, h| {
        let now = h.clock.coarsened_now();
        let (start_time, duration) = match (start_opt, dur_opt, end_opt) {
            (Some(s), Some(d), _) => (s, d),
            (None, Some(d), Some(e)) => (e - d, d),
            (Some(s), None, Some(e)) => (s, e - s),
            (Some(s), None, None) => (s, now - s),
            (None, None, Some(e)) => (0.0, e),
            (None, Some(d), None) => (0.0, d),
            (None, None, None) => (0.0, now),
        };
        let entry = PerfEntry { name, entry_type: "measure", start_time, duration };
        crate::perf_observer_js::queue_entry(h, crate::perf_observer_js::PerfEntryRecord::user_timing(&entry));
        if h.media_playback.yt.perf_entries.len() < 4096 {
            h.media_playback.yt.perf_entries.push(entry.clone());
        }
        Ok(entry_to_js(vm, &entry))
    })
}

fn perf_get_entries(cx: &mut JsContext, name: Option<String>, ty: Option<String>) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let mut items = Vec::new();
        for e in &h.media_playback.yt.perf_entries {
            if let Some(ref n) = name {
                if &e.name != n { continue; }
            }
            if let Some(ref t) = ty {
                if e.entry_type != t.as_str() { continue; }
            }
            items.push(entry_to_js(vm, e));
        }
        Ok(JsValue::from_obj(vm.new_array(items)))
    })
}

fn perf_clear(cx: &mut JsContext, a: &[JsValue], kind: &'static str) -> JsResult<JsValue> {
    let filter = if arg(a, 0).is_undefined() { None } else { Some(cx.to_string(a[0])?.to_string()) };
    with_host(cx, |_, h| {
        h.media_playback.yt.perf_entries.retain(|e| {
            e.entry_type != kind || filter.as_ref().is_some_and(|n| &e.name != n)
        });
        Ok(JsValue::UNDEFINED)
    })
}

// ----- Fullscreen & Picture-in-Picture -----

fn install_fullscreen_and_pip(vm: &mut Vm, h: &WebHost) {
    let doc = h.protos["Document"];
    for name in ["fullscreenEnabled", "webkitFullscreenEnabled"] {
        accessor(vm, doc, name, Some(|_, _, _| Ok(JsValue::TRUE)), None);
    }
    for name in ["fullscreenElement", "webkitFullscreenElement", "webkitCurrentFullScreenElement"] {
        accessor(vm, doc, name, Some(|cx, _, _| with_host(cx, |vm, h| {
            Ok(h.media_playback.yt.fullscreen_element.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
        })), None);
    }
    for name in ["exitFullscreen", "webkitExitFullscreen", "webkitCancelFullScreen"] {
        method(vm, doc, name, 0, exit_fullscreen);
    }
    let el = h.protos["Element"];
    for name in ["requestFullscreen", "webkitRequestFullscreen", "webkitRequestFullScreen"] {
        method(vm, el, name, 0, request_fullscreen);
    }
    accessor(vm, doc, "pictureInPictureEnabled", Some(|_, _, _| Ok(JsValue::FALSE)), None);
    accessor(vm, doc, "pictureInPictureElement", Some(|_, _, _| Ok(JsValue::NULL)), None);
    method(vm, doc, "exitPictureInPicture", 0, |cx, _, _| {
        let cap = Capability::new(cx)?;
        let err = with_host(cx, |vm, h| Err(h.dom_exception(vm, "InvalidStateError", "No Picture-in-Picture window")));
        cap.settle(cx, err)
    });
    let video = h.protos["HTMLVideoElement"];
    accessor(vm, video, "disablePictureInPicture",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(JsValue::from_bool(h.page.dom.has_attr(n, "disablepictureinpicture")))
        })),
        Some(|cx, t, a| {
            let on = cx.vm.truthy(arg(a, 0));
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                if on { h.page.dom.set_attr(n, "disablepictureinpicture", ""); }
                else { h.page.dom.remove_attr(n, "disablepictureinpicture"); }
                Ok(JsValue::UNDEFINED)
            })
        }));
    method(vm, video, "requestPictureInPicture", 0, |cx, _, _| {
        let cap = Capability::new(cx)?;
        let err = with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", "Picture-in-Picture is not supported")));
        cap.settle(cx, err)
    });
}

fn request_fullscreen(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let res = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !h.page.dom.is_connected(h.page.doc, n) {
            return Err(h.dom_exception(vm, "TypeError", "Element is not connected"));
        }
        if h.media_playback.yt.fullscreen_element.replace(n) != Some(n) {
            h.dirty.style = true;
            h.dirty.layout = true;
            h.dirty.paint = true;
        }
        h.media_playback.pending_node_events.push_back((h.page.doc, "fullscreenchange"));
        Ok(JsValue::UNDEFINED)
    });
    cap.settle(cx, res)
}

fn exit_fullscreen(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let res = with_host(cx, |_, h| {
        if h.media_playback.yt.fullscreen_element.take().is_some() {
            h.dirty.style = true;
            h.dirty.layout = true;
            h.dirty.paint = true;
            h.media_playback.pending_node_events.push_back((h.page.doc, "fullscreenchange"));
        }
        Ok(JsValue::UNDEFINED)
    });
    cap.settle(cx, res)
}

// ----- navigator.mediaSession & MediaMetadata -----

fn install_media_session(vm: &mut Vm, h: &mut WebHost) {
    let meta_proto = vm.new_object();
    let meta_ctor = vm.new_native_fn("MediaMetadata", 0, |cx, _, a| {
        if cx.vm.native_new_target.is_undefined() {
            return Err(cx.vm.type_error("MediaMetadata requires new"));
        }
        let init = arg(a, 0);
        let obj = cx.vm.new_object();
        let read_str = |cx: &mut JsContext, k: &str| -> JsResult<JsValue> {
            if !init.is_object() { return Ok(cx.vm.new_string("")); }
            let v = prop(cx, init, k)?;
            if v.is_undefined() { Ok(cx.vm.new_string("")) } else { let s = cx.to_string(v)?.to_string(); Ok(cx.vm.new_string(&s)) }
        };
        let title = read_str(cx, "title")?;
        let artist = read_str(cx, "artist")?;
        let album = read_str(cx, "album")?;
        let artwork = if init.is_object() {
            let v = prop(cx, init, "artwork")?;
            if v.is_object() { v } else { JsValue::from_obj(cx.vm.new_array(vec![])) }
        } else {
            JsValue::from_obj(cx.vm.new_array(vec![]))
        };
        field(cx.vm, obj, "title", title);
        field(cx.vm, obj, "artist", artist);
        field(cx.vm, obj, "album", album);
        field(cx.vm, obj, "artwork", artwork);
        Ok(JsValue::from_obj(obj))
    }, true);
    vm.define_value(meta_ctor, Atom::PROTOTYPE, JsValue::from_obj(meta_proto), PropFlags::NONE);
    field(vm, vm.global, "MediaMetadata", JsValue::from_obj(meta_ctor));

    let ms = vm.new_object();
    accessor(vm, ms, "metadata",
        Some(|cx, _, _| with_host(cx, |_, h| {
            Ok(h.media_playback.yt.media_session_metadata.map_or(JsValue::NULL, JsValue::from_obj))
        })),
        Some(|cx, _, a| with_host(cx, |_, h| {
            h.media_playback.yt.media_session_metadata = arg(a, 0).as_obj();
            Ok(JsValue::UNDEFINED)
        })));
    accessor(vm, ms, "playbackState",
        Some(|cx, _, _| with_host(cx, |vm, h| Ok(vm.new_string(&h.media_playback.yt.media_session_playback_state)))),
        Some(|cx, _, a| {
            let s = cx.to_string(arg(a, 0))?.to_string();
            with_host(cx, |_, h| {
                if matches!(s.as_str(), "none" | "paused" | "playing") {
                    h.media_playback.yt.media_session_playback_state = s;
                }
                Ok(JsValue::UNDEFINED)
            })
        }));
    method(vm, ms, "setActionHandler", 2, |cx, _, a| {
        if a.is_empty() { return Err(cx.vm.type_error("setActionHandler requires action")); }
        let action = cx.to_string(a[0])?.to_string();
        let cb = arg(a, 1);
        with_host(cx, |vm, h| {
            if let Some(o) = cb.as_obj().filter(|_| vm.is_callable(cb)) {
                h.media_playback.yt.media_session_handlers.insert(action, o);
            } else {
                h.media_playback.yt.media_session_handlers.remove(&action);
            }
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, ms, "setPositionState", 0, |_, _, _| Ok(JsValue::UNDEFINED));
    method(vm, ms, "setCameraActive", 1, |_, _, _| Ok(JsValue::UNDEFINED));
    method(vm, ms, "setMicrophoneActive", 1, |_, _, _| Ok(JsValue::UNDEFINED));

    crate::navigator_js::navigator_getter(vm, h, "mediaSession", JsValue::from_obj(ms));
    let _ = h;
}

// ----- AudioContext / webkitAudioContext stub for builds without the `audio` feature -----

#[cfg(not(feature = "audio"))]
fn make_audio_node(vm: &mut Vm) -> ObjId {
    let node = vm.new_object();
    method(vm, node, "connect", 1, |_, _, a| Ok(arg(a, 0)));
    method(vm, node, "disconnect", 0, |_, _, _| Ok(JsValue::UNDEFINED));
    node
}

#[cfg(not(feature = "audio"))]
fn make_audio_param(vm: &mut Vm, default: f64) -> ObjId {
    let p = vm.new_object();
    field(vm, p, "value", JsValue::number(default));
    field(vm, p, "defaultValue", JsValue::number(default));
    method(vm, p, "setValueAtTime", 2, |_, t, _| Ok(t));
    method(vm, p, "linearRampToValueAtTime", 2, |_, t, _| Ok(t));
    method(vm, p, "exponentialRampToValueAtTime", 2, |_, t, _| Ok(t));
    method(vm, p, "setTargetAtTime", 3, |_, t, _| Ok(t));
    method(vm, p, "cancelScheduledValues", 1, |_, t, _| Ok(t));
    p
}

#[cfg(not(feature = "audio"))]
fn audio_context_ctor(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("AudioContext requires new"));
    }
    let proto = with_host(cx, |_, h| Ok(h.protos.get("AudioContext").copied()))?;
    let obj = cx.vm.alloc_object(proto.or(Some(cx.vm.realm.object_proto)), ObjectKind::Ordinary);
    let state = cx.vm.new_string("running");
    field(cx.vm, obj, "state", state);
    field(cx.vm, obj, "sampleRate", JsValue::number(48_000.0));
    field(cx.vm, obj, "baseLatency", JsValue::number(0.01));
    let dest = make_audio_node(cx.vm);
    field(cx.vm, dest, "maxChannelCount", JsValue::number(2.0));
    field(cx.vm, obj, "destination", JsValue::from_obj(dest));
    Ok(JsValue::from_obj(obj))
}

#[cfg(not(feature = "audio"))]
fn install_audio_context(vm: &mut Vm, h: &mut WebHost) {
    let proto = vm.alloc_object(Some(h.protos["EventTarget"]), ObjectKind::Ordinary);
    h.protos.insert("AudioContext", proto);
    accessor(vm, proto, "currentTime", Some(|cx, _, _| {
        with_host(cx, |_, h| Ok(JsValue::number(h.clock.now() / 1000.0)))
    }), None);
    method(vm, proto, "resume", 0, |cx, t, _| {
        let cap = Capability::new(cx)?;
        if let Some(o) = t.as_obj() { let s = cx.vm.new_string("running"); field(cx.vm, o, "state", s); }
        cap.settle(cx, Ok(JsValue::UNDEFINED))
    });
    method(vm, proto, "suspend", 0, |cx, t, _| {
        let cap = Capability::new(cx)?;
        if let Some(o) = t.as_obj() { let s = cx.vm.new_string("suspended"); field(cx.vm, o, "state", s); }
        cap.settle(cx, Ok(JsValue::UNDEFINED))
    });
    method(vm, proto, "close", 0, |cx, t, _| {
        let cap = Capability::new(cx)?;
        if let Some(o) = t.as_obj() { let s = cx.vm.new_string("closed"); field(cx.vm, o, "state", s); }
        cap.settle(cx, Ok(JsValue::UNDEFINED))
    });
    method(vm, proto, "createGain", 0, |cx, _, _| {
        let n = make_audio_node(cx.vm);
        let g = make_audio_param(cx.vm, 1.0);
        field(cx.vm, n, "gain", JsValue::from_obj(g));
        Ok(JsValue::from_obj(n))
    });
    method(vm, proto, "createAnalyser", 0, |cx, _, _| {
        let n = make_audio_node(cx.vm);
        field(cx.vm, n, "fftSize", JsValue::number(2048.0));
        field(cx.vm, n, "frequencyBinCount", JsValue::number(1024.0));
        method(cx.vm, n, "getByteFrequencyData", 1, |_, _, _| Ok(JsValue::UNDEFINED));
        method(cx.vm, n, "getByteTimeDomainData", 1, |_, _, _| Ok(JsValue::UNDEFINED));
        method(cx.vm, n, "getFloatFrequencyData", 1, |_, _, _| Ok(JsValue::UNDEFINED));
        Ok(JsValue::from_obj(n))
    });
    method(vm, proto, "createMediaElementSource", 1, |cx, _, a| {
        let n = make_audio_node(cx.vm);
        field(cx.vm, n, "mediaElement", arg(a, 0));
        Ok(JsValue::from_obj(n))
    });
    method(vm, proto, "createBiquadFilter", 0, |cx, _, _| {
        let n = make_audio_node(cx.vm);
        let f = make_audio_param(cx.vm, 350.0);
        field(cx.vm, n, "frequency", JsValue::from_obj(f));
        Ok(JsValue::from_obj(n))
    });
    method(vm, proto, "createDynamicsCompressor", 0, |cx, _, _| Ok(JsValue::from_obj(make_audio_node(cx.vm))));
    let ctor = vm.new_native_fn("AudioContext", 0, audio_context_ctor, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    for name in ["AudioContext", "webkitAudioContext"] {
        let k = vm.atoms.intern(name);
        vm.define_value(vm.global, k, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    }
}

// ----- TextTrackList Helper -----

pub(crate) fn wrap_text_track_list(vm: &mut Vm, h: &mut WebHost, node: NodeId) -> JsValue {
    if let Some(&obj) = h.media_playback.yt.text_track_lists.get(&node) {
        return JsValue::from_obj(obj);
    }
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    let val = h.alloc_with_proto(vm, HostClass::EventTargetObj, h.protos["EventTarget"], id, Vec::new());
    let obj = val.as_obj().unwrap();
    field(vm, obj, "length", JsValue::number(0.0));
    method(vm, obj, "getTrackById", 1, |_, _, _| Ok(JsValue::NULL));
    vm.define_value(obj, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    h.media_playback.yt.text_track_lists.insert(node, obj);
    val
}

pub(crate) fn make_text_track(vm: &mut Vm, kind: &str, label: &str, lang: &str) -> JsValue {
    let o = vm.new_object();
    let k = vm.new_string(kind);
    let l = vm.new_string(label);
    let lg = vm.new_string(lang);
    let mode = vm.new_string("hidden");
    field(vm, o, "kind", k);
    field(vm, o, "label", l);
    field(vm, o, "language", lg);
    field(vm, o, "mode", mode);
    field(vm, o, "cues", JsValue::NULL);
    field(vm, o, "activeCues", JsValue::NULL);
    method(vm, o, "addCue", 1, |_, _, _| Ok(JsValue::UNDEFINED));
    method(vm, o, "removeCue", 1, |_, _, _| Ok(JsValue::UNDEFINED));
    JsValue::from_obj(o)
}

// ----- Visibility Transition on PageSession -----

impl PageSession {
    /// Updates `document.visibilityState` / `document.hidden` and fires `visibilitychange`
    /// when the visibility changes (e.g. on browser tab switch).
    pub fn set_visibility(&mut self, visible: bool, measurer: &mut dyn makepad_web_types::TextMeasurer) -> Events {
        let mut events = Vec::new();
        if self.host.media_playback.yt.page_visible == visible {
            return events;
        }
        self.host.media_playback.yt.page_visible = visible;
        self.fire(Some(self.host.page.doc), "visibilitychange", "Event", true, false, Default::default(), &mut events);
        self.settle(measurer, &mut events);
        events
    }
}
