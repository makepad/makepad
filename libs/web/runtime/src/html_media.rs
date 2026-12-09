//! `HTMLMediaElement`, `HTMLVideoElement`, `HTMLAudioElement`, global `Audio()`,
//! A/V sync playback clock, decoder feeding, seeking, `requestVideoFrameCallback`,
//! and progressive `<video src>` / `<audio src>` handling.

use crate::custom_elements_js::set_attr as ce_attr;
use crate::dom_bindings::reserve;
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::Capability;
use crate::fetch_worker::{DecodedPayload, ResourceKind};
use crate::js_host::{accessor, arg, field, method, own, with_host, HostAction, HostClass, WebHost};
use crate::media_codecs::can_play_type;
use crate::media_stream_player::{self, SrcObjectKind, StreamPlayerMap};
use crate::mse_engine::{
    build_progressive_ms, MediaSourceReadyState, MediaSourceState, MseError, PendingSbOp,
};
use crate::mse_js::{alloc_media_error, alloc_playback_quality, alloc_time_ranges, install_idl_handlers};
use crate::scripts::ReadyState;
use crate::session::{Events, PageSession};
use crate::{ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId, PropFlags};
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_net::Url;
use makepad_web_types::media::{
    AudioClockSnapshot, MediaAudioTap, MediaCodecSupport, MediaDecoderSession, VideoFrameSurface, VideoHandle,
};
use makepad_web_types::Size;
#[path = "html_media_mse.rs"]
mod html_media_mse;
use html_media_mse::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use std::time::Duration;

const HAVE_NOTHING: u8 = 0; const HAVE_METADATA: u8 = 1; const HAVE_CURRENT_DATA: u8 = 2; const HAVE_FUTURE_DATA: u8 = 3; const HAVE_ENOUGH_DATA: u8 = 4;
const NETWORK_EMPTY: u8 = 0; const NETWORK_IDLE: u8 = 1; const NETWORK_LOADING: u8 = 2; const NETWORK_NO_SOURCE: u8 = 3;
const EARLY_PRESENT_TOLERANCE_NS: i64 = 5_000_000;
const TIMEUPDATE_INTERVAL_NS: u64 = 250_000_000;
const REBUFFER_THRESHOLD_NS: i64 = 250_000_000;

pub(crate) struct MediaSourceRecord { pub state: MediaSourceState, pub obj: ObjId, pub source_buffers_obj: ObjId, pub active_source_buffers_obj: ObjId }
pub(crate) struct SourceBufferRecord { pub ms_id: u64, pub obj: ObjId }

pub(crate) struct MediaPlayerState {
    pub video_handle: VideoHandle,
    pub current_src: String,
    pub src_object: Option<SrcObjectKind>,
    pub attached_ms: Option<u64>,
    pub progressive_ms: Option<MediaSourceState>,
    pub session: Option<Box<dyn MediaDecoderSession>>,
    pub load_gen: u64, pub seek_generation: u64,
    pub ready_state: u8, pub network_state: u8,
    pub paused: bool, pub ended: bool, pub seeking: bool, pub fired_playing: bool, pub stalled: bool,
    pub current_time_ns: i64, pub duration_ns: Option<i64>,
    pub playback_rate: f64, pub default_playback_rate: f64,
    pub volume: f32, pub muted: bool, pub default_muted: bool,
    pub anchor_pts_ns: i64, pub anchor_wall_ns: u64,
    pub last_audio_snap: Option<AudioClockSnapshot>, pub last_audio_wall_ns: u64,
    pub last_timeupdate_wall_ns: u64,
    pub decoded_queue: VecDeque<VideoFrameSurface>,
    pub current_frame: Option<VideoFrameSurface>,
    pub video_width: u32, pub video_height: u32,
    pub total_video_frames: u32, pub dropped_video_frames: u32, pub corrupted_video_frames: u32,
    pub error: Option<(u16, String)>,
    pub play_promises: Vec<Capability>,
    pub vfc_callbacks: Vec<(u32, ObjId)>, pub next_vfc_id: u32,
    pub video_eos_sent: bool, pub audio_eos_sent: bool, pub has_ever_presented: bool,
    pub tab_muted: bool, pub taint_flag: Arc<AtomicBool>, pub audio_tap: Option<Arc<dyn MediaAudioTap>>,
}

impl MediaPlayerState {
    fn new(video_handle: VideoHandle, muted: bool) -> Self {
        Self {
            video_handle, current_src: String::new(), src_object: None, attached_ms: None,
            progressive_ms: None, session: None, load_gen: 0, seek_generation: 0,
            ready_state: HAVE_NOTHING, network_state: NETWORK_EMPTY, paused: true, ended: false,
            seeking: false, fired_playing: false, stalled: false, current_time_ns: 0, duration_ns: None,
            playback_rate: 1.0, default_playback_rate: 1.0, volume: 1.0, muted, default_muted: muted,
            anchor_pts_ns: 0, anchor_wall_ns: 0, last_audio_snap: None, last_audio_wall_ns: 0,
            last_timeupdate_wall_ns: 0, decoded_queue: VecDeque::new(), current_frame: None,
            video_width: 0, video_height: 0, total_video_frames: 0, dropped_video_frames: 0,
            corrupted_video_frames: 0, error: None, play_promises: Vec::new(), vfc_callbacks: Vec::new(),
            next_vfc_id: 0, video_eos_sent: false, audio_eos_sent: false, has_ever_presented: false,
            tab_muted: false, taint_flag: Arc::new(AtomicBool::new(false)), audio_tap: None,
        }
    }
    fn close_session(&mut self) {
        if let Some(mut s) = self.session.take() { s.close(); }
        self.decoded_queue.clear();
        self.current_frame = None;
    }
}

