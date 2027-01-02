#![forbid(unsafe_code)]
//! YouTube player platform APIs (Slice 4):
//! - `performance`, with each window's `timeOrigin` and `now()` (its timeline is in
//!   `perf_observer_js`)
//! - Live `document.visibilityState` / `document.hidden` + `visibilitychange`
//! - Fullscreen API (`fullscreenEnabled`, `fullscreenElement`, `exitFullscreen`,
//!   `Element.prototype.requestFullscreen` + `webkit*` aliases + `fullscreenchange`)
//! - Picture-in-Picture state for embedders with a presentation window
//! - `navigator.mediaSession` (`MediaMetadata`, `metadata`, `playbackState`,
//!   `setActionHandler`, `setPositionState`)
//! - Minimal safe `AudioContext` / `webkitAudioContext` stub
//! - Minimal `TextTrackList` (`video.textTracks`, `addTextTrack`)

use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, method, own, prop, with_dom_node, host_parts, node_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal, new_proto};
use crate::perf_observer_js::{check_receiver, now_in, receiver_realm};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsValue, ObjId, PropFlags, RealmId};
use makepad_web_css::FastSet;
use makepad_web_dom::NodeId;
use std::collections::HashMap;

pub(crate) struct YoutubePlatformState {
    pub page_visible: bool,
    pip_enabled: bool,
    pip: Option<(NodeId, ObjId)>,
    position: Option<(f64, f64, f64)>,
    pub media_session_metadata: Option<ObjId>,
    pub media_session_playback_state: String,
    pub media_session_handlers: HashMap<String, ObjId>,
    pub text_track_lists: HashMap<NodeId, ObjId>,
}

impl Default for YoutubePlatformState {
    fn default() -> Self {
        Self {
            page_visible: true,
            pip_enabled: false,
            pip: None,
            position: None,
            media_session_metadata: None,
            media_session_playback_state: "none".to_string(),
            media_session_handlers: HashMap::new(),
            text_track_lists: HashMap::new(),
        }
    }
}

impl YoutubePlatformState {
    pub(crate) fn video_visible(&self, node: NodeId) -> bool {
        self.page_visible || self.pip_active(node)
    }

    pub(crate) fn pip_active(&self, node: NodeId) -> bool {
        self.pip.is_some_and(|(current, _)| current == node)
    }

    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some((_, window)) = self.pip { tr.mark_obj(window); }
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

    pub fn prune(&mut self, freed: &FastSet<NodeId>) {
        if self.pip.is_some_and(|(n, _)| freed.contains(&n)) { self.pip = None; }
        self.text_track_lists.retain(|n, _| !freed.contains(n));
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    install_performance(vm, h);
    install_fullscreen_and_pip(vm, h);
    install_media_session(vm, h);
    if h.config.worker_scope.is_none() {
        method(vm, h.proto(vm, "Navigator"), "getAutoplayPolicy", 1, autoplay_policy);
    }
    #[cfg(not(feature = "audio"))]
    install_audio_context(vm, h);
}

fn autoplay_policy(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target = arg(a, 0);
    let kind = if target.is_object() { None } else { Some(cx.to_string(target)?) };
    let (vm, h) = host_parts(cx)?;
    let doc = crate::navigator_js::navigator_doc(vm, h, t)?;
    let (audio, doc) = match kind.as_deref() {
        Some("mediaelement") => (false, doc),
        Some("audiocontext") => (true, doc),
        Some(_) => return Err(vm.type_error("Unknown autoplay media type")),
        None => {
            #[cfg(feature = "audio")]
            if let Some(id) = crate::audio_host::ctx_id(vm, h, target) {
                let context = &h.sub.audio.ctxs[&id];
                if context.is_offline() { return Err(vm.type_error("Expected a realtime AudioContext")); }
                return Ok(vm.new_string(audio_policy(h, context.doc)));
            }
            let element = crate::html_media::media_node(vm, h, target)?;
            (false, h.owner_document(element))
        }
    };
    Ok(vm.new_string(if audio { audio_policy(h, doc) }
        else if media_autoplay_allowed(h, doc) { "allowed" } else { "disallowed" }))
}

pub(crate) fn media_autoplay_allowed(h: &WebHost, doc: NodeId) -> bool {
    h.input.has_been_activated() || h.policy_allows(doc, "autoplay")
}

fn audio_policy(h: &WebHost, doc: NodeId) -> &'static str {
    if !media_autoplay_allowed(h, doc) { return "disallowed"; }
    #[cfg(feature = "audio")]
    if !h.sub.audio.may_autoplay(h.config.audio_autoplay) { return "disallowed"; }
    "allowed"
}

