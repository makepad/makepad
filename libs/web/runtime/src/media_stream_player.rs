//! `HTMLMediaElement.srcObject`: a `MediaSource` (MSE, played by `html_media.rs`) or, with the
//! `rtc` feature, a live `MediaStream` (camera, remote peer or script-made), played here.
//!
//! A bound element shows the stream's first live video track. Every element showing one track
//! shares one `VideoHandle`, so each new frame goes to the renderer once (`PutVideoFrame`); the
//! handle's `RemoveVideo` goes out once, when its track ends or its last element lets go. A
//! disabled track shows one 16x16 black frame and keeps the track's `videoWidth`/`videoHeight`.
//! A live audio track plays through a host output voice while the element plays unmuted.
//!
//! Cost per turn and bound element: one poll of the track's capture handle (a mutex), a sequence
//! compare, and at most one frame handed on by reference; no pixel copies on the UI thread.

use crate::html_media::{ensure_player, load_media, media_node, MediaPlayerState};
use crate::js_host::{arg, with_host, HostClass, WebHost};
use crate::session::Events;
use crate::tree_build::Videos;
use makepad_js::error::JsResult;
use makepad_js::{GcTracer, JsContext, JsValue};
use makepad_web_dom::NodeId;

/// What `srcObject` holds: a `MediaSource` or a `MediaStream`, by wrapper id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SrcObjectKind {
    MediaSource(u64),
    MediaStream(u64),
    /// A worker source's `MediaSourceHandle`, by its record.
    Handle(u32),
}

#[cfg(feature = "rtc")]
use live::Binding;
#[cfg(feature = "rtc")]
pub(crate) use live::StreamPlayerMap;

/// Without the `rtc` feature no element binds a stream.
#[cfg(not(feature = "rtc"))]
#[derive(Default)]
pub(crate) struct StreamPlayerMap;

#[cfg(not(feature = "rtc"))]
impl StreamPlayerMap {
    pub(crate) fn trace(&self, _: &mut GcTracer<'_>) {}
    pub(crate) fn detach(&mut self, _: NodeId, _: &mut Events, _: &mut Videos) {}
    pub(crate) fn close_all(&mut self, _: &mut Events, _: &mut Videos) {}
}

pub(crate) fn src_object_get(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = media_node(vm, h, t)?;
        Ok(match h.media_playback.players.get(&n).and_then(|p| p.src_object) {
            Some(SrcObjectKind::MediaSource(id)) => h.media_playback.media_sources.get(&id).map_or(JsValue::NULL, |m| JsValue::from_obj(m.obj)),
            Some(SrcObjectKind::Handle(i)) => h.media_playback.handles.get(i as usize).map_or(JsValue::NULL, |r| JsValue::from_obj(r.obj)),
            #[cfg(feature = "rtc")]
            Some(SrcObjectKind::MediaStream(_)) => h.media_playback.stream_players.bindings.get(&n).map_or(JsValue::NULL, |b| JsValue::from_obj(b.obj)),
            _ => JsValue::NULL,
        })
    })
}

pub(crate) fn src_object_set(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let (n, v) = (media_node(vm, h, t)?, arg(a, 0));
        let id = h.try_id(vm, v, HostClass::EventTargetObj);
        let worker = v.as_obj().and_then(|o| crate::html_media::mse_worker::handle_index(h, o));
        let kind = if v.is_nullish() { None }
            else if let Some(i) = worker {
                h.media_playback.handles[i as usize].used = true;
                Some(SrcObjectKind::Handle(i))
            }
            else if let Some(ms) = id.filter(|id| h.media_playback.media_sources.contains_key(id)) { Some(SrcObjectKind::MediaSource(ms)) }
            else if let Some(s) = id.filter(|id| is_stream(h, *id)) { Some(SrcObjectKind::MediaStream(s)) }
            else { return Err(vm.type_error("srcObject must be a MediaSource, a MediaStream or null")) };
        ensure_player(h, n).src_object = kind; // load_media lets go of a bound stream first
        load_media(h, n);
        Ok(())
    })?;
    crate::html_media::await_stable_state(cx)?;
    Ok(JsValue::UNDEFINED)
}

