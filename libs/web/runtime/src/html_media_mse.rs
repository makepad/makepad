//! Media Source Extensions source-buffer operations and the per-player step:
//! decoder feeding, the A/V sync clock and frame presentation.
#![forbid(unsafe_code)]

use super::*;
use makepad_web_types::media::AudioClockSnapshot;

impl PageSession {
    /// Associate each element's initial readiness with the append that can
    /// supply its last track. Earlier track updates can finish independently.
    pub(super) fn process_pending_sb_ops(&mut self) -> HashMap<NodeId, usize> {
        let mut ready_before = HashMap::new();
        for _ in 0..self.host.media_playback.pending_sb_ops.len() {
            let Some((ms_id, sb_id)) = self.host.media_playback.pending_sb_ops.pop_front() else { break };
            let Some(sb_obj) = self.host.media_playback.source_buffers.get(&sb_id).map(|r| r.obj) else { continue };
            let Some((attached_node, ms_obj)) = self.host.media_playback.media_sources.get(&ms_id).map(|m| (m.state.attached_media, m.obj)) else { continue };
            let cur_ns = mse_worker::element_position(&self.host, ms_id).map(|(at, _)| at)
                .unwrap_or_else(|| attached_node.and_then(|n| self.host.media_playback.players.get(&n)).map_or(0, |p| p.current_time_ns));
            let op = self.host.media_playback.media_sources.get_mut(&ms_id)
                .and_then(|m| m.state.source_buffers.iter_mut().find(|s| s.id == sb_id)).and_then(|s| s.pending_op.take());
            match op {
                Some(PendingSbOp::Append(input, reservation)) => {
                    drop(reservation);
                    let (res, activated) = {
                        let sb = self.host.media_playback.media_sources.get_mut(&ms_id).unwrap().state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
                        let was_active = sb.is_active();
                        let r = sb.append(input, cur_ns);
                        sb.updating = false;
                        (r, !was_active && sb.is_active())
                    };
                    if activated {
                        let active = self.host.media_playback.media_sources[&ms_id].active_source_buffers_obj;
                        self.host.media_playback.pending_host_events.push_back((active, "addsourcebuffer"));
                    }
                    match res {
                        Ok((got_init, init_dur, max_end)) => {
                            let (all_inits, dims, dur_changed) = {
                                let ms = &mut self.host.media_playback.media_sources.get_mut(&ms_id).unwrap().state;
                                let mut dc = false;
                                if got_init && ms.duration_ns.is_none() {
                                    // MSE initialization without a declared duration is unbounded.
                                    dc = ms.set_buffered_duration(init_dur.unwrap_or(i64::MAX));
                                }
                                if let Some(end) = max_end {
                                    if end as f64 / 1e9 > ms.duration_secs() { dc |= ms.set_buffered_duration(end); }
                                }
                                (ms.all_inits_received(), ms.video_dimensions(), dc)
                            };
                            mse_worker::publish(&self.host, ms_id, sb_id, got_init);
                            if got_init {
                                let playback = &mut self.host.media_playback;
                                if let Some(sb) = playback.media_sources[&ms_id].state.source_buffers.iter().find(|s| s.id == sb_id) {
                                    let op = TrackOp::Add {
                                        buffer: sb_obj, node: attached_node,
                                        audio: sb.audio_track.is_some().then(|| sb.audio_language.clone()),
                                        video: sb.video_track.is_some().then(|| sb.video_language.clone()),
                                    };
                                    playback.pending_track_ops.push_back(op);
                                }
                            }
                            if let Some(node) = attached_node {
                                if dur_changed { self.host.media_playback.pending_node_events.push_back((node, "durationchange")); }
                                if all_inits && (got_init || max_end.is_some())
                                    && self.host.media_playback.players.get(&node).is_some_and(|p| !p.fired_loadeddata)
                                {
                                    ready_before.insert(node, self.host.media_playback.pending_host_events.len());
                                }
                                if got_init && all_inits {
                                    media_metadata(&mut self.host, node, dims);
                                }
                            }
                            self.host.media_playback.finish_sb_update(sb_id, "update");
                        }
                        Err(MseError::QuotaExceeded) => {
                            mse_worker::publish(&self.host, ms_id, sb_id, false);
                            self.host.media_playback.finish_sb_update(sb_id, "error");
                        }
                        Err(err) => {
                            let msg = match err { MseError::Encrypted => "Encrypted media stream is not supported".into(), MseError::Malformed(m) => m, _ => String::new() };
                            mse_worker::mirror(&self.host, ms_id, || mse_worker::MirrorOp::EndOfStream(Some(3)));
                            // The append error algorithm ends the stream with a decode error.
                            self.host.media_playback.finish_sb_update(sb_id, "error");
                            self.host.media_playback.pending_host_events.push_back((ms_obj, "sourceended"));
                            if let Some(ms) = self.host.media_playback.media_sources.get_mut(&ms_id) { ms.state.ready_state = MediaSourceReadyState::Ended; }
                            if let Some(node) = attached_node { media_source_failed(&mut self.host, node, 3, &msg); }
                        }
                    }
                }
                Some(PendingSbOp::Remove { start_ns, end_ns }) => {
                    if let Some(sb) = self.host.media_playback.media_sources.get_mut(&ms_id).and_then(|m| m.state.source_buffers.iter_mut().find(|s| s.id == sb_id)) {
                        sb.remove_range(start_ns, end_ns); sb.updating = false;
                        mse_worker::publish(&self.host, ms_id, sb_id, false);
                    }
                    self.host.media_playback.finish_sb_update(sb_id, "update");
                }
                None => {}
            }
        }
        ready_before
    }
}

pub(super) fn player_ms_ref(h: &WebHost, node: NodeId) -> Option<&MediaSourceState> {
    let p = h.media_playback.players.get(&node)?;
    p.attached_ms.and_then(|id| h.media_playback.media_sources.get(&id).map(|m| &m.state)).or(p.progressive_ms.as_ref())
}
pub(super) fn player_duration_ns(h: &WebHost, node: NodeId) -> Option<i64> {
    player_ms_ref(h, node).and_then(|ms| ms.duration_ns).or_else(|| h.media_playback.players.get(&node).and_then(|p| p.duration_ns))
}
/// The duration in seconds, keeping a number script assigned exactly.
pub(super) fn player_duration_secs(h: &WebHost, node: NodeId) -> f64 {
    if let Some(ms) = player_ms_ref(h, node) { return ms.duration_secs(); }
    match h.media_playback.players.get(&node).and_then(|p| p.duration_ns) {
        None => f64::NAN,
        Some(i64::MAX) => f64::INFINITY,
        Some(ns) => ns as f64 / 1e9,
    }
}
pub(super) fn player_buffered_ranges(h: &WebHost, node: NodeId) -> Vec<(i64, i64)> {
    player_ms_ref(h, node).map_or_else(Vec::new, |ms| ms.buffered_intersection())
}

/// HTML `seekable`, with MSE's rules for a source of unbounded duration.
pub(super) fn player_seekable_range(h: &WebHost, node: NodeId) -> Option<(f64, f64)> {
    let d = player_duration_secs(h, node);
    if d.is_nan() || d < 0.0 { return None; }
    if d.is_finite() { return Some((0.0, d)); }
    let buffered = player_buffered_ranges(h, node);
    let end = buffered.last().map(|&(_, e)| e as f64 / 1e9);
    match player_ms_ref(h, node).and_then(|ms| ms.live_seekable_range) {
        Some((start, live_end)) => {
            let start = buffered.first().map_or(start, |&(s, _)| (s as f64 / 1e9).min(start));
            Some((start, end.map_or(live_end, |e| e.max(live_end))))
        }
        None => end.map(|e| (0.0, e)),
    }
}

