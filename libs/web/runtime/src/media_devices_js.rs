//! `navigator.mediaDevices` (`getUserMedia`, `enumerateDevices`, `getSupportedConstraints`,
//! `devicechange`), `MediaDeviceInfo`, `MediaStream` and `MediaStreamTrack`.
//!
//! `MediaStream` and `MediaStreamTrack` have one prototype each for WebRTC and WebAudio: a
//! wrapper's record is in `h.sub.rtc` (camera, microphone, remote and script-made streams) or, with
//! the `audio` feature, in `h.sub.audio` (`MediaStreamAudioDestinationNode.stream`). Both take their
//! ids from `h.fresh_id()`, so the two tables never share a key. A script-made stream in `h.sub.rtc`
//! may hold tracks of both.
//!
//! Privacy: `navigator.mediaDevices` exists only in a secure context; before a grant
//! `enumerateDevices()` lists at most one blank camera and microphone; a camera or microphone
//! opens only after the user's answer to `RuntimeEvent::MediaPermissionPrompt` (or a persisted
//! `AllowOrigin`). All of it is for the document that asks: the frames above it must let it use
//! the feature, and the grants are those of its own origin, never the page's.

use crate::js_host::{accessor, arg, field, internal, method, slot_attributes, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal, new_proto};
use crate::rtc_js::{
    asked_kinds, engine, mirror_grants_of, new_plain, new_target, open_as, open_capture, origin, promise_note, set_extra,
    Owner, PendingGum, RtcNote, StreamRec, TrackRec,
};
use crate::events_js::event_handlers;
use crate::fetch_js::Capability;
use crate::RuntimeEvent;
use makepad_js::error::{JsException, JsResult};
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_rtc::{FilteredMediaDeviceInfo, MediaStream, MediaStreamTrack, RtcError, TrackKind, TrackReadyState, TrackSettings};
use makepad_web_types::rtc::{AudioCaptureParams, MediaDeviceKind, MediaDevicePolicy, VideoCaptureParams};
use std::sync::Arc;

// ----- Wrappers -----

/// The wrapper of `track` (one per track), made on first use.
pub(crate) fn wrap_track(vm: &mut Vm, h: &mut WebHost, track: Arc<MediaStreamTrack>, local: bool) -> (u64, ObjId) {
    if let Some(&tid) = h.sub.rtc.track_ids.get(&track.id()) {
        if let Some((obj, ..)) = any_track(h, tid) { return (tid, obj); }
    }
    let proto = h.proto(vm, "MediaStreamTrack");
    let (tid, obj) = new_target(vm, h, proto, Owner::Track, JsValue::UNDEFINED);
    let (ended_seen, muted_seen) = (track.ready_state() == TrackReadyState::Ended, track.muted());
    h.sub.rtc.track_ids.insert(track.id(), tid);
    h.sub.rtc.tracks.insert(tid, TrackRec { obj, track, local, ended_seen, muted_seen });
    (tid, obj)
}

/// A new `MediaStream` wrapper over the track wrappers `tids`; `extra` keeps them alive.
pub(crate) fn new_stream_obj(vm: &mut Vm, h: &mut WebHost, proto: ObjId, id: String, tids: Vec<u64>) -> (u64, ObjId) {
    let objs = track_objs(h, &tids);
    let arr = vm.new_array(objs);
    let (sid, obj) = new_target(vm, h, proto, Owner::Stream, JsValue::from_obj(arr));
    h.sub.rtc.streams.insert(sid, StreamRec { obj, id, tracks: tids });
    (sid, obj)
}

/// Transfer a local capture into the stream and track wrappers.
pub(crate) fn wrap_capture(vm: &mut Vm, h: &mut WebHost, stream: MediaStream) -> JsValue {
    let (id, tracks) = stream.into_parts();
    let tids = tracks.into_iter().map(|t| wrap_track(vm, h, t, true).0).collect();
    let proto = h.proto(vm, "MediaStream");
    JsValue::from_obj(new_stream_obj(vm, h, proto, id, tids).1)
}

fn track_objs(h: &WebHost, tids: &[u64]) -> Vec<JsValue> {
    tids.iter().filter_map(|&t| any_track(h, t)).map(|(obj, _, _)| JsValue::from_obj(obj)).collect()
}

/// The wrapper, kind and liveness of an RTC or WebAudio track.
fn any_track(h: &WebHost, id: u64) -> Option<(ObjId, TrackKind, bool)> {
    if let Some(t) = h.sub.rtc.tracks.get(&id) { return Some((t.obj, t.track.kind(), t.track.ready_state() == TrackReadyState::Live)); }
    #[cfg(feature = "audio")]
    if let Some(t) = h.sub.audio.tracks.get(&id) { return Some((t.obj, TrackKind::Audio, !t.ended.load(std::sync::atomic::Ordering::Acquire))); }
    None
}

/// Replaces an RTC stream's track list (and the array keeping their wrappers alive).
pub(crate) fn set_stream_tracks(vm: &mut Vm, h: &mut WebHost, sid: u64, tids: Vec<u64>) {
    let Some(obj) = h.sub.rtc.streams.get(&sid).map(|s| s.obj) else { return };
    let arr = vm.new_array(track_objs(h, &tids));
    set_extra(vm, obj, JsValue::from_obj(arr));
    if let Some(s) = h.sub.rtc.streams.get_mut(&sid) { s.tracks = tids; }
}

