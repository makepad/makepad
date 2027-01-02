#![forbid(unsafe_code)]
//! JS bindings for W3C Media Source Extensions (`MediaSource`, `SourceBuffer`,
//! `SourceBufferList`), `TimeRanges`, `MediaError`, `VideoPlaybackQuality`,
//! `MediaCapabilities`, `URL.createObjectURL(MediaSource)`, and temporary Clear Key sessions.

use crate::events_js::{dispatch, event_handlers, LiveEvent};
use crate::fetch_js::Capability;
use crate::html_media::mse_worker::{self, MirrorOp};
use crate::html_media::{MediaSourceRecord, SourceBufferRecord, TrackOp};
use crate::js_host::{accessor, arg, field, internal, method, own, prop, host_parts, with_host, HostClass, WebHost};
use crate::media_codecs::{
    beyond_stereo_opus, decoding_info, is_valid_content_type, is_valid_rtp_content_type, probe_mime, ContainerKind, VideoConfig,
};
use crate::mse_engine::{
    AppendInput, AppendMode, BufferFormat, CodedFrame, MediaSourceReadyState, MediaSourceState, PendingSbOp,
    Reservation, SourceBufferState, TrackConfig,
};
use crate::webcodecs_media::{Chunk, Media};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_web_types::media::MediaCodecSupport;
use makepad_js::{Atom, JsContext, JsValue, NativeCallback, ObjId, PropFlags};

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.media_playback.sblist_handler = Some(build_sblist_handler(vm));
    crate::messaging_js::define_interface(vm, h, "MediaSourceHandle", "", crate::messaging_js::illegal);
    install_media_source(vm, h);
    install_source_buffer(vm, h);
    install_source_buffer_list(vm, h);
    install_time_ranges(vm, h);
    install_media_error(vm, h);
    install_playback_quality(vm, h);
    install_media_capabilities_and_eme(vm, h);
    install_managed_globals(vm, h);
}

// ----- ManagedMediaSource (MSE §10) -----

/// The controller is compiled on first construction. Each source tracks its own buffers.
const MANAGED: &str = r#"(function (fire) {
  const complete = source => {
    if (source.readyState === 'ended') return true;
    const duration = source.duration, buffers = source.sourceBuffers;
    if (!(duration > 0 && duration < Infinity) || !buffers.length) return false;
    for (let i = 0; i < buffers.length; i++) {
      const r = buffers[i].buffered;
      if (r.length !== 1 || r.start(0) > 0.5 || r.end(0) < duration - 0.1) return false;
    }
    return true;
  };
  return source => {
    const changes = new WeakMap();
    const update = () => {
      const streaming = source.readyState !== 'closed' && !complete(source);
      if (state.streaming === streaming) return;
      state.streaming = streaming;
      fire(source, streaming ? 'startstreaming' : 'endstreaming');
    };
    const state = { streaming: false, add(buffer) {
      let before = buffer.buffered;
      const changed = () => {
        const now = buffer.buffered, previous = before;
        before = now;
        if (previous !== now) fire(buffer, 'bufferedchange', previous, now);
      };
      changes.set(buffer, changed);
      buffer.addEventListener('updateend', () => {
        if (!Array.from(source.sourceBuffers).includes(buffer)) return;
        changed();
        setTimeout(update, 0);
      });
    }};
    for (const type of ['sourceopen', 'sourceended', 'sourceclose']) source.addEventListener(type, update);
    // Ending the stream extends shorter tracks without another append.
    source.addEventListener('sourceended', () => {
      for (const buffer of source.sourceBuffers) changes.get(buffer)?.();
    });
    return state;
  };
})"#;

fn install_managed_globals(vm: &mut Vm, h: &mut WebHost) {
    use crate::messaging_js::{define_interface, illegal};
    let source = define_interface(vm, h, "ManagedMediaSource", "MediaSource", managed_source_ctor);
    accessor(vm, source, "streaming", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = ms_id_of(vm, h, t)?;
        let state = internal(vm, t, 0).as_obj().ok_or_else(|| vm.type_error("Illegal invocation"))?;
        // Closing the source stops streaming synchronously, before sourceclose.
        if h.media_playback.media_sources[&id].state.ready_state == MediaSourceReadyState::Closed {
            return Ok(JsValue::FALSE);
        }
        Ok(own(vm, state, "streaming"))
    })), None);
    event_handlers!(vm, source, media_handler; "startstreaming", "endstreaming");
    let buffer = define_interface(vm, h, "ManagedSourceBuffer", "SourceBuffer", illegal);
    event_handlers!(vm, buffer, media_handler; "bufferedchange");
    let event = define_interface(vm, h, "BufferedChangeEvent", "Event", buffered_change_ctor);
    let ctor = own(vm, event, "constructor").as_obj().unwrap();
    vm.define_value(ctor, Atom::LENGTH, JsValue::number(1.), PropFlags(PropFlags::CONFIGURABLE));
    accessor(vm, event, "addedRanges", Some(|cx, t, _| changed_ranges(cx, t, 0)), None);
    accessor(vm, event, "removedRanges", Some(|cx, t, _| changed_ranges(cx, t, 1)), None);
}

fn managed_source_ctor(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let source = media_source_ctor(cx, t, a)?;
    cx.root(source);
    let (doc, cached) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok((doc, h.frames.frame_protos.get(&(doc, "ManagedMediaController")).copied()))
    })?;
    let controller = if let Some(cached) = cached { cached } else {
        let factory = crate::cache_js::compile_function(cx, MANAGED, "managed-media-source")?;
        let fire = cx.vm.new_native_fn("fire", 4, managed_fire, false);
        let init = cx.call(JsValue::from_obj(factory), JsValue::UNDEFINED, &[JsValue::from_obj(fire)])?;
        let init = init.as_obj().unwrap();
        with_host(cx, |_, h| { h.frames.frame_protos.insert((doc, "ManagedMediaController"), init); Ok(()) })?;
        init
    };
    let state = cx.call(JsValue::from_obj(controller), JsValue::UNDEFINED, &[source])?;
    cx.vm.host_internal_mut(source.as_obj().unwrap()).unwrap().push(state);
    Ok(source)
}

fn buffered_change_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let event = crate::events_js::construct_event(cx, a, "BufferedChangeEvent")?;
    cx.root(event);
    let init = arg(a, 1);
    for name in ["addedRanges", "removedRanges"] {
        let value = if init.is_nullish() { JsValue::UNDEFINED } else { prop(cx, init, name)? };
        with_host(cx, |vm, h| {
            let ranges = if value.is_undefined() { alloc_time_ranges(vm, h, Vec::new()) } else {
                h.receiver_id(vm, value, HostClass::TimeRanges)?;
                value
            };
            vm.host_internal_mut(event.as_obj().unwrap()).unwrap().push(ranges);
            Ok(())
        })?;
    }
    Ok(event)
}

fn changed_ranges(cx: &mut JsContext, t: JsValue, index: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, t, HostClass::Event)?;
    let ranges = internal(vm, t, index);
    h.receiver_id(vm, ranges, HostClass::TimeRanges)?;
    Ok(ranges)
}

pub(crate) fn replace_global(cx: &mut JsContext, name: &str, value: JsValue) -> JsResult<JsValue> {
    let global = cx.vm.global;
    let key = cx.vm.atoms.intern(name);
    cx.vm.define_value(global, key, value, PropFlags::HIDDEN);
    Ok(JsValue::UNDEFINED)
}

/// Fires a trusted event for the media modules; `prepare` may dress it before it is dispatched.
pub(crate) fn managed_fire(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let asked = cx.to_string(arg(a, 1))?.to_string();
    let kinds = ["startstreaming", "endstreaming", "bufferedchange", "addtrack", "removetrack", "change", "cuechange", "enter", "exit", "load", "error"];
    let Some(kind) = kinds.into_iter().find(|&k| k == asked) else { return Err(cx.vm.type_error("unknown media event")) };
    let event = with_host(cx, |vm, h| {
        let class = if kind == "bufferedchange" { "BufferedChangeEvent" } else { "Event" };
        let (_, event) = h.new_event(vm, class, LiveEvent::new(kind, false, false, JsValue::UNDEFINED));
        if kind == "bufferedchange" {
            let before = h.receiver_id(vm, arg(a, 2), HostClass::TimeRanges)?;
            let after = h.receiver_id(vm, arg(a, 3), HostClass::TimeRanges)?;
            let before = &h.media_playback.time_ranges[&before];
            let after = &h.media_playback.time_ranges[&after];
            let added = subtract_ranges(after, before);
            let removed = subtract_ranges(before, after);
            if added.is_empty() && removed.is_empty() { return Ok(JsValue::UNDEFINED); }
            let added = alloc_time_ranges(vm, h, added);
            let removed = alloc_time_ranges(vm, h, removed);
            vm.host_internal_mut(event.as_obj().unwrap()).unwrap().extend([added, removed]);
        }
        Ok(event)
    })?;
    if event.is_undefined() { return Ok(event); }
    let mark = cx.root_mark();
    cx.root(event);
    let prepare = if kind == "bufferedchange" { JsValue::UNDEFINED } else { arg(a, 2) };
    let result = if prepare.is_undefined() { Ok(()) } else { cx.call(prepare, JsValue::UNDEFINED, &[event]).map(|_| ()) }
        .and_then(|()| dispatch(cx, arg(a, 0), event).map(|_| ()));
    cx.root_reset(mark);
    result.map(|()| JsValue::UNDEFINED)
}

/// Both snapshots are sorted, disjoint ranges. Walk each once, keeping a
/// subtrahend that can still overlap the following range.
fn subtract_ranges(ranges: &[(f64, f64)], mut subtract: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut result = Vec::new();
    for &(mut start, end) in ranges {
        while let Some(&(from, to)) = subtract.first() {
            if from >= end { break; }
            if from > start { result.push((start, from)); }
            start = start.max(to);
            if start >= end { break; }
            subtract = &subtract[1..];
        }
        if start < end { result.push((start, end)); }
    }
    result
}

// MediaSource handlers use EventTarget.prototype.{add,remove}EventListener.
fn idl_target_key(vm: &Vm, h: &WebHost, t: JsValue) -> Option<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj)
        .or_else(|| h.try_id(vm, t, HostClass::Node).map(|id| id | (1u64 << 63)))
}