pub(super) fn seek_sample_ns(time_ns: i64, duration_ns: Option<i64>) -> i64 {
    // At the duration, preview the last instant of the clip.
    if duration_ns == Some(time_ns) && time_ns > 0 { time_ns - 1 } else { time_ns }
}

pub(super) fn buffered_end_at(ranges: &[(i64, i64)], time_ns: i64, seeking: bool) -> Option<i64> {
    // A playing clock can be parked on the boundary while waiting for a
    // refill. A seek needs a sample that actually covers the chosen instant.
    ranges.iter().find(|&&(s, e)| time_ns >= s.saturating_sub(crate::mse_engine::BUFFER_START_TOLERANCE_NS)
        && (time_ns < e || (!seeking && time_ns == e))).map(|&(_, e)| e)
}

// ----- Per-Player Decode Feed, A/V Sync Clock & Presentation -----

pub(super) struct PendingVideoFrame {
    node: NodeId,
    previous_frame_id: u64,
    has_audio: bool,
    buffered_end: Option<i64>,
}

impl MediaPlayerState {
    pub(super) fn audio_snapshot(&self) -> Option<AudioClockSnapshot> {
        self.session.as_ref().and_then(|s| s.audio_clock())
            .filter(|snap| snap.generation == self.seek_generation)
    }

    fn wall_time_ns(&self, now_ns: u64) -> i64 {
        let delta = (now_ns.saturating_sub(self.anchor_wall_ns) as f64 * self.clock_rate()) as i64;
        self.anchor_pts_ns.saturating_add(delta).max(self.current_time_ns)
    }

    fn playback_time(&mut self, now_ns: u64, audio: Option<AudioClockSnapshot>) -> i64 {
        if let Some(snap) = audio.filter(|s| !s.drained_eos) {
            // The mixer reports media PTS at the selected rate. Scale only
            // the interpolation between callbacks, never the PTS itself.
            if self.last_audio_pts_ns != Some(snap.played_pts_ns) {
                (self.last_audio_pts_ns, self.last_audio_wall_ns) = (Some(snap.played_pts_ns), now_ns);
            }
            let delta = (now_ns.saturating_sub(self.last_audio_wall_ns) as f64 * self.clock_rate()) as i64;
            let pts = snap.played_pts_ns.saturating_add(delta.min(AUDIO_INTERPOLATION_NS)).max(self.current_time_ns);
            (self.anchor_pts_ns, self.anchor_wall_ns) = (pts, now_ns);
            return pts;
        }
        // A shorter audio track must not freeze the remaining video at EOS.
        let pts = self.wall_time_ns(now_ns).max(audio.map_or(0, |s| s.played_pts_ns));
        if self.last_audio_pts_ns.take().is_some() {
            (self.anchor_pts_ns, self.anchor_wall_ns) = (pts, now_ns);
        }
        pts
    }

    fn poll_pictures(&mut self, sample_ns: i64) -> Result<(), makepad_web_types::media::MediaDecodeError> {
        let Some(session) = self.session.as_mut() else { return Ok(()) };
        if let Some(surface) = &self.surface {
            if surface.control.presentation_failed() {
                let (total, dropped) = self.video_frame_counts();
                self.presented_video_frames = total.saturating_sub(dropped);
                self.dropped_video_frames = dropped;
                self.corrupted_video_frames = self.corrupted_video_frames.saturating_add(1);
                self.close_session();
                return Err(makepad_web_types::media::MediaDecodeError::DecodeFailed("video picture could not be displayed".into()));
            }
            return match session.take_error() { Some(err) => Err(err), None => Ok(()) };
        }
        let mut polled = Vec::new();
        session.poll_video_frames(&mut polled)?;
        for frame in polled {
            if self.seeking && frame.pts_ns.saturating_add(frame.duration_ns.max(1)) <= sample_ns { continue; }
            let pos = self.decoded_queue.partition_point(|f| f.pts_ns <= frame.pts_ns);
            self.decoded_queue.insert(pos, frame);
        }
        Ok(())
    }
}

fn presentation(stamp: VideoFrameStamp, frame: &VideoFrameSurface, now: u64) -> VideoPresentedMeta {
    let (width, height) = frame.display_size();
    VideoPresentedMeta {
        stamp, presented_host_ns: now, expected_display_host_ns: now, media_time_ns: frame.pts_ns, width, height,
        presented_frames: 0, skipped_frames: 0, processing_ns: None, rtp: None,
    }
}

/// Transfer the presenting end with the first picture. Thereafter the compositor owns the
/// queue and only reports pictures it accepted, including those shown across a long page turn.
fn step_surface(h: &mut WebHost, node: NodeId, player: &mut MediaPlayerState, events: &mut Events, render: bool, now_ns: u64) -> bool {
    let page_position = player.wall_time_ns(now_ns);
    let Some(surface) = &mut player.surface else { return false };
    surface.resolve_offer();
    let handle = player.video_handle;
    if matches!(surface.presenter, VideoPresenter::Starting(_)) {
        if let VideoPresenter::Starting(mut source) = std::mem::replace(&mut surface.presenter, VideoPresenter::Compositor) {
            let Some((stamp, frame)) = source.preview() else {
                surface.presenter = VideoPresenter::Starting(source);
                return false;
            };
            let (schedule, presenter) = VideoSourceHandoff::offer(source, presentation(stamp, &frame, 0), h.config.wake.clone());
            surface.presenter = presenter;
            (player.video_width, player.video_height) = frame.display_size();
            update_video_picture(h, node, Some(handle), frame.display_size());
            events.push(RuntimeEvent::Resource(ResourceOp::PutVideoFrame { handle, frame: Arc::unwrap_or_clone(frame), schedule }));
        }
    } else if let VideoPresenter::Page(source) = &mut surface.presenter {
        if render || player.seeking || player.video_eos_sent || (player.paused && surface.control.displayed_picture().is_none()) {
            let now = host_now_ns();
            // A software presenter advances on document turns. Sample the queue at
            // the element's position even when the document clock was suspended or
            // advanced independently. Audio and presentation records stay on host time.
            let due = surface.clock.host_time_ns(page_position, None).unwrap_or(now);
            if let Some((stamp, frame)) = source.take_due(due, None) {
                source.presented(presentation(stamp, &frame, now));
                events.push(RuntimeEvent::Resource(ResourceOp::PutVideoFrame {
                    handle, frame: Arc::unwrap_or_clone(frame), schedule: VideoSourceHandoff::default(),
                }));
            }
        }
    }
    // Only the Picture-in-Picture API borrows a page-owned picture. The display owns
    // the current frame otherwise, and a canvas read takes its own temporary reference.
    let pip = h.media_playback.yt.pip_active(node);
    if !pip {
        player.current_frame = None;
    } else if player.current_frame.is_none() {
        player.current_frame = surface.control.displayed_picture().map(Arc::unwrap_or_clone);
    }
    let waiting = pip || !player.has_ever_presented || player.seeking || !player.vfc_callbacks.is_empty();
    let presented = surface.control.counts().presented;
    if !waiting && presented <= surface.received { return false; }
    let Some(meta) = surface.control.presented_after(surface.received) else {
        // A final acknowledgment racing a seek may belong to the retired epoch.
        surface.received = surface.received.max(presented);
        return false;
    };
    surface.received = meta.presented_frames;
    if matches!(surface.presenter, VideoPresenter::Offered(_)) { surface.presenter = VideoPresenter::Compositor; }
    player.has_ever_presented = true;
    if (meta.width, meta.height) != (player.video_width, player.video_height) {
        (player.video_width, player.video_height) = (meta.width, meta.height);
        update_video_picture(h, node, Some(handle), (meta.width, meta.height));
    }
    if pip {
        player.current_frame = surface.control.displayed_picture().map(Arc::unwrap_or_clone);
        let _ = surface.control.presented_after(surface.received);
    }
    if !player.seeking && meta.media_time_ns > player.current_time_ns { player.advance_playback(meta.media_time_ns); }

    // A callback registered since this frame was shown belongs to a later presentation.
    let callbacks = &mut player.vfc_callbacks.0;
    let due = callbacks.partition_point(|(after, _)| *after < meta.presented_frames);
    if due != 0 {
        let host_ns = host_now_ns();
        let now_ms = h.clock.now();
        let page_ms = |time: u64| {
            let delta = (i128::from(time) - i128::from(host_ns)) as f64 / 1e6;
            ((now_ms + delta).max(0.0) * 8.0).floor() / 8.0
        };
        let timing = VideoFrameTiming {
            presentation_ms: page_ms(meta.presented_host_ns), expected_display_ms: page_ms(meta.expected_display_host_ns),
            media_time: meta.media_time_ns as f64 / 1e9, width: meta.width, height: meta.height,
            presented_frames: meta.presented_frames.min(u64::from(u32::MAX)) as u32, rtp: meta.rtp.map(|rtp| rtp.rtp_timestamp),
        };
        h.media_playback.pending_vfcs.extend(callbacks.drain(..due).map(|(_, callback)| DueVideoFrameCallback { node, callback, timing }));
    }
    true
}

