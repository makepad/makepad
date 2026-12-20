//! `getStats`: what the transport thread counts, and the objects of W3C webrtc-stats made of that
//! and of what the connection negotiated.

use super::RtcPeerConnection;
use crate::{
    datachannel::DataChannelMeta,
    paths::{LocalCandidate, PairStats, Traffic},
    peer_state::{
        DataChannelState, DtlsTransportState, RtcStatEntry, RtcStatsReport, RtpTransceiver,
    },
    stream::{TrackId, TrackKind},
    RtcError,
};
use makepad_network::digest::base64_encode;
use makepad_webrtc::{
    dtls12::format_sdp_fingerprint,
    ice_full::{CandidateKind, IceCandidate, IceRole, PairState},
    rtp_mux::{InboundRtpStats, OutboundRtpStats, RtpMuxStats},
};
use std::time::{SystemTime, UNIX_EPOCH};

/// The track of a sender, before it is encoded.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SourceStats {
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub frames_per_second: f64,
    /// 1.0 is the loudest there can be.
    pub audio_level: f64,
    pub total_audio_energy: f64,
    pub total_samples: u64,
}

impl SourceStats {
    /// Counts `samples` of audio at 48 kHz.
    pub fn hear(&mut self, level: f64, samples: usize) {
        self.audio_level = level;
        self.total_audio_energy += level * level * samples as f64 / 48_000.0;
        self.total_samples += samples as u64;
    }

    fn samples_duration(&self) -> f64 { self.total_samples as f64 / 48_000.0 }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EncoderStats {
    pub rid: Option<String>,
    pub active: bool,
    pub width: u32,
    pub height: u32,
    pub frames_per_second: f64,
    pub total_encode_time: f64,
    pub target_bitrate: u64,
}

/// What became of the media of one receiver.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReceiverStats {
    pub frames_decoded: u64,
    pub keyframes_decoded: u64,
    pub frames_dropped: u64,
    pub width: u32,
    pub height: u32,
    pub frames_per_second: f64,
    pub total_decode_time: f64,
    pub packets_discarded: u64,
    pub concealed_samples: u64,
    pub concealment_events: u64,
    /// The seconds that samples, or pictures, waited to be played, all together, those the app
    /// asked for, and how many there were.
    pub jitter_buffer_delay: f64,
    pub jitter_buffer_target_delay: f64,
    pub jitter_buffer_emitted: u64,
    pub audio: SourceStats,
}

impl ReceiverStats {
    /// Counts `count` samples or pictures that waited `waited_ms`, of which `target_ms` were asked for.
    pub fn wait(&mut self, waited_ms: u64, target_ms: u64, count: u64) {
        self.jitter_buffer_delay += waited_ms as f64 * count as f64 / 1000.0;
        self.jitter_buffer_target_delay += target_ms as f64 * count as f64 / 1000.0;
        self.jitter_buffer_emitted += count;
    }
}

/// What the transport thread publishes. The lists of media name the section.
#[derive(Clone, Default)]
pub(crate) struct TransportStats {
    /// When this was: on the clock of the thread, in seconds, and on the wall, in ms.
    pub at_s: f64,
    pub wall_ms: f64,
    pub ice_role: Option<IceRole>,
    pub remote_certificate: Option<Vec<u8>>,
    /// Everything on the socket, and media and data alone.
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub traffic: Traffic,
    pub pairs: Vec<PairStats>,
    pub pair_changes: u64,
    pub local_candidates: Vec<LocalCandidate>,
    pub rtp: RtpMuxStats,
    pub sources: Vec<(String, SourceStats)>,
    pub encoders: Vec<(String, EncoderStats)>,
    pub receivers: Vec<(String, ReceiverStats)>,
    pub channels: Vec<DataChannelMeta>,
}