#[cfg(feature = "rtc")]
fn is_stream(h: &WebHost, id: u64) -> bool { h.sub.rtc.streams.contains_key(&id) }
#[cfg(not(feature = "rtc"))]
fn is_stream(_: &WebHost, _: u64) -> bool { false }

/// Lets go of `node`'s stream (its shared video handle and audio voice), before a load, a new
/// `srcObject`, pruning or teardown.
pub(crate) fn detach_media_stream(h: &mut WebHost, node: NodeId) {
    h.media_playback.stream_players.detach(node, &mut h.events_out, &mut h.page.pictures.videos);
}

/// The load algorithm's media-provider branch for a `MediaStream`: binds it. Returns false when
/// `srcObject` holds no stream.
pub(crate) fn load_stream(h: &mut WebHost, node: NodeId) -> bool {
    let Some(Some(SrcObjectKind::MediaStream(sid))) = h.media_playback.players.get(&node).map(|p| p.src_object) else { return false };
    #[cfg(feature = "rtc")]
    if let Some(obj) = h.sub.rtc.streams.get(&sid).map(|s| s.obj) {
        h.media_playback.stream_players.bindings.insert(node, Binding::new(obj));
    }
    #[cfg(not(feature = "rtc"))]
    let _ = sid;
    let now_ns = (h.clock.now().max(0.0) * 1_000_000.0) as u64;
    let p = ensure_player(h, node);
    (p.network_state, p.duration_ns, p.anchor_wall_ns) = (1, Some(i64::MAX), now_ns);
    p.current_src.clear();
    h.media_playback.pending_node_events.push_back((node, "loadstart"));
    true
}

/// One turn of a stream-bound player; false when `srcObject` holds no stream.
pub(crate) fn step_media_stream_player(h: &mut WebHost, node: NodeId, p: &mut MediaPlayerState, events: &mut Events) -> bool {
    let Some(SrcObjectKind::MediaStream(sid)) = p.src_object else { return false };
    #[cfg(feature = "rtc")]
    live::step(h, node, p, sid, events);
    #[cfg(not(feature = "rtc"))]
    let _ = (h, node, sid, events);
    true
}

#[cfg(feature = "rtc")]
mod live {
    use super::*;
    use crate::html_media::update_video_picture;
    use crate::{ResourceOp, RuntimeEvent};
    use makepad_js::ObjId;
    use makepad_web_rtc::media_pipe::rtp_timestamp;
    use makepad_web_rtc::yuv::{black_nv12, make_cpu_nv12_surface};
    use makepad_web_rtc::{LiveAudioTrackSource, MediaStreamTrack, TrackId, TrackKind, TrackReadyState};
    use makepad_web_types::{media::VideoHandle, Size};
    use std::collections::HashMap;
    use std::sync::Arc;

    const HAVE_METADATA: u8 = 1;
    const HAVE_ENOUGH_DATA: u8 = 4;
    const TIMEUPDATE_INTERVAL_NS: u64 = 250_000_000;
    /// Side of the black frame a disabled video track shows.
    const BLACK_SIDE: u32 = 16;

    pub(crate) struct Binding {
        /// The `MediaStream` wrapper `srcObject` returns (traced while bound).
        pub obj: ObjId,
        video: Option<TrackId>,
        /// The last frame of the shared handle this element counted.
        seen_seq: u64,
        audio: Option<(Arc<LiveAudioTrackSource>, f32)>,
        ended_sent: bool,
    }

    impl Binding {
        pub(crate) fn new(obj: ObjId) -> Self {
            Self { obj, video: None, seen_seq: 0, audio: None, ended_sent: false }
        }
    }

    /// One video track's renderer handle, shared by every element showing it.
    struct Shared { handle: VideoHandle, refs: u32, last_seq: u64, black: bool, removed: bool, size: Option<Size> }