fn media_handler(cx: &mut JsContext, t: JsValue, kind: &'static str, set: Option<JsValue>) -> JsResult<JsValue> {
    let Some(val) = set else {
        return with_host(cx, |vm, h| {
            let k = idl_target_key(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation"))?;
            Ok(h.media_playback.idl_handlers.get(&(k, kind)).copied().map_or(JsValue::NULL, JsValue::from_obj))
        });
    };
    let (prev, next, add_fn, rem_fn) = with_host(cx, |vm, h| {
        let k = idl_target_key(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let next = val.as_obj().filter(|_| vm.is_callable(val));
        let prev = match next {
            Some(o) => h.media_playback.idl_handlers.insert((k, kind), o),
            None => h.media_playback.idl_handlers.remove(&(k, kind)),
        };
        let et = h.proto(vm, "EventTarget");
        Ok((prev, next, own(vm, et, "addEventListener"), own(vm, et, "removeEventListener")))
    })?;
    let name = cx.vm.new_string(kind);
    if let Some(p) = prev {
        let _ = cx.call(rem_fn, t, &[name, JsValue::from_obj(p)]);
    }
    if let Some(n) = next {
        let _ = cx.call(add_fn, t, &[name, JsValue::from_obj(n)]);
    }
    Ok(JsValue::UNDEFINED)
}

// ----- URL.createObjectURL(MediaSource) / revokeObjectURL -----

pub(crate) fn try_create_media_source_url(vm: &mut Vm, h: &mut WebHost, obj: JsValue) -> JsResult<Option<JsValue>> {
    let Some(ms_id) = h.try_id(vm, obj, HostClass::EventTargetObj).filter(|id| h.media_playback.media_sources.contains_key(id)) else {
        return Ok(None);
    };
    if !h.config.queue_holds((h.media_playback.media_source_urls.len() + 1) * crate::web_apis::OBJECT_URL_BYTES) {
        return Err(h.dom_exception(vm, "QuotaExceededError", "Object URLs hold too much memory"));
    }
    let mut bytes = [0u8; 16];
    let _ = (h.config.random_bytes)(&mut bytes);
    bytes[6] = 0x40 | (bytes[6] & 0x0f);
    bytes[8] = 0x80 | (bytes[8] & 0x3f);
    let d = format!("{:032x}", u128::from_be_bytes(bytes));
    let uuid = format!("{}-{}-{}-{}-{}", &d[..8], &d[8..12], &d[12..16], &d[16..20], &d[20..]);
    let origin = h.page.origin.to_string();
    let origin_part = if origin.is_empty() { "null" } else { origin.as_str() };
    let url = format!("blob:{origin_part}/{uuid}");
    h.media_playback.media_source_urls.insert(url.clone(), ms_id);
    Ok(Some(vm.new_string(&url)))
}

pub(crate) fn revoke_media_source_url(h: &mut WebHost, raw_url: &str) {
    let key = raw_url.split('#').next().unwrap_or(raw_url);
    h.media_playback.media_source_urls.remove(key);
}

// ----- MediaSource -----

pub(crate) fn media_source_ctor(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("MediaSource requires new"));
    }
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, "MediaSource")))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    let val = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, Vec::new());
    let obj = val.as_obj().unwrap();
    let sb_list = alloc_sblist(vm, h, id, false);
    let active_list = alloc_sblist(vm, h, id, true);
    let max_v = h.config.max_video_buffer_bytes;
    let max_a = h.config.max_audio_buffer_bytes;
    h.media_playback.media_sources.insert(id, MediaSourceRecord {
        state: MediaSourceState::new(id, max_v, max_a),
        obj,
        source_buffers_obj: sb_list,
        active_source_buffers_obj: active_list,
        worker: None,
    });
    Ok(val)
}

fn required_string(cx: &mut JsContext, a: &[JsValue], method: &str) -> JsResult<String> {
    if a.is_empty() { return Err(cx.vm.type_error(&format!("{method} requires 1 argument"))); }
    Ok(cx.to_string(a[0])?.to_string())
}

/// The byte stream parser for an MSE type. A bare MP4 type is accepted too: the
/// initialization segment names its codecs.
fn mse_container(mime: &str, support: &MediaCodecSupport) -> Option<ContainerKind> {
    let bare_mp4 = match mime.trim() {
        t if t.eq_ignore_ascii_case("video/mp4") => support.h264.supported,
        t if t.eq_ignore_ascii_case("audio/mp4") => support.aac,
        _ => false,
    };
    if bare_mp4 { return Some(ContainerKind::Fmp4); }
    let probe = probe_mime(mime, support, true, None);
    probe.container.filter(|_| probe.supported)
}

/// The parser `addSourceBuffer` and `changeType` open: a bare WebM type will do there
/// too, though `isTypeSupported` wants its codecs.
fn buffer_container(mime: &str, support: &MediaCodecSupport) -> Option<ContainerKind> {
    let bare_webm = match mime.trim() {
        t if t.eq_ignore_ascii_case("video/webm") => support.vp8.supported || support.vp9.supported || support.av1.supported,
        t if t.eq_ignore_ascii_case("audio/webm") => support.opus || support.vorbis,
        _ => false,
    };
    if bare_webm { return Some(ContainerKind::Webm); }
    mse_container(mime, support)
}

fn ms_id_of(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj)
        .filter(|id| h.media_playback.media_sources.contains_key(id))
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

fn sb_id_of(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj)
        .filter(|id| h.media_playback.source_buffers.contains_key(id))
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// An `AudioTrack` was enabled or a `VideoTrack` selected, or the reverse:
/// the buffer may join or leave `activeSourceBuffers`.
pub(crate) fn set_track_active(vm: &mut Vm, h: &mut WebHost, buffer: JsValue, audio: bool, on: bool) {
    let Ok(sb_id) = sb_id_of(vm, h, buffer) else { return };
    let ms_id = h.media_playback.source_buffers[&sb_id].ms_id;
    let Some(ms) = h.media_playback.media_sources.get_mut(&ms_id) else { return };
    let active = ms.active_source_buffers_obj;
    let Some(sb) = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id) else { return };
    let was = sb.is_active();
    if audio { sb.audio_enabled = on; } else { sb.video_selected = on; }
    let now = sb.is_active();
    if was != now {
        let kind = if now { "addsourcebuffer" } else { "removesourcebuffer" };
        h.media_playback.pending_host_events.push_back((active, kind));
    }
}

fn install_media_source(vm: &mut Vm, h: &WebHost) {
    let proto = h.proto(vm, "MediaSource");
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    method(vm, ctor, "isTypeSupported", 1, |cx, _, a| {
        let mime = required_string(cx, a, "isTypeSupported")?;
        with_host(cx, |_, h| Ok(JsValue::from_bool(mse_container(&mime, &h.media_playback.codec_support).is_some())))
    });
    field(vm, ctor, "canConstructInDedicatedWorker", JsValue::TRUE);
    if h.config.worker_scope.is_some() {
        accessor(vm, proto, "handle", Some(|cx, t, _| with_host(cx, |vm, h| {
            let id = ms_id_of(vm, h, t)?;
            Ok(mse_worker::handle_of(vm, h, id))
        })), None);
    }

    accessor(vm, proto, "sourceBuffers", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = ms_id_of(vm, h, t)?;
        Ok(JsValue::from_obj(h.media_playback.media_sources[&id].source_buffers_obj))
    })), None);
    accessor(vm, proto, "activeSourceBuffers", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = ms_id_of(vm, h, t)?;
        Ok(JsValue::from_obj(h.media_playback.media_sources[&id].active_source_buffers_obj))
    })), None);
    accessor(vm, proto, "readyState", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = ms_id_of(vm, h, t)?;
        let s = match h.media_playback.media_sources[&id].state.ready_state {
            MediaSourceReadyState::Closed => "closed",
            MediaSourceReadyState::Open => "open",
            MediaSourceReadyState::Ended => "ended",
        };
        Ok(vm.new_string(s))
    })), None);
    accessor(vm, proto, "duration",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let id = ms_id_of(vm, h, t)?;
            Ok(JsValue::number(h.media_playback.media_sources[&id].state.duration_secs()))
        })),
        Some(|cx, t, a| {
            let id = with_host(cx, |vm, h| ms_id_of(vm, h, t))?;
            let val = cx.to_number(arg(a, 0))?;
            let (vm, h) = host_parts(cx)?;
            if val.is_nan() || val < 0.0 {
                return Err(vm.type_error("MediaSource.duration must be non-negative"));
            }
            let ms = h.media_playback.media_sources.get_mut(&id).unwrap();
            if ms.state.ready_state != MediaSourceReadyState::Open || ms.state.source_buffers.iter().any(|s| s.updating) {
                return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is not open or is updating"));
            }
            let res = ms.state.change_duration(val);
            let (attached, dur) = (ms.state.attached_media, ms.state.duration_ns);
            let Ok(changed) = res else {
                return Err(h.dom_exception(vm, "InvalidStateError", "Cannot set duration below highest buffered presentation timestamp"));
            };
            mse_worker::mirror(h, id, || MirrorOp::Duration(val));
            if changed {
                if let (Some(node), Some(duration_ns)) = (attached, dur) {
                    h.media_playback.pending_node_events.push_back((node, "durationchange"));
                    if h.media_playback.players.get(&node).is_some_and(|p| p.current_time_ns > duration_ns) {
                        crate::html_media::seek_media(h, node, duration_ns as f64 / 1e9);
                    }
                }
            }
            Ok(JsValue::UNDEFINED)
        }));
    method(vm, proto, "addSourceBuffer", 1, ms_add_source_buffer);
    method(vm, proto, "removeSourceBuffer", 1, ms_remove_source_buffer);
    method(vm, proto, "endOfStream", 0, ms_end_of_stream);
    method(vm, proto, "setLiveSeekableRange", 2, |cx, t, a| {
        let id = with_host(cx, |vm, h| ms_id_of(vm, h, t))?;
        if a.len() < 2 { return Err(cx.vm.type_error("setLiveSeekableRange requires start and end")); }
        let start = cx.to_number(arg(a, 0))?;
        if !start.is_finite() { return Err(cx.vm.type_error("Range start must be finite")); }
        let end = cx.to_number(arg(a, 1))?;
        if !end.is_finite() { return Err(cx.vm.type_error("Range end must be finite")); }
        let (vm, h) = host_parts(cx)?;
        let ms = h.media_playback.media_sources.get_mut(&id).unwrap();
        if ms.state.ready_state != MediaSourceReadyState::Open {
            return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is not open"));
        }
        if start < 0.0 || start > end {
            return Err(vm.type_error("Invalid live seekable range"));
        }
        ms.state.live_seekable_range = Some((start, end));
        mse_worker::mirror(h, id, || MirrorOp::LiveSeekableRange(Some((start, end))));
        Ok(JsValue::UNDEFINED)
    });
    method(vm, proto, "clearLiveSeekableRange", 0, |cx, t, _| with_host(cx, |vm, h| {
        let id = ms_id_of(vm, h, t)?;
        let ms = h.media_playback.media_sources.get_mut(&id).unwrap();
        if ms.state.ready_state != MediaSourceReadyState::Open {
            return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is not open"));
        }
        ms.state.live_seekable_range = None;
        mse_worker::mirror(h, id, || MirrorOp::LiveSeekableRange(None));
        Ok(JsValue::UNDEFINED)
    }));
    event_handlers!(vm, proto, media_handler; "sourceopen", "sourceended", "sourceclose");
}

/// MSE accepts a byte stream type or one WebCodecs decoder configuration.
fn buffer_format(cx: &mut JsContext, a: &[JsValue], method: &str) -> JsResult<Option<BufferFormat>> {
    use crate::webcodecs_codecs::Kind;
    use crate::webcodecs_js::{config, option};
    use makepad_web_types::media::{VideoCodecConfig, VideoColorSpace};
    let input = arg(a, 0);
    // Keep MSE's DOMString conversion for primitive MIME values, including null.
    if !input.is_object() {
        let mime = required_string(cx, a, method)?;
        if mime.is_empty() { return Err(cx.vm.type_error("MIME type cannot be empty")); }
        let audio_only = mime.trim().get(..6).is_some_and(|p| p.eq_ignore_ascii_case("audio/"));
        return with_host(cx, |_, h| Ok(buffer_container(&mime, &h.media_playback.codec_support)
            .map(|container| BufferFormat::Stream { container, audio_only })));
    }
    let audio = option(cx, input, "audioConfig")?;
    cx.root(audio);
    let video = option(cx, input, "videoConfig")?;
    let (raw, kind) = match (audio.is_undefined(), video.is_undefined()) {
        (false, true) => (audio, Kind::AudioDec),
        (true, false) => (video, Kind::VideoDec),
        _ => return Err(cx.vm.type_error("Expected exactly one audioConfig or videoConfig")),
    };
    cx.root(raw);
    let (cfg, _) = config(cx, raw, kind)?;
    if !option(cx, raw, "encryptionScheme")?.is_undefined() { return Ok(None); }
    let (vm, h) = host_parts(cx)?;
    let support = &h.media_playback.codec_support;
    let track = if kind.video() {
        let (width, height) = (cfg.width as u32, cfg.height as u32);
        let Some((codec, bit_depth)) = crate::media_codecs::chunk_video_codec(&cfg.codec, support, (width, height)) else {
            return Ok(None);
        };
        TrackConfig::Video(VideoCodecConfig {
            codec, width, height, bit_depth, orientation: Default::default(), color: VideoColorSpace::guess(width, height),
            extra_data: std::sync::Arc::unwrap_or_clone(cfg.description), nal_length_size: 0,
        })
    } else {
        if cfg.rate == 0 || cfg.channels == 0 { return Err(vm.type_error("Expected sampleRate and numberOfChannels")); }
        if cfg.codec != "opus" || !support.opus || cfg.channels > 2 { return Ok(None); }
        let header = &cfg.description;
        if !header.is_empty() && (header.len() < 19 || !header.starts_with(b"OpusHead") || header[9] != cfg.channels as u8 || header[18] != 0) {
            return Ok(None);
        }
        let (pre_skip, gain) = crate::mse_engine::parse_opus_head_meta(header, 0);
        TrackConfig::opus(cfg.channels as u8, pre_skip, gain, std::sync::Arc::unwrap_or_clone(cfg.description))
    };
    Ok(Some(BufferFormat::Chunks(track)))
}

