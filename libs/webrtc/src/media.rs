//! Opus and H.264 RTP both ways on up to four slots (voice, share sound, camera, share), and
//! their independently scheduled RTCP.
//!
//! Every stream shares the one SRTP session pair and the one checked path. An arriving packet
//! is given to a slot by its source: one the slot's offer declared, or one the slot took in
//! when its first authenticated packet named the slot's MID (RFC 8285). A slot holds two
//! sources at most, so a peer cannot make the leg keep state by inventing them. What we send
//! goes out in the order the owner asks for: [`MediaLeg::transmit_priority`] for sound and
//! feedback, [`MediaLeg::transmit_video`] for pictures.

use crate::rtcp::{self, InboundFeedback};
use crate::rtp::{self, AccessUnit, Feedback, H264Receiver};
use crate::sdp::{AnsweredSession, AudioSlot, Direction, VideoSlot};
use crate::srtp::{Session, SrtpError, SrtpKeys};
use std::{collections::{HashMap, VecDeque}, io};

/// Between receiver reports (each with REMB).
pub const REPORT_EVERY: f64 = 1.0;
/// The bandwidth a call is offered unless the app says otherwise: a phone
/// camera at a quality worth redrawing, which Wi-Fi carries easily. The
/// sender stays below it on its own when its packets get lost.
pub const DEFAULT_BITRATE: u64 = 4_000_000;
/// The packets of each video slot kept, as sent, for the browser's NACKs.
pub const VIDEO_RTX_CACHE: usize = 512;
/// Keep at most half a second at the configured video rate, or one large keyframe.
fn queue_budget(bitrate: u64) -> usize {
    usize::try_from(bitrate / 16).unwrap_or(usize::MAX).max(rtp::H264_MTU)
}
/// The retransmissions a video slot answers NACKs with in one [`VIDEO_RTX_WINDOW`], so a
/// browser cannot make us send more than it lost.
pub const VIDEO_RTX_PER_WINDOW: u32 = 32;
/// Seconds.
pub const VIDEO_RTX_WINDOW: f64 = 0.1;
/// Seconds between two [`MediaEvent::KeyframeRequested`] of one slot.
pub const KEYFRAME_REQUEST_EVERY: f64 = 0.2;
/// The sources a slot hears: the one in use and its replacement.
const SLOT_SOURCES: usize = 2;

const OPUS_CLOCK: f64 = 48_000.0;
const VIDEO_CLOCK: u32 = 90_000;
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
pub struct VideoStats {
    /// Packets sent, retransmissions not counted.
    pub sent: u64,
    pub retransmitted: u64,
    /// Packets and whole pictures not sent because the queue was full.
    pub send_dropped: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaStats {
    pub audio: AudioStats,
    /// By [`VideoSlot`].
    pub video: [VideoStats; 2],
}

/// One Opus stream of a session, as negotiated ([`MediaConfig::from_answer`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioSlotConfig {
    /// The section's MID: written on what we send, and what a new source must name.
    pub mid: Vec<u8>,
    pub direction: Direction,
    pub payload_type: u8,
    /// Our source. One per slot for the life of the session: a stream's sequence numbers are
    /// kept by it across a close and a reopen.
    pub local_ssrc: u32,
    /// The sources the offer declared.
    pub remote_ssrcs: Vec<u32>,
}

/// One H.264 stream of a session, as negotiated. The fields are [`AudioSlotConfig`]'s.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VideoSlotConfig {
    pub mid: Vec<u8>,
    pub direction: Direction,
    pub payload_type: u8,
    pub local_ssrc: u32,
    pub remote_ssrcs: Vec<u32>,
}

/// Every slot of a session. A slot that is `None` or `Inactive` is closed: nothing of it is
/// sent or taken.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaConfig {
    /// The RFC 8285 ID of the MID extension.
    pub mid_ext_id: Option<u8>,
    /// By [`AudioSlot`].
    pub audio: [Option<AudioSlotConfig>; 2],
    /// By [`VideoSlot`].
    pub video: [Option<VideoSlotConfig>; 2],
}

impl MediaConfig {
    /// What an answer negotiated.
    pub fn from_answer(answer: &AnsweredSession) -> Self {
        let audio = |at: usize| answer.audio[at].as_ref().map(|slot| AudioSlotConfig {
            mid: slot.mid.as_bytes().to_vec(), direction: slot.direction, payload_type: slot.payload_type,
            local_ssrc: slot.local_ssrc, remote_ssrcs: slot.remote_ssrcs.clone(),
        });
        let video = |at: usize| answer.video[at].as_ref().map(|slot| VideoSlotConfig {
            mid: slot.mid.as_bytes().to_vec(), direction: slot.direction, payload_type: slot.payload_type,
            local_ssrc: slot.local_ssrc, remote_ssrcs: slot.remote_ssrcs.clone(),
        });
        Self { mid_ext_id: answer.mid_ext_id, audio: [audio(0), audio(1)], video: [video(0), video(1)] }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotKey {
    Audio(AudioSlot),
    Video(VideoSlot),
}

/// What a slot is on the wire, and the sources it hears.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Wire {
    mid: Vec<u8>,
    direction: Direction,
    payload_type: u8,
    local_ssrc: u32,
    /// Opened by the single-stream calls (`set_audio`, `set_video`): one source, and the first
    /// such slot takes a packet that names no MID.
    single: bool,
    /// The sources bound to the slot, oldest first.
    bound: Vec<u32>,
}

impl Wire {
    fn max_sources(&self) -> usize { if self.single { 1 } else { SLOT_SOURCES } }
    fn same_stream(&self, other: &Wire) -> bool {
        (&self.mid, self.payload_type, self.local_ssrc, self.single) == (&other.mid, other.payload_type, other.local_ssrc, other.single)
    }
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
    wire: Wire,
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
    Audio { slot: AudioSlot, packet: AudioIn },
    Picture { slot: VideoSlot, au: AccessUnit },
    /// The browser asked for a keyframe of the slot we send (a PLI or a FIR), or pictures were
    /// dropped because the link fell behind: the encoder should make one now.
    KeyframeRequested { slot: VideoSlot },
    /// What the browser says of the slot we send: its bitrate estimate (REMB; `u64::MAX` until
    /// it gave one) and the share of our packets it lost (its reception reports).
    SendRateHint { slot: VideoSlot, max_bitrate_bps: u64, loss_percent: u8 },
}

/// A slot's sending side. Its sequence numbers and counts outlive the slot (kept by its SSRC),
/// so the SRTP rollover counter of a stream stays right across a close and a reopen.
#[derive(Default)]
struct VideoSender {
    seq: u16,
    packets: u32,
    octets: u32,
    /// Protected packets as sent, at `seq % VIDEO_RTX_CACHE`; made at the first packet.
    sent: Vec<Option<(u16, Vec<u8>)>>,
}

impl VideoSender {
    fn remember(&mut self, packet: &[u8]) {
        if self.sent.is_empty() {
            self.sent.resize_with(VIDEO_RTX_CACHE, || None);
        }
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        self.sent[usize::from(seq) % VIDEO_RTX_CACHE] = Some((seq, packet.to_vec()));
    }

