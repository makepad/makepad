//! Media Source Extensions source-buffer operations and the per-player step:
//! decoder feeding, the A/V sync clock and frame presentation.
#![forbid(unsafe_code)]

use super::*;

impl PageSession {
    pub(super) fn process_pending_sb_ops(&mut self) {
        for _ in 0..self.host.media_playback.pending_sb_ops.len() {
            let Some((ms_id, sb_id)) = self.host.media_playback.pending_sb_ops.pop_front() else { break };
            let Some(sb_obj) = self.host.media_playback.source_buffers.get(&sb_id).map(|r| r.obj) else { continue };
            let Some((attached_node, ms_obj)) = self.host.media_playback.media_sources.get(&ms_id).map(|m| (m.state.attached_media, m.obj)) else { continue };
            let cur_ns = attached_node.and_then(|n| self.host.media_playback.players.get(&n)).map_or(0, |p| p.current_time_ns);
            let op = self.host.media_playback.media_sources.get_mut(&ms_id)
                .and_then(|m| m.state.source_buffers.iter_mut().find(|s| s.id == sb_id)).and_then(|s| s.pending_op.take());
            match op {
                Some(PendingSbOp::Append(bytes)) => {
                    let res = {
                        let sb = self.host.media_playback.media_sources.get_mut(&ms_id).unwrap().state.source_buffers.iter_mut().find(|s| s.id == sb_id).unwrap();
                        let r = sb.push_chunk(&bytes, cur_ns);
                        sb.updating = false;
                        r
                    };
                    match res {
                        Ok((got_init, init_dur, max_end)) => {
                            let (all_inits, dims, dur_changed) = {
                                let ms = &mut self.host.media_playback.media_sources.get_mut(&ms_id).unwrap().state;
                                let mut dc = false;
                                if ms.duration_ns.is_none() { if let Some(d) = init_dur { ms.duration_ns = Some(d); dc = true; } }
                                if let Some(end) = max_end {
                                    if ms.duration_ns.is_some_and(|d| d != i64::MAX && end > d) { ms.duration_ns = Some(end); dc = true; }
                                }
                                (ms.all_inits_received(), ms.video_dimensions(), dc)
                            };
                            self.host.media_playback.pending_host_events.push_back((sb_obj, "update"));
                            self.host.media_playback.pending_host_events.push_back((sb_obj, "updateend"));
                            if let Some(node) = attached_node {
                                if dur_changed { self.host.media_playback.pending_node_events.push_back((node, "durationchange")); }
                                if got_init && all_inits {
                                    let p = ensure_player(&mut self.host, node);
                                    if let Some((w, ht)) = dims { if (w, ht) != (p.video_width, p.video_height) { (p.video_width, p.video_height) = (w, ht); self.host.dirty.layout = true; } }
                                    let p = self.host.media_playback.players.get_mut(&node).unwrap();
                                    if p.ready_state < HAVE_METADATA { p.ready_state = HAVE_METADATA; self.host.media_playback.pending_node_events.push_back((node, "loadedmetadata")); }
                                }
                            }
                        }
                        Err(MseError::QuotaExceeded) => {
                            self.host.media_playback.pending_host_events.extend([(sb_obj, "error"), (sb_obj, "updateend")]);
                        }
                        Err(err) => {
                            let msg = match err { MseError::Encrypted => "Encrypted media stream is not supported".into(), MseError::Malformed(m) => m, _ => String::new() };
                            self.host.media_playback.pending_host_events.extend([(sb_obj, "error"), (sb_obj, "updateend"), (ms_obj, "sourceended")]);
                            if let Some(ms) = self.host.media_playback.media_sources.get_mut(&ms_id) { ms.state.ready_state = MediaSourceReadyState::Ended; }
                            if let Some(node) = attached_node { set_media_error(&mut self.host, node, 3, &msg); }
                        }
                    }
                }
                Some(PendingSbOp::Remove { start_ns, end_ns }) => {
                    if let Some(sb) = self.host.media_playback.media_sources.get_mut(&ms_id).and_then(|m| m.state.source_buffers.iter_mut().find(|s| s.id == sb_id)) {
                        sb.remove_range(start_ns, end_ns); sb.updating = false;
                    }
                    self.host.media_playback.pending_host_events.extend([(sb_obj, "update"), (sb_obj, "updateend")]);
                }
                None => {}
            }
        }
    }
}

pub(super) fn player_ms_ref(h: &WebHost, node: NodeId) -> Option<&MediaSourceState> {
    let p = h.media_playback.players.get(&node)?;
    p.attached_ms.and_then(|id| h.media_playback.media_sources.get(&id).map(|m| &m.state)).or(p.progressive_ms.as_ref())
}
pub(super) fn player_duration_ns(h: &WebHost, node: NodeId) -> Option<i64> {
    player_ms_ref(h, node).and_then(|ms| ms.duration_ns).or_else(|| h.media_playback.players.get(&node).and_then(|p| p.duration_ns))
}
pub(super) fn player_buffered_ranges(h: &WebHost, node: NodeId) -> Vec<(i64, i64)> {
    player_ms_ref(h, node).map_or_else(Vec::new, |ms| ms.buffered_intersection())
}