fn ms_add_source_buffer(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let ms_id = with_host(cx, |vm, h| ms_id_of(vm, h, t))?;
    let format = buffer_format(cx, a, "addSourceBuffer")?;
    let (buffer, managed) = with_host(cx, |vm, h| {
        let Some(format) = format else {
            return Err(h.dom_exception(vm, "NotSupportedError", "Unsupported MSE format"));
        };
        let (ready, max_v, max_a, sbl_obj) = {
            let ms = &h.media_playback.media_sources[&ms_id];
            (ms.state.ready_state, ms.state.max_video_bytes, ms.state.max_audio_bytes,
             ms.source_buffers_obj)
        };
        if ready != MediaSourceReadyState::Open {
            return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource readyState is not open"));
        }
        let storage = Reservation::acquire(std::mem::size_of::<SourceBufferState>())
            .map_err(|_| h.dom_exception(vm, "QuotaExceededError", "MediaSource memory budget exhausted"))?;
        let sb_id = h.fresh_id();
        h.host_event_targets.insert(sb_id, Vec::new());
        let managed = internal(vm, t, 0).as_obj();
        let proto = h.proto(vm, if managed.is_some() { "ManagedSourceBuffer" } else { "SourceBuffer" });
        let sb_val = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, sb_id, Vec::new());
        let sb_obj = sb_val.as_obj().unwrap();
        mse_worker::mirror(h, ms_id, || MirrorOp::AddSourceBuffer { sb: sb_id, format: format.clone(), max: (max_v, max_a) });
        let mut sb_state = SourceBufferState::from_format(sb_id, format, max_v, max_a);
        sb_state.allocation = Some(storage);
        h.media_playback.media_sources.get_mut(&ms_id).unwrap().state.source_buffers.push(sb_state);
        h.media_playback.source_buffers.insert(sb_id, SourceBufferRecord { ms_id, obj: sb_obj, buffered: None, append_promise: None });
        h.media_playback.pending_host_events.push_back((sbl_obj, "addsourcebuffer"));
        Ok((sb_val, managed))
    })?;
    if let Some(state) = managed {
        let add = own(cx.vm, state, "add");
        cx.call(add, JsValue::from_obj(state), &[buffer])?;
    }
    Ok(buffer)
}

fn ms_remove_source_buffer(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    remove_source_buffer(cx, t, a)?;
    crate::html_media::apply_track_ops(cx)?;
    Ok(JsValue::UNDEFINED)
}

fn remove_source_buffer(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    let ms_id = ms_id_of(vm, h, t)?;
    if removed_sb(vm, h, arg(a, 0)) {
        return Err(h.dom_exception(vm, "NotFoundError", "SourceBuffer was already removed"));
    }
    let sb_id = sb_id_of(vm, h, arg(a, 0))?;
    let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
    let Some(pos) = ms.state.source_buffers.iter().position(|s| s.id == sb_id) else {
        return Err(h.dom_exception(vm, "NotFoundError", "SourceBuffer does not belong to MediaSource"));
    };
    let removed = ms.state.source_buffers.remove(pos);
    let (sbl_obj, active_obj) = (ms.source_buffers_obj, ms.active_source_buffers_obj);
    mse_worker::mirror(h, ms_id, || MirrorOp::RemoveSourceBuffer(sb_id));
    h.media_playback.pending_sb_ops.retain(|&op| op != (ms_id, sb_id));
    if removed.updating { h.media_playback.finish_sb_update(sb_id, "abort"); }
    if let Some(record) = h.media_playback.source_buffers.remove(&sb_id) {
        h.media_playback.removed_source_buffers.insert(sb_id);
        h.media_playback.pending_track_ops.push_back(TrackOp::Remove(record.obj));
    }
    if removed.is_active() { h.media_playback.pending_host_events.push_back((active_obj, "removesourcebuffer")); }
    h.media_playback.pending_host_events.push_back((sbl_obj, "removesourcebuffer"));
    Ok(())
}

fn ms_end_of_stream(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let ms_id = with_host(cx, |vm, h| ms_id_of(vm, h, t))?;
    let err_arg = if arg(a, 0).is_undefined() { None } else { Some(cx.to_string(a[0])?.to_string()) };
    let (vm, h) = host_parts(cx)?;
    if let Some(ref e) = err_arg {
        if !matches!(e.as_str(), "network" | "decode") {
            return Err(vm.type_error("Invalid EndOfStreamError"));
        }
    }
    let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
    if ms.state.ready_state != MediaSourceReadyState::Open || ms.state.source_buffers.iter().any(|s| s.updating) {
        return Err(h.dom_exception(vm, "InvalidStateError", "Cannot endOfStream while closed or updating"));
    }
    ms.state.ready_state = MediaSourceReadyState::Ended;
    let (ms_obj, node) = (ms.obj, ms.state.attached_media);
    // A clean end trims or extends the duration to what is buffered, which may be nothing.
    let end_ns = err_arg.is_none().then(|| ms.state.highest_buffered_end_ns().unwrap_or(0));
    let changed = end_ns.is_some_and(|end| ms.state.set_buffered_duration(end));
    h.media_playback.pending_host_events.push_back((ms_obj, "sourceended"));
    let code = err_arg.as_deref().map(|kind| if kind == "network" { 2 } else { 3 });
    mse_worker::mirror(h, ms_id, || MirrorOp::EndOfStream(code));
    if let Some(node) = node {
        if let Some(p) = h.media_playback.players.get_mut(&node) { p.retarget_seek(); }
        if changed { h.media_playback.pending_node_events.push_back((node, "durationchange")); }
        // A duration that ends before the playback position moves it there.
        if let Some(end) = end_ns.filter(|&end| h.media_playback.players.get(&node).is_some_and(|p| p.current_time_ns > end)) {
            crate::html_media::seek_media(h, node, end as f64 / 1e9);
        }
        if let Some(kind) = err_arg {
            let (code, msg) = if kind == "network" { (2, "MediaSource endOfStream(network)") } else { (3, "MediaSource endOfStream(decode)") };
            crate::html_media::media_source_failed(h, node, code, msg);
        }
    }
    Ok(JsValue::UNDEFINED)
}

// ----- SourceBuffer -----

fn install_source_buffer(vm: &mut Vm, h: &WebHost) {
    let proto = h.proto(vm, "SourceBuffer");
    macro_rules! av_lists { ($(($name:literal, $kind:literal)),+) => { $(
        accessor(vm, proto, $name, Some(|cx, t, _| {
            with_host(cx, |vm, h| sb_id_or_removed(vm, h, t))?;
            let kind = cx.vm.new_string($kind);
            crate::html_media::text_track_call(cx, "avList", &[t, kind])
        }), None);
    )+ }; }
    av_lists!(("audioTracks", "audio"), ("videoTracks", "video"));
    // In-band text tracks are not parsed, so this list stays empty.
    accessor(vm, proto, "textTracks", Some(|cx, t, _| {
        with_host(cx, |vm, h| sb_id_or_removed(vm, h, t))?;
        crate::html_media::text_track_call(cx, "bufferTextTracks", &[t])
    }), None);
    accessor(vm, proto, "mode",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let mode = sb_state_ref(vm, h, t)?.mode;
            Ok(vm.new_string(if mode == AppendMode::Sequence { "sequence" } else { "segments" }))
        })),
        Some(|cx, t, a| {
            with_host(cx, |vm, h| sb_id_or_removed(vm, h, t))?;
            let mode = cx.to_string(arg(a, 0))?;
            let (vm, h) = host_parts(cx)?;
            let mode = match &*mode {
                "segments" => AppendMode::Segments,
                "sequence" => AppendMode::Sequence,
                _ => return Ok(JsValue::UNDEFINED),
            };
            set_buffer_property(vm, h, t, BufferSetting::Mode(mode))
        }));
    accessor(vm, proto, "updating", Some(|cx, t, _| with_host(cx, |vm, h| {
        if removed_sb(vm, h, t) {
            return Ok(JsValue::FALSE);
        }
        Ok(JsValue::from_bool(sb_state_ref(vm, h, t)?.updating))
    })), None);
    accessor(vm, proto, "buffered", Some(|cx, t, _| with_host(cx, |vm, h| {
        let (ms_id, index) = sb_locate(vm, h, t)?;
        let ms = &h.media_playback.media_sources[&ms_id].state;
        let ended = ms.ready_state == MediaSourceReadyState::Ended;
        let sb = &ms.source_buffers[index];
        let sb_id = sb.id;
        let spans = sb.buffered_in(ended);
        let seconds = spans.iter().map(|&(s, e)| (s as f64 / 1e9, e as f64 / 1e9));
        if let Some(obj) = h.media_playback.source_buffers[&sb_id].buffered {
            let (_, id) = vm.host_data(obj).unwrap();
            if h.media_playback.time_ranges[&id].iter().copied().eq(seconds.clone()) {
                return Ok(JsValue::from_obj(obj));
            }
        }
        let ranges = seconds.collect();
        let value = alloc_time_ranges(vm, h, ranges);
        h.media_playback.source_buffers.get_mut(&sb_id).unwrap().buffered = value.as_obj();
        Ok(value)
    })), None);
    accessor(vm, proto, "timestampOffset",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            Ok(JsValue::number(sb_state_ref(vm, h, t)?.timestamp_offset_ns as f64 / 1e9))
        })),
        Some(|cx, t, a| {
            with_host(cx, |vm, h| sb_id_or_removed(vm, h, t))?;
            let seconds = cx.to_number(arg(a, 0))?;
            if !seconds.is_finite() { return Err(cx.vm.type_error("timestampOffset must be finite")); }
            with_host(cx, |vm, h| set_buffer_property(vm, h, t, BufferSetting::TimestampOffset(seconds)))
        }));
    accessor(vm, proto, "appendWindowStart",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            Ok(JsValue::number(sb_state_ref(vm, h, t)?.append_window_start_ns as f64 / 1e9))
        })),
        Some(|cx, t, a| {
            with_host(cx, |vm, h| sb_id_or_removed(vm, h, t))?;
            let seconds = cx.to_number(arg(a, 0))?;
            if !seconds.is_finite() { return Err(cx.vm.type_error("appendWindowStart must be finite")); }
            with_host(cx, |vm, h| set_buffer_property(vm, h, t, BufferSetting::WindowStart(seconds)))
        }));
    accessor(vm, proto, "appendWindowEnd",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let ns = sb_state_ref(vm, h, t)?.append_window_end_ns;
            Ok(JsValue::number(if ns == i64::MAX { f64::INFINITY } else { ns as f64 / 1e9 }))
        })),
        Some(|cx, t, a| {
            with_host(cx, |vm, h| sb_id_or_removed(vm, h, t))?;
            let seconds = cx.to_number(arg(a, 0))?;
            with_host(cx, |vm, h| set_buffer_property(vm, h, t, BufferSetting::WindowEnd(seconds)))
        }));

    method(vm, proto, "appendBuffer", 1, sb_append_buffer);
    method(vm, proto, "appendEncodedChunks", 1, sb_append_encoded_chunks);
    method(vm, proto, "remove", 2, sb_remove);
    method(vm, proto, "abort", 0, sb_abort);
    method(vm, proto, "changeType", 1, sb_change_type);
    event_handlers!(vm, proto, media_handler; "updatestart", "update", "updateend", "error", "abort");
}