pub(crate) struct MediaPlaybackHost {
    pub codec_support: MediaCodecSupport,
    pub media_sources: HashMap<u64, MediaSourceRecord>, pub source_buffers: HashMap<u64, SourceBufferRecord>,
    pub sb_lists: HashMap<u64, (u64, bool)>, pub media_source_urls: HashMap<String, u64>,
    pub time_ranges: HashMap<u64, Vec<(f64, f64)>>, pub media_errors: HashMap<u64, (u16, String)>,
    pub playback_qualities: HashMap<u64, (f64, u32, u32, u32)>, pub players: HashMap<NodeId, MediaPlayerState>,
    pub idl_handlers: HashMap<(u64, &'static str), ObjId>,
    pub pending_host_events: VecDeque<(ObjId, &'static str)>, pub pending_node_events: VecDeque<(NodeId, &'static str)>,
    pub pending_sb_ops: VecDeque<(u64, u64)>, pub pending_fetches: HashMap<u64, (NodeId, u64, Option<bool>)>,
    pub pending_play_settles: Vec<(Capability, Option<(&'static str, &'static str)>)>,
    pub pending_vfcs: Vec<(NodeId, ObjId, f64, f64, u32, u32, u32)>,
    pub sblist_handler: Option<ObjId>, pub scanned_initial_media: bool, pub tab_muted: bool,
    pub yt: crate::media_youtube_apis::YoutubePlatformState, pub stream_players: StreamPlayerMap,
}

impl MediaPlaybackHost {
    pub fn new(config: &RuntimeConfig) -> Self {
        let codec_support = config.media_backend.as_ref().map_or_else(MediaCodecSupport::default, |b| b.capabilities());
        Self {
            codec_support, media_sources: HashMap::new(), source_buffers: HashMap::new(), sb_lists: HashMap::new(),
            media_source_urls: HashMap::new(), time_ranges: HashMap::new(), media_errors: HashMap::new(),
            playback_qualities: HashMap::new(), players: HashMap::new(), idl_handlers: HashMap::new(),
            pending_host_events: VecDeque::new(), pending_node_events: VecDeque::new(),
            pending_sb_ops: VecDeque::new(), pending_fetches: HashMap::new(),
            pending_play_settles: Vec::new(), pending_vfcs: Vec::new(), sblist_handler: None,
            scanned_initial_media: false, yt: Default::default(), tab_muted: false, stream_players: Default::default(),
        }
    }
    pub fn set_tab_muted(&mut self, muted: bool) { self.tab_muted = muted; for p in self.players.values_mut() { p.tab_muted = muted; sync_session_playback_state(p); } }
    pub fn is_sblist_handler(&self, h: ObjId) -> bool { self.sblist_handler == Some(h) }
    pub fn has_pending_work(&self) -> bool {
        !self.pending_host_events.is_empty() || !self.pending_node_events.is_empty()
            || !self.pending_sb_ops.is_empty() || !self.pending_play_settles.is_empty() || !self.pending_vfcs.is_empty()
    }
    pub fn has_active_playback(&self) -> bool {
        self.players.values().any(|p| (!p.paused && !p.ended) || p.seeking || !p.decoded_queue.is_empty())
    }
    pub fn next_wakeup(&self) -> Option<Duration> {
        if self.has_pending_work() { Some(Duration::ZERO) }
        else if self.has_active_playback() { Some(Duration::from_millis(8)) }
        else { None }
    }
    pub fn video_frame_rgba(&self, node: NodeId) -> Option<(u32, u32, Vec<u8>)> {
        let frame = self.players.get(&node)?.current_frame.as_ref()?;
        Some((frame.width, frame.height, makepad_web_paint::software::video_frame_to_rgba8(frame)?))
    }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(h) = self.sblist_handler { tr.mark_obj(h); }
        for ms in self.media_sources.values() {
            if ms.state.attached_media.is_some() || ms.state.ready_state != MediaSourceReadyState::Closed
                || self.media_source_urls.values().any(|&id| id == ms.state.id)
            {
                tr.mark_obj(ms.obj); tr.mark_obj(ms.source_buffers_obj); tr.mark_obj(ms.active_source_buffers_obj);
            }
        }
        for sb in self.source_buffers.values() {
            if self.media_sources.contains_key(&sb.ms_id) { tr.mark_obj(sb.obj); }
        }
        for &o in self.idl_handlers.values() { tr.mark_obj(o); }
        for &(o, _) in &self.pending_host_events { tr.mark_obj(o); }
        for p in self.players.values() {
            for cap in &p.play_promises { cap.trace(tr); }
            for &(_, cb) in &p.vfc_callbacks { tr.mark_obj(cb); }
        }
        for (cap, _) in &self.pending_play_settles { cap.trace(tr); }
        for &(_, cb, ..) in &self.pending_vfcs { tr.mark_obj(cb); }
        self.yt.trace(tr); self.stream_players.trace(tr);
    }
    pub fn pin_nodes(&self, pin: &mut impl FnMut(NodeId)) {
        for &(n, _) in &self.pending_node_events { pin(n); }
        for &(n, ..) in self.pending_fetches.values() { pin(n); }
        for (&n, p) in &self.players {
            if !p.paused || p.seeking || p.attached_ms.is_some() || p.src_object.is_some() { pin(n); }
        }
    }
    pub fn prune(&mut self, freed: &HashSet<NodeId>, events_out: &mut Events, videos: &mut HashMap<NodeId, (VideoHandle, Size)>) {
        self.yt.prune(freed);
        self.pending_node_events.retain(|(n, _)| !freed.contains(n));
        self.pending_vfcs.retain(|(n, ..)| !freed.contains(n));
        self.pending_fetches.retain(|_, (n, ..)| !freed.contains(n));
        for node in freed {
            let key_hi = u64::from(node.0.get()) | (1u64 << 63);
            self.idl_handlers.retain(|&(k, _), _| k != key_hi);
            self.stream_players.detach(*node, events_out, videos);
            if let Some(mut p) = self.players.remove(node) {
                if let Some(ms_id) = p.attached_ms.take() {
                    if let Some(ms) = self.media_sources.get_mut(&ms_id) {
                        (ms.state.attached_media, ms.state.ready_state) = (None, MediaSourceReadyState::Closed);
                    }
                }
                p.close_session();
                videos.remove(node);
                events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveVideo { handle: p.video_handle }));
            }
        }
    }
    pub fn finalize_target(&mut self, id: u64) {
        self.idl_handlers.retain(|&(k, _), _| k != id);
        if self.media_sources.get(&id).is_some_and(|ms| {
            ms.state.attached_media.is_none() && !self.media_source_urls.values().any(|&v| v == id)
        }) { self.media_sources.remove(&id); }
        self.sb_lists.remove(&id);
    }
    pub fn close_all(&mut self, events_out: &mut Events, videos: &mut HashMap<NodeId, (VideoHandle, Size)>) {
        self.stream_players.close_all(events_out, videos);
        for (node, mut p) in self.players.drain() {
            p.close_session();
            videos.remove(&node);
            events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveVideo { handle: p.video_handle }));
        }
        self.media_sources.clear(); self.source_buffers.clear(); self.sb_lists.clear(); self.media_source_urls.clear();
        self.pending_host_events.clear(); self.pending_node_events.clear(); self.pending_sb_ops.clear();
        self.pending_fetches.clear(); self.pending_play_settles.clear(); self.pending_vfcs.clear();
    }
}

