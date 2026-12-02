//! The browser's media endpoint for in-process calls. Its transport supplies directional keys.

use crate::{
    media::{AudioIn, AudioParams},
    rtp,
    srtp::{Session, SrtpError, SrtpKeys},
};
use std::io;

pub struct MediaClient {
    send: Session,
    hear: Session,
    audio_source: Option<u32>,
    feedback_source: Option<u32>,
    audio_seq: u16,
    video_seq: u16,
}

impl MediaClient {
    pub fn new(keys: &SrtpKeys) -> io::Result<Self> {
        let (key, salt) = keys.local();
        let send = Session::new(key, salt)?;
        let (key, salt) = keys.remote();
        Ok(Self {
            send, hear: Session::new(key, salt)?, audio_source: None, feedback_source: None,
            audio_seq: 65_400, video_seq: 65_000,
        })
    }

    pub fn audio(&mut self, params: AudioParams, timestamp: u32, marker: bool, payload: &[u8]) -> Result<Vec<u8>, SrtpError> {
        let mut plain = Vec::new();
        if !rtp::audio_packet(&mut plain, params.payload_type, self.audio_seq, timestamp, params.local_ssrc, marker, None, payload) {
            return Err(SrtpError::Malformed);
        }
        let packet = self.send.protect_rtp(&plain)?;
        self.audio_seq = self.audio_seq.wrapping_add(1);
        Ok(packet)
    }

    pub fn hear_audio(&mut self, datagram: &[u8]) -> Option<AudioIn> {
        let plain = self.hear.unprotect_rtp(datagram, |ssrc, _| {
            if self.audio_source.is_some() { return false }
            self.audio_source = Some(ssrc);
            if self.feedback_source == Some(ssrc) { self.feedback_source = None; }
            true
        }).ok()?;
        let header = rtp::parse(&plain)?;
        Some(AudioIn {
            seq: header.seq, timestamp: header.timestamp, marker: header.marker,
            payload: plain[header.payload.0..header.payload.1].to_vec(),
        })
    }

    pub fn feedback(&mut self, datagram: &[u8]) -> Option<Vec<u8>> {
        self.hear.unprotect_rtcp(datagram, |ssrc| {
            self.audio_source == Some(ssrc) || *self.feedback_source.get_or_insert(ssrc) == ssrc
        }).ok()
    }

    pub fn video(&mut self, picture: &rtp::AccessUnit, ssrc: u32) -> Result<Vec<Vec<u8>>, SrtpError> {
        rtp::packetize(&picture.data, picture.timestamp, &mut self.video_seq, ssrc, 1200)
            .iter().map(|packet| self.send.protect_rtp(packet)).collect()
    }
}
