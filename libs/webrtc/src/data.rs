//! A negotiated binary data channel on stream zero, behind authenticated ICE-lite checks, and
//! the two negotiated game channels beside it on streams one and two.
#![cfg(not(target_arch = "wasm32"))]

use crate::{
    dtls12::{DtlsClose, DtlsEvent, DtlsServer, ServerIdentity, WriteError},
    ice::{CheckedPaths, CONNECT_MS, CONSENT_MS},
    media::{AudioIn, AudioParams, AudioRefusal, AudioStats, MediaConfig, MediaEvent, MediaLeg, MediaStats, MidExt},
    sctp::{Sctp, SctpClose, SctpRichEvent, SendError, SendPolicy},
    sdp::{AudioSlot, VideoSlot},
    stun::IceLite,
};
use makepad_network::tls::os_random;
use std::{collections::VecDeque, io, net::{IpAddr, SocketAddr}};

/// The voice packets held for the owner.
const VOICE_IN: usize = 64;
/// The other media events held for the owner: pictures, share sound, the browser's requests.
const MEDIA_IN: usize = 256;
/// The picture packets sent between two data channel datagrams while both wait, so a burst
/// of pictures never holds the data channel back for long.
pub const VIDEO_PER_DATA: u32 = 4;

/// The negotiated `game-unrel` channel (id 1): unordered, never retransmitted. A lost packet is
/// skipped (`FORWARD-TSN`), so the next one never waits for it.
pub const GAME_UNREL_STREAM: u16 = 1;
pub const GAME_UNREL_POLICY: SendPolicy = SendPolicy { unordered: true, max_retransmits: Some(0), max_packet_life_time_ms: None };
/// The negotiated `game-rel` channel (id 2): reliable and ordered, on its own stream.
pub const GAME_REL_STREAM: u16 = 2;
pub const GAME_REL_POLICY: SendPolicy = SendPolicy::RELIABLE_ORDERED;

#[derive(Debug, PartialEq, Eq)]
pub enum DataEvent {
    Open,
    /// A binary message of stream zero.
    Message(Vec<u8>),
    /// A binary message of a game stream ([`GAME_UNREL_STREAM`] or [`GAME_REL_STREAM`]).
    StreamMessage { stream: u16, bytes: Vec<u8> },
    Closed(&'static str),
}

pub(crate) fn dtls_reason(why: DtlsClose) -> &'static str {
    match why {
        DtlsClose::PeerClosed => "dtls: peer closed",
        DtlsClose::PeerAlert(_) => "dtls: peer alert",
        DtlsClose::Refused(reason) => reason,
        DtlsClose::BadPin => "dtls: bad pin",
        DtlsClose::Local => "dtls: closed here",
    }
}

/// An IP address in one form: an IPv4 address mapped into IPv6 is that IPv4 address.
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

#[derive(Default)]
pub(crate) struct Channel {
    // The browser starts SCTP only when its pinned DTLS handshake succeeds.
    pub(crate) sctp: Option<Sctp>,
    pub(crate) open: bool,
    pub(crate) closed: bool,
    pub(crate) pending_io: bool,
    dropped: u64,
    events: VecDeque<DataEvent>,
}

impl Channel {
    pub(crate) fn close(&mut self, why: &'static str) {
        if !self.closed {
            self.closed = true;
            self.pending_io = true;
            self.events.push_back(DataEvent::Closed(why));
        }
    }

    fn new(sctp: Sctp) -> Self {
        let mut channel = Self::default();
        channel.start(sctp);
        channel
    }

    /// Takes a WebRTC association. The channels are negotiated, so a DCEP message, text, a
    /// message of another stream and a stream reset are nobody's and are dropped.
    pub(crate) fn start(&mut self, mut sctp: Sctp) {
        for stream in [GAME_UNREL_STREAM, GAME_REL_STREAM] { sctp.set_stream_priority(stream, true) }
        self.sctp = Some(sctp);
    }

    fn collect(&mut self) {
        let Some(sctp) = self.sctp.as_mut() else { return };
        while let Some(event) = sctp.poll_rich() {
            match event {
                SctpRichEvent::Open => {
                    self.open = true;
                    self.events.push_back(DataEvent::Open);
                }
                SctpRichEvent::Message { stream: 0, binary: true, bytes } => self.events.push_back(DataEvent::Message(bytes)),
                SctpRichEvent::Message { stream: stream @ (GAME_UNREL_STREAM | GAME_REL_STREAM), binary: true, bytes } =>
                    self.events.push_back(DataEvent::StreamMessage { stream, bytes }),
                SctpRichEvent::Message { bytes, .. } | SctpRichEvent::Dcep { bytes, .. } => {
                    sctp.release(bytes.len());
                    self.dropped += 1;
                }
                SctpRichEvent::StreamReset { .. } => {}
                SctpRichEvent::Closed(why) => {
                    self.close(match why {
                        SctpClose::PeerAbort => "sctp: peer abort",
                        SctpClose::PeerShutdown => "sctp: peer shutdown",
                        SctpClose::TimedOut => "sctp: timed out",
                        SctpClose::Violation => "sctp: protocol violation",
                    });
                    return;
                }
            }
        }
    }

