//! Multi-transceiver SRTP/SRTCP multiplexer (`RtpMux`) with dynamic SSRC/MID routing, simulcast
//! layers, an RFC 4588 RTX retransmission ring & unwrap, NACK/PLI/FIR/REMB, RFC 3550 reports, and
//! per-SSRC stats counters. Cleartext RTP is impossible: `RtpMux` requires `SrtpKeys`.

use crate::{
    rtcp::{self, InboundFeedback, Report, SenderInfo},
    rtp::{self, AccessUnit, Feedback, VideoCodec, VideoReceiver, H264_MTU},
    sdp_jsep::MediaKind,
    srtp::{Session as SrtpSession, SrtpKeys},
};
use std::{
    collections::{HashMap, VecDeque},
    io,
    time::{SystemTime, UNIX_EPOCH},
};

pub const MAX_RTX_RING: usize = 512;
const RTCP_REPORT_INTERVAL_S: f64 = 1.0;
/// From the NTP epoch (1900) to the Unix one, in seconds.
const NTP_OFFSET: u64 = 2_208_988_800;

/// One stream of a sender: the only one, or a simulcast layer, which has a `rid`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SendLayer {
    pub video_codec: VideoCodec,
    pub rid: Option<String>,
    pub ssrc: u32,
    pub rtx_ssrc: Option<u32>,
    pub payload_type: u8,
    pub rtx_payload_type: Option<u8>,
    pub clock_rate: u32,
}

/// One of the ways the peer may send.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReceivedPayload {
    pub video_codec: VideoCodec,
    pub payload_type: u8,
    /// The payload type that repeats packets of this one.
    pub rtx_payload_type: Option<u8>,
    pub clock_rate: u32,
    /// RFC 4733: not media but events. Their RTP time stands still until they end.
    pub event: bool,
}

/// The negotiated ids of the header extensions in use here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtensionIds {
    pub mid: Option<u8>,
    pub rid: Option<u8>,
    pub repaired_rid: Option<u8>,
    pub audio_level: Option<u8>,
    pub transport_cc: Option<u8>,
}

#[derive(Clone, Debug)]
pub struct TransceiverConfig {
    pub mid: String,
    pub kind: MediaKind,
    /// The sender's streams. There is one at least: its SSRC also signs this side's RTCP.
    pub layers: Vec<SendLayer>,
    pub remote_ssrc: Option<u32>,
    pub remote_rtx_ssrc: Option<u32>,
    pub receives: Vec<ReceivedPayload>,
    pub extensions: ExtensionIds,
}

/// What the peer reports about a stream this side sends.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RemoteInboundStats {
    pub packets_lost: i64,
    pub fraction_lost: f64,
    pub jitter: f64,
    /// Seconds, of the last report that could tell.
    pub round_trip_time: Option<f64>,
    pub total_round_trip_time: f64,
    pub round_trip_time_measurements: u64,
    /// When the last report came, in seconds of the caller's clock.
    pub reported_s: f64,
}

/// What the peer reports about a stream it sends.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RemoteOutboundStats {
    pub packets_sent: u32,
    pub bytes_sent: u32,
    /// The peer's clock at its last report, in ms since the Unix epoch.
    pub remote_timestamp_ms: f64,
    pub reports_sent: u64,
    /// When the last report came, in seconds of the caller's clock.
    pub reported_s: f64,
}

#[derive(Clone, Debug, Default)]
pub struct OutboundRtpStats {
    pub mid: String,
    pub kind: MediaKindKind,
    pub rid: Option<String>,
    pub ssrc: u32,
    pub rtx_ssrc: Option<u32>,
    /// Retransmissions included, here and in the bytes. `bytes_sent` is payload alone.
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub header_bytes_sent: u64,
    pub retransmitted_packets_sent: u64,
    pub retransmitted_bytes_sent: u64,
    pub frames_encoded: u64,
    pub keyframes_encoded: u64,
    pub nack_count: u64,
    pub pli_count: u64,
    pub fir_count: u64,
    pub remote: Option<RemoteInboundStats>,
}

#[derive(Clone, Debug, Default)]
pub struct InboundRtpStats {
    pub mid: String,
    pub kind: MediaKindKind,
    pub ssrc: u32,
    pub packets_received: u64,
    pub packets_lost: i64,
    /// Payload alone.
    pub bytes_received: u64,
    pub header_bytes_received: u64,
    pub retransmitted_packets_received: u64,
    /// Whole pictures that left the reorder buffer.
    pub frames_received: u64,
    pub keyframes_received: u64,
    /// Seconds.
    pub jitter: f64,
    pub nack_count: u64,
    pub pli_count: u64,
    pub fir_count: u64,
    /// When the last packet came, in seconds of the caller's clock, with its RTP time and the level
    /// its sender measured (-dBov).
    pub last_packet_s: f64,
    pub last_timestamp: u32,
    pub audio_level: Option<u8>,
    pub payload_type: u8,
    pub remote: Option<RemoteOutboundStats>,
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
    /// Streams that a packet came of.
    pub inbound: Vec<InboundRtpStats>,
}