impl TransportStats {
    fn of<'a, T>(list: &'a [(String, T)], mid: &str) -> Option<&'a T> { list.iter().find(|(m, _)| m == mid).map(|(_, v)| v) }

    /// The wall time of a moment on the clock of the thread.
    pub(super) fn wall(&self, at_s: f64) -> f64 { self.wall_ms - (self.at_s - at_s) * 1000.0 }

    pub(super) fn inbound(&self, mid: &str) -> Option<&InboundRtpStats> { self.rtp.inbound.iter().find(|i| i.mid == mid) }

    /// The candidate the packets of a pair leave from.
    pub(super) fn local_candidate_of(&self, pair: &PairStats) -> Option<&LocalCandidate> {
        let list = &self.local_candidates;
        list.iter().find(|c| (c.candidate.kind == CandidateKind::Relay) == pair.relayed).or(list.first())
    }
}

pub(crate) fn wall_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

#[derive(Clone, Debug, PartialEq)]
pub enum StatsValue {
    Bool(bool),
    Number(f64),
    Text(String),
}

impl From<bool> for StatsValue { fn from(v: bool) -> Self { Self::Bool(v) } }
impl From<f64> for StatsValue { fn from(v: f64) -> Self { Self::Number(v) } }
impl From<u64> for StatsValue { fn from(v: u64) -> Self { Self::Number(v as f64) } }
impl From<u32> for StatsValue { fn from(v: u32) -> Self { Self::Number(v.into()) } }
impl From<String> for StatsValue { fn from(v: String) -> Self { Self::Text(v) } }
impl From<&str> for StatsValue { fn from(v: &str) -> Self { Self::Text(v.into()) } }

/// One `RTCStats` dictionary: its members under the names script knows them by.
#[derive(Clone, Debug, PartialEq)]
pub struct RtcStats {
    pub id: String,
    /// `RTCStatsType`.
    pub kind: &'static str,
    /// Milliseconds since the Unix epoch.
    pub timestamp: f64,
    pub members: Vec<(&'static str, StatsValue)>,
}

impl RtcStats {
    fn new(id: impl Into<String>, kind: &'static str, timestamp: f64) -> Self {
        Self { id: id.into(), kind, timestamp, members: Vec::new() }
    }

    fn with(mut self, name: &'static str, value: impl Into<StatsValue>) -> Self {
        self.members.push((name, value.into()));
        self
    }

    /// Adds what is known. Script finds no member for the rest.
    fn known(mut self, name: &'static str, value: Option<impl Into<StatsValue>>) -> Self {
        self.members.extend(value.map(|v| (name, v.into())));
        self
    }

    pub fn get(&self, name: &str) -> Option<&StatsValue> { self.members.iter().find(|(n, _)| *n == name).map(|(_, v)| v) }

    /// The ids of the objects this one refers to.
    fn references(&self) -> impl Iterator<Item = &str> {
        self.members.iter().filter(|(name, _)| name.ends_with("Id")).filter_map(|(_, v)| match v {
            StatsValue::Text(id) => Some(id.as_str()),
            _ => None,
        })
    }
}

/// What `getStats(track)` is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatsSelector {
    Sender(u64),
    Receiver(u64),
}

const TRANSPORT_ID: &str = "T01";

fn letter(kind: TrackKind) -> char { if kind == TrackKind::Video { 'V' } else { 'A' } }

fn pair_state(state: PairState) -> &'static str {
    match state {
        PairState::Waiting => "waiting",
        PairState::InProgress => "in-progress",
        PairState::Succeeded => "succeeded",
        PairState::Failed => "failed",
    }
}

fn certificate(der: &[u8], timestamp: f64) -> RtcStats {
    let fingerprint = format_sdp_fingerprint(&makepad_network::digest::sha256_hash(der));
    RtcStats::new(format!("CF{fingerprint}"), "certificate", timestamp)
        .with("fingerprint", fingerprint).with("fingerprintAlgorithm", "sha-256").with("base64Certificate", base64_encode(der))
}