// ----- Performance (High Resolution Time) -----

fn install_performance(vm: &mut Vm, h: &mut WebHost) {
    let perf_id = h.fresh_id();
    h.host_event_targets.insert(perf_id, Vec::new());
    h.sub.wiz.perf.add_window(perf_id, RealmId(0), 0.0);
    let perf_proto = h.proto(vm, "Performance");
    let perf_val = h.alloc_with_proto(vm, HostClass::EventTargetObj, perf_proto, perf_id, Vec::new());

    method(vm, perf_proto, "now", 0, |cx, t, _| {
        check_receiver(cx, t)?;
        with_host(cx, |vm, h| Ok(JsValue::number(now_in(h, receiver_realm(vm, h, t)))))
    });
    field(vm, vm.global, "performance", perf_val);
}

// ----- Fullscreen & Picture-in-Picture -----

fn leave_pip(h: &mut WebHost) {
    if let Some((node, _)) = h.media_playback.yt.pip.take() {
        h.media_playback.pending_node_events.push_back((node, "leavepictureinpicture"));
    }
}

fn install_fullscreen_and_pip(vm: &mut Vm, h: &mut WebHost) {
    define_interface(vm, h, "PictureInPictureWindow", "EventTarget", illegal);
    let doc = h.proto(vm, "Document");
    let lenient: makepad_js::NativeCallback = |cx, t, _| with_host(cx, |vm, h| {
        h.document_receiver(vm, t).map(|_| JsValue::UNDEFINED)
    });
    accessor(vm, doc, "fullscreen", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        Ok(JsValue::from_bool(h.media.fullscreen_element.is_some_and(|n| h.owner_document(n) == doc)))
    })), Some(lenient));
    for name in ["fullscreenElement", "webkitFullscreenElement", "webkitCurrentFullScreenElement"] {
        accessor(vm, doc, name, Some(|cx, t, _| with_host(cx, |vm, h| {
            let doc = h.document_receiver(vm, t)?;
            let current = h.media.fullscreen_element.filter(|&n| h.owner_document(n) == doc)
                .map(|n| h.page.dom.retarget(n, doc));
            Ok(current.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
        })), (name == "fullscreenElement").then_some(lenient));
    }
    for name in ["exitFullscreen", "webkitExitFullscreen", "webkitCancelFullScreen"] {
        method(vm, doc, name, 0, exit_fullscreen);
    }
    let el = h.proto(vm, "Element");
    for name in ["requestFullscreen", "webkitRequestFullscreen", "webkitRequestFullScreen"] {
        method(vm, el, name, 0, request_fullscreen);
    }
    accessor(vm, doc, "pictureInPictureEnabled", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        Ok(JsValue::from_bool(h.media_playback.yt.pip_enabled && h.policy_allows(doc, "picture-in-picture")))
    })), None);
    accessor(vm, doc, "pictureInPictureElement", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        let current = h.media_playback.yt.pip.filter(|&(n, _)| h.owner_document(n) == doc);
        Ok(current.map_or(JsValue::NULL, |(n, _)| h.wrap_node(vm, n)))
    })), None);
    method(vm, doc, "exitPictureInPicture", 0, |cx, t, _| {
        Capability::run(cx, |cx| {
            let (vm, h, doc) = node_parts(cx, t)?;
            if !h.media_playback.yt.pip.is_some_and(|(n, _)| h.owner_document(n) == doc) {
                return Err(h.dom_exception(vm, "InvalidStateError", "No Picture-in-Picture window"));
            }
            leave_pip(h);
            Ok(JsValue::UNDEFINED)
        })
    });
    let video = h.proto(vm, "HTMLVideoElement");
    accessor(vm, video, "disablePictureInPicture",
        Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
            Ok(JsValue::from_bool(h.page.dom.has_attr(n, "disablepictureinpicture")))
        })),
        Some(|cx, t, a| {
            let on = cx.vm.truthy(arg(a, 0));
            let (_, h, n) = node_parts(cx, t)?;
            if on { h.page.dom.set_attr(n, "disablepictureinpicture", ""); }
            else { h.page.dom.remove_attr(n, "disablepictureinpicture"); }
            Ok(JsValue::UNDEFINED)
        }));
    method(vm, video, "requestPictureInPicture", 0, |cx, t, _| {
        Capability::run(cx, |cx| {
            let (vm, h) = host_parts(cx)?;
            let n = crate::html_media::video_node(vm, h, t)?;
            if !h.policy_allows(h.owner_document(n), "picture-in-picture") {
                return Err(h.dom_exception(vm, "SecurityError", "Picture-in-Picture blocked by permissions policy"));
            }
            if !h.media_playback.yt.pip_enabled {
                return Err(h.dom_exception(vm, "NotSupportedError", "No Picture-in-Picture presenter"));
            }
            let size = h.media_playback.players.get(&n).map(|p| (p.video_width, p.video_height));
            let Some((w, ht)) = size.filter(|&(w, ht)| w != 0 && ht != 0 && !h.page.dom.has_attr(n, "disablepictureinpicture")) else {
                return Err(h.dom_exception(vm, "InvalidStateError", "No eligible video track"));
            };
            if let Some((_, window)) = h.media_playback.yt.pip.filter(|&(node, _)| n == node) {
                return Ok(JsValue::from_obj(window));
            }
            if h.media_playback.yt.pip.is_none() && !h.consume_user_activation() {
                return Err(h.dom_exception(vm, "NotAllowedError", "Picture-in-Picture requires user activation"));
            }
            leave_pip(h);
            let id = h.fresh_id();
            h.host_event_targets.insert(id, vec![]);
            let window = h.alloc_with_proto(vm, HostClass::EventTargetObj, h.proto(vm, "PictureInPictureWindow"), id, vec![]);
            let obj = window.as_obj().unwrap();
            field(vm, obj, "width", JsValue::number(w as f64));
            field(vm, obj, "height", JsValue::number(ht as f64));
            h.media_playback.yt.pip = Some((n, obj));
            h.media_playback.pending_node_events.push_back((n, "enterpictureinpicture"));
            Ok(window)
        })
    });
}

