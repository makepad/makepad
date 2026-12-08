//! JS bindings for W3C Media Source Extensions (`MediaSource`, `SourceBuffer`,
//! `SourceBufferList`), `TimeRanges`, `MediaError`, `VideoPlaybackQuality`,
//! `MediaCapabilities`, `URL.createObjectURL(MediaSource)`, and clean EME refusal
//! (`navigator.requestMediaKeySystemAccess` -> rejected `NotSupportedError`).

use crate::fetch_js::Capability;
use crate::html_media::{MediaSourceRecord, SourceBufferRecord};
use crate::js_host::{accessor, arg, field, method, own, prop, with_host, HostClass, WebHost};
use crate::media_codecs::{decoding_info, is_type_supported, probe_mime};
use crate::mse_engine::{
    AppendMode, MediaSourceReadyState, MediaSourceState, PendingSbOp, SourceBufferState,
    MAX_SOURCE_BUFFERS_PER_MS,
};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, NativeCallback, ObjId, ObjectKind, PropFlags};

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "MediaSource" => Some(media_source_ctor),
        _ => None,
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.media_playback.sblist_handler = Some(build_sblist_handler(vm));
    install_media_source(vm, h);
    install_source_buffer(vm, h);
    install_source_buffer_list(vm, h);
    install_time_ranges(vm, h);
    install_media_error(vm, h);
    install_playback_quality(vm, h);
    install_media_capabilities_and_eme(vm, h);
}

// ----- Shared IDL Event Handler Helper (reuses EventTarget.prototype.{add,remove}EventListener) -----