fn removed_sb(vm: &Vm, h: &WebHost, t: JsValue) -> bool {
    h.try_id(vm, t, HostClass::EventTargetObj).is_some_and(|id| h.media_playback.removed_source_buffers.contains(&id))
}

/// Accepts any `SourceBuffer`, attached or removed.
fn sb_id_or_removed(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<()> {
    if !removed_sb(vm, h, t) { sb_id_of(vm, h, t)?; }
    Ok(())
}

/// Resolve the buffer's position once per operation. The index is valid only
/// within this host borrow, before any script can change the list.
fn sb_locate(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<(u64, usize)> {
    let removed = |vm: &mut Vm| h.dom_exception(vm, "InvalidStateError", "SourceBuffer has been removed");
    if removed_sb(vm, h, t) { return Err(removed(vm)); }
    let sb_id = sb_id_of(vm, h, t)?;
    let ms_id = h.media_playback.source_buffers[&sb_id].ms_id;
    let index = h.media_playback.media_sources.get(&ms_id)
        .and_then(|ms| ms.state.source_buffers.iter().position(|sb| sb.id == sb_id))
        .ok_or_else(|| removed(vm))?;
    Ok((ms_id, index))
}

fn sb_state_ref<'a>(vm: &mut Vm, h: &'a WebHost, t: JsValue) -> JsResult<&'a SourceBufferState> {
    let (ms_id, index) = sb_locate(vm, h, t)?;
    Ok(&h.media_playback.media_sources[&ms_id].state.source_buffers[index])
}

impl MediaSourceRecord {
    fn reopen(&mut self, events: &mut std::collections::VecDeque<(ObjId, &'static str)>) {
        if self.state.ready_state == MediaSourceReadyState::Ended {
            self.state.ready_state = MediaSourceReadyState::Open;
            events.push_back((self.obj, "sourceopen"));
        }
    }
}

enum BufferSetting { Mode(AppendMode), TimestampOffset(f64), WindowStart(f64), WindowEnd(f64) }

fn set_buffer_property(vm: &mut Vm, h: &mut WebHost, t: JsValue, property: BufferSetting) -> JsResult<JsValue> {
    let (ms_id, index) = sb_locate(vm, h, t)?;
    let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
    let sb = &mut ms.state.source_buffers[index];
    if sb.updating { return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is updating")); }
    match property {
        BufferSetting::Mode(AppendMode::Segments) if sb.generates_timestamps() => {
            return Err(vm.type_error("This byte stream generates timestamps: its mode is 'sequence'"));
        }
        BufferSetting::Mode(_) | BufferSetting::TimestampOffset(_) if sb.demuxer.in_media_segment() => {
            return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is parsing a media segment"));
        }
        BufferSetting::Mode(mode) => sb.set_mode(mode),
        BufferSetting::TimestampOffset(seconds) => sb.set_timestamp_offset((seconds * 1e9).round() as i64),
        BufferSetting::WindowStart(seconds) => {
            let ns = (seconds * 1e9).round() as i64;
            if seconds < 0.0 || ns >= sb.append_window_end_ns { return Err(vm.type_error("Invalid appendWindowStart")); }
            sb.append_window_start_ns = ns;
        }
        BufferSetting::WindowEnd(seconds) => {
            let ns = (seconds * 1e9).round() as i64;
            if seconds.is_nan() || ns <= sb.append_window_start_ns { return Err(vm.type_error("Invalid appendWindowEnd")); }
            sb.append_window_end_ns = ns;
        }
    }
    if matches!(property, BufferSetting::Mode(_) | BufferSetting::TimestampOffset(_)) {
        ms.reopen(&mut h.media_playback.pending_host_events);
    }
    Ok(JsValue::UNDEFINED)
}

fn sb_append_buffer(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let data = arg(a, 0);
    if !crate::web_apis::is_buffer_source(vm, data) {
        return Err(vm.type_error("appendBuffer requires a fixed, non-shared buffer"));
    }
    begin_append(vm, h, t, AppendSource::Buffer(data))
}

struct PreparedChunk {
    chunk: Chunk,
    time_ns: i64,
    duration_ns: i64,
}

enum AppendSource { Buffer(JsValue), Chunks(Vec<PreparedChunk>, Capability) }

fn sb_append_encoded_chunks(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| {
        let input = arg(a, 0);
        let (video, single) = with_host(cx, |vm, h| {
            let video = sb_state_ref(vm, h, t)?.chunk_video()
                .ok_or_else(|| h.dom_exception(vm, "InvalidStateError", "Expected an encoded chunk SourceBuffer"))?;
            Ok((video, crate::webcodecs_js::resource_id(vm, h, input).is_some()))
        })?;
        let name = if video { "EncodedVideoChunk" } else { "EncodedAudioChunk" };
        let mut chunks = Vec::new();
        let mut collect = |cx: &mut JsContext, value| {
            let Media::Chunk(chunk) = crate::webcodecs_media::snapshot(cx, value, name)? else { unreachable!() };
            let Some(time_ns) = (chunk.timestamp as i64).checked_mul(1000) else {
                return Err(cx.vm.type_error("Chunk timestamp is outside the media timeline"));
            };
            let duration = match chunk.duration {
                Some(us) => (us as i64).checked_mul(1000),
                None if !video => crate::mse_engine::opus_packet_duration_ns(&chunk.bytes),
                None => None,
            };
            let Some(duration_ns) = duration.filter(|&d| d > 0 && time_ns.checked_add(d).is_some() && !chunk.bytes.is_empty()) else {
                return Err(cx.vm.type_error("Encoded chunks require data and a valid duration"));
            };
            chunks.push(PreparedChunk { chunk, time_ns, duration_ns });
            Ok(())
        };
        if single {
            collect(cx, input)?;
        } else if cx.iterable_to_list_checked(input, collect)?.is_none() {
            return Err(cx.vm.type_error("Expected an encoded chunk or sequence of chunks"));
        }
        let (vm, h) = host_parts(cx)?;
        begin_append(vm, h, t, AppendSource::Chunks(chunks, cap))?;
        Ok(())
    })
}

fn begin_append(vm: &mut Vm, h: &mut WebHost, t: JsValue, data: AppendSource) -> JsResult<JsValue> {
    let (ms_id, index) = sb_locate(vm, h, t)?;
    let ms = &h.media_playback.media_sources[&ms_id].state;
    let valid = match (&data, ms.source_buffers[index].chunk_video()) {
        (AppendSource::Buffer(_), None) => true,
        (AppendSource::Chunks(chunks, _), Some(video)) => chunks.iter().all(|c| c.chunk.video == video),
        _ => false,
    };
    if !valid { return Err(h.dom_exception(vm, "InvalidStateError", "Append does not match the SourceBuffer format")); }
    let node = ms.attached_media;
    let player = node.and_then(|n| h.media_playback.players.get(&n));
    // A worker's source hears of its element over the bridge.
    let (current_time_ns, failed) = mse_worker::element_position(h, ms_id)
        .unwrap_or_else(|| player.map_or((0, false), |p| (p.current_time_ns, p.error.is_some())));
    if failed {
        return Err(h.dom_exception(vm, "InvalidStateError", "The media element has an error"));
    }
    begin_update(vm, h, ms_id, index, BufferUpdate::Append { data, current_time_ns })
}

fn sb_remove(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| sb_id_or_removed(vm, h, t))?;
    if a.len() < 2 { return Err(cx.vm.type_error("remove requires start and end")); }
    let start = cx.to_number(arg(a, 0))?;
    if !start.is_finite() { return Err(cx.vm.type_error("Range start must be finite")); }
    let end = cx.to_number(arg(a, 1))?;
    let (vm, h) = host_parts(cx)?;
    let (ms_id, index) = sb_locate(vm, h, t)?;
    begin_update(vm, h, ms_id, index, BufferUpdate::Remove { start, end })
}

/// The bytes stay in the JS buffer until validation, eviction and reservation have succeeded.
enum BufferUpdate {
    Append { data: AppendSource, current_time_ns: i64 },
    Remove { start: f64, end: f64 },
}

fn begin_update(vm: &mut Vm, h: &mut WebHost, ms_id: u64, index: usize, update: BufferUpdate) -> JsResult<JsValue> {
    let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
    if ms.state.ready_state == MediaSourceReadyState::Closed {
        return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is closed"));
    }
    if ms.state.source_buffers[index].updating {
        return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is already updating"));
    }
    if let BufferUpdate::Remove { start, end } = update {
        let duration = ms.state.duration_secs();
        if duration.is_nan() || start < 0.0 || start > duration || end.is_nan() || end <= start {
            return Err(vm.type_error("Invalid SourceBuffer.remove range"));
        }
    }
    // Both operations reopen an ended source. For Append this precedes eviction.
    ms.reopen(&mut h.media_playback.pending_host_events);
    let sb = &mut ms.state.source_buffers[index];
    let sb_id = sb.id;
    let op = match update {
        BufferUpdate::Append { data, current_time_ns } => {
            let len = match &data {
                AppendSource::Buffer(value) => vm.as_bytes_view(*value).map_or(0, <[u8]>::len),
                AppendSource::Chunks(chunks, _) => chunks.iter().fold(0usize, |n, c| n.saturating_add(c.chunk.bytes.len())),
            };
            let room = sb.make_room(len, current_time_ns);
            let Some(reservation) = room.then(|| Reservation::acquire(len).ok()).flatten() else {
                // Eviction can release the last document reference only after publication.
                mse_worker::publish(h, ms_id, sb_id, false);
                return Err(h.dom_exception(vm, "QuotaExceededError", "SourceBuffer quota exceeded"));
            };
            let input = match data {
                AppendSource::Buffer(value) => AppendInput::Bytes(vm.as_bytes_view(value).unwrap_or_default().to_vec()),
                AppendSource::Chunks(chunks, cap) => {
                    h.media_playback.source_buffers.get_mut(&sb_id).unwrap().append_promise = Some(cap);
                    AppendInput::Chunks(chunks.into_iter().map(|PreparedChunk { chunk, time_ns, duration_ns }| CodedFrame {
                        pts_ns: time_ns, dts_ns: time_ns, duration_ns,
                        discard_padding_ns: 0, is_keyframe: !chunk.video || chunk.key, config_gen: 0,
                        bytes: std::sync::Arc::unwrap_or_clone(chunk.bytes),
                    }).collect())
                }
            };
            PendingSbOp::Append(input, reservation)
        }
        BufferUpdate::Remove { start, end } => PendingSbOp::Remove {
            start_ns: (start * 1e9).round() as i64,
            end_ns: (end * 1e9).round() as i64,
        },
    };
    sb.updating = true;
    sb.pending_op = Some(op);
    let record = &h.media_playback.source_buffers[&sb_id];
    if record.append_promise.is_none() { h.media_playback.pending_host_events.push_back((record.obj, "updatestart")); }
    h.media_playback.pending_sb_ops.push_back((ms_id, sb_id));
    Ok(JsValue::UNDEFINED)
}