// ----- Per-Player Decode Feed, A/V Sync Clock & Presentation -----

pub(super) fn step_one_player(h: &mut WebHost, node: NodeId, events: &mut Events) {
    let (now_ns, now_ms, is_loop) = (clock_now_ns(h), h.clock.coarsened_now(), h.page.dom.has_attr(node, "loop"));
    let Some(mut player) = h.media_playback.players.remove(&node) else { return };
    if player.error.is_some() || media_stream_player::step_media_stream_player(h, node, &mut player, events) { h.media_playback.players.insert(node, player); return; }

    let (has_video, has_audio, is_ended, buffered, ms_dur_ns) = {
        let ms_opt = player.attached_ms
            .and_then(|id| h.media_playback.media_sources.get_mut(&id).map(|m| &mut m.state))
            .or(player.progressive_ms.as_mut());
        let Some(ms) = ms_opt else { h.media_playback.players.insert(node, player); return; };
        if let Some(session) = player.session.as_deref_mut() {
            if let Err(msg) = ms.feed_decoder(session, player.current_time_ns, &mut player.video_eos_sent, &mut player.audio_eos_sent) {
                h.media_playback.players.insert(node, player);
                set_media_error(h, node, 3, &msg);
                return;
            }
        }
        (ms.has_video(), ms.has_audio(), ms.ready_state == MediaSourceReadyState::Ended, ms.buffered_intersection(), ms.duration_ns)
    };
    if let Some(d) = ms_dur_ns { player.duration_ns = Some(d); }

    let mut polled = Vec::new();
    if let Some(err) = player.session.as_mut().and_then(|s| s.poll_video_frames(&mut polled).err()) {
        h.media_playback.players.insert(node, player);
        set_media_error(h, node, 3, &err.to_string());
        return;
    }
    for frame in polled {
        if player.seeking && frame.pts_ns < player.current_time_ns.saturating_sub(500_000) { continue; }
        let pos = player.decoded_queue.iter().position(|f| f.pts_ns > frame.pts_ns).unwrap_or(player.decoded_queue.len());
        player.decoded_queue.insert(pos, frame);
    }

    let buf_end = buffered.iter()
        .find(|&&(s, e)| player.current_time_ns >= s.saturating_sub(100_000_000) && player.current_time_ns <= e)
        .map(|&(_, e)| e).or_else(|| if is_ended { buffered.last().map(|&(_, e)| e) } else { None });
    let has_current = (!has_video && buf_end.is_some()) || !player.decoded_queue.is_empty() || player.current_frame.is_some();
    if player.ready_state == HAVE_METADATA && has_current {
        player.ready_state = HAVE_CURRENT_DATA;
        h.media_playback.pending_node_events.push_back((node, "loadeddata"));
    }
    if player.ready_state == HAVE_CURRENT_DATA && (is_ended || buf_end.is_some_and(|e| e > player.current_time_ns + 50_000_000)) {
        player.ready_state = HAVE_ENOUGH_DATA;
        h.media_playback.pending_node_events.push_back((node, "canplay"));
        if !player.paused && !player.seeking {
            (player.anchor_pts_ns, player.anchor_wall_ns) = (player.current_time_ns, now_ns);
            sync_session_playback_state(&mut player);
            if !player.fired_playing { player.fired_playing = true; h.media_playback.pending_node_events.push_back((node, "playing")); }
            for cap in player.play_promises.drain(..) { h.media_playback.pending_play_settles.push((cap, None)); }
        }
    }

    if player.seeking {
        let ready = if has_video { player.decoded_queue.front().is_some_and(|f| f.pts_ns >= player.current_time_ns.saturating_sub(500_000)) } else { buf_end.is_some() };
        if ready {
            if let Some(frame) = player.decoded_queue.pop_front() { present_video_frame(h, node, &mut player, frame, now_ms, events); }
            (player.seeking, player.anchor_pts_ns, player.anchor_wall_ns, player.last_audio_snap) = (false, player.current_time_ns, now_ns, None);
            sync_session_playback_state(&mut player);
            h.media_playback.pending_node_events.push_back((node, "timeupdate"));
            h.media_playback.pending_node_events.push_back((node, "seeked"));
        }
        h.media_playback.players.insert(node, player);
        return;
    }

    if player.paused && !player.has_ever_presented {
        if let Some(frame) = player.decoded_queue.pop_front() { present_video_frame(h, node, &mut player, frame, now_ms, events); }
    }

    let audio_snap = player.session.as_ref().and_then(|s| s.audio_clock()).filter(|snap| snap.generation == player.seek_generation);
    if !player.paused && !player.ended && player.ready_state >= HAVE_CURRENT_DATA {
        if !player.stalled {
            let clock_ns = if has_audio && (player.playback_rate - 1.0).abs() < 1e-6 {
                if let Some(snap) = audio_snap {
                    if player.last_audio_snap != Some(snap) { (player.last_audio_snap, player.last_audio_wall_ns) = (Some(snap), now_ns); }
                    let c = snap.played_pts_ns.saturating_add(now_ns.saturating_sub(player.last_audio_wall_ns).min(100_000_000) as i64).max(0);
                    (player.anchor_pts_ns, player.anchor_wall_ns) = (c, now_ns);
                    c
                } else { player.anchor_pts_ns.saturating_add(now_ns.saturating_sub(player.anchor_wall_ns) as i64) }
            } else {
                player.anchor_pts_ns.saturating_add(((now_ns.saturating_sub(player.anchor_wall_ns)) as f64 * player.playback_rate) as i64)
            };
            player.current_time_ns = clock_ns.max(0);
            if !is_ended {
                if let Some(end) = buf_end.filter(|&e| player.current_time_ns > e) {
                    (player.current_time_ns, player.anchor_pts_ns, player.anchor_wall_ns) = (end, end, now_ns);
                    (player.stalled, player.ready_state) = (true, HAVE_CURRENT_DATA);
                    sync_session_playback_state(&mut player);
                    h.media_playback.pending_node_events.push_back((node, "waiting"));
                }
            }
        } else if is_ended || buf_end.is_some_and(|e| e >= player.current_time_ns + REBUFFER_THRESHOLD_NS) {
            (player.stalled, player.ready_state, player.anchor_pts_ns, player.anchor_wall_ns) = (false, HAVE_ENOUGH_DATA, player.current_time_ns, now_ns);
            sync_session_playback_state(&mut player);
            h.media_playback.pending_node_events.push_back((node, "canplay"));
            h.media_playback.pending_node_events.push_back((node, "playing"));
        }

        let (mut due_latest, mut skipped) = (None, 0u32);
        while player.decoded_queue.front().is_some_and(|f| f.pts_ns <= player.current_time_ns.saturating_add(EARLY_PRESENT_TOLERANCE_NS)) {
            let f = player.decoded_queue.pop_front().unwrap();
            if due_latest.is_some() { skipped += 1; }
            due_latest = Some(f);
        }
        player.dropped_video_frames = player.dropped_video_frames.saturating_add(skipped);
        if let Some(frame) = due_latest { present_video_frame(h, node, &mut player, frame, now_ms, events); }

        if !player.stalled && now_ns.saturating_sub(player.last_timeupdate_wall_ns) >= TIMEUPDATE_INTERVAL_NS {
            player.last_timeupdate_wall_ns = now_ns;
            h.media_playback.pending_node_events.push_back((node, "timeupdate"));
        }

        let dur_cap = player.duration_ns.filter(|&d| d > 0 && d != i64::MAX);
        let video_eos = !has_video || (player.video_eos_sent && player.decoded_queue.is_empty() && player.session.as_ref().is_none_or(|s| s.video_eos_reached()));
        let audio_eos = !has_audio || audio_snap.is_some_and(|s| s.drained_eos) || (player.audio_eos_sent && dur_cap.is_some_and(|d| player.current_time_ns >= d));
        if is_ended && ((dur_cap.is_some_and(|d| player.current_time_ns >= d) && player.decoded_queue.is_empty()) || ((has_video || has_audio) && video_eos && audio_eos)) {
            if is_loop { h.media_playback.players.insert(node, player); seek_media(h, node, 0.0); return; }
            if let Some(d) = dur_cap { player.current_time_ns = d; }
            (player.ended, player.paused, player.fired_playing) = (true, true, false);
            sync_session_playback_state(&mut player);
            h.media_playback.pending_node_events.push_back((node, "timeupdate"));
            h.media_playback.pending_node_events.push_back((node, "pause"));
            h.media_playback.pending_node_events.push_back((node, "ended"));
        }
    }
    h.media_playback.players.insert(node, player);
}

pub(super) fn present_video_frame(h: &mut WebHost, node: NodeId, player: &mut MediaPlayerState, frame: VideoFrameSurface, now_ms: f64, events: &mut Events) {
    let (w, ht, first, media_time) = (frame.width, frame.height, !player.has_ever_presented, frame.pts_ns as f64 / 1e9);
    player.has_ever_presented = true;
    player.total_video_frames = player.total_video_frames.saturating_add(1);
    if (w, ht) != (player.video_width, player.video_height) {
        (player.video_width, player.video_height) = (w, ht);
        h.dirty.layout = true; h.media_playback.pending_node_events.push_back((node, "resize"));
    } else if first { h.dirty.layout = true; }
    h.page.pictures.videos.insert(node, (player.video_handle, Size::new(w as f32, ht as f32)));
    player.current_frame = Some(frame.clone());
    events.push(RuntimeEvent::Resource(ResourceOp::PutVideoFrame { handle: player.video_handle, frame }));
    for (_, cb) in std::mem::take(&mut player.vfc_callbacks) { h.media_playback.pending_vfcs.push((node, cb, now_ms, media_time, w, ht, player.total_video_frames)); }
}