pub(crate) fn install_idl_handlers(vm: &mut Vm, proto: ObjId, names: &[&'static str]) {
    for &kind in names {
        let prop_name = format!("on{kind}");
        let getter: NativeCallback = match kind {
            "sourceopen" => |cx, t, _| idl_get(cx, t, "sourceopen"),
            "sourceended" => |cx, t, _| idl_get(cx, t, "sourceended"),
            "sourceclose" => |cx, t, _| idl_get(cx, t, "sourceclose"),
            "updatestart" => |cx, t, _| idl_get(cx, t, "updatestart"),
            "update" => |cx, t, _| idl_get(cx, t, "update"),
            "updateend" => |cx, t, _| idl_get(cx, t, "updateend"),
            "addsourcebuffer" => |cx, t, _| idl_get(cx, t, "addsourcebuffer"),
            "removesourcebuffer" => |cx, t, _| idl_get(cx, t, "removesourcebuffer"),
            "play" => |cx, t, _| idl_get(cx, t, "play"),
            "playing" => |cx, t, _| idl_get(cx, t, "playing"),
            "pause" => |cx, t, _| idl_get(cx, t, "pause"),
            "ended" => |cx, t, _| idl_get(cx, t, "ended"),
            "timeupdate" => |cx, t, _| idl_get(cx, t, "timeupdate"),
            "seeking" => |cx, t, _| idl_get(cx, t, "seeking"),
            "seeked" => |cx, t, _| idl_get(cx, t, "seeked"),
            "loadedmetadata" => |cx, t, _| idl_get(cx, t, "loadedmetadata"),
            "loadeddata" => |cx, t, _| idl_get(cx, t, "loadeddata"),
            "canplay" => |cx, t, _| idl_get(cx, t, "canplay"),
            "canplaythrough" => |cx, t, _| idl_get(cx, t, "canplaythrough"),
            "waiting" => |cx, t, _| idl_get(cx, t, "waiting"),
            "durationchange" => |cx, t, _| idl_get(cx, t, "durationchange"),
            "progress" => |cx, t, _| idl_get(cx, t, "progress"),
            "volumechange" => |cx, t, _| idl_get(cx, t, "volumechange"),
            "ratechange" => |cx, t, _| idl_get(cx, t, "ratechange"),
            "emptied" => |cx, t, _| idl_get(cx, t, "emptied"),
            "loadstart" => |cx, t, _| idl_get(cx, t, "loadstart"),
            "error" => |cx, t, _| idl_get(cx, t, "error"),
            "abort" => |cx, t, _| idl_get(cx, t, "abort"),
            _ => continue,
        };
        let setter: NativeCallback = match kind {
            "sourceopen" => |cx, t, a| idl_set(cx, t, "sourceopen", arg(a, 0)),
            "sourceended" => |cx, t, a| idl_set(cx, t, "sourceended", arg(a, 0)),
            "sourceclose" => |cx, t, a| idl_set(cx, t, "sourceclose", arg(a, 0)),
            "updatestart" => |cx, t, a| idl_set(cx, t, "updatestart", arg(a, 0)),
            "update" => |cx, t, a| idl_set(cx, t, "update", arg(a, 0)),
            "updateend" => |cx, t, a| idl_set(cx, t, "updateend", arg(a, 0)),
            "addsourcebuffer" => |cx, t, a| idl_set(cx, t, "addsourcebuffer", arg(a, 0)),
            "removesourcebuffer" => |cx, t, a| idl_set(cx, t, "removesourcebuffer", arg(a, 0)),
            "play" => |cx, t, a| idl_set(cx, t, "play", arg(a, 0)),
            "playing" => |cx, t, a| idl_set(cx, t, "playing", arg(a, 0)),
            "pause" => |cx, t, a| idl_set(cx, t, "pause", arg(a, 0)),
            "ended" => |cx, t, a| idl_set(cx, t, "ended", arg(a, 0)),
            "timeupdate" => |cx, t, a| idl_set(cx, t, "timeupdate", arg(a, 0)),
            "seeking" => |cx, t, a| idl_set(cx, t, "seeking", arg(a, 0)),
            "seeked" => |cx, t, a| idl_set(cx, t, "seeked", arg(a, 0)),
            "loadedmetadata" => |cx, t, a| idl_set(cx, t, "loadedmetadata", arg(a, 0)),
            "loadeddata" => |cx, t, a| idl_set(cx, t, "loadeddata", arg(a, 0)),
            "canplay" => |cx, t, a| idl_set(cx, t, "canplay", arg(a, 0)),
            "canplaythrough" => |cx, t, a| idl_set(cx, t, "canplaythrough", arg(a, 0)),
            "waiting" => |cx, t, a| idl_set(cx, t, "waiting", arg(a, 0)),
            "durationchange" => |cx, t, a| idl_set(cx, t, "durationchange", arg(a, 0)),
            "progress" => |cx, t, a| idl_set(cx, t, "progress", arg(a, 0)),
            "volumechange" => |cx, t, a| idl_set(cx, t, "volumechange", arg(a, 0)),
            "ratechange" => |cx, t, a| idl_set(cx, t, "ratechange", arg(a, 0)),
            "emptied" => |cx, t, a| idl_set(cx, t, "emptied", arg(a, 0)),
            "loadstart" => |cx, t, a| idl_set(cx, t, "loadstart", arg(a, 0)),
            "error" => |cx, t, a| idl_set(cx, t, "error", arg(a, 0)),
            "abort" => |cx, t, a| idl_set(cx, t, "abort", arg(a, 0)),
            _ => continue,
        };
        accessor(vm, proto, &prop_name, Some(getter), Some(setter));
    }
}

fn idl_target_key(vm: &Vm, h: &WebHost, t: JsValue) -> Option<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj)
        .or_else(|| h.try_id(vm, t, HostClass::Node).map(|id| id | (1u64 << 63)))
}

fn idl_get(cx: &mut JsContext, t: JsValue, kind: &'static str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let Some(k) = idl_target_key(vm, h, t) else { return Ok(JsValue::NULL); };
        Ok(h.media_playback.idl_handlers.get(&(k, kind)).map_or(JsValue::NULL, |&o| JsValue::from_obj(o)))
    })
}