fn sb_abort(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let (ms_id, index) = sb_locate(vm, h, t)?;
    let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
    if ms.state.ready_state != MediaSourceReadyState::Open {
        return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is not open"));
    }
    let sb = &mut ms.state.source_buffers[index];
    let sb_id = sb.id;
    if matches!(sb.pending_op, Some(PendingSbOp::Remove { .. })) {
        return Err(h.dom_exception(vm, "InvalidStateError", "A range removal cannot be aborted"));
    }
    let was_updating = sb.updating;
    sb.updating = false;
    sb.pending_op = None;
    sb.reset_parser_state();
    mse_worker::mirror(h, ms_id, || MirrorOp::Abort(sb_id));
    h.media_playback.pending_sb_ops.retain(|&op| op != (ms_id, sb_id));
    if was_updating { h.media_playback.finish_sb_update(sb_id, "abort"); }
    Ok(JsValue::UNDEFINED)
}

fn sb_change_type(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| sb_id_or_removed(vm, h, t))?;
    let format = buffer_format(cx, a, "changeType")?;
    let (vm, h) = host_parts(cx)?;
    let (ms_id, index) = sb_locate(vm, h, t)?;
    let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
    if ms.state.ready_state == MediaSourceReadyState::Closed {
        return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is closed"));
    }
    let sb = &mut ms.state.source_buffers[index];
    let sb_id = sb.id;
    if sb.updating { return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is updating")); }
    let Some(format) = format else {
        return Err(h.dom_exception(vm, "NotSupportedError", "Unsupported MSE format"));
    };
    sb.change_type(format.clone());
    ms.reopen(&mut h.media_playback.pending_host_events);
    mse_worker::mirror(h, ms_id, || MirrorOp::ChangeType { sb: sb_id, format });
    Ok(JsValue::UNDEFINED)
}

// ----- SourceBufferList (Proxy-backed) -----

fn alloc_sblist(vm: &mut Vm, h: &mut WebHost, ms_id: u64, active_only: bool) -> ObjId {
    let list_id = h.fresh_id();
    h.host_event_targets.insert(list_id, Vec::new());
    h.media_playback.sb_lists.insert(list_id, (ms_id, active_only));
    let target = h.alloc_with_proto(vm, HostClass::EventTargetObj, h.proto(vm, "SourceBufferList"), list_id, Vec::new());
    vm.temp_roots.push(target);
    let handler = h.media_playback.sblist_handler.unwrap();
    let proxy = vm.alloc_proxy(target.as_obj(), Some(handler), false, false);
    vm.temp_roots.pop();
    proxy
}

fn sblist_items(h: &WebHost, list_id: u64) -> impl Iterator<Item = ObjId> + '_ {
    let list = h.media_playback.sb_lists.get(&list_id);
    let source = list.and_then(|(id, _)| h.media_playback.media_sources.get(id));
    let active_only = list.is_some_and(|&(_, active)| active);
    source.into_iter().flat_map(|ms| ms.state.source_buffers.iter())
        .filter(move |sb| !active_only || sb.is_active())
        .filter_map(|sb| h.media_playback.source_buffers.get(&sb.id).map(|r| r.obj))
}

fn build_sblist_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_ordinary(None);
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if let Some(i) = cx.vm.atoms.array_index(key) {
            return with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, a[0], HostClass::EventTargetObj)?;
                Ok(sblist_items(h, id).nth(i as usize).map_or(JsValue::UNDEFINED, JsValue::from_obj))
            });
        }
        cx.get_prop(target, key, a[2])
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        let key = cx.to_property_key(a[1])?;
        if let Some(i) = cx.vm.atoms.array_index(key) {
            return with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, a[0], HostClass::EventTargetObj)?;
                Ok(JsValue::from_bool(sblist_items(h, id).nth(i as usize).is_some()))
            });
        }
        cx.mop_has(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    handler
}

fn install_source_buffer_list(vm: &mut Vm, h: &WebHost) {
    let proto = h.proto(vm, "SourceBufferList");
    accessor(vm, proto, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let list_id = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
        if !h.media_playback.sb_lists.contains_key(&list_id) {
            return Err(vm.type_error("Illegal invocation"));
        }
        Ok(JsValue::number(sblist_items(h, list_id).count() as f64))
    })), None);
    vm.define_value(proto, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    event_handlers!(vm, proto, media_handler; "addsourcebuffer", "removesourcebuffer");
}

// ----- TimeRanges, MediaError, VideoPlaybackQuality, MediaCapabilities, EME -----

pub(crate) fn alloc_time_ranges(vm: &mut Vm, h: &mut WebHost, ranges: Vec<(f64, f64)>) -> JsValue {
    let id = h.fresh_id();
    h.media_playback.time_ranges.insert(id, ranges);
    h.alloc(vm, HostClass::TimeRanges, id, Vec::new())
}

pub(crate) fn alloc_media_error(vm: &mut Vm, h: &mut WebHost, code: u16, message: String) -> JsValue {
    let id = h.fresh_id();
    h.media_playback.media_errors.insert(id, (code, message));
    h.alloc(vm, HostClass::MediaError, id, Vec::new())
}

pub(crate) fn alloc_playback_quality(
    vm: &mut Vm,
    h: &mut WebHost,
    creation_time: f64,
    total: u32,
    dropped: u32,
    corrupted: u32,
) -> JsValue {
    let id = h.fresh_id();
    h.media_playback.playback_qualities.insert(id, (creation_time, total, dropped, corrupted));
    h.alloc(vm, HostClass::VideoPlaybackQuality, id, Vec::new())
}

fn install_time_ranges(vm: &mut Vm, h: &WebHost) {
    let proto = h.proto(vm, "TimeRanges");
    accessor(vm, proto, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::TimeRanges)?;
        Ok(JsValue::number(h.media_playback.time_ranges.get(&id).map_or(0, Vec::len) as f64))
    })), None);
    method(vm, proto, "start", 1, |cx, t, a| {
        let idx = cx.to_uint32(arg(a, 0))? as usize;
        let (vm, h) = host_parts(cx)?;
        let id = h.receiver_id(vm, t, HostClass::TimeRanges)?;
        let Some(&(s, _)) = h.media_playback.time_ranges.get(&id).and_then(|r| r.get(idx)) else {
            return Err(h.dom_exception(vm, "IndexSizeError", "TimeRanges index out of bounds"));
        };
        Ok(JsValue::number(s))
    });
    method(vm, proto, "end", 1, |cx, t, a| {
        let idx = cx.to_uint32(arg(a, 0))? as usize;
        let (vm, h) = host_parts(cx)?;
        let id = h.receiver_id(vm, t, HostClass::TimeRanges)?;
        let Some(&(_, e)) = h.media_playback.time_ranges.get(&id).and_then(|r| r.get(idx)) else {
            return Err(h.dom_exception(vm, "IndexSizeError", "TimeRanges index out of bounds"));
        };
        Ok(JsValue::number(e))
    });
}

fn install_media_error(vm: &mut Vm, h: &WebHost) {
    let proto = h.proto(vm, "MediaError");
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    for (name, code) in [
        ("MEDIA_ERR_ABORTED", 1),
        ("MEDIA_ERR_NETWORK", 2),
        ("MEDIA_ERR_DECODE", 3),
        ("MEDIA_ERR_SRC_NOT_SUPPORTED", 4),
    ] {
        let key = vm.atoms.intern(name);
        for obj in [proto, ctor] {
            vm.define_value(obj, key, JsValue::from_i32(code), PropFlags(PropFlags::ENUMERABLE));
        }
    }
    accessor(vm, proto, "code", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::MediaError)?;
        Ok(JsValue::number(f64::from(h.media_playback.media_errors.get(&id).map_or(0, |e| e.0))))
    })), None);
    accessor(vm, proto, "message", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::MediaError)?;
        let msg = h.media_playback.media_errors.get(&id).map_or("", |e| e.1.as_str());
        Ok(vm.new_string(msg))
    })), None);
}

fn install_playback_quality(vm: &mut Vm, h: &WebHost) {
    let proto = h.proto(vm, "VideoPlaybackQuality");
    accessor(vm, proto, "creationTime", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::VideoPlaybackQuality)?;
        Ok(JsValue::number(h.media_playback.playback_qualities.get(&id).map_or(0.0, |q| q.0)))
    })), None);
    accessor(vm, proto, "totalVideoFrames", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::VideoPlaybackQuality)?;
        Ok(JsValue::number(f64::from(h.media_playback.playback_qualities.get(&id).map_or(0, |q| q.1))))
    })), None);
    accessor(vm, proto, "droppedVideoFrames", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::VideoPlaybackQuality)?;
        Ok(JsValue::number(f64::from(h.media_playback.playback_qualities.get(&id).map_or(0, |q| q.2))))
    })), None);
    accessor(vm, proto, "corruptedVideoFrames", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::VideoPlaybackQuality)?;
        Ok(JsValue::number(f64::from(h.media_playback.playback_qualities.get(&id).map_or(0, |q| q.3))))
    })), None);
}

fn install_media_capabilities_and_eme(vm: &mut Vm, h: &mut WebHost) {
    let mc_proto = h.proto(vm, "MediaCapabilities");
    method(vm, mc_proto, "decodingInfo", 1, |cx, t, a| codec_info(cx, t, arg(a, 0), CodecQuery::Decode));
    method(vm, mc_proto, "encodingInfo", 1, |cx, t, a| codec_info(cx, t, arg(a, 0), CodecQuery::Encode));
    let mc_id = h.fresh_id();
    let mc_val = h.alloc(vm, HostClass::MediaCapabilities, mc_id, Vec::new());

    if let Some(nav) = h.try_proto_for_realm(vm.current_realm(), "Navigator") {
        crate::navigator_js::navigator_getter(vm, h, "mediaCapabilities", mc_val);
        if h.config.worker_scope.is_none() { install_eme(vm, h, nav); }
    }
}

// Temporary Clear Key sessions (EME §6–§9). The CDM owns its keys for the lifetime of a
// session. An element's association survives load() and is independent of its media source.
fn install_eme(vm: &mut Vm, h: &mut WebHost, nav: ObjId) {
    use crate::messaging_js::{define_interface, illegal};
    let media = h.proto(vm, "HTMLMediaElement");
    crate::events_js::event_handlers!(vm, media; "encrypted", "waitingforkey");
    key_event_interface(vm, h, false);
    if !crate::locks_js::secure_context(h) { return; }
    key_event_interface(vm, h, true);
    let access = define_interface(vm, h, "MediaKeySystemAccess", "", illegal);
    let keys = define_interface(vm, h, "MediaKeys", "", illegal);
    let session = define_interface(vm, h, "MediaKeySession", "EventTarget", illegal);
    let statuses = define_interface(vm, h, "MediaKeyStatusMap", "", illegal);
    macro_rules! readonly {
        ($proto:expr, $($name:literal),+) => { $(accessor(vm, $proto, $name,
            Some(|cx, t, _| key_call(cx, t, $name, &[])), None);)+ };
    }
    macro_rules! promised {
        ($proto:expr, $($name:literal => $n:expr),+) => { $(method(vm, $proto, $name, $n, |cx, t, a| {
            Capability::run(cx, |cx| key_call(cx, t, $name, a))
        });)+ };
    }
    macro_rules! sync {
        ($proto:expr, $($name:literal => $n:expr),+) => { $(method(vm, $proto, $name, $n,
            |cx, t, a| key_call(cx, t, $name, a));)+ };
    }
    promised!(nav, "requestMediaKeySystemAccess" => 2);
    readonly!(media, "mediaKeys");
    promised!(media, "setMediaKeys" => 1);
    readonly!(access, "keySystem");
    sync!(access, "getConfiguration" => 0);
    promised!(access, "createMediaKeys" => 0);
    sync!(keys, "createSession" => 0);
    promised!(keys, "setServerCertificate" => 1, "getStatusForPolicy" => 0);
    readonly!(session, "sessionId", "expiration", "keyStatuses");
    accessor(vm, session, "closed", Some(|cx, t, _| {
        match key_call(cx, t, "closed", &[]) {
            Ok(promise) => Ok(promise),
            Err(error) => Capability::from_result(cx, Err(error)),
        }
    }), None);
    promised!(session, "generateRequest" => 2, "update" => 1, "load" => 1, "close" => 0, "remove" => 0);
    crate::events_js::event_handlers!(vm, session; "message", "keystatuseschange");
    readonly!(statuses, "size");
    sync!(statuses, "has" => 1, "get" => 1, "entries" => 0, "keys" => 0, "values" => 0, "forEach" => 1);
    let entries = own(vm, statuses, "entries");
    vm.define_value(statuses, Atom::SYM_ITERATOR, entries, PropFlags::HIDDEN);
}