    pub(crate) fn receive(&mut self, record: &[u8], now: u64) {
        if let Some(sctp) = &mut self.sctp {
            sctp.receive(record, now);
            self.collect();
        }
    }

    pub(crate) fn write_records(&mut self, now: u64, mut write: impl FnMut(&[u8]) -> Result<(), WriteError>) {
        let Some(sctp) = &mut self.sctp else { return };
        while let Some(record) = sctp.transmit(now) {
            if let Err(error) = write(&record) {
                self.close(match error {
                    WriteError::Closed(why) => dtls_reason(why),
                    WriteError::NotOpen => "dtls: not open for SCTP",
                    WriteError::TooLong => "sctp: packet exceeds DTLS record",
                });
                return;
            }
        }
        self.collect(); // transmit can time out the association.
    }

    pub(crate) fn send(&mut self, bytes: &[u8]) -> Result<(), SendError> {
        if self.closed { return Err(SendError::Closed) }
        self.sctp.as_mut().ok_or(SendError::Closed)?.send(0, true, bytes)?;
        self.pending_io = true;
        Ok(())
    }

    /// One binary message on a game stream. Stream zero is [`Channel::send`]'s alone.
    pub(crate) fn send_stream(&mut self, stream: u16, policy: SendPolicy, bytes: &[u8], now: u64) -> Result<(), SendError> {
        if self.closed { return Err(SendError::Closed) }
        if !matches!(stream, GAME_UNREL_STREAM | GAME_REL_STREAM) { return Err(SendError::Invalid) }
        let ppid = if bytes.is_empty() { 57 } else { 53 };
        self.sctp.as_mut().ok_or(SendError::Closed)?.send_with_policy(stream, ppid, bytes, policy, now)?;
        self.pending_io = true;
        Ok(())
    }

    /// A message leaving the queue returns its bytes to the SCTP receive window.
    pub(crate) fn poll(&mut self) -> Option<DataEvent> {
        let event = self.events.pop_front()?;
        if let (DataEvent::Message(bytes) | DataEvent::StreamMessage { bytes, .. }, Some(sctp)) = (&event, self.sctp.as_mut()) {
            sctp.release(bytes.len());
        }
        Some(event)
    }

    pub(crate) fn readable(&self) -> bool { !self.events.is_empty() }

    pub(crate) fn next_timeout(&self) -> Option<u64> {
        if self.pending_io {
            Some(0)
        } else if self.closed {
            None
        } else {
            self.sctp.as_ref().and_then(Sctp::next_timeout)
        }
    }
}

pub struct DataPeer {
    ice: IceLite,
    paths: CheckedPaths,
    answers: VecDeque<(SocketAddr, Vec<u8>)>,
    dtls: DtlsServer,
    leg: Option<MediaLeg>,
    // Reason available to the caller whenever there is no leg.
    audio_refusal: AudioRefusal,
    /// The voice slot's packets, the last [`VOICE_IN`].
    audio_in: VecDeque<AudioIn>,
    /// Every other media event, the last [`MEDIA_IN`].
    media_in: VecDeque<MediaEvent>,
    receive_dropped: u64,
    media_events: Vec<MediaEvent>,
    /// Picture packets sent since the last data channel datagram.
    video_run: u32,
    now_ms: u64,
    channel: Channel,
    connect_until: u64,
    consent_until: u64,
    /// Where the last DTLS datagram that gave an authenticated application record came from.
    last_dtls_from: Option<SocketAddr>,
    /// Once set, the only IP address this peer hears and sends to.
    pinned_ip: Option<IpAddr>,
}

impl DataPeer {
    pub fn new(ufrag: &str, pwd: &str, identity: &ServerIdentity, now_ms: u64) -> io::Result<Self> {
        let mut key = [0; 32];
        os_random(&mut key)?;
        Ok(Self {
            ice: IceLite { local_ufrag: ufrag.into(), local_pwd: pwd.into(), remote_ufrag: None },
            paths: CheckedPaths::new(),
            answers: VecDeque::new(),
            dtls: DtlsServer::new(identity, now_ms)?,
            leg: None, audio_refusal: AudioRefusal::NotOpen,
            audio_in: VecDeque::new(), media_in: VecDeque::new(), receive_dropped: 0, media_events: Vec::new(), video_run: 0, now_ms,
            channel: Channel::new(Sctp::responder_webrtc(5000, key, now_ms)),
            connect_until: now_ms.saturating_add(CONNECT_MS),
            consent_until: now_ms.saturating_add(CONSENT_MS),
            last_dtls_from: None, pinned_ip: None,
        })
    }

    fn finish_media_setup(&mut self, result: Option<io::Result<MediaLeg>>) {
        match result {
            Some(Ok(leg)) => self.leg = Some(leg),
            Some(Err(error)) => {
                eprintln!("SRTP session setup failed: {error}");
                self.audio_refusal = AudioRefusal::NoSessions;
            }
            None => self.audio_refusal = AudioRefusal::NoSrtp,
        }
    }