fn request_fullscreen(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Capability::run(cx, |cx| {
        let (vm, h, n) = node_parts(cx, t)?;
        let doc = h.owner_document(n);
        if !h.is_active_doc(doc) { return Err(vm.type_error("Document is not fully active")); }
        if !h.page.dom.is_connected(doc, n) {
            h.media_playback.pending_node_events.push_back((doc, "fullscreenerror"));
            return Err(vm.type_error("Element is not connected"));
        }
        if !h.policy_allows(doc, "fullscreen") {
            h.media_playback.pending_node_events.push_back((n, "fullscreenerror"));
            return Err(vm.type_error("Fullscreen blocked by permissions policy"));
        }
        if h.media.fullscreen_element.replace(n) != Some(n) {
            h.dirty.style = true;
            h.dirty.layout = true;
            h.dirty.paint = true;
        }
        h.media_playback.pending_node_events.push_back((n, "fullscreenchange"));
        Ok(JsValue::UNDEFINED)
    })
}

fn exit_fullscreen(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Capability::run(cx, |cx| {
        let (vm, h) = host_parts(cx)?;
        let doc = h.document_receiver(vm, t)?;
        if let Some(n) = h.media.fullscreen_element.filter(|&n| h.owner_document(n) == doc) {
            h.media.fullscreen_element = None;
            h.dirty.style = true;
            h.dirty.layout = true;
            h.dirty.paint = true;
            h.media_playback.pending_node_events.push_back((n, "fullscreenchange"));
        }
        Ok(JsValue::UNDEFINED)
    })
}

// ----- navigator.mediaSession & MediaMetadata -----

/// The host class of each window's `navigator.mediaSession`, the one receiver of its members.
const MEDIA_SESSION: &str = "MediaSession";

/// WebIDL's receiver check for the members of `MediaSession`.
fn check_media_session(vm: &mut Vm, t: JsValue) -> JsResult<()> {
    let session = t.as_obj().and_then(|o| vm.host_data(o)).is_some_and(|(class, _)| vm.host_classes[class.0 as usize].name == MEDIA_SESSION);
    if session { Ok(()) } else { Err(vm.type_error("Illegal invocation")) }
}

fn media_metadata_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "MediaMetadata")?;
    cx.root(JsValue::from_obj(proto));
    let init = arg(a, 0);
    let obj = cx.vm.alloc_ordinary(Some(proto));
    cx.root(JsValue::from_obj(obj));
    for key in ["title", "artist", "album"] {
        let v = if init.is_object() { prop(cx, init, key)? } else { JsValue::UNDEFINED };
        let text = if v.is_undefined() { String::new() } else { cx.to_string(v)?.to_string() };
        let text = cx.vm.new_string(&text);
        field(cx.vm, obj, key, text);
    }
    let artwork = if init.is_object() { prop(cx, init, "artwork")? } else { JsValue::UNDEFINED };
    let artwork = if artwork.is_object() { artwork } else { JsValue::from_obj(cx.vm.new_array(vec![])) };
    field(cx.vm, obj, "artwork", artwork);
    Ok(JsValue::from_obj(obj))
}