fn idl_set(cx: &mut JsContext, t: JsValue, kind: &'static str, val: JsValue) -> JsResult<JsValue> {
    let (prev, next, add_fn, rem_fn) = with_host(cx, |vm, h| {
        let Some(k) = idl_target_key(vm, h, t) else {
            return Ok((None, None, JsValue::UNDEFINED, JsValue::UNDEFINED));
        };
        let next = val.as_obj().filter(|_| vm.is_callable(val));
        let prev = match next {
            Some(o) => h.media_playback.idl_handlers.insert((k, kind), o),
            None => h.media_playback.idl_handlers.remove(&(k, kind)),
        };
        let et = h.protos["EventTarget"];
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
    if h.blob_urls.len() + h.media_playback.media_source_urls.len() >= h.config.max_blob_urls {
        return Err(h.dom_exception(vm, "QuotaExceededError", "Object URL quota exceeded"));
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

fn media_source_ctor(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("MediaSource requires new"));
    }
    let fallback = with_host(cx, |_, h| Ok(h.protos["MediaSource"]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    with_host(cx, |vm, h| {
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
        });
        Ok(val)
    })
}

fn ms_id_of(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj)
        .filter(|id| h.media_playback.media_sources.contains_key(id))
        .ok_or_else(|| vm.type_error("Incompatible MediaSource receiver"))
}

fn sb_id_of(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj)
        .filter(|id| h.media_playback.source_buffers.contains_key(id))
        .ok_or_else(|| vm.type_error("Incompatible SourceBuffer receiver"))
}

fn install_media_source(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["MediaSource"];
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    method(vm, ctor, "isTypeSupported", 1, |cx, _, a| {
        let mime = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |_, h| Ok(JsValue::from_bool(is_type_supported(&mime, &h.media_playback.codec_support))))
    });
    field(vm, ctor, "canConstructInDedicatedWorker", JsValue::FALSE);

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
            let d = match h.media_playback.media_sources[&id].state.duration_ns {
                None => f64::NAN,
                Some(i64::MAX) => f64::INFINITY,
                Some(ns) => ns as f64 / 1e9,
            };
            Ok(JsValue::number(d))
        })),
        Some(|cx, t, a| {
            let val = cx.to_number(arg(a, 0))?;
            with_host(cx, |vm, h| {
                let id = ms_id_of(vm, h, t)?;
                if val.is_nan() || val < 0.0 {
                    return Err(vm.type_error("MediaSource.duration must be non-negative"));
                }
                let ms = h.media_playback.media_sources.get_mut(&id).unwrap();
                if ms.state.ready_state != MediaSourceReadyState::Open || ms.state.source_buffers.iter().any(|s| s.updating) {
                    return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is not open or is updating"));
                }
                ms.state.duration_ns = Some(if val.is_infinite() { i64::MAX } else { (val * 1e9).round() as i64 });
                if let Some(node) = ms.state.attached_media {
                    h.media_playback.pending_node_events.push_back((node, "durationchange"));
                }
                Ok(JsValue::UNDEFINED)
            })
        }));
    method(vm, proto, "addSourceBuffer", 1, ms_add_source_buffer);
    method(vm, proto, "removeSourceBuffer", 1, ms_remove_source_buffer);
    method(vm, proto, "endOfStream", 0, ms_end_of_stream);
    method(vm, proto, "setLiveSeekableRange", 2, |cx, t, a| {
        let start = cx.to_number(arg(a, 0))?;
        let end = cx.to_number(arg(a, 1))?;
        with_host(cx, |vm, h| {
            let id = ms_id_of(vm, h, t)?;
            if !start.is_finite() || !end.is_finite() || start < 0.0 || start > end {
                return Err(vm.type_error("Invalid live seekable range"));
            }
            let ms = h.media_playback.media_sources.get_mut(&id).unwrap();
            if ms.state.ready_state != MediaSourceReadyState::Open {
                return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is not open"));
            }
            ms.state.live_seekable_range = Some((start, end));
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, proto, "clearLiveSeekableRange", 0, |cx, t, _| with_host(cx, |vm, h| {
        let id = ms_id_of(vm, h, t)?;
        let ms = h.media_playback.media_sources.get_mut(&id).unwrap();
        if ms.state.ready_state != MediaSourceReadyState::Open {
            return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is not open"));
        }
        ms.state.live_seekable_range = None;
        Ok(JsValue::UNDEFINED)
    }));
    install_idl_handlers(vm, proto, &["sourceopen", "sourceended", "sourceclose"]);
}

fn ms_add_source_buffer(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let mime = cx.to_string(arg(a, 0))?.to_string();
    with_host(cx, |vm, h| {
        let ms_id = ms_id_of(vm, h, t)?;
        if mime.is_empty() {
            return Err(vm.type_error("MIME type cannot be empty"));
        }
        let probe = probe_mime(&mime, &h.media_playback.codec_support, true, None);
        let (Some(container), true) = (probe.container, probe.supported) else {
            return Err(h.dom_exception(vm, "NotSupportedError", &format!("Unsupported MSE MIME type: {mime}")));
        };
        let (sb_count, ready, max_v, max_a, sbl_obj, active_obj) = {
            let ms = &h.media_playback.media_sources[&ms_id];
            (ms.state.source_buffers.len(), ms.state.ready_state, ms.state.max_video_bytes, ms.state.max_audio_bytes,
             ms.source_buffers_obj, ms.active_source_buffers_obj)
        };
        if ready != MediaSourceReadyState::Open {
            return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource readyState is not open"));
        }
        if sb_count >= MAX_SOURCE_BUFFERS_PER_MS {
            return Err(h.dom_exception(vm, "QuotaExceededError", "Maximum SourceBuffers reached"));
        }
        let sb_id = h.fresh_id();
        h.host_event_targets.insert(sb_id, Vec::new());
        let sb_val = h.alloc_with_proto(vm, HostClass::EventTargetObj, h.protos["SourceBuffer"], sb_id, Vec::new());
        let sb_obj = sb_val.as_obj().unwrap();
        let sb_state = SourceBufferState::new(sb_id, mime, container, max_v, max_a);
        h.media_playback.media_sources.get_mut(&ms_id).unwrap().state.source_buffers.push(sb_state);
        h.media_playback.source_buffers.insert(sb_id, SourceBufferRecord { ms_id, obj: sb_obj });
        h.media_playback.pending_host_events.push_back((sbl_obj, "addsourcebuffer"));
        h.media_playback.pending_host_events.push_back((active_obj, "addsourcebuffer"));
        Ok(sb_val)
    })
}

fn ms_remove_source_buffer(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let ms_id = ms_id_of(vm, h, t)?;
        let sb_id = sb_id_of(vm, h, arg(a, 0))?;
        let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
        let Some(pos) = ms.state.source_buffers.iter().position(|s| s.id == sb_id) else {
            return Err(h.dom_exception(vm, "NotFoundError", "SourceBuffer does not belong to MediaSource"));
        };
        ms.state.source_buffers.remove(pos);
        let (sbl_obj, active_obj) = (ms.source_buffers_obj, ms.active_source_buffers_obj);
        h.media_playback.source_buffers.remove(&sb_id);
        h.media_playback.pending_host_events.push_back((sbl_obj, "removesourcebuffer"));
        h.media_playback.pending_host_events.push_back((active_obj, "removesourcebuffer"));
        Ok(JsValue::UNDEFINED)
    })
}

