//! `MediaStream` and `MediaStreamTrack` over WebAudio sample rings.

use super::*;

// ----- MediaStream and MediaStreamTrack -----

/// A new `MediaStream`; with `ring`, one audio track carrying it.
pub(crate) fn new_stream(vm: &mut Vm, h: &mut WebHost, ring: Option<Arc<AudioSampleRing>>) -> JsValue {
    let (sproto, tproto) = (h.proto(vm, "MediaStream"), h.proto(vm, "MediaStreamTrack"));
    let (sid, obj) = new_target(vm, h, sproto, Owner::Stream);
    vm.temp_roots.push(JsValue::from_obj(obj));
    let mut tracks = Vec::new();
    if let Some(ring) = ring {
        let (tid, tobj) = new_target(vm, h, tproto, Owner::Track);
        let flag = |b| Arc::new(AtomicBool::new(b));
        audio(h).tracks.insert(tid, TrackRec { obj: tobj, ring, enabled: flag(true), muted: flag(false), ended: flag(false), id: format!("audio-track-{tid}") });
        tracks.push(tid);
    }
    set_stream(vm, h, sid, obj, StreamRec { tracks, id: format!("audio-stream-{sid}") });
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
    let (sid, obj) = new_target(vm, h, proto, Owner::Stream);
    vm.temp_roots.push(JsValue::from_obj(obj));
    set_stream(vm, h, sid, obj, StreamRec { tracks: ids, id: format!("audio-stream-{sid}") });
    vm.temp_roots.pop();
    JsValue::from_obj(obj)
}

/// `MediaStreamTrack.clone()`: the same audio, with its own `enabled` and `ended`.
pub(crate) fn clone_track(vm: &mut Vm, h: &mut WebHost, id: u64) -> JsValue {
    let proto = h.proto(vm, "MediaStreamTrack");
    let (tid, obj) = new_target(vm, h, proto, Owner::Track);
    let source = &h.sub.audio.tracks[&id];
    let copy = |flag: &AtomicBool| Arc::new(AtomicBool::new(flag.load(std::sync::atomic::Ordering::Acquire)));
    let rec = TrackRec {
        obj, ring: source.ring.clone(), enabled: copy(&source.enabled), muted: source.muted.clone(), ended: copy(&source.ended),
        id: format!("audio-track-{tid}"),
    };
    audio(h).tracks.insert(tid, rec);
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
    let (vm, h) = host_parts(cx)?;
    let objs: Vec<JsValue> = h.sub.audio.streams[&sid].tracks.iter().filter_map(|t| h.sub.audio.tracks.get(t)).map(|t| JsValue::from_obj(t.obj)).collect();
    Ok(JsValue::from_obj(vm.new_array(objs)))
}

#[cfg(not(feature = "rtc"))]
fn track_flag(cx: &mut JsContext, t: JsValue, f: fn(&TrackRec) -> &AtomicBool) -> JsResult<bool> {
    let id = this_track(cx, t)?;
    with_host(cx, |_, h| Ok(f(&h.sub.audio.tracks[&id]).load(Ordering::Acquire)))
}

#[cfg(not(feature = "rtc"))]
pub(super) fn install_streams(vm: &mut Vm, h: &mut WebHost) {
    let s = define_interface(vm, h, "MediaStream", "EventTarget", |cx, _, a| {
        let proto = new_proto(cx, "MediaStream")?;
        let src = arg(a, 0);
        let mark = cx.root_mark();
        let mut ids: Vec<u64> = Vec::new();
        let mut collect_track = |cx: &mut JsContext, v: JsValue| -> JsResult<()> {
            let (vm, h) = host_parts(cx)?;
            if let Some(id) = h.try_id(vm, v, crate::js_host::HostClass::EventTargetObj).filter(|id| h.sub.audio.tracks.contains_key(id)) {
                ids.push(id);
            }
            Ok(())
        };
        if src.is_object() {
            cx.root(src);
            let len = cx.get_named(src, "length")?;
            if len.is_undefined() {
                let list = cx.get_named(src, "getTracks")?;
                let arr = cx.call(list, src, &[])?;
                cx.root(arr);
                let n = cx.get_named(arr, "length")?;
                for i in 0..cx.to_uint32(n)? as usize {
                    cx.vm.tick()?;
                    let item = cx.get_index(arr, i)?;
                    collect_track(cx, item)?;
                }
            } else {
                for i in 0..cx.to_uint32(len)? as usize {
                    cx.vm.tick()?;
                    let item = cx.get_index(src, i)?;
                    collect_track(cx, item)?;
                }
            }
        }
        cx.root_reset(mark);
        let (vm, h) = host_parts(cx)?;
        let (sid, obj) = new_target(vm, h, proto, Owner::Stream);
        vm.temp_roots.push(JsValue::from_obj(obj));
        set_stream(vm, h, sid, obj, StreamRec { tracks: ids, id: format!("audio-stream-{sid}") });
        vm.temp_roots.pop();
        Ok(JsValue::from_obj(obj))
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