impl PageSession {
    /// Script and layout may take several picture intervals. Sample once more
    /// just before delivery, without dispatching callbacks or changing layout.
    pub(crate) fn present_pending_video(&mut self, events: &mut Events) {
        let h = &mut self.host;
        if self.pending.is_some() {
            h.media_playback.pending_video.clear();
            return;
        }
        while let Some(pending) = h.media_playback.pending_video.pop() {
            let node = pending.node;
            let now_ns = clock_now_ns(h);
            let Some(player) = h.media_playback.players.get_mut(&node) else { continue };
            if player.paused || player.seeking || player.ended || player.stalled
                || !player.vfc_callbacks.is_empty()
                || player.current_frame.as_ref().map(|f| f.frame_id) != Some(pending.previous_frame_id)
            {
                continue;
            }
            let audio = if pending.has_audio { player.audio_snapshot() } else { None };
            let time = player.playback_time(now_ns, audio);
            player.advance_playback(pending.buffered_end.map_or(time, |end| time.min(end)).max(player.current_time_ns));
            // Only drain again if the page outlasted the decoded lead.
            if player.decoded_queue.back().is_none_or(|f| f.pts_ns.saturating_add(f.duration_ns) <= player.current_time_ns) {
                if let Err(err) = player.poll_pictures(player.current_time_ns) {
                    set_media_error(h, node, 3, &err.to_string());
                    continue;
                }
            }
            let Some(index) = player.picture_due() else { continue };
            if player.local_display_delay().is_some() && player.displayed_picture()
                .is_some_and(|shown| shown.frame_id == player.decoded_queue[index].frame_id)
            {
                continue;
            }
            if player.decoded_queue[index].display_size() != (player.video_width, player.video_height) { continue; }
            let frame = player.take_picture(index).unwrap();
            let mut player = h.media_playback.players.remove(&node).unwrap();
            let now_ms = h.clock.coarsened_now();
            present_video_frame(h, node, &mut player, frame, now_ms, Some(pending), events);
            h.media_playback.players.insert(node, player);
        }
    }
}

