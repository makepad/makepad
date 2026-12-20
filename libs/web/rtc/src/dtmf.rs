//! W3C `RTCDTMFSender`: key presses, sent as RFC 4733 events in the stream of a sender's audio.
//!
//! The page's clock decides when a tone starts and the transport thread plays it, so the timer of
//! one tone, its length and the gap after it, is the caller's.

use super::RtcPeerConnection;
use crate::{peer_state::PeerConnectionState, sdp, transport::TransportCmd, RtcError, RtpTransceiver};
use std::collections::VecDeque;

/// The keys by their RFC 4733 event codes.
const KEYS: &str = "0123456789*#ABCD";
const PAUSE: char = ',';
const PAUSE_MS: u32 = 2_000;
const PACKET_MS: u32 = 20;
/// RFC 4733 section 2.5.1.3: the 16 bits of a duration hold little more than this at 48 kHz, so a
/// longer tone is sent in segments.
const SEGMENT_MS: u32 = 1_000;
/// In -dBm0.
const VOLUME: u8 = 10;

/// What script asked one sender to play and is still to come.
#[derive(Clone, Default)]
pub(crate) struct ToneBuffer {
    tones: VecDeque<char>,
    duration_ms: u32,
    gap_ms: u32,
    scheduled: bool,
}

/// One step of the playout: the `tonechange` event to fire now, and when the next step is due.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToneChange {
    /// Empty when all tones were played.
    pub tone: String,
    pub next_in_ms: Option<u32>,
}

impl RtcPeerConnection {
    fn plays_dtmf(&self, t: &RtpTransceiver) -> bool {
        let (codecs, _) = self.negotiated(t, true);
        self.connection_state == PeerConnectionState::Connected && !t.stopped && t.sender.track.is_some()
            && t.current_direction.is_some_and(|d| d.to_sdp().sends())
            && t.sender.encodings.first().is_some_and(|e| e.parameters.active)
            && t.codec_of(0, &codecs).is_some_and(|c| sdp::event_type(&codecs, c.clock_rate).is_some())
    }

    /// W3C `dtmf.canInsertDTMF` of a sender.
    pub fn can_insert_dtmf(&self, sender_id: u64) -> bool {
        self.transceivers.iter().any(|t| t.sender.id == sender_id && self.plays_dtmf(t))
    }

    /// W3C `dtmf.toneBuffer` of a sender.
    pub fn tone_buffer(&self, sender_id: u64) -> String {
        self.transceivers.iter().chain(&self.removed).find(|t| t.sender.id == sender_id)
            .map_or_else(String::new, |t| t.sender.tones.tones.iter().collect())
    }

    /// W3C `dtmf.insertDTMF(tones, duration, interToneGap)`. Returns whether the caller has to
    /// `play_tone` in a task of its own; otherwise one is already due.
    pub fn insert_dtmf(&mut self, sender_id: u64, tones: &str, duration_ms: u32, gap_ms: u32) -> Result<bool, RtcError> {
        if !self.can_insert_dtmf(sender_id) { return Err(RtcError::InvalidStateError("the sender cannot send tones now".into())); }
        let tones: VecDeque<char> = tones.chars().map(|c| c.to_ascii_uppercase()).collect();
        if let Some(odd) = tones.iter().find(|c| **c != PAUSE && !KEYS.contains(**c)) {
            return Err(RtcError::InvalidCharacterError(format!("{odd:?} is not a tone")));
        }
        let Some(t) = self.transceivers.iter_mut().find(|t| t.sender.id == sender_id) else { return Ok(false) };
        let buffer = &mut t.sender.tones;
        (buffer.duration_ms, buffer.gap_ms) = (duration_ms.clamp(40, 6_000), gap_ms.clamp(30, 6_000));
        buffer.tones = tones;
        Ok(!buffer.tones.is_empty() && !std::mem::replace(&mut buffer.scheduled, true))
    }

    /// Plays the next tone of a sender. `None` once it cannot send any more.
    pub fn play_tone(&mut self, sender_id: u64) -> Option<ToneChange> {
        let able = self.can_insert_dtmf(sender_id);
        let t = self.transceivers.iter_mut().chain(&mut self.removed).find(|t| t.sender.id == sender_id)?;
        let buffer = &mut t.sender.tones;
        buffer.scheduled = false;
        if !able { return None; }
        let Some(key) = buffer.tones.pop_front() else { return Some(ToneChange { tone: String::new(), next_in_ms: None }) };
        buffer.scheduled = true;
        let tone = KEYS.find(key).map(|event| Tone { event: event as u8, duration_ms: buffer.duration_ms, gap_ms: buffer.gap_ms });
        let next_in_ms = Some(tone.map_or(PAUSE_MS, |t| t.duration_ms + t.gap_ms));
        let cmd = tone.and_then(|tone| Some(TransportCmd::PlayTone { mid: t.mid.clone()?, tone }));
        self.command(cmd);
        Some(ToneChange { tone: key.into(), next_in_ms })
    }
}