fn ms_end_of_stream(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let err_arg = if arg(a, 0).is_undefined() { None } else { Some(cx.to_string(a[0])?.to_string()) };
    with_host(cx, |vm, h| {
        let ms_id = ms_id_of(vm, h, t)?;
        if let Some(ref e) = err_arg {
            if !matches!(e.as_str(), "network" | "decode") {
                return Err(vm.type_error("Invalid EndOfStreamError"));
            }
        }
        let (ms_obj, node, err_kind) = {
            let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
            if ms.state.ready_state != MediaSourceReadyState::Open || ms.state.source_buffers.iter().any(|s| s.updating) {
                return Err(h.dom_exception(vm, "InvalidStateError", "Cannot endOfStream while closed or updating"));
            }
            ms.state.ready_state = MediaSourceReadyState::Ended;
            if err_arg.is_none() {
                if let Some(end_ns) = ms.state.highest_buffered_end_ns() {
                    if ms.state.duration_ns.is_none_or(|d| d == i64::MAX || d < end_ns) {
                        ms.state.duration_ns = Some(end_ns);
                    }
                }
            }
            (ms.obj, ms.state.attached_media, err_arg)
        };
        h.media_playback.pending_host_events.push_back((ms_obj, "sourceended"));
        if let Some(node) = node {
            if let Some(kind) = err_kind {
                let code = if kind == "network" { 2 } else { 3 };
                crate::html_media::set_media_error(h, node, code, &format!("MediaSource endOfStream({kind})"));
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

// ----- SourceBuffer -----

fn install_source_buffer(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["SourceBuffer"];
    accessor(vm, proto, "mode",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let sb = sb_state_ref(vm, h, t)?;
            Ok(vm.new_string(if sb.mode == AppendMode::Sequence { "sequence" } else { "segments" }))
        })),
        Some(|cx, t, a| {
            let s = cx.to_string(arg(a, 0))?.to_string();
            with_host(cx, |vm, h| {
                let mode = match s.as_str() {
                    "segments" => AppendMode::Segments,
                    "sequence" => AppendMode::Sequence,
                    _ => return Err(vm.type_error("Invalid SourceBuffer append mode")),
                };
                let (ms_id, sb_id) = sb_locate(vm, h, t)?;
                let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
                let sb = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
                if sb.updating {
                    return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is updating"));
                }
                sb.mode = mode;
                if ms.state.ready_state == MediaSourceReadyState::Ended {
                    ms.state.ready_state = MediaSourceReadyState::Open;
                    let ms_obj = ms.obj;
                    h.media_playback.pending_host_events.push_back((ms_obj, "sourceopen"));
                }
                Ok(JsValue::UNDEFINED)
            })
        }));
    accessor(vm, proto, "updating", Some(|cx, t, _| with_host(cx, |vm, h| {
        Ok(JsValue::from_bool(sb_state_ref(vm, h, t)?.updating))
    })), None);
    accessor(vm, proto, "buffered", Some(|cx, t, _| with_host(cx, |vm, h| {
        let ranges: Vec<(f64, f64)> = sb_state_ref(vm, h, t)?
            .buffered()
            .into_iter()
            .map(|(s, e)| (s as f64 / 1e9, e as f64 / 1e9))
            .collect();
        Ok(alloc_time_ranges(vm, h, ranges))
    })), None);
    accessor(vm, proto, "timestampOffset",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            Ok(JsValue::number(sb_state_ref(vm, h, t)?.timestamp_offset_ns as f64 / 1e9))
        })),
        Some(|cx, t, a| {
            let v = cx.to_number(arg(a, 0))?;
            with_host(cx, |vm, h| {
                if !v.is_finite() { return Err(vm.type_error("timestampOffset must be finite")); }
                let (ms_id, sb_id) = sb_locate(vm, h, t)?;
                let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
                let sb = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
                if sb.updating { return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is updating")); }
                sb.timestamp_offset_ns = (v * 1e9).round() as i64;
                Ok(JsValue::UNDEFINED)
            })
        }));
    accessor(vm, proto, "appendWindowStart",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            Ok(JsValue::number(sb_state_ref(vm, h, t)?.append_window_start_ns as f64 / 1e9))
        })),
        Some(|cx, t, a| {
            let v = cx.to_number(arg(a, 0))?;
            with_host(cx, |vm, h| {
                let (ms_id, sb_id) = sb_locate(vm, h, t)?;
                let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
                let sb = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
                if sb.updating { return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is updating")); }
                let ns = (v * 1e9).round() as i64;
                if !v.is_finite() || v < 0.0 || ns >= sb.append_window_end_ns {
                    return Err(vm.type_error("Invalid appendWindowStart"));
                }
                sb.append_window_start_ns = ns;
                Ok(JsValue::UNDEFINED)
            })
        }));
    accessor(vm, proto, "appendWindowEnd",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let ns = sb_state_ref(vm, h, t)?.append_window_end_ns;
            Ok(JsValue::number(if ns == i64::MAX { f64::INFINITY } else { ns as f64 / 1e9 }))
        })),
        Some(|cx, t, a| {
            let v = cx.to_number(arg(a, 0))?;
            with_host(cx, |vm, h| {
                let (ms_id, sb_id) = sb_locate(vm, h, t)?;
                let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
                let sb = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
                if sb.updating { return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is updating")); }
                if v.is_nan() { return Err(vm.type_error("Invalid appendWindowEnd")); }
                let ns = if v.is_infinite() && v > 0.0 { i64::MAX } else { (v * 1e9).round() as i64 };
                if ns <= sb.append_window_start_ns { return Err(vm.type_error("Invalid appendWindowEnd")); }
                sb.append_window_end_ns = ns;
                Ok(JsValue::UNDEFINED)
            })
        }));

    method(vm, proto, "appendBuffer", 1, sb_append_buffer);
    method(vm, proto, "remove", 2, sb_remove);
    method(vm, proto, "abort", 0, sb_abort);
    install_idl_handlers(vm, proto, &["updatestart", "update", "updateend", "error", "abort"]);
}