// ----- Prototype Installation -----

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let media = h.protos["HTMLMediaElement"];
    let ctor = own(vm, media, "constructor").as_obj().unwrap();
    for (name, val) in [
        ("NETWORK_EMPTY", 0), ("NETWORK_IDLE", 1), ("NETWORK_LOADING", 2), ("NETWORK_NO_SOURCE", 3),
        ("HAVE_NOTHING", 0), ("HAVE_METADATA", 1), ("HAVE_CURRENT_DATA", 2), ("HAVE_FUTURE_DATA", 3), ("HAVE_ENOUGH_DATA", 4),
    ] {
        let key = vm.atoms.intern(name);
        for obj in [media, ctor] { vm.define_value(obj, key, JsValue::from_i32(val), PropFlags(PropFlags::ENUMERABLE)); }
    }
    method(vm, media, "canPlayType", 1, |cx, _, a| {
        let mime = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| Ok(vm.new_string(can_play_type(&mime, &h.media_playback.codec_support))))
    });
    method(vm, media, "load", 0, |cx, t, _| with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; load_media(h, n); Ok(JsValue::UNDEFINED) }));
    method(vm, media, "play", 0, media_play);
    method(vm, media, "pause", 0, |cx, t, _| with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; media_pause(h, n); Ok(JsValue::UNDEFINED) }));
    method(vm, media, "fastSeek", 1, |cx, t, a| {
        let secs = cx.to_number(arg(a, 0))?;
        with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; if secs.is_finite() { seek_media(h, n, secs); } Ok(JsValue::UNDEFINED) })
    });
    method(vm, media, "setMediaKeys", 1, |cx, _, a| {
        let cap = Capability::new(cx)?;
        let res = if arg(a, 0).is_nullish() { Ok(JsValue::UNDEFINED) }
            else { with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", "EME MediaKeys are not supported"))) };
        cap.settle(cx, res)
    });
    method(vm, media, "addTextTrack", 1, |cx, t, a| {
        let kind = cx.to_string(arg(a, 0))?.to_string();
        let label = if arg(a, 1).is_undefined() { String::new() } else { cx.to_string(a[1])?.to_string() };
        let lang = if arg(a, 2).is_undefined() { String::new() } else { cx.to_string(a[2])?.to_string() };
        with_host(cx, |vm, h| { let _ = media_node(vm, h, t)?; Ok(crate::media_youtube_apis::make_text_track(vm, &kind, &label, &lang)) })
    });

    macro_rules! ro_media { ($proto:expr, $($k:literal),+) => { $(accessor(vm, $proto, $k, Some(|cx, t, _| media_ro(cx, t, $k)), None);)+ }; }
    ro_media!(media, "currentSrc", "readyState", "networkState", "paused", "ended", "seeking", "duration", "buffered", "seekable", "played", "error", "mediaKeys", "textTracks");

    accessor(vm, media, "src", Some(|cx, t, _| url_attr_get(cx, t, "src")), Some(|cx, t, a| {
        let s = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, "src", Some(&s)); attr_changed(h, n, "src"); Ok(JsValue::UNDEFINED) })
    }));
    accessor(vm, media, "srcObject", Some(media_stream_player::src_object_get), Some(media_stream_player::src_object_set));
    accessor(vm, media, "currentTime", Some(|cx, t, _| media_ro(cx, t, "currentTime")), Some(|cx, t, a| {
        let secs = cx.to_number(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let n = media_node(vm, h, t)?;
            if !secs.is_finite() { return Err(vm.type_error("currentTime must be finite")); }
            seek_media(h, n, secs); Ok(JsValue::UNDEFINED)
        })
    }));
    accessor(vm, media, "playbackRate", Some(|cx, t, _| media_ro(cx, t, "playbackRate")), Some(|cx, t, a| {
        let rate = cx.to_number(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let (n, now_ns) = (media_node(vm, h, t)?, clock_now_ns(h));
            if !rate.is_finite() { return Err(vm.type_error("playbackRate must be finite")); }
            let p = ensure_player(h, n);
            (p.playback_rate, p.anchor_pts_ns, p.anchor_wall_ns) = (rate.clamp(0.0625, 16.0), p.current_time_ns, now_ns);
            sync_session_playback_state(p);
            h.media_playback.pending_node_events.push_back((n, "ratechange"));
            Ok(JsValue::UNDEFINED)
        })
    }));
    accessor(vm, media, "defaultPlaybackRate", Some(|cx, t, _| media_ro(cx, t, "defaultPlaybackRate")), Some(|cx, t, a| {
        let rate = cx.to_number(arg(a, 0))?;
        with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; if rate.is_finite() { ensure_player(h, n).default_playback_rate = rate; } Ok(JsValue::UNDEFINED) })
    }));
    accessor(vm, media, "volume", Some(|cx, t, _| media_ro(cx, t, "volume")), Some(|cx, t, a| {
        let v = cx.to_number(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let n = media_node(vm, h, t)?;
            if !v.is_finite() || !(0.0..=1.0).contains(&v) { return Err(h.dom_exception(vm, "IndexSizeError", "volume must be in [0, 1]")); }
            let p = ensure_player(h, n);
            p.volume = v as f32;
            sync_session_playback_state(p);
            h.media_playback.pending_node_events.push_back((n, "volumechange"));
            Ok(JsValue::UNDEFINED)
        })
    }));
    accessor(vm, media, "muted", Some(|cx, t, _| media_ro(cx, t, "muted")), Some(|cx, t, a| {
        let on = cx.vm.truthy(arg(a, 0));
        with_host(cx, |vm, h| {
            let n = media_node(vm, h, t)?;
            let p = ensure_player(h, n);
            if p.muted != on { p.muted = on; sync_session_playback_state(p); h.media_playback.pending_node_events.push_back((n, "volumechange")); }
            Ok(JsValue::UNDEFINED)
        })
    }));
    macro_rules! bool_attrs { ($($prop:literal => $attr:literal),+) => {
        $(accessor(vm, media, $prop, Some(|cx, t, _| bool_attr_get(cx, t, $attr)), Some(|cx, t, a| bool_attr_set(cx, t, $attr, arg(a, 0))));)+
    }; }
    bool_attrs!("defaultMuted" => "muted", "loop" => "loop", "autoplay" => "autoplay", "controls" => "controls");
    accessor(vm, media, "preload",
        Some(|cx, t, _| with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; Ok(vm.new_string(h.page.dom.get_attr(n, "preload").unwrap_or("metadata"))) })),
        Some(|cx, t, a| { let s = cx.to_string(arg(a, 0))?.to_string(); with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, "preload", Some(&s)); Ok(JsValue::UNDEFINED) }) }));
    accessor(vm, media, "crossOrigin",
        Some(|cx, t, _| with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; Ok(h.page.dom.get_attr(n, "crossorigin").map_or(JsValue::NULL, |s| vm.new_string(s))) })),
        Some(|cx, t, a| {
            let s = if arg(a, 0).is_null() { None } else { Some(cx.to_string(arg(a, 0))?.to_string()) };
            with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, "crossorigin", s.as_deref()); Ok(JsValue::UNDEFINED) })
        }));
    install_idl_handlers(vm, media, &[
        "play", "playing", "pause", "ended", "timeupdate", "seeking", "seeked",
        "loadedmetadata", "loadeddata", "canplay", "canplaythrough", "waiting",
        "durationchange", "progress", "volumechange", "ratechange", "emptied", "loadstart",
    ]);

    let video = h.protos["HTMLVideoElement"];
    ro_media!(video, "videoWidth", "videoHeight", "webkitDecodedFrameCount", "webkitDroppedFrameCount");
    accessor(vm, video, "poster", Some(|cx, t, _| url_attr_get(cx, t, "poster")), Some(|cx, t, a| {
        let s = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, "poster", Some(&s)); attr_changed(h, n, "poster"); Ok(JsValue::UNDEFINED) })
    }));
    accessor(vm, video, "width", Some(|cx, t, _| uint_attr_get(cx, t, "width")), Some(|cx, t, a| uint_attr_set(cx, t, "width", arg(a, 0))));
    accessor(vm, video, "height", Some(|cx, t, _| uint_attr_get(cx, t, "height")), Some(|cx, t, a| uint_attr_set(cx, t, "height", arg(a, 0))));
    method(vm, video, "getVideoPlaybackQuality", 0, |cx, t, _| with_host(cx, |vm, h| {
        let (n, now) = (media_node(vm, h, t)?, h.clock.coarsened_now());
        let (tot, drop, corr) = h.media_playback.players.get(&n).map_or((0, 0, 0), |p| (p.total_video_frames, p.dropped_video_frames, p.corrupted_video_frames));
        Ok(alloc_playback_quality(vm, h, now, tot, drop, corr))
    }));
    method(vm, video, "requestVideoFrameCallback", 1, |cx, t, a| {
        let cb = arg(a, 0);
        if !cx.vm.is_callable(cb) { return Err(cx.vm.type_error("requestVideoFrameCallback requires a function")); }
        with_host(cx, |vm, h| {
            let p = ensure_player(h, media_node(vm, h, t)?);
            p.next_vfc_id = p.next_vfc_id.saturating_add(1).max(1);
            let id = p.next_vfc_id;
            p.vfc_callbacks.push((id, cb.as_obj().unwrap()));
            Ok(JsValue::number(f64::from(id)))
        })
    });
    method(vm, video, "cancelVideoFrameCallback", 1, |cx, t, a| {
        let id = cx.to_uint32(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let n = media_node(vm, h, t)?;
            if let Some(p) = h.media_playback.players.get_mut(&n) { p.vfc_callbacks.retain(|&(k, _)| k != id); }
            Ok(JsValue::UNDEFINED)
        })
    });
    let audio_ctor = vm.new_native_fn("Audio", 0, new_audio_element, true);
    field(vm, vm.global, "Audio", JsValue::from_obj(audio_ctor));
}