fn candidate(id: String, kind: &'static str, c: &IceCandidate, timestamp: f64) -> RtcStats {
    // Script does not learn an address from statistics that nobody told it.
    let address = c.mdns_host.clone().or_else(|| (c.kind != CandidateKind::Prflx).then(|| c.addr.ip().to_string()));
    RtcStats::new(id, kind, timestamp).with("transportId", TRANSPORT_ID).known("address", address)
        .with("port", u32::from(c.addr.port())).with("protocol", "udp").with("candidateType", c.kind.as_sdp())
        .with("priority", c.priority).with("foundation", c.foundation.clone())
}

/// One stream a transceiver sends, whether a packet went out yet or not.
struct Outbound<'a> {
    t: &'a RtpTransceiver,
    mid: &'a str,
    layer: usize,
    ssrc: u32,
    counted: Option<&'a OutboundRtpStats>,
}

impl Outbound<'_> {
    fn id(&self) -> String { format!("OT01{}{}", letter(self.t.kind), self.ssrc) }
}

impl RtcPeerConnection {
    fn outbound<'a>(&'a self, stats: &'a TransportStats) -> impl Iterator<Item = Outbound<'a>> {
        let sending = self.transceivers.iter().filter(|t| t.has_sent && !t.is_over());
        sending.filter_map(|t| Some((t, t.mid.as_deref()?))).flat_map(move |(t, mid)| {
            t.sender.encodings.iter().enumerate().map(move |(layer, e)| Outbound {
                t, mid, layer, ssrc: e.ssrc, counted: stats.rtp.outbound.iter().find(|o| o.ssrc == e.ssrc),
            })
        })
    }

    /// The connection's counters in short. `stats` has all that script can ask for.
    pub fn get_stats(&self) -> RtcStatsReport {
        let mut counted = self.transport_stats.borrow_mut();
        let stats = counted.latest();
        let mut entries = vec![RtcStatEntry::Transport {
            id: TRANSPORT_ID.into(), dtls_state: self.dtls_state, bytes_sent: stats.bytes_sent, bytes_received: stats.bytes_received,
        }];
        if let Some(p) = stats.pairs.iter().find(|p| p.selected).or(stats.pairs.first()) {
            entries.push(RtcStatEntry::CandidatePair {
                id: p.id(), state: pair_state(p.info.state).into(), nominated: p.info.nominated,
                bytes_sent: stats.bytes_sent, bytes_received: stats.bytes_received,
                current_round_trip_time: p.info.checks.current_rtt_ms.map(|ms| ms as f64 / 1000.0),
                available_outgoing_bitrate: None,
            });
        }
        for o in self.outbound(stats) {
            let c = o.counted.cloned().unwrap_or_default();
            entries.push(RtcStatEntry::OutboundRtp {
                id: o.id(), kind: o.t.kind, ssrc: o.ssrc, packets_sent: c.packets_sent, bytes_sent: c.bytes_sent,
                frames_encoded: c.frames_encoded, keyframes_encoded: c.keyframes_encoded,
            });
        }
        for t in &self.transceivers {
            let Some((mid, i)) = t.mid.as_deref().and_then(|mid| Some((mid, stats.inbound(mid)?))) else { continue };
            let decoded = TransportStats::of(&stats.receivers, mid).copied().unwrap_or_default();
            entries.push(RtcStatEntry::InboundRtp {
                id: format!("IT01{}{}", letter(t.kind), i.ssrc), kind: t.kind, ssrc: i.ssrc, packets_received: i.packets_received,
                packets_lost: i.packets_lost.max(0) as u64, bytes_received: i.bytes_received,
                frames_decoded: decoded.frames_decoded, keyframes_decoded: decoded.keyframes_decoded, jitter: i.jitter,
            });
        }
        for c in self.data_channels.values() {
            let counted = stats.channels.iter().find(|m| m.id == c.id).unwrap_or(c);
            entries.push(RtcStatEntry::DataChannel {
                id: format!("D{}", c.id.0), label: c.label.clone(), state: c.state,
                messages_sent: counted.messages_sent, bytes_sent: counted.bytes_sent,
                messages_received: counted.messages_received, bytes_received: counted.bytes_received,
            });
        }
        RtcStatsReport { timestamp_ms: (stats.at_s * 1000.0) as u64, entries }
    }

