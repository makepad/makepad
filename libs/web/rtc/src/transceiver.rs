//! Sender source switching and negotiated transport bindings.
use super::{RtcPeerConnection, TransceiverConfig, TransportCmd};
use crate::{
    LiveAudioTrackSource, LiveVideoTrackSource, MediaStreamTrack, RtcError, RtcEvent, TrackId,
    TrackKind, TrackReadyState, TransceiverDirection,
};
use makepad_web_types::{media::VideoFrameSurface, rtc::CapturedAudioChunk};
use makepad_webrtc::sdp_jsep::Direction;
use std::{collections::HashMap, sync::{Arc, Mutex, Weak}};

/// Document-scoped lookup for replacement tracks. Membership never prolongs capture.
#[derive(Clone, Default)]
pub(crate) struct TrackRegistry(Arc<Mutex<HashMap<TrackId, Weak<MediaStreamTrack>>>>);

impl TrackRegistry {
    pub(crate) fn insert(&self, track: &Arc<MediaStreamTrack>) {
        let mut tracks = self.0.lock().unwrap();
        tracks.retain(|_, t| t.strong_count() != 0);
        tracks.insert(track.id(), Arc::downgrade(track));
    }

    fn get(&self, id: TrackId) -> Option<Arc<MediaStreamTrack>> {
        self.0.lock().unwrap().get(&id)?.upgrade()
    }
}

/// The encoder stays attached to one source for the negotiated MID. The worker snapshots
/// its selected track before polling capture, keeping the UI lock out of capture and encoding.
#[derive(Clone, Default)]
pub(crate) struct SenderBinding(Arc<Mutex<BindingState>>);

#[derive(Default)]
struct BindingState {
    track: Option<Arc<MediaStreamTrack>>,
    last_video_seq: u64,
    audio_tail: Vec<f32>,
    revision: u64,
}

impl SenderBinding {
    pub(super) fn set(&self, track: Option<Arc<MediaStreamTrack>>) {
        let mut state = self.0.lock().unwrap();
        if state.track.as_ref().map(|t| t.id()) != track.as_ref().map(|t| t.id()) {
            state.last_video_seq = 0;
            state.audio_tail.clear();
            state.revision = state.revision.wrapping_add(1);
            let previous = std::mem::replace(&mut state.track, track);
            drop(state);
            drop(previous);
        }
    }

    fn encoder_track(&self, kind: TrackKind) -> Arc<MediaStreamTrack> {
        Arc::new(match kind {
            TrackKind::Video => MediaStreamTrack::new_video(String::new(),
                LiveVideoTrackSource::with_sender(0, 0, 0, Some(self.clone()))),
            TrackKind::Audio => MediaStreamTrack::new_audio(String::new(),
                LiveAudioTrackSource::with_sender(48_000, 1, Some(self.clone()))),
        })
    }

    pub(crate) fn next_video_frame(&self, output: &LiveVideoTrackSource) -> Option<VideoFrameSurface> {
        let (track, last_seq) = {
            let state = self.0.lock().unwrap();
            (state.track.clone(), state.last_video_seq)
        };
        let live = track.filter(|t| t.ready_state() == TrackReadyState::Live);
        let muted = live.as_ref().is_some_and(|t| !t.enabled() || t.muted());
        output.set_muted(muted);
        if muted || live.is_none() {
            output.clear_frame();
            return None;
        }
        let track = live?;
        let src = track.video_source()?;
        src.poll_capture();
        if src.frame_seq() == last_seq { return None; }
        let (seq, frame) = src.latest_frame()?;
        let mut state = self.0.lock().unwrap();
        if state.track.as_ref()?.id() != track.id() { return None; }
        state.last_video_seq = seq;
        Some(frame)
    }

    pub(crate) fn drain_audio(&self, output: &LiveAudioTrackSource, out: &mut Vec<CapturedAudioChunk>) {
        let (track, revision, mut pcm) = {
            let mut state = self.0.lock().unwrap();
            (state.track.clone(), state.revision, std::mem::take(&mut state.audio_tail))
        };
        let Some(track) = track.filter(|t| t.ready_state() == TrackReadyState::Live) else { return };
        let Some(source) = track.audio_source() else { return };
        let muted = !track.enabled() || track.muted();
        output.set_muted(muted);
        let mut chunks = Vec::new();
        source.drain_chunks(&mut chunks);
        let timestamp_us = chunks.first().map_or(0, |c| c.timestamp_us);
        for mut chunk in chunks {
            if muted { chunk.samples.fill(0.0); }
            if chunk.channels <= 1 {
                if pcm.is_empty() { pcm = chunk.samples; } else { pcm.append(&mut chunk.samples); }
            } else {
                let channels = usize::from(chunk.channels);
                pcm.extend(chunk.samples.chunks_exact(channels).map(|frame| frame.iter().sum::<f32>() / channels as f32));
            }
        }
        // Keep incomplete Opus frames on the binding. Swapping the mic discards that tail
        // before any samples from the new mic reach the encoder's persistent PCM ring.
        let frame_size = makepad_opus::FrameSize::Ms20 as usize;
        let complete = pcm.len() / frame_size * frame_size;
        let tail = if complete == 0 { std::mem::take(&mut pcm) } else { pcm.split_off(complete) };
        let mut state = self.0.lock().unwrap();
        if state.revision != revision { return; }
        state.audio_tail = tail;
        drop(state);
        if !pcm.is_empty() {
            out.push(CapturedAudioChunk { samples: pcm, sample_rate: 48_000, channels: 1, timestamp_us });
        }
    }
}

impl RtcPeerConnection {
    /// Registers a document track (including script-created clones) for lookup by ID.
    pub fn register_track(&mut self, track: &Arc<MediaStreamTrack>) {
        self.track_registry.insert(track);
    }

