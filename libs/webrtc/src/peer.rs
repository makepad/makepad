//! One browser's call. ICE-lite answers its connectivity checks, and the
//! DTLS handshake opens its media leg. The caller hands the peer datagrams
//! and the time, and sends what it gives back.
//!
//! Only addresses that passed a connectivity check (signed with the
//! password in our answer) are heard, the last few of them; everything else
//! is dropped unread. A check seen before from another address (a copy
//! replayed by someone on the way) is dropped too, and a call not connected
//! within [`CONNECT_DEADLINE`] is over, however many checks it answers.

use crate::dtls::{Certificate, Dtls, DtlsError};
use crate::ice::{CheckedPaths, CONNECT_MS, CONSENT_MS};
use crate::media::{MediaEvent, MediaLeg, VideoParams};
use crate::rtp::AccessUnit;
use crate::srtp::SrtpKeys;
use crate::stun::IceLite;
use crate::sdp;
use makepad_network::tls;
pub use crate::ice::MAX_CHECKED;
pub use crate::media::{DEFAULT_BITRATE, REPORT_EVERY};
use std::net::SocketAddr;

/// RFC 7675 consent: a browser checks every few seconds, so one silent this
/// long has left.
pub const CONSENT_TIMEOUT: f64 = CONSENT_MS as f64 / 1000.0;
/// From the offer to the DTLS keys: a phone gets there in a second or two,
/// and its handshake resends fit well within this.
pub const CONNECT_DEADLINE: f64 = CONNECT_MS as f64 / 1000.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerError {
    Sdp(sdp::SdpError),
    Dtls(DtlsError),
    /// The offer's fingerprint is not SHA-256 (its hash name).
    Fingerprint(String),
    /// The OS gave no random bytes for the ICE credentials.
    Random(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The handshake is done: pictures can come.
    Connected,
    Picture(AccessUnit),
    /// The call is over (why, for a log line). Nothing more comes.
    Gone(String),
}

pub struct Peer {
    answer: String,
    ice: IceLite,
    dtls: Dtls,
    video: VideoParams,
    created: f64,
    paths: CheckedPaths,
    leg: Option<MediaLeg>,
    max_bitrate: u64,
    last_consent: f64,
    out: Vec<(Vec<u8>, SocketAddr)>,
    gone: bool,
}

const ICE_CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

impl Peer {
    /// A call for this offer, answered for `candidates` (our host
    /// addresses with the UDP port the browser should send to).
    pub fn new(offer: &str, cert: &Certificate, candidates: &[SocketAddr], now: f64) -> Result<Peer, PeerError> {
        let offer = sdp::parse_offer(offer);
        let mut random = [0u8; 8 + 24 + 12];
        tls::os_random(&mut random).map_err(|e| PeerError::Random(e.to_string()))?;
        let ice_char = |b: &u8| ICE_CHARS[(b & 63) as usize] as char;
        let ice_ufrag: String = random[..8].iter().map(ice_char).collect();
        let ice_pwd: String = random[8..32].iter().map(ice_char).collect();
        let session_id = u64::from_be_bytes(random[32..40].try_into().unwrap()) >> 1;
        let ssrc = u32::from_be_bytes(random[40..44].try_into().unwrap());
        let local = sdp::Local { ice_ufrag: &ice_ufrag, ice_pwd: &ice_pwd, fingerprint: &cert.fingerprint, candidates, session_id };
        let answer = sdp::answer(&offer, &local).map_err(PeerError::Sdp)?;
        let (hash, bytes) = &answer.remote_fingerprint;
        let remote_fingerprint: [u8; 32] = match (hash.as_str(), bytes.as_slice().try_into()) {
            ("sha-256", Ok(fingerprint)) => fingerprint,
            _ => return Err(PeerError::Fingerprint(hash.clone())),
        };
        let dtls = Dtls::server(cert, remote_fingerprint).map_err(PeerError::Dtls)?;
        Ok(Peer {
            ice: IceLite { local_ufrag: ice_ufrag, local_pwd: ice_pwd, remote_ufrag: Some(answer.remote_ufrag.clone()) },
            dtls,
            video: VideoParams { payload_type: answer.codec.payload_type, local_ssrc: ssrc, clock: answer.codec.clock },
            answer: answer.sdp,
            created: now,
            paths: CheckedPaths::new(),
            leg: None,
            max_bitrate: DEFAULT_BITRATE,
            last_consent: now,
            out: Vec::new(),
            gone: false,
        })
    }

    /// The SDP answer to send back to the browser.
    pub fn answer(&self) -> &str {
        &self.answer
    }

    /// Ours in every check's USERNAME (`<ours>:<theirs>`): which call a
    /// check belongs to.
    pub fn local_ufrag(&self) -> &str {
        &self.ice.local_ufrag
    }

    /// Whether `from` passed a connectivity check of this call.
    pub fn knows(&self, from: SocketAddr) -> bool {
        self.paths.knows(from)
    }

    pub fn is_gone(&self) -> bool {
        self.gone
    }

    /// Takes one datagram from `from`, demultiplexed by its first byte
    /// (RFC 7983): STUN, DTLS, or SRTP/SRTCP.
    pub fn receive(&mut self, datagram: &[u8], from: SocketAddr, now: f64) -> Vec<Event> {
        let mut events = Vec::new();
        if self.gone {
            return events;
        }
        match datagram.first() {
            Some(0..=3) => {
                if let Some(check) = self.ice.answer(datagram, from) {
                    if !self.paths.accept(datagram, from, check.nominated, (now * 1000.0) as u64) {
                        return events;
                    }
                    self.out.push((check.response, from));
                    self.last_consent = now;
                }
            }
            Some(20..=63) if self.knows(from) => {
                let result = self.dtls.receive(datagram);
                self.flush_dtls(from);
                match result {
                    Ok(Some(keys)) => match self.keys(&keys) {
                        Ok(()) => events.push(Event::Connected),
                        Err(error) => self.end(format!("SRTP: {error}"), &mut events),
                    },
                    Ok(None) => {}
                    Err(e) => self.end(format!("DTLS: {e:?}"), &mut events),
                }
            }
            Some(128..=191) if self.knows(from) => {
                let mut media_events = Vec::new();
                self.with_media(|leg| leg.receive(datagram, now, &mut media_events));
                events.extend(peer_events(media_events));
            }
            _ => {}
        }
        events
    }

    /// Timers: a lost DTLS flight, holes given up, keyframe requests, the
    /// receiver report, and consent.
    pub fn poll(&mut self, now: f64) -> Vec<Event> {
        let mut events = Vec::new();
        if self.gone {
            return events;
        }
        if now - self.last_consent > CONSENT_TIMEOUT {
            self.end(format!("no connectivity check for {CONSENT_TIMEOUT} s"), &mut events);
            return events;
        }
        if self.leg.is_none() && now - self.created > CONNECT_DEADLINE {
            self.end(format!("not connected within {CONNECT_DEADLINE} s"), &mut events);
            return events;
        }
        if self.dtls.next_timeout().is_some_and(|left| left.is_zero()) {
            if let Err(e) = self.dtls.timeout() {
                self.end(format!("DTLS: {e:?}"), &mut events);
                return events;
            }
            if let Some(to) = self.paths.remote() {
                self.flush_dtls(to);
            }
        }
        let mut media_events = Vec::new();
        self.with_media(|leg| leg.poll(now, &mut media_events));
        events.extend(peer_events(media_events));
        events
    }

    /// When [`Peer::poll`] next has something to do.
    pub fn next_wake(&self, now: f64) -> f64 {
        let dtls = self.dtls.next_timeout().map(|left| now + left.as_secs_f64());
        let connect = self.leg.is_none().then_some(self.created + CONNECT_DEADLINE);
        let media = self.leg.as_ref().map(|leg| leg.next_wake(now));
        [media, Some(self.last_consent + CONSENT_TIMEOUT), dtls, connect]
            .into_iter()
            .flatten()
            .fold(f64::INFINITY, f64::min)
    }

    /// The datagrams to send, with where each goes.
    pub fn transmit(&mut self) -> Vec<(Vec<u8>, SocketAddr)> {
        std::mem::take(&mut self.out)
    }

    /// Asks the sender for a keyframe now (a PLI): where a decoder starts
    /// on a stream already under way.
    pub fn ask_keyframe(&mut self) {
        self.with_media(MediaLeg::ask_keyframe);
    }

    /// What REMB offers the sender, in bits per second.
    pub fn set_max_bitrate(&mut self, bps: u64) {
        self.max_bitrate = bps;
        if let Some(leg) = &mut self.leg {
            leg.set_max_bitrate(bps);
        }
    }

    /// Hangs up: a DTLS close_notify for [`Peer::transmit`].
    pub fn close(&mut self) {
        if self.gone {
            return;
        }
        self.dtls.close();
        if let Some(to) = self.paths.remote() {
            self.flush_dtls(to);
        }
        self.gone = true;
    }

    fn end(&mut self, why: String, events: &mut Vec<Event>) {
        self.gone = true;
        events.push(Event::Gone(why));
    }

    fn flush_dtls(&mut self, to: SocketAddr) {
        for datagram in self.dtls.transmit() {
            self.out.push((datagram, to));
        }
    }

    fn keys(&mut self, keys: &SrtpKeys) -> std::io::Result<()> {
        let mut leg = MediaLeg::new(keys, self.created)?;
        leg.set_video(Some(self.video));
        leg.set_max_bitrate(self.max_bitrate);
        self.leg = Some(leg);
        Ok(())
    }

    fn with_media(&mut self, step: impl FnOnce(&mut MediaLeg)) {
        let Some(leg) = &mut self.leg else { return };
        step(leg);
        let remote = self.paths.remote();
        while let Some(datagram) = leg.transmit() {
            if let Some(to) = remote {
                self.out.push((datagram, to));
            }
        }
    }
}

fn peer_events(events: Vec<MediaEvent>) -> impl Iterator<Item = Event> {
    events.into_iter().filter_map(|event| match event {
        MediaEvent::Picture { au, .. } => Some(Event::Picture(au)),
        // This peer negotiates one video stream it only receives.
        MediaEvent::Audio { .. } | MediaEvent::KeyframeRequested { .. } | MediaEvent::SendRateHint { .. } => None,
    })
}

#[cfg(test)]
mod tests {
    use crate::browser::{pictures, Browser, SSRC};
    use super::*;
    use crate::stun;

    /// RTCP packet types (and FMT) in a compound packet.
    fn kinds(compound: &[u8]) -> Vec<(u8, u8)> {
        let mut out = Vec::new();
        let mut at = 0;
        while at + 4 <= compound.len() {
            out.push((compound[at + 1], compound[at] & 0x1f));
            at += (u16::from_be_bytes([compound[at + 2], compound[at + 3]]) as usize + 1) * 4;
        }
        out
    }

    /// Checks and the handshake between `phone` and `peer` at `now`.
    fn connect(peer: &mut Peer, phone: &mut Browser, answer: &str, now: f64) -> bool {
        let check = phone.check(answer, true);
        peer.receive(&check, phone.addr, now);
        peer.transmit();
        let mut to_peer = phone.hello(answer);
        let mut connected = false;
        for _ in 0..10 {
            for d in std::mem::take(&mut to_peer) {
                connected |= peer.receive(&d, phone.addr, now).contains(&Event::Connected);
            }
            for (d, to) in peer.transmit() {
                assert_eq!(to, phone.addr, "DTLS goes back to the phone");
                to_peer.extend(phone.take(&d));
            }
            if connected && phone.connected() && to_peer.is_empty() {
                break;
            }
        }
        connected && phone.connected()
    }

    #[test]
    fn a_phone_call_becomes_pictures_and_feedback() {
        let cert = Certificate::generate().unwrap();
        let here: SocketAddr = "192.0.2.1:40000".parse().unwrap();
        let stranger: SocketAddr = "192.0.2.99:40000".parse().unwrap();
        let mut phone = Browser::new("192.0.2.20:50000");
        let mut peer = Peer::new(&phone.offer(), &cert, &[here], 0.0).unwrap();
        let answer = peer.answer().to_string();
        assert!(answer.contains("a=ice-lite") && answer.contains("192.0.2.1 40000"), "an ICE-lite answer with our candidate");

        // Nothing is heard from an address before it passes a check.
        for d in phone.hello(&answer) {
            assert!(peer.receive(&d, stranger, 0.0).is_empty());
        }
        let mut wrong = Browser::new("192.0.2.99:40000");
        let forged = wrong.check(&answer.replace(&peer.ice.local_pwd, "not+the+password+of+24ch"), true);
        peer.receive(&forged, stranger, 0.0);
        assert!(peer.transmit().is_empty() && !peer.knows(stranger), "an unchecked address and a forged check get nothing");

        // The check: answered to where it came from, signed with our password.
        let check = phone.check(&answer, true);
        peer.receive(&check, phone.addr, 0.01);
        let out = peer.transmit();
        assert_eq!(out.len(), 1, "one answer to one check");
        assert_eq!(out[0].1, phone.addr);
        assert!(stun::check_integrity(&out[0].0, peer.ice.local_pwd.as_bytes()), "the answer is signed");
        peer.receive(&check, phone.addr, 0.011);
        assert_eq!(peer.transmit().len(), 1, "a resent check is answered again");
        peer.receive(&check, stranger, 0.012);
        assert!(peer.transmit().is_empty() && !peer.knows(stranger), "the same check replayed from elsewhere gets nothing");
        assert_eq!(peer.paths.remote(), Some(phone.addr), "and moves nothing");

        // The handshake.
        assert!(connect(&mut peer, &mut phone, &answer, 0.02), "both ends have their keys");

        // A phone heard from many addresses keeps only the last few, and
        // the one we send to.
        for port in 0..10 {
            let elsewhere = SocketAddr::new(phone.addr.ip(), 51_000 + port);
            peer.receive(&phone.check(&answer, false), elsewhere, 0.03);
            assert!(peer.paths.addresses().len() <= MAX_CHECKED && peer.knows(phone.addr), "{} addresses heard", peer.paths.addresses().len());
        }
        peer.transmit();

        // Pictures, with the second P picture's packet lost once: a NACK at
        // once, the resent packet completes the pictures in order.
        let sent = pictures();
        let mut packets: Vec<Vec<u8>> = sent.iter().flat_map(|p| phone.video(p)).collect();
        let lost = packets.len() - 2;
        let resend = packets.remove(lost);
        let mut got = Vec::new();
        let mut now = 0.1;
        for p in &packets {
            now += 0.005;
            got.extend(peer.receive(p, phone.addr, now));
        }
        let feedback: Vec<Vec<u8>> = peer.transmit().iter().filter_map(|(d, _)| phone.feedback(d)).collect();
        assert_eq!(feedback.len(), 1, "one feedback packet, and no keyframe asked for: the stream began with one");
        assert_eq!(kinds(&feedback[0]), vec![(205, 1)], "a generic NACK");
        assert_eq!(u32::from_be_bytes(feedback[0][8..12].try_into().unwrap()), SSRC, "about the phone's stream");
        got.extend(peer.receive(&resend, phone.addr, now + 0.01));
        assert_eq!(got, sent.into_iter().map(Event::Picture).collect::<Vec<_>>(), "every picture, in order");

        // Each second: a receiver report with REMB.
        assert!(peer.next_wake(now) <= REPORT_EVERY + 1e-9, "the report is the next thing due");
        assert!(peer.poll(1.2).is_empty());
        let report: Vec<Vec<u8>> = peer.transmit().iter().filter_map(|(d, _)| phone.feedback(d)).collect();
        assert_eq!(report.len(), 1);
        assert_eq!(kinds(&report[0]), vec![(201, 1), (206, 15)], "RR then REMB");
        assert_eq!(report[0][12], 0, "no loss this interval: the NACKed packet came");

        // Hanging up ends the call, and so does silence.
        for d in phone.hang_up() {
            let events = peer.receive(&d, phone.addr, 1.3);
            assert!(matches!(events.as_slice(), [Event::Gone(_)]), "close_notify ends the call: {events:?}");
        }
        assert!(peer.is_gone());
        let mut quiet_phone = Browser::new("192.0.2.21:50000");
        let mut quiet = Peer::new(&quiet_phone.offer(), &cert, &[here], 0.0).unwrap();
        let quiet_answer = quiet.answer().to_string();
        assert!(connect(&mut quiet, &mut quiet_phone, &quiet_answer, 0.0));
        assert!(quiet.poll(CONSENT_TIMEOUT - 1.0).is_empty());
        assert!(matches!(quiet.poll(CONSENT_TIMEOUT + 1.0).as_slice(), [Event::Gone(_)]), "consent runs out");

        // Checks that never lead to a handshake: over at the deadline.
        let mut lurker = Browser::new("192.0.2.22:50000");
        let mut lurking = Peer::new(&lurker.offer(), &cert, &[here], 0.0).unwrap();
        let lurking_answer = lurking.answer().to_string();
        for t in [5.0, 10.0, 15.0] {
            lurking.receive(&lurker.check(&lurking_answer, true), lurker.addr, t);
            assert!(lurking.poll(t).is_empty());
        }
        assert!(lurking.next_wake(15.0) <= CONNECT_DEADLINE, "the deadline is a wake");
        assert!(matches!(lurking.poll(CONNECT_DEADLINE + 0.1).as_slice(), [Event::Gone(why)] if why.contains("not connected")), "no handshake, no call");

        // An offer we cannot take.
        let vp8_only = phone.offer().replace(" 96 102", " 96").replace("a=rtpmap:102 H264/90000", "");
        assert_eq!(Peer::new(&vp8_only, &cert, &[here], 0.0).err(), Some(PeerError::Sdp(sdp::SdpError::NoH264)));
    }
}