    /// W3C `getStats(track)`: the one sender or receiver that has the track.
    pub fn stats_selector(&self, track: TrackId) -> Result<StatsSelector, RtcError> {
        let senders = self.transceivers.iter().filter(|t| t.sender.track.as_ref().is_some_and(|s| s.id() == track)).map(|t| StatsSelector::Sender(t.sender.id));
        let receivers = self.transceivers.iter().filter(|t| t.receiver.track.id() == track).map(|t| StatsSelector::Receiver(t.receiver.id));
        let mut found = senders.chain(receivers);
        match (found.next(), found.next()) {
            (Some(one), None) => Ok(one),
            (None, _) => Err(RtcError::InvalidAccessError("no sender or receiver has this track".into())),
            (Some(_), Some(_)) => Err(RtcError::InvalidAccessError("more than one sender or receiver has this track".into())),
        }
    }

    /// W3C `getStats()`, or with a selector the streams of one sender or receiver and all they
    /// refer to. A closed connection keeps its last numbers, but has no streams.
    pub fn stats(&self, selector: Option<StatsSelector>) -> Vec<RtcStats> {
        let mut counted = self.transport_stats.borrow_mut();
        let (now, stats) = (wall_ms(), counted.latest());
        let mut out = vec![self.connection_object(now)];
        self.transport_objects(stats, now, &mut out);
        let mut selected: Vec<String> = Vec::new();
        for t in &self.transceivers {
            let Some(mid) = t.mid.as_deref() else { continue };
            let start = out.len();
            for o in self.outbound(stats).filter(|o| o.t.id == t.id) { self.outbound_objects(&o, stats, now, &mut out); }
            let between = out.len();
            if let Some(i) = stats.inbound(mid).filter(|_| !t.is_over()) { self.inbound_objects(t, i, stats, &mut out); }
            let ids = |range: std::ops::Range<usize>, kind: &str| -> Vec<String> {
                out[range].iter().filter(|s| s.kind == kind).map(|s| s.id.clone()).collect()
            };
            match selector {
                Some(StatsSelector::Sender(id)) if id == t.sender.id => selected = ids(start..between, "outbound-rtp"),
                Some(StatsSelector::Receiver(id)) if id == t.receiver.id => selected = ids(between..out.len(), "inbound-rtp"),
                _ => (),
            }
        }
        for c in self.data_channels.values() {
            let counted = stats.channels.iter().find(|m| m.id == c.id).unwrap_or(c);
            out.push(RtcStats::new(format!("D{}", c.id.0), "data-channel", now)
                .with("label", c.label.clone()).with("protocol", c.protocol.clone())
                .known("dataChannelIdentifier", c.stream_id.map(u32::from)).with("state", c.state.as_str())
                .with("messagesSent", counted.messages_sent).with("bytesSent", counted.bytes_sent)
                .with("messagesReceived", counted.messages_received).with("bytesReceived", counted.bytes_received));
        }
        // Streams of one codec share its object.
        let mut seen = std::collections::HashSet::new();
        out.retain(|s| seen.insert(s.id.clone()));
        if selector.is_none() { return out; }
        let mut at = 0;
        while at < selected.len() {
            let more: Vec<String> = out.iter().filter(|s| s.id == selected[at]).flat_map(|s| s.references())
                .filter(|id| !selected.iter().any(|s| s == id)).map(str::to_string).collect();
            selected.extend(more);
            at += 1;
        }
        out.retain(|s| selected.contains(&s.id));
        out
    }

    fn connection_object(&self, now: f64) -> RtcStats {
        let opened = self.data_channels.values().filter(|c| c.was_open).count();
        let closed = self.data_channels.values().filter(|c| c.was_open && c.state != DataChannelState::Open).count();
        RtcStats::new("P", "peer-connection", now).with("dataChannelsOpened", opened as u64).with("dataChannelsClosed", closed as u64)
    }