    pub fn can_audio(&self) -> Result<(), AudioRefusal> {
        if self.is_closed() { return Err(AudioRefusal::NotOpen) }
        self.leg.as_ref().map(|_| ()).ok_or(self.audio_refusal)
    }

    /// Configure the stream at the time of the most recent receive or transmit tick.
    pub fn open_audio(&mut self, params: AudioParams, mid: Option<MidExt>) -> Result<(), AudioRefusal> {
        if self.is_closed() { return Err(AudioRefusal::NotOpen) }
        let leg = self.leg.as_mut().ok_or(self.audio_refusal)?;
        if leg.audio_params() != Some(params) {
            self.audio_in.clear();
        }
        leg.set_mid(mid);
        leg.set_audio(Some(params), self.now_ms as f64 / 1000.0);
        Ok(())
    }

    pub fn close_audio(&mut self) {
        if let Some(leg) = &mut self.leg {
            leg.set_audio(None, self.now_ms as f64 / 1000.0);
            leg.set_mid(None);
        }
        self.audio_in.clear();
    }

    /// Opens, changes and closes the media slots to what `config` says (a negotiated answer:
    /// `MediaConfig::from_answer`), at the time of the most recent receive or transmit tick.
    /// `None` closes them all. A slot the new config closes or turns stops at once, whatever
    /// the browser does: nothing more of it is sent, and its packets are refused.
    pub fn configure_media(&mut self, config: Option<&MediaConfig>) -> Result<(), AudioRefusal> {
        let now = self.now_ms as f64 / 1000.0;
        let Some(config) = config else {
            if let Some(leg) = &mut self.leg {
                leg.set_config(&MediaConfig::default(), now);
            }
            self.audio_in.clear();
            self.media_in.clear();
            return Ok(());
        };
        if self.is_closed() { return Err(AudioRefusal::NotOpen) }
        let leg = self.leg.as_mut().ok_or(self.audio_refusal)?;
        leg.set_config(config, now);
        // What a closed slot left behind is not the owner's to hear.
        let audio = [0, 1].map(|at| config.audio[at].as_ref().is_some_and(|slot| slot.direction.can_recv()));
        let video = [0, 1].map(|at| config.video[at].as_ref().is_some_and(|slot| slot.direction.can_recv()));
        if !audio[0] { self.audio_in.clear(); }
        self.media_in.retain(|event| match event {
            MediaEvent::Audio { slot, .. } => audio[slot.index()],
            MediaEvent::Picture { slot, .. } => video[slot.index()],
            MediaEvent::KeyframeRequested { slot } | MediaEvent::SendRateHint { slot, .. } =>
                config.video[slot.index()].as_ref().is_some_and(|video| video.direction.can_send()),
        });
        Ok(())
    }

    /// Whether a media slot is open: only then is an RTP or RTCP datagram this peer's to take.
    pub fn has_media_open(&self) -> bool {
        !self.is_closed() && self.leg.as_ref().is_some_and(MediaLeg::has_open)
    }

    /// Queue an Opus packet of the voice slot.
    pub fn send_audio(&mut self, timestamp: u32, marker: bool, payload: &[u8]) -> bool {
        self.send_audio_slot(AudioSlot::Voice, timestamp, marker, payload)
    }

    /// Queue an Opus packet of `slot` with its 48 kHz RTP timestamp and talkspurt marker.
    pub fn send_audio_slot(&mut self, slot: AudioSlot, timestamp: u32, marker: bool, payload: &[u8]) -> bool {
        !self.is_closed() && self.leg.as_mut().is_some_and(|leg| leg.send_audio_slot(slot, timestamp, marker, payload))
    }

    /// Queue one H.264 picture of `slot` (Annex-B) with its 90 kHz RTP timestamp. False when it
    /// is not taken (`MediaLeg::send_video`): the slot does not send, or the link is behind and
    /// a keyframe is awaited.
    pub fn send_video(&mut self, slot: VideoSlot, timestamp: u32, au: &[u8]) -> bool {
        !self.is_closed() && self.leg.as_mut().is_some_and(|leg| leg.send_video(slot, timestamp, au))
    }

    /// Asks the browser for a keyframe of the slot it sends (a PLI).
    pub fn ask_video_keyframe(&mut self, slot: VideoSlot) {
        if self.is_closed() { return }
        if let Some(leg) = &mut self.leg {
            leg.ask_video_keyframe(slot);
        }
    }

    /// What REMB offers the browser for the slot it sends, in bits per second.
    pub fn set_video_max_bitrate(&mut self, slot: VideoSlot, bps: u64) {
        if let Some(leg) = &mut self.leg {
            leg.set_video_max_bitrate(slot, bps);
        }
    }

    /// Drain the oldest of the last 64 received Opus packets of the voice slot.
    pub fn poll_audio(&mut self) -> Option<AudioIn> {
        self.audio_in.pop_front()
    }