fn media_ro(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = media_node(vm, h, t)?;
        let p = h.media_playback.players.get(&n);
        Ok(match key {
            "currentSrc" => vm.new_string(p.map_or("", |p| p.current_src.as_str())),
            "readyState" => JsValue::number(f64::from(p.map_or(HAVE_NOTHING, |p| p.ready_state))),
            "networkState" => JsValue::number(f64::from(p.map_or(NETWORK_EMPTY, |p| p.network_state))),
            "paused" => JsValue::from_bool(p.map_or(true, |p| p.paused)),
            "ended" => JsValue::from_bool(p.is_some_and(|p| p.ended)),
            "seeking" => JsValue::from_bool(p.is_some_and(|p| p.seeking)),
            "currentTime" => JsValue::number(p.map_or(0.0, |p| p.current_time_ns as f64 / 1e9)),
            "playbackRate" => JsValue::number(p.map_or(1.0, |p| p.playback_rate)),
            "defaultPlaybackRate" => JsValue::number(p.map_or(1.0, |p| p.default_playback_rate)),
            "volume" => JsValue::number(f64::from(p.map_or(1.0, |p| p.volume))),
            "muted" => JsValue::from_bool(p.map_or_else(|| h.page.dom.has_attr(n, "muted"), |p| p.muted)),
            "videoWidth" => JsValue::number(f64::from(p.map_or(0, |p| p.video_width))),
            "videoHeight" => JsValue::number(f64::from(p.map_or(0, |p| p.video_height))),
            "webkitDecodedFrameCount" => JsValue::number(f64::from(p.map_or(0, |p| p.total_video_frames))),
            "webkitDroppedFrameCount" => JsValue::number(f64::from(p.map_or(0, |p| p.dropped_video_frames))),
            "mediaKeys" => JsValue::NULL,
            "duration" => JsValue::number(player_duration_ns(h, n).map_or(f64::NAN, |ns| if ns == i64::MAX { f64::INFINITY } else { ns as f64 / 1e9 })),
            "buffered" => alloc_time_ranges(vm, h, player_buffered_ranges(h, n).into_iter().map(|(s, e)| (s as f64 / 1e9, e as f64 / 1e9)).collect()),
            "seekable" => {
                let r = if let Some(d) = player_duration_ns(h, n).filter(|&d| d > 0 && d != i64::MAX) { vec![(0.0, d as f64 / 1e9)] }
                    else { player_buffered_ranges(h, n).into_iter().map(|(s, e)| (s as f64 / 1e9, e as f64 / 1e9)).collect() };
                alloc_time_ranges(vm, h, r)
            }
            "played" => {
                let cur = p.map_or(0, |p| p.current_time_ns);
                alloc_time_ranges(vm, h, if cur > 0 { vec![(0.0, cur as f64 / 1e9)] } else { vec![] })
            }
            "error" => match p.and_then(|p| p.error.clone()) { Some((c, m)) => alloc_media_error(vm, h, c, m), None => JsValue::NULL },
            "textTracks" => crate::media_youtube_apis::wrap_text_track_list(vm, h, n),
            _ => JsValue::UNDEFINED,
        })
    })
}