fn install_media_session(vm: &mut Vm, h: &mut WebHost) {
    define_interface(vm, h, "MediaMetadata", "", media_metadata_ctor);
    let ms = define_interface(vm, h, MEDIA_SESSION, "", illegal);
    accessor(vm, ms, "metadata",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            check_media_session(vm, t)?;
            Ok(h.media_playback.yt.media_session_metadata.map_or(JsValue::NULL, JsValue::from_obj))
        })),
        Some(|cx, t, a| with_host(cx, |vm, h| {
            check_media_session(vm, t)?;
            h.media_playback.yt.media_session_metadata = arg(a, 0).as_obj();
            Ok(JsValue::UNDEFINED)
        })));
    accessor(vm, ms, "playbackState",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            check_media_session(vm, t)?;
            Ok(vm.new_string(&h.media_playback.yt.media_session_playback_state))
        })),
        Some(|cx, t, a| {
            check_media_session(cx.vm, t)?;
            let s = cx.to_string(arg(a, 0))?.to_string();
            let (_, h) = host_parts(cx)?;
            if matches!(s.as_str(), "none" | "paused" | "playing") {
                h.media_playback.yt.media_session_playback_state = s;
            }
            Ok(JsValue::UNDEFINED)
        }));
    method(vm, ms, "setActionHandler", 2, |cx, t, a| {
        check_media_session(cx.vm, t)?;
        if a.is_empty() { return Err(cx.vm.type_error("setActionHandler requires action")); }
        let action = cx.to_string(a[0])?.to_string();
        let cb = arg(a, 1);
        let (vm, h) = host_parts(cx)?;
        if let Some(o) = cb.as_obj().filter(|_| vm.is_callable(cb)) {
            h.media_playback.yt.media_session_handlers.insert(action, o);
        } else {
            h.media_playback.yt.media_session_handlers.remove(&action);
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, ms, "setPositionState", 0, |cx, t, a| {
        check_media_session(cx.vm, t)?;
        let state = arg(a, 0);
        let mut read = |key| -> JsResult<Option<f64>> {
            if state.is_nullish() { return Ok(None); }
            let v = prop(cx, state, key)?;
            if v.is_undefined() { Ok(None) } else { cx.to_number(v).map(Some) }
        };
        let duration = read("duration")?;
        let position = read("position")?;
        let rate = read("playbackRate")?;
        let value = match (duration, position, rate) {
            (None, None, None) => None,
            (Some(d), p, r) if d >= 0. && p.is_none_or(|v| v.is_finite() && v >= 0. && v <= d)
                && r.is_none_or(|v| v.is_finite() && v != 0.) => Some((d, p.unwrap_or(0.), r.unwrap_or(1.))),
            _ => return Err(cx.vm.type_error("Invalid MediaSession position state")),
        };
        with_host(cx, |_, h| { h.media_playback.yt.position = value; Ok(JsValue::UNDEFINED) })
    });
    method(vm, ms, "setCameraActive", 1, |cx, t, _| check_media_session(cx.vm, t).map(|()| JsValue::UNDEFINED));
    method(vm, ms, "setMicrophoneActive", 1, |cx, t, _| check_media_session(cx.vm, t).map(|()| JsValue::UNDEFINED));

    let class = vm.register_host_class(MEDIA_SESSION);
    let session = vm.alloc_host_object(Some(ms), class, 0, vec![]);
    crate::navigator_js::navigator_getter(vm, h, "mediaSession", JsValue::from_obj(session));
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
    let proto = with_host(cx, |vm, h| Ok(h.try_proto_for_realm(vm.current_realm(), "AudioContext")))?;
    let obj = cx.vm.alloc_ordinary(proto.or(Some(cx.vm.realm.object_proto)));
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
    let proto = define_interface(vm, h, "AudioContext", "EventTarget", audio_context_ctor);
    accessor(vm, proto, "currentTime", Some(|cx, _, _| {
        with_host(cx, |_, h| Ok(JsValue::number(h.clock.now() / 1000.0)))
    }), None);
    fn transition(cx: &mut JsContext, t: JsValue, state: &str) -> JsResult<JsValue> {
        Capability::run(cx, |cx| {
            if let Some(o) = t.as_obj() {
                let value = cx.vm.new_string(state);
                field(cx.vm, o, "state", value);
            }
            Ok(JsValue::UNDEFINED)
        })
    }
    method(vm, proto, "resume", 0, |cx, t, _| transition(cx, t, "running"));
    method(vm, proto, "suspend", 0, |cx, t, _| transition(cx, t, "suspended"));
    method(vm, proto, "close", 0, |cx, t, _| transition(cx, t, "closed"));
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
    let ctor = own(vm, proto, "constructor");
    let k = vm.atoms.intern("webkitAudioContext");
    vm.define_value(vm.global, k, ctor, PropFlags::HIDDEN);
}

// ----- TextTrackList Helper -----

pub(crate) fn wrap_text_track_list(vm: &mut Vm, h: &mut WebHost, node: NodeId) -> JsValue {
    if let Some(&obj) = h.media_playback.yt.text_track_lists.get(&node) {
        return JsValue::from_obj(obj);
    }
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    let val = h.alloc_with_proto(vm, HostClass::EventTargetObj, h.proto(vm, "EventTarget"), id, Vec::new());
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
    /// The embedder opts in only when it can present the returned frame.
    pub fn set_picture_in_picture_enabled(&mut self, enabled: bool) {
        self.host.media_playback.yt.pip_enabled = enabled;
        if !enabled { leave_pip(&mut self.host); }
    }

    pub fn picture_in_picture_frame(&self) -> Option<&makepad_web_types::media::VideoFrameSurface> {
        let (node, _) = self.host.media_playback.yt.pip?;
        self.host.media_playback.players.get(&node)?.current_frame.as_ref()
    }

    /// The title, artist and album for the OS now-playing display. Do not
    /// invoke script-defined getters when native chrome asks for metadata.
    pub fn media_session_metadata(&mut self) -> Option<[String; 3]> {
        let obj = self.host.media_playback.yt.media_session_metadata?;
        self.js.as_mut()?.with_context(None, |cx| {
            let mut fields = [String::new(), String::new(), String::new()];
            for (slot, key) in fields.iter_mut().zip(["title", "artist", "album"]) {
                let v = own(cx.vm, obj, key);
                if !v.is_object() && !v.is_nullish() { *slot = cx.to_string(v)?.to_string(); }
            }
            Ok(fields)
        }).ok()
    }

    /// The playback state and optional (duration, position, rate) in seconds.
    pub fn media_session_playback(&self) -> (&str, Option<(f64, f64, f64)>) {
        let yt = &self.host.media_playback.yt;
        (&yt.media_session_playback_state, yt.position)
    }

    /// Deliver a media key or OS transport command on the page's event loop.
    pub fn media_session_action(&mut self, action: &str, seek_time: Option<f64>, measurer: &mut dyn makepad_web_types::TextMeasurer) -> Events {
        let mut events = Vec::new();
        let Some(&handler) = self.host.media_playback.yt.media_session_handlers.get(action) else { return events };
        self.run_task_in(self.host.page.doc, &mut events, |cx| {
            let detail = cx.vm.new_object();
            let name = cx.vm.new_string(action);
            field(cx.vm, detail, "action", name);
            if let Some(t) = seek_time.filter(|v| v.is_finite() && *v >= 0.) {
                field(cx.vm, detail, if action == "seekto" { "seekTime" } else { "seekOffset" }, JsValue::number(t));
            }
            cx.call(JsValue::from_obj(handler), JsValue::UNDEFINED, &[JsValue::from_obj(detail)]).map(|_| ())
        });
        self.settle(measurer, &mut events);
        events
    }

    /// Updates `document.visibilityState` / `document.hidden` and fires `visibilitychange`
    /// when the visibility changes (e.g. on browser tab switch).
    pub fn set_visibility(&mut self, visible: bool, measurer: &mut dyn makepad_web_types::TextMeasurer) -> Events {
        let mut events = Vec::new();
        if self.host.media_playback.yt.page_visible == visible {
            return events;
        }
        // A listener can navigate or remove a later frame during dispatch.
        let frames: Vec<_> = self.host.frames.by_iframe.values()
            .filter(|f| f.active && f.hidden != Some(f.load_id)
                && crate::frame_proxy::top_context_of(&self.host, Some(f.iframe)).is_none())
            .map(|f| (f.iframe, f.doc, f.load_id)).collect();
        self.host.media_playback.yt.page_visible = visible;
        self.fire(Some(self.host.page.doc), "visibilitychange", "Event", true, false, Default::default(), &mut events);
        for (frame, doc, load) in frames {
            if self.host.frames.by_iframe.get(&frame).is_some_and(|f| f.active && f.doc == doc && f.load_id == load) {
                self.fire(Some(doc), "visibilitychange", "Event", true, false, Default::default(), &mut events);
            }
        }
        self.settle(measurer, &mut events);
        events
    }
}