fn sb_locate(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<(u64, u64)> {
    let sb_id = sb_id_of(vm, h, t)?;
    let ms_id = h.media_playback.source_buffers[&sb_id].ms_id;
    let present = h
        .media_playback
        .media_sources
        .get(&ms_id)
        .is_some_and(|ms| ms.state.source_buffers.iter().any(|s| s.id == sb_id));
    if !present {
        return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer has been removed"));
    }
    Ok((ms_id, sb_id))
}

fn sb_state_ref<'a>(vm: &mut Vm, h: &'a WebHost, t: JsValue) -> JsResult<&'a SourceBufferState> {
    let (ms_id, sb_id) = sb_locate(vm, h, t)?;
    Ok(h.media_playback.media_sources[&ms_id]
        .state
        .source_buffers
        .iter()
        .find(|s| s.id == sb_id)
        .unwrap())
}

fn sb_append_buffer(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let (ms_id, sb_id) = sb_locate(vm, h, t)?;
        let Some(view) = vm.as_bytes_view(arg(a, 0)) else {
            return Err(vm.type_error("appendBuffer requires an ArrayBuffer or ArrayBufferView"));
        };
        let bytes = view.to_vec();
        let current_time_ns = h.media_playback.media_sources[&ms_id]
            .state
            .attached_media
            .and_then(|n| h.media_playback.players.get(&n))
            .map_or(0, |p| p.current_time_ns);
        let sb_obj = h.media_playback.source_buffers[&sb_id].obj;
        let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
        if ms.state.ready_state == MediaSourceReadyState::Closed {
            return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is closed"));
        }
        let sb = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
        if sb.updating {
            return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is already updating"));
        }
        // W3C MSE §3.5.4 Prepare Append: run eviction synchronously so QuotaExceededError throws synchronously.
        if let Some((_, vt)) = &mut sb.video_track {
            if vt.evict_for_incoming(bytes.len(), current_time_ns).is_err() {
                return Err(h.dom_exception(vm, "QuotaExceededError", "Video SourceBuffer quota exceeded"));
            }
        } else if let Some((_, at)) = &mut sb.audio_track {
            if at.evict_for_incoming(bytes.len(), current_time_ns).is_err() {
                return Err(h.dom_exception(vm, "QuotaExceededError", "Audio SourceBuffer quota exceeded"));
            }
        } else if bytes.len() > sb.max_video_bytes {
            return Err(h.dom_exception(vm, "QuotaExceededError", "SourceBuffer quota exceeded"));
        }
        if ms.state.ready_state == MediaSourceReadyState::Ended {
            ms.state.ready_state = MediaSourceReadyState::Open;
            let ms_obj = ms.obj;
            h.media_playback.pending_host_events.push_back((ms_obj, "sourceopen"));
        }
        let sb = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
        sb.updating = true;
        sb.pending_op = Some(PendingSbOp::Append(bytes));
        h.media_playback.pending_host_events.push_back((sb_obj, "updatestart"));
        h.media_playback.pending_sb_ops.push_back((ms_id, sb_id));
        Ok(JsValue::UNDEFINED)
    })
}