    fn sent(&self, seq: u16) -> Option<&[u8]> {
        match self.sent.get(usize::from(seq) % VIDEO_RTX_CACHE)? {
            Some((kept, packet)) if *kept == seq => Some(packet),
            _ => None,
        }
    }
}

struct Video {
    wire: Wire,
    clock: u32,
    receiver: H264Receiver,
    /// The source the receiver follows.
    media_ssrc: Option<u32>,
    /// The last sender report: the middle of its NTP time, when it came.
    sender_report: Option<(u32, f64)>,
    /// Packets received and lost at the last report.
    reported: (u64, u64),
    jitter: f64,
    last_arrival: Option<(f64, u32)>,
    /// What REMB offers the sender of this slot.
    max_bitrate: u64,
    sender: VideoSender,
    /// Protected packets to send, with their payload octets.
    queue: VecDeque<(Vec<u8>, u32)>,
    queued_bytes: usize,
    retransmit: VecDeque<Vec<u8>>,
    /// Pictures were dropped: nothing but a keyframe is taken until one comes.
    wait_key: bool,
    /// A keyframe request for the owner that waits for [`KEYFRAME_REQUEST_EVERY`].
    key_wanted: bool,
    last_key_event: Option<f64>,
    /// When the retransmission window began, and what it has sent.
    rtx_window: (f64, u32),
    /// The RTP timestamp last sent, and when.
    last_sent: Option<(u32, f64)>,
    sent_since_report: bool,
    remote_bitrate: Option<u64>,
    remote_loss: u8,
    stats: VideoStats,
}

impl Video {
    fn stop_receiving(&mut self) {
        self.receiver = H264Receiver::default();
        self.media_ssrc = None;
        self.sender_report = None;
        self.reported = (0, 0);
        self.jitter = 0.0;
        self.last_arrival = None;
    }

    fn stop_sending(&mut self) {
        self.queue.clear();
        self.queued_bytes = 0;
        self.retransmit.clear();
        self.wait_key = false;
        self.key_wanted = false;
    }

    /// A keyframe request for the owner, unless one went out less than
    /// [`KEYFRAME_REQUEST_EVERY`] ago.
    fn key_event(&mut self, now: f64) -> bool {
        if self.last_key_event.is_some_and(|at| now - at < KEYFRAME_REQUEST_EVERY) {
            return false;
        }
        self.last_key_event = Some(now);
        self.key_wanted = false;
        true
    }
}

pub struct MediaLeg {
    // Reopening a track retains the old replay state, about 150 bytes per map entry, at signalling rate.
    inbound: Session,
    feedback_sources: Vec<u32>,
    /// The slot each bound source belongs to.
    sources: HashMap<u32, SlotKey>,
    outbound: Session,
    audio: [Option<Audio>; 2],
    inactive_senders: HashMap<u32, AudioSender>,
    inactive_video_senders: HashMap<u32, VideoSender>,
    initial_seq: u16,
    mid_ext_id: Option<u8>,
    /// The MIDs of the single-stream calls, for a track opened after `set_mid`.
    single_mid: Option<MidExt>,
    audio_stats: AudioStats,
    scratch: Vec<u8>,
    now: f64,
    video: [Option<Video>; 2],
    max_bitrate: u64,
    next_report: f64,
    out: VecDeque<Vec<u8>>,
    /// The video slot whose turn it is to send.
    video_turn: usize,
}

impl MediaLeg {
    /// Opens the SRTP sessions. The report clock starts at `now` (seconds).
    pub fn new(keys: &SrtpKeys, now: f64) -> io::Result<Self> {
        let (remote_key, remote_salt) = keys.remote();
        let (local_key, local_salt) = keys.local();
        let mut random = [0; 2];
        makepad_network::tls::os_random(&mut random)?;
        Ok(Self {
            audio: [None, None], inactive_senders: HashMap::new(), inactive_video_senders: HashMap::new(),
            // Start in the lower half so initial packet loss cannot hide an immediate ROC change.
            initial_seq: u16::from_ne_bytes(random) >> 1,
            mid_ext_id: None, single_mid: None, audio_stats: AudioStats::default(), scratch: Vec::new(), now,
            inbound: Session::new(remote_key, remote_salt)?,
            feedback_sources: Vec::new(),
            sources: HashMap::new(),
            outbound: Session::new(local_key, local_salt)?,
            video: [None, None],
            max_bitrate: DEFAULT_BITRATE,
            next_report: now + REPORT_EVERY,
            out: VecDeque::new(),
            video_turn: 0,
        })
    }

    pub(crate) fn audio_params(&self) -> Option<AudioParams> {
        self.audio[0].as_ref().map(|audio| AudioParams { payload_type: audio.wire.payload_type, local_ssrc: audio.wire.local_ssrc })
    }

    /// Whether any slot is open.
    pub fn has_open(&self) -> bool {
        self.audio.iter().any(Option::is_some) || self.video.iter().any(Option::is_some)
    }

    /// Whether pictures wait to be sent.
    pub fn video_pending(&self) -> bool {
        self.video.iter().flatten().any(|video| !video.queue.is_empty() || !video.retransmit.is_empty())
    }

    /// Opens, changes and closes the slots to what `config` says, at the supplied monotonic
    /// time in seconds. A slot whose MID, payload type and SSRC stay keeps its streams across a
    /// change of direction; a direction it loses stops at once (what waited to be sent is
    /// dropped, its sources are no longer heard).
    pub fn set_config(&mut self, config: &MediaConfig, now: f64) {
        self.now = now;
        self.mid_ext_id = config.mid_ext_id;
        self.single_mid = None;
        for slot in AudioSlot::ALL {
            let want = config.audio[slot.index()].as_ref().filter(|c| c.direction != Direction::Inactive);
            let wire = want.map(|c| Wire { mid: c.mid.clone(), direction: c.direction, payload_type: c.payload_type, local_ssrc: c.local_ssrc, single: false, bound: Vec::new() });
            self.put_audio(slot, wire, want.map_or(&[], |c| &c.remote_ssrcs), now);
        }
        for slot in VideoSlot::ALL {
            let want = config.video[slot.index()].as_ref().filter(|c| c.direction != Direction::Inactive);
            let wire = want.map(|c| Wire { mid: c.mid.clone(), direction: c.direction, payload_type: c.payload_type, local_ssrc: c.local_ssrc, single: false, bound: Vec::new() });
            self.put_video(slot, wire, VIDEO_CLOCK, want.map_or(&[], |c| &c.remote_ssrcs));
        }
    }

    /// Binds the sources an offer declared to a slot that hears, in place of the ones it had.
    /// A source another slot holds stays there.
    fn bind_declared(sources: &mut HashMap<u32, SlotKey>, wire: &mut Wire, key: SlotKey, declared: &[u32]) {
        if !wire.direction.can_recv() || declared.is_empty() {
            return;
        }
        let wanted: Vec<u32> = declared.iter().copied()
            .filter(|ssrc| sources.get(ssrc).is_none_or(|owner| *owner == key))
            .take(wire.max_sources()).collect();
        if wanted == wire.bound {
            return;
        }
        for ssrc in wire.bound.drain(..) {
            sources.remove(&ssrc);
        }
        for ssrc in &wanted {
            sources.insert(*ssrc, key);
        }
        wire.bound = wanted;
    }

