//! A negotiated binary data channel on stream zero, behind authenticated ICE-lite checks.
#![cfg(not(target_arch = "wasm32"))]

use crate::{
    dtls12::{DtlsClose, DtlsEvent, DtlsServer, ServerIdentity, WriteError},
    ice::{CheckedPaths, CONNECT_MS, CONSENT_MS},
    media::{AudioIn, AudioParams, AudioRefusal, AudioStats, MediaEvent, MediaLeg, MidExt},
    sctp::{Sctp, SctpClose, SctpEvent, SendError},
    stun::IceLite,
};
use makepad_network::tls::os_random;
use std::{collections::VecDeque, io, net::SocketAddr};

#[derive(Debug, PartialEq, Eq)]
pub enum DataEvent {
    Open,
    Message(Vec<u8>),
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

    fn collect(&mut self) {
        let Some(sctp) = self.sctp.as_mut() else { return };
        while let Some(event) = sctp.poll() {
            match event {
                SctpEvent::Open => {
                    self.open = true;
                    self.events.push_back(DataEvent::Open);
                }
                SctpEvent::Message { stream: 0, binary: true, bytes } => self.events.push_back(DataEvent::Message(bytes)),
                SctpEvent::Message { bytes, .. } => {
                    sctp.release(bytes.len());
                    self.dropped += 1;
                }
                SctpEvent::Closed(why) => {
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

    /// A message leaving the queue returns its bytes to the SCTP receive window.
    pub(crate) fn poll(&mut self) -> Option<DataEvent> {
        let event = self.events.pop_front()?;
        if let (DataEvent::Message(bytes), Some(sctp)) = (&event, self.sctp.as_mut()) {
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
    audio_in: VecDeque<AudioIn>,
    receive_dropped: u64,
    media_events: Vec<MediaEvent>,
    now_ms: u64,
    channel: Channel,
    connect_until: u64,
    consent_until: u64,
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
            audio_in: VecDeque::new(), receive_dropped: 0, media_events: Vec::new(), now_ms,
            channel: Channel { sctp: Some(Sctp::responder(5000, key, now_ms)), ..Default::default() },
            connect_until: now_ms.saturating_add(CONNECT_MS),
            consent_until: now_ms.saturating_add(CONSENT_MS),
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

    pub fn send_audio(&mut self, timestamp: u32, marker: bool, payload: &[u8]) -> bool {
        self.leg.as_mut().is_some_and(|leg| leg.send_audio(timestamp, marker, payload))
    }

    /// Drain the oldest of the last 64 received Opus packets.
    pub fn poll_audio(&mut self) -> Option<AudioIn> {
        self.audio_in.pop_front()
    }

    pub fn audio_stats(&self) -> AudioStats {
        let mut stats = self.leg.as_ref().map_or_else(AudioStats::default, |leg| leg.stats().audio);
        stats.receive_dropped = self.receive_dropped;
        stats
    }

    pub fn receive(&mut self, from: SocketAddr, datagram: &[u8], now_ms: u64) {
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
            Some(20..=63) if self.paths.knows(from) => self.receive_dtls(datagram, now_ms, MediaLeg::new),
            _ => self.channel.dropped += 1,
        }
    }

    fn receive_dtls(&mut self, datagram: &[u8], now_ms: u64,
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
        for event in self.media_events.drain(..) {
            if let MediaEvent::Audio(audio) = event {
                if self.audio_in.len() == 64 {
                    self.audio_in.pop_front();
                    self.receive_dropped += 1;
                }
                self.audio_in.push_back(audio);
            }
        }
    }

    fn finish_close(&mut self) {
        self.close_audio();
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

    pub fn transmit(&mut self, now_ms: u64) -> Option<(SocketAddr, Vec<u8>)> {
        self.now_ms = now_ms;
        self.expire(now_ms);
        if let Some(answer) = self.answers.pop_front() { return Some(answer) }
        if !self.is_closed() {
            if let Some(leg) = &mut self.leg {
                leg.poll(now_ms as f64 / 1000.0, &mut self.media_events);
                while let Some(datagram) = leg.transmit() {
                    if let Some(to) = self.paths.remote() { return Some((to, datagram)) }
                }
            }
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
        let packet = self.paths.remote().and_then(|to| self.dtls.transmit().map(|bytes| (to, bytes)));
        self.channel.pending_io = packet.is_some();
        packet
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
    /// Whether `poll_audio` has a packet to give.
    pub fn audio_readable(&self) -> bool { !self.audio_in.is_empty() }
    pub fn send(&mut self, message: &[u8]) -> Result<(), SendError> { self.channel.send(message) }
    pub fn addresses(&self) -> &[SocketAddr] { self.paths.addresses() }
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
                    peer.receive_dtls(&datagram, now, |_, _| {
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
}