fn sb_remove(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let start = cx.to_number(arg(a, 0))?;
    let end = cx.to_number(arg(a, 1))?;
    with_host(cx, |vm, h| {
        let (ms_id, sb_id) = sb_locate(vm, h, t)?;
        if !start.is_finite() || start < 0.0 || end.is_nan() || end <= start {
            return Err(vm.type_error("Invalid SourceBuffer.remove range"));
        }
        let sb_obj = h.media_playback.source_buffers[&sb_id].obj;
        let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
        let sb = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
        if sb.updating {
            return Err(h.dom_exception(vm, "InvalidStateError", "SourceBuffer is already updating"));
        }
        if ms.state.ready_state == MediaSourceReadyState::Ended {
            ms.state.ready_state = MediaSourceReadyState::Open;
            let ms_obj = ms.obj;
            h.media_playback.pending_host_events.push_back((ms_obj, "sourceopen"));
        }
        let start_ns = (start * 1e9).round() as i64;
        let end_ns = if end.is_infinite() { i64::MAX } else { (end * 1e9).round() as i64 };
        let sb = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
        sb.updating = true;
        sb.pending_op = Some(PendingSbOp::Remove { start_ns, end_ns });
        h.media_playback.pending_host_events.push_back((sb_obj, "updatestart"));
        h.media_playback.pending_sb_ops.push_back((ms_id, sb_id));
        Ok(JsValue::UNDEFINED)
    })
}

