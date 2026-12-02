//! Bidirectional Opus RTP, H.264 reception, and their independently scheduled RTCP reports.

use crate::rtcp;
use crate::rtp::{self, AccessUnit, Feedback, H264Receiver};
use crate::srtp::{Session, SrtpError, SrtpKeys};
use std::{collections::{HashMap, VecDeque}, io};

/// Between receiver reports (each with REMB).
pub const REPORT_EVERY: f64 = 1.0;
/// The bandwidth a call is offered unless the app says otherwise: a phone
/// camera at a quality worth redrawing, which Wi-Fi carries easily. The
/// sender stays below it on its own when its packets get lost.
pub const DEFAULT_BITRATE: u64 = 4_000_000;

const OPUS_CLOCK: f64 = 48_000.0;
const AUDIO_REPORT_EVERY: f64 = 5.0;
const AUDIO_QUEUE: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioRefusal {
    /// DTLS has not opened, or the peer is closed.
    NotOpen,
    /// The open DTLS handshake did not negotiate an SRTP profile.
    NoSrtp,
    /// SRTP session initialization failed for this connection.
    NoSessions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioParams {
    /// The negotiated dynamic Opus payload type (96 through 127).
    pub payload_type: u8,
    pub local_ssrc: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MidExt {
    pub id: u8,
    pub audio: Vec<u8>,
    pub video: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioIn {
    pub seq: u16,
    pub timestamp: u32,
    pub marker: bool,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioStats {
    pub received: u64,
    pub sent: u64,
    pub bad_auth: u64,
    pub replayed: u64,
    pub not_open: u64,
    pub wrong_source: u64,
    pub send_dropped: u64,
    pub receive_dropped: u64,
    pub remote_lost_percent: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaStats {
    pub audio: AudioStats,
}

struct AudioSource {
    ssrc: u32,
    first: u64,
    highest: u64,
    received: u64,
    prior_expected: u64,
    prior_received: u64,
    jitter: f64,
    last_arrival: Option<(f64, u32)>,
    sender_report: Option<(u32, f64)>,
}

impl AudioSource {
    fn first(header: &rtp::RtpHeader) -> Self {
        let first = u64::from(header.seq);
        Self {
            ssrc: header.ssrc, first, highest: first, received: 0,
            prior_expected: 0, prior_received: 0, jitter: 0.0, last_arrival: None, sender_report: None,
        }
    }

    fn received(&mut self, header: &rtp::RtpHeader, now: f64) {
        let delta = header.seq.wrapping_sub(self.highest as u16) as i16;
        if delta > 0 {
            self.highest += delta as u64;
        }
        self.received += 1;
        update_jitter(&mut self.jitter, &mut self.last_arrival, OPUS_CLOCK, header.timestamp, now);
    }

    fn report(&mut self, now: f64) -> rtcp::Report {
        let expected = self.highest - self.first + 1;
        let interval = expected - self.prior_expected;
        let lost = interval.saturating_sub(self.received - self.prior_received);
        self.prior_expected = expected;
        self.prior_received = self.received;
        let (last_sr, delay_since_sr) = self.sender_report.map_or((0, 0), |(ntp, at)| (ntp, ((now - at) * 65536.0) as u32));
        rtcp::Report {
            source: self.ssrc,
            fraction_lost: if interval == 0 { 0 } else { (lost * 256 / interval).min(255) as u8 },
            cumulative_lost: expected.saturating_sub(self.received).min(0x7f_ffff) as u32,
            highest_seq: self.highest as u32, jitter: self.jitter as u32, last_sr, delay_since_sr,
        }
    }
}

// Keep a source's sequence space across close/reopen under the same SRTP keys.
#[derive(Default)]
struct AudioSender {
    seq: u16,
    packets: u32,
    octets: u32,
}

struct Audio {
    params: AudioParams,
    sender: AudioSender,
    source: Option<AudioSource>,
    next_report: f64,
    last_sent: Option<(u32, f64)>,
    rtp: VecDeque<(Vec<u8>, u32, u32)>, // protected packet, RTP timestamp, payload octets
    rtcp: Option<Vec<u8>>,
}

fn update_jitter(jitter: &mut f64, last: &mut Option<(f64, u32)>, clock: f64, timestamp: u32, now: f64) {
    if let Some((at, previous)) = last.replace((now, timestamp)) {
        let d = (now - at) * clock - timestamp.wrapping_sub(previous) as i32 as f64;
        *jitter += (d.abs() - *jitter) / 16.0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoParams {
    pub payload_type: u8,
    pub local_ssrc: u32,
    pub clock: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaEvent {
    Audio(AudioIn),
    Picture(AccessUnit),
}

struct Video {
    params: VideoParams,
    receiver: H264Receiver,
    media_ssrc: Option<u32>,
    /// The last sender report: the middle of its NTP time, when it came.
    sender_report: Option<(u32, f64)>,
    /// Packets received and lost at the last report.
    reported: (u64, u64),
    jitter: f64,
    last_arrival: Option<(f64, u32)>,
}

pub struct MediaLeg {
    // Reopening a track retains the old replay state, about 150 bytes per map entry, at signalling rate.
    inbound: Session,
    feedback_sources: Vec<u32>,
    outbound: Session,
    audio: Option<Audio>,
    inactive_senders: HashMap<u32, AudioSender>,
    initial_seq: u16,
    mid: Option<MidExt>,
    audio_stats: AudioStats,
    scratch: Vec<u8>,
    now: f64,
    video: Option<Video>,
    max_bitrate: u64,
    next_report: f64,
    out: VecDeque<Vec<u8>>,
}

impl MediaLeg {
    /// Opens the SRTP sessions. The report clock starts at `now` (seconds).
    pub fn new(keys: &SrtpKeys, now: f64) -> io::Result<Self> {
        let (remote_key, remote_salt) = keys.remote();
        let (local_key, local_salt) = keys.local();
        let mut random = [0; 2];
        makepad_network::tls::os_random(&mut random)?;
        Ok(Self {
            audio: None, inactive_senders: HashMap::new(),
            // Start in the lower half so initial packet loss cannot hide an immediate ROC change.
            initial_seq: u16::from_ne_bytes(random) >> 1,
            mid: None, audio_stats: AudioStats::default(), scratch: Vec::new(), now,
            inbound: Session::new(remote_key, remote_salt)?,
            feedback_sources: Vec::new(),
            outbound: Session::new(local_key, local_salt)?,
            video: None,
            max_bitrate: DEFAULT_BITRATE,
            next_report: now + REPORT_EVERY,
            out: VecDeque::new(),
        })
    }

    pub(crate) fn audio_params(&self) -> Option<AudioParams> {
        self.audio.as_ref().map(|audio| audio.params)
    }

    /// Open or close the audio stream at the supplied monotonic time in seconds.
    pub fn set_audio(&mut self, params: Option<AudioParams>, now: f64) {
        self.now = now;
        if self.audio_params() == params {
            return;
        }
        if let Some(audio) = self.audio.take() {
            self.inactive_senders.insert(audio.params.local_ssrc, audio.sender);
        }
        self.audio_stats.remote_lost_percent = 0;
        self.audio = params.map(|params| Audio {
            sender: self.inactive_senders.remove(&params.local_ssrc)
                .unwrap_or(AudioSender { seq: self.initial_seq, ..Default::default() }),
            params, source: None, next_report: now + AUDIO_REPORT_EVERY,
            last_sent: None, rtp: VecDeque::with_capacity(AUDIO_QUEUE), rtcp: None,
        });
    }

    pub fn set_mid(&mut self, mid: Option<MidExt>) {
        self.mid = mid;
    }

    pub fn stats(&self) -> MediaStats {
        MediaStats { audio: self.audio_stats }
    }

    /// Queue an Opus payload with its 48 kHz RTP timestamp and talkspurt marker.
    pub fn send_audio(&mut self, timestamp: u32, marker: bool, payload: &[u8]) -> bool {
        let Some(audio) = &mut self.audio else { return false };
        let mid = self.mid.as_ref().map(|mid| (mid.id, mid.audio.as_slice()));
        if !rtp::audio_packet(&mut self.scratch, audio.params.payload_type, audio.sender.seq,
                             timestamp, audio.params.local_ssrc, marker, mid, payload) {
            return false;
        }
        let Ok(packet) = self.outbound.protect_rtp(&self.scratch) else { return false };
        audio.sender.seq = audio.sender.seq.wrapping_add(1);
        if audio.rtp.len() == AUDIO_QUEUE {
            audio.rtp.pop_front();
            self.audio_stats.send_dropped += 1;
        }
        audio.rtp.push_back((packet, timestamp, payload.len() as u32));
        true
    }

    /// The video stream this leg hears and reports on; the same params again keep its state.
    pub fn set_video(&mut self, params: Option<VideoParams>) {
        if self.video.as_ref().map(|video| video.params) == params {
            return;
        }
        self.video = params.map(|params| Video {
            params,
            receiver: H264Receiver::default(),
            media_ssrc: None,
            sender_report: None,
            reported: (0, 0),
            jitter: 0.0,
            last_arrival: None,
        });
    }

    pub fn receive(&mut self, datagram: &[u8], now: f64, events: &mut Vec<MediaEvent>) {
        self.now = now;
        if self.video.is_none() && self.audio.is_none() {
            self.audio_stats.not_open += 1;
            return;
        }
        let result = if rtp::is_rtcp(datagram) {
            self.receive_rtcp(datagram, now)
        } else {
            self.receive_rtp(datagram, now, events)
        };
        match result {
            Err(SrtpError::NotAdmitted) => {
                if self.audio_stats.wrong_source == 0 {
                    eprintln!("WebRTC media: refused a packet from an unexpected source");
                }
                self.audio_stats.wrong_source += 1;
            }
            Err(SrtpError::Replayed) if self.audio.is_some() => self.audio_stats.replayed += 1,
            Err(_) if self.audio.is_some() => self.audio_stats.bad_auth += 1,
            _ => {}
        }
    }

    fn receive_rtcp(&mut self, datagram: &[u8], now: f64) -> Result<(), SrtpError> {
        let plain = self.inbound.unprotect_rtcp(datagram, |ssrc| {
            let audio_ssrc = self.audio.as_ref().and_then(|a| a.source.as_ref()).map(|s| s.ssrc);
            let video_ssrc = self.video.as_ref().and_then(|v| v.media_ssrc);
            if audio_ssrc == Some(ssrc) || video_ssrc == Some(ssrc) {
                return true;
            }
            let open_tracks = usize::from(self.audio.is_some()) + usize::from(self.video.is_some());
            if self.feedback_sources.len() < open_tracks {
                self.feedback_sources.push(ssrc);
                return true;
            }
            false
        })?;
        for (ssrc, ntp) in rtcp::sender_reports(&plain) {
            if let Some(video) = &mut self.video {
                if Some(ssrc) == video.media_ssrc { video.sender_report = Some((ntp, now)); }
            }
            if let Some(source) = self.audio.as_mut().and_then(|audio| audio.source.as_mut()) {
                if ssrc == source.ssrc { source.sender_report = Some((ntp, now)); }
            }
        }
        if let Some(audio) = &self.audio {
            if let Some(fraction) = rtcp::reported_loss(&plain, audio.params.local_ssrc) {
                self.audio_stats.remote_lost_percent = ((u16::from(fraction) * 100 + 128) / 256) as u8;
            }
        }
        Ok(())
    }

    fn receive_rtp(&mut self, datagram: &[u8], now: f64, events: &mut Vec<MediaEvent>) -> Result<(), SrtpError> {
        enum Track<'a> {
            Audio(&'a mut Audio),
            Video(&'a mut Video),
        }
        // Select once from the clear payload type. Only unprotect can authorize using the selection.
        let pt = datagram.get(1).map(|byte| byte & 0x7f);
        let track = if let Some(audio) = self.audio.as_mut().filter(|a| Some(a.params.payload_type) == pt) {
            Some(Track::Audio(audio))
        } else {
            self.video.as_mut().filter(|v| Some(v.params.payload_type) == pt).map(Track::Video)
        };
        let plain = self.inbound.unprotect_rtp(datagram, |_, _| match &track {
            Some(Track::Audio(audio)) => audio.source.is_none(),
            Some(Track::Video(video)) => video.media_ssrc.is_none(),
            None => false,
        })?;
        let Some(header) = rtp::parse(&plain) else { return Ok(()) };
        match track {
            Some(Track::Audio(audio)) => {
                let source = audio.source.get_or_insert_with(|| {
                    self.feedback_sources.retain(|&ssrc| ssrc != header.ssrc);
                    AudioSource::first(&header)
                });
                if source.ssrc != header.ssrc { return Err(SrtpError::NotAdmitted) }
                source.received(&header, now);
                self.audio_stats.received += 1;
                events.push(MediaEvent::Audio(AudioIn {
                    seq: header.seq, timestamp: header.timestamp, marker: header.marker,
                    payload: plain[header.payload.0..header.payload.1].to_vec(),
                }));
            }
            Some(Track::Video(video)) => {
                let source = video.media_ssrc.get_or_insert_with(|| {
                    self.feedback_sources.retain(|&ssrc| ssrc != header.ssrc);
                    header.ssrc
                });
                if *source != header.ssrc { return Err(SrtpError::NotAdmitted) }
                update_jitter(&mut video.jitter, &mut video.last_arrival, f64::from(video.params.clock.max(1)), header.timestamp, now);
                events.extend(video.receiver.push(&plain, now).into_iter().map(MediaEvent::Picture));
                self.feedback(now);
            }
            None => return Err(SrtpError::NotAdmitted),
        }
        Ok(())
    }

    /// Asks the sender for a keyframe now (a PLI).
    pub fn ask_keyframe(&mut self) {
        if let Some(Video { params, media_ssrc: Some(media), .. }) = &self.video {
            let pli = rtcp::pli(params.local_ssrc, *media);
            self.send_rtcp(&pli);
        }
    }

    /// What REMB offers the sender, in bits per second.
    pub fn set_max_bitrate(&mut self, bps: u64) {
        self.max_bitrate = bps;
    }

    pub fn poll(&mut self, now: f64, events: &mut Vec<MediaEvent>) {
        self.now = now;
        if let Some(audio) = &mut self.audio {
            if now >= audio.next_report {
                audio.next_report = now + AUDIO_REPORT_EVERY;
                let sender = audio.last_sent.take().map(|(timestamp, at)| rtcp::SenderInfo {
                    ntp: ((now as u64) << 32) | ((now.fract() * 4294967296.0) as u32 as u64),
                    timestamp: timestamp.wrapping_add(((now - at) * OPUS_CLOCK).round() as u32),
                    packets: audio.sender.packets, octets: audio.sender.octets,
                });
                let block = audio.source.as_mut().map(|source| source.report(now));
                let plain = rtcp::audio_report(audio.params.local_ssrc, sender, block);
                audio.rtcp = self.outbound.protect_rtcp(&plain).ok();
            }
        }
        if let Some(video) = &mut self.video {
            events.extend(video.receiver.poll(now).into_iter().map(MediaEvent::Picture));
            self.feedback(now);
        }
        if self.video.is_some() && now >= self.next_report {
            self.next_report = now + REPORT_EVERY;
            self.report(now);
        }
    }

    pub fn next_wake(&self, _now: f64) -> f64 {
        let video = self.video.as_ref().map_or(f64::INFINITY, |video| {
            video.receiver.next_deadline().map_or(self.next_report, |at| at.min(self.next_report))
        });
        self.audio.as_ref().map_or(video, |audio| {
            if audio.rtp.is_empty() && audio.rtcp.is_none() { video.min(audio.next_report) } else { 0.0 }
        })
    }

    /// Takes the next protected datagram to send, using the most recent poll time.
    pub fn transmit(&mut self) -> Option<Vec<u8>> {
        if let Some(audio) = &mut self.audio {
            if let Some((packet, timestamp, octets)) = audio.rtp.pop_front() {
                audio.sender.packets = audio.sender.packets.wrapping_add(1);
                audio.sender.octets = audio.sender.octets.wrapping_add(octets);
                audio.last_sent = Some((timestamp, self.now));
                self.audio_stats.sent += 1;
                return Some(packet);
            }
            if let Some(report) = audio.rtcp.take() { return Some(report) }
        }
        self.out.pop_front()
    }

    fn feedback(&mut self, now: f64) {
        let Some(Video { params, media_ssrc: Some(media), receiver, .. }) = &mut self.video else { return };
        let mut compound = Vec::new();
        for feedback in receiver.feedback(now) {
            compound.extend(match feedback {
                Feedback::Nack(lost) => rtcp::nack(params.local_ssrc, *media, &lost),
                Feedback::Pli => rtcp::pli(params.local_ssrc, *media),
            });
        }
        if !compound.is_empty() {
            self.send_rtcp(&compound);
        }
    }

    fn report(&mut self, now: f64) {
        let Some(video) = &mut self.video else { return };
        let Some(media) = video.media_ssrc else { return };
        let (received, lost) = (video.receiver.received, video.receiver.lost);
        let (got, missed) = (received - video.reported.0, lost - video.reported.1);
        video.reported = (received, lost);
        let (last_sr, delay_since_sr) = video.sender_report.map_or((0, 0), |(ntp, at)| (ntp, ((now - at) * 65536.0) as u32));
        let report = rtcp::Report {
            source: media,
            fraction_lost: if got + missed == 0 { 0 } else { (missed * 256 / (got + missed)).min(255) as u8 },
            cumulative_lost: lost.min(u32::MAX as u64) as u32,
            // The receiver counts its first cycle as one.
            highest_seq: video.receiver.highest().map_or(0, |h| h.saturating_sub(1 << 16) as u32),
            jitter: video.jitter as u32,
            last_sr,
            delay_since_sr,
        };
        let mut compound = rtcp::receiver_report(video.params.local_ssrc, &report);
        compound.extend(rtcp::remb(video.params.local_ssrc, self.max_bitrate, &[media]));
        self.send_rtcp(&compound);
    }

    fn send_rtcp(&mut self, plain: &[u8]) {
        if let Ok(packet) = self.outbound.protect_rtcp(plain) {
            self.out.push_back(packet);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: AudioParams = AudioParams { payload_type: 111, local_ssrc: 55 };
    const PHONE: u32 = 77;

    fn peers() -> (MediaLeg, Session, Session) {
        let keys = SrtpKeys::split(crate::Secret(std::array::from_fn(|i| i as u8)), true);
        let mut leg = MediaLeg::new(&keys, 0.0).unwrap();
        leg.set_audio(Some(HOME), 0.0);
        let (key, salt) = keys.remote();
        let phone_send = Session::new(key, salt).unwrap();
        let (key, salt) = keys.local();
        (leg, phone_send, Session::new(key, salt).unwrap())
    }

    fn packet(phone: &mut Session, pt: u8, seq: u16, ssrc: u32) -> Vec<u8> {
        let mut plain = Vec::new();
        assert!(rtp::audio_packet(&mut plain, pt, seq, u32::from(seq) * 960, ssrc, false, None, &[42]));
        phone.protect_rtp(&plain).unwrap()
    }

    #[test]
    fn a_wrong_payload_type_or_second_source_is_dropped() {
        let (mut leg, mut phone, _) = peers();
        let mut events = Vec::new();
        leg.receive(&packet(&mut phone, 100, 0, 99), 0.0, &mut events);
        let mut plain = Vec::new();
        assert!(rtp::audio_packet(&mut plain, 111, 1, 960, PHONE, true, Some((1, b"voice")), &[7, 8, 9]));
        plain[0] |= 0x20;
        plain.extend_from_slice(&[0, 2]);
        leg.receive(&phone.protect_rtp(&plain).unwrap(), 0.0, &mut events);
        leg.receive(&packet(&mut phone, 111, 2, 99), 0.0, &mut events);
        assert!(matches!(&events[..], [MediaEvent::Audio(a)] if a.seq == 1 && a.payload == [7, 8, 9]));
        assert_eq!((leg.stats().audio.wrong_source, leg.stats().audio.received), (2, 1));
        assert!(leg.transmit().is_none());
    }

    #[test]
    fn a_peer_with_many_sources_grows_nothing() {
        let (mut leg, mut phone, _) = peers();
        let mut events = Vec::new();
        let mut video = VideoParams { payload_type: HOME.payload_type, local_ssrc: 60, clock: 90_000 };
        leg.set_video(Some(video));
        leg.receive(&packet(&mut phone, HOME.payload_type, 1, PHONE), 0.0, &mut events);
        leg.receive(&packet(&mut phone, HOME.payload_type, 1, 80), 0.0, &mut events);
        assert!(matches!(&events[..], [MediaEvent::Audio(a)] if a.seq == 1));
        assert_eq!(leg.video.as_ref().unwrap().media_ssrc, None, "audio wins a shared payload type");
        assert_eq!(leg.inbound.receive_sources(), (1, 0), "video cannot admit on audio's behalf");
        assert_eq!(leg.stats().audio.wrong_source, 1);

        video.payload_type = 102;
        leg.set_video(Some(video));
        let report = |phone: &mut Session, ssrc, loss| {
            let block = rtcp::Report { source: HOME.local_ssrc, fraction_lost: loss, ..Default::default() };
            phone.protect_rtcp(&rtcp::receiver_report(ssrc, &block)).unwrap()
        };
        let camera = 81;
        leg.receive(&report(&mut phone, camera, 64), 0.1, &mut events);
        leg.receive(&report(&mut phone, 82, 128), 0.1, &mut events);
        assert_eq!(leg.stats().audio.remote_lost_percent, 50, "second feedback source was read");
        leg.receive(&packet(&mut phone, video.payload_type, 1, camera), 0.2, &mut events);
        for (ssrc, fraction, percent) in [(PHONE, 64, 25), (camera, 128, 50), (83, 192, 75)] {
            leg.receive(&report(&mut phone, ssrc, fraction), 0.3, &mut events);
            assert_eq!(leg.stats().audio.remote_lost_percent, percent, "read report from {ssrc}");
        }
        assert_eq!(leg.inbound.receive_sources(), (2, 4), "the camera freed its feedback slot");

        let sources = 2048;
        for ssrc in 100..100 + sources {
            for pt in [HOME.payload_type, video.payload_type] {
                leg.receive(&packet(&mut phone, pt, 1, ssrc), 0.4, &mut events);
            }
            leg.receive(&report(&mut phone, ssrc, 0), 0.4, &mut events);
            assert_eq!(leg.inbound.receive_sources(), (2, 4), "refused source {ssrc} kept no state");
        }
        let stats = leg.stats().audio;
        assert_eq!((stats.wrong_source, stats.bad_auth, stats.replayed), (1 + 3 * u64::from(sources), 0, 0));
        assert_eq!(stats.remote_lost_percent, 75, "refused reports did not reach the track");
        events.clear();
        let next = packet(&mut phone, HOME.payload_type, 2, PHONE);
        leg.receive(&next, 0.5, &mut events);
        assert!(matches!(&events[..], [MediaEvent::Audio(a)] if a.seq == 2 && a.payload == [42]));
        assert_eq!(leg.stats().audio.received, 2);

        leg.set_audio(None, 0.6);
        leg.set_audio(Some(HOME), 0.6);
        leg.receive(&next, 0.6, &mut events);
        assert_eq!(leg.stats().audio.replayed, 1, "reopening preserves the old replay window");
        leg.receive(&packet(&mut phone, HOME.payload_type, 1, 84), 0.7, &mut events);
        leg.receive(&report(&mut phone, 84, 64), 0.7, &mut events);
        assert_eq!(leg.inbound.receive_sources(), (3, 5), "replacement media added one window per protocol");
    }

    #[test]
    fn a_replayed_packet_is_dropped() {
        let (mut leg, mut phone, _) = peers();
        let original = packet(&mut phone, 111, 1, PHONE);
        let mut events = Vec::new();
        leg.receive(&original, 0.0, &mut events);
        let mut forged = original.clone();
        *forged.last_mut().unwrap() ^= 1;
        leg.receive(&forged, 0.1, &mut events);
        leg.receive(&original, 0.2, &mut events);
        let stats = leg.stats().audio;
        assert_eq!((events.len(), stats.bad_auth, stats.replayed), (1, 1, 1), "authenticate before replay");
        assert!(leg.transmit().is_none());
    }

    #[test]
    fn a_full_audio_queue_drops_the_oldest() {
        let (mut leg, _, mut phone) = peers();
        for n in 0..20 { assert!(leg.send_audio(n, false, &[n as u8])); }
        for n in 4..20 {
            let bytes = phone.unprotect_rtp(&leg.transmit().unwrap(), |_, _| true).unwrap();
            assert_eq!(bytes[12..], [n], "latest 16 packets in order");
        }
        assert!(leg.transmit().is_none());
        assert_eq!((leg.stats().audio.send_dropped, leg.stats().audio.sent), (4, 16));
    }

    #[test]
    fn the_mid_extension_is_written_when_asked() {
        let (mut leg, _, mut phone) = peers();
        for (id, extension) in [(3, &[0xbe, 0xde, 0, 1, 0x31, b'a', b'0', 0][..]),
                                (22, &[0x10, 0, 0, 1, 22, 2, b'a', b'0'][..])] {
            leg.set_mid(Some(MidExt { id, audio: b"a0".to_vec(), video: vec![] }));
            assert!(leg.send_audio(123, true, &[11]));
            let bytes = phone.unprotect_rtp(&leg.transmit().unwrap(), |_, _| true).unwrap();
            assert_eq!(&bytes[..2], &[0x90, 0x80 | 111]);
            assert_eq!(&bytes[12..bytes.len()-1], extension);
            assert_eq!(rtp::parse(&bytes).unwrap().payload, (20, 21));
        }
        leg.set_mid(None);
        assert!(leg.send_audio(143, false, &[9]));
        let bytes = phone.unprotect_rtp(&leg.transmit().unwrap(), |_, _| true).unwrap();
        assert_eq!((bytes[0], &bytes[12..]), (0x80, &[9][..]));
    }

    #[test]
    fn reports_go_out_every_five_seconds() {
        let (mut leg, mut send, mut hear) = peers();
        let mut events = Vec::new();
        leg.poll(4.999, &mut events);
        assert!(leg.transmit().is_none());
        leg.poll(5.0, &mut events);
        let plain = hear.unprotect_rtcp(&leg.transmit().unwrap(), |_| true).unwrap();
        assert_eq!(&plain[..8], &[0x80, 201, 0, 1, 0, 0, 0, 55], "idle RR without source");
        assert_eq!(&plain[8..], b"\x81\xca\x00\x03\x00\x00\x00\x37\x01\x04home\0\0");
        // Ten isolated losses across an RTP sequence wrap, with the last packet delivered.
        for i in 0..100u16 {
            if i % 10 == 8 { continue }
            let seq = 65520u16.wrapping_add(i);
            let mut p = Vec::new();
            assert!(rtp::audio_packet(&mut p, 111, seq, u32::from(i) * 960, PHONE, false, None, &[1]));
            leg.receive(&send.protect_rtp(&p).unwrap(), 5.0 + f64::from(i) / 50.0, &mut events);
        }
        leg.poll(9.0, &mut events);
        assert!(leg.send_audio(900, true, &[1, 2, 3]));
        assert!(hear.unprotect_rtp(&leg.transmit().unwrap(), |_, _| true).is_ok());
        leg.poll(9.999, &mut events);
        assert!(leg.transmit().is_none());
        leg.poll(10.0, &mut events);
        let sr = hear.unprotect_rtcp(&leg.transmit().unwrap(), |_| true).unwrap();
        let word = |at| u32::from_be_bytes(sr[at..at + 4].try_into().unwrap());
        assert_eq!(&sr[..4], &[0x81, 200, 0, 12], "SR with one block");
        assert_eq!((word(4), word(8), word(12), word(16)), (55, 10, 0, 48900));
        assert_eq!((word(20), word(24), word(28)), (1, 3, PHONE));
        assert_eq!((sr[32], word(32) & 0xffffff, word(36), word(40)), (25, 10, 65619, 0));
        assert_eq!(&sr[52..], &plain[8..], "SDES in each compound");
        // Only a reception block about home changes the reported loss.
        let block = rtcp::Report { source: HOME.local_ssrc, fraction_lost: 26, ..Default::default() };
        leg.receive(&send.protect_rtcp(&rtcp::receiver_report(PHONE, &block)).unwrap(), 11.0, &mut events);
        assert_eq!(leg.stats().audio.remote_lost_percent, 10);
        leg.poll(15.0, &mut events);
        let rr = hear.unprotect_rtcp(&leg.transmit().unwrap(), |_| true).unwrap();
        assert_eq!(&rr[..4], &[0x81, 201, 0, 7], "back to RR after a silent interval");
        leg.poll(20.0, &mut events);
        leg.set_audio(None, 20.0);
        leg.poll(25.0, &mut events);
        assert!(leg.transmit().is_none(), "close discards pending reports and cancels their clock");
        assert!(leg.next_wake(25.0).is_infinite());
    }
}