    pub fn replace_track(&mut self, sender_id: u64, new_track: Option<TrackId>) -> Result<(), RtcError> {
        self.ensure_open()?;
        let track = new_track.map(|id| self.track_registry.get(id).or_else(|| self.track_by_id(id))
            .ok_or_else(|| RtcError::InvalidAccessError("unknown replacement track".into()))).transpose()?;
        let tr = self.transceivers.iter_mut().find(|t| t.sender.id == sender_id)
            .ok_or_else(|| RtcError::InvalidAccessError("unknown sender".into()))?;
        if tr.stopped { return Err(RtcError::InvalidStateError("transceiver is stopped".into())); }
        if track.as_ref().is_some_and(|t| t.kind() != tr.kind) {
            return Err(RtcError::InvalidModificationError("replacement track kind differs from sender".into()));
        }
        tr.sender.track = track;
        if let Some(binding) = self.sender_bindings.get(&sender_id) {
            if tr.current_direction.is_some_and(|d| d.to_sdp().sends()) {
                binding.set(tr.sender.track.clone());
            }
        }
        Ok(())
    }

    pub fn set_transceiver_direction(&mut self, transceiver_id: u64, dir: TransceiverDirection) -> Result<(), RtcError> {
        self.ensure_open()?;
        let tr = self.transceivers.iter_mut().find(|t| t.id == transceiver_id)
            .ok_or_else(|| RtcError::InvalidAccessError("unknown transceiver".into()))?;
        if tr.direction == dir { return Ok(()); }
        if tr.stopped { return Err(RtcError::InvalidStateError("transceiver is stopped".into())); }
        tr.direction = dir;
        if dir == TransceiverDirection::Stopped {
            tr.stopped = true;
            tr.receiver.track.stop();
            if let Some(binding) = self.sender_bindings.get(&tr.sender.id) { binding.set(None); }
        }
        self.events.push_back(RtcEvent::NegotiationNeeded);
        Ok(())
    }

    pub(super) fn sync_transceivers_to_transport(&mut self, local_answer: bool) {
        let retrying = self.retry_transport_sync.take().is_some();
        let Some(t) = &self.transport else { return };
        let answer = if local_answer { &self.current_local } else { &self.current_remote };
        let Some((_, answer)) = answer else { return };
        for tr in &mut self.transceivers {
            let Some(mid) = &tr.mid else { continue };
            let Some(media) = answer.media.iter().find(|m| &m.mid == mid) else { continue };
            let dir = if media.port == 0 || tr.stopped { Direction::Inactive } else if local_answer {
                media.direction
            } else {
                Direction::negotiate(media.direction, Direction::SendRecv)
            };
            tr.current_direction = Some(TransceiverDirection::from_sdp(dir));
            let config = TransceiverConfig {
                mid: mid.clone(), kind: tr.media_kind(), local_ssrc: tr.sender.ssrc,
                local_rtx_ssrc: tr.sender.rtx_ssrc, remote_ssrc: tr.receiver.remote_ssrc,
                remote_rtx_ssrc: tr.receiver.remote_rtx_ssrc, payload_type: tr.payload_type,
                rtx_payload_type: tr.rtx_payload_type, mid_ext_id: tr.mid_ext_id,
            };
            // Upserts with no new encoder track preserve the installed pipe and RTP clock.
            let mut encoder = None;
            if dir.sends() || self.sender_bindings.contains_key(&tr.sender.id) {
                let binding = self.sender_bindings.entry(tr.sender.id).or_insert_with(|| {
                    let binding = SenderBinding::default();
                    encoder = Some(binding.encoder_track(tr.kind));
                    binding
                });
                binding.set(if dir.sends() { tr.sender.track.clone() } else { None });
            }
            let installing = encoder.is_some();
            let (local_video, local_audio) = match tr.kind {
                TrackKind::Video => (encoder, None), TrackKind::Audio => (None, encoder),
            };
            if !t.send(TransportCmd::UpsertTransceiver {
                config, local_video, local_audio,
                remote_video: tr.receiver.track.video_source(), remote_audio: tr.receiver.track.audio_source(),
            }) {
                if installing { self.sender_bindings.remove(&tr.sender.id); }
                if !retrying && self.retry_transport_sync.is_none() {
                    eprintln!("RTC transport queue full; retrying media bindings on the next poll");
                }
                self.retry_transport_sync = Some(local_answer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_replacement_discards_partial_opus_frame() {
        let binding = SenderBinding::default();
        let encoder = binding.encoder_track(TrackKind::Audio).audio_source().unwrap();
        let mic = || Arc::new(MediaStreamTrack::new_audio(String::new(), LiveAudioTrackSource::new_remote(48_000, 1)));
        let (old, new) = (mic(), mic());
        let push = |track: &MediaStreamTrack, value| track.audio_source().unwrap().push_chunk(CapturedAudioChunk {
            samples: vec![value; 480], channels: 1, sample_rate: 48_000, timestamp_us: 0,
        });
        let mut chunks = Vec::new();
        binding.set(Some(old.clone()));
        push(&old, -1.0);
        encoder.drain_chunks(&mut chunks);
        assert!(chunks.is_empty(), "old mic has only half a frame");
        binding.set(None);
        binding.set(Some(new.clone()));
        push(&new, 1.0);
        encoder.drain_chunks(&mut chunks);
        assert!(chunks.is_empty(), "no old samples completed the new mic's frame");
        push(&new, 1.0);
        encoder.drain_chunks(&mut chunks);
        assert_eq!(chunks[0].samples, vec![1.0; 960]);
    }
}