    fn unbind(sources: &mut HashMap<u32, SlotKey>, wire: &mut Wire) {
        for ssrc in wire.bound.drain(..) {
            sources.remove(&ssrc);
        }
    }

    fn put_audio(&mut self, slot: AudioSlot, wire: Option<Wire>, declared: &[u32], now: f64) {
        let key = SlotKey::Audio(slot);
        let at = slot.index();
        if let (Some(audio), Some(wire)) = (&mut self.audio[at], &wire) {
            if audio.wire.same_stream(wire) {
                if audio.wire.direction.can_send() && !wire.direction.can_send() {
                    audio.rtp.clear();
                }
                if audio.wire.direction.can_recv() && !wire.direction.can_recv() {
                    Self::unbind(&mut self.sources, &mut audio.wire);
                    audio.source = None;
                }
                audio.wire.direction = wire.direction;
                Self::bind_declared(&mut self.sources, &mut audio.wire, key, declared);
                return;
            }
        }
        if let Some(mut audio) = self.audio[at].take() {
            Self::unbind(&mut self.sources, &mut audio.wire);
            self.inactive_senders.insert(audio.wire.local_ssrc, audio.sender);
        }
        if slot == AudioSlot::Voice {
            self.audio_stats.remote_lost_percent = 0;
        }
        self.audio[at] = wire.map(|mut wire| {
            Self::bind_declared(&mut self.sources, &mut wire, key, declared);
            Audio {
                sender: self.inactive_senders.remove(&wire.local_ssrc)
                    .unwrap_or(AudioSender { seq: self.initial_seq, ..Default::default() }),
                wire, source: None, next_report: now + AUDIO_REPORT_EVERY,
                last_sent: None, rtp: VecDeque::with_capacity(AUDIO_QUEUE), rtcp: None,
            }
        });
    }

    fn put_video(&mut self, slot: VideoSlot, wire: Option<Wire>, clock: u32, declared: &[u32]) {
        let key = SlotKey::Video(slot);
        let at = slot.index();
        if let (Some(video), Some(wire)) = (&mut self.video[at], &wire) {
            if video.wire.same_stream(wire) && video.clock == clock {
                if video.wire.direction.can_send() && !wire.direction.can_send() {
                    video.stop_sending();
                }
                if video.wire.direction.can_recv() && !wire.direction.can_recv() {
                    Self::unbind(&mut self.sources, &mut video.wire);
                    video.stop_receiving();
                }
                video.wire.direction = wire.direction;
                Self::bind_declared(&mut self.sources, &mut video.wire, key, declared);
                return;
            }
        }
        if let Some(mut video) = self.video[at].take() {
            Self::unbind(&mut self.sources, &mut video.wire);
            // The packets kept for NACKs go with the slot; the sequence space stays.
            video.sender.sent = Vec::new();
            self.inactive_video_senders.insert(video.wire.local_ssrc, video.sender);
        }
        self.video[at] = wire.map(|mut wire| {
            Self::bind_declared(&mut self.sources, &mut wire, key, declared);
            Video {
                sender: self.inactive_video_senders.remove(&wire.local_ssrc)
                    .unwrap_or(VideoSender { seq: self.initial_seq, ..Default::default() }),
                wire, clock,
                receiver: H264Receiver::default(),
                media_ssrc: None,
                sender_report: None,
                reported: (0, 0),
                jitter: 0.0,
                last_arrival: None,
                max_bitrate: self.max_bitrate,
                queue: VecDeque::new(),
                queued_bytes: 0,
                retransmit: VecDeque::new(),
                wait_key: false,
                key_wanted: false,
                last_key_event: None,
                rtx_window: (0.0, 0),
                last_sent: None,
                sent_since_report: false,
                remote_bitrate: None,
                remote_loss: 0,
                stats: VideoStats::default(),
            }
        });
    }

    /// Open or close the one audio stream of a voice call (the voice slot, both ways) at the
    /// supplied monotonic time in seconds.
    pub fn set_audio(&mut self, params: Option<AudioParams>, now: f64) {
        self.now = now;
        let mid = self.single_mid.as_ref().map_or_else(Vec::new, |mid| mid.audio.clone());
        let wire = params.map(|params| Wire { mid, direction: Direction::SendRecv, payload_type: params.payload_type, local_ssrc: params.local_ssrc, single: true, bound: Vec::new() });
        self.put_audio(AudioSlot::Voice, wire, &[], now);
    }

    /// The MID extension of the single-stream calls (`set_audio`, `set_video`).
    pub fn set_mid(&mut self, mid: Option<MidExt>) {
        self.mid_ext_id = mid.as_ref().map(|mid| mid.id);
        if let Some(audio) = self.audio[0].as_mut().filter(|audio| audio.wire.single) {
            audio.wire.mid = mid.as_ref().map_or_else(Vec::new, |mid| mid.audio.clone());
        }
        if let Some(video) = self.video[0].as_mut().filter(|video| video.wire.single) {
            video.wire.mid = mid.as_ref().map_or_else(Vec::new, |mid| mid.video.clone());
        }
        self.single_mid = mid;
    }

    pub fn stats(&self) -> MediaStats {
        let video = |at: usize| self.video[at].as_ref().map_or_else(VideoStats::default, |video| video.stats);
        MediaStats { audio: self.audio_stats, video: [video(0), video(1)] }
    }

    /// Queue an Opus payload of the voice slot with its 48 kHz RTP timestamp and talkspurt marker.
    pub fn send_audio(&mut self, timestamp: u32, marker: bool, payload: &[u8]) -> bool {
        self.send_audio_slot(AudioSlot::Voice, timestamp, marker, payload)
    }