    /// The transport, its certificates, and the candidates and their pairs.
    fn transport_objects(&self, stats: &TransportStats, now: f64, out: &mut Vec<RtcStats>) {
        if self.gathered.is_none() && self.descriptions.current_local.is_none() { return; }
        let at = if stats.wall_ms == 0.0 { now } else { stats.wall_ms };
        let local = certificate(self.certificate.der(), now);
        let remote = stats.remote_certificate.as_ref().map(|der| certificate(der, at));
        let selected = stats.pairs.iter().find(|p| p.selected).map(PairStats::id);
        let dtls_role = match self.dtls_client {
            None => "unknown",
            Some(true) => "client",
            Some(false) => "server",
        };
        let secured = self.dtls_state == DtlsTransportState::Connected;
        out.push(RtcStats::new(TRANSPORT_ID, "transport", at)
            .with("packetsSent", stats.traffic.packets_sent).with("packetsReceived", stats.traffic.packets_received)
            .with("bytesSent", stats.traffic.bytes_sent).with("bytesReceived", stats.traffic.bytes_received)
            .with("iceRole", self.ice_role_of(stats)).known("iceLocalUsernameFragment", self.descriptions.local().and_then(|d| d.sdp.ufrag()))
            .with("iceState", self.ice_connection_state.as_str()).with("dtlsState", self.dtls_state.as_str())
            .known("selectedCandidatePairId", selected).with("selectedCandidatePairChanges", stats.pair_changes)
            .with("localCertificateId", local.id.clone()).known("remoteCertificateId", remote.as_ref().map(|r| r.id.clone()))
            .known("tlsVersion", secured.then_some("FEFD")).with("dtlsRole", dtls_role)
            .known("dtlsCipher", secured.then_some("TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256"))
            .known("srtpCipher", secured.then_some("SRTP_AES128_CM_HMAC_SHA1_80")));
        out.push(local);
        out.extend(remote);
        out.extend(stats.local_candidates.iter().map(|c| {
            let s = candidate(c.id(), "local-candidate", &c.candidate, at).known("usernameFragment", self.descriptions.local().and_then(|d| d.sdp.ufrag()));
            let related = c.candidate.related_addr.filter(|_| !self.hide_addresses);
            s.known("relatedAddress", related.map(|a| a.ip().to_string())).known("relatedPort", related.map(|a| u32::from(a.port())))
                .known("relayProtocol", (c.candidate.kind == CandidateKind::Relay).then_some("udp")).known("url", c.url.clone())
        }));
        for p in &stats.pairs {
            let (checks, seconds) = (&p.info.checks, |ms: u64| ms as f64 / 1000.0);
            let remote = candidate(format!("IR{}", p.info.serial), "remote-candidate", &p.info.remote, at);
            out.push(RtcStats::new(p.id(), "candidate-pair", at)
                .with("transportId", TRANSPORT_ID).known("localCandidateId", stats.local_candidate_of(p).map(LocalCandidate::id))
                .with("remoteCandidateId", remote.id.clone()).with("state", pair_state(p.info.state)).with("nominated", p.info.nominated)
                .with("packetsSent", p.traffic.packets_sent).with("packetsReceived", p.traffic.packets_received)
                .with("bytesSent", p.traffic.bytes_sent).with("bytesReceived", p.traffic.bytes_received)
                .known("lastPacketSentTimestamp", p.traffic.last_sent_s.map(|s| stats.wall(s)))
                .known("lastPacketReceivedTimestamp", p.traffic.last_received_s.map(|s| stats.wall(s)))
                .with("totalRoundTripTime", seconds(checks.total_rtt_ms)).known("currentRoundTripTime", checks.current_rtt_ms.map(seconds))
                .with("requestsReceived", checks.requests_received).with("requestsSent", checks.requests_sent)
                .with("responsesReceived", checks.responses_received).with("responsesSent", checks.responses_sent));
            out.push(remote);
        }
    }