fn url_attr_get(cx: &mut JsContext, t: JsValue, attr: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = media_node(vm, h, t)?;
        let raw = h.page.dom.get_attr(n, attr).unwrap_or("");
        if raw.is_empty() { return Ok(vm.new_string("")); }
        Ok(vm.new_string(&Url::parse_with_base(raw, &h.page.base).map_or_else(|_| raw.to_string(), |u| u.to_string())))
    })
}

fn new_audio_element(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Audio requires new")); }
    let src = if arg(a, 0).is_undefined() { None } else { Some(cx.to_string(a[0])?.to_string()) };
    with_host(cx, |vm, h| {
        reserve(vm, h, 1)?;
        let n = h.page.dom.create_element(Namespace::Html, "audio");
        h.detached_roots.insert(n); h.page.dom.set_attr(n, "preload", "auto");
        if let Some(s) = src { h.page.dom.set_attr(n, "src", &s); attr_changed(h, n, "src"); }
        Ok(h.wrap_node(vm, n))
    })
}

pub(crate) fn media_node(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<NodeId> {
    let n = h.node(vm, t, HostClass::Node)?;
    if h.page.dom.element_data(n).is_some_and(|e| e.is_html("video") || e.is_html("audio")) { Ok(n) }
    else { Err(vm.type_error("Incompatible HTMLMediaElement receiver")) }
}

fn bool_attr_get(cx: &mut JsContext, t: JsValue, attr: &str) -> JsResult<JsValue> { with_host(cx, |vm, h| Ok(JsValue::from_bool(h.page.dom.has_attr(media_node(vm, h, t)?, attr)))) }
fn bool_attr_set(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> { let on = cx.vm.truthy(v); with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, attr, on.then_some("")); attr_changed(h, n, attr); Ok(JsValue::UNDEFINED) }) }
fn uint_attr_get(cx: &mut JsContext, t: JsValue, attr: &str) -> JsResult<JsValue> { with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; Ok(JsValue::number(f64::from(h.page.dom.get_attr(n, attr).and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(0)))) }) }
fn uint_attr_set(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> { let nv = cx.to_uint32(v)?; with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, attr, Some(&nv.to_string())); h.dirty.hints = true; h.dirty.style = true; Ok(JsValue::UNDEFINED) }) }

fn clock_now_ns(h: &WebHost) -> u64 { (h.clock.now().max(0.0) * 1_000_000.0) as u64 }