fn key_event_interface(vm: &mut Vm, h: &mut WebHost, message: bool) {
    let (class, ctor, ty, data): (_, NativeCallback, _, _) = if message {
        ("MediaKeyMessageEvent", |cx, _, a| key_event(cx, a, true), "messageType", "message")
    } else {
        ("MediaEncryptedEvent", |cx, _, a| key_event(cx, a, false), "initDataType", "initData")
    };
    let proto = crate::messaging_js::define_interface(vm, h, class, "Event", ctor);
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    vm.define_value(ctor, Atom::LENGTH, JsValue::from_i32(if message { 2 } else { 1 }), PropFlags(PropFlags::CONFIGURABLE));
    let get: [NativeCallback; 4] = [
        |cx, t, _| key_event_field(cx, t, false, 1), |cx, t, _| key_event_field(cx, t, false, 2),
        |cx, t, _| key_event_field(cx, t, true, 1), |cx, t, _| key_event_field(cx, t, true, 2),
    ];
    let i = if message { 2 } else { 0 };
    accessor(vm, proto, ty, Some(get[i]), None);
    accessor(vm, proto, data, Some(get[i + 1]), None);
}

fn key_event_field(cx: &mut JsContext, t: JsValue, message: bool, index: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, t, HostClass::Event)?;
    if internal(vm, t, 0) != JsValue::from_bool(message) { return Err(vm.type_error("Illegal invocation")); }
    Ok(internal(vm, t, index))
}

fn key_event(cx: &mut JsContext, a: &[JsValue], message: bool) -> JsResult<JsValue> {
    let class = if message { "MediaKeyMessageEvent" } else { "MediaEncryptedEvent" };
    let event = crate::events_js::construct_event(cx, a, class)?;
    cx.root(event);
    let init = arg(a, 1);
    let (ty, data) = if message {
        if !init.is_object() { return Err(cx.vm.type_error("Missing message information")); }
        let data = required(cx, init, "message")?;
        cx.root(data);
        let ty = enum_member(cx, init, "messageType", &["license-request", "license-renewal", "license-release", "individualization-request"])?
            .ok_or_else(|| cx.vm.type_error("Missing messageType"))?;
        (ty, data)
    } else if init.is_nullish() { (String::new(), JsValue::NULL) } else {
        let data = prop(cx, init, "initData")?;
        cx.root(data);
        let ty = prop(cx, init, "initDataType")?;
        (if ty.is_undefined() { String::new() } else { cx.to_string(ty)?.to_string() }, if data.is_nullish() { JsValue::NULL } else { data })
    };
    if (message || !data.is_null()) && !data.as_obj().is_some_and(|o| cx.vm.is_array_buffer(o) && !cx.vm.is_resizable_buffer_source(o)) {
        return Err(cx.vm.type_error("Expected a fixed ArrayBuffer"));
    }
    let ty = cx.vm.new_string(&ty);
    cx.vm.host_internal_mut(event.as_obj().unwrap()).unwrap().extend([JsValue::from_bool(message), ty, data]);
    Ok(event)
}

/// A request has one message, kept on the session until its event task runs.
pub(crate) fn media_host_event(vm: &mut Vm, h: &mut WebHost, target: ObjId, kind: &str) -> JsValue {
    let live = LiveEvent::new(kind, false, false, JsValue::UNDEFINED);
    if kind != "message" { return h.new_event(vm, "Event", live).1; }
    let event = h.new_event(vm, "MediaKeyMessageEvent", live).1;
    let data = vm.host_internal_mut(target).and_then(|v| v.pop()).unwrap_or(JsValue::NULL);
    let ty = vm.new_string("license-request");
    vm.host_internal_mut(event.as_obj().unwrap()).unwrap().extend([JsValue::TRUE, ty, data]);
    event
}

fn key_call(cx: &mut JsContext, t: JsValue, name: &str, a: &[JsValue]) -> JsResult<JsValue> {
    let (doc, cached) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        if name == "requestMediaKeySystemAccess" {
            let owner = crate::navigator_js::navigator_doc(vm, h, t)?;
            if !h.policy_allows(owner, "encrypted-media") {
                return Err(h.dom_exception(vm, "SecurityError", "Encrypted media blocked by permissions policy"));
            }
        }
        if matches!(name, "mediaKeys" | "setMediaKeys") { crate::html_media::media_node(vm, h, t)?; }
        Ok((doc, h.frames.frame_protos.get(&(doc, "ClearKeyController")).copied()))
    })?;
    let api = if let Some(api) = cached { api } else {
        let factory = crate::cache_js::compile_function(cx, CLEAR_KEY, "clear-key")?;
        let supported = cx.vm.new_native_fn("supported", 2, |cx, _, a| {
            let mime = cx.to_string(arg(a, 0))?;
            let video = cx.vm.truthy(arg(a, 1));
            let (_, h) = host_parts(cx)?;
            let p = probe_mime(&mime, &h.media_playback.codec_support, true, None);
            Ok(JsValue::from_bool(p.supported && p.has_video == video && p.has_audio != video
                && crate::media_codecs::key_system_type(&mime, video)))
        }, false);
        let session = cx.vm.new_native_fn("newSession", 0, |cx, _, _| with_host(cx, |vm, h| {
            let id = h.fresh_id();
            h.host_event_targets.insert(id, Vec::new());
            Ok(h.alloc_with_proto(vm, HostClass::EventTargetObj, h.proto(vm, "MediaKeySession"), id, Vec::new()))
        }), false);
        let queue = cx.vm.new_native_fn("queue", 2, |cx, _, a| with_host(cx, |vm, h| {
            let session = arg(a, 0);
            h.receiver_id(vm, session, HostClass::EventTargetObj)?;
            let obj = session.as_obj().unwrap();
            let data = arg(a, 1);
            let kind = if data.is_undefined() { "keystatuseschange" } else {
                vm.host_internal_mut(obj).unwrap().push(data);
                "message"
            };
            h.media_playback.pending_host_events.push_back((obj, kind));
            Ok(JsValue::UNDEFINED)
        }), false);
        let buffer = cx.vm.new_native_fn("buffer", 1, |cx, _, a| {
            let v = arg(a, 0);
            let Some(o) = v.as_obj().filter(|o| !cx.vm.is_resizable_buffer_source(*o)) else {
                return Err(cx.vm.type_error("Expected a fixed BufferSource"));
            };
            let backing = cx.vm.typed_array_info(o).map(|view| view.buffer)
                .or_else(|| cx.vm.data_view_info(o).map(|view| view.buffer)).unwrap_or(o);
            if !cx.vm.is_array_buffer(backing) { return Err(cx.vm.type_error("Expected non-shared data")); }
            let bytes = cx.vm.as_bytes_view(v).unwrap_or_default().to_vec();
            Ok(JsValue::from_obj(cx.vm.new_array_buffer(bytes)))
        }, false);
        let mut args = vec![supported, session, queue, buffer];
        with_host(cx, |vm, h| {
            for name in ["MediaKeySystemAccess", "MediaKeys", "MediaKeyStatusMap"] { args.push(h.proto(vm, name)); }
            Ok(())
        })?;
        let args: Vec<_> = args.into_iter().map(JsValue::from_obj).collect();
        let value = cx.call(JsValue::from_obj(factory), JsValue::UNDEFINED, &args)?;
        let api = value.as_obj().unwrap();
        with_host(cx, |_, h| { h.frames.frame_protos.insert((doc, "ClearKeyController"), api); Ok(()) })?;
        api
    };
    let function = own(cx.vm, api, name);
    cx.call(function, t, a)
}