/// One key press and the silence after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tone {
    pub event: u8,
    pub duration_ms: u32,
    pub gap_ms: u32,
}

struct Sounding {
    tone: Tone,
    began_ms: u64,
    /// RTP time, of the whole tone.
    timestamp: u32,
    per_ms: u32,
    /// Where in the tone the segment starts that is being sent, and how far the peer knows.
    segment_ms: u32,
    told_ms: u32,
}

/// Sends the tones of one audio sender, each after the one before.
#[derive(Default)]
pub(crate) struct TonePlayer {
    waiting: VecDeque<Tone>,
    sounding: Option<Sounding>,
    quiet_until_ms: u64,
}

impl TonePlayer {
    pub fn play(&mut self, tone: Tone) { self.waiting.push_back(tone); }

    pub fn stop(&mut self) { (self.sounding, self.waiting) = (None, VecDeque::new()); }

    /// Sends what is due as `send(timestamp, marker, payload)`. Returns whether a tone takes the
    /// place of the audio, whose RTP time `rtp_ts` goes on behind it.
    pub fn step(&mut self, now_ms: u64, rtp_ts: &mut u32, clock_rate: u32, mut send: impl FnMut(u32, bool, [u8; 4])) -> bool {
        if self.sounding.is_none() && now_ms >= self.quiet_until_ms {
            self.sounding = self.waiting.pop_front()
                .map(|tone| Sounding { tone, began_ms: now_ms, timestamp: *rtp_ts, per_ms: clock_rate / 1000, segment_ms: 0, told_ms: 0 });
        }
        let Some(s) = &mut self.sounding else { return false };
        let mut tell = |s: &Sounding, until_ms: u32, end: bool| {
            let [high, low] = (((until_ms - s.segment_ms) * s.per_ms) as u16).to_be_bytes();
            let timestamp = s.timestamp.wrapping_add(s.segment_ms * s.per_ms);
            send(timestamp, s.told_ms == 0, [s.tone.event, u8::from(end) << 7 | VOLUME, high, low]);
        };
        let sounded = u32::try_from(now_ms.saturating_sub(s.began_ms)).unwrap_or(u32::MAX).min(s.tone.duration_ms);
        while sounded - s.segment_ms > SEGMENT_MS {
            tell(s, s.segment_ms + SEGMENT_MS, false);
            s.segment_ms += SEGMENT_MS;
            s.told_ms = s.segment_ms;
        }
        if sounded == s.tone.duration_ms {
            // The end is told three times, as any of them may get lost.
            for _ in 0..3 {
                tell(s, sounded, true);
                s.told_ms = sounded;
            }
            let end = s.timestamp.wrapping_add(sounded * s.per_ms);
            if (end.wrapping_sub(*rtp_ts) as i32) > 0 { *rtp_ts = end; }
            self.quiet_until_ms = now_ms + u64::from(s.tone.gap_ms);
            self.sounding = None;
        } else if sounded - s.told_ms >= PACKET_MS {
            tell(s, sounded, false);
            s.told_ms = sounded;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_is_told_every_20_ms_and_its_end_three_times() {
        let mut player = TonePlayer::default();
        let mut rtp_ts = 1_000;
        let mut step = |player: &mut TonePlayer, now| {
            let mut sent = Vec::new();
            let plays = player.step(now, &mut rtp_ts, 8_000, |ts, marker, [event, flags, a, b]| {
                sent.push((ts, marker, event, flags >> 7 == 1, u16::from_be_bytes([a, b]) / 8));
            });
            (plays, sent)
        };
        assert_eq!(step(&mut player, 0), (false, vec![]));
        player.play(Tone { event: 5, duration_ms: 50, gap_ms: 30 });
        player.play(Tone { event: 11, duration_ms: 2_100, gap_ms: 30 });
        assert_eq!(step(&mut player, 100), (true, vec![]));
        assert_eq!(step(&mut player, 124), (true, vec![(1_000, true, 5, false, 24)]));
        assert_eq!(step(&mut player, 132), (true, vec![]));
        assert_eq!(step(&mut player, 152), (true, vec![(1_000, false, 5, true, 50); 3]));
        assert_eq!(step(&mut player, 160), (false, vec![]), "the gap has the audio back");
        // The next one starts where the first ended, and outlasts two segments.
        assert_eq!(step(&mut player, 182), (true, vec![]));
        assert_eq!(step(&mut player, 1_170), (true, vec![(1_400, true, 11, false, 988)]));
        assert_eq!(step(&mut player, 1_190), (true, vec![(1_400, false, 11, false, 1_000)]));
        assert_eq!(step(&mut player, 2_282), (true, [vec![(9_400, false, 11, false, 1_000)], vec![(17_400, false, 11, true, 100); 3]].concat()));
        player.play(Tone { event: 1, duration_ms: 40, gap_ms: 30 });
        player.stop();
        assert_eq!(step(&mut player, 3_000), (false, vec![]));
    }
}