pub(super) fn step_one_player(h: &mut WebHost, node: NodeId, events: &mut Events, render_opportunity: bool) {
    let (now_ns, now_ms, is_loop) = (clock_now_ns(h), h.clock.coarsened_now(), h.page.dom.has_attr(node, "loop"));
    let Some(mut player) = h.media_playback.players.remove(&node) else { return };
    if player.ready_state != HAVE_NOTHING { player.script_time = None; }
    if player.error.is_some() || media_stream_player::step_media_stream_player(h, node, &mut player, events) { h.media_playback.players.insert(node, player); return; }

    let hidden = !h.media_playback.yt.video_visible(node);
    if hidden != player.video_suspended {
        // On return the last DAC sample can be ahead of the page's last
        // timeupdate. Choose the new random access point from that sample.
        player.retire_schedule();
        if hidden {
            player.decoded_queue.clear();
            if player.surface.is_some() { player.current_frame = None; }
        }
    }
    let (has_video, has_audio, is_ended, buf_end, sample_ns) = {
        let ms_opt = player.attached_ms
            .and_then(|id| h.media_playback.media_sources.get_mut(&id).map(|m| &mut m.state))
            .or(player.progressive_ms.as_mut());
        let Some(ms) = ms_opt else { h.media_playback.players.insert(node, player); return; };
        if let Some(d) = ms.duration_ns { player.duration_ns = Some(d); }
        let is_ended = ms.ready_state == MediaSourceReadyState::Ended;
        let ranges = ms.buffered_intersection();
        let mut sample_ns = if player.seeking { seek_sample_ns(player.current_time_ns, player.duration_ns) } else { player.current_time_ns };
        // A seek to the duration of an ended stream previews its last buffered
        // instant, which may fall short of the duration.
        if let Some(&(_, end)) = ranges.last().filter(|_| is_ended && player.seeking && player.duration_ns == Some(player.current_time_ns)) {
            sample_ns = sample_ns.min(end - 1);
        }
        // Past the last picture of an ended stream, that picture is the one to show.
        if let Some(end) = ms.video_end_ns().filter(|_| is_ended && player.seeking) {
            sample_ns = sample_ns.min(end - 1);
        }
        let buf_end = buffered_end_at(&ranges, sample_ns, player.seeking)
            .or_else(|| if is_ended && !player.seeking { ranges.last().map(|&(_, e)| e) } else { None });
        let gap_start = (!is_ended && ranges.last().is_some_and(|&(_, end)| Some(end) != buf_end))
            .then_some(buf_end.unwrap_or(sample_ns));
        // A remove or splice may withdraw the target while its first picture
        // is in flight. Retire that generation once and await fresh preroll.
        let lost_target = player.seeking && !player.needs_seek_preroll && buf_end.is_none();
        let flush = std::mem::take(&mut player.pending_seek_flush) || lost_target;
        if flush {
            player.seek_generation = player.seek_generation.saturating_add(1);
            player.needs_seek_preroll = true;
            (player.video_eos_sent, player.audio_eos_sent) = (false, false);
            player.decoded_queue.clear();
        }
        if let Some(session) = &mut player.session {
            let restart = player.surface.is_some() && (flush || player.video_suspended != hidden);
            if restart || (!player.surface_requested && ms.has_video()) {
                let config_gen = ms.source_buffers.iter().find_map(|sb| sb.video_track.as_ref().map(|(_, v)| {
                    if v.active_config_gen == 0 { v.current_config_gen } else { v.active_config_gen }
                }));
                let playback = VideoFrameStamp {
                    placement_id: player.video_handle.0, load_gen: player.load_gen, seek_gen: player.seek_generation,
                    config_gen: config_gen.unwrap_or(0), presentation_id: 0,
                };
                let clock = SinkClockMode::Held { media_ns: sample_ns };
                let has_audio = ms.has_audio() && session.audio_clock().is_some();
                if let Some(surface) = &mut player.surface {
                    // A replay can start after the previous audio track drained.
                    surface.has_audio = has_audio;
                    surface.clock = clock;
                    surface.control.start(playback, clock);
                    surface.received = surface.control.counts().presented;
                } else {
                    player.surface_requested = true;
                    player.surface = session.video_surface(playback, clock).map(|ends| SurfacePlayback {
                        presenter: VideoPresenter::Starting(ends.source), control: ends.control, clock,
                        has_audio, received: 0,
                    });
                }
            }
            if let Some(surface) = &mut player.surface {
                if hidden && (restart || matches!(&surface.presenter, VideoPresenter::Offered(rx) if !rx.is_empty())) {
                    // A software client leaves the source here. Observe the new
                    // epoch now so the queue need not wait for a visible turn.
                    surface.resolve_offer();
                    if let VideoPresenter::Starting(source) | VideoPresenter::Page(source) = &mut surface.presenter {
                        let _ = source.next_due_ns(host_now_ns(), None);
                    }
                }
                // A seek can preview the first picture of the selected range,
                // even if the buffer arrived after the decoder was flushed.
                // Reference pictures past a gap must wait at the display.
                let end = if player.seeking { Some(buf_end.unwrap_or(sample_ns)) } else { gap_start };
                surface.control.set_buffered_end_ns(end);
            }
            if flush { session.flush(player.seek_generation, sample_ns); }
        }
        if player.needs_seek_preroll && buf_end.is_some() {
            ms.seek_all(sample_ns);
            player.needs_seek_preroll = false;
        }
        // The audio clock runs through a visibility change. Restart only
        // the video decoder at the random access point covering that clock.
        if player.video_suspended && !hidden && !player.needs_seek_preroll {
            for sb in &mut ms.source_buffers {
                if let Some((_, video)) = &mut sb.video_track {
                    video.seek_to(sample_ns);
                    video.active_config_gen = 0;
                    player.video_eos_sent = false;
                }
            }
        }
        player.video_suspended = hidden;
        if (player.seeking && buf_end.is_none())
            || (!hidden && (player.seeking || player.stalled) && ms.awaiting_seek_keyframe())
        {
            if player.seeking && player.wait_for_seek_data(HAVE_METADATA) {
                h.media_playback.pending_node_events.extend([(node, "timeupdate"), (node, "waiting")]);
            }
            // An exhausted cursor here means missing preroll, not decoder EOS.
            h.media_playback.players.insert(node, player);
            return;
        }
        if let Some(session) = player.session.as_deref_mut().filter(|_| !player.needs_seek_preroll) {
            // Sink workers admit the streams independently. Prime audio on a
            // playing seek while its first picture waits for the display. A
            // paused mixer or a polling host still needs the picture first.
            let feed_audio = !ms.has_video() || (!player.paused && (!player.seeking || player.surface.is_some()));
            // A paused preview holds its picture. During playback bound the
            // decoded lead in media time, leaving compressed data in MSE.
            let feed_video = if player.seeking || !player.has_ever_presented {
                true
            } else if player.ended {
                false
            } else if let Some(surface) = &mut player.surface {
                match surface.control.queued_end_ns() {
                    // A seek completed while hidden may still need its paused picture.
                    None => true,
                    Some(_) if player.paused => false,
                    Some(end) => {
                        // Script may have outlasted the entire decoded lead. Refill
                        // now, before the next timeupdate would be due.
                        let mut position = player.current_time_ns;
                        if surface.control.counts().presented != surface.received {
                            if let Some(frame) = surface.control.displayed_picture() { position = position.max(frame.pts_ns); }
                        }
                        end.saturating_sub(position) < REBUFFER_THRESHOLD_NS
                    }
                }
            } else {
                !player.paused && player.decoded_queue.back().is_none_or(|f| f.pts_ns < player.current_time_ns.saturating_add(REBUFFER_THRESHOLD_NS))
            };
            let playing = player.surface.is_some() && !player.paused && !player.seeking && !player.ended;
            let feed = crate::mse_engine::DecoderFeed {
                video: feed_video && !hidden, audio: feed_audio,
                buffered_end: if is_ended { None } else { buf_end.or(gap_start) },
                read_video_until: buf_end.filter(|_| playing && !hidden),
                read_audio_until: buf_end.filter(|_| playing && feed_audio),
            };
            if let Err(msg) = ms.feed_decoder(session, feed, &mut player.video_eos_sent, &mut player.audio_eos_sent) {
                h.media_playback.players.insert(node, player);
                set_media_error(h, node, 3, &msg);
                return;
            }
        }
        (ms.has_video(), ms.has_audio(), is_ended, buf_end, sample_ns)
    };

    if let Err(err) = player.poll_pictures(sample_ns) {
        h.media_playback.players.insert(node, player);
        set_media_error(h, node, 3, &err.to_string());
        return;
    }

    if hidden { player.decoded_queue.clear(); }
    let presented = !hidden && player.surface.is_some() && step_surface(h, node, &mut player, events, render_opportunity, now_ns);

    // Coded frames can supply MSE's current position before video preroll
    // completes. Wait for a picture before canplay or starting the clock.
    let pictureless = hidden || !has_video || player.session.is_none();
    let picture_ready = presented || !player.decoded_queue.is_empty();
    let already_shown = player.current_frame.is_some() || (player.surface.is_some() && player.has_ever_presented);
    let ready = (pictureless && buf_end.is_some()) || picture_ready || (!player.seeking && already_shown);
    let coded = !player.seeking && (player.attached_ms.is_some() || player.worker_source.is_some())
        && buf_end.is_some_and(|end| sample_ns < end);
    if player.ready_state == HAVE_METADATA && (ready || coded) {
        player.ready_state = HAVE_CURRENT_DATA;
        if !player.fired_loadeddata {
            player.fired_loadeddata = true;
            h.media_playback.pending_node_events.push_back((node, "loadeddata"));
        }
    }
    let lead = buf_end.map(|end| end.saturating_sub(player.current_time_ns));
    // A stalled element waits for a refill worth playing before it resumes.
    let resume_lead = |least: i64| if player.stalled { REBUFFER_THRESHOLD_NS } else { least };
    let future_data = is_ended || lead.is_some_and(|lead| lead >= resume_lead(FUTURE_DATA_NS));
    let enough_data = is_ended || lead.is_some_and(|lead| lead > resume_lead(ENOUGH_DATA_NS));
    if player.seeking && !enough_data {
        // The old position's lead says nothing about the new one. A seek
        // can finish on the last picture without restarting either clock.
        player.ready_state = player.ready_state.min(HAVE_FUTURE_DATA);
        if !future_data && player.wait_for_seek_data(HAVE_CURRENT_DATA) {
            h.media_playback.pending_node_events.extend([(node, "timeupdate"), (node, "waiting")]);
        }
    }
    if player.ready_state == HAVE_CURRENT_DATA && ready && future_data {
        (player.stalled, player.ready_state) = (false, HAVE_FUTURE_DATA);
        h.media_playback.pending_node_events.push_back((node, "canplay"));
        if !player.paused && !player.seeking {
            (player.anchor_pts_ns, player.anchor_wall_ns) = (player.current_time_ns, now_ns);
            sync_session_playback_state(&mut player);
            if !player.fired_playing { player.fired_playing = true; h.media_playback.pending_node_events.push_back((node, "playing")); }
            for cap in player.play_promises.drain(..) { h.media_playback.pending_media_settles.push((cap, None)); }
        }
    }
    if player.ready_state == HAVE_FUTURE_DATA && enough_data {
        player.ready_state = HAVE_ENOUGH_DATA;
        h.media_playback.pending_node_events.push_back((node, "canplaythrough"));
    }
    if player.ready_state == HAVE_ENOUGH_DATA && player.paused && !player.ended && !player.autoplay_blocked
        && h.page.dom.has_attr(node, "autoplay")
        && crate::media_youtube_apis::media_autoplay_allowed(h, h.owner_document(node))
    {
        (player.paused, player.autoplay_blocked, player.fired_playing) = (false, true, true);
        (player.anchor_pts_ns, player.anchor_wall_ns) = (player.current_time_ns, now_ns);
        sync_session_playback_state(&mut player);
        h.media_playback.pending_node_events.extend([(node, "play"), (node, "playing")]);
    }

    if player.seeking {
        let ready = if pictureless { buf_end.is_some() } else { picture_ready };
        if ready {
            if let Some(frame) = player.take_picture(0) { present_video_frame(h, node, &mut player, frame, now_ms, None, events); }
            (player.seeking, player.anchor_pts_ns, player.anchor_wall_ns, player.last_audio_pts_ns) = (false, player.current_time_ns, now_ns, None);
            sync_session_playback_state(&mut player);
            h.media_playback.pending_node_events.push_back((node, "timeupdate"));
            h.media_playback.pending_node_events.push_back((node, "seeked"));
            if !player.paused && player.ready_state >= HAVE_FUTURE_DATA {
                if !player.fired_playing { player.fired_playing = true; h.media_playback.pending_node_events.push_back((node, "playing")); }
                for cap in player.play_promises.drain(..) { h.media_playback.pending_media_settles.push((cap, None)); }
            }
        }
        h.media_playback.players.insert(node, player);
        return;
    }

    if player.surface.is_none() && player.paused && !player.has_ever_presented {
        if let Some(frame) = player.take_picture(0) { present_video_frame(h, node, &mut player, frame, now_ms, None, events); }
    }

    let audio_snap = if has_audio { player.audio_snapshot() } else { None };
    if !player.paused && !player.ended && player.ready_state >= HAVE_FUTURE_DATA {
        if !player.stalled {
            let mut time = player.playback_time(now_ns, audio_snap);
            if is_ended {
                // A slow decoder can still be draining when the clock reaches the end.
                if let Some(end) = player.duration_ns { time = time.min(end); }
            } else if buf_end.is_none_or(|end| time > end) {
                time = buf_end.unwrap_or(player.current_time_ns);
                (player.anchor_pts_ns, player.anchor_wall_ns) = (time, now_ns);
                (player.stalled, player.fired_playing, player.ready_state) = (true, false, HAVE_CURRENT_DATA);
                sync_session_playback_state(&mut player);
                if buf_end.is_none() {
                    // The playing range was evicted. Resume from fresh
                    // preroll at the frozen position once it is buffered.
                    player.decoded_queue.clear();
                    player.pending_seek_flush = true;
                }
                h.media_playback.pending_node_events.push_back((node, "waiting"));
            }
            player.advance_playback(time);
        }

        let rate = player.clock_rate();
        if let Some(surface) = &mut player.surface {
            // An audio track can finish before the video. Advance the tail on the host clock.
            surface.has_audio = audio_snap.is_some_and(|s| !s.drained_eos);
            if !hidden { surface.sync_clock(!player.stalled, rate, player.current_time_ns); }
        } else {
            let due = player.picture_due();
            // A background video must be able to finish even without another
            // display opportunity. Leave its terminal picture as the poster.
            let final_picture = player.video_eos_sent && player.decoded_queue.len() == due.unwrap_or(0) + 1
                && player.session.as_ref().is_some_and(|s| s.video_eos_reached());
            // Only steady playback can move to the end of the turn. The first
            // picture, resizes and video callbacks must run before animation JS.
            let defer = !player.video_suspended && render_opportunity && has_video && !player.stalled && !final_picture
                && player.vfc_callbacks.is_empty()
                && player.decoded_queue.get(due.unwrap_or(0)).is_none_or(|f| f.display_size() == (player.video_width, player.video_height));
            if let Some(previous) = player.current_frame.as_ref().filter(|_| defer) {
                h.media_playback.pending_video.push(PendingVideoFrame {
                    node, previous_frame_id: previous.frame_id, has_audio,
                    buffered_end: if is_ended { player.duration_ns } else { buf_end },
                });
            } else if let Some(index) = due.filter(|_| render_opportunity || final_picture) {
                if let Some(frame) = player.take_picture(index) {
                    present_video_frame(h, node, &mut player, frame, now_ms, None, events);
                }
            }
        }

        let dur_cap = player.duration_ns.filter(|&d| d > 0 && d != i64::MAX);
        // Pictures can still be coming out of a decoder that was told of the end.
        let drained = hidden || if let Some(surface) = &player.surface {
            player.video_eos_sent && surface.control.ended()
        } else {
            !player.video_eos_sent || player.session.as_ref().is_none_or(|s| s.video_eos_reached())
        };
        let video_done = !has_video || (player.decoded_queue.is_empty() && drained);
        let video_eos = !has_video || (player.video_eos_sent && video_done);
        let at_end = dur_cap.is_some_and(|d| player.current_time_ns >= d);
        let audio_eos = !has_audio || audio_snap.is_some_and(|s| s.drained_eos) || (player.audio_eos_sent && at_end);
        let audio_played = player.surface.is_none() || audio_snap.is_none_or(|s| s.drained_eos);
        let finished = is_ended && audio_played && ((at_end && video_done) || ((has_video || has_audio) && video_eos && audio_eos));
        // A periodic update and the final one can fall on the same playback step.
        let periodic = !player.stalled && now_ns.saturating_sub(player.last_timeupdate_wall_ns) >= TIMEUPDATE_INTERVAL_NS;
        if periodic || (finished && !is_loop) {
            player.last_timeupdate_wall_ns = now_ns;
            h.media_playback.pending_node_events.push_back((node, "timeupdate"));
        }
        if finished {
            if is_loop { h.media_playback.players.insert(node, player); seek_media(h, node, 0.0); return; }
            if let Some(d) = dur_cap { player.current_time_ns = d; }
            (player.ended, player.paused, player.fired_playing) = (true, true, false);
            sync_session_playback_state(&mut player);
            h.media_playback.pending_node_events.push_back((node, "pause"));
            h.media_playback.pending_node_events.push_back((node, "ended"));
        }
    }
    h.media_playback.players.insert(node, player);
}