fn sb_abort(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let (ms_id, sb_id) = sb_locate(vm, h, t)?;
        let sb_obj = h.media_playback.source_buffers[&sb_id].obj;
        let ms = h.media_playback.media_sources.get_mut(&ms_id).unwrap();
        if ms.state.ready_state != MediaSourceReadyState::Open {
            return Err(h.dom_exception(vm, "InvalidStateError", "MediaSource is not open"));
        }
        let sb = ms.state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
        let was_updating = sb.updating;
        sb.updating = false;
        sb.pending_op = None;
        sb.demuxer.reset_parser_state();
        sb.append_window_start_ns = 0;
        sb.append_window_end_ns = i64::MAX;
        if was_updating {
            h.media_playback.pending_host_events.push_back((sb_obj, "abort"));
            h.media_playback.pending_host_events.push_back((sb_obj, "updateend"));
        }
        Ok(JsValue::UNDEFINED)
    })
}

// ----- SourceBufferList (Proxy-backed) -----

fn alloc_sblist(vm: &mut Vm, h: &mut WebHost, ms_id: u64, active_only: bool) -> ObjId {
    let list_id = h.fresh_id();
    h.host_event_targets.insert(list_id, Vec::new());
    h.media_playback.sb_lists.insert(list_id, (ms_id, active_only));
    let target = h.alloc_with_proto(vm, HostClass::EventTargetObj, h.protos["SourceBufferList"], list_id, Vec::new());
    vm.temp_roots.push(target);
    vm.has_proxies = true;
    let handler = h.media_playback.sblist_handler.unwrap();
    let proxy = vm.alloc_object(None, ObjectKind::Proxy {
        target: target.as_obj(),
        handler: Some(handler),
        callable: false,
        constructable: false,
    });
    vm.temp_roots.pop();
    proxy
}

fn sblist_items(h: &WebHost, list_id: u64) -> Vec<ObjId> {
    let Some(&(ms_id, _)) = h.media_playback.sb_lists.get(&list_id) else { return Vec::new(); };
    let Some(ms) = h.media_playback.media_sources.get(&ms_id) else { return Vec::new(); };
    ms.state
        .source_buffers
        .iter()
        .filter_map(|sb| h.media_playback.source_buffers.get(&sb.id).map(|r| r.obj))
        .collect()
}

fn build_sblist_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_object(None, ObjectKind::Ordinary);
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?;
            if let Ok(i) = name.parse::<usize>() {
                if name.as_ref() == i.to_string() {
                    return with_host(cx, |vm, h| {
                        let list_id = h.receiver_id(vm, a[0], HostClass::EventTargetObj)?;
                        let items = sblist_items(h, list_id);
                        Ok(items.get(i).map_or(JsValue::UNDEFINED, |&o| JsValue::from_obj(o)))
                    });
                }
            }
        }
        cx.get_prop(target, key, a[2])
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?;
            if let Ok(i) = name.parse::<usize>() {
                if name.as_ref() == i.to_string() {
                    return with_host(cx, |vm, h| {
                        let list_id = h.receiver_id(vm, a[0], HostClass::EventTargetObj)?;
                        Ok(JsValue::from_bool(i < sblist_items(h, list_id).len()))
                    });
                }
            }
        }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    handler
}