/// Constructed lazily in the calling realm. Private weak maps keep a session's keys and
/// promises alive only while their owners are reachable, including during event dispatch.
const CLEAR_KEY: &str = r#"(function (supported, newSession, queue, buffer, accessProto, keysProto, statusProto) {
  'use strict';
  const configurations = new WeakMap(), keys = new WeakSet(), sessions = new WeakMap();
  const maps = new WeakMap(), attached = new WeakMap();
  const invalid = () => { throw new TypeError('Invalid Clear Key data'); };
  const error = name => { throw new DOMException('Clear Key: ' + name, name); };
  function get(map, obj) {
    if (!map.has(obj)) throw new TypeError('Illegal invocation');
    return map.get(obj);
  }
  function checkKeys(obj) {
    if (!keys.has(obj)) throw new TypeError('Expected MediaKeys');
  }
  function list(value, convert) {
    if (value === undefined) return [];
    if (!value || typeof value !== 'object' || typeof value[Symbol.iterator] !== 'function') invalid();
    return Array.from(value, convert);
  }
  function dict(value) {
    if (value == null) return {};
    if (typeof value !== 'object' && typeof value !== 'function') invalid();
    return value;
  }
  const text = v => v === undefined ? '' : '' + v;
  function requirement(v) {
    if (v === undefined) return 'optional';
    const name = text(v);
    if (!['required', 'optional', 'not-allowed'].includes(name)) invalid();
    return name;
  }
  function capability(value) {
    const {contentType, encryptionScheme, robustness} = dict(value);
    return {contentType: text(contentType), encryptionScheme: encryptionScheme == null ? null : text(encryptionScheme),
            robustness: text(robustness)};
  }
  function configuration(value) {
    const c = dict(value);
    return {audioCapabilities: list(c.audioCapabilities, capability),
            distinctiveIdentifier: requirement(c.distinctiveIdentifier), initDataTypes: list(c.initDataTypes, text),
            label: text(c.label), persistentState: requirement(c.persistentState),
            sessionTypes: list(c.sessionTypes, text), videoCapabilities: list(c.videoCapabilities, capability)};
  }
  function select(c) {
    if (c.distinctiveIdentifier === 'required' || c.persistentState === 'required'
        || c.sessionTypes.some(t => t !== 'temporary')) return false;
    c.distinctiveIdentifier = c.persistentState = 'not-allowed';
    if (!c.sessionTypes.length) c.sessionTypes.push('temporary');
    if (c.initDataTypes.length) {
      c.initDataTypes = c.initDataTypes.filter(t => ['webm', 'keyids', 'cenc'].includes(t));
      if (!c.initDataTypes.length) return false;
    }
    if (!c.audioCapabilities.length && !c.videoCapabilities.length) return false;
    for (const kind of ['audioCapabilities', 'videoCapabilities']) {
      if (!c[kind].length) continue;
      if (c[kind].some(item => !item.contentType)) return false;
      c[kind] = c[kind].filter(item => !item.robustness && [null, 'cenc'].includes(item.encryptionScheme)
        && supported(item.contentType, kind === 'videoCapabilities'));
      if (!c[kind].length) return false;
    }
    return true;
  }
  function bytes(input) {
    const data = new Uint8Array(buffer(input));
    if (!data.length) invalid();
    return data;
  }
  function parse(data) {
    try { return JSON.parse(new TextDecoder('utf-8', {fatal:true}).decode(data)); }
    catch (_) { invalid(); }
  }
  function binary(data) {
    let result = '';
    for (const byte of data) result += String.fromCharCode(byte);
    return result;
  }
  function encode(s) { return btoa(s).replace(/\+/g,'-').replace(/\//g,'_').replace(/=+$/, ''); }
  function decode(s) {
    if (typeof s !== 'string' || !/^[a-zA-Z0-9_-]+$/.test(s) || s.length % 4 === 1) invalid();
    const raw = atob(s.replace(/-/g,'+').replace(/_/g,'/'));
    if (encode(raw) !== s) invalid();
    return raw;
  }
  function keyId(id) {
    const raw = decode(id);
    if (raw.length > 512) invalid();
    return raw;
  }
  function initIds(type, data) {
    if (!type) invalid();
    if (type === 'webm') {
      if (data.length > 512) invalid();
      return [encode(binary(data))];
    }
    if (type === 'keyids') {
      const kids = parse(data)?.kids;
      if (!Array.isArray(kids) || !kids.length) invalid();
      for (const id of kids) keyId(id);
      return kids;
    }
    if (type !== 'cenc') error('NotSupportedError');
    const view = new DataView(data.buffer), kids = [];
    // ISO common-system PSSH, version 1. Validate box and array extents before reading IDs.
    for (let start = 0; start < data.length;) {
      if (data.length - start < 32 || view.getUint32(start + 4) !== 0x70737368) invalid();
      const end = start + (view.getUint32(start) || data.length - start);
      if (end > data.length || end - start < 32) invalid();
      if (data[start+8] === 1 && view.getUint32(start+12) === 0x1077efec
          && view.getUint32(start+16) === 0xc0b24d02 && view.getUint32(start+20) === 0xace33c1e
          && view.getUint32(start+24) === 0x52e2fb4b) {
        const limit = start + 32 + view.getUint32(start + 28) * 16;
        if (limit + 4 > end || limit + 4 + view.getUint32(limit) !== end) invalid();
        for (let i = start + 32; i < limit; i += 16) kids.push(encode(binary(data.subarray(i, i + 16))));
      }
      start = end;
    }
    if (!kids.length) error('NotSupportedError');
    return kids;
  }
  function session(obj) {
    const s = get(sessions, obj);
    if (s.state !== 'callable') error('InvalidStateError');
    return s;
  }
  function initialize(obj) {
    const s = get(sessions, obj);
    if (s.state !== 'new') error('InvalidStateError');
    s.state = 'initializing';
    return s;
  }
  function clear(obj, s) {
    if (!s.licenses.size) return;
    s.licenses.clear();
    queue(obj);
  }
  function entries(obj) {
    const ids = Array.from(get(maps, obj).keys()).sort();
    return ids.map(id => [Uint8Array.from(id, ch => ch.charCodeAt(0)).buffer, 'usable']);
  }
  return {
    requestMediaKeySystemAccess(system, candidates) {
      if (arguments.length < 2) invalid();
      const name = '' + system, options = list(candidates, configuration);
      if (!name || !options.length) invalid();
      const config = name === 'org.w3.clearkey' && options.find(select);
      if (!config) error('NotSupportedError');
      const access = Object.create(accessProto);
      configurations.set(access, config);
      return access;
    },
    keySystem() { get(configurations, this); return 'org.w3.clearkey'; },
    getConfiguration() { return configuration(get(configurations, this)); },
    createMediaKeys() {
      get(configurations, this);
      const obj = Object.create(keysProto);
      keys.add(obj);
      return obj;
    },
    mediaKeys() { return attached.get(this) ?? null; },
    setMediaKeys(value) {
      if (!arguments.length) invalid();
      if (value == null) attached.delete(this);
      else { checkKeys(value); attached.set(this, value); }
    },
    getStatusForPolicy(policy) {
      checkKeys(this);
      const version = dict(policy).minHdcpVersion;
      if (version === undefined) invalid();
      return text(version) ? 'output-restricted' : 'usable';
    },
    setServerCertificate(cert) { checkKeys(this); bytes(cert); return false; },
    createSession(type = 'temporary') {
      checkKeys(this);
      const name = text(type);
      if (name === 'persistent-license') error('NotSupportedError');
      if (name !== 'temporary') invalid();
      const obj = newSession(), statuses = Object.create(statusProto), licenses = new Map();
      let resolve;
      const closed = new Promise(r => { resolve = r; });
      maps.set(statuses, licenses);
      sessions.set(obj, {state:'new', id:'', statuses, licenses, closed, resolve});
      return obj;
    },
    sessionId() { return get(sessions, this).id; },
    expiration() { get(sessions, this); return NaN; },
    keyStatuses() { return get(sessions, this).statuses; },
    closed() { return get(sessions, this).closed; },
    generateRequest(type, input) {
      const name = text(type), data = bytes(input), s = initialize(this);
      const kids = initIds(name, data);
      s.id = encode(binary(crypto.getRandomValues(new Uint8Array(16))));
      s.state = 'callable';
      queue(this, new TextEncoder().encode(JSON.stringify({kids, type:'temporary'})).buffer);
    },
    load(id) { text(id); initialize(this); invalid(); },
    update(input) {
      const data = bytes(input), s = session(this);
      if (data.length > 65536 || data.some(b => b > 127)) invalid();
      const jwk = parse(data);
      if (!Array.isArray(jwk?.keys) || !jwk.keys.length || (jwk.type !== undefined && jwk.type !== 'temporary')) invalid();
      const changes = jwk.keys.map(item => {
        if (item?.kty !== 'oct') invalid();
        const key = decode(item.k);
        if (key.length !== 16) invalid();
        return [keyId(item.kid), key];
      });
      for (const [id, key] of changes) s.licenses.set(id, key);
      queue(this);
    },
    close() {
      const s = get(sessions, this);
      if (s.state === 'closed') return;
      session(this);
      s.state = 'closed';
      clear(this, s);
      s.resolve('closed-by-application');
    },
    remove() { clear(this, session(this)); },
    size() { return get(maps, this).size; },
    has(kid) { return get(maps, this).has(binary(new Uint8Array(buffer(kid)))); },
    get(kid) { return get(maps, this).has(binary(new Uint8Array(buffer(kid)))) ? 'usable' : undefined; },
    entries() { return entries(this).values(); },
    keys() { return entries(this).map(e => e[0]).values(); },
    values() { return entries(this).map(e => e[1]).values(); },
    forEach(callback, receiver) {
      if (typeof callback !== 'function') invalid();
      for (const [key, status] of entries(this)) callback.call(receiver, status, key, this);
    }
  };
})"#;

/// A `MediaDecodingConfiguration` / `MediaEncodingConfiguration`, converted as its IDL dictionary
/// is and checked as Media Capabilities asks: a listed `type`, `video` or `audio`, and members that
/// fit the type.
struct MediaConfig {
    media_type: String,
    video: Option<VideoConfig>,
    audio: Option<String>,
    /// The demuxers do not decode encrypted samples, and the audio pipeline is stereo.
    unsupported_option: bool,
    /// The converted dictionary, a fresh object: the result's `configuration`.
    dictionary: ObjId,
}

fn required(cx: &mut JsContext, obj: JsValue, key: &str) -> JsResult<JsValue> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() { return Err(cx.vm.type_error(&format!("Missing required member '{key}'"))); }
    Ok(v)
}

/// The optional member `key`, which must be one of `values`.
fn enum_member(cx: &mut JsContext, obj: JsValue, key: &str, values: &[&str]) -> JsResult<Option<String>> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() { return Ok(None); }
    let text = cx.to_string(v)?.to_string();
    if !values.contains(&text.as_str()) { return Err(cx.vm.type_error(&format!("'{text}' is not a valid {key}"))); }
    Ok(Some(text))
}

/// The IDL type of a configuration member.
#[derive(Clone, Copy)]
enum Idl { Text, NullableText, Bool, Uint32, Uint64, Double, Enum(&'static [&'static str]) }

