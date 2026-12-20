//! Sender source switching and negotiated transport bindings.
use super::{RtcPeerConnection, TransportCmd};
use crate::{audio_codec::AudioCodec, sdp, video_limits::VideoLimits, MediaStreamTrack, RtcError, RtpTransceiver, TrackId, TransceiverDirection};
use makepad_webrtc::{
    rtp_mux::{ExtensionIds, ReceivedPayload, SendLayer, TransceiverConfig},
    sdp_jsep::{CodecInfo, Direction},
};
use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::{Arc, Weak}};

/// Document-scoped lookup for replacement tracks, shared by the connections of one page's thread.
/// Membership never prolongs capture.
#[derive(Clone, Default)]
pub(crate) struct TrackRegistry(Rc<RefCell<HashMap<TrackId, Weak<MediaStreamTrack>>>>);

impl TrackRegistry {
    pub(crate) fn insert(&self, track: &Arc<MediaStreamTrack>) {
        let mut tracks = self.0.borrow_mut();
        tracks.retain(|_, t| t.strong_count() != 0);
        tracks.insert(track.id(), Arc::downgrade(track));
    }

    fn get(&self, id: TrackId) -> Option<Arc<MediaStreamTrack>> {
        self.0.borrow().get(&id)?.upgrade()
    }
}

impl RtcPeerConnection {
    /// Registers a document track (including script-created clones) for lookup by ID.
    pub fn register_track(&mut self, track: &Arc<MediaStreamTrack>) {
        self.track_registry.insert(track);
    }

    pub(super) fn known_track(&self, id: TrackId) -> Result<Arc<MediaStreamTrack>, RtcError> {
        self.track_registry.get(id).or_else(|| self.track_by_id(id))
            .ok_or_else(|| RtcError::InvalidAccessError("unknown replacement track".into()))
    }

