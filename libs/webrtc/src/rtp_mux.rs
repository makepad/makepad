//! Multi-transceiver SRTP/SRTCP multiplexer (`RtpMux`, up to 32 transceivers) with
//! dynamic SSRC/MID routing, RFC 4588 RTX retransmission ring & unwrap, NACK/PLI/FIR/REMB,
//! and per-SSRC stats counters. Cleartext RTP is impossible: `RtpMux` requires `SrtpKeys`.

use crate::{
    rtcp::{self, InboundFeedback, Report, SenderInfo},
    rtp::{self, AccessUnit, Feedback, H264Receiver, H264_MTU},
    sdp_jsep::MediaKind,
    srtp::{Session as SrtpSession, SrtpKeys},
};
use std::{
    collections::{HashMap, VecDeque},
    io,
};

pub const MAX_TRANSCEIVERS: usize = 32;
pub const MAX_RTX_RING: usize = 512;
const RTCP_REPORT_INTERVAL_S: f64 = 5.0;

#[derive(Clone, Debug)]
pub struct TransceiverConfig {
    pub mid: String,
    pub kind: MediaKind,
    pub local_ssrc: u32,
    pub local_rtx_ssrc: Option<u32>,
    pub remote_ssrc: Option<u32>,
    pub remote_rtx_ssrc: Option<u32>,
    pub payload_type: u8,
    pub rtx_payload_type: Option<u8>,
    pub mid_ext_id: Option<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct OutboundRtpStats {
    pub mid: String,
    pub kind: MediaKindKind,
    pub ssrc: u32,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub frames_encoded: u64,
    pub keyframes_encoded: u64,
}

#[derive(Clone, Debug, Default)]
pub struct InboundRtpStats {
    pub mid: String,
    pub kind: MediaKindKind,
    pub ssrc: u32,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub bytes_received: u64,
    pub frames_decoded: u64,
    pub keyframes_decoded: u64,
    pub jitter: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MediaKindKind {
    #[default]
    Audio,
    Video,
}

impl From<MediaKind> for MediaKindKind {
    fn from(k: MediaKind) -> Self {
        match k {
            MediaKind::Video => Self::Video,
            _ => Self::Audio,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RtpMuxStats {
    pub outbound: Vec<OutboundRtpStats>,
    pub inbound: Vec<InboundRtpStats>,
}

#[derive(Clone, Debug)]
pub enum MuxEvent {
    VideoAccessUnit {
        mid: String,
        au: AccessUnit,
    },
    AudioPacket {
        mid: String,
        seq: u16,
        timestamp: u32,
        marker: bool,
        payload: Vec<u8>,
    },
    KeyframeRequested {
        mid: String,
    },
    Remb {
        bitrate_bps: u64,
        mids: Vec<String>,
    },
}

struct RtxRing {
    order: VecDeque<u16>,
    packets: HashMap<u16, Vec<u8>>,
}

impl Default for RtxRing {
    fn default() -> Self {
        Self {
            order: VecDeque::with_capacity(MAX_RTX_RING),
            packets: HashMap::with_capacity(MAX_RTX_RING),
        }
    }
}

impl RtxRing {
    fn insert(&mut self, seq: u16, plain_rtp: Vec<u8>) {
        if self.packets.contains_key(&seq) {
            self.packets.insert(seq, plain_rtp);
            return;
        }
        if self.order.len() >= MAX_RTX_RING {
            if let Some(old) = self.order.pop_front() {
                self.packets.remove(&old);
            }
        }
        self.order.push_back(seq);
        self.packets.insert(seq, plain_rtp);
    }

    fn get(&self, seq: u16) -> Option<&[u8]> {
        self.packets.get(&seq).map(Vec::as_slice)
    }
}

struct TransceiverState {
    cfg: TransceiverConfig,
    tx_seq: u16,
    rtx_seq: u16,
    fir_seq: u8,
    rtx_ring: RtxRing,
    video_rx: Option<H264Receiver>,
    last_audio_ts: Option<u32>,
    last_rtcp_s: f64,
    out_stats: OutboundRtpStats,
    in_stats: InboundRtpStats,
}

impl TransceiverState {
    fn new(cfg: TransceiverConfig) -> Self {
        let kk = MediaKindKind::from(cfg.kind);
        let out_stats = OutboundRtpStats {
            mid: cfg.mid.clone(),
            kind: kk,
            ssrc: cfg.local_ssrc,
            ..Default::default()
        };
        let in_stats = InboundRtpStats {
            mid: cfg.mid.clone(),
            kind: kk,
            ssrc: cfg.remote_ssrc.unwrap_or(0),
            ..Default::default()
        };
        let video_rx = (cfg.kind == MediaKind::Video).then(H264Receiver::default);
        Self {
            cfg,
            tx_seq: 1,
            rtx_seq: 1,
            fir_seq: 1,
            rtx_ring: RtxRing::default(),
            video_rx,
            last_audio_ts: None,
            last_rtcp_s: 0.0,
            out_stats,
            in_stats,
        }
    }
}

/// Mandatory-SRTP multi-transceiver media multiplexer (zero cleartext RTP paths).
pub struct RtpMux {
    tx_srtp: SrtpSession,
    rx_srtp: SrtpSession,
    transceivers: Vec<TransceiverState>,
    mid_to_idx: HashMap<String, usize>,
    remote_ssrc_to_idx: HashMap<u32, (usize, bool)>, // (idx, is_rtx)
    local_ssrc_to_idx: HashMap<u32, usize>,
    pending_tx: VecDeque<Vec<u8>>,
    audio_scratch: Vec<u8>,
}

impl RtpMux {
    /// Creates an `RtpMux` bound to negotiated DTLS-SRTP keys.
    pub fn new(keys: &SrtpKeys) -> io::Result<Self> {
        let (lk, ls) = keys.local();
        let (rk, rs) = keys.remote();
        Ok(Self {
            tx_srtp: SrtpSession::new(lk, ls)?,
            rx_srtp: SrtpSession::new(rk, rs)?,
            transceivers: Vec::new(),
            mid_to_idx: HashMap::new(),
            remote_ssrc_to_idx: HashMap::new(),
            local_ssrc_to_idx: HashMap::new(),
            pending_tx: VecDeque::new(),
            audio_scratch: Vec::with_capacity(1500),
        })
    }

    /// Registers or updates a transceiver (capped at `MAX_TRANSCEIVERS = 32`).
    pub fn upsert_transceiver(&mut self, cfg: TransceiverConfig) -> bool {
        if let Some(&idx) = self.mid_to_idx.get(&cfg.mid) {
            let tr = &mut self.transceivers[idx];
            if let Some(rs) = cfg.remote_ssrc {
                tr.cfg.remote_ssrc = Some(rs);
                tr.in_stats.ssrc = rs;
                self.remote_ssrc_to_idx.insert(rs, (idx, false));
            }
            if let Some(rr) = cfg.remote_rtx_ssrc {
                tr.cfg.remote_rtx_ssrc = Some(rr);
                self.remote_ssrc_to_idx.insert(rr, (idx, true));
            }
            tr.cfg.payload_type = cfg.payload_type;
            tr.cfg.rtx_payload_type = cfg.rtx_payload_type;
            tr.cfg.mid_ext_id = cfg.mid_ext_id;
            return true;
        }
        if self.transceivers.len() >= MAX_TRANSCEIVERS {
            return false;
        }
        let idx = self.transceivers.len();
        self.mid_to_idx.insert(cfg.mid.clone(), idx);
        self.local_ssrc_to_idx.insert(cfg.local_ssrc, idx);
        if let Some(rs) = cfg.remote_ssrc {
            self.remote_ssrc_to_idx.insert(rs, (idx, false));
        }
        if let Some(rr) = cfg.remote_rtx_ssrc {
            self.remote_ssrc_to_idx.insert(rr, (idx, true));
        }
        self.transceivers.push(TransceiverState::new(cfg));
        true
    }

    /// Drains queued protected SRTP/SRTCP packets (RTX retransmits, RTCP feedback).
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.pending_tx.pop_front()
    }

    /// Packetizes and SRTP-protects an Annex-B H.264 video access unit for `mid`.
    pub fn send_video(&mut self, mid: &str, timestamp: u32, au: &[u8], is_keyframe: bool) -> Vec<Vec<u8>> {
        let Some(&idx) = self.mid_to_idx.get(mid) else {
            return Vec::new();
        };
        let tr = &mut self.transceivers[idx];
        if tr.cfg.kind != MediaKind::Video {
            return Vec::new();
        }
        let mid_ext = tr.cfg.mid_ext_id.map(|id| (id, tr.cfg.mid.as_bytes()));
        let plain_packets = rtp::packetize_h264(
            au,
            tr.cfg.payload_type,
            timestamp,
            &mut tr.tx_seq,
            tr.cfg.local_ssrc,
            mid_ext,
            H264_MTU,
        );
        let mut protected = Vec::with_capacity(plain_packets.len());
        for plain in plain_packets {
            if let Some(hdr) = rtp::parse(&plain) {
                tr.rtx_ring.insert(hdr.seq, plain.clone());
            }
            if let Ok(enc) = self.tx_srtp.protect_rtp(&plain) {
                tr.out_stats.packets_sent = tr.out_stats.packets_sent.saturating_add(1);
                tr.out_stats.bytes_sent = tr.out_stats.bytes_sent.saturating_add(enc.len() as u64);
                protected.push(enc);
            }
        }
        if !protected.is_empty() {
            tr.out_stats.frames_encoded = tr.out_stats.frames_encoded.saturating_add(1);
            if is_keyframe {
                tr.out_stats.keyframes_encoded = tr.out_stats.keyframes_encoded.saturating_add(1);
            }
        }
        protected
    }

    /// Builds and SRTP-protects one Opus audio RTP packet for `mid`.
    pub fn send_audio(&mut self, mid: &str, timestamp: u32, marker: bool, opus_payload: &[u8]) -> Option<Vec<u8>> {
        let &idx = self.mid_to_idx.get(mid)?;
        let tr = &mut self.transceivers[idx];
        if tr.cfg.kind != MediaKind::Audio {
            return None;
        }
        let seq = tr.tx_seq;
        tr.tx_seq = tr.tx_seq.wrapping_add(1);
        let mid_ext = tr.cfg.mid_ext_id.map(|id| (id, tr.cfg.mid.as_bytes()));
        if !rtp::audio_packet(
            &mut self.audio_scratch,
            tr.cfg.payload_type,
            seq,
            timestamp,
            tr.cfg.local_ssrc,
            marker,
            mid_ext,
            opus_payload,
        ) {
            return None;
        }
        let enc = self.tx_srtp.protect_rtp(&self.audio_scratch).ok()?;
        tr.out_stats.packets_sent = tr.out_stats.packets_sent.saturating_add(1);
        tr.out_stats.bytes_sent = tr.out_stats.bytes_sent.saturating_add(enc.len() as u64);
        Some(enc)
    }

    /// Emits protected SRTCP PLI + FIR requesting an immediate keyframe for `mid`.
    pub fn request_keyframe(&mut self, mid: &str) {
        let Some(&idx) = self.mid_to_idx.get(mid) else { return; };
        let tr = &mut self.transceivers[idx];
        let Some(remote_ssrc) = tr.cfg.remote_ssrc else { return; };
        let local_ssrc = tr.cfg.local_ssrc;
        let fir_seq = tr.fir_seq;
        tr.fir_seq = tr.fir_seq.wrapping_add(1);
        let mut compound = rtcp::pli(local_ssrc, remote_ssrc);
        compound.extend_from_slice(&rtcp::fir(local_ssrc, remote_ssrc, fir_seq));
        if let Ok(enc) = self.tx_srtp.protect_rtcp(&compound) {
            self.pending_tx.push_back(enc);
        }
    }

    /// Processes an incoming SRTP or SRTCP datagram. Never panics on hostile bytes.
    pub fn receive_packet(&mut self, datagram: &[u8], now_s: f64) -> Vec<MuxEvent> {
        if rtp::is_rtcp(datagram) {
            return self.handle_srtcp(datagram);
        }
        self.handle_srtp(datagram, now_s)
    }

    fn handle_srtcp(&mut self, datagram: &[u8]) -> Vec<MuxEvent> {
        let Ok(plain) = self.rx_srtp.unprotect_rtcp(datagram, |_| true) else {
            return Vec::new();
        };
        let mut events = Vec::new();
        for fb in rtcp::parse_feedback(&plain) {
            match fb {
                InboundFeedback::Keyframe { media_ssrc } => {
                    if let Some(&idx) = self.local_ssrc_to_idx.get(&media_ssrc) {
                        events.push(MuxEvent::KeyframeRequested {
                            mid: self.transceivers[idx].cfg.mid.clone(),
                        });
                    }
                }
                InboundFeedback::Nack { media_ssrc, lost_seqs } => {
                    if let Some(&idx) = self.local_ssrc_to_idx.get(&media_ssrc) {
                        self.retransmit_nacked(idx, &lost_seqs);
                    }
                }
                InboundFeedback::Remb { bitrate_bps, media_ssrcs } => {
                    let mids: Vec<String> = media_ssrcs
                        .iter()
                        .filter_map(|s| self.local_ssrc_to_idx.get(s))
                        .map(|&i| self.transceivers[i].cfg.mid.clone())
                        .collect();
                    events.push(MuxEvent::Remb { bitrate_bps, mids });
                }
            }
        }
        events
    }

    fn retransmit_nacked(&mut self, idx: usize, lost_seqs: &[u16]) {
        for &seq in lost_seqs.iter().take(32) {
            let Some(orig) = self.transceivers[idx].rtx_ring.get(seq).map(ToOwned::to_owned) else {
                continue;
            };
            let tr = &mut self.transceivers[idx];
            if let (Some(rtx_ssrc), Some(rtx_pt)) = (tr.cfg.local_rtx_ssrc, tr.cfg.rtx_payload_type) {
                if let Some(rtx_plain) = wrap_rtx_packet(&orig, rtx_pt, tr.rtx_seq, rtx_ssrc) {
                    tr.rtx_seq = tr.rtx_seq.wrapping_add(1);
                    if let Ok(enc) = self.tx_srtp.protect_rtp(&rtx_plain) {
                        if self.pending_tx.len() < 128 {
                            self.pending_tx.push_back(enc);
                        }
                    }
                }
            } else if let Ok(enc) = self.tx_srtp.protect_rtp(&orig) {
                if self.pending_tx.len() < 128 {
                    self.pending_tx.push_back(enc);
                }
            }
        }
    }

    fn handle_srtp(&mut self, datagram: &[u8], now_s: f64) -> Vec<MuxEvent> {
        let Ok(plain) = self.rx_srtp.unprotect_rtp(datagram, |_, _| true) else {
            return Vec::new();
        };
        let Some(hdr) = rtp::parse(&plain) else {
            return Vec::new();
        };
        // Route by known remote SSRC, falling back to RFC 8285 MID header extension or payload type.
        let (idx, is_rtx) = if let Some(&entry) = self.remote_ssrc_to_idx.get(&hdr.ssrc) {
            entry
        } else if let Some((found_idx, rtx)) = self.resolve_dynamic_source(&plain, hdr) {
            self.remote_ssrc_to_idx.insert(hdr.ssrc, (found_idx, rtx));
            if !rtx {
                self.transceivers[found_idx].cfg.remote_ssrc = Some(hdr.ssrc);
                self.transceivers[found_idx].in_stats.ssrc = hdr.ssrc;
            } else {
                self.transceivers[found_idx].cfg.remote_rtx_ssrc = Some(hdr.ssrc);
            }
            (found_idx, rtx)
        } else {
            return Vec::new();
        };

        let tr = &mut self.transceivers[idx];
        tr.in_stats.packets_received = tr.in_stats.packets_received.saturating_add(1);
        tr.in_stats.bytes_received = tr.in_stats.bytes_received.saturating_add(datagram.len() as u64);

        let effective_plain;
        let packet_ref = if is_rtx {
            let Some(base_ssrc) = tr.cfg.remote_ssrc else { return Vec::new(); };
            let Some(unwrapped) = unwrap_rtx_packet(&plain, hdr, tr.cfg.payload_type, base_ssrc) else {
                return Vec::new();
            };
            effective_plain = unwrapped;
            &effective_plain
        } else {
            &plain
        };

        match tr.cfg.kind {
            MediaKind::Video => {
                let mut events = Vec::new();
                if let Some(rx) = tr.video_rx.as_mut() {
                    let aus = rx.push(packet_ref, now_s);
                    tr.in_stats.packets_lost = rx.lost;
                    for au in aus {
                        tr.in_stats.frames_decoded = tr.in_stats.frames_decoded.saturating_add(1);
                        if au.keyframe {
                            tr.in_stats.keyframes_decoded = tr.in_stats.keyframes_decoded.saturating_add(1);
                        }
                        events.push(MuxEvent::VideoAccessUnit {
                            mid: tr.cfg.mid.clone(),
                            au,
                        });
                    }
                }
                events
            }
            MediaKind::Audio => {
                let Some(ahdr) = rtp::parse(packet_ref) else { return Vec::new(); };
                tr.last_audio_ts = Some(ahdr.timestamp);
                let payload = packet_ref.get(ahdr.payload.0..ahdr.payload.1).unwrap_or_default().to_vec();
                vec![MuxEvent::AudioPacket {
                    mid: tr.cfg.mid.clone(),
                    seq: ahdr.seq,
                    timestamp: ahdr.timestamp,
                    marker: ahdr.marker,
                    payload,
                }]
            }
            MediaKind::Application => Vec::new(),
        }
    }

    fn resolve_dynamic_source(&self, plain: &[u8], hdr: rtp::RtpHeader) -> Option<(usize, bool)> {
        // 1. Check RFC 8285 MID extension against every transceiver's negotiated mid_ext_id.
        for (i, tr) in self.transceivers.iter().enumerate() {
            if let Some(ext_id) = tr.cfg.mid_ext_id {
                if let Some(mid_bytes) = rtp::parse_mid(plain, ext_id) {
                    if mid_bytes == tr.cfg.mid.as_bytes() {
                        let is_rtx = tr.cfg.rtx_payload_type == Some(hdr.payload_type);
                        return Some((i, is_rtx));
                    }
                }
            }
        }
        // 2. Fallback: match unique payload type when MID extension was absent.
        for (i, tr) in self.transceivers.iter().enumerate() {
            if tr.cfg.rtx_payload_type == Some(hdr.payload_type) {
                return Some((i, true));
            }
            if tr.cfg.payload_type == hdr.payload_type && tr.cfg.remote_ssrc.is_none() {
                return Some((i, false));
            }
        }
        None
    }

    /// Periodic poll for H.264 reorder timeouts, NACK/PLI feedback, and compound SR/RR reports.
    pub fn poll_periodic(&mut self, now_s: f64) -> Vec<MuxEvent> {
        let mut events = Vec::new();
        for idx in 0..self.transceivers.len() {
            let local_ssrc = self.transceivers[idx].cfg.local_ssrc;
            let remote_ssrc = self.transceivers[idx].cfg.remote_ssrc;
            let mid = self.transceivers[idx].cfg.mid.clone();
            let (aus, feedback) = {
                let tr = &mut self.transceivers[idx];
                if let Some(rx) = tr.video_rx.as_mut() {
                    let aus = rx.poll(now_s);
                    tr.in_stats.packets_lost = rx.lost;
                    let fb = rx.feedback(now_s);
                    (aus, fb)
                } else {
                    (Vec::new(), Vec::new())
                }
            };
            for au in aus {
                self.transceivers[idx].in_stats.frames_decoded += 1;
                if au.keyframe {
                    self.transceivers[idx].in_stats.keyframes_decoded += 1;
                }
                events.push(MuxEvent::VideoAccessUnit { mid: mid.clone(), au });
            }
            if let Some(r_ssrc) = remote_ssrc {
                for fb in feedback {
                    let pkt = match fb {
                        Feedback::Nack(seqs) => rtcp::nack(local_ssrc, r_ssrc, &seqs),
                        Feedback::Pli => rtcp::pli(local_ssrc, r_ssrc),
                    };
                    if let Ok(enc) = self.tx_srtp.protect_rtcp(&pkt) {
                        self.pending_tx.push_back(enc);
                    }
                }
            }
            if now_s - self.transceivers[idx].last_rtcp_s >= RTCP_REPORT_INTERVAL_S {
                self.transceivers[idx].last_rtcp_s = now_s;
                let tr = &self.transceivers[idx];
                let sender = (tr.out_stats.packets_sent > 0).then(|| SenderInfo {
                    ntp: ((now_s.max(0.0) as u64) << 32),
                    timestamp: tr.last_audio_ts.unwrap_or(0),
                    packets: tr.out_stats.packets_sent as u32,
                    octets: tr.out_stats.bytes_sent as u32,
                });
                let block = remote_ssrc.map(|source| Report {
                    source,
                    cumulative_lost: tr.in_stats.packets_lost as u32,
                    highest_seq: tr.video_rx.as_ref().and_then(H264Receiver::highest).unwrap_or(0) as u32,
                    ..Report::default()
                });
                let rtcp_pkt = rtcp::audio_report(local_ssrc, sender, block);
                if let Ok(enc) = self.tx_srtp.protect_rtcp(&rtcp_pkt) {
                    self.pending_tx.push_back(enc);
                }
            }
        }
        events
    }

    pub fn stats_snapshot(&self) -> RtpMuxStats {
        RtpMuxStats {
            outbound: self.transceivers.iter().map(|t| t.out_stats.clone()).collect(),
            inbound: self.transceivers.iter().map(|t| t.in_stats.clone()).collect(),
        }
    }
}

/// RFC 4588 §4: wraps a plain RTP packet into an RTX packet (2-byte OSN prepended to payload).
fn wrap_rtx_packet(orig: &[u8], rtx_pt: u8, rtx_seq: u16, rtx_ssrc: u32) -> Option<Vec<u8>> {
    let hdr = rtp::parse(orig)?;
    let payload = orig.get(hdr.payload.0..hdr.payload.1)?;
    let mut out = Vec::with_capacity(14 + payload.len());
    out.push(0x80);
    out.push((rtx_pt & 0x7f) | (u8::from(hdr.marker) << 7));
    out.extend_from_slice(&rtx_seq.to_be_bytes());
    out.extend_from_slice(&hdr.timestamp.to_be_bytes());
    out.extend_from_slice(&rtx_ssrc.to_be_bytes());
    out.extend_from_slice(&hdr.seq.to_be_bytes()); // 2-byte Original Sequence Number (OSN)
    out.extend_from_slice(payload);
    Some(out)
}

/// RFC 4588 §4: unwraps an RTX packet back into its original base RTP packet.
fn unwrap_rtx_packet(rtx: &[u8], hdr: rtp::RtpHeader, base_pt: u8, base_ssrc: u32) -> Option<Vec<u8>> {
    let body = rtx.get(hdr.payload.0..hdr.payload.1)?;
    if body.len() < 2 {
        return None;
    }
    let osn = u16::from_be_bytes([body[0], body[1]]);
    let orig_payload = &body[2..];
    let mut out = Vec::with_capacity(12 + orig_payload.len());
    out.push(0x80);
    out.push((base_pt & 0x7f) | (u8::from(hdr.marker) << 7));
    out.extend_from_slice(&osn.to_be_bytes());
    out.extend_from_slice(&hdr.timestamp.to_be_bytes());
    out.extend_from_slice(&base_ssrc.to_be_bytes());
    out.extend_from_slice(orig_payload);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;

    #[test]
    fn rtp_mux_rtx_and_mid_dynamic_routing() {
        let raw = [0x42u8; 60];
        let keys_a = SrtpKeys::split(Secret(raw), false);
        let keys_b = SrtpKeys::split(Secret(raw), true);
        let mut a = RtpMux::new(&keys_a).unwrap();
        let mut b = RtpMux::new(&keys_b).unwrap();

        assert!(a.upsert_transceiver(TransceiverConfig {
            mid: "1".into(),
            kind: MediaKind::Video,
            local_ssrc: 1001,
            local_rtx_ssrc: Some(1002),
            remote_ssrc: Some(2001),
            remote_rtx_ssrc: Some(2002),
            payload_type: 102,
            rtx_payload_type: Some(103),
            mid_ext_id: Some(1),
        }));
        // Receiver starts with unknown remote_ssrc to exercise dynamic MID latching.
        assert!(b.upsert_transceiver(TransceiverConfig {
            mid: "1".into(),
            kind: MediaKind::Video,
            local_ssrc: 2001,
            local_rtx_ssrc: Some(2002),
            remote_ssrc: None,
            remote_rtx_ssrc: None,
            payload_type: 102,
            rtx_payload_type: Some(103),
            mid_ext_id: Some(1),
        }));

        // Construct a synthetic H.264 IDR keyframe (SPS + PPS + IDR > 1 MTU to force multiple packets).
        let mut au = Vec::new();
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        au.extend(std::iter::repeat(0xAAu8).take(2200));

        let pkts = a.send_video("1", 90_000, &au, true);
        assert!(pkts.len() >= 2, "keyframe splits across >= 2 RTP packets");
        // Deliver first and last packet, drop packet[1] to trigger NACK -> RTX recovery!
        for (i, p) in pkts.iter().enumerate() {
            if i == 1 {
                continue;
            }
            let _ = b.receive_packet(p, 0.1);
        }
        let _ = b.poll_periodic(0.11);
        let nack_pkt = b.poll_transmit().expect("receiver emits NACK for dropped packet");
        let _ = a.receive_packet(&nack_pkt, 0.12);
        let rtx_pkt = a.poll_transmit().expect("sender emits RFC 4588 RTX retransmit");
        let recovered = b.receive_packet(&rtx_pkt, 0.13);
        assert!(
            recovered.iter().any(|e| matches!(e, MuxEvent::VideoAccessUnit { mid, au } if mid == "1" && au.keyframe)),
            "RTX recovery completes the keyframe access unit"
        );
    }
}