/// What an absent member converts to: nothing, or its default value.
#[derive(Clone, Copy)]
enum Absent { Skip, Null, Text(&'static str) }

/// The member `key` of the dictionary `dict` converted to `ty` (Web IDL §3.2), and kept in `out`, the
/// fresh dictionary a result returns; `None` when absent without a default. The members of a
/// dictionary convert in lexicographic order, those it inherits first.
fn member(cx: &mut JsContext, dict: JsValue, out: ObjId, key: &str, ty: Idl, absent: Absent) -> JsResult<Option<JsValue>> {
    let v = if dict.is_object() { prop(cx, dict, key)? } else { JsValue::UNDEFINED };
    let value = match ty {
        _ if v.is_undefined() => match absent {
            Absent::Skip => None,
            Absent::Null => Some(JsValue::NULL),
            Absent::Text(text) => Some(cx.vm.new_string(text)),
        },
        Idl::NullableText if v.is_null() => Some(JsValue::NULL),
        Idl::Text | Idl::NullableText => {
            let text = cx.to_string(v)?;
            Some(cx.vm.new_string(&text))
        }
        Idl::Bool => Some(JsValue::from_bool(cx.vm.truthy(v))),
        Idl::Uint32 => Some(JsValue::number(f64::from(cx.to_uint32(v)?))),
        // `unsigned long long`: the integer part, modulo 2^64.
        Idl::Uint64 => {
            let n = cx.to_number(v)?;
            Some(JsValue::number(if n.is_finite() { n.trunc().rem_euclid(2f64.powi(64)) + 0. } else { 0. }))
        }
        Idl::Double => {
            let n = cx.to_number(v)?;
            if !n.is_finite() { return Err(cx.vm.type_error(&format!("The {key} must be finite"))); }
            Some(JsValue::number(n))
        }
        Idl::Enum(values) => {
            let text = cx.to_string(v)?;
            if !values.contains(&&*text) { return Err(cx.vm.type_error(&format!("'{text}' is not a valid {key}"))); }
            Some(cx.vm.new_string(&text))
        }
    };
    if let Some(value) = value { field(cx.vm, out, key, value); }
    Ok(value)
}

fn required_member(cx: &mut JsContext, dict: JsValue, out: ObjId, key: &str, ty: Idl) -> JsResult<JsValue> {
    match member(cx, dict, out, key, ty, Absent::Skip)? {
        Some(value) => Ok(value),
        None => Err(cx.vm.type_error(&format!("Missing required member '{key}'"))),
    }
}

/// A dictionary-typed member: its value (`null` converts as an empty dictionary) and the fresh
/// dictionary `out` keeps for it; `None` when absent.
fn dictionary_member(cx: &mut JsContext, dict: JsValue, out: ObjId, key: &str) -> JsResult<Option<(JsValue, ObjId)>> {
    let v = if dict.is_object() { prop(cx, dict, key)? } else { JsValue::UNDEFINED };
    if v.is_undefined() { return Ok(None); }
    if !v.is_object() && !v.is_null() { return Err(cx.vm.type_error(&format!("The {key} member must be a dictionary"))); }
    let converted = cx.vm.new_object();
    field(cx.vm, out, key, JsValue::from_obj(converted));
    Ok(Some((v, converted)))
}

/// The text of a converted string member.
fn text_of(cx: &mut JsContext, v: Option<JsValue>) -> JsResult<Option<String>> {
    v.map(|v| cx.to_string(v).map(|text| text.to_string())).transpose()
}

fn check_content_type(cx: &mut JsContext, text: &str, video: bool, rtp: bool) -> JsResult<()> {
    if !(if rtp { is_valid_rtp_content_type } else { is_valid_content_type })(text, video) {
        return Err(cx.vm.type_error(&format!("'{text}' is not a valid {} contentType", if video { "video" } else { "audio" })));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum CodecQuery { Decode, Encode }

/// A `VideoConfiguration`: what the codec probe reads, the framerate, and whether it has dynamic
/// range members and a `scalabilityMode`.
fn video_configuration(cx: &mut JsContext, v: JsValue, out: ObjId) -> JsResult<(VideoConfig, f64, bool, bool)> {
    required_member(cx, v, out, "bitrate", Idl::Uint64)?;
    let gamut = member(cx, v, out, "colorGamut", Idl::Enum(&["srgb", "p3", "rec2020"]), Absent::Skip)?;
    let content_type = required_member(cx, v, out, "contentType", Idl::Text)?;
    let framerate = required_member(cx, v, out, "framerate", Idl::Double)?;
    member(cx, v, out, "hasAlphaChannel", Idl::Bool, Absent::Skip)?;
    let hdr_metadata = member(cx, v, out, "hdrMetadataType", Idl::Enum(&["smpteSt2086", "smpteSt2094-10", "smpteSt2094-40"]), Absent::Skip)?;
    let height = required_member(cx, v, out, "height", Idl::Uint32)?;
    let scalability = member(cx, v, out, "scalabilityMode", Idl::Text, Absent::Skip)?;
    member(cx, v, out, "spatialScalability", Idl::Bool, Absent::Skip)?;
    let transfer = member(cx, v, out, "transferFunction", Idl::Enum(&["srgb", "pq", "hlg"]), Absent::Skip)?;
    let width = required_member(cx, v, out, "width", Idl::Uint32)?;
    let dynamic_range = hdr_metadata.is_some() || gamut.is_some() || transfer.is_some();
    let size = |v: JsValue| v.as_number().unwrap_or_default() as u32;
    let config = VideoConfig {
        content_type: text_of(cx, Some(content_type))?.unwrap_or_default(), size: (size(width), size(height)),
        hdr_metadata: text_of(cx, hdr_metadata)?, gamut: text_of(cx, gamut)?, transfer: text_of(cx, transfer)?,
    };
    Ok((config, framerate.as_number().unwrap_or_default(), dynamic_range, scalability.is_some()))
}

/// An `AudioConfiguration`: its content type, and whether it asks for what no decoder here does,
/// spatial rendering or surround Opus.
fn audio_configuration(cx: &mut JsContext, a: JsValue, out: ObjId) -> JsResult<(String, bool)> {
    member(cx, a, out, "bitrate", Idl::Uint64, Absent::Skip)?;
    let channels = member(cx, a, out, "channels", Idl::Text, Absent::Skip)?;
    let content_type = required_member(cx, a, out, "contentType", Idl::Text)?;
    member(cx, a, out, "samplerate", Idl::Uint32, Absent::Skip)?;
    let spatial = member(cx, a, out, "spatialRendering", Idl::Bool, Absent::Skip)?;
    let content_type = text_of(cx, Some(content_type))?.unwrap_or_default();
    let surround = text_of(cx, channels)?.is_some_and(|c| beyond_stereo_opus(&content_type, &c));
    Ok((content_type, surround || spatial.is_some_and(|s| cx.vm.truthy(s))))
}

/// A `MediaCapabilitiesKeySystemConfiguration`: whether it names an `audio` and a `video` track.
fn key_system_configuration(cx: &mut JsContext, keys: JsValue, out: ObjId) -> JsResult<(bool, bool)> {
    const REQUIREMENT: Idl = Idl::Enum(&["required", "optional", "not-allowed"]);
    let audio = track_configuration(cx, keys, out, "audio")?;
    member(cx, keys, out, "distinctiveIdentifier", REQUIREMENT, Absent::Text("optional"))?;
    member(cx, keys, out, "initDataType", Idl::Text, Absent::Text(""))?;
    required_member(cx, keys, out, "keySystem", Idl::Text)?;
    member(cx, keys, out, "persistentState", REQUIREMENT, Absent::Text("optional"))?;
    let sessions = if keys.is_object() { prop(cx, keys, "sessionTypes")? } else { JsValue::UNDEFINED };
    if !sessions.is_undefined() {
        // `sequence<DOMString>`: each item converts as the iteration reaches it.
        let mut types = Vec::new();
        if cx.iterable_to_list_checked(sessions, |cx, item| { types.push(cx.to_string(item)?); Ok(()) })?.is_none() {
            return Err(cx.vm.type_error("sessionTypes must be a sequence"));
        }
        let types = types.iter().map(|text| cx.vm.new_string(text)).collect();
        let types = cx.vm.new_array(types);
        field(cx.vm, out, "sessionTypes", JsValue::from_obj(types));
    }
    let video = track_configuration(cx, keys, out, "video")?;
    Ok((audio, video))
}

/// The `KeySystemTrackConfiguration` member `key`: whether it is present.
fn track_configuration(cx: &mut JsContext, keys: JsValue, out: ObjId, key: &str) -> JsResult<bool> {
    let Some((track, converted)) = dictionary_member(cx, keys, out, key)? else { return Ok(false) };
    member(cx, track, converted, "encryptionScheme", Idl::NullableText, Absent::Null)?;
    member(cx, track, converted, "robustness", Idl::Text, Absent::Text(""))?;
    Ok(true)
}

fn media_config(cx: &mut JsContext, cfg: JsValue, query: CodecQuery) -> JsResult<MediaConfig> {
    if !cfg.is_object() { return Err(cx.vm.type_error("A media configuration object is required")); }
    let dictionary = cx.vm.new_object();
    cx.root(JsValue::from_obj(dictionary));
    let audio = match dictionary_member(cx, cfg, dictionary, "audio")? {
        Some((a, out)) => Some(audio_configuration(cx, a, out)?),
        None => None,
    };
    let video = match dictionary_member(cx, cfg, dictionary, "video")? {
        Some((v, out)) => Some(video_configuration(cx, v, out)?),
        None => None,
    };
    let keys = match query {
        CodecQuery::Decode => match dictionary_member(cx, cfg, dictionary, "keySystemConfiguration")? {
            Some((keys, out)) => Some(key_system_configuration(cx, keys, out)?),
            None => None,
        },
        CodecQuery::Encode => None,
    };
    let types: &'static [&'static str] = match query {
        CodecQuery::Decode => &["file", "media-source", "webrtc"],
        CodecQuery::Encode => &["record", "webrtc"],
    };
    let ty = required_member(cx, cfg, dictionary, "type", Idl::Enum(types))?;
    let media_type = text_of(cx, Some(ty))?.unwrap_or_default();
    let rtp = media_type == "webrtc";
    if video.is_none() && audio.is_none() { return Err(cx.vm.type_error("A configuration needs 'video' or 'audio'")); }
    if let Some((v, framerate, dynamic_range, scalability)) = &video {
        check_content_type(cx, &v.content_type, true, rtp)?;
        if *framerate <= 0. { return Err(cx.vm.type_error("The framerate must be positive")); }
        if *dynamic_range && !matches!(media_type.as_str(), "file" | "media-source") {
            return Err(cx.vm.type_error(&format!("Type '{media_type}' takes no dynamic range members")));
        }
        if *scalability && !rtp { return Err(cx.vm.type_error("Only type 'webrtc' takes a scalabilityMode")); }
    }
    if let Some((content_type, _)) = &audio { check_content_type(cx, content_type, false, rtp)?; }
    let mut unsupported_option = audio.as_ref().is_some_and(|(_, unsupported)| *unsupported);
    if let Some((audio_track, video_track)) = keys {
        for (key, named, configured) in [("audio", audio_track, audio.is_some()), ("video", video_track, video.is_some())] {
            if named && !configured {
                return Err(cx.vm.type_error(&format!("keySystemConfiguration names '{key}' and the configuration does not")));
            }
        }
        if rtp { return Err(cx.vm.type_error("Type 'webrtc' takes no keySystemConfiguration")); }
        let (vm, h) = host_parts(cx)?;
        if h.config.worker_scope.is_some() {
            return Err(h.dom_exception(vm, "InvalidStateError", "A worker has no encrypted media capabilities"));
        }
        if !crate::window_attributes::value(vm, h, vm.global, "isSecureContext").is_some_and(|v| vm.truthy(v)) {
            return Err(h.dom_exception(vm, "SecurityError", "Encrypted media needs a secure context"));
        }
        unsupported_option = true;
    }
    Ok(MediaConfig { media_type, video: video.map(|(v, ..)| v), audio: audio.map(|(a, _)| a), unsupported_option, dictionary })
}

fn media_capability(vm: &mut Vm, (supported, smooth, power_efficient): (bool, bool, bool), configuration: JsValue) -> ObjId {
    let obj = vm.new_object();
    field(vm, obj, "supported", JsValue::from_bool(supported));
    field(vm, obj, "smooth", JsValue::from_bool(smooth));
    field(vm, obj, "powerEfficient", JsValue::from_bool(power_efficient));
    field(vm, obj, "configuration", configuration);
    obj
}

/// What a peer connection of this page can send and receive.
fn rtc_info(h: &WebHost, config: &MediaConfig) -> (bool, bool, bool) {
    #[cfg(feature = "rtc")]
    {
        use makepad_web_rtc::{supports_rtp_type, TrackKind};
        let supported = h.config.rtc_config.enable_webrtc
            && config.video.as_ref().is_none_or(|v| supports_rtp_type(TrackKind::Video, &v.content_type))
            && config.audio.as_ref().is_none_or(|a| supports_rtp_type(TrackKind::Audio, a));
        let efficient = config.video.as_ref().is_none_or(|v| {
            let mime = v.content_type.split(';').next().unwrap_or_default().trim();
            mime.eq_ignore_ascii_case("video/H264") && h.media_playback.codec_support.h264.hardware
        });
        (supported, supported, supported && efficient)
    }
    #[cfg(not(feature = "rtc"))]
    {
        let _ = (h, config);
        (false, false, false)
    }
}

fn codec_info(cx: &mut JsContext, t: JsValue, cfg: JsValue, query: CodecQuery) -> JsResult<JsValue> {
    Capability::run(cx, |cx| {
        with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::MediaCapabilities))?;
        let c = media_config(cx, cfg, query)?;
        let (vm, h) = host_parts(cx)?;
        let info = match (query, c.media_type.as_str()) {
            (CodecQuery::Decode, _) if c.unsupported_option => (false, false, false),
            (_, "webrtc") => rtc_info(h, &c),
            (CodecQuery::Decode, ty) => decoding_info(ty == "media-source", c.video.as_ref(), c.audio.as_deref(), &h.media_playback.codec_support),
            // Pages record with no codec here and send what a peer connection carries.
            (CodecQuery::Encode, _) => (false, false, false),
        };
        let obj = media_capability(vm, info, JsValue::from_obj(c.dictionary));
        if query == CodecQuery::Decode { field(vm, obj, "keySystemAccess", JsValue::NULL); }
        Ok(JsValue::from_obj(obj))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_webm_type_opens_a_buffer_only_with_a_decoder_for_it() {
        let support = MediaCodecSupport { vorbis: true, ..Default::default() };
        assert_eq!(buffer_container("audio/webm", &support), Some(ContainerKind::Webm));
        assert_eq!(buffer_container("video/webm", &support), None);
        assert_eq!(mse_container("audio/webm", &support), None, "isTypeSupported still wants codecs");
    }
}