// ----- WebRTC or WebAudio receivers -----

#[derive(Clone, Copy)]
enum S { Rtc(u64), #[cfg(feature = "audio")] Audio(u64) }
#[derive(Clone, Copy)]
enum T { Rtc(u64), #[cfg(feature = "audio")] Audio(u64) }

/// The RTC id, or `None` for a WebAudio one (no `else` arm to warn about without `audio`).
fn rtc_of(id: impl Into<Option<u64>>) -> Option<u64> { id.into() }
impl From<S> for Option<u64> { fn from(s: S) -> Self { match s { S::Rtc(i) => Some(i), #[cfg(feature = "audio")] S::Audio(_) => None } } }
impl From<T> for Option<u64> { fn from(t: T) -> Self { match t { T::Rtc(i) => Some(i), #[cfg(feature = "audio")] T::Audio(_) => None } } }

fn this_stream(cx: &mut JsContext, t: JsValue) -> JsResult<S> {
    let (vm, h) = host_parts(cx)?;
    let id = h.try_id(vm, t, HostClass::EventTargetObj);
    if let Some(id) = id.filter(|id| h.sub.rtc.streams.contains_key(id)) { return Ok(S::Rtc(id)); }
    #[cfg(feature = "audio")]
    if let Some(id) = id.filter(|id| h.sub.audio.streams.contains_key(id)) { return Ok(S::Audio(id)); }
    Err(vm.type_error("Illegal invocation"))
}

fn this_track(cx: &mut JsContext, t: JsValue) -> JsResult<T> {
    with_host(cx, |vm, h| track_of(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation")))
}

fn track_of(vm: &Vm, h: &WebHost, t: JsValue) -> Option<T> {
    let id = h.try_id(vm, t, HostClass::EventTargetObj)?;
    if h.sub.rtc.tracks.contains_key(&id) { return Some(T::Rtc(id)); }
    #[cfg(feature = "audio")]
    if h.sub.audio.tracks.contains_key(&id) { return Some(T::Audio(id)); }
    None
}

fn rtc_track(h: &WebHost, id: u64) -> Arc<MediaStreamTrack> { h.sub.rtc.tracks[&id].track.clone() }

/// The track behind `v` as a connection sends it, when `v` is a `MediaStreamTrack`.
pub(crate) fn sendable_track(vm: &Vm, h: &mut WebHost, v: JsValue) -> Option<Arc<MediaStreamTrack>> {
    match track_of(vm, h, v)? {
        T::Rtc(id) => Some(rtc_track(h, id)),
        #[cfg(feature = "audio")]
        T::Audio(id) => Some(crate::rtc_webaudio::engine_track(h, id)),
    }
}

/// The id of the stream `v`, when it is a `MediaStream`.
pub(crate) fn stream_id(vm: &Vm, h: &WebHost, v: JsValue) -> Option<String> {
    let id = h.try_id(vm, v, HostClass::EventTargetObj)?;
    if let Some(s) = h.sub.rtc.streams.get(&id) { return Some(s.id.clone()); }
    #[cfg(feature = "audio")]
    if let Some(s) = h.sub.audio.streams.get(&id) { return Some(s.id.clone()); }
    None
}

/// The stream's track wrappers, of `kind` only when given.
fn stream_tracks(h: &WebHost, s: S, kind: Option<TrackKind>) -> Vec<JsValue> {
    match s {
        S::Rtc(id) => h.sub.rtc.streams[&id].tracks.iter().filter_map(|&t| any_track(h, t))
            .filter(|t| kind.is_none_or(|k| t.1 == k)).map(|t| JsValue::from_obj(t.0)).collect(),
        #[cfg(feature = "audio")]
        S::Audio(_) if kind == Some(TrackKind::Video) => Vec::new(),
        #[cfg(feature = "audio")]
        S::Audio(id) => h.sub.audio.streams[&id].tracks.iter().filter_map(|t| h.sub.audio.tracks.get(t)).map(|t| JsValue::from_obj(t.obj)).collect(),
    }
}

fn track_list(cx: &mut JsContext, t: JsValue, kind: Option<TrackKind>) -> JsResult<JsValue> {
    let s = this_stream(cx, t)?;
    with_host(cx, |vm, h| { let v = stream_tracks(h, s, kind); Ok(JsValue::from_obj(vm.new_array(v))) })
}

fn track_id_string(h: &WebHost, t: T) -> String {
    match t {
        T::Rtc(id) => h.sub.rtc.tracks[&id].track.id_string(),
        #[cfg(feature = "audio")]
        T::Audio(id) => h.sub.audio.tracks[&id].id.clone(),
    }
}

/// A WebAudio track's `enabled`, `muted` or `ended` flag.
#[cfg(feature = "audio")]
fn audio_flag(h: &WebHost, id: u64, which: u8) -> &std::sync::atomic::AtomicBool {
    let r = &h.sub.audio.tracks[&id];
    match which { 0 => &r.enabled, 1 => &r.muted, _ => &r.ended }
}

fn track_bool(cx: &mut JsContext, t: JsValue, which: u8) -> JsResult<bool> {
    let tr = this_track(cx, t)?;
    with_host(cx, |_, h| Ok(match tr {
        T::Rtc(id) => {
            let t = &h.sub.rtc.tracks[&id].track;
            match which { 0 => t.enabled(), 1 => t.muted(), _ => t.ready_state() == TrackReadyState::Ended }
        }
        #[cfg(feature = "audio")]
        T::Audio(id) => audio_flag(h, id, which).load(std::sync::atomic::Ordering::Acquire),
    }))
}

// ----- MediaStream -----

fn stream_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    cx.with_temp_roots(|cx| {
        let proto = new_proto(cx, "MediaStream")?;
        cx.root(JsValue::from_obj(proto));
        let src = arg(a, 0);
        let mut items: Vec<JsValue> = Vec::new();
        if src.is_object() {
            let len = cx.get_named(src, "length")?;
            let list = if len.is_undefined() {
                let get = cx.get_named(src, "getTracks")?;
                cx.call(get, src, &[])?
            } else { src };
            cx.root(list);
            let n = cx.get_named(list, "length")?;
            for i in 0..cx.to_uint32(n)? as usize { items.push(cx.get_index(list, i)?); cx.root(items[i]); }
        }
        let (vm, h) = host_parts(cx)?;
        let mut ids: Vec<u64> = Vec::new();
        for &t in &items {
            let id = h.try_id(vm, t, HostClass::EventTargetObj).filter(|&id| any_track(h, id).is_some());
            if let Some(id) = id.filter(|id| !ids.contains(id)) { ids.push(id); }
        }
        let id = makepad_web_rtc::MediaStream::new().id().to_string();
        Ok(JsValue::from_obj(new_stream_obj(vm, h, proto, id, ids).1))
    })
}

/// `addTrack` / `removeTrack` on an RTC stream.
fn edit_stream(cx: &mut JsContext, t: JsValue, track: JsValue, add: bool) -> JsResult<JsValue> {
    let s = this_stream(cx, t)?;
    let (vm, h) = host_parts(cx)?;
    let tid = match track_of(vm, h, track) {
        Some(T::Rtc(tid)) => tid,
        #[cfg(feature = "audio")]
        Some(T::Audio(tid)) => tid,
        None => return Err(vm.type_error("not a MediaStreamTrack")),
    };
    let Some(sid) = rtc_of(s) else { return Ok(JsValue::UNDEFINED) };
    let mut tids = h.sub.rtc.streams[&sid].tracks.clone();
    let had = tids.contains(&tid);
    if add && !had { tids.push(tid); } else if !add && had { tids.retain(|&x| x != tid); } else { return Ok(JsValue::UNDEFINED); }
    set_stream_tracks(vm, h, sid, tids);
    Ok(JsValue::UNDEFINED)
}

fn stream_clone(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let s = this_stream(cx, t)?;
    let (vm, h) = host_parts(cx)?;
    let proto = h.proto(vm, "MediaStream");
    match s {
        S::Rtc(sid) => {
            let src: Vec<(Arc<MediaStreamTrack>, bool)> = h.sub.rtc.streams[&sid].tracks.iter()
                .filter_map(|t| h.sub.rtc.tracks.get(t)).map(|t| (t.track.clone(), t.local)).collect();
            let mut tids = Vec::new();
            for (track, local) in src {
                let (tid, obj) = wrap_track(vm, h, Arc::new(track.clone_track()), local);
                vm.temp_roots.push(JsValue::from_obj(obj));
                tids.push(tid);
            }
            #[cfg(feature = "audio")]
            for track in h.sub.rtc.streams[&sid].tracks.clone() {
                if !h.sub.audio.tracks.contains_key(&track) { continue; }
                let copy = crate::audio_js::clone_track(vm, h, track);
                vm.temp_roots.push(copy);
                tids.extend(h.try_id(vm, copy, HostClass::EventTargetObj));
            }
            let n = tids.len();
            let id = makepad_web_rtc::MediaStream::new().id().to_string();
            let obj = new_stream_obj(vm, h, proto, id, tids).1;
            for _ in 0..n { vm.temp_roots.pop(); }
            Ok(JsValue::from_obj(obj))
        }
        #[cfg(feature = "audio")]
        S::Audio(sid) => {
            let ids = h.sub.audio.streams[&sid].tracks.clone();
            Ok(crate::audio_js::new_stream_from_tracks(vm, h, proto, ids))
        }
    }
}

fn install_stream(vm: &mut Vm, h: &mut WebHost) {
    let s = define_interface(vm, h, "MediaStream", "EventTarget", stream_ctor);
    accessor(vm, s, "id", Some(|cx, t, _| {
        let s = this_stream(cx, t)?;
        let id = with_host(cx, |_, h| Ok(match s {
            S::Rtc(id) => h.sub.rtc.streams[&id].id.clone(),
            #[cfg(feature = "audio")]
            S::Audio(id) => h.sub.audio.streams[&id].id.clone(),
        }))?;
        Ok(cx.vm.new_string(&id))
    }), None);
    accessor(vm, s, "active", Some(|cx, t, _| {
        let s = this_stream(cx, t)?;
        with_host(cx, |_, h| Ok(JsValue::from_bool(match s {
            S::Rtc(id) => h.sub.rtc.streams[&id].tracks.iter().any(|&t| any_track(h, t).is_some_and(|t| t.2)),
            #[cfg(feature = "audio")]
            S::Audio(id) => h.sub.audio.streams[&id].tracks.iter().filter_map(|t| h.sub.audio.tracks.get(t))
                .any(|t| !t.ended.load(std::sync::atomic::Ordering::Acquire)),
        })))
    }), None);
    method(vm, s, "getTracks", 0, |cx, t, _| track_list(cx, t, None));
    method(vm, s, "getAudioTracks", 0, |cx, t, _| track_list(cx, t, Some(TrackKind::Audio)));
    method(vm, s, "getVideoTracks", 0, |cx, t, _| track_list(cx, t, Some(TrackKind::Video)));
    method(vm, s, "getTrackById", 1, |cx, t, a| {
        let want = cx.to_string(arg(a, 0))?.to_string();
        let s = this_stream(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        for v in stream_tracks(h, s, None) {
            if track_of(vm, h, v).is_some_and(|tr| track_id_string(h, tr) == want) { return Ok(v); }
        }
        Ok(JsValue::NULL)
    });
    method(vm, s, "addTrack", 1, |cx, t, a| edit_stream(cx, t, arg(a, 0), true));
    method(vm, s, "removeTrack", 1, |cx, t, a| edit_stream(cx, t, arg(a, 0), false));
    method(vm, s, "clone", 0, |cx, t, _| stream_clone(cx, t));
    event_handlers!(vm, s; "addtrack", "removetrack");
}

// ----- MediaStreamTrack -----

fn settings_obj(vm: &mut Vm, s: &TrackSettings) -> JsValue {
    let o = vm.new_object();
    if !s.device_id.is_empty() { let v = vm.new_string(&s.device_id); field(vm, o, "deviceId", v); }
    if !s.group_id.is_empty() { let v = vm.new_string(&s.group_id); field(vm, o, "groupId", v); }
    for (k, v) in [("width", s.width), ("height", s.height), ("frameRate", s.frame_rate), ("sampleRate", s.sample_rate)] {
        if let Some(v) = v { field(vm, o, k, JsValue::number(f64::from(v))); }
    }
    if let (Some(w), Some(ht)) = (s.width, s.height) {
        if ht > 0 { field(vm, o, "aspectRatio", JsValue::number(f64::from(w) / f64::from(ht))); }
    }
    if let Some(c) = s.channel_count { field(vm, o, "channelCount", JsValue::number(f64::from(c))); }
    if let Some(e) = s.echo_cancellation { field(vm, o, "echoCancellation", JsValue::from_bool(e)); }
    JsValue::from_obj(o)
}

/// `getSettings()` (0), `getCapabilities()` (1) or `getConstraints()` (2).
fn track_info(cx: &mut JsContext, t: JsValue, which: u8) -> JsResult<JsValue> {
    let tr = this_track(cx, t)?;
    let (vm, h) = host_parts(cx)?;
    let Some(id) = rtc_of(tr) else { return Ok(JsValue::from_obj(vm.new_object())) };
    let track = rtc_track(h, id);
    Ok(match which {
        0 => settings_obj(vm, &track.settings()),
        1 => {
            let c = track.capabilities();
            let o = vm.new_object();
            let range = |vm: &mut Vm, lo: u32, hi: u32| {
                let r = vm.new_object();
                field(vm, r, "min", JsValue::number(f64::from(lo)));
                field(vm, r, "max", JsValue::number(f64::from(hi)));
                JsValue::from_obj(r)
            };
            if track.kind() == TrackKind::Video {
                let (w, ht, f) = (range(vm, c.min_width, c.max_width), range(vm, c.min_height, c.max_height), range(vm, 0, c.max_fps));
                for (k, v) in [("width", w), ("height", ht), ("frameRate", f)] { field(vm, o, k, v); }
            } else {
                let (sr, ch) = (range(vm, c.sample_rate, c.sample_rate), range(vm, 1, u32::from(c.channel_count.max(1))));
                for (k, v) in [("sampleRate", sr), ("channelCount", ch)] { field(vm, o, k, v); }
                let ec = vm.new_array(vec![JsValue::TRUE, JsValue::FALSE]);
                field(vm, o, "echoCancellation", JsValue::from_obj(ec));
            }
            JsValue::from_obj(o)
        }
        _ => {
            let c = track.constraints();
            let o = vm.new_object();
            if let Some(d) = &c.device_id { let v = vm.new_string(d); field(vm, o, "deviceId", v); }
            for (k, v) in [("width", c.ideal_width), ("height", c.ideal_height), ("frameRate", c.ideal_fps)] {
                if let Some(v) = v { field(vm, o, k, JsValue::number(f64::from(v))); }
            }
            if let Some(e) = c.echo_cancellation { field(vm, o, "echoCancellation", JsValue::from_bool(e)); }
            JsValue::from_obj(o)
        }
    })
}

fn apply_constraints(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let tr = this_track(cx, t)?;
    let c = arg(a, 0);
    let mut p = VideoCaptureParams::default();
    if c.is_object() {
        let w = cx.get_named(c, "width")?;
        let (i, lo, hi) = num_constraint(cx, w)?;
        (p.ideal_width, p.min_width, p.max_width) = (i.unwrap_or(p.ideal_width), lo, hi);
        let ht = cx.get_named(c, "height")?;
        let (i, lo, hi) = num_constraint(cx, ht)?;
        (p.ideal_height, p.min_height, p.max_height) = (i.unwrap_or(p.ideal_height), lo, hi);
        let f = cx.get_named(c, "frameRate")?;
        if let (Some(fps), _, _) = num_constraint(cx, f)? { p.ideal_fps = fps; }
    }
    promise_note(cx, move |_, h| {
        let Some(id) = rtc_of(tr) else { return Ok(JsValue::UNDEFINED) };
        let track = rtc_track(h, id);
        let Some(src) = track.video_source() else { return Ok(JsValue::UNDEFINED) };
        if track.ready_state() == TrackReadyState::Ended { return Ok(JsValue::UNDEFINED); }
        src.apply_constraints(&p).map(|_| JsValue::UNDEFINED).map_err(RtcError::OverconstrainedError)
    })
}

fn install_track(vm: &mut Vm, h: &mut WebHost) {
    let tr = define_interface(vm, h, "MediaStreamTrack", "EventTarget", illegal);
    accessor(vm, tr, "kind", Some(|cx, t, _| {
        let tr = this_track(cx, t)?;
        let k = with_host(cx, |_, h| Ok(match tr { T::Rtc(id) => h.sub.rtc.tracks[&id].track.kind().as_str(), #[cfg(feature = "audio")] T::Audio(_) => "audio" }))?;
        Ok(cx.vm.new_string(k))
    }), None);
    accessor(vm, tr, "label", Some(|cx, t, _| {
        let tr = this_track(cx, t)?;
        let l = with_host(cx, |_, h| Ok(match tr { T::Rtc(id) => h.sub.rtc.tracks[&id].track.label().to_string(), #[cfg(feature = "audio")] T::Audio(_) => String::new() }))?;
        Ok(cx.vm.new_string(&l))
    }), None);
    accessor(vm, tr, "id", Some(|cx, t, _| {
        let tr = this_track(cx, t)?;
        let s = with_host(cx, |_, h| Ok(track_id_string(h, tr)))?;
        Ok(cx.vm.new_string(&s))
    }), None);
    accessor(vm, tr, "enabled", Some(|cx, t, _| Ok(JsValue::from_bool(track_bool(cx, t, 0)?))), Some(|cx, t, a| {
        let tr = this_track(cx, t)?;
        let on = cx.vm.truthy(arg(a, 0));
        let (_, h) = host_parts(cx)?;
        match tr {
            T::Rtc(id) => h.sub.rtc.tracks[&id].track.set_enabled(on),
            #[cfg(feature = "audio")]
            T::Audio(id) => {
                audio_flag(h, id, 0).store(on, std::sync::atomic::Ordering::Release);
                if let Some((_, sent)) = h.sub.rtc.web_audio.get(&id) { sent.set_enabled(on); }
            }
        }
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, tr, "muted", Some(|cx, t, _| Ok(JsValue::from_bool(track_bool(cx, t, 1)?))), None);
    accessor(vm, tr, "readyState", Some(|cx, t, _| {
        let ended = track_bool(cx, t, 2)?;
        Ok(cx.vm.new_string(if ended { "ended" } else { "live" }))
    }), None);
    accessor(vm, tr, "contentHint", Some(|cx, _, _| Ok(cx.vm.new_string(""))), Some(|_, _, _| Ok(JsValue::UNDEFINED)));
    method(vm, tr, "stop", 0, |cx, t, _| {
        let tr = this_track(cx, t)?;
        let (_, h) = host_parts(cx)?;
        match tr {
            T::Rtc(id) => {
                let r = h.sub.rtc.tracks.get_mut(&id).expect("checked receiver");
                r.ended_seen = true; // script stopping a track fires no `ended`
                r.track.stop();
                h.sub.rtc.capture_dirty = true;
            }
            #[cfg(feature = "audio")]
            T::Audio(id) => {
                audio_flag(h, id, 2).store(true, std::sync::atomic::Ordering::Release);
                if let Some((_, sent)) = h.sub.rtc.web_audio.get(&id) { sent.stop(); }
            }
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, tr, "clone", 0, |cx, t, _| {
        let tr = this_track(cx, t)?;
        with_host(cx, |vm, h| match tr {
            T::Rtc(id) => {
                let (track, local) = (h.sub.rtc.tracks[&id].track.clone(), h.sub.rtc.tracks[&id].local);
                Ok(JsValue::from_obj(wrap_track(vm, h, Arc::new(track.clone_track()), local).1))
            }
            #[cfg(feature = "audio")]
            T::Audio(id) => Ok(crate::audio_js::clone_track(vm, h, id)),
        })
    });
    method(vm, tr, "getSettings", 0, |cx, t, _| track_info(cx, t, 0));
    method(vm, tr, "getCapabilities", 0, |cx, t, _| track_info(cx, t, 1));
    method(vm, tr, "getConstraints", 0, |cx, t, _| track_info(cx, t, 2));
    method(vm, tr, "applyConstraints", 0, apply_constraints);
    event_handlers!(vm, tr; "ended", "mute", "unmute");
}

/// `MediaStream` and `MediaStreamTrack`, shared by WebRTC and WebAudio.
pub(crate) fn install_streams(vm: &mut Vm, h: &mut WebHost) {
    install_stream(vm, h);
    install_track(vm, h);
    let event = define_interface(vm, h, "MediaStreamTrackEvent", "Event", |cx, _, a| {
        crate::rtc_events_js::construct(cx, a, 2, |cx, init| {
            let track = crate::rtc_js::required(cx, init, "track")?;
            this_track(cx, track)?;
            Ok(vec![("track", track)])
        })
    });
    slot_attributes!(vm, event, "track");
}

// ----- Constraints -----

fn opt_u32(cx: &mut JsContext, o: JsValue, key: &str) -> JsResult<Option<u32>> {
    let v = cx.get_named(o, key)?;
    if v.is_undefined() { Ok(None) } else { Ok(Some(cx.to_number(v)?.clamp(0.0, f64::from(u32::MAX)) as u32)) }
}

/// `(ideal, min, max)` of a numeric constraint: a number, or `{ideal, exact, min, max}`.
fn num_constraint(cx: &mut JsContext, v: JsValue) -> JsResult<(Option<u32>, Option<u32>, Option<u32>)> {
    if v.is_undefined() { return Ok((None, None, None)); }
    if !v.is_object() { return Ok((Some(cx.to_number(v)?.clamp(0.0, f64::from(u32::MAX)) as u32), None, None)); }
    let exact = opt_u32(cx, v, "exact")?;
    let ideal = opt_u32(cx, v, "ideal")?.or(exact);
    Ok((ideal, opt_u32(cx, v, "min")?.or(exact), opt_u32(cx, v, "max")?.or(exact)))
}

fn bool_constraint(cx: &mut JsContext, o: JsValue, key: &str) -> JsResult<Option<bool>> {
    let v = cx.get_named(o, key)?;
    if v.is_undefined() { return Ok(None); }
    if !v.is_object() { return Ok(Some(cx.vm.truthy(v))); }
    for k in ["exact", "ideal"] {
        let x = cx.get_named(v, k)?;
        if !x.is_undefined() { return Ok(Some(cx.vm.truthy(x))); }
    }
    Ok(None)
}

/// A `deviceId` constraint: a string, or `{exact | ideal}` (an array's first entry).
fn device_constraint(cx: &mut JsContext, o: JsValue) -> JsResult<Option<String>> {
    let mut v = cx.get_named(o, "deviceId")?;
    if v.is_object() {
        let exact = cx.get_named(v, "exact")?;
        v = if exact.is_undefined() { cx.get_named(v, "ideal")? } else { exact };
    }
    if v.is_object() { v = cx.get_index(v, 0)?; }
    if v.is_nullish() { return Ok(None); }
    let s = cx.to_string(v)?.to_string();
    Ok((!s.is_empty()).then_some(s))
}

struct Want { video: Option<VideoCaptureParams>, audio: Option<AudioCaptureParams> }

fn parse_constraints(cx: &mut JsContext, c: JsValue, display: bool) -> JsResult<Want> {
    if display && c.is_nullish() {
        return Ok(Want { video: Some(VideoCaptureParams::default()), audio: None });
    }
    if !c.is_object() { return Err(cx.vm.type_error("expected media constraints dictionary")); }
    let v = cx.get_named(c, "video")?;
    let video = if v.is_object() {
        let mut p = VideoCaptureParams::default();
        let w = cx.get_named(v, "width")?;
        let (i, lo, hi) = num_constraint(cx, w)?;
        (p.ideal_width, p.min_width, p.max_width) = (i.unwrap_or(p.ideal_width), lo, hi);
        let ht = cx.get_named(v, "height")?;
        let (i, lo, hi) = num_constraint(cx, ht)?;
        (p.ideal_height, p.min_height, p.max_height) = (i.unwrap_or(p.ideal_height), lo, hi);
        let f = cx.get_named(v, "frameRate")?;
        if let (Some(fps), _, _) = num_constraint(cx, f)? { p.ideal_fps = fps.max(1); }
        p.raw_device_id = device_constraint(cx, v)?;
        Some(p)
    } else if cx.vm.truthy(v) || (display && v.is_undefined()) { Some(VideoCaptureParams::default()) } else { None };
    if display && video.is_none() { return Err(cx.vm.type_error("getDisplayMedia requires video")); }
    let a = cx.get_named(c, "audio")?;
    let audio = if a.is_object() {
        let mut p = AudioCaptureParams::default();
        if let Some(b) = bool_constraint(cx, a, "echoCancellation")? { p.echo_cancellation = b; }
        if let Some(b) = bool_constraint(cx, a, "noiseSuppression")? { p.noise_suppression = b; }
        if let Some(b) = bool_constraint(cx, a, "autoGainControl")? { p.auto_gain_control = b; }
        let ch = cx.get_named(a, "channelCount")?;
        if let (Some(n), _, _) = num_constraint(cx, ch)? { p.channel_count = n.clamp(1, 2) as u8; }
        p.raw_device_id = device_constraint(cx, a)?;
        Some(p)
    } else if cx.vm.truthy(a) { Some(AudioCaptureParams::default()) } else { None };
    if video.is_none() && audio.is_none() {
        return Err(cx.vm.type_error("getUserMedia needs audio or video"));
    }
    Ok(Want { video, audio })
}

// ----- navigator.mediaDevices -----

/// The document that calls a method of the `MediaDevices` `t`. Windows of the page's origin share
/// the page's object; a frame of another origin has one of its own.
fn devices_this(cx: &mut JsContext, t: JsValue) -> JsResult<NodeId> {
    let (vm, h) = host_parts(cx)?;
    let id = h.try_id(vm, t, HostClass::EventTargetObj);
    let proto = t.as_obj().and_then(|o| vm.object_proto(o));
    if id.is_none() || t.as_obj() != h.sub.rtc.devices && !proto.is_some_and(|p| h.is_proto_any_realm("MediaDevices", p)) {
        return Err(vm.type_error("Illegal invocation"));
    }
    let doc = crate::frames_nav::caller_doc(vm, h).or_else(|| crate::frames_nav::realm_doc(vm, h)).unwrap_or(h.page.doc);
    if !h.is_active_doc(doc) { return Err(h.dom_exception(vm, "InvalidStateError", "The document is not fully active")); }
    Ok(doc)
}

/// Refuses `doc` a device that the frames above it keep from it, or that needs a secure context.
fn allowed(h: &WebHost, doc: NodeId, kinds: &[MediaDeviceKind]) -> Result<(), RtcError> {
    let refused = |what: &str| Err(RtcError::NotAllowedError(what.into()));
    if kinds.iter().any(|&k| !h.policy_allows(doc, feature(k))) { return refused("The permissions policy of this document does not allow it"); }
    let secure = (doc == h.page.doc || h.doc_policy(doc).secure) && makepad_web_rtc::is_secure_context(&h.document_origin(doc).to_string());
    if !secure && h.config.media_device_policy != MediaDevicePolicy::AllowAllForTests { return refused("Media capture needs a secure context"); }
    Ok(())
}

/// The policy-controlled feature that guards devices of kind `k`.
fn feature(k: MediaDeviceKind) -> &'static str {
    match k {
        MediaDeviceKind::AudioInput | MediaDeviceKind::AudioOutput => "microphone",
        MediaDeviceKind::VideoInput => "camera",
        MediaDeviceKind::Display => "display-capture",
    }
}

fn get_user_media(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let doc = devices_this(cx, t)?;
    let Want { mut video, mut audio } = match parse_constraints(cx, arg(a, 0), false) {
        Ok(w) => w,
        Err(e @ JsException::Thrown(_)) => return Capability::from_result(cx, Err(e)),
        Err(e) => return Err(e),
    };
    let cap = Capability::new(cx)?;
    let (vm, h) = host_parts(cx)?;
    let kinds = asked_kinds(&video, &audio);
    if let Err(e) = allowed(h, doc, &kinds) {
        h.sub.rtc.notes.push_back(RtcNote::Settle(cap, Err(e)));
        return Ok(cap.value());
    }
    let o = h.document_origin(doc).to_string();
    // Script names the per-origin opaque ids `enumerateDevices()` gave it; the host the raw ones.
    for id in video.iter_mut().map(|p| &mut p.raw_device_id).chain(audio.iter_mut().map(|p| &mut p.raw_device_id)) {
        *id = id.take().and_then(|opaque| engine(h).privacy().resolve_raw_device_id(&o, &opaque).map(str::to_owned));
    }
    let res = if h.config.media_device_policy == MediaDevicePolicy::AllowAllForTests {
        Some(open_capture(vm, h, &o, video.clone(), audio.clone()))
    } else if h.config.media_device_host.is_none() {
        Some(Err(RtcError::NotAllowedError("Camera and microphone access is not available".into())))
    } else {
        let denied = mirror_grants_of(h, &o);
        if kinds.iter().any(|k| denied.contains(k)) {
            Some(Err(RtcError::NotAllowedError("Permission denied".into())))
        } else if kinds.iter().all(|&k| engine(h).privacy().has_grant(&o, k)) {
            Some(open_capture(vm, h, &o, video.clone(), audio.clone()))
        } else { None }
    };
    match res {
        Some(r) => h.sub.rtc.notes.push_back(RtcNote::Settle(cap, r)),
        None => {
            let r = &mut h.sub.rtc;
            r.next_request += 1;
            let request_id = r.next_request;
            let (a, v) = (audio.is_some(), video.is_some());
            r.prompts.insert(request_id, PendingGum { cap, origin: o.clone(), video, audio });
            h.events_out.push(RuntimeEvent::MediaPermissionPrompt { request_id, origin: o, audio: a, video: v });
        }
    }
    Ok(cap.value())
}

fn get_display_media(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let doc = devices_this(cx, t)?;
    let constraints = match parse_constraints(cx, arg(a, 0), true) {
        Ok(w) => w,
        Err(e @ JsException::Thrown(_)) => return Capability::from_result(cx, Err(e)),
        Err(e) => return Err(e),
    };
    promise_note(cx, |vm, h| {
        allowed(h, doc, &[MediaDeviceKind::Display])?;
        // Use the same trusted-input timestamp and five-second lifetime as clipboard access.
        if h.clock.now() - h.sub.edit.st.last_user_activation_ms > 5000.0 {
            return Err(RtcError::NotAllowedError("display capture requires transient user activation".into()));
        }
        let wake = h.config.wake.clone().unwrap_or_else(|| Arc::new(|| {}));
        let mut video = constraints.video.expect("display constraints require video");
        let mut audio = constraints.audio;
        // The host chooses the display surface. Device IDs supplied by script cannot select it.
        video.raw_device_id = None;
        if let Some(a) = &mut audio { a.raw_device_id = None; }
        let o = h.document_origin(doc).to_string();
        let remembered = h.config.media_device_host.as_ref().and_then(|host| host.cached_permission(&o, MediaDeviceKind::Display));
        if let Some(scope) = remembered.filter(|_| o != origin(h)) { engine(h).privacy_mut().record_grant(&o, MediaDeviceKind::Display, scope); }
        let stream = open_as(h, &o, &[MediaDeviceKind::Display], |e| e.open_display_capture(video, audio, wake))?;
        Ok(wrap_capture(vm, h, stream))
    })
}

fn kind_str(k: MediaDeviceKind) -> &'static str {
    match k { MediaDeviceKind::AudioInput => "audioinput", MediaDeviceKind::VideoInput | MediaDeviceKind::Display => "videoinput", MediaDeviceKind::AudioOutput => "audiooutput" }
}

fn device_info(vm: &mut Vm, h: &mut WebHost, d: FilteredMediaDeviceInfo) -> JsValue {
    let slots = vec![vm.new_string(&d.device_id), vm.new_string(kind_str(d.kind)), vm.new_string(&d.label), vm.new_string(&d.group_id)];
    new_plain(vm, h, "MediaDeviceInfo", |c| c.device, 0, slots)
}

fn info_slot(cx: &mut JsContext, t: JsValue, i: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let c = h.sub.rtc.classes.expect("rtc installed").device;
    if dyn_id(vm, t, c).is_none() { return Err(vm.type_error("Illegal invocation")); }
    Ok(internal(vm, t, i))
}

fn install_device_info(vm: &mut Vm, h: &mut WebHost) {
    let info = define_interface(vm, h, "MediaDeviceInfo", "", illegal);
    accessor(vm, info, "deviceId", Some(|cx, t, _| info_slot(cx, t, 0)), None);
    accessor(vm, info, "kind", Some(|cx, t, _| info_slot(cx, t, 1)), None);
    accessor(vm, info, "label", Some(|cx, t, _| info_slot(cx, t, 2)), None);
    accessor(vm, info, "groupId", Some(|cx, t, _| info_slot(cx, t, 3)), None);
    method(vm, info, "toJSON", 0, |cx, t, _| {
        let vals = [info_slot(cx, t, 0)?, info_slot(cx, t, 1)?, info_slot(cx, t, 2)?, info_slot(cx, t, 3)?];
        let o = cx.vm.new_object();
        for (k, v) in ["deviceId", "kind", "label", "groupId"].into_iter().zip(vals) { field(cx.vm, o, k, v); }
        Ok(JsValue::from_obj(o))
    });
}

/// `navigator.mediaDevices`, in a secure context (or under the test policy) only.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let o = origin(h);
    if !makepad_web_rtc::is_secure_context(&o) && h.config.media_device_policy != MediaDevicePolicy::AllowAllForTests { return; }
    install_device_info(vm, h);
    let md = define_interface(vm, h, "MediaDevices", "EventTarget", illegal);
    method(vm, md, "getUserMedia", 1, get_user_media);
    if makepad_web_rtc::is_secure_context(&o) {
        method(vm, md, "getDisplayMedia", 0, get_display_media);
    }
    method(vm, md, "enumerateDevices", 0, |cx, t, _| {
        let doc = devices_this(cx, t)?;
        promise_note(cx, |vm, h| {
            allowed(h, doc, &[])?;
            let o = h.document_origin(doc).to_string();
            mirror_grants_of(h, &o);
            let mut raw = h.config.media_device_host.as_ref().map(|host| host.enumerate_raw_devices()).unwrap_or_default();
            raw.retain(|d| d.kind != MediaDeviceKind::Display && h.policy_allows(doc, feature(d.kind)));
            let list = engine(h).privacy_mut().enumerate_devices_filtered(&o, &raw);
            let n = list.len();
            for d in list { let v = device_info(vm, h, d); vm.temp_roots.push(v); }
            let at = vm.temp_roots.len() - n;
            let items: Vec<JsValue> = vm.temp_roots.drain(at..).collect();
            Ok(JsValue::from_obj(vm.new_array(items)))
        })
    });
    method(vm, md, "getSupportedConstraints", 0, |cx, _, _| {
        let o = cx.vm.new_object();
        for k in ["deviceId", "groupId", "width", "height", "aspectRatio", "frameRate", "sampleRate", "channelCount",
            "echoCancellation", "noiseSuppression", "autoGainControl"] { field(cx.vm, o, k, JsValue::TRUE); }
        Ok(JsValue::from_obj(o))
    });
    event_handlers!(vm, md; "devicechange");
    let (_, obj) = new_target(vm, h, md, |_| Owner::Devices, JsValue::UNDEFINED);
    h.sub.rtc.devices = Some(obj);
    crate::navigator_js::navigator_getter(vm, h, "mediaDevices", JsValue::from_obj(obj));
}