pub(crate) fn ensure_player(h: &mut WebHost, node: NodeId) -> &mut MediaPlayerState {
    if !h.media_playback.players.contains_key(&node) {
        let (handle, muted) = (VideoHandle(h.fresh_id()), h.page.dom.has_attr(node, "muted"));
        let mut p = MediaPlayerState::new(handle, muted); p.tab_muted = h.media_playback.tab_muted;
        h.media_playback.players.insert(node, p);
    }
    h.media_playback.players.get_mut(&node).unwrap()
}

pub(crate) fn attr_changed(h: &mut WebHost, n: NodeId, key: &str) {
    let Some((is_video, is_audio)) = h.page.dom.element_data(n).map(|e| (e.is_html("video"), e.is_html("audio"))) else { return };
    if !is_video && !is_audio { return; }
    match key {
        "src" => load_media(h, n),
        "poster" if is_video => { h.page.pictures.images.remove(&n); h.dirty.style = true; h.dirty.layout = true; }
        "muted" => {
            let muted = h.page.dom.has_attr(n, "muted");
            if let Some(p) = h.media_playback.players.get_mut(&n) { p.default_muted = muted; }
        }
        _ => {}
    }
}

pub(crate) fn set_media_error(h: &mut WebHost, node: NodeId, code: u16, msg: &str) {
    let p = ensure_player(h, node);
    (p.error, p.paused, p.fired_playing, p.network_state) = (Some((code, msg.to_string())), true, false, if code == 4 { NETWORK_NO_SOURCE } else { NETWORK_EMPTY });
    sync_session_playback_state(p);
    let pending: Vec<_> = p.play_promises.drain(..).collect();
    for cap in pending { h.media_playback.pending_play_settles.push((cap, Some(("NotSupportedError", "Media playback failed")))); }
    h.media_playback.pending_node_events.push_back((node, "error"));
}

fn sync_session_playback_state(p: &mut MediaPlayerState) {
    if let Some(s) = &mut p.session {
        s.set_playback_state(!p.paused && !p.stalled && !p.ended && !p.seeking, p.volume, p.muted || p.tab_muted, p.playback_rate);
    }
}

pub(crate) fn load_media(h: &mut WebHost, node: NodeId) {
    media_stream_player::detach_media_stream(h, node);
    let src_attr = h.page.dom.get_attr(node, "src").map(str::to_owned).unwrap_or_default();
    let src_obj_ms = h.media_playback.players.get(&node).and_then(|p| match p.src_object { Some(SrcObjectKind::MediaSource(id)) => Some(id), _ => None });
    let now_ns = clock_now_ns(h);
    if let Some(ms_id) = h.media_playback.players.get_mut(&node).and_then(|p| p.attached_ms.take()) {
        if let Some(ms) = h.media_playback.media_sources.get_mut(&ms_id) {
            ms.state.attached_media = None;
            if ms.state.ready_state != MediaSourceReadyState::Closed {
                ms.state.ready_state = MediaSourceReadyState::Closed;
                h.media_playback.pending_host_events.push_back((ms.obj, "sourceclose"));
            }
        }
    }
    let handle = {
        let p = ensure_player(h, node);
        let (handle, src_obj, lg, sg, muted) = (p.video_handle, p.src_object, p.load_gen + 1, p.seek_generation + 1, p.muted);
        let (vfc_cbs, next_vfc, keep) = (std::mem::take(&mut p.vfc_callbacks), p.next_vfc_id, (p.tab_muted, p.taint_flag.clone(), p.audio_tap.take()));
        p.close_session();
        let aborted: Vec<_> = p.play_promises.drain(..).collect();
        *p = MediaPlayerState::new(handle, muted);
        (p.src_object, p.load_gen, p.seek_generation, p.anchor_wall_ns, p.vfc_callbacks, p.next_vfc_id) = (src_obj, lg, sg, now_ns, vfc_cbs, next_vfc);
        (p.tab_muted, p.taint_flag, p.audio_tap) = keep; // a tapped element stays tapped; its taint is set below
        for cap in aborted { h.media_playback.pending_play_settles.push((cap, Some(("AbortError", "play() interrupted by load()")))); }
        handle
    };
    if h.page.pictures.videos.remove(&node).is_some() {
        h.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveVideo { handle }));
        h.dirty.layout = true;
    }
    if media_stream_player::load_stream(h, node) { return; }
    let ms_id = src_obj_ms.or_else(|| h.media_playback.media_source_urls.get(src_attr.split('#').next().unwrap_or(&src_attr)).copied());
    if let Some(ms_id) = ms_id {
        if let Some(ms) = h.media_playback.media_sources.get_mut(&ms_id) {
            if ms.state.ready_state == MediaSourceReadyState::Closed {
                (ms.state.attached_media, ms.state.ready_state) = (Some(node), MediaSourceReadyState::Open);
                h.media_playback.pending_host_events.push_back((ms.obj, "sourceopen"));
            }
        }
        let session = create_decoder_session(h, handle, h.media_playback.players.get(&node).and_then(|p| p.audio_tap.clone()));
        let p = ensure_player(h, node);
        (p.attached_ms, p.current_src, p.network_state, p.session) = (Some(ms_id), src_attr, NETWORK_LOADING, session); p.taint_flag.store(false, Ordering::Release);
        h.media_playback.pending_node_events.push_back((node, "loadstart"));
        return;
    }

    let url_str = if !src_attr.is_empty() { Some(src_attr) } else {
        h.page.dom.children(node).find_map(|c| {
            h.page.dom.element_data(c).filter(|e| e.is_html("source")).and_then(|e| e.attr("src").map(str::to_owned))
        })
    };
    let Some(raw) = url_str.filter(|s| !s.is_empty()) else { return };
    let Ok(url) = Url::parse_with_base(&raw, &h.page.base) else { set_media_error(h, node, 4, "Invalid media URL"); return };
    let media_id = h.fresh_id();
    let cors = h.page.dom.get_attr(node, "crossorigin").map(|v| v.eq_ignore_ascii_case("use-credentials"));
    let load_gen = {
        let p = ensure_player(h, node);
        (p.current_src, p.network_state) = (url.to_string(), NETWORK_LOADING); p.taint_flag.store(url.scheme() != "data", Ordering::Release);
        p.load_gen
    };
    h.media_playback.pending_fetches.insert(media_id, (node, load_gen, cors));
    h.actions.push(HostAction::Resource(ResourceKind::Media { media_id }, url));
    h.media_playback.pending_node_events.push_back((node, "loadstart"));
}