    /// The next media event of any slot: the voice first, then the rest in their order.
    /// (`poll_audio` gives the same voice packets: an owner uses one of the two.)
    pub fn poll_media(&mut self) -> Option<MediaEvent> {
        if let Some(packet) = self.audio_in.pop_front() {
            return Some(MediaEvent::Audio { slot: AudioSlot::Voice, packet });
        }
        self.media_in.pop_front()
    }

    /// Whether `poll_media` has an event to give.
    pub fn media_readable(&self) -> bool { !self.audio_in.is_empty() || !self.media_in.is_empty() }

    pub fn media_stats(&self) -> MediaStats {
        let mut stats = self.leg.as_ref().map_or_else(MediaStats::default, MediaLeg::stats);
        stats.audio.receive_dropped = self.receive_dropped;
        stats
    }

    /// Hands what the leg gave to the owner's queues. Both are bounded: the oldest goes when
    /// one is full, and a dropped picture is followed by a keyframe request, since the
    /// pictures after it cannot be decoded without it.
    fn keep_media_events(&mut self) {
        for event in self.media_events.drain(..) {
            if let MediaEvent::Audio { slot: AudioSlot::Voice, packet } = event {
                if self.audio_in.len() == VOICE_IN {
                    self.audio_in.pop_front();
                    self.receive_dropped += 1;
                }
                self.audio_in.push_back(packet);
                continue;
            }
            if self.media_in.len() == MEDIA_IN {
                self.receive_dropped += 1;
                if let (Some(MediaEvent::Picture { slot, .. }), Some(leg)) = (self.media_in.pop_front(), self.leg.as_mut()) {
                    leg.ask_video_keyframe(slot);
                }
            }
            self.media_in.push_back(event);
        }
    }

    pub fn audio_stats(&self) -> AudioStats {
        let mut stats = self.leg.as_ref().map_or_else(AudioStats::default, |leg| leg.stats().audio);
        stats.receive_dropped = self.receive_dropped;
        stats
    }

    pub fn receive(&mut self, from: SocketAddr, datagram: &[u8], now_ms: u64) {
        // A pinned peer hears one IP address: no check, record or media from another.
        if self.pinned_ip.is_some_and(|pin| canonical_ip(from.ip()) != pin) {
            self.channel.dropped += 1;
            return;
        }
        self.now_ms = now_ms;
        if matches!(datagram.first(), Some(128..=191)) {
            self.receive_media(from, datagram, now_ms);
            return;
        }
        // The socket owner can receive its next batch before servicing due timers.
        self.expire(now_ms);
        if self.is_closed() { return }
        match datagram.first() {
            Some(0..=3) => {
                if let Some(check) = self.ice.answer(datagram, from) {
                    if let Ok(remote) = String::from_utf8(check.remote_ufrag) {
                        if self.paths.accept(datagram, from, check.nominated, now_ms) {
                            self.ice.remote_ufrag.get_or_insert(remote);
                            self.answers.push_back((from, check.response));
                            self.consent_until = now_ms.saturating_add(CONSENT_MS);
                            return;
                        }
                    }
                }
                self.channel.dropped += 1;
            }
            Some(20..=63) if self.paths.knows(from) => self.receive_dtls(from, datagram, now_ms, MediaLeg::new),
            _ => self.channel.dropped += 1,
        }
    }

    fn receive_dtls(&mut self, from: SocketAddr, datagram: &[u8], now_ms: u64,
                    new_leg: impl FnOnce(&crate::srtp::SrtpKeys, f64) -> io::Result<MediaLeg>) {
        self.channel.pending_io = true;
        let handshaking = self.dtls.state() == DtlsEvent::Handshaking;
        if let Err(why) = self.dtls.receive(datagram, now_ms) {
            self.close(dtls_reason(why));
            return;
        }
        if handshaking && self.dtls.state() == DtlsEvent::Open {
            let result = self.dtls.srtp_keys().map(|keys| new_leg(&keys, now_ms as f64 / 1000.0));
            self.finish_media_setup(result);
        }
        while let Some(record) = self.dtls.read() {
            // A fresh authenticated application record identifies the peer's path and keeps it live.
            self.last_dtls_from = Some(from);
            self.consent_until = now_ms.saturating_add(CONSENT_MS);
            self.channel.receive(&record, now_ms);
            if self.channel.closed {
                self.finish_close();
                break;
            }
        }
    }

    fn receive_media(&mut self, from: SocketAddr, datagram: &[u8], now_ms: u64) {
        // Media never advances the transport state, even if a timer is due.
        if self.is_closed() { return }
        if !self.paths.knows(from) || now_ms >= self.consent_until || (!self.channel.open && now_ms >= self.connect_until) {
            self.channel.dropped += 1;
            return;
        }
        let Some(leg) = &mut self.leg else {
            self.channel.dropped += 1;
            return;
        };
        leg.receive(datagram, now_ms as f64 / 1000.0, &mut self.media_events);
        self.keep_media_events();
    }

    fn finish_close(&mut self) {
        let _ = self.configure_media(None);
        self.answers.clear();
        self.dtls.close();
    }

    /// End this session and expose its final DTLS alert and event to the socket owner.
    pub fn close(&mut self, why: &'static str) {
        self.channel.close(why);
        self.finish_close();
    }