pub(super) fn present_video_frame(h: &mut WebHost, node: NodeId, player: &mut MediaPlayerState, frame: VideoFrameSurface, now_ms: f64, pending: Option<PendingVideoFrame>, events: &mut Events) {
    let ((w, ht), first, media_time) = (frame.display_size(), !player.has_ever_presented, frame.pts_ns as f64 / 1e9);
    player.has_ever_presented = true;
    player.presented_video_frames = player.presented_video_frames.saturating_add(1);
    if first || (w, ht) != (player.video_width, player.video_height) {
        (player.video_width, player.video_height) = (w, ht);
        update_video_picture(h, node, Some(player.video_handle), (w, ht));
    }
    player.current_frame = Some(frame.clone());
    let schedule = pending.map(|p| {
        let audio = player.session.as_ref().filter(|_| p.has_audio).and_then(|session| session.playback_clock());
        let lead = player.schedule_pictures(&frame, std::time::Instant::now(), p.buffered_end, audio);
        let playback = VideoFrameStamp {
            placement_id: player.video_handle.0, load_gen: player.load_gen, seek_gen: player.seek_generation,
            ..VideoFrameStamp::default()
        };
        VideoSourceHandoff::lead(lead, playback)
    }).unwrap_or_default();
    events.push(RuntimeEvent::Resource(ResourceOp::PutVideoFrame { handle: player.video_handle, frame, schedule }));
    let timing = h.media_playback.display.timing(now_ms, media_time, (w, ht), player.presented_video_frames, None);
    for (_, callback) in std::mem::take(&mut player.vfc_callbacks) { h.media_playback.pending_vfcs.push(DueVideoFrameCallback { node, callback, timing }); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_codecs::ContainerKind;
    use crate::mse_engine::{SourceBufferState, TrackBuffer};
    use crate::timers::PageClock;
    use makepad_web_types::media::{VideoColorSpace, VideoFrameBacking, VideoPixelLayout};
    use makepad_web_types::{FixedTextMeasurer, FontMetrics, FontSpec, PageCommand, PageEvent, TextMeasurer};

    struct SlowLayout {
        clock: PageClock,
        delay: Duration,
    }

    /// Records where the last flush aimed the decoder.
    struct FlushTarget(Arc<std::sync::atomic::AtomicI64>);

    impl MediaDecoderSession for FlushTarget {
        fn configure_video(&mut self, _: makepad_web_types::media::VideoCodecConfig, _: u32) -> Result<(), makepad_web_types::media::MediaDecodeError> { Ok(()) }
        fn configure_audio(&mut self, _: makepad_web_types::media::AudioCodecConfig, _: u32) -> Result<(), makepad_web_types::media::MediaDecodeError> { Ok(()) }
        fn wants_video_input(&self) -> bool { false }
        fn wants_audio_input(&self) -> bool { false }
        fn push_video(&mut self, _: makepad_web_types::media::EncodedVideoPacket) -> Result<(), makepad_web_types::media::MediaDecodeError> { Ok(()) }
        fn push_audio(&mut self, _: makepad_web_types::media::EncodedAudioPacket) -> Result<(), makepad_web_types::media::MediaDecodeError> { Ok(()) }
        fn end_video_input(&mut self) {}
        fn end_audio_input(&mut self) {}
        fn flush(&mut self, _: u64, target_pts_ns: i64) { self.0.store(target_pts_ns, std::sync::atomic::Ordering::Relaxed); }
        fn set_playback_state(&mut self, _: bool, _: f32, _: bool, _: f64) {}
        fn poll_video_frames(&mut self, _: &mut Vec<VideoFrameSurface>) -> Result<(), makepad_web_types::media::MediaDecodeError> { Ok(()) }
        fn audio_clock(&self) -> Option<AudioClockSnapshot> { None }
        fn video_eos_reached(&self) -> bool { false }
        fn close(&mut self) {}
    }

    #[test]
    fn software_presentation_tracks_the_document_position_on_the_sink_clock() {
        struct Source(Arc<std::sync::atomic::AtomicU64>);
        impl VideoSurfaceSource for Source {
            fn take_due(&mut self, now: u64, _: Option<AudioClockSnapshot>) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)> {
                self.0.store(now, std::sync::atomic::Ordering::Relaxed);
                None
            }
            fn presented(&mut self, _: VideoPresentedMeta) {}
        }
        struct Control;
        impl VideoSurfaceControl for Control {
            fn start(&mut self, _: VideoFrameStamp, _: SinkClockMode) {}
            fn set_clock(&mut self, _: SinkClockMode) {}
            fn presented_after(&mut self, _: u64) -> Option<VideoPresentedMeta> { None }
        }

        let mut page = PageSession::new(Size::new(640., 360.), RuntimeConfig::default());
        let h = &mut page.host;
        let node = h.page.dom.create_element(Namespace::Html, "video");
        let mut player = MediaPlayerState::new(VideoHandle(1), false);
        (player.paused, player.playback_rate, player.anchor_wall_ns, player.anchor_pts_ns) = (false, 1.5, 2_000_000_000, 7_000_000_000);
        let sample = Arc::new(std::sync::atomic::AtomicU64::default());
        player.surface = Some(SurfacePlayback {
            presenter: VideoPresenter::Page(Box::new(Source(sample.clone()))), control: Box::new(Control),
            clock: SinkClockMode::Host { media_ns: 7_000_000_000, host_ns: 500_000_000, rate: 1.5 },
            has_audio: false, received: 0,
        });
        step_surface(h, node, &mut player, &mut Vec::new(), true, 2_400_000_000);
        assert_eq!(sample.load(std::sync::atomic::Ordering::Relaxed), 900_000_000);
    }

    #[test]
    fn playback_does_not_end_while_the_decoder_holds_pictures() {
        let mut page = PageSession::new(Size::new(640., 360.), RuntimeConfig::default());
        let h = &mut page.host;
        let node = h.page.dom.create_element(Namespace::Html, "video");
        let mut ms = MediaSourceState::new(1, 0, 0);
        (ms.ready_state, ms.duration_ns) = (MediaSourceReadyState::Ended, Some(1_000));
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 0, 0);
        let mut track = TrackBuffer::new(0);
        track.buffered.push((0, 1_000));
        sb.video_track = Some((1, track));
        sb.init_received = true;
        ms.source_buffers.push(sb);
        let p = ensure_player(h, node);
        (p.progressive_ms, p.ready_state, p.paused, p.current_time_ns) = (Some(ms), HAVE_ENOUGH_DATA, false, 1_000);
        // This session never reports the end of its pictures.
        p.session = Some(Box::new(FlushTarget(Arc::default())));
        p.video_eos_sent = true;
        h.clock.advance(Duration::from_secs(1));
        step_one_player(h, node, &mut Vec::new(), false);
        assert!(!h.media_playback.players[&node].ended);
        assert_eq!(h.media_playback.players[&node].current_time_ns, 1_000);
        h.media_playback.pending_node_events.clear();
        ensure_player(h, node).session = None;
        h.clock.advance(Duration::from_secs(1));
        step_one_player(h, node, &mut Vec::new(), false);
        assert_eq!(h.media_playback.pending_node_events, [(node, "timeupdate"), (node, "pause"), (node, "ended")]);
    }

    #[test]
    fn a_seek_past_the_video_of_an_ended_stream_aims_at_its_last_picture() {
        let mut page = PageSession::new(Size::new(640., 360.), RuntimeConfig::default());
        let h = &mut page.host;
        let node = h.page.dom.create_element(Namespace::Html, "video");
        let mut ms = MediaSourceState::new(1, 0, 0);
        ms.ready_state = MediaSourceReadyState::Open;
        ms.duration_ns = Some(2_000_000_000);
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 0, 0);
        for (slot, id, end) in [(&mut sb.video_track, 1, 1_500_000_000), (&mut sb.audio_track, 2, 2_000_000_000)] {
            let mut track = TrackBuffer::new(0);
            track.buffered.push((0, end));
            *slot = Some((id, track));
        }
        sb.init_received = true;
        ms.source_buffers.push(sb);
        let target = Arc::new(std::sync::atomic::AtomicI64::new(-1));
        let p = ensure_player(h, node);
        (p.progressive_ms, p.ready_state, p.duration_ns) = (Some(ms), HAVE_METADATA, Some(2_000_000_000));
        p.session = Some(Box::new(FlushTarget(target.clone())));
        (p.seeking, p.current_time_ns, p.needs_seek_preroll, p.pending_seek_flush) = (true, 2_000_000_000, true, true);
        let mut events = Vec::new();
        // While the stream is open nothing covers the target.
        step_one_player(h, node, &mut events, false);
        assert_eq!(target.load(std::sync::atomic::Ordering::Relaxed), 1_999_999_999);
        h.media_playback.players.get_mut(&node).unwrap().progressive_ms.as_mut().unwrap().ready_state = MediaSourceReadyState::Ended;
        h.media_playback.players.get_mut(&node).unwrap().retarget_seek();
        step_one_player(h, node, &mut events, false);
        assert_eq!(target.load(std::sync::atomic::Ordering::Relaxed), 1_499_999_999);
    }

    fn shown_pts(events: &[RuntimeEvent]) -> Vec<i64> {
        events.iter().filter_map(|ev| match ev {
            RuntimeEvent::Resource(ResourceOp::PutVideoFrame { frame, .. }) => Some(frame.pts_ns),
            _ => None,
        }).collect()
    }

    impl TextMeasurer for SlowLayout {
        fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
            FixedTextMeasurer.font_metrics(font)
        }

        fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
            if !self.delay.is_zero() {
                self.clock.advance(std::mem::take(&mut self.delay));
            }
            FixedTextMeasurer.measure_width(font, text)
        }
    }

    #[test]
    fn distant_seek_waits_for_both_tracks_and_can_be_superseded() {
        use crate::mse_engine::CodedFrame;
        const SEC: i64 = 1_000_000_000;
        let mut page = PageSession::new(Size::new(640., 360.), RuntimeConfig::default());
        let h = &mut page.host;
        let node = h.page.dom.create_element(Namespace::Html, "video");
        let mut ms = MediaSourceState::new(1, 0, 0);
        ms.ready_state = MediaSourceReadyState::Open;
        ms.change_duration(634.601).unwrap();
        let append = |track: &mut TrackBuffer, start, end| {
            let frame = CodedFrame {
                dts_ns: start, pts_ns: start, duration_ns: end - start, discard_padding_ns: 0,
                is_keyframe: true, config_gen: 1, bytes: vec![0],
            };
            track.append_frames(vec![frame], 0, 0, i64::MAX, start).unwrap();
        };
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 0, 0);
        sb.init_received = true;
        for (slot, end) in [(&mut sb.video_track, 59_981_000_001), (&mut sb.audio_track, 62_199_999_999)] {
            let mut track = TrackBuffer::new(100);
            append(&mut track, 0, end);
            *slot = Some((1, track));
        }
        ms.source_buffers.push(sb);
        let p = ensure_player(h, node);
        p.progressive_ms = Some(ms);
        (p.paused, p.fired_playing, p.ready_state) = (false, true, HAVE_ENOUGH_DATA);
        let step = |h: &mut WebHost| step_one_player(h, node, &mut Vec::new(), false);
        let far = 190.477009556;
        seek_media(h, node, far);
        step(h);
        h.clock.advance(Duration::from_secs(9));
        step(h);
        let p = &h.media_playback.players[&node];
        assert_eq!((p.current_time(), p.ready_state, p.seek_generation), (far, HAVE_METADATA, 1));
        assert!(p.seeking && p.needs_seek_preroll && !p.pending_seek_flush);
        assert_eq!(h.media_playback.pending_node_events, [(node, "seeking"), (node, "timeupdate"), (node, "waiting")]);

        seek_media(h, node, 15.0);
        step(h);
        let p = &h.media_playback.players[&node];
        assert_eq!((p.current_time(), p.seeking, p.ready_state), (15.0, false, HAVE_ENOUGH_DATA));
        seek_media(h, node, 393.438);
        step(h);
        let sb = &mut ensure_player(h, node).progressive_ms.as_mut().unwrap().source_buffers[0];
        append(&mut sb.video_track.as_mut().unwrap().1, 390 * SEC, 395 * SEC);
        step(h);
        assert!(h.media_playback.players[&node].seeking);
        let sb = &mut ensure_player(h, node).progressive_ms.as_mut().unwrap().source_buffers[0];
        append(&mut sb.audio_track.as_mut().unwrap().1, 392 * SEC, 396 * SEC);
        step(h);
        let p = &h.media_playback.players[&node];
        assert_eq!((p.current_time(), p.seeking, p.ready_state, p.seek_generation), (393.438, false, HAVE_ENOUGH_DATA, 3));
        h.clock.advance(Duration::from_millis(100));
        step(h);
        assert_eq!(h.media_playback.players[&node].current_time_ns, 393_538_000_000);
    }

    #[test]
    fn unbuffered_gap_freezes_playback_and_waits_once_until_refilled() {
        let mut page = PageSession::new(Size::new(640., 360.), RuntimeConfig::default());
        let h = &mut page.host;
        let node = h.page.dom.create_element(Namespace::Html, "audio");
        let mut ms = MediaSourceState::new(1, 0, 0);
        ms.ready_state = MediaSourceReadyState::Open;
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 0, 0);
        let mut track = TrackBuffer::new(0);
        track.buffered.extend([(0, 500_000_000), (2_000_000_000, 3_000_000_000)]);
        sb.audio_track = Some((1, track));
        sb.init_received = true;
        ms.source_buffers.push(sb);
        h.clock.advance(Duration::ZERO);
        let now = clock_now_ns(h);
        let p = ensure_player(h, node);
        p.progressive_ms = Some(ms);
        (p.paused, p.fired_playing, p.ready_state) = (false, true, HAVE_ENOUGH_DATA);
        (p.current_time_ns, p.anchor_pts_ns, p.anchor_wall_ns) = (1_000_000_000, 1_000_000_000, now);
        let mut events = Vec::new();
        for _ in 0..2 {
            h.clock.advance(Duration::from_secs(1));
            step_one_player(h, node, &mut events, false);
            let p = &h.media_playback.players[&node];
            assert!(p.stalled && p.ready_state == HAVE_CURRENT_DATA);
            assert_eq!(p.current_time_ns, 1_000_000_000);
        }
        assert_eq!(h.media_playback.pending_node_events, [(node, "waiting")]);
        let p = ensure_player(h, node);
        let sb = &mut p.progressive_ms.as_mut().unwrap().source_buffers[0];
        sb.audio_track.as_mut().unwrap().1.buffered = vec![(0, 3_000_000_000)];
        step_one_player(h, node, &mut events, false);
        let p = &h.media_playback.players[&node];
        assert!(!p.stalled && p.ready_state == HAVE_ENOUGH_DATA);
        assert_eq!(p.current_time_ns, 1_000_000_000);
        assert_eq!(h.media_playback.pending_node_events, [(node, "waiting"), (node, "canplay"), (node, "playing"), (node, "canplaythrough"), (node, "timeupdate")]);
        h.clock.advance(Duration::from_millis(100));
        step_one_player(h, node, &mut events, false);
        assert_eq!(h.media_playback.players[&node].current_time_ns, 1_100_000_000);
    }

    #[test]
    fn adjacent_playback_intervals_meet_after_a_seek() {
        let ns = |ms| media_clock_ns(Duration::from_millis(ms).as_secs_f64() * 1000.);
        let mut played = PlayedRanges::default();
        played.record(500_000_000, 600_000_000);
        let elapsed = ns(2030) - ns(1630);
        played.record(100_000_000, 100_000_000 + elapsed as i64);
        assert_eq!(played.spans, [(100_000_000, 600_000_000)]);
    }

    #[test]
    fn audio_interpolation_obeys_rate_pause_and_the_end_of_a_shorter_track() {
        let mut p = MediaPlayerState::new(VideoHandle(1), false);
        p.paused = false;
        p.playback_rate = 1.5;
        let mut snap = AudioClockSnapshot { played_pts_ns: 1_500_000_000, ..Default::default() };
        p.current_time_ns = p.playback_time(0, Some(snap));
        assert_eq!(p.current_time_ns, 1_500_000_000);
        p.current_time_ns = p.playback_time(20_000_000, Some(snap));
        assert_eq!(p.current_time_ns, 1_530_000_000);
        p.paused = true;
        sync_session_playback_state(&mut p);
        p.paused = false;
        sync_session_playback_state(&mut p);
        assert_eq!(p.playback_time(500_000_000, Some(snap)), 1_530_000_000);
        snap.played_pts_ns = 1_560_000_000;
        assert_eq!(p.playback_time(520_000_000, Some(snap)), 1_560_000_000);
        snap.drained_eos = true;
        snap.played_pts_ns = 1_600_000_000;
        assert_eq!(p.playback_time(540_000_000, Some(snap)), 1_600_000_000);
        assert_eq!(p.playback_time(740_000_000, Some(snap)), 1_900_000_000);
    }

    #[test]
    fn frame_callbacks_expect_the_next_measured_display_beat() {
        let mut beats = DisplayBeats::default();
        assert_eq!(beats.expected_display_ms(10.0), 10.0, "nothing measured: no display rate is assumed");
        for i in 0..6 { beats.opportunity(100.0 + f64::from(i) * 8.0); }
        beats.opportunity(156.0);
        beats.opportunity(164.0);
        assert_eq!(beats.interval_ms(), Some(8.0), "a missed beat does not halve a 120 Hz display");
        assert_eq!(beats.expected_display_ms(166.5), 172.0);
        beats.opportunity(1_000.0);
        assert_eq!(beats.interval_ms(), Some(8.0), "a pause in rendering is not a beat");
        let t = beats.timing(1_003.0, 0.5, (640, 360), 3, None);
        assert_eq!((t.presentation_ms, t.expected_display_ms, t.presented_frames), (1_003.0, 1_008.0, 3));
    }

    #[test]
    fn a_handed_off_lead_advances_on_display_ticks_while_the_page_is_stalled() {
        use makepad_web_types::media::{host_instant, host_now_ns, host_ns_at};
        let mut page = PageSession::new(Size::new(640., 360.), RuntimeConfig::default());
        let h = &mut page.host;
        let node = h.page.dom.create_element(Namespace::Html, "video");
        let picture = |i: u64| VideoFrameSurface {
            frame_id: i + 1, pts_ns: (i * 1_000_000_000 / 24) as i64, duration_ns: 41_666_667, width: 2, height: 2,
            orientation: Default::default(), layout: VideoPixelLayout::CpuNv12, color: VideoColorSpace::BT709,
            backing: VideoFrameBacking::CpuBytes(Arc::new(vec![0; 6])), lease: None,
        };
        let mut player = MediaPlayerState::new(VideoHandle(4), false);
        (player.paused, player.video_width, player.video_height, player.seek_generation) = (false, 2, 2, 3);
        // Today's lead: the decoder holds a quarter second ahead of the picture shown.
        player.decoded_queue.extend((1..=6).map(picture));
        let pending = PendingVideoFrame { node, previous_frame_id: 0, has_audio: false, buffered_end: Some(1_000_000_000) };
        // The display ticks in host time. An instant before its anchor would read as the anchor.
        let start = host_instant(host_now_ns());
        let mut events = Vec::new();
        present_video_frame(h, node, &mut player, picture(0), 0.0, Some(pending), &mut events);
        let [RuntimeEvent::Resource(ResourceOp::PutVideoFrame { frame, schedule, .. })] = events.as_slice() else { panic!("{events:?}") };
        assert_eq!(frame.frame_id, 1);
        let copy = schedule.clone();
        assert!(copy == *schedule && copy != VideoSourceHandoff::default() && copy.active());
        let mut display = schedule.take().expect("the lead's end for the display");
        assert!(!copy.active() && copy.take().is_none(), "an end is taken once, through any clone");
        // The page runs one 500 ms task. Only the display ticks, at 60 Hz.
        assert_eq!(player.time_for_script(0), 0.0);
        let mut shown = Vec::new();
        for tick in 1..=30u64 {
            let now_ns = host_ns_at(start + Duration::from_nanos(tick * 1_000_000_000 / 60));
            let due = display.next_due_ns(now_ns, None);
            match display.take_due(now_ns, None) {
                Some((stamp, frame)) => {
                    assert!(due.is_some_and(|due| due <= now_ns), "a picture shows once its time has come");
                    assert_eq!((stamp.placement_id, stamp.seek_gen, stamp.presentation_id), (4, 3, shown.len() as u64));
                    shown.push(frame.frame_id);
                }
                None => assert!(due.is_none_or(|due| due > now_ns)),
            }
        }
        assert_eq!(shown, [2, 3, 4, 5, 6, 7], "every picture of the lead, in order, none skipped");
        assert_eq!(player.display_time_ns(), 250_000_000);
        assert_eq!(player.current_time(), 0.0, "the running script still sees the official position");
        assert_eq!(player.time_for_script(0), 0.0);
        assert_eq!(player.time_for_script(1), 0.25, "the next task sees the displayed picture before a media step");
        assert!(display.retired() && display.next_due_ns(0, None).is_none(), "the lead is used up: the page refills it");
        assert_eq!(player.video_frame_counts(), (7, 0), "the page counts what the display showed");
    }

    #[test]
    fn slow_layout_presents_the_picture_due_when_the_turn_finishes() {
        let mut page = PageSession::new(Size::new(640., 360.), RuntimeConfig::default());
        page.handle_command(PageCommand::LoadHtml {
            base_url: "https://example.test/".into(),
            html: r#"<video></video><p id="label">start</p><script>
                let i = 0;
                function tick() {
                    document.getElementById("label").textContent = "tick" + ++i;
                    requestAnimationFrame(tick);
                }
                requestAnimationFrame(tick);
            </script>"#.into(),
        }, &mut FixedTextMeasurer);
        page.host.clock.advance(Duration::ZERO);
        let node = page.host.page.dom.descendants(page.host.page.doc)
            .find(|&n| page.host.page.dom.element_data(n).is_some_and(|e| e.is_html("video"))).unwrap();
        let mut ms = MediaSourceState::new(1, 0, 0);
        ms.ready_state = MediaSourceReadyState::Open;
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 0, 0);
        let mut track = TrackBuffer::new(0);
        track.buffered.push((0, 1_000_000_000));
        sb.video_track = Some((1, track));
        sb.init_received = true;
        ms.source_buffers.push(sb);
        let now_ns = clock_now_ns(&page.host);
        let p = ensure_player(&mut page.host, node);
        p.progressive_ms = Some(ms);
        p.ready_state = HAVE_ENOUGH_DATA;
        p.paused = false;
        p.anchor_wall_ns = now_ns;
        for i in 0..25 {
            p.decoded_queue.push_back(VideoFrameSurface {
                frame_id: i + 1, pts_ns: i as i64 * 40_000_000, duration_ns: 40_000_000,
                width: 2, height: 2, orientation: Default::default(), layout: VideoPixelLayout::CpuNv12,
                color: VideoColorSpace::BT709, backing: VideoFrameBacking::CpuBytes(Arc::new(vec![0; 6])),
                lease: None,
            });
        }
        page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
        let mut layout = SlowLayout { clock: page.host.clock.clone(), delay: Duration::ZERO };
        let mut gaps_ms = Vec::new();
        let mut elapsed_ms = 0;
        for ms in [40, 80, 120, 200] {
            layout.delay = Duration::from_millis(ms);
            let events = page.advance_time(Duration::from_millis(40), true, &mut layout);
            assert!(layout.delay.is_zero(), "the animation must force a fresh text measurement");
            let pts = shown_pts(&events);
            assert_eq!(pts.len(), 1);
            elapsed_ms += 40 + ms as i64;
            gaps_ms.push(elapsed_ms - pts[0] / 1_000_000);
        }
        assert_eq!(gaps_ms, [0; 4]);
        let p = &page.host.media_playback.players[&node];
        assert_eq!((p.presented_video_frames, p.dropped_video_frames), (5, 11));

        // A frame observed by script has to match its callback metadata, even
        // if layout subsequently takes longer than a picture interval.
        page.handle_command(PageCommand::EvalJs {
            id: 1,
            source: r#"
                window.order = "";
                document.querySelector("video").requestVideoFrameCallback((t, m) => {
                    window.order += Math.round(m.mediaTime * 1000);
                });
                requestAnimationFrame(() => { window.order += "/raf"; });
            "#.into(),
        }, &mut FixedTextMeasurer);
        layout.delay = Duration::from_millis(80);
        let events = page.advance_time(Duration::from_millis(40), true, &mut layout);
        assert_eq!(shown_pts(&events), [640_000_000]);
        let events = page.handle_command(PageCommand::EvalJs { id: 2, source: "window.order".into() }, &mut FixedTextMeasurer);
        assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult {
            ok: true, value, ..
        }) if value == "640/raf")));
    }
}