fn create_decoder_session(h: &WebHost, handle: VideoHandle, tap: Option<Arc<dyn MediaAudioTap>>) -> Option<Box<dyn MediaDecoderSession>> {
    let backend = h.config.media_backend.as_ref()?;
    let wake: Arc<dyn Fn() + Send + Sync> = h.config.wake.clone().unwrap_or_else(|| Arc::new(|| {}));
    backend.create_session(handle, wake).ok().map(|mut s| { if tap.is_some() { s.set_audio_tap(tap); } s })
}

fn media_play(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let settle_now = with_host(cx, |vm, h| {
        let (n, now_ns) = (media_node(vm, h, t)?, clock_now_ns(h));
        let p = ensure_player(h, n);
        if p.error.is_some() { return Ok(Some(Err(h.dom_exception(vm, "NotSupportedError", "Media element has an error")))); }
        if p.ended { seek_media(h, n, 0.0); }
        let p = ensure_player(h, n);
        let was_paused = p.paused;
        (p.paused, p.ended, p.anchor_pts_ns, p.anchor_wall_ns) = (false, false, p.current_time_ns, now_ns);
        if was_paused { h.media_playback.pending_node_events.push_back((n, "play")); }
        if h.media_playback.players[&n].ready_state >= HAVE_FUTURE_DATA {
            let p = h.media_playback.players.get_mut(&n).unwrap();
            sync_session_playback_state(p);
            if !p.fired_playing { p.fired_playing = true; h.media_playback.pending_node_events.push_back((n, "playing")); }
            Ok(Some(Ok(JsValue::UNDEFINED)))
        } else {
            h.media_playback.players.get_mut(&n).unwrap().play_promises.push(cap);
            Ok(None)
        }
    })?;
    if let Some(res) = settle_now { cap.settle(cx, res) } else { Ok(JsValue::from_obj(cap.promise())) }
}

fn media_pause(h: &mut WebHost, node: NodeId) {
    let p = ensure_player(h, node);
    if !p.paused {
        (p.paused, p.fired_playing) = (true, false);
        sync_session_playback_state(p);
        let aborted: Vec<_> = p.play_promises.drain(..).collect();
        for cap in aborted { h.media_playback.pending_play_settles.push((cap, Some(("AbortError", "play() interrupted by pause()")))); }
        h.media_playback.pending_node_events.push_back((node, "pause"));
    }
}

fn seek_media(h: &mut WebHost, node: NodeId, secs: f64) {
    let mut target_ns = (secs.max(0.0) * 1e9).round() as i64;
    if let Some(d) = player_duration_ns(h, node).filter(|&d| d > 0 && d != i64::MAX) { target_ns = target_ns.min(d); }
    let now_ns = clock_now_ns(h);
    let attached_ms = {
        let p = ensure_player(h, node);
        (p.current_time_ns, p.anchor_pts_ns, p.anchor_wall_ns, p.last_audio_snap) = (target_ns, target_ns, now_ns, None);
        (p.ended, p.stalled, p.video_eos_sent, p.audio_eos_sent) = (false, false, false, false);
        if p.ready_state == HAVE_NOTHING && p.attached_ms.is_none() && p.progressive_ms.is_none() { return; }
        p.seeking = true;
        p.seek_generation = p.seek_generation.saturating_add(1);
        p.decoded_queue.clear();
        if let Some(s) = &mut p.session {
            s.flush(p.seek_generation, target_ns);
            s.set_playback_state(false, p.volume, p.muted, p.playback_rate);
        }
        if let Some(pms) = &mut p.progressive_ms { pms.seek_all(target_ns); }
        p.attached_ms
    };
    if let Some(ms_id) = attached_ms {
        if let Some(ms) = h.media_playback.media_sources.get_mut(&ms_id) { ms.state.seek_all(target_ns); }
    }
    h.media_playback.pending_node_events.push_back((node, "seeking"));
}

// ----- PageSession Integration -----

impl PageSession {
    pub(crate) fn media_arrived(&mut self, media_id: u64, result: Result<DecodedPayload, String>, events: &mut Events) {
        let Some((node, load_gen, cors)) = self.host.media_playback.pending_fetches.remove(&media_id) else { return };
        if self.host.media_playback.players.get(&node).is_none_or(|p| p.load_gen != load_gen) { return; }
        let bytes = match result {
            Ok(DecodedPayload::Bytes { bytes, final_url, same_origin_chain, .. }) if !bytes.is_empty() => {
                let clean = cors.is_some() || final_url.scheme() == "data" || (same_origin_chain && self.host.page.origin.same_origin(&final_url.origin()));
                self.host.media_playback.players[&node].taint_flag.store(!clean, Ordering::Release); bytes
            }
            _ => { set_media_error(&mut self.host, node, 2, "Failed to fetch progressive media"); self.step_media(events); return; }
        };
        match build_progressive_ms(&bytes, self.config.max_video_buffer_bytes, self.config.max_audio_buffer_bytes) {
            Ok(ms) => {
                let pl = &self.host.media_playback.players[&node]; let session = create_decoder_session(&self.host, pl.video_handle, pl.audio_tap.clone());
                let (dims, dur) = (ms.video_dimensions(), ms.duration_ns);
                let p = self.host.media_playback.players.get_mut(&node).unwrap();
                (p.progressive_ms, p.session, p.duration_ns, p.network_state, p.ready_state) = (Some(ms), session, dur, NETWORK_IDLE, HAVE_METADATA);
                if let Some((w, h)) = dims { (p.video_width, p.video_height) = (w, h); }
                self.host.media_playback.pending_node_events.push_back((node, "loadedmetadata"));
            }
            Err(MseError::Encrypted) => set_media_error(&mut self.host, node, 3, "Encrypted media is not supported"),
            Err(MseError::Malformed(msg)) => set_media_error(&mut self.host, node, 4, &msg),
            Err(MseError::QuotaExceeded) => set_media_error(&mut self.host, node, 3, "Media buffer quota exceeded"),
        }
        self.step_media(events);
    }