    #[derive(Default)]
    pub(crate) struct StreamPlayerMap {
        pub bindings: HashMap<NodeId, Binding>,
        shared: HashMap<TrackId, Shared>,
    }

    impl StreamPlayerMap {
        pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
            for b in self.bindings.values() { tr.mark_obj(b.obj); }
        }

        fn release(&mut self, track: TrackId, node: NodeId, events: &mut Events, videos: &mut Videos) {
            let Some(s) = self.shared.get_mut(&track) else { return };
            if videos.get(&node).is_some_and(|(h, _)| h.is_none() || *h == Some(s.handle)) { videos.remove(&node); }
            s.refs = s.refs.saturating_sub(1);
            if s.refs == 0 {
                if !s.removed { events.push(RuntimeEvent::Resource(ResourceOp::RemoveVideo { handle: s.handle })); }
                self.shared.remove(&track);
            }
        }

        pub(crate) fn detach(&mut self, node: NodeId, events: &mut Events, videos: &mut Videos) {
            let Some(b) = self.bindings.remove(&node) else { return };
            if let Some(t) = b.video { self.release(t, node, events, videos); }
            if let Some((src, _)) = b.audio { src.attach_output_sink(None); }
        }

        pub(crate) fn close_all(&mut self, events: &mut Events, videos: &mut Videos) {
            let nodes: Vec<NodeId> = self.bindings.keys().copied().collect();
            for n in nodes { self.detach(n, events, videos); }
        }
    }

    fn stream_tracks(h: &WebHost, sid: u64) -> Vec<Arc<MediaStreamTrack>> {
        h.sub.rtc.streams.get(&sid).map(|s| s.tracks.iter().filter_map(|t| h.sub.rtc.tracks.get(t)).map(|r| r.track.clone()).collect()).unwrap_or_default()
    }

    fn is_from_peer(h: &WebHost, track: &MediaStreamTrack) -> bool {
        h.sub.rtc.tracks.values().any(|r| !r.local && r.track.id() == track.id())
    }

    /// Points the element at `want`'s shared handle (taking a new one for a new track).
    fn select_video(h: &mut WebHost, node: NodeId, want: Option<TrackId>, events: &mut Events) {
        let Some(cur) = h.media_playback.stream_players.bindings.get(&node).map(|b| b.video) else { return };
        if cur == want { return; }
        let fresh = want.filter(|t| !h.media_playback.stream_players.shared.contains_key(t)).map(|_| VideoHandle(h.fresh_id()));
        let map = &mut h.media_playback.stream_players;
        if let Some(old) = cur { map.release(old, node, events, &mut h.page.pictures.videos); }
        if let Some(t) = want {
            let s = map.shared.entry(t).or_insert_with(|| Shared {
                handle: fresh.expect("a new track gets a handle"), refs: 0, last_seq: 0, black: false, removed: false, size: None,
            });
            s.refs += 1;
        }
        if let Some(b) = map.bindings.get_mut(&node) { (b.video, b.seen_seq) = (want, 0); }
    }

    /// Hands the video track's newest frame (or a black one) to the renderer once per handle.
    fn present(h: &mut WebHost, node: NodeId, p: &mut MediaPlayerState, track: &MediaStreamTrack, events: &mut Events) -> bool {
        let Some(src) = track.video_source() else { return false };
        let visible = h.media_playback.yt.video_visible(node);
        let map = &mut h.media_playback.stream_players;
        let Some(s) = map.shared.get_mut(&track.id()) else { return false };
        if track.ready_state() == TrackReadyState::Ended {
            if !s.removed {
                s.removed = true;
                events.push(RuntimeEvent::Resource(ResourceOp::RemoveVideo { handle: s.handle }));
            }
            if h.page.pictures.videos.remove(&node).is_some() { h.dirty.layout = true; }
            return false;
        }
        if !visible { return p.has_ever_presented || src.latest_frame().is_some(); }
        // The capture handle runs no thread of its own: the frame is pulled here.
        src.poll_capture();
        if track.enabled() {
            s.black = false;
            if let Some((seq, frame)) = src.latest_frame().filter(|(seq, _)| *seq != s.last_seq && (!p.paused || !p.has_ever_presented)) {
                s.last_seq = seq;
                let (w, h) = frame.display_size();
                s.size = Some(Size::new(w as f32, h as f32));
                p.current_frame = Some(frame.clone());
                events.push(RuntimeEvent::Resource(ResourceOp::PutVideoFrame { handle: s.handle, frame, schedule: Default::default() }));
            }
        } else if !s.black {
            s.black = true;
            s.last_seq = 0; // re-enabling shows the newest frame again
            if let Some(bytes) = black_nv12(BLACK_SIDE, BLACK_SIDE) {
                let frame = make_cpu_nv12_surface(0, 0, BLACK_SIDE, BLACK_SIDE, bytes, None);
                events.push(RuntimeEvent::Resource(ResourceOp::PutVideoFrame { handle: s.handle, frame, schedule: Default::default() }));
            }
        }
        let (handle, size, seq) = (s.handle, s.size, s.last_seq);
        let Some(size) = size else { return false };
        let (w, ht) = (size.width as u32, size.height as u32);
        if !p.has_ever_presented || (w, ht) != (p.video_width, p.video_height)
            || h.page.pictures.videos.get(&node).is_none_or(|(old, _)| *old != Some(handle)) {
            (p.video_width, p.video_height) = (w, ht);
            update_video_picture(h, node, Some(handle), (w, ht));
        }
        let b = map_binding(h, node);
        if seq == 0 || b.is_none_or(|b| b.seen_seq == seq) { return true; }
        if let Some(b) = h.media_playback.stream_players.bindings.get_mut(&node) { b.seen_seq = seq; }
        p.has_ever_presented = true;
        p.presented_video_frames = p.presented_video_frames.saturating_add(1);
        let (now_ms, media_time) = (h.clock.coarsened_now(), p.current_time_ns as f64 / 1e9);
        let rtp = p.current_frame.as_ref().filter(|_| is_from_peer(h, track)).map(rtp_timestamp);
        let timing = h.media_playback.display.timing(now_ms, media_time, (w, ht), p.presented_video_frames, rtp);
        for (_, callback) in std::mem::take(&mut p.vfc_callbacks) {
            h.media_playback.pending_vfcs.push(crate::html_media::DueVideoFrameCallback { node, callback, timing });
        }
        true
    }

    fn map_binding(h: &WebHost, node: NodeId) -> Option<&Binding> { h.media_playback.stream_players.bindings.get(&node) }

    /// Plays a live audio track through a host voice while the element plays unmuted.
    fn route_audio(h: &mut WebHost, node: NodeId, p: &MediaPlayerState, track: Option<&Arc<MediaStreamTrack>>) {
        let want = track.filter(|t| t.enabled() && !p.paused && !p.muted && !p.tab_muted && p.volume > 0.0).and_then(|t| t.audio_source());
        let Some(b) = h.media_playback.stream_players.bindings.get_mut(&node) else { return };
        let same = match (&b.audio, &want) {
            (Some((cur, vol)), Some(next)) => Arc::ptr_eq(cur, next) && *vol == p.volume,
            (None, None) => true,
            _ => false,
        };
        if let Some((src, _)) = b.audio.as_ref().filter(|_| same) { src.poll_capture(); }
        if same { return; }
        if let Some((src, _)) = b.audio.take() { src.attach_output_sink(None); }
        let Some(src) = want else { return };
        let Some(sink) = h.config.media_device_host.as_ref().and_then(|host| host.open_audio_output()) else { return };
        sink.set_volume(p.volume);
        sink.set_muted(false);
        src.attach_output_sink(Some(sink));
        b.audio = Some((src, p.volume));
    }

    pub(super) fn step(h: &mut WebHost, node: NodeId, p: &mut MediaPlayerState, sid: u64, events: &mut Events) {
        if !h.media_playback.stream_players.bindings.contains_key(&node) { return; }
        let now_ns = (h.clock.now().max(0.0) * 1_000_000.0) as u64;
        let tracks = stream_tracks(h, sid);
        let live = |k| tracks.iter().find(|t| t.kind() == k && t.ready_state() == TrackReadyState::Live).cloned();
        let video = live(TrackKind::Video).or_else(|| tracks.iter().find(|t| t.kind() == TrackKind::Video).cloned());
        let audio = live(TrackKind::Audio);
        select_video(h, node, video.as_ref().map(|t| t.id()), events);
        let shown = video.as_ref().is_some_and(|t| present(h, node, p, t, events));

        let video_live = video.as_ref().is_some_and(|t| t.ready_state() == TrackReadyState::Live);
        // The size of a peer's pictures is not known before the first one.
        let sized = match &video {
            Some(t) if video_live => shown || !t.enabled() || !is_from_peer(h, t),
            _ => audio.is_some(),
        };
        if p.ready_state < HAVE_METADATA && sized {
            if p.video_width == 0 {
                let s = video.as_ref().map(|t| t.settings()).unwrap_or_default();
                (p.video_width, p.video_height) = (s.width.unwrap_or(0), s.height.unwrap_or(0));
                update_video_picture(h, node, None, (p.video_width, p.video_height));
            }
            p.ready_state = HAVE_METADATA;
            h.media_playback.pending_node_events.push_back((node, "loadedmetadata"));
        }
        let ready = shown || (audio.is_some() && !video_live) || video.as_ref().is_some_and(|t| video_live && !t.enabled());
        if p.ready_state == HAVE_METADATA && ready {
            p.ready_state = HAVE_ENOUGH_DATA;
            // The timeline of a stream runs while the element can play, from here on.
            (p.anchor_wall_ns, p.last_timeupdate_wall_ns) = (now_ns, now_ns);
            h.media_playback.pending_node_events.extend([(node, "loadeddata"), (node, "canplay"), (node, "canplaythrough")]);
        }
        if p.ready_state == HAVE_ENOUGH_DATA && p.paused && !p.ended && !p.autoplay_blocked && h.page.dom.has_attr(node, "autoplay")
            && crate::media_youtube_apis::media_autoplay_allowed(h, h.owner_document(node)) {
            (p.paused, p.autoplay_blocked) = (false, true);
            (p.anchor_pts_ns, p.anchor_wall_ns) = (p.current_time_ns, now_ns);
            h.media_playback.pending_node_events.push_back((node, "play"));
        }
        route_audio(h, node, p, audio.as_ref());
        if p.ready_state == HAVE_ENOUGH_DATA && !p.paused && !p.fired_playing {
            p.fired_playing = true;
            h.media_playback.pending_node_events.push_back((node, "playing"));
            for cap in p.play_promises.drain(..) { h.media_playback.pending_media_settles.push((cap, None)); }
        }
        // A live stream cannot seek: a seek lands where it is.
        if p.seeking {
            p.seeking = false;
            h.media_playback.pending_node_events.push_back((node, "seeked"));
        }
        if !p.paused && p.ready_state == HAVE_ENOUGH_DATA {
            p.advance_playback(p.anchor_pts_ns.saturating_add(now_ns.saturating_sub(p.anchor_wall_ns) as i64));
            if now_ns.saturating_sub(p.last_timeupdate_wall_ns) >= TIMEUPDATE_INTERVAL_NS {
                p.last_timeupdate_wall_ns = now_ns;
                h.media_playback.pending_node_events.push_back((node, "timeupdate"));
            }
        }
        // Every track ended: the stream is inactive and the element ends, once.
        let inactive = !tracks.is_empty() && tracks.iter().all(|t| t.ready_state() == TrackReadyState::Ended);
        let Some(b) = h.media_playback.stream_players.bindings.get_mut(&node) else { return };
        if inactive && !b.ended_sent {
            b.ended_sent = true;
            p.ended = true;
            h.media_playback.pending_node_events.push_back((node, "ended"));
        }
    }
}