#[derive(Clone, Debug)]
pub enum MuxEvent {
    VideoAccessUnit {
        codec: VideoCodec,
        mid: String,
        au: AccessUnit,
    },
    AudioPacket {
        mid: String,
        seq: u16,
        payload_type: u8,
        timestamp: u32,
        marker: bool,
        payload: Vec<u8>,
    },
    KeyframeRequested {
        mid: String,
        layer: usize,
    },
    TransportRate { bitrate_bps: u64, mids: Vec<String> },
    Remb {
        bitrate_bps: u64,
        mids: Vec<String>,
    },
    /// The peer ended the stream it sent.
    Goodbye {
        mid: String,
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

/// One stream that is sent.
struct Sending {
    layer: SendLayer,
    seq: u16,
    rtx_seq: u16,
    ring: RtxRing,
    /// The RTP time of the newest media, and when it went out.
    newest: Option<(u32, f64)>,
    stats: OutboundRtpStats,
}

impl Sending {
    fn new(mid: &str, kind: MediaKindKind, layer: SendLayer) -> Self {
        let stats = OutboundRtpStats {
            mid: mid.into(), kind, rid: layer.rid.clone(), ssrc: layer.ssrc, rtx_ssrc: layer.rtx_ssrc, ..Default::default()
        };
        Self { layer, seq: 1, rtx_seq: 1, ring: RtxRing::default(), newest: None, stats }
    }

    /// Counts a plain packet that went out.
    fn count(&mut self, plain: &[u8], again: bool) {
        let Some(header) = rtp::parse(plain) else { return };
        let payload = (header.payload.1 - header.payload.0) as u64;
        let s = &mut self.stats;
        s.packets_sent += 1;
        s.bytes_sent += payload;
        s.header_bytes_sent += plain.len() as u64 - payload;
        if again {
            s.retransmitted_packets_sent += 1;
            s.retransmitted_bytes_sent += payload;
        }
    }

    /// What a sender report at `ntp`, which is `now_s`, says. A stream without media has none.
    fn info(&self, ntp: u64, now_s: f64) -> Option<SenderInfo> {
        let (timestamp, at) = self.newest?;
        Some(SenderInfo {
            ntp,
            timestamp: timestamp.wrapping_add(((now_s - at).max(0.0) * f64::from(self.layer.clock_rate)) as u32),
            packets: self.stats.packets_sent as u32,
            octets: self.stats.bytes_sent as u32,
        })
    }
}

/// The reception state of one stream (RFC 3550 appendix A).
#[derive(Default)]
struct Receiving {
    /// The first and the highest extended sequence number.
    range: Option<(u64, u64)>,
    received: u64,
    /// Arrival minus RTP time of the last packet, and the jitter, both in units of the clock.
    transit: Option<f64>,
    jitter: f64,
    clock_rate: u32,
    /// What was expected and received at the last report.
    reported: (u64, u64),
    /// The middle of the NTP time of the last sender report, and when it came.
    last_sr: Option<(u32, f64)>,
    stats: InboundRtpStats,
}

impl Receiving {
    /// `timeless`: the packet was sent again, or is about an event. Neither says how the network varies.
    fn take(&mut self, header: rtp::RtpHeader, now_s: f64, clock_rate: u32, timeless: bool) {
        self.received += 1;
        let seq = u64::from(header.seq);
        let (first, high) = self.range.unwrap_or((seq + 0x1_0000, seq + 0x1_0000));
        let ext = [high & !0xffff, (high & !0xffff) + 0x1_0000, (high & !0xffff).saturating_sub(0x1_0000)]
            .map(|base| base | seq).into_iter().min_by_key(|e| e.abs_diff(high)).unwrap_or(high);
        self.range = Some((first.min(ext), high.max(ext)));
        self.stats.packets_lost = self.expected() as i64 - self.received as i64;
        if timeless { return; }
        if std::mem::replace(&mut self.clock_rate, clock_rate) != clock_rate { (self.transit, self.jitter) = (None, 0.0); }
        let transit = now_s * f64::from(clock_rate) - f64::from(header.timestamp);
        if let Some(before) = self.transit.replace(transit) {
            // The RTP time wraps.
            let wrap = f64::from(u32::MAX) + 1.0;
            let d = (transit - before).rem_euclid(wrap);
            self.jitter += (d.min(wrap - d) - self.jitter) / 16.0;
        }
        self.stats.jitter = self.jitter / f64::from(clock_rate.max(1));
    }

    fn expected(&self) -> u64 { self.range.map_or(0, |(first, high)| high - first + 1) }

    /// The reception block about `source`, since the last one.
    fn report(&mut self, source: u32, now_s: f64) -> Report {
        let (expected, received) = (self.expected(), self.received);
        let (expected_now, received_now) = (expected.saturating_sub(self.reported.0), received.saturating_sub(self.reported.1));
        self.reported = (expected, received);
        let lost_now = expected_now.saturating_sub(received_now);
        Report {
            source,
            fraction_lost: (lost_now * 256).checked_div(expected_now).unwrap_or(0).min(255) as u8,
            cumulative_lost: self.stats.packets_lost.max(0) as u32,
            highest_seq: self.range.map_or(0, |(_, high)| high as u32),
            jitter: self.jitter as u32,
            last_sr: self.last_sr.map_or(0, |(ntp, _)| ntp),
            delay_since_sr: self.last_sr.map_or(0, |(_, at)| ((now_s - at).max(0.0) * 65_536.0) as u32),
        }
    }
}

struct TransceiverState {
    cfg: TransceiverConfig,
    sending: Vec<Sending>,
    fir_seq: u8,
    video_rx: Option<VideoReceiver>,
    receiving: Receiving,
    last_rtcp_s: f64,
}

impl TransceiverState {
    fn new(cfg: TransceiverConfig) -> Self {
        let mut state = Self {
            sending: Vec::new(), fir_seq: 1,
            video_rx: (cfg.kind == MediaKind::Video).then(VideoReceiver::default),
            receiving: Receiving::default(), last_rtcp_s: 0.0, cfg,
        };
        state.sync();
        state
    }

    /// Takes over a new configuration. Streams that stay keep their numbers.
    fn sync(&mut self) {
        let (kind, mid) = (MediaKindKind::from(self.cfg.kind), self.cfg.mid.clone());
        let mut before = std::mem::take(&mut self.sending);
        self.sending = self.cfg.layers.iter().map(|layer| {
            let Some(i) = before.iter().position(|s| s.layer.ssrc == layer.ssrc) else { return Sending::new(&mid, kind, layer.clone()) };
            let mut known = before.swap_remove(i);
            known.layer = layer.clone();
            (known.stats.rid, known.stats.rtx_ssrc) = (layer.rid.clone(), layer.rtx_ssrc);
            known
        }).collect();
        let ssrc = self.cfg.remote_ssrc.unwrap_or(0);
        if self.receiving.stats.ssrc != ssrc {
            // Another stream starts its own numbers.
            if self.receiving.stats.ssrc != 0 {
                if let Some(rx) = &mut self.video_rx { *rx = VideoReceiver::default(); }
            }
            self.receiving = Receiving::default();
        }
        let stats = &mut self.receiving.stats;
        (stats.mid, stats.kind, stats.ssrc) = (mid, kind, ssrc);
    }

    /// The SSRC this side's RTCP comes from.
    fn local_ssrc(&self) -> u32 { self.cfg.layers.first().map_or(1, |l| l.ssrc) }
}

/// A sender layer's unsent pictures. RTP sequence numbers, TWCC timestamps,
/// SRTP and the retransmission history are committed only at actual departure.
#[derive(Default)]
pub struct RtpPacer {
    pending: VecDeque<(Vec<u8>, bool)>,
    bytes: usize,
    last_ms: Option<u64>,
    credit_bits: i64,
    wait_key: bool,
}

impl RtpPacer {
    fn push(&mut self, packets: Vec<Vec<u8>>, key: bool, kbps: u32) {
        if self.wait_key && !key { return; }
        let offered: usize = packets.iter().map(Vec::len).sum();
        let budget = (u64::from(kbps) * 500 / 8).max(H264_MTU as u64);
        if self.bytes > 0 && self.bytes.saturating_add(offered) as u64 > budget {
            eprintln!("RTC pacer pressure: {} bytes pending, {offered} offered", self.bytes);
            if !key {
                self.wait_key = true;
                return;
            }
            self.pending.clear();
            self.bytes = 0;
        }
        self.wait_key = false;
        self.bytes += offered;
        self.pending.extend(packets.into_iter().map(|packet| (packet, key)));
    }

    /// The next picture must be independently decodable after pressure drops.
    pub fn needs_keyframe(&self) -> bool { self.wait_key }

    fn replenish(&mut self, now_ms: u64, kbps: u32) {
        let elapsed = self.last_ms.replace(now_ms).map(|t| now_ms.saturating_sub(t));
        let mtu = (H264_MTU as i64 + 10) * 8;
        let rate = i64::from(kbps);
        // Accumulate at most 20 ms of service during idle periods.
        let earned = elapsed.map_or(mtu, |ms| ms.min(1000) as i64 * rate);
        self.credit_bits = (self.credit_bits + earned).min(mtu.max(20 * rate));
    }
}

/// Mandatory-SRTP multi-transceiver media multiplexer (zero cleartext RTP paths).
pub struct RtpMux {
    tx_srtp: SrtpSession,
    rx_srtp: SrtpSession,
    cname: String,
    transceivers: Vec<TransceiverState>,
    /// Remote SSRCs: the section they belong to, and whether they repeat another's packets.
    sources: HashMap<u32, (String, bool)>,
    pending_tx: VecDeque<Vec<u8>>,
    twcc: crate::twcc::Twcc,
    /// The wall clock when the caller's clock was 0, in seconds since the NTP epoch.
    ntp_base: Option<f64>,
    authentic: u64,
}

impl RtpMux {
    /// Creates an `RtpMux` bound to negotiated DTLS-SRTP keys. `cname` names this side in RTCP.
    pub fn new(keys: &SrtpKeys, cname: &str) -> io::Result<Self> {
        let (lk, ls) = keys.local();
        let (rk, rs) = keys.remote();
        Ok(Self {
            tx_srtp: SrtpSession::new(lk, ls)?,
            rx_srtp: SrtpSession::new(rk, rs)?,
            cname: cname.into(),
            transceivers: Vec::new(),
            sources: HashMap::new(),
            pending_tx: VecDeque::new(),
            twcc: Default::default(),
            ntp_base: None,
            authentic: 0,
        })
    }

    fn find(&self, mid: &str) -> Option<usize> { self.transceivers.iter().position(|t| t.cfg.mid == mid) }

    /// The transceiver and the layer that send as `ssrc`.
    fn find_sending(&self, ssrc: u32) -> Option<(usize, usize)> {
        self.transceivers.iter().enumerate()
            .find_map(|(i, t)| Some((i, t.sending.iter().position(|s| s.layer.ssrc == ssrc)?)))
    }

    /// The NTP time at `now_s` of the caller's clock.
    fn ntp(&mut self, now_s: f64) -> u64 {
        let base = *self.ntp_base.get_or_insert_with(|| {
            let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
            wall + NTP_OFFSET as f64 - now_s
        });
        let t = (base + now_s).max(0.0);
        u64::from(t as u64 as u32) << 32 | (t.fract() * 4_294_967_296.0) as u64
    }

    /// Registers or updates a transceiver.
    pub fn upsert_transceiver(&mut self, mut cfg: TransceiverConfig) {
        let idx = match self.find(&cfg.mid) {
            Some(idx) => {
                let tr = &mut self.transceivers[idx];
                // What the descriptions leave open, the packets told.
                cfg.remote_ssrc = cfg.remote_ssrc.or(tr.cfg.remote_ssrc);
                cfg.remote_rtx_ssrc = cfg.remote_rtx_ssrc.or(tr.cfg.remote_rtx_ssrc);
                tr.cfg = cfg;
                tr.sync();
                idx
            }
            None => {
                self.transceivers.push(TransceiverState::new(cfg));
                self.transceivers.len() - 1
            }
        };
        let cfg = &self.transceivers[idx].cfg;
        for (ssrc, repeats) in [(cfg.remote_ssrc, false), (cfg.remote_rtx_ssrc, true)] {
            if let Some(ssrc) = ssrc { self.sources.insert(ssrc, (cfg.mid.clone(), repeats)); }
        }
    }

    /// Ends the streams of `mid`, or all: the peer hears that nothing follows.
    pub fn say_goodbye(&mut self, mid: Option<&str>, now_s: f64) {
        let ntp = self.ntp(now_s);
        for tr in self.transceivers.iter_mut().filter(|t| mid.is_none_or(|mid| t.cfg.mid == mid)) {
            for s in &mut tr.sending {
                let Some(info) = s.info(ntp, now_s) else { continue };
                s.newest = None;
                let mut compound = rtcp::named_report(s.layer.ssrc, &self.cname, Some(info), None);
                compound.extend(rtcp::bye(s.layer.ssrc));
                if let Ok(enc) = self.tx_srtp.protect_rtcp(&compound) { self.pending_tx.push_back(enc); }
            }
        }
    }

    /// The section is refused: nothing is sent or taken for it any more.
    pub fn remove_transceiver(&mut self, mid: &str) {
        self.transceivers.retain(|t| t.cfg.mid != mid);
        self.sources.retain(|_, (m, _)| m != mid);
    }

    /// Drains queued protected SRTP/SRTCP packets (RTX retransmits, RTCP feedback).
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.pending_tx.pop_front()
    }

    /// Queue a video frame in a layer's pacer, or send immediately for unpaced clients.
    pub fn queue_video(&self, mid: &str, layer: usize, timestamp: u32, au: &[u8], key: bool, kbps: u32, pacer: &mut RtpPacer) {
        let Some(tr) = self.transceivers.iter().find(|t| t.cfg.mid == mid && t.cfg.kind == MediaKind::Video) else { return };
        let Some(sending) = tr.sending.get(layer) else { return };
        let ids = tr.cfg.extensions;
        let mut extensions = sender_extensions(&tr.cfg.mid, ids.mid, sending.layer.rid.as_deref(), ids.rid);
        extensions.extend(ids.transport_cc.map(|id| (id, &[0u8, 0][..])));
        let packetize = if sending.layer.video_codec == VideoCodec::Vp8 { rtp::packetize_vp8 } else { rtp::packetize_h264_with };
        let packets = packetize(
            au, sending.layer.payload_type, timestamp, &mut 0, sending.layer.ssrc, &extensions, H264_MTU,
        );
        pacer.push(packets, key, kbps);
    }

    /// Packetizes and SRTP-protects one encoded video frame.
    pub fn send_video(&mut self, mid: &str, layer: usize, timestamp: u32, au: &[u8], key: bool, now_s: f64) -> Vec<Vec<u8>> {
        let mut pacer = RtpPacer::default();
        self.queue_video(mid, layer, timestamp, au, key, 0, &mut pacer);
        pacer.credit_bits = i64::MAX;
        let mut out = Vec::new();
        self.drain_video(mid, layer, now_s, &mut pacer, &mut out);
        out
    }

    pub fn send_paced(&mut self, mid: &str, layer: usize, now_ms: u64, kbps: u32, pacer: &mut RtpPacer, out: &mut Vec<Vec<u8>>) {
        pacer.replenish(now_ms, kbps);
        self.drain_video(mid, layer, now_ms as f64 / 1000., pacer, out);
    }

    fn drain_video(&mut self, mid: &str, layer: usize, now_s: f64, pacer: &mut RtpPacer, out: &mut Vec<Vec<u8>>) {
        if pacer.pending.is_empty() { return; }
        let Some(tr) = self.transceivers.iter_mut().find(|t| t.cfg.mid == mid) else { return };
        let Some(sending) = tr.sending.get_mut(layer) else { return };
        while pacer.credit_bits > 0 {
            let Some((mut plain, key)) = pacer.pending.pop_front() else { break };
            pacer.bytes -= plain.len();
            let Some(hdr) = rtp::parse(&plain) else { continue };
            if hdr.ssrc != sending.layer.ssrc || hdr.payload_type != sending.layer.payload_type { continue; }
            let seq = sending.seq;
            plain[2..4].copy_from_slice(&seq.to_be_bytes());
            if let Some(id) = tr.cfg.extensions.transport_cc {
                let Some(range) = rtp::extension_range(&plain, id).filter(|r| r.len() == 2) else { continue };
                plain[range].copy_from_slice(&self.twcc.stamp(now_s));
            }
            sending.seq = seq.wrapping_add(1);
            if let Ok(enc) = self.tx_srtp.protect_rtp(&plain) {
                pacer.credit_bits -= enc.len() as i64 * 8;
                sending.count(&plain, false);
                sending.newest = Some((hdr.timestamp, now_s));
                sending.stats.frames_encoded += u64::from(hdr.marker);
                sending.stats.keyframes_encoded += u64::from(key && hdr.marker);
                sending.ring.insert(seq, plain);
                out.push(enc);
            }
        }
    }

    /// Builds and SRTP-protects one audio RTP packet for `mid`. `level` is its loudness in -dBov.
    pub fn send_audio(&mut self, mid: &str, timestamp: u32, marker: bool, level: u8, payload: &[u8], now_s: f64) -> Option<Vec<u8>> {
        let packet = self.send_in_audio(mid, None, timestamp, marker, level, payload)?;
        let sending = self.transceivers.iter_mut().find(|t| t.cfg.mid == mid)?.sending.first_mut()?;
        sending.newest = Some((timestamp, now_s));
        Some(packet)
    }

    /// Sends what RFC 4733 says of an event, in the stream of the audio it takes the place of.
    pub fn send_event(&mut self, mid: &str, payload_type: u8, timestamp: u32, marker: bool, payload: &[u8]) -> Option<Vec<u8>> {
        self.send_in_audio(mid, Some(payload_type), timestamp, marker, 127, payload)
    }

    fn send_in_audio(&mut self, mid: &str, payload_type: Option<u8>, timestamp: u32, marker: bool, level: u8, payload: &[u8]) -> Option<Vec<u8>> {
        let tr = self.transceivers.iter_mut().find(|t| t.cfg.mid == mid && t.cfg.kind == MediaKind::Audio)?;
        let sending = tr.sending.first_mut()?;
        let payload_type = payload_type.unwrap_or(sending.layer.payload_type);
        // RFC 6464: the top bit would say whether this is speech, which nobody here knows.
        let level = [level & 0x7f];
        let mut extensions = sender_extensions(&tr.cfg.mid, tr.cfg.extensions.mid, None, None);
        extensions.extend(tr.cfg.extensions.audio_level.map(|id| (id, &level[..])));
        let plain = rtp::packet(payload_type, sending.seq, timestamp, sending.layer.ssrc, marker, &extensions, payload)?;
        sending.seq = sending.seq.wrapping_add(1);
        let enc = self.tx_srtp.protect_rtp(&plain).ok()?;
        sending.count(&plain, false);
        Some(enc)
    }

    /// Emits protected SRTCP PLI + FIR requesting an immediate keyframe for `mid`.
    pub fn request_keyframe(&mut self, mid: &str) {
        let Some(tr) = self.transceivers.iter_mut().find(|t| t.cfg.mid == mid) else { return; };
        let Some(remote_ssrc) = tr.cfg.remote_ssrc else { return; };
        let local_ssrc = tr.local_ssrc();
        let fir_seq = tr.fir_seq;
        tr.fir_seq = tr.fir_seq.wrapping_add(1);
        tr.receiving.stats.pli_count += 1;
        tr.receiving.stats.fir_count += 1;
        let mut compound = rtcp::pli(local_ssrc, remote_ssrc);
        compound.extend_from_slice(&rtcp::fir(local_ssrc, remote_ssrc, fir_seq));
        if let Ok(enc) = self.tx_srtp.protect_rtcp(&compound) {
            self.pending_tx.push_back(enc);
        }
    }

    /// How many packets came that only the peer can have made.
    pub fn authentic_packets(&self) -> u64 { self.authentic }

    /// Processes an incoming SRTP or SRTCP datagram. Never panics on hostile bytes.
    pub fn receive_packet(&mut self, datagram: &[u8], now_s: f64) -> Vec<MuxEvent> {
        if rtp::is_rtcp(datagram) {
            return self.handle_srtcp(datagram, now_s);
        }
        self.handle_srtp(datagram, now_s)
    }

    fn handle_srtcp(&mut self, datagram: &[u8], now_s: f64) -> Vec<MuxEvent> {
        let Ok(plain) = self.rx_srtp.unprotect_rtcp(datagram, |_| true) else {
            return Vec::new();
        };
        self.authentic += 1;
        self.take_reports(&plain, now_s);
        let mut events: Vec<MuxEvent> = rtcp::ended_streams(&plain).iter()
            .filter_map(|ssrc| self.sources.get(ssrc).filter(|(_, repeats)| !repeats))
            .map(|(mid, _)| MuxEvent::Goodbye { mid: mid.clone() }).collect();
        if let Some(bitrate_bps) = self.twcc.report(&plain) {
            let mids = self.transceivers.iter().filter(|t| t.cfg.extensions.transport_cc.is_some())
                .map(|t| t.cfg.mid.clone()).collect();
            events.push(MuxEvent::TransportRate { bitrate_bps, mids });
        }
        for fb in rtcp::parse_feedback(&plain) {
            match fb {
                InboundFeedback::Keyframe { media_ssrc, fir } => {
                    if let Some((idx, layer)) = self.find_sending(media_ssrc) {
                        let tr = &mut self.transceivers[idx];
                        let stats = &mut tr.sending[layer].stats;
                        if fir { stats.fir_count += 1; } else { stats.pli_count += 1; }
                        events.push(MuxEvent::KeyframeRequested { mid: tr.cfg.mid.clone(), layer });
                    }
                }
                InboundFeedback::Nack { media_ssrc, lost_seqs } => {
                    if let Some((idx, layer)) = self.find_sending(media_ssrc) {
                        self.transceivers[idx].sending[layer].stats.nack_count += 1;
                        self.retransmit_nacked(idx, layer, &lost_seqs);
                    }
                }
                InboundFeedback::Remb { bitrate_bps, media_ssrcs } => {
                    let mut mids: Vec<String> = media_ssrcs
                        .iter()
                        .filter_map(|s| self.find_sending(*s))
                        .map(|(i, _)| self.transceivers[i].cfg.mid.clone())
                        .collect();
                    mids.dedup();
                    events.push(MuxEvent::Remb { bitrate_bps, mids });
                }
            }
        }
        events
    }

    /// Takes what the peer's reports say of its streams and of ours.
    fn take_reports(&mut self, plain: &[u8], now_s: f64) {
        let (senders, blocks) = rtcp::parse_reports(plain);
        let ntp_now = (self.ntp(now_s) >> 16) as u32;
        for (ssrc, info) in senders {
            let Some(tr) = self.transceivers.iter_mut().find(|t| t.cfg.remote_ssrc == Some(ssrc)) else { continue };
            tr.receiving.last_sr = Some(((info.ntp >> 16) as u32, now_s));
            let remote = tr.receiving.stats.remote.get_or_insert_default();
            remote.packets_sent = info.packets;
            remote.bytes_sent = info.octets;
            remote.remote_timestamp_ms = (info.ntp as f64 / 4_294_967_296.0 - NTP_OFFSET as f64) * 1000.0;
            remote.reports_sent += 1;
            remote.reported_s = now_s;
        }
        for block in blocks {
            let Some((idx, layer)) = self.find_sending(block.source) else { continue };
            let tr = &mut self.transceivers[idx];
            let sending = &mut tr.sending[layer];
            let remote = sending.stats.remote.get_or_insert_default();
            remote.reported_s = now_s;
            // RFC 3550 §6.4.1: cumulative_lost is a signed 24-bit two's-complement integer.
            let lost24 = block.cumulative_lost & 0xff_ffff;
            remote.packets_lost = i64::from(((lost24 << 8) as i32) >> 8);
            remote.fraction_lost = f64::from(block.fraction_lost) / 256.0;
            remote.jitter = f64::from(block.jitter) / f64::from(sending.layer.clock_rate.max(1));
            if block.last_sr == 0 { continue; }
            // Both stamps are ours, so the peer's clock does not matter. A reading below zero is
            // rounding on a very short path.
            let rtt = ntp_now.wrapping_sub(block.last_sr).wrapping_sub(block.delay_since_sr) as i32;
            let rtt = f64::from(rtt.max(0)) / 65_536.0;
            remote.round_trip_time = Some(rtt);
            remote.total_round_trip_time += rtt;
            remote.round_trip_time_measurements += 1;
        }
    }

    fn retransmit_nacked(&mut self, idx: usize, layer: usize, lost_seqs: &[u16]) {
        for &seq in lost_seqs.iter().take(32) {
            if self.pending_tx.len() >= 128 { return; }
            let tr = &mut self.transceivers[idx];
            let sending = &mut tr.sending[layer];
            let Some(orig) = sending.ring.get(seq).map(ToOwned::to_owned) else {
                continue;
            };
            let again = if let (Some(rtx_ssrc), Some(rtx_pt)) = (sending.layer.rtx_ssrc, sending.layer.rtx_payload_type) {
                let ids = tr.cfg.extensions;
                let extensions = sender_extensions(&tr.cfg.mid, ids.mid, sending.layer.rid.as_deref(), ids.repaired_rid);
                let Some(rtx) = wrap_rtx_packet(&orig, rtx_pt, sending.rtx_seq, rtx_ssrc, &extensions) else { continue };
                sending.rtx_seq = sending.rtx_seq.wrapping_add(1);
                rtx
            } else {
                orig
            };
            if let Ok(enc) = self.tx_srtp.protect_rtp(&again) {
                sending.count(&again, true);
                self.pending_tx.push_back(enc);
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
        self.authentic += 1;
        // Route by known remote SSRC, falling back to the MID header extension or the payload type.
        let known = self.sources.get(&hdr.ssrc).and_then(|(mid, rtx)| Some((self.find(mid)?, *rtx)));
        let Some((idx, is_rtx)) = known.or_else(|| self.resolve_dynamic_source(&plain, hdr)) else {
            return Vec::new();
        };
        let tr = &mut self.transceivers[idx];
        if known.is_none() {
            let slot = if is_rtx { &mut tr.cfg.remote_rtx_ssrc } else { &mut tr.cfg.remote_ssrc };
            if let Some(before) = slot.replace(hdr.ssrc) { self.sources.remove(&before); }
            self.sources.insert(hdr.ssrc, (tr.cfg.mid.clone(), is_rtx));
            tr.sync();
        }

        let effective_plain;
        let packet_ref = if is_rtx {
            let Some(base_ssrc) = tr.cfg.remote_ssrc else { return Vec::new(); };
            let Some(base) = tr.cfg.receives.iter().find(|r| r.rtx_payload_type == Some(hdr.payload_type)) else { return Vec::new(); };
            let Some(unwrapped) = unwrap_rtx_packet(&plain, hdr, base.payload_type, base_ssrc) else {
                return Vec::new();
            };
            effective_plain = unwrapped;
            &effective_plain
        } else {
            &plain
        };
        let Some(header) = rtp::parse(packet_ref) else { return Vec::new(); };
        let Some(format) = tr.cfg.receives.iter().find(|r| r.payload_type == header.payload_type) else { return Vec::new() };
        if let Some(seq) = tr.cfg.extensions.transport_cc.and_then(|id| rtp::parse_extension(&plain, id))
            .and_then(|value| value.try_into().ok()) {
            self.twcc.record(u16::from_be_bytes(seq), now_s);
        }
        tr.receiving.take(header, now_s, format.clock_rate, is_rtx || format.event);
        let payload = (hdr.payload.1 - hdr.payload.0) as u64;
        let stats = &mut tr.receiving.stats;
        stats.packets_received += 1;
        stats.bytes_received += payload;
        stats.header_bytes_received += plain.len() as u64 - payload;
        stats.retransmitted_packets_received += u64::from(is_rtx);
        stats.payload_type = header.payload_type;
        if !is_rtx {
            (stats.last_packet_s, stats.last_timestamp) = (now_s, hdr.timestamp);
            stats.audio_level = tr.cfg.extensions.audio_level
                .and_then(|id| rtp::parse_extension(&plain, id)).map(|v| v[0] & 0x7f);
        }

        match tr.cfg.kind {
            MediaKind::Video => {
                let Some(rx) = tr.video_rx.as_mut() else { return Vec::new() };
                if !rx.select_codec(format.video_codec, header.seq) { return Vec::new(); }
                let aus = rx.push(packet_ref, now_s);
                tr.pictures(aus).collect()
            }
            MediaKind::Audio => {
                let payload = packet_ref.get(header.payload.0..header.payload.1).unwrap_or_default().to_vec();
                vec![MuxEvent::AudioPacket {
                    mid: tr.cfg.mid.clone(),
                    seq: header.seq,
                    payload_type: header.payload_type,
                    timestamp: header.timestamp,
                    marker: header.marker,
                    payload,
                }]
            }
            MediaKind::Application | MediaKind::Other => Vec::new(),
        }
    }

    fn resolve_dynamic_source(&self, plain: &[u8], hdr: rtp::RtpHeader) -> Option<(usize, bool)> {
        let repeats = |t: &TransceiverState| t.cfg.receives.iter().any(|r| r.rtx_payload_type == Some(hdr.payload_type));
        // 1. The MID extension, under every transceiver's negotiated id.
        let mut names_mid = false;
        for (i, tr) in self.transceivers.iter().enumerate() {
            let Some(mid) = tr.cfg.extensions.mid.and_then(|id| rtp::parse_mid(plain, id)) else { continue };
            if mid == tr.cfg.mid.as_bytes() { return Some((i, repeats(tr))); }
            names_mid = true;
        }
        if names_mid { return None; }
        // 2. A payload type that says enough, when the MID extension was absent.
        self.transceivers.iter().enumerate().find_map(|(i, tr)| {
            let direct = tr.cfg.receives.iter().any(|r| r.payload_type == hdr.payload_type);
            if direct && tr.cfg.remote_ssrc.is_none() { Some((i, false)) }
            else if repeats(tr) && tr.cfg.remote_rtx_ssrc.is_none() { Some((i, true)) }
            else { None }
        })
    }

    /// Periodic poll for H.264 reorder timeouts, NACK/PLI feedback, and compound SR/RR reports.
    pub fn poll_periodic(&mut self, now_s: f64) -> Vec<MuxEvent> {
        let mut events = Vec::new();
        if let Some(tr) = self.transceivers.iter().find(|t| t.cfg.extensions.transport_cc.is_some()) {
            while let Some(feedback) = self.twcc.feedback(tr.local_ssrc()) {
                if let Ok(packet) = self.tx_srtp.protect_rtcp(&feedback) { self.pending_tx.push_back(packet); }
            }
        }
        let ntp = self.ntp(now_s);
        for tr in &mut self.transceivers {
            let local_ssrc = tr.local_ssrc();
            let (aus, feedback) = tr.video_rx.as_mut().map_or_else(Default::default, |rx| (rx.poll(now_s), rx.feedback(now_s)));
            events.extend(tr.pictures(aus));
            for (fb, source) in feedback.into_iter().filter_map(|fb| Some((fb, tr.cfg.remote_ssrc?))) {
                let pkt = match fb {
                    Feedback::Nack(seqs) => {
                        tr.receiving.stats.nack_count += 1;
                        rtcp::nack(local_ssrc, source, &seqs)
                    }
                    Feedback::Pli => {
                        tr.receiving.stats.pli_count += 1;
                        rtcp::pli(local_ssrc, source)
                    }
                };
                if let Ok(enc) = self.tx_srtp.protect_rtcp(&pkt) {
                    self.pending_tx.push_back(enc);
                }
            }
            if now_s - tr.last_rtcp_s < RTCP_REPORT_INTERVAL_S { continue; }
            tr.last_rtcp_s = now_s;
            let heard = tr.cfg.remote_ssrc.filter(|_| tr.receiving.range.is_some());
            let mut block = heard.map(|source| tr.receiving.report(source, now_s));
            for s in &tr.sending {
                let sender = s.info(ntp, now_s);
                // What was received is reported once; a layer that sends nothing has no more to say.
                let block = block.take();
                if sender.is_none() && block.is_none() { continue; }
                if let Ok(enc) = self.tx_srtp.protect_rtcp(&rtcp::named_report(s.layer.ssrc, &self.cname, sender, block)) {
                    self.pending_tx.push_back(enc);
                }
            }
        }
        events
    }

    pub fn stats_snapshot(&self) -> RtpMuxStats {
        RtpMuxStats {
            outbound: self.transceivers.iter().flat_map(|t| &t.sending).map(|s| s.stats.clone()).collect(),
            inbound: self.transceivers.iter().map(|t| &t.receiving.stats).filter(|s| s.packets_received != 0).cloned().collect(),
        }
    }
}

impl TransceiverState {
    /// Counts pictures that are whole and hands them on.
    fn pictures(&mut self, aus: Vec<AccessUnit>) -> impl Iterator<Item = MuxEvent> + use<> {
        let stats = &mut self.receiving.stats;
        stats.frames_received += aus.len() as u64;
        stats.keyframes_received += aus.iter().filter(|au| au.keyframe).count() as u64;
        let mid = self.cfg.mid.clone();
        let codec = self.video_rx.as_ref().map(|rx| rx.codec).unwrap_or_default();
        aus.into_iter().map(move |au| MuxEvent::VideoAccessUnit { mid: mid.clone(), codec, au })
    }
}

/// The extensions that tell the peer which section, and which layer of it, a packet belongs to.
fn sender_extensions<'a>(mid: &'a str, mid_id: Option<u8>, rid: Option<&'a str>, rid_id: Option<u8>) -> Vec<rtp::Extension<'a>> {
    [mid_id.map(|id| (id, mid.as_bytes())), rid_id.and_then(|id| Some((id, rid?.as_bytes())))].into_iter().flatten().collect()
}

/// RFC 4588 §4: wraps a plain RTP packet into an RTX packet (2-byte OSN prepended to payload).
fn wrap_rtx_packet(orig: &[u8], rtx_pt: u8, rtx_seq: u16, rtx_ssrc: u32, extensions: &[rtp::Extension]) -> Option<Vec<u8>> {
    let hdr = rtp::parse(orig)?;
    let payload = [&hdr.seq.to_be_bytes()[..], orig.get(hdr.payload.0..hdr.payload.1)?].concat();
    rtp::packet(rtx_pt, rtx_seq, hdr.timestamp, rtx_ssrc, hdr.marker, extensions, &payload)
}

/// RFC 4588 §4: unwraps an RTX packet back into its original base RTP packet.
fn unwrap_rtx_packet(rtx: &[u8], hdr: rtp::RtpHeader, base_pt: u8, base_ssrc: u32) -> Option<Vec<u8>> {
    let (osn, payload) = rtx.get(hdr.payload.0..hdr.payload.1)?.split_first_chunk::<2>()?;
    rtp::packet(base_pt, u16::from_be_bytes(*osn), hdr.timestamp, base_ssrc, hdr.marker, &[], payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;

    fn pair() -> [RtpMux; 2] {
        [false, true].map(|client| RtpMux::new(&SrtpKeys::split(Secret([0x42u8; 60]), client), "cname").unwrap())
    }

    fn video(mid: &str, layers: &[(Option<&str>, u32)], extensions: ExtensionIds) -> TransceiverConfig {
        TransceiverConfig {
            mid: mid.into(), kind: MediaKind::Video,
            layers: layers.iter().map(|(rid, ssrc)| SendLayer {
                video_codec: VideoCodec::H264, rid: rid.map(str::to_string), ssrc: *ssrc, rtx_ssrc: Some(ssrc + 1), payload_type: 102, rtx_payload_type: Some(103),
                clock_rate: 90_000,
            }).collect(),
            remote_ssrc: None, remote_rtx_ssrc: None,
            receives: vec![ReceivedPayload { video_codec: VideoCodec::H264, payload_type: 102, rtx_payload_type: Some(103), clock_rate: 90_000, event: false }], extensions,
        }
    }

    /// A keyframe (SPS + PPS + IDR) that takes more than one packet.
    fn keyframe() -> Vec<u8> {
        let mut au = vec![0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80, 0, 0, 0, 1, 0x65];
        au.resize(2200, 0xaa);
        au
    }

    #[test]
    fn vp8_passes_srtp_and_reorders_fragments() {
        let [mut a, mut b] = pair();
        for (mux, ssrc) in [(&mut a, 10), (&mut b, 20)] {
            let mut cfg = video("cam", &[(None, ssrc)], ExtensionIds { mid: Some(1), ..Default::default() });
            cfg.layers[0].payload_type = 96;
            cfg.layers[0].video_codec = VideoCodec::Vp8;
            cfg.receives.push(ReceivedPayload { video_codec: VideoCodec::Vp8, payload_type: 96, clock_rate: 90_000, ..Default::default() });
            mux.upsert_transceiver(cfg);
        }
        let mut frame = vec![0x10, 0, 0, 0x9d, 1, 0x2a, 16, 0, 16, 0];
        frame.resize(3000, 0x5e);
        let packets = a.send_video("cam", 0, 90_000, &frame, true, 0.1);
        assert_eq!(packets.len(), 3);
        assert!(b.receive_packet(&packets[0], 0.1).is_empty());
        assert!(b.receive_packet(&packets[2], 0.11).is_empty());
        assert!(matches!(b.receive_packet(&packets[1], 0.12).as_slice(),
            [MuxEvent::VideoAccessUnit { codec: VideoCodec::Vp8, au, .. }] if au.keyframe && au.timestamp == 90_000 && au.data == frame));
    }

    #[test]
    fn paced_transport_feedback_uses_actual_departures() {
        let [mut a, mut b] = pair();
        let ids = ExtensionIds { mid: Some(1), transport_cc: Some(3), ..Default::default() };
        a.upsert_transceiver(video("1", &[(None, 10)], ids));
        b.upsert_transceiver(video("1", &[(None, 20)], ids));
        let mut pacer = RtpPacer::default();
        a.queue_video("1", 0, 90_000, &keyframe(), true, 800, &mut pacer);
        let mut packets = vec![];
        a.send_paced("1", 0, 0, 800, &mut pacer, &mut packets);
        assert!(pacer.bytes > 0 && !packets.is_empty());
        let before = packets.len();
        a.send_paced("1", 0, 0, 800, &mut pacer, &mut packets);
        assert_eq!(before, packets.len());
        a.send_paced("1", 0, 20, 800, &mut pacer, &mut packets);
        assert_eq!(pacer.bytes, 0);
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(rtp::parse_extension(p, 3), Some(&(i as u16).to_be_bytes()[..]));
            if i != 1 { b.receive_packet(p, 0.1); }
        }
        b.poll_periodic(0.13);
        let report = b.poll_transmit().unwrap();
        assert!(a.receive_packet(&report, 0.15).iter()
            .any(|e| matches!(e, MuxEvent::TransportRate { bitrate_bps, .. } if *bitrate_bps < 800_000)));
    }

    #[test]
    fn rtp_mux_rtx_and_mid_dynamic_routing() {
        let [mut a, mut b] = pair();
        let ids = ExtensionIds { mid: Some(1), ..Default::default() };
        a.upsert_transceiver(TransceiverConfig { remote_ssrc: Some(2001), remote_rtx_ssrc: Some(2002), ..video("1", &[(None, 1001)], ids) });
        // Receiver starts with unknown remote_ssrc to exercise dynamic MID latching.
        b.upsert_transceiver(video("1", &[(None, 2001)], ids));

        let pkts = a.send_video("1", 0, 90_000, &keyframe(), true, 0.1);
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
            recovered.iter().any(|e| matches!(e, MuxEvent::VideoAccessUnit { mid, au, codec: VideoCodec::H264 } if mid == "1" && au.keyframe)),
            "RTX recovery completes the keyframe access unit"
        );
        let (sent, got) = (&a.stats_snapshot().outbound[0], &b.stats_snapshot().inbound[0]);
        assert_eq!((sent.nack_count, sent.retransmitted_packets_sent, got.nack_count, got.retransmitted_packets_received), (1, 1, 1, 1));
        assert_eq!((got.packets_lost, got.frames_received, got.packets_received), (0, 1, sent.packets_sent - 1));
        assert!(b.stats_snapshot().outbound[0].packets_sent == 0 && a.stats_snapshot().inbound.is_empty());
    }

    #[test]
    fn simulcast_layers_are_told_apart_by_their_rid() {
        let [mut a, mut b] = pair();
        a.upsert_transceiver(video("cam", &[(Some("lo"), 10), (Some("hi"), 20)], ExtensionIds { mid: Some(4), rid: Some(10), repaired_rid: Some(11), ..Default::default() }));
        // A middlebox takes every layer for a section of its own.
        for rid in ["lo", "hi"] {
            b.upsert_transceiver(video(rid, &[(None, if rid == "lo" { 30 } else { 40 })], ExtensionIds { mid: Some(10), ..Default::default() }));
        }
        for (layer, rid) in ["lo", "hi"].into_iter().enumerate() {
            let packets = a.send_video("cam", layer, 0, &keyframe(), true, 0.0);
            assert!(packets.iter().all(|p| rtp::parse_mid(p, 4) == Some(b"cam") && rtp::parse_extension(p, 10) == Some(rid.as_bytes())));
            let events: Vec<_> = packets.iter().flat_map(|p| b.receive_packet(p, 0.0)).collect();
            assert!(matches!(&events[..], [MuxEvent::VideoAccessUnit { mid, .. }] if mid == rid));
        }
        assert!(a.send_video("cam", 2, 0, &keyframe(), true, 0.0).is_empty());
        // A keyframe is asked of the layer that needs one.
        b.request_keyframe("hi");
        let asked = a.receive_packet(&b.poll_transmit().unwrap(), 0.0);
        assert!(asked.iter().all(|e| matches!(e, MuxEvent::KeyframeRequested { layer: 1, .. })) && asked.len() == 2);
        // A layer that goes takes nothing of the other with it.
        a.upsert_transceiver(video("cam", &[(Some("hi"), 20)], ExtensionIds { mid: Some(4), rid: Some(10), repaired_rid: Some(11), ..Default::default() }));
        assert_ne!(a.send_video("cam", 0, 3000, &keyframe(), true, 0.0).len(), 0);
        let stats = a.stats_snapshot().outbound;
        assert_eq!((stats.len(), stats[0].rid.as_deref(), stats[0].frames_encoded), (1, Some("hi"), 2));
    }

    #[test]
    fn reports_measure_loss_jitter_and_the_round_trip() {
        let [mut a, mut b] = pair();
        let audio = |ssrc, remote| TransceiverConfig {
            kind: MediaKind::Audio, remote_ssrc: Some(remote),
            receives: [(111, 48_000, false), (110, 48_000, true), (0, 8_000, false)]
                .map(|(payload_type, clock_rate, event)| ReceivedPayload { payload_type, clock_rate, event, ..Default::default() }).into(),
            layers: vec![SendLayer { ssrc, payload_type: 111, clock_rate: 48_000, ..Default::default() }],
            ..video("0", &[(None, ssrc)], ExtensionIds { mid: Some(4), audio_level: Some(1), ..Default::default() })
        };
        a.upsert_transceiver(audio(1, 2));
        b.upsert_transceiver(audio(2, 1));
        for i in 0..40u32 {
            let now = f64::from(i) * 0.02;
            let packet = a.send_audio("0", i * 960, i == 0, 33, &[7; 20], now).unwrap();
            // Every fourth is lost; what arrives is late by a constant 10 ms and now and then 5 ms more.
            if i % 4 != 3 { b.receive_packet(&packet, now + 0.01 + f64::from(i % 2) * 0.005); }
        }
        let got = b.stats_snapshot().inbound.remove(0);
        assert_eq!((got.packets_received, got.packets_lost, got.bytes_received, got.audio_level), (30, 9, 600, Some(33)));
        assert!(got.jitter > 0.001 && got.jitter < 0.006, "jitter {}", got.jitter);
        // The RTP time of an event stands still, which is no jitter.
        for i in 0..10 {
            let event = a.send_event("0", 110, 40 * 960, i == 0, &[5, 10, 0, i]).unwrap();
            assert!(matches!(&b.receive_packet(&event, 0.8 + f64::from(i) * 0.02)[..], [MuxEvent::AudioPacket { payload_type: 110, marker, .. }] if *marker == (i == 0)));
        }
        assert_eq!(b.stats_snapshot().inbound[0].jitter, got.jitter);
        let carry = |from: &mut RtpMux, to: &mut RtpMux, now: f64| {
            from.poll_periodic(now);
            while let Some(p) = from.poll_transmit() { to.receive_packet(&p, now + 0.05); }
        };
        carry(&mut a, &mut b, 1.0);
        let remote = b.stats_snapshot().inbound[0].remote.unwrap();
        assert_eq!((remote.packets_sent, remote.bytes_sent, remote.reports_sent), (50, 840, 1));
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() * 1000.0;
        assert!((remote.remote_timestamp_ms - wall).abs() < 60_000.0);
        carry(&mut b, &mut a, 1.5);
        let remote = a.stats_snapshot().outbound[0].remote.unwrap();
        assert_eq!((remote.packets_lost, remote.round_trip_time_measurements), (10, 1));
        assert!((remote.fraction_lost - 10.0 / 50.0).abs() < 0.01);
        assert!((remote.round_trip_time.unwrap() - 0.1).abs() < 0.005, "50 ms either way: {:?}", remote.round_trip_time);
        // The end of a stream is told once.
        a.say_goodbye(None, 2.0);
        let bye = a.poll_transmit().unwrap();
        assert!(matches!(&b.receive_packet(&bye, 2.05)[..], [MuxEvent::Goodbye { mid }] if mid == "0"));
        a.say_goodbye(Some("0"), 2.1);
        assert!(a.poll_transmit().is_none());
        a.remove_transceiver("0");
        assert!(a.stats_snapshot().outbound.is_empty() && a.send_audio("0", 0, false, 0, &[1], 2.0).is_none());
    }
}