    /// The object of a codec, and its id.
    fn codec_object(&self, t: &RtpTransceiver, sending: bool, payload_type: u8, now: f64, out: &mut Vec<RtcStats>) -> Option<String> {
        let c = self.parameters(t, sending).codecs.into_iter().find(|c| c.payload_type == payload_type)?;
        let id = format!("C{}T01_{payload_type}_{}", if sending { 'O' } else { 'I' }, c.codec.sdp_fmtp_line.as_deref().unwrap_or_default());
        out.push(RtcStats::new(id.clone(), "codec", now).with("payloadType", u32::from(payload_type)).with("transportId", TRANSPORT_ID)
            .with("mimeType", c.codec.mime_type).with("clockRate", c.codec.clock_rate)
            .known("channels", c.codec.channels.map(u32::from)).known("sdpFmtpLine", c.codec.sdp_fmtp_line));
        Some(id)
    }

    fn outbound_objects(&self, o: &Outbound, stats: &TransportStats, now: f64, out: &mut Vec<RtcStats>) {
        let (video, encoding) = (o.t.kind == TrackKind::Video, &o.t.sender.encodings[o.layer]);
        let c = o.counted.cloned().unwrap_or_default();
        let encoder = stats.encoders.iter().find(|(mid, e)| mid == o.mid && e.rid == encoding.parameters.rid).map(|(_, e)| e.clone()).unwrap_or_default();
        let (negotiated, _) = self.negotiated(o.t, true);
        let codec = o.t.codec_of(o.layer, &negotiated).and_then(|codec| self.codec_object(o.t, true, codec.pt, now, out));
        let source = o.t.sender.track.as_ref().map(|track| {
            let s = TransportStats::of(&stats.sources, o.mid).copied().unwrap_or_default();
            RtcStats::new(format!("S{}{}", letter(o.t.kind), track.id().0), "media-source", now)
                .with("trackIdentifier", track.id_string()).with("kind", o.t.kind.as_str())
                .known("width", (video && s.width != 0).then_some(s.width)).known("height", (video && s.height != 0).then_some(s.height))
                .known("frames", video.then_some(s.frames)).known("framesPerSecond", video.then_some(s.frames_per_second))
                .known("audioLevel", (!video).then_some(s.audio_level)).known("totalAudioEnergy", (!video).then_some(s.total_audio_energy))
                .known("totalSamplesDuration", (!video).then(|| s.samples_duration()))
        });
        let (id, remote_id) = (o.id(), format!("RI{}", o.id()));
        let frames = |n: u64| video.then_some(n);
        let sized = video && encoder.width != 0;
        out.push(RtcStats::new(id.clone(), "outbound-rtp", now)
            .with("ssrc", o.ssrc).with("kind", o.t.kind.as_str()).with("transportId", TRANSPORT_ID).known("codecId", codec.clone())
            .with("mid", o.mid).known("rid", encoding.parameters.rid.clone()).known("encodingIndex", video.then_some(o.layer as u64))
            .known("mediaSourceId", source.as_ref().map(|s| s.id.clone())).known("remoteId", c.remote.map(|_| remote_id.clone()))
            .with("packetsSent", c.packets_sent).with("bytesSent", c.bytes_sent).with("headerBytesSent", c.header_bytes_sent)
            .with("retransmittedPacketsSent", c.retransmitted_packets_sent).with("retransmittedBytesSent", c.retransmitted_bytes_sent)
            .known("rtxSsrc", c.rtx_ssrc).known("targetBitrate", encoder.active.then_some(encoder.target_bitrate))
            .known("frameWidth", sized.then_some(encoder.width)).known("frameHeight", sized.then_some(encoder.height))
            .known("framesPerSecond", video.then_some(encoder.frames_per_second)).known("framesSent", frames(c.frames_encoded))
            .known("framesEncoded", frames(c.frames_encoded)).known("keyFramesEncoded", frames(c.keyframes_encoded))
            .known("totalEncodeTime", video.then_some(encoder.total_encode_time)).with("nackCount", c.nack_count)
            .known("firCount", frames(c.fir_count)).known("pliCount", frames(c.pli_count)).with("active", encoding.parameters.active));
        out.extend(source);
        let Some(r) = c.remote else { return };
        out.push(RtcStats::new(remote_id, "remote-inbound-rtp", stats.wall(r.reported_s))
            .with("ssrc", o.ssrc).with("kind", o.t.kind.as_str()).with("transportId", TRANSPORT_ID).known("codecId", codec).with("localId", id)
            .with("packetsLost", r.packets_lost as f64).with("jitter", r.jitter).with("fractionLost", r.fraction_lost)
            .known("roundTripTime", r.round_trip_time).with("totalRoundTripTime", r.total_round_trip_time)
            .with("roundTripTimeMeasurements", r.round_trip_time_measurements));
    }