    pub(crate) fn step_media(&mut self, events: &mut Events) {
        if self.pending.is_some() { return; }
        if !self.host.media_playback.scanned_initial_media && self.host.ready_state != ReadyState::Loading {
            self.host.media_playback.scanned_initial_media = true;
            let media_nodes: Vec<NodeId> = self.host.page.dom.descendants(self.host.page.doc).filter(|&n| {
                !self.host.media_playback.players.contains_key(&n) && self.host.page.dom.element_data(n).is_some_and(|e| {
                    (e.is_html("video") || e.is_html("audio"))
                        && (e.attr("src").is_some_and(|s| !s.is_empty())
                            || self.host.page.dom.children(n).any(|c| self.host.page.dom.element_data(c).is_some_and(|ce| ce.is_html("source") && ce.attr("src").is_some())))
                })
            }).collect();
            for n in media_nodes { load_media(&mut self.host, n); }
        }
        for _ in 0..4 {
            if self.host.media_playback.pending_host_events.is_empty() { break; }
            self.drain_media_host_events(events);
        }
        self.process_pending_sb_ops();
        let nodes: Vec<NodeId> = self.host.media_playback.players.keys().copied().collect();
        for node in nodes { step_one_player(&mut self.host, node, events); }
        self.drain_media_host_events(events);
        self.drain_media_node_events(events);
        self.drain_play_promises(events);
        self.drain_vfc_callbacks(events);
    }

    fn drain_media_host_events(&mut self, events: &mut Events) {
        let doc = self.document;
        for _ in 0..self.host.media_playback.pending_host_events.len() {
            if self.document != doc || self.pending.is_some() { break; }
            let Some((obj, kind)) = self.host.media_playback.pending_host_events.pop_front() else { break };
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = self.js.as_mut() else { return };
            let res = js.with_context(Some(&mut self.host), |cx| {
                let (target, ev) = (JsValue::from_obj(obj), with_host(cx, |vm, h| Ok(h.new_event(vm, "Event", LiveEvent::new(kind, false, false, JsValue::UNDEFINED)).1))?);
                let mark = cx.root_mark(); cx.root(target); cx.root(ev);
                let r = dispatch(cx, target, ev).map(|_| ()); cx.root_reset(mark); r
            });
            self.record_ops(); if let Err(e) = res { self.report_error(e); }
            self.microtasks(events); self.after_turn(events);
        }
    }

    fn drain_media_node_events(&mut self, events: &mut Events) {
        let doc = self.document;
        for _ in 0..self.host.media_playback.pending_node_events.len() {
            if self.document != doc || self.pending.is_some() { break; }
            let Some((node, kind)) = self.host.media_playback.pending_node_events.pop_front() else { break };
            if self.host.page.dom.node(node).is_some() {
                self.fire(Some(node), kind, "Event", kind == "fullscreenchange", false, Default::default(), events);
            }
        }
    }

    fn drain_play_promises(&mut self, events: &mut Events) {
        if self.host.media_playback.pending_play_settles.is_empty() { return; }
        let items = std::mem::take(&mut self.host.media_playback.pending_play_settles);
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let res = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            for (cap, _) in &items { cap.root(cx); }
            let r = items.into_iter().try_for_each(|(cap, err)| {
                let val = match err { None => Ok(JsValue::UNDEFINED), Some((n, m)) => with_host(cx, |vm, h| Err(h.dom_exception(vm, n, m))) };
                cap.settle(cx, val).map(|_| ())
            });
            cx.root_reset(mark); r
        });
        self.record_ops(); if let Err(e) = res { self.report_error(e); }
        self.microtasks(events); self.after_turn(events);
    }

    fn drain_vfc_callbacks(&mut self, events: &mut Events) {
        if self.host.media_playback.pending_vfcs.is_empty() { return; }
        let items = std::mem::take(&mut self.host.media_playback.pending_vfcs);
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let res = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            for &(_, cb, ..) in &items { cx.root(JsValue::from_obj(cb)); }
            let r = items.into_iter().try_for_each(|(node, cb, now_ms, media_time, width, height, presented)| {
                let (this_val, meta) = with_host(cx, |vm, h| {
                    let meta = vm.new_object();
                    for (k, v) in [("presentationTime", now_ms), ("expectedDisplayTime", now_ms + 16.667),
                        ("mediaTime", media_time), ("width", f64::from(width)), ("height", f64::from(height)),
                        ("presentedFrames", f64::from(presented))] { field(vm, meta, k, JsValue::number(v)); }
                    Ok((h.wrap_node(vm, node), JsValue::from_obj(meta)))
                })?;
                cx.root(this_val); cx.root(meta);
                match cx.call(JsValue::from_obj(cb), this_val, &[JsValue::number(now_ms), meta]) {
                    Err(JsException::Thrown(e)) => { cx.root(e); crate::js_host::report_throw(cx, e) }
                    other => other.map(|_| ()),
                }
            });
            cx.root_reset(mark); r
        });
        self.record_ops(); if let Err(e) = res { self.report_error(e); }
        self.microtasks(events); self.after_turn(events);
    }
}