    fn expire(&mut self, now_ms: u64) {
        if self.is_closed() { return }
        if !self.channel.open && now_ms >= self.connect_until {
            self.close("not open within 20 s");
        } else if now_ms >= self.consent_until {
            self.close("no ICE check for 30 s");
        }
    }

    /// The next datagram to send, in this order: answers to ICE checks; the voice, then every
    /// slot's RTCP feedback and reports; the share's sound; then data channel records and
    /// picture packets, a record after every [`VIDEO_PER_DATA`] picture packets while both wait
    /// (the camera and the share take turns).
    pub fn transmit(&mut self, now_ms: u64) -> Option<(SocketAddr, Vec<u8>)> {
        self.now_ms = now_ms;
        self.expire(now_ms);
        if let Some(answer) = self.answers.pop_front() { return Some(answer) }
        let remote = self.tx_remote();
        if !self.is_closed() {
            let mut first = None;
            if let Some(leg) = &mut self.leg {
                leg.poll(now_ms as f64 / 1000.0, &mut self.media_events);
                // With nowhere to send it, what waits is taken and dropped.
                first = leg.transmit_priority();
                while remote.is_none() && leg.transmit_priority().is_some() {}
            }
            self.keep_media_events();
            if let (Some(to), Some(datagram)) = (remote, first) { return Some((to, datagram)) }
        }
        if !self.is_closed() && self.dtls.next_timeout().is_some_and(|at| at <= now_ms) {
            if let Err(why) = self.dtls.timeout(now_ms) {
                self.close(dtls_reason(why));
            }
        }
        if !self.is_closed() {
            self.channel.write_records(now_ms, |record| self.dtls.write(record));
            if self.channel.closed { self.finish_close() }
        }
        if self.video_run < VIDEO_PER_DATA {
            if let Some(packet) = self.transmit_video(remote) {
                self.video_run += 1;
                return Some(packet);
            }
        }
        let packet = remote.and_then(|to| self.dtls.transmit().map(|bytes| (to, bytes)));
        self.video_run = 0;
        if packet.is_some() {
            self.channel.pending_io = true;
            return packet;
        }
        let packet = self.transmit_video(remote);
        self.video_run = u32::from(packet.is_some());
        self.channel.pending_io = packet.is_some();
        packet
    }

    /// The next picture packet. With nowhere to send it, it is taken and dropped, as the voice is.
    fn transmit_video(&mut self, remote: Option<SocketAddr>) -> Option<(SocketAddr, Vec<u8>)> {
        if self.is_closed() { return None }
        let leg = self.leg.as_mut()?;
        while let Some(datagram) = leg.transmit_video() {
            if let Some(to) = remote { return Some((to, datagram)) }
        }
        None
    }

    /// Where records and media go: the checked path, or with none inside the pin, where the
    /// last authenticated record came from. Never outside the pin.
    fn tx_remote(&self) -> Option<SocketAddr> {
        let in_pin = |addr: &SocketAddr| self.pinned_ip.is_none_or(|pin| canonical_ip(addr.ip()) == pin);
        self.paths.remote().filter(in_pin).or_else(|| self.last_dtls_from.filter(in_pin))
    }

    pub fn next_timeout(&self) -> Option<u64> {
        if !self.answers.is_empty() { return Some(0) }
        if self.is_closed() { return self.channel.next_timeout() }
        let media = self.leg.as_ref().and_then(|leg| {
            let at = leg.next_wake(self.now_ms as f64 / 1000.0);
            at.is_finite().then(|| (at * 1000.0).ceil() as u64)
        });
        [media, Some(self.consent_until), (!self.channel.open).then_some(self.connect_until),
         self.dtls.next_timeout(), self.channel.next_timeout()].into_iter().flatten().min()
    }