    fn inbound_objects(&self, t: &RtpTransceiver, i: &InboundRtpStats, stats: &TransportStats, out: &mut Vec<RtcStats>) {
        let (video, at) = (t.kind == TrackKind::Video, stats.wall_ms);
        let d = TransportStats::of(&stats.receivers, &i.mid).copied().unwrap_or_default();
        let codec = self.codec_object(t, false, i.payload_type, at, out);
        let (id, remote_id) = (format!("IT01{}{}", letter(t.kind), i.ssrc), format!("ROT01{}{}", letter(t.kind), i.ssrc));
        let (frames, samples) = (|n: u64| video.then_some(n), |n: u64| (!video).then_some(n));
        let sized = video && d.width != 0;
        out.push(RtcStats::new(id.clone(), "inbound-rtp", at)
            .with("ssrc", i.ssrc).with("kind", t.kind.as_str()).with("transportId", TRANSPORT_ID).known("codecId", codec.clone())
            .with("trackIdentifier", t.receiver.track.id_string()).with("mid", i.mid.clone())
            .known("remoteId", i.remote.map(|_| remote_id.clone()))
            .with("packetsReceived", i.packets_received).with("packetsLost", i.packets_lost as f64).with("jitter", i.jitter)
            .with("bytesReceived", i.bytes_received).with("headerBytesReceived", i.header_bytes_received)
            .with("jitterBufferDelay", d.jitter_buffer_delay).with("jitterBufferTargetDelay", d.jitter_buffer_target_delay)
            .with("jitterBufferEmittedCount", d.jitter_buffer_emitted)
            .with("packetsDiscarded", d.packets_discarded).with("retransmittedPacketsReceived", i.retransmitted_packets_received)
            .with("lastPacketReceivedTimestamp", stats.wall(i.last_packet_s)).with("nackCount", i.nack_count)
            .known("firCount", frames(i.fir_count)).known("pliCount", frames(i.pli_count))
            .known("framesReceived", frames(i.frames_received)).known("framesDecoded", frames(d.frames_decoded))
            .known("keyFramesDecoded", frames(d.keyframes_decoded)).known("framesDropped", frames(d.frames_dropped))
            .known("frameWidth", sized.then_some(d.width)).known("frameHeight", sized.then_some(d.height))
            .known("framesPerSecond", video.then_some(d.frames_per_second)).known("totalDecodeTime", video.then_some(d.total_decode_time))
            .known("totalSamplesReceived", samples(d.audio.total_samples)).known("concealedSamples", samples(d.concealed_samples))
            .known("concealmentEvents", samples(d.concealment_events)).known("audioLevel", (!video).then_some(d.audio.audio_level))
            .known("totalAudioEnergy", (!video).then_some(d.audio.total_audio_energy))
            .known("totalSamplesDuration", (!video).then(|| d.audio.samples_duration())));
        let Some(r) = i.remote else { return };
        out.push(RtcStats::new(remote_id, "remote-outbound-rtp", stats.wall(r.reported_s))
            .with("ssrc", i.ssrc).with("kind", t.kind.as_str()).with("transportId", TRANSPORT_ID).known("codecId", codec).with("localId", id)
            .with("packetsSent", r.packets_sent).with("bytesSent", r.bytes_sent)
            .with("remoteTimestamp", r.remote_timestamp_ms).with("reportsSent", r.reports_sent));
    }
}