    pub fn replace_track(&mut self, sender_id: u64, new_track: Option<TrackId>) -> Result<(), RtcError> {
        self.ensure_open()?;
        let track = new_track.map(|id| self.known_track(id)).transpose()?;
        let tr = self.transceivers.iter_mut().find(|t| t.sender.id == sender_id)
            .ok_or_else(|| RtcError::InvalidAccessError("unknown sender".into()))?;
        if tr.stopped { return Err(RtcError::InvalidStateError("transceiver is stopped".into())); }
        if track.as_ref().is_some_and(|t| t.kind() != tr.kind) {
            return Err(RtcError::InvalidModificationError("replacement track kind differs from sender".into()));
        }
        tr.sender.track = track;
        let cmd = self.sender_cmd(sender_id);
        self.command(cmd);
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
            let (track, sender) = (tr.stop(), tr.sender.id);
            self.ending.push(track);
            let mid = tr.mid.clone();
            let cmd = self.sender_cmd(sender);
            self.command(cmd);
            self.command(mid.map(|mid| TransportCmd::EndStreams { mid }));
        }
        self.update_negotiation_needed();
        Ok(())
    }

    pub(super) fn sync_transceivers_to_transport(&mut self, local_answer: bool) {
        let answer = if local_answer { &self.descriptions.current_local } else { &self.descriptions.current_remote };
        let (Some(answer), Some(remote)) = (answer, &self.descriptions.current_remote) else { return };
        for tr in &mut self.transceivers {
            let Some(mid) = &tr.mid else { continue };
            let Some((media, _)) = answer.sdp.section(mid) else { continue };
            if media.port == 0 {
                // Either side refused the section: its transceiver is over.
                self.ending.extend(tr.end());
                continue;
            }
            let dir = if local_answer { media.direction } else { Direction::negotiate(media.direction, Direction::SendRecv) };
            tr.current_direction = Some(TransceiverDirection::from_sdp(dir));
            tr.has_sent |= dir.sends();
            // A peer that takes nothing now says nothing about layers either.
            if remote.sdp.section(mid).is_some_and(|(m, _)| m.direction.receives()) {
                let accepted = Self::accepted_layers(&remote.sdp, mid);
                tr.narrow_layers(&accepted);
            }
        }
        for i in 0..self.transceivers.len() {
            let (codecs, _) = self.negotiated(&self.transceivers[i], true);
            if !codecs.is_empty() { self.transceivers[i].forget_codecs(&codecs); }
            self.sync_sender(i);
        }
        self.remove_transceivers(RtpTransceiver::is_over);
    }

    /// Tells the transport what transceiver `i` sends and takes, once that is negotiated.
    pub(super) fn sync_sender(&mut self, i: usize) {
        let t = &self.transceivers[i];
        if t.is_over() || t.current_direction.is_none() { return; }
        let (sends, extensions) = self.negotiated(t, true);
        let (receives, _) = self.negotiated(t, false);
        let receiver = Self::receiver_cmd(t, &sends, &receives, &extensions);
        let sender = Self::set_sender(t, &sends);
        self.command(receiver);
        self.command(sender);
    }

    /// Media may come ahead of the answer: the sections of an offer made here take what it asks for.
    pub(super) fn expect_early_media(&mut self) {
        let Some(offer) = self.descriptions.pending_local.as_ref().filter(|_| self.dtls_client.is_some()) else { return };
        let Some(transport) = &mut self.transport else { return };
        for t in &self.transceivers {
            let section = t.mid.as_deref().and_then(|mid| offer.sdp.section(mid));
            let Some((m, _)) = section.filter(|(m, _)| m.direction.receives() && t.current_direction.is_none()) else { continue };
            transport.send(Self::receiver_cmd(t, &[], &m.codecs, &sdp::supported_extmaps(m)));
        }
    }

    fn receiver_cmd(
        t: &RtpTransceiver, sends: &[CodecInfo], receives: &[CodecInfo], extensions: &[(u8, &'static str)],
    ) -> Option<TransportCmd> {
        let id = |uri: &str| extensions.iter().find(|(_, u)| *u == uri).map(|(id, _)| *id);
        let layers = t.sender.encodings.iter().enumerate().map(|(i, e)| {
            let codec = t.codec_of(i, sends);
            SendLayer {
                video_codec: codec.map(VideoLimits::of).unwrap_or_default().codec,
                rid: e.parameters.rid.clone(), ssrc: e.ssrc, rtx_ssrc: e.rtx_ssrc,
                payload_type: codec.map_or(0, |c| c.pt), rtx_payload_type: codec.and_then(|c| c.rtx_pt),
                clock_rate: codec.map_or(0, |c| c.clock_rate),
            }
        }).collect();
        let config = TransceiverConfig {
            mid: t.mid.clone()?, kind: t.media_kind(), layers,
            remote_ssrc: t.receiver.remote_ssrc, remote_rtx_ssrc: t.receiver.remote_rtx_ssrc,
            receives: receives.iter().map(|c| ReceivedPayload {
                video_codec: VideoLimits::of(c).codec,
                payload_type: c.pt, rtx_payload_type: c.rtx_pt, clock_rate: c.clock_rate, event: sdp::is_event(c),
            }).collect(),
            extensions: ExtensionIds {
                mid: id(sdp::EXT_MID), rid: id(sdp::EXT_RID), repaired_rid: id(sdp::EXT_REPAIRED_RID), audio_level: id(sdp::EXT_AUDIO_LEVEL),
                transport_cc: id(sdp::EXT_TWCC),
            },
        };
        let audio = receives.iter().filter_map(|c| Some((c.pt, AudioCodec::named(&c.name, c.clock_rate)?))).collect();
        Some(TransportCmd::UpsertTransceiver { config, receiver: Arc::clone(&t.receiver.track), audio, hold_ms: t.receiver.jitter_buffer_target.unwrap_or(0.0) as u64 })
    }

    /// Tells the transport what a sender has to say now: its track while it is negotiated to send
    /// with a codec both sides have, else nothing. A transceiver without a section has no sender
    /// there yet.
    pub(super) fn sender_cmd(&self, sender_id: u64) -> Option<TransportCmd> {
        let t = self.transceivers.iter().find(|t| t.sender.id == sender_id)?;
        let (codecs, _) = self.negotiated(t, true);
        Self::set_sender(t, &codecs)
    }

    fn set_sender(t: &RtpTransceiver, codecs: &[CodecInfo]) -> Option<TransportCmd> {
        let mid = t.mid.clone().filter(|_| t.current_direction.is_some())?;
        let codec = t.codec_of(0, codecs);
        let sends = !t.stopped && t.current_direction.is_some_and(|d| d.to_sdp().sends()) && codec.is_some();
        Some(TransportCmd::SetSender {
            mid, kind: t.kind, track: t.sender.track.clone().filter(|_| sends),
            encodings: t.sender.encodings.iter().enumerate()
                .map(|(i, e)| (e.parameters.clone(), t.codec_of(i, codecs).map(VideoLimits::of).unwrap_or_default())).collect(),
            audio: codec.and_then(|c| Some((AudioCodec::named(&c.name, c.clock_rate)?, sdp::event_type(codecs, c.clock_rate)))),
        })
    }

    /// `receiver.jitterBufferTarget` (WebRTC Extensions): how many ms media waits for what is late.
    pub fn set_jitter_buffer_target(&mut self, receiver_id: u64, target_ms: Option<f64>) -> Result<(), RtcError> {
        if target_ms.is_some_and(|ms| !(0.0..=4_000.0).contains(&ms)) {
            return Err(RtcError::RangeError("jitterBufferTarget is not from 0 to 4000".into()));
        }
        let Some(t) = self.transceivers.iter_mut().chain(&mut self.removed).find(|t| t.receiver.id == receiver_id) else { return Ok(()) };
        t.receiver.jitter_buffer_target = target_ms;
        if let Some(i) = self.transceivers.iter().position(|t| t.receiver.id == receiver_id) { self.sync_sender(i); }
        Ok(())
    }

    /// Takes transceivers out of the connection. Script may still hold them.
    pub(super) fn remove_transceivers(&mut self, which: impl Fn(&RtpTransceiver) -> bool) {
        let (over, live): (Vec<_>, Vec<_>) = std::mem::take(&mut self.transceivers).into_iter().partition(which);
        self.transceivers = live;
        for mut t in over {
            self.ending.extend(t.end());
            self.command(t.mid.take().map(|mid| TransportCmd::RemoveTransceiver { mid }));
            self.removed.push(t);
        }
    }
}

impl RtpTransceiver {
    /// W3C `transceiver.stop()`: no more media either way. The next offer tells the peer. Returns
    /// the remote track, which ends with the next task.
    pub(super) fn stop(&mut self) -> Arc<MediaStreamTrack> {
        self.stopped = true;
        self.direction = TransceiverDirection::Stopped;
        Arc::clone(&self.receiver.track)
    }

    /// Its section was refused, or it was rolled back: there is nothing left to negotiate.
    pub(super) fn end(&mut self) -> Option<Arc<MediaStreamTrack>> {
        self.current_direction = Some(TransceiverDirection::Stopped);
        (!self.stopped).then(|| self.stop())
    }

    pub(super) fn is_over(&self) -> bool { self.current_direction == Some(TransceiverDirection::Stopped) }

    /// Records whether the remote side sends. A track it stops sending goes quiet but stays live:
    /// the next offer may resume it.
    pub(super) fn announce_remote(&mut self, sends: bool) {
        if self.remote_track_announced == sends { return; }
        self.remote_track_announced = sends;
        self.receiver.track.expect_media(sends);
    }
}