    pub fn poll(&mut self) -> Option<DataEvent> { self.channel.poll() }
    /// Whether `poll` has an event to give. Only the owner turns this into a wake.
    pub fn readable(&self) -> bool { self.channel.readable() }
    /// Whether `poll_audio` has a packet of the voice slot to give.
    pub fn audio_readable(&self) -> bool { !self.audio_in.is_empty() }
    pub fn send(&mut self, message: &[u8]) -> Result<(), SendError> { self.channel.send(message) }
    /// One message on a game stream with its delivery policy ([`GAME_UNREL_POLICY`],
    /// [`GAME_REL_POLICY`]). The game streams go out ahead of stream zero's backlog.
    pub fn send_stream(&mut self, stream: u16, policy: SendPolicy, bytes: &[u8]) -> Result<(), SendError> {
        self.channel.send_stream(stream, policy, bytes, self.now_ms)
    }
    pub fn addresses(&self) -> &[SocketAddr] { self.paths.addresses() }
    /// The address the ICE checks chose.
    pub fn remote(&self) -> Option<SocketAddr> { self.paths.remote() }
    /// Where the last authenticated DTLS application record came from.
    pub fn dtls_remote(&self) -> Option<SocketAddr> { self.last_dtls_from }
    /// Holds this peer to one IP address from now on, whatever its port.
    pub fn pin_ip(&mut self, ip: IpAddr) { self.pinned_ip = Some(canonical_ip(ip)); }
    pub fn remote_ufrag(&self) -> Option<&[u8]> { self.ice.remote_ufrag.as_deref().map(str::as_bytes) }
    pub fn is_closed(&self) -> bool { self.channel.closed }
    pub fn writable(&self) -> usize {
        if self.is_closed() { 0 } else { self.channel.sctp.as_ref().map_or(0, Sctp::writable) }
    }
    /// Chunks refused because this receiver had no room to hold or acknowledge them yet; the sender
    /// keeps them. Not loss, and not in `dropped()`.
    pub fn no_room(&self) -> u64 {
        self.channel.sctp.as_ref().map_or(0, Sctp::no_room)
    }
    pub fn dropped(&self) -> u64 {
        self.channel.dropped + self.dtls.dropped() + self.channel.sctp.as_ref().map_or(0, Sctp::dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_browser::DataBrowser;

    #[test]
    fn a_session_setup_failure_is_reported_once() {
        let id = ServerIdentity::generate().unwrap();
        let mut peer = DataPeer::new("home", "test-ice-pwd", &id, 0).unwrap();
        let mut phone = DataBrowser::with_srtp("home", "test-ice-pwd", id.fingerprint(), 0).unwrap();
        let home = SocketAddr::from(([192, 0, 2, 1], 7000));
        let client = SocketAddr::from(([192, 0, 2, 2], 8000));
        phone.connect(home, 0);
        let mut attempts = 0;
        for now in 0..100 {
            while let Some((_, datagram)) = phone.transmit(now) {
                if matches!(datagram[0], 20..=63) {
                    assert!(peer.paths.knows(client));
                    peer.receive_dtls(client, &datagram, now, |_, _| {
                        attempts += 1;
                        Err(io::Error::other("test cipher unavailable"))
                    });
                } else {
                    peer.receive(client, &datagram, now);
                }
            }
            while let Some((_, datagram)) = peer.transmit(now) { phone.receive(home, &datagram, now); }
            match phone.poll() {
                Some(DataEvent::Open) => phone.send(b"chat").unwrap(),
                Some(DataEvent::Message(bytes)) => {
                    assert_eq!(bytes, b"chat");
                    assert_eq!(attempts, 1);
                    assert_eq!(peer.can_audio(), Err(AudioRefusal::NoSessions));
                    assert_eq!(peer.open_audio(AudioParams { local_ssrc: 7, payload_type: 111 }, None), Err(AudioRefusal::NoSessions));
                    assert_eq!(peer.can_audio(), Err(AudioRefusal::NoSessions));
                    // The pin: one IP address in either form, any port; nothing from or to another.
                    assert_eq!((peer.remote(), peer.dtls_remote()), (Some(client), Some(client)), "the proved records name the client");
                    let mapped = SocketAddr::new(IpAddr::V6(std::net::Ipv4Addr::new(192, 0, 2, 2).to_ipv6_mapped()), 8000);
                    assert_eq!(canonical_ip(mapped.ip()), client.ip(), "a mapped address is its IPv4 address");
                    peer.pin_ip(mapped.ip());
                    assert_eq!(peer.tx_remote(), Some(client));
                    let dropped = peer.dropped();
                    peer.receive(SocketAddr::from(([192, 0, 2, 9], 8000)), &[22, 0, 0], now);
                    assert_eq!(peer.dropped(), dropped + 1, "a datagram from another address is dropped unread");
                    peer.pin_ip(IpAddr::from([192, 0, 2, 9]));
                    assert_eq!(peer.tx_remote(), None, "nothing is sent outside the pin");
                    return;
                }
                Some(other) => panic!("{other:?}"),
                None => {}
            }
            while let Some(event) = peer.poll() {
                if let DataEvent::Message(bytes) = event { peer.send(&bytes).unwrap(); }
            }
        }
        panic!("echo did not arrive");
    }
    /// A megabyte of chat queued on stream zero, its first record lost: the game streams pass it
    /// at the sender (priority, and room beyond a full buffer) and at the receiver (streams of
    /// their own). A lost unreliable packet is skipped and never resent; the reliable stream
    /// stays in order, and the chat still arrives whole and in order.
    #[test]
    fn game_streams_bypass_town_hol_and_drop_lost_unrel() {
        const CHAT: usize = 16 * 1024;
        const U2: usize = 500;
        let id = ServerIdentity::generate().unwrap();
        let mut peer = DataPeer::new("home", "test-ice-pwd", &id, 0).unwrap();
        let mut phone = DataBrowser::new("home", "test-ice-pwd", id.fingerprint(), 0).unwrap();
        phone.connect(SocketAddr::from(([192, 0, 2, 1], 7000)), 0);
        // Rounds each way at `now`; `lose` drops what the phone sends.
        #[derive(Default)]
        struct Seen {
            opened: bool,
            chat: u8,
            /// Each game packet as it came, with how many chat messages had arrived before it.
            game: Vec<(u16, Vec<u8>, u8)>,
        }
        fn pump(phone: &mut DataBrowser, peer: &mut DataPeer, now: u64, lose: &mut dyn FnMut(&[u8]) -> bool, seen: &mut Seen) {
            let (home, client) = (SocketAddr::from(([192, 0, 2, 1], 7000)), SocketAddr::from(([192, 0, 2, 2], 8000)));
            for _ in 0..4 {
                while let Some((_, datagram)) = phone.transmit(now) { if !lose(&datagram) { peer.receive(client, &datagram, now) } }
                while let Some((_, datagram)) = peer.transmit(now) { phone.receive(home, &datagram, now) }
                while let Some(event) = peer.poll() {
                    match event {
                        DataEvent::Open => seen.opened = true,
                        DataEvent::Message(bytes) => {
                            assert_eq!(bytes, vec![seen.chat; CHAT], "chat {} whole and in order", seen.chat);
                            seen.chat += 1;
                        }
                        DataEvent::StreamMessage { stream, bytes } => seen.game.push((stream, bytes, seen.chat)),
                        DataEvent::Closed(why) => panic!("closed: {why}"),
                    }
                }
            }
        }
        let mut seen = Seen::default();
        let mut now = 0;
        while !seen.opened {
            pump(&mut phone, &mut peer, now, &mut |_| false, &mut seen);
            now += 1;
            assert!(now < 200, "the data channel opens");
        }
        assert_eq!(phone.poll(), Some(DataEvent::Open));
        assert_eq!(peer.send_stream(0, GAME_REL_POLICY, b"x"), Err(SendError::Invalid), "stream zero is the town's");

        let mut chats = 0u8;
        while phone.send(&vec![chats; CHAT]).is_ok() { chats += 1 }
        assert_eq!((usize::from(chats), phone.send(b"more")), (64, Err(SendError::Full)), "the town's buffer is full");
        phone.send_stream(GAME_REL_STREAM, GAME_REL_POLICY, b"r1").unwrap();
        phone.send_stream(GAME_UNREL_STREAM, GAME_UNREL_POLICY, b"u1").unwrap();
        let mut lost_chat = false;
        let mut lose_chat = |datagram: &[u8]| {
            let hit = !lost_chat && datagram.len() > 1000;
            lost_chat |= hit;
            hit
        };
        pump(&mut phone, &mut peer, now, &mut lose_chat, &mut seen);
        assert!(lost_chat, "a chat record was lost");
        while seen.game.len() < 2 {
            now += 20;
            pump(&mut phone, &mut peer, now, &mut |_| false, &mut seen);
            assert!(now < 5_000, "the game packets arrive");
        }
        assert!(seen.game.iter().all(|(_, _, before)| *before <= 1), "they pass the chat backlog: {:?}", seen.game);

        let u2 = vec![b'u'; U2];
        phone.send_stream(GAME_UNREL_STREAM, GAME_UNREL_POLICY, &u2).unwrap();
        // The one record of its size: the packet's bytes and their SCTP and DTLS headers.
        let lost_u2 = std::cell::Cell::new(false);
        let mut lose_u2 = |datagram: &[u8]| {
            let hit = !lost_u2.get() && (U2 + 28..U2 + 28 + 64).contains(&datagram.len());
            if hit { lost_u2.set(true) }
            hit
        };
        while !lost_u2.get() {
            now += 20;
            pump(&mut phone, &mut peer, now, &mut lose_u2, &mut seen);
            assert!(now < 10_000, "u2 goes on the wire");
        }
        for tag in [b"u3", b"r2", b"r3"] {
            let (stream, policy) = if tag[0] == b'u' { (GAME_UNREL_STREAM, GAME_UNREL_POLICY) } else { (GAME_REL_STREAM, GAME_REL_POLICY) };
            phone.send_stream(stream, policy, tag).unwrap();
        }
        while seen.game.len() < 5 {
            now += 20;
            pump(&mut phone, &mut peer, now, &mut |_| false, &mut seen);
            assert!(now < 15_000, "u3, r2 and r3 arrive: {:?}", seen.game);
        }
        while seen.chat < chats {
            now += 50;
            pump(&mut phone, &mut peer, now, &mut |_| false, &mut seen);
            assert!(now < 120_000, "the chat arrives: {} of {chats}", seen.chat);
        }
        let game = &seen.game;
        let tags: Vec<_> = game.iter().map(|(stream, bytes, _)| (*stream, String::from_utf8_lossy(bytes).into_owned())).collect();
        assert!(game.iter().all(|(_, bytes, _)| *bytes != u2), "u2 never arrives: {tags:?}");
        assert!(game.iter().all(|(_, _, before)| *before < chats), "every game packet beat the chat backlog: {game:?}");
        let rel: Vec<_> = tags.iter().filter(|(s, _)| *s == GAME_REL_STREAM).map(|(_, t)| t.as_str()).collect();
        let unrel: Vec<_> = tags.iter().filter(|(s, _)| *s == GAME_UNREL_STREAM).map(|(_, t)| t.as_str()).collect();
        assert_eq!((rel, unrel), (vec!["r1", "r2", "r3"], vec!["u1", "u3"]));
        assert!(!peer.is_closed() && phone.poll().is_none());
    }

    /// The order of what a peer with open media sends, and that a burst of pictures leaves the
    /// data channel its turn.
    #[test]
    fn media_goes_out_by_priority_and_leaves_the_data_channel_its_turn() {
        use crate::media::{AudioSlotConfig, VideoSlotConfig};
        use crate::sdp::Direction;
        let id = ServerIdentity::generate().unwrap();
        let mut peer = DataPeer::new("home", "test-ice-pwd", &id, 0).unwrap();
        let mut phone = DataBrowser::with_srtp("home", "test-ice-pwd", id.fingerprint(), 0).unwrap();
        let home = SocketAddr::from(([192, 0, 2, 1], 7000));
        let client = SocketAddr::from(([192, 0, 2, 2], 8000));
        phone.connect(home, 0);
        let mut now = 0;
        let mut open = [false; 2];
        while open != [true; 2] {
            now += 1;
            assert!(now < 200, "the data channel opens");
            while let Some((_, datagram)) = phone.transmit(now) { peer.receive(client, &datagram, now); }
            while let Some((_, datagram)) = peer.transmit(now) { phone.receive(home, &datagram, now); }
            open[0] |= phone.poll() == Some(DataEvent::Open);
            open[1] |= peer.poll() == Some(DataEvent::Open);
        }
        while let Some((_, datagram)) = phone.transmit(now) { peer.receive(client, &datagram, now); }
        while let Some((_, datagram)) = peer.transmit(now) { phone.receive(home, &datagram, now); }
        assert!(!peer.has_media_open(), "a data channel alone is no media session");

        let audio = |mid: &[u8], local_ssrc| Some(AudioSlotConfig { mid: mid.to_vec(), direction: Direction::SendRecv, payload_type: 111, local_ssrc, remote_ssrcs: vec![] });
        let video = |mid: &[u8], local_ssrc| Some(VideoSlotConfig { mid: mid.to_vec(), direction: Direction::SendOnly, payload_type: 102, local_ssrc, remote_ssrcs: vec![] });
        let config = MediaConfig { mid_ext_id: Some(4), audio: [audio(b"a", 11), audio(b"b", 12)], video: [video(b"c", 21), video(b"d", 22)] };
        peer.configure_media(Some(&config)).unwrap();
        assert!(peer.has_media_open());
        // A keyframe of a dozen packets on each video slot, data channel messages, and sound.
        let mut key = vec![0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 4, 5, 0, 0, 0, 1, 0x65];
        key.extend((0..12_000).map(|i| (i % 250 + 2) as u8));
        for n in 0..3 { peer.send(&[n; 900]).unwrap(); }
        assert!(peer.send_video(VideoSlot::Camera, 0, &key) && peer.send_video(VideoSlot::Share, 0, &key));
        assert!(peer.send_audio_slot(AudioSlot::Share, 0, false, &[2]) && peer.send_audio(0, false, &[1]));
        assert_eq!(peer.next_timeout(), Some(0));
        let mut order = String::new();
        while let Some((to, datagram)) = peer.transmit(now) {
            assert_eq!(to, client);
            order.push(match (datagram[0], u32::from_be_bytes(datagram[8..12].try_into().unwrap())) {
                (20..=63, _) => 'd',
                (_, 11) => 'v',
                (_, 12) => 's',
                (_, 21) => 'C',
                (_, 22) => 'S',
                other => panic!("{other:?}"),
            });
        }
        let pictures = order.matches(['C', 'S']).count();
        assert!(order.starts_with("vsCSCSd") && pictures == 24, "the voice, the share's sound, then pictures in turn with a record after four: {order}");
        let records: Vec<usize> = order.match_indices('d').map(|(at, _)| at).collect();
        assert!(records.len() >= 3 && records.windows(2).all(|pair| pair[1] - pair[0] <= 5), "a data channel record after every four picture packets: {order}");

        // Closing the slots stops them at once; the voice alone is then heard without a MID.
        let mut voice = MediaConfig { mid_ext_id: Some(4), ..MediaConfig::default() };
        voice.audio[0] = audio(b"a", 11);
        peer.configure_media(Some(&voice)).unwrap();
        assert!(peer.has_media_open() && !peer.send_video(VideoSlot::Camera, 1, &key) && !peer.send_audio_slot(AudioSlot::Share, 1, false, &[2]));
        assert!(phone.send_audio(AudioParams { payload_type: 111, local_ssrc: 56 }, 960, true, &[7, 8]));
        while let Some((_, datagram)) = phone.transmit(now) { peer.receive(client, &datagram, now); }
        assert!(peer.media_readable());
        assert!(matches!(peer.poll_media(), Some(MediaEvent::Audio { slot: AudioSlot::Voice, packet }) if packet.payload == [7, 8] && packet.marker));
        peer.configure_media(None).unwrap();
        assert!(!peer.has_media_open() && !peer.send_audio(2, false, &[1]) && peer.poll_media().is_none());
    }
}