    /// Queue an Opus payload of `slot` with its 48 kHz RTP timestamp and talkspurt marker.
    /// False when the slot is not open to send, or the packet cannot be made.
    pub fn send_audio_slot(&mut self, slot: AudioSlot, timestamp: u32, marker: bool, payload: &[u8]) -> bool {
        let Some(audio) = self.audio[slot.index()].as_mut().filter(|audio| audio.wire.direction.can_send()) else { return false };
        let mid = self.mid_ext_id.filter(|_| !audio.wire.mid.is_empty()).map(|id| (id, audio.wire.mid.as_slice()));
        if !rtp::audio_packet(&mut self.scratch, audio.wire.payload_type, audio.sender.seq,
                             timestamp, audio.wire.local_ssrc, marker, mid, payload) {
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

    /// Queue one H.264 picture of `slot` (Annex-B, start codes of three or four bytes) with its
    /// 90 kHz RTP timestamp. False when it is not taken: the slot is not open to send, the
    /// access unit holds no NAL unit, or the link is behind. Behind means the picture does not
    /// fit the send budget with what still waits: what waits is dropped, and so is every
    /// picture until a keyframe is given (a keyframe is always taken, whatever its size); the
    /// owner hears [`MediaEvent::KeyframeRequested`] to make one.
    pub fn send_video(&mut self, slot: VideoSlot, timestamp: u32, au: &[u8]) -> bool {
        let Some(video) = self.video[slot.index()].as_mut().filter(|video| video.wire.direction.can_send()) else { return false };
        let keyframe = rtp::split_annex_b(au).iter().any(|nal| nal[0] & 0x1f == 5);
        if video.wait_key && !keyframe {
            video.stats.send_dropped += 1;
            return false;
        }
        let mid = self.mid_ext_id.filter(|_| !video.wire.mid.is_empty()).map(|id| (id, video.wire.mid.as_slice()));
        let mut seq = video.sender.seq;
        let packets = rtp::packetize_h264(au, video.wire.payload_type, timestamp, &mut seq, video.wire.local_ssrc, mid, rtp::H264_MTU);
        if packets.is_empty() {
            return false;
        }
        let size: usize = packets.iter().map(|p| p.len() + 10).sum();
        if video.queued_bytes.saturating_add(size) > queue_budget(video.max_bitrate) {
            if video.queued_bytes != 0 || !keyframe {
                eprintln!("RTC video queue pressure: {} bytes waiting, {} offered", video.queued_bytes, size);
            }
            video.queued_bytes = 0;
            video.stats.send_dropped += video.queue.len() as u64;
            video.queue.clear();
            if !keyframe {
                // Nothing was protected: the sequence numbers are not used up.
                video.stats.send_dropped += 1;
                video.wait_key = true;
                video.key_wanted = true;
                return false;
            }
        }
        video.wait_key = false;
        for plain in &packets {
            let Ok(packet) = self.outbound.protect_rtp(plain) else { return false };
            video.sender.seq = video.sender.seq.wrapping_add(1);
            let header = rtp::parse(plain).map_or(plain.len(), |header| header.payload.0);
            video.queued_bytes += packet.len();
            video.queue.push_back((packet, (plain.len() - header) as u32));
        }
        video.last_sent = Some((timestamp, self.now));
        true
    }

    /// The one video stream this leg hears and reports on (the camera slot, receive only); the
    /// same params again keep its state.
    pub fn set_video(&mut self, params: Option<VideoParams>) {
        let mid = self.single_mid.as_ref().map_or_else(Vec::new, |mid| mid.video.clone());
        let wire = params.map(|params| Wire { mid, direction: Direction::RecvOnly, payload_type: params.payload_type, local_ssrc: params.local_ssrc, single: true, bound: Vec::new() });
        self.put_video(VideoSlot::Camera, wire, params.map_or(VIDEO_CLOCK, |params| params.clock), &[]);
    }

    pub fn receive(&mut self, datagram: &[u8], now: f64, events: &mut Vec<MediaEvent>) {
        self.now = now;
        if !self.has_open() {
            self.audio_stats.not_open += 1;
            return;
        }
        let result = if rtp::is_rtcp(datagram) {
            self.receive_rtcp(datagram, now, events)
        } else {
            self.receive_rtp(datagram, now, events)
        };
        let audio = self.audio.iter().any(Option::is_some);
        match result {
            Err(SrtpError::NotAdmitted) => {
                if self.audio_stats.wrong_source == 0 {
                    eprintln!("WebRTC media: refused a packet from an unexpected source");
                }
                self.audio_stats.wrong_source += 1;
            }
            Err(SrtpError::Replayed) if audio => self.audio_stats.replayed += 1,
            Err(_) if audio => self.audio_stats.bad_auth += 1,
            _ => {}
        }
    }

    fn receive_rtcp(&mut self, datagram: &[u8], now: f64, events: &mut Vec<MediaEvent>) -> Result<(), SrtpError> {
        let open_tracks = self.audio.iter().flatten().count() + self.video.iter().flatten().count();
        let plain = self.inbound.unprotect_rtcp(datagram, |ssrc| {
            if self.sources.contains_key(&ssrc) {
                return true;
            }
            if self.feedback_sources.len() < open_tracks {
                self.feedback_sources.push(ssrc);
                return true;
            }
            false
        })?;
        for (ssrc, ntp) in rtcp::sender_reports(&plain) {
            for video in self.video.iter_mut().flatten() {
                if Some(ssrc) == video.media_ssrc { video.sender_report = Some((ntp, now)); }
            }
            for source in self.audio.iter_mut().flatten().filter_map(|audio| audio.source.as_mut()) {
                if ssrc == source.ssrc { source.sender_report = Some((ntp, now)); }
            }
        }
        if let Some(audio) = &self.audio[0] {
            if let Some(fraction) = rtcp::reported_loss(&plain, audio.wire.local_ssrc) {
                self.audio_stats.remote_lost_percent = ((u16::from(fraction) * 100 + 128) / 256) as u8;
            }
        }
        // What the browser says of the pictures we send.
        let feedback = rtcp::parse_feedback(&plain);
        for slot in VideoSlot::ALL {
            let Some(video) = self.video[slot.index()].as_mut().filter(|video| video.wire.direction.can_send()) else { continue };
            let ours = video.wire.local_ssrc;
            let before = (video.remote_bitrate, video.remote_loss);
            if let Some(fraction) = rtcp::reported_loss(&plain, ours) {
                video.remote_loss = ((u16::from(fraction) * 100 + 128) / 256) as u8;
            }
            for one in &feedback {
                match one {
                    InboundFeedback::Keyframe { media_ssrc, .. } if *media_ssrc == ours => {
                        if video.key_event(now) {
                            events.push(MediaEvent::KeyframeRequested { slot });
                        }
                    }
                    InboundFeedback::Nack { media_ssrc, lost_seqs } if *media_ssrc == ours => {
                        for seq in lost_seqs {
                            if now - video.rtx_window.0 >= VIDEO_RTX_WINDOW {
                                video.rtx_window = (now, 0);
                            }
                            if video.rtx_window.1 >= VIDEO_RTX_PER_WINDOW {
                                break;
                            }
                            if let Some(packet) = video.sender.sent(*seq) {
                                video.retransmit.push_back(packet.to_vec());
                                video.rtx_window.1 += 1;
                                video.stats.retransmitted += 1;
                            }
                        }
                    }
                    InboundFeedback::Remb { bitrate_bps, media_ssrcs } if media_ssrcs.contains(&ours) => {
                        video.remote_bitrate = Some(*bitrate_bps);
                    }
                    _ => {}
                }
            }
            if before != (video.remote_bitrate, video.remote_loss) {
                events.push(MediaEvent::SendRateHint {
                    slot, max_bitrate_bps: video.remote_bitrate.unwrap_or(u64::MAX), loss_percent: video.remote_loss,
                });
            }
        }
        Ok(())
    }

    fn wire(&self, key: SlotKey) -> Option<&Wire> {
        match key {
            SlotKey::Audio(slot) => self.audio[slot.index()].as_ref().map(|audio| &audio.wire),
            SlotKey::Video(slot) => self.video[slot.index()].as_ref().map(|video| &video.wire),
        }
    }

    /// The slot an RTP packet belongs to, from its clear header (which SRTP authenticates, so
    /// the answer counts only once the packet is unprotected). A bound source goes to its slot,
    /// when that still hears this payload type. A new source goes to the open slot of its
    /// payload type that its MID names, or, naming none, to the only such slot; and only while
    /// that slot has room for a source. Anything else belongs nowhere.
    fn route(&self, datagram: &[u8]) -> Option<SlotKey> {
        if datagram.len() < 12 {
            return None;
        }
        let pt = datagram[1] & 0x7f;
        let ssrc = u32::from_be_bytes([datagram[8], datagram[9], datagram[10], datagram[11]]);
        let hears = |key: SlotKey| self.wire(key).is_some_and(|wire| wire.direction.can_recv() && wire.payload_type == pt);
        if let Some(&key) = self.sources.get(&ssrc) {
            return hears(key).then_some(key);
        }
        let keys = [SlotKey::Audio(AudioSlot::Voice), SlotKey::Audio(AudioSlot::Share), SlotKey::Video(VideoSlot::Camera), SlotKey::Video(VideoSlot::Share)];
        let mut open = keys.into_iter().filter(|key| hears(*key));
        let key = match self.mid_ext_id.and_then(|id| rtp::parse_mid(datagram, id)) {
            Some(mid) => open.find(|key| self.wire(*key).is_some_and(|wire| wire.mid == mid))?,
            None => {
                let first = open.next()?;
                // Two slots share the payload type and the packet names neither: never guessed.
                if open.next().is_some() && !self.wire(first).is_some_and(|wire| wire.single) {
                    return None;
                }
                first
            }
        };
        self.wire(key).is_some_and(|wire| wire.bound.len() < wire.max_sources()).then_some(key)
    }

    fn receive_rtp(&mut self, datagram: &[u8], now: f64, events: &mut Vec<MediaEvent>) -> Result<(), SrtpError> {
        // Select once from the clear header. Only unprotect can authorize using the selection.
        let route = self.route(datagram);
        let plain = self.inbound.unprotect_rtp(datagram, |_, _| route.is_some())?;
        let key = route.ok_or(SrtpError::NotAdmitted)?;
        let Some(header) = rtp::parse(&plain) else { return Ok(()) };
        if !self.sources.contains_key(&header.ssrc) {
            self.sources.insert(header.ssrc, key);
            self.feedback_sources.retain(|&ssrc| ssrc != header.ssrc);
            match key {
                SlotKey::Audio(slot) => self.audio[slot.index()].as_mut().map(|audio| audio.wire.bound.push(header.ssrc)),
                SlotKey::Video(slot) => self.video[slot.index()].as_mut().map(|video| video.wire.bound.push(header.ssrc)),
            };
        }
        match key {
            SlotKey::Audio(slot) => {
                let Some(audio) = &mut self.audio[slot.index()] else { return Err(SrtpError::NotAdmitted) };
                if audio.source.as_ref().is_none_or(|source| source.ssrc != header.ssrc) {
                    audio.source = Some(AudioSource::first(&header));
                }
                if let Some(source) = &mut audio.source {
                    source.received(&header, now);
                }
                self.audio_stats.received += 1;
                events.push(MediaEvent::Audio { slot, packet: AudioIn {
                    seq: header.seq, timestamp: header.timestamp, marker: header.marker,
                    payload: plain[header.payload.0..header.payload.1].to_vec(),
                } });
            }
            SlotKey::Video(slot) => {
                let Some(video) = &mut self.video[slot.index()] else { return Err(SrtpError::NotAdmitted) };
                if video.media_ssrc != Some(header.ssrc) {
                    // The slot's other source took over: its pictures start at its keyframe.
                    video.stop_receiving();
                    video.media_ssrc = Some(header.ssrc);
                }
                update_jitter(&mut video.jitter, &mut video.last_arrival, f64::from(video.clock.max(1)), header.timestamp, now);
                events.extend(video.receiver.push(&plain, now).into_iter().map(|au| MediaEvent::Picture { slot, au }));
                self.feedback(slot, now);
            }
        }
        Ok(())
    }

    /// Asks the sender of the one video stream for a keyframe now (a PLI).
    pub fn ask_keyframe(&mut self) {
        self.ask_video_keyframe(VideoSlot::Camera);
    }

    /// Asks the browser for a keyframe of the slot it sends, now (a PLI). Before its first
    /// packet there is no one to ask, and its first picture is a keyframe anyway.
    pub fn ask_video_keyframe(&mut self, slot: VideoSlot) {
        if let Some(Video { wire, media_ssrc: Some(media), .. }) = &self.video[slot.index()] {
            if wire.direction.can_recv() {
                let pli = rtcp::pli(wire.local_ssrc, *media);
                self.send_rtcp(&pli);
            }
        }
    }

    /// What REMB offers every sender, in bits per second.
    pub fn set_max_bitrate(&mut self, bps: u64) {
        self.max_bitrate = bps;
        for video in self.video.iter_mut().flatten() {
            video.max_bitrate = bps;
        }
    }

    /// What REMB offers the browser for the slot it sends, in bits per second.
    pub fn set_video_max_bitrate(&mut self, slot: VideoSlot, bps: u64) {
        if let Some(video) = &mut self.video[slot.index()] {
            video.max_bitrate = bps;
        }
    }

    pub fn poll(&mut self, now: f64, events: &mut Vec<MediaEvent>) {
        self.now = now;
        for audio in self.audio.iter_mut().flatten() {
            if now >= audio.next_report {
                audio.next_report = now + AUDIO_REPORT_EVERY;
                let sender = audio.last_sent.take().map(|(timestamp, at)| rtcp::SenderInfo {
                    ntp: ((now as u64) << 32) | ((now.fract() * 4294967296.0) as u32 as u64),
                    timestamp: timestamp.wrapping_add(((now - at) * OPUS_CLOCK).round() as u32),
                    packets: audio.sender.packets, octets: audio.sender.octets,
                });
                let block = audio.source.as_mut().map(|source| source.report(now));
                let plain = rtcp::audio_report(audio.wire.local_ssrc, sender, block);
                audio.rtcp = self.outbound.protect_rtcp(&plain).ok();
            }
        }
        for slot in VideoSlot::ALL {
            let Some(video) = &mut self.video[slot.index()] else { continue };
            if video.wire.direction.can_recv() {
                events.extend(video.receiver.poll(now).into_iter().map(|au| MediaEvent::Picture { slot, au }));
            }
            if video.key_wanted && video.key_event(now) {
                events.push(MediaEvent::KeyframeRequested { slot });
            }
            self.feedback(slot, now);
        }
        if self.video.iter().any(Option::is_some) && now >= self.next_report {
            self.next_report = now + REPORT_EVERY;
            for slot in VideoSlot::ALL {
                self.report(slot, now);
            }
        }
    }

    pub fn next_wake(&self, _now: f64) -> f64 {
        if !self.out.is_empty() {
            return 0.0;
        }
        let mut wake = f64::INFINITY;
        for video in self.video.iter().flatten() {
            if !video.queue.is_empty() || !video.retransmit.is_empty() {
                return 0.0;
            }
            wake = wake.min(self.next_report);
            if video.wire.direction.can_recv() {
                wake = video.receiver.next_deadline().map_or(wake, |at| at.min(wake));
            }
            if video.key_wanted {
                wake = wake.min(video.last_key_event.map_or(0.0, |at| at + KEYFRAME_REQUEST_EVERY));
            }
        }
        for audio in self.audio.iter().flatten() {
            if !audio.rtp.is_empty() || audio.rtcp.is_some() {
                return 0.0;
            }
            wake = wake.min(audio.next_report);
        }
        wake
    }

    fn transmit_audio(&mut self, slot: AudioSlot) -> Option<Vec<u8>> {
        let audio = self.audio[slot.index()].as_mut()?;
        if let Some((packet, timestamp, octets)) = audio.rtp.pop_front() {
            audio.sender.packets = audio.sender.packets.wrapping_add(1);
            audio.sender.octets = audio.sender.octets.wrapping_add(octets);
            audio.last_sent = Some((timestamp, self.now));
            self.audio_stats.sent += 1;
            return Some(packet);
        }
        audio.rtcp.take()
    }

    /// Takes the next protected datagram of what goes first: the voice, then the feedback and
    /// reports of every slot, then the share's sound.
    pub fn transmit_priority(&mut self) -> Option<Vec<u8>> {
        self.transmit_audio(AudioSlot::Voice)
            .or_else(|| self.out.pop_front())
            .or_else(|| self.transmit_audio(AudioSlot::Share))
    }

    /// Takes the next protected picture packet, the camera and the share in turn; a packet the
    /// browser asked for again goes before a new one.
    pub fn transmit_video(&mut self) -> Option<Vec<u8>> {
        for step in 0..2 {
            let at = (self.video_turn + step) % 2;
            let Some(video) = &mut self.video[at] else { continue };
            let packet = if let Some(packet) = video.retransmit.pop_front() {
                packet
            } else if let Some((packet, octets)) = video.queue.pop_front() {
                video.queued_bytes -= packet.len();
                video.sender.packets = video.sender.packets.wrapping_add(1);
                video.sender.octets = video.sender.octets.wrapping_add(octets);
                video.sender.remember(&packet);
                video.sent_since_report = true;
                video.stats.sent += 1;
                packet
            } else {
                continue;
            };
            self.video_turn = (at + 1) % 2;
            return Some(packet);
        }
        None
    }

    /// Takes the next protected datagram to send, using the most recent poll time.
    pub fn transmit(&mut self) -> Option<Vec<u8>> {
        self.transmit_priority().or_else(|| self.transmit_video())
    }

    fn feedback(&mut self, slot: VideoSlot, now: f64) {
        let Some(Video { wire, media_ssrc: Some(media), receiver, .. }) = &mut self.video[slot.index()] else { return };
        if !wire.direction.can_recv() {
            return;
        }
        let mut compound = Vec::new();
        for feedback in receiver.feedback(now) {
            compound.extend(match feedback {
                Feedback::Nack(lost) => rtcp::nack(wire.local_ssrc, *media, &lost),
                Feedback::Pli => rtcp::pli(wire.local_ssrc, *media),
            });
        }
        if !compound.is_empty() {
            self.send_rtcp(&compound);
        }
    }

    /// The slot's report: what we received of the browser's stream (with REMB), and, when
    /// pictures went out since the last one, what we sent.
    fn report(&mut self, slot: VideoSlot, now: f64) {
        let Some(video) = &mut self.video[slot.index()] else { return };
        let local = video.wire.local_ssrc;
        let block = video.media_ssrc.filter(|_| video.wire.direction.can_recv()).map(|media| {
            let (received, lost) = (video.receiver.received, video.receiver.lost);
            let (got, missed) = (received - video.reported.0, lost - video.reported.1);
            video.reported = (received, lost);
            let (last_sr, delay_since_sr) = video.sender_report.map_or((0, 0), |(ntp, at)| (ntp, ((now - at) * 65536.0) as u32));
            rtcp::Report {
                source: media,
                fraction_lost: if got + missed == 0 { 0 } else { (missed * 256 / (got + missed)).min(255) as u8 },
                cumulative_lost: lost.min(u32::MAX as u64) as u32,
                // The receiver counts its first cycle as one.
                highest_seq: video.receiver.highest().map_or(0, |h| h.saturating_sub(1 << 16) as u32),
                jitter: video.jitter as u32,
                last_sr,
                delay_since_sr,
            }
        });
        let sent = std::mem::take(&mut video.sent_since_report).then_some(video.last_sent).flatten();
        let sender = sent.map(|(timestamp, at)| rtcp::SenderInfo {
            ntp: ((now as u64) << 32) | ((now.fract() * 4294967296.0) as u32 as u64),
            timestamp: timestamp.wrapping_add(((now - at) * f64::from(video.clock)).round() as u32),
            packets: video.sender.packets, octets: video.sender.octets,
        });
        let mut compound = match (sender, &block) {
            (None, None) => return,
            (None, Some(block)) => rtcp::receiver_report(local, block),
            (sender, _) => rtcp::audio_report(local, sender, block),
        };
        if let Some(block) = &block {
            compound.extend(rtcp::remb(local, video.max_bitrate, &[block.source]));
        }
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
        assert!(matches!(&events[..], [MediaEvent::Audio { slot: AudioSlot::Voice, packet: a }] if a.seq == 1 && a.payload == [7, 8, 9]));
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
        assert!(matches!(&events[..], [MediaEvent::Audio { packet: a, .. }] if a.seq == 1));
        assert_eq!(leg.video[0].as_ref().unwrap().media_ssrc, None, "audio wins a shared payload type");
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
        assert!(matches!(&events[..], [MediaEvent::Audio { packet: a, .. }] if a.seq == 2 && a.payload == [42]));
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
    /// An access unit of NAL units (type, size) behind start codes of `code` bytes, filled so
    /// that no start code appears inside.
    fn picture(nals: &[(u8, usize)], salt: usize, code: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for (k, &(kind, size)) in nals.iter().enumerate() {
            out.extend_from_slice(&[0, 0, 0, 1][4 - code..]);
            out.push(0x60 | kind);
            out.extend((1..size).map(|i| ((i * 7 + k * 13 + salt) % 251 + 2) as u8));
        }
        out
    }

    /// Four streams on one SRTP session: voice and share sound on one Opus payload type, camera
    /// and share on one H.264 payload type, told apart by declared sources and by MID.
    #[test]
    fn webrtc_media_leg_mid_ssrc_demux_and_bidirectional_h264_rtx_pli() {
        const MID: u8 = 4;
        let (mut leg, mut browser, mut hear) = peers();
        let slot = |mid: &[u8], pt, local_ssrc, remote: &[u32]| (mid.to_vec(), Direction::SendRecv, pt, local_ssrc, remote.to_vec());
        let audio = |(mid, direction, payload_type, local_ssrc, remote_ssrcs)| Some(AudioSlotConfig { mid, direction, payload_type, local_ssrc, remote_ssrcs });
        let video = |(mid, direction, payload_type, local_ssrc, remote_ssrcs)| Some(VideoSlotConfig { mid, direction, payload_type, local_ssrc, remote_ssrcs });
        // The voice and the camera declare their sources; the two share slots are found by MID.
        let config = MediaConfig {
            mid_ext_id: Some(MID),
            audio: [audio(slot(b"a", 111, 11, &[101])), audio(slot(b"b", 111, 12, &[]))],
            video: [video(slot(b"c", 102, 21, &[201])), video(slot(b"d", 102, 22, &[]))],
        };
        leg.set_config(&config, 0.0);
        let mut events = Vec::new();
        let mut now = 0.0;
        let sound = |browser: &mut Session, seq: u16, ssrc: u32, mid: Option<&[u8]>| {
            let mut plain = Vec::new();
            assert!(rtp::audio_packet(&mut plain, 111, seq, u32::from(seq) * 960, ssrc, false, mid.map(|mid| (MID, mid)), &[ssrc as u8]));
            browser.protect_rtp(&plain).unwrap()
        };
        let mut seqs = [1000u16, 2000, 3000];
        let mut pictures = |browser: &mut Session, stream: usize, ssrc: u32, mid: Option<&[u8]>, timestamp: u32, au: &[u8]| -> Vec<Vec<u8>> {
            rtp::packetize_h264(au, 102, timestamp, &mut seqs[stream], ssrc, mid.map(|mid| (MID, mid)), rtp::H264_MTU)
                .iter().map(|plain| browser.protect_rtp(plain).unwrap()).collect()
        };
        let with_codes = |au: &[u8]| -> Vec<u8> { rtp::split_annex_b(au).iter().flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat()).collect() };

        // Each stream reaches its own slot.
        let camera_key = picture(&[(7, 12), (8, 5), (5, 3000)], 1, 4);
        let share_key = picture(&[(7, 14), (8, 6), (5, 2500)], 2, 4);
        leg.receive(&sound(&mut browser, 1, 101, None), now, &mut events);
        leg.receive(&sound(&mut browser, 1, 102, Some(b"b")), now, &mut events);
        for packet in pictures(&mut browser, 0, 201, Some(b"c"), 9000, &camera_key) { leg.receive(&packet, now, &mut events); }
        for packet in pictures(&mut browser, 1, 202, Some(b"d"), 9000, &share_key) { leg.receive(&packet, now, &mut events); }
        assert!(matches!(&events[..], [
            MediaEvent::Audio { slot: AudioSlot::Voice, packet: voice }, MediaEvent::Audio { slot: AudioSlot::Share, packet: share },
            MediaEvent::Picture { slot: VideoSlot::Camera, au: camera }, MediaEvent::Picture { slot: VideoSlot::Share, au: shared },
        ] if voice.payload == [101] && share.payload == [102] && camera.data == camera_key && camera.keyframe && shared.data == share_key),
            "each stream goes to its own slot: {events:?}");
        assert_eq!(leg.inbound.receive_sources().0, 4);

        // A source no slot declared, naming no MID or an unknown one, belongs nowhere and leaves
        // no state: two slots share each payload type, and nothing is guessed.
        for (packet, what) in [
            (sound(&mut browser, 1, 300, None), "sound without a MID"), (sound(&mut browser, 1, 301, Some(b"zz")), "sound with an unknown MID"),
            (pictures(&mut browser, 2, 302, None, 1, &camera_key).remove(0), "a picture without a MID"),
            (pictures(&mut browser, 2, 303, Some(b"a"), 1, &camera_key).remove(0), "a picture naming the voice"),
        ] {
            assert_eq!(leg.receive_rtp(&packet, now, &mut events), Err(SrtpError::NotAdmitted), "{what}");
        }
        assert_eq!((events.len(), leg.inbound.receive_sources().0), (4, 4), "refused sources reach no slot and keep no state");
        // A slot hears two sources at most (the second by its MID): a third is refused.
        leg.receive(&sound(&mut browser, 7, 103, Some(b"b")), now, &mut events);
        assert!(matches!(events.last(), Some(MediaEvent::Audio { slot: AudioSlot::Share, packet }) if packet.payload == [103]));
        assert_eq!(leg.receive_rtp(&sound(&mut browser, 1, 104, Some(b"b")), now, &mut events), Err(SrtpError::NotAdmitted));
        events.clear();

        // An IDR picture without parameter sets comes out with the cached ones first; a picture
        // with three-byte start codes comes out with the same NAL units.
        now = 0.1;
        let bare_idr = picture(&[(5, 800)], 3, 4);
        let short_codes = picture(&[(6, 20), (1, 1500)], 4, 3);
        for packet in pictures(&mut browser, 1, 202, Some(b"d"), 12_000, &bare_idr) { leg.receive(&packet, now, &mut events); }
        for packet in pictures(&mut browser, 0, 201, None, 12_000, &short_codes) { leg.receive(&packet, now, &mut events); }
        let sets_first = [&share_key[..share_key.len() - 2500 - 4], &bare_idr[..]].concat();
        assert!(matches!(&events[..], [MediaEvent::Picture { slot: VideoSlot::Share, au: idr }, MediaEvent::Picture { slot: VideoSlot::Camera, au: delta }]
            if idr.keyframe && idr.data == sets_first && !delta.keyframe && delta.data == with_codes(&short_codes) && short_codes[..3] == [0, 0, 1]),
            "the cached parameter sets are prepended; three-byte start codes round-trip: {events:?}");
        events.clear();
        while leg.transmit().is_some() {}

        // What we send: each slot's pictures on its own SSRC with its MID, back as they went in.
        let ours_key = picture(&[(7, 10), (8, 4), (5, 5000)], 5, 3);
        let ours_delta = picture(&[(1, 700)], 6, 4);
        let ours_share = picture(&[(7, 10), (8, 4), (5, 700)], 6, 4);
        assert!(leg.send_video(VideoSlot::Camera, 90_000, &ours_key) && leg.send_video(VideoSlot::Share, 90_000, &ours_share));
        assert!(!leg.send_video(VideoSlot::Camera, 1, &[]) && !leg.send_video(VideoSlot::Share, 1, &[1, 2, 3]), "an access unit without NAL units is not sent");
        let mut sent: [Vec<Vec<u8>>; 2] = [vec![], vec![]];
        let mut back = [H264Receiver::default(), H264Receiver::default()];
        let mut got = Vec::new();
        let mut order = Vec::new();
        while let Some(packet) = leg.transmit_video() {
            let plain = hear.unprotect_rtp(&packet, |_, _| true).unwrap();
            let header = rtp::parse(&plain).unwrap();
            let at = usize::from(header.ssrc == 22);
            assert_eq!((header.ssrc, header.payload_type, rtp::parse_mid(&plain, MID)), ([21, 22][at], 102, Some(&[b"c", b"d"][at][..])));
            got.extend(back[at].push(&plain, now).into_iter().map(|au| (at, au.data, au.keyframe)));
            sent[at].push(packet);
            order.push(at);
        }
        assert_eq!(got, vec![(1, ours_share.clone(), true), (0, with_codes(&ours_key), true)], "our pictures as the browser depacketizes them");
        assert_eq!((&order[..4], sent[0].len(), sent[1].len()), (&[0, 1, 0, 1][..], 6, 2), "the camera and the share take turns");

        // The browser's NACK brings the same protected packets again, 32 in 100 ms at most.
        let feedback = |browser: &mut Session, plain: Vec<u8>| browser.protect_rtcp(&plain).unwrap();
        let seq_of = |packet: &[u8]| u16::from_be_bytes([packet[2], packet[3]]);
        leg.receive(&feedback(&mut browser, rtcp::nack(201, 21, &[seq_of(&sent[0][1]), seq_of(&sent[0][3]), seq_of(&sent[0][0]).wrapping_sub(1)])), now, &mut events);
        assert_eq!([leg.transmit_video(), leg.transmit_video(), leg.transmit_video()], [Some(sent[0][1].clone()), Some(sent[0][3].clone()), None],
            "the lost packets go out again as they were; one never sent does not");
        let all: Vec<u16> = (0..6).cycle().take(100).map(|k: usize| seq_of(&sent[0][k])).collect();
        now = 0.5;
        for chunk in all.chunks(17) { leg.receive(&feedback(&mut browser, rtcp::nack(201, 21, chunk)), now, &mut events); }
        let burst = std::iter::from_fn(|| leg.transmit_video()).count();
        assert_eq!((burst, leg.stats().video[0].retransmitted), (VIDEO_RTX_PER_WINDOW as usize, 2 + u64::from(VIDEO_RTX_PER_WINDOW)), "retransmissions are rate limited");
        leg.receive(&feedback(&mut browser, rtcp::nack(201, 21, &all[..2])), now + 2.0 * VIDEO_RTX_WINDOW, &mut events);
        assert_eq!(std::iter::from_fn(|| leg.transmit_video()).count(), 2, "the next window answers again");
        assert!(events.is_empty());

        // A PLI and a FIR ask the owner for a keyframe of the slot they name, once per 200 ms.
        now = 1.0;
        leg.receive(&feedback(&mut browser, rtcp::pli(201, 21)), now, &mut events);
        leg.receive(&feedback(&mut browser, rtcp::pli(201, 21)), now + 0.1, &mut events);
        leg.receive(&feedback(&mut browser, rtcp::fir(202, 22, 1)), now + 0.1, &mut events);
        leg.receive(&feedback(&mut browser, rtcp::pli(201, 21)), now + KEYFRAME_REQUEST_EVERY + 0.01, &mut events);
        leg.receive(&feedback(&mut browser, rtcp::pli(201, 99)), now + 1.0, &mut events);
        let camera = MediaEvent::KeyframeRequested { slot: VideoSlot::Camera };
        assert_eq!(events, [camera.clone(), MediaEvent::KeyframeRequested { slot: VideoSlot::Share }, camera.clone()], "PLI and FIR, debounced per slot");
        events.clear();
        // Its REMB and its reception report come out as one hint for the slot's encoder.
        let lossy = rtcp::Report { source: 22, fraction_lost: 64, ..Default::default() };
        leg.receive(&feedback(&mut browser, [rtcp::receiver_report(202, &lossy), rtcp::remb(202, 1_000_000, &[22])].concat()), now, &mut events);
        assert!(matches!(&events[..], [MediaEvent::SendRateHint { slot: VideoSlot::Share, max_bitrate_bps: 999_424..=1_000_000, loss_percent: 25 }]), "{events:?}");
        events.clear();

        // The link falls behind: what waits is dropped, pictures stop until a keyframe, and the
        // owner is asked for one. A keyframe is taken whatever its size.
        now = 3.0;
        let big_delta = picture(&[(1, 100_000)], 7, 4);
        assert!(leg.send_video(VideoSlot::Share, 1, &big_delta) && leg.send_video(VideoSlot::Share, 2, &big_delta));
        let before = leg.video[1].as_ref().unwrap().sender.seq;
        assert!(!leg.send_video(VideoSlot::Share, 3, &big_delta) && !leg.send_video(VideoSlot::Share, 4, &ours_delta), "a full queue takes no more pictures");
        assert_eq!((leg.video[1].as_ref().unwrap().queue.len(), leg.video[1].as_ref().unwrap().sender.seq), (0, before), "what waited is dropped; no sequence number is used up");
        leg.poll(now, &mut events);
        assert_eq!(events, [MediaEvent::KeyframeRequested { slot: VideoSlot::Share }], "the owner is asked for a keyframe");
        let huge_key = picture(&[(7, 10), (8, 4), (5, 400_000)], 8, 4);
        assert!(leg.send_video(VideoSlot::Share, 5, &huge_key), "a keyframe is taken whatever its size");
        assert!(leg.video[1].as_ref().unwrap().queued_bytes > queue_budget(DEFAULT_BITRATE) && leg.next_wake(now) == 0.0);
        while leg.transmit().is_some() {}
        assert!(leg.send_video(VideoSlot::Share, 6, &ours_delta), "and starts the pictures again");
        while leg.transmit().is_some() {}
        events.clear();

        // A slot the next answer closes stops both ways at once; reopened, its stream goes on
        // where its sequence numbers were (the SRTP rollover counter stays right).
        let next_seq = leg.video[1].as_ref().unwrap().sender.seq;
        let mut closed = config.clone();
        closed.video[1] = None;
        closed.audio[1].as_mut().unwrap().direction = Direction::SendOnly;
        leg.set_config(&closed, now);
        assert!(!leg.send_video(VideoSlot::Share, 7, &share_key) && leg.send_audio_slot(AudioSlot::Share, 0, false, &[1]));
        assert_eq!(leg.receive_rtp(&pictures(&mut browser, 1, 202, Some(b"d"), 20_000, &share_key)[0], now, &mut events), Err(SrtpError::NotAdmitted), "a closed slot hears nothing");
        assert_eq!(leg.receive_rtp(&sound(&mut browser, 9, 102, Some(b"b")), now, &mut events), Err(SrtpError::NotAdmitted), "a slot that only sends hears nothing");
        leg.receive(&sound(&mut browser, 2, 101, None), now, &mut events);
        assert!(matches!(&events[..], [MediaEvent::Audio { slot: AudioSlot::Voice, .. }]), "the other slots carry on");
        leg.set_config(&config, now);
        assert!(leg.send_video(VideoSlot::Share, 8, &ours_delta));
        while leg.transmit_priority().is_some() {}
        let plain = hear.unprotect_rtp(&leg.transmit_video().unwrap(), |_, _| true).unwrap();
        assert_eq!((rtp::parse(&plain).unwrap().seq, &plain[plain.len() - 699..] == &ours_delta[5..]), (next_seq, true), "the reopened slot continues its sequence");
    }
}