fn install_source_buffer_list(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["SourceBufferList"];
    accessor(vm, proto, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let list_id = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
        Ok(JsValue::number(sblist_items(h, list_id).len() as f64))
    })), None);
    vm.define_value(proto, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    install_idl_handlers(vm, proto, &["addsourcebuffer", "removesourcebuffer"]);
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
    let proto = h.protos["TimeRanges"];
    accessor(vm, proto, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::TimeRanges)?;
        Ok(JsValue::number(h.media_playback.time_ranges.get(&id).map_or(0, Vec::len) as f64))
    })), None);
    method(vm, proto, "start", 1, |cx, t, a| {
        let idx = cx.to_uint32(arg(a, 0))? as usize;
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::TimeRanges)?;
            let Some(&(s, _)) = h.media_playback.time_ranges.get(&id).and_then(|r| r.get(idx)) else {
                return Err(h.dom_exception(vm, "IndexSizeError", "TimeRanges index out of bounds"));
            };
            Ok(JsValue::number(s))
        })
    });
    method(vm, proto, "end", 1, |cx, t, a| {
        let idx = cx.to_uint32(arg(a, 0))? as usize;
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::TimeRanges)?;
            let Some(&(_, e)) = h.media_playback.time_ranges.get(&id).and_then(|r| r.get(idx)) else {
                return Err(h.dom_exception(vm, "IndexSizeError", "TimeRanges index out of bounds"));
            };
            Ok(JsValue::number(e))
        })
    });
}

fn install_media_error(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["MediaError"];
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
    let proto = h.protos["VideoPlaybackQuality"];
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
    let mc_proto = h.protos["MediaCapabilities"];
    method(vm, mc_proto, "decodingInfo", 1, mc_decoding_info);
    let mc_id = h.fresh_id();
    let mc_val = h.alloc(vm, HostClass::MediaCapabilities, mc_id, Vec::new());

    if let Some(&nav) = h.protos.get("Navigator") {
        crate::navigator_js::navigator_getter(vm, h, "mediaCapabilities", mc_val);
        method(vm, nav, "requestMediaKeySystemAccess", 2, |cx, _, _| {
            let cap = Capability::new(cx)?;
            let err = with_host(cx, |vm, h| {
                Err(h.dom_exception(vm, "NotSupportedError", "Encrypted Media Extensions (DRM) are not supported"))
            });
            cap.settle(cx, err)
        });
    }
}

fn mc_decoding_info(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let cfg = arg(a, 0);
    if !cfg.is_object() {
        let err = Err(cx.vm.type_error("decodingInfo requires a configuration object"));
        return cap.settle(cx, err);
    }
    let ty_val = prop(cx, cfg, "type")?;
    let media_type = if ty_val.is_undefined() { String::new() } else { cx.to_string(ty_val)?.to_string() };
    let v_obj = prop(cx, cfg, "video")?;
    let video_cfg = if v_obj.is_object() {
        let ct = prop(cx, v_obj, "contentType")?;
        let ct_s = if ct.is_undefined() { String::new() } else { cx.to_string(ct)?.to_string() };
        let w = prop(cx, v_obj, "width")?;
        let h = prop(cx, v_obj, "height")?;
        let dims = if !w.is_undefined() && !h.is_undefined() {
            Some((cx.to_uint32(w)?, cx.to_uint32(h)?))
        } else {
            None
        };
        Some((ct_s, dims))
    } else {
        None
    };
    let a_obj = prop(cx, cfg, "audio")?;
    let audio_cfg = if a_obj.is_object() {
        let ct = prop(cx, a_obj, "contentType")?;
        Some(if ct.is_undefined() { String::new() } else { cx.to_string(ct)?.to_string() })
    } else {
        None
    };
    let res = with_host(cx, |vm, h| {
        let (supported, smooth, power_efficient) = decoding_info(
            &media_type,
            video_cfg.as_ref().map(|(s, d)| (s.as_str(), *d)),
            audio_cfg.as_deref(),
            &h.media_playback.codec_support,
        );
        let obj = vm.new_object();
        field(vm, obj, "supported", JsValue::from_bool(supported));
        field(vm, obj, "smooth", JsValue::from_bool(smooth));
        field(vm, obj, "powerEfficient", JsValue::from_bool(power_efficient));
        Ok(JsValue::from_obj(obj))
    });
    cap.settle(cx, res)
}
