//! In-process controlling ICE agent, pinned DTLS client and SCTP initiator for data-channel tests.

use crate::{
    data::{dtls_reason, Channel, DataEvent},
    dtls12::{Client, DtlsEvent},
    ice::CONNECT_MS,
    media::{AudioIn, AudioParams},
    media_client::MediaClient,
    rtp,
    sctp::{Sctp, SendError, SendPolicy},
    stun,
};
use makepad_network::tls::os_random;
use std::{collections::VecDeque, io, net::SocketAddr};

pub struct DataBrowser {
    username: String,
    pwd: String,
    fingerprint: [u8; 32],
    random: [u8; 8],
    home: Option<SocketAddr>,
    transaction: Option<[u8; 12]>,
    check_at: u64,
    connect_until: u64,
    dtls: Option<Client>,
    offer_srtp: bool,
    media: Option<MediaClient>,
    audio_out: VecDeque<Vec<u8>>,
    audio_in: VecDeque<AudioIn>,
    channel: Channel,
    now_ms: u64,
}

impl DataBrowser {
    pub fn new(home_ufrag: &str, home_pwd: &str, fingerprint: [u8; 32], now_ms: u64) -> io::Result<Self> {
        let mut random = [0; 16];
        os_random(&mut random)?;
        let ufrag = u64::from_be_bytes(random[..8].try_into().unwrap());
        Ok(Self {
            username: format!("{home_ufrag}:{ufrag:016x}"),
            pwd: home_pwd.into(),
            fingerprint,
            random: random[8..].try_into().unwrap(),
            home: None,
            transaction: None,
            check_at: now_ms,
            connect_until: now_ms.saturating_add(CONNECT_MS),
            dtls: None, offer_srtp: false, media: None, audio_out: VecDeque::new(), audio_in: VecDeque::new(),
            channel: Channel::default(), now_ms,
        })
    }

    pub fn with_srtp(home_ufrag: &str, home_pwd: &str, fingerprint: [u8; 32], now_ms: u64) -> io::Result<Self> {
        let mut browser = Self::new(home_ufrag, home_pwd, fingerprint, now_ms)?;
        browser.offer_srtp = true;
        Ok(browser)
    }

    pub fn send_audio(&mut self, params: AudioParams, timestamp: u32, marker: bool, payload: &[u8]) -> bool {
        if self.channel.closed { return false }
        let Some(media) = &mut self.media else { return false };
        let Ok(packet) = media.audio(params, timestamp, marker, payload) else { return false };
        self.audio_out.push_back(packet);
        true
    }

    pub fn poll_audio(&mut self) -> Option<AudioIn> {
        self.audio_in.pop_front()
    }

    pub fn connect(&mut self, to: SocketAddr, now_ms: u64) {
        if self.home.is_none() {
            self.home = Some(to);
            self.check_at = now_ms;
            self.connect_until = now_ms.saturating_add(CONNECT_MS);
        }
    }

    fn close(&mut self, why: &'static str) {
        self.channel.close(why);
        if let Some(dtls) = &mut self.dtls { dtls.close() }
    }

    pub fn receive(&mut self, from: SocketAddr, datagram: &[u8], now_ms: u64) {
        self.now_ms = now_ms;
        if self.channel.closed || self.home != Some(from) { return }
        if datagram.starts_with(&[1, 1]) {
            let Some(tx) = self.transaction else { return };
            if datagram.get(8..20) != Some(&tx[..])
                || !stun::check_integrity(datagram, self.pwd.as_bytes())
                || !stun::check_fingerprint(datagram)
            {
                return;
            }
            self.transaction = None;
            self.check_at = now_ms.saturating_add(5000);
            if self.dtls.is_none() {
                let start = if self.offer_srtp { Client::with_srtp } else { Client::new };
                match start(self.fingerprint, now_ms) {
                    Ok(client) => self.dtls = Some(client),
                    Err(_) => self.close("dtls: cannot start client"),
                }
                self.channel.pending_io = true;
            }
            return;
        }
        if matches!(datagram.first(), Some(128..=191)) {
            if let Some(media) = &mut self.media {
                if rtp::is_rtcp(datagram) {
                    media.feedback(datagram);
                } else if let Some(audio) = media.hear_audio(datagram) {
                    self.audio_in.push_back(audio);
                }
            }
            return;
        }
        let Some(dtls) = &mut self.dtls else { return };
        if matches!(datagram.first(), Some(20..=63)) {
            self.channel.pending_io = true;
            if let Err(why) = dtls.receive(datagram, now_ms) {
                self.close(dtls_reason(why));
                return;
            }
            if dtls.state() == DtlsEvent::Open && self.channel.sctp.is_none() {
                if let Some(keys) = dtls.srtp_keys() {
                    match MediaClient::new(&keys) {
                        Ok(media) => self.media = Some(media),
                        Err(_) => { self.close("SRTP: cannot start browser media"); return }
                    }
                }
                self.channel.start(Sctp::initiator_webrtc(5000, 5000, self.random, now_ms));
            }
            while let Some(record) = dtls.read() {
                self.channel.receive(&record, now_ms);
                if self.channel.closed {
                    dtls.close();
                    break;
                }
            }
        }
    }

    pub fn transmit(&mut self, now_ms: u64) -> Option<(SocketAddr, Vec<u8>)> {
        self.now_ms = now_ms;
        let to = self.home?;
        if !self.channel.closed {
            if !self.channel.open && now_ms >= self.connect_until {
                self.close("not open within 20 s");
            } else if now_ms >= self.check_at {
                // A retransmission keeps the transaction ID, so a delayed answer can still succeed.
                if self.transaction.is_none() {
                    let mut id = [0; 12];
                    if os_random(&mut id).is_err() {
                        self.close("ice: cannot start check");
                    } else {
                        self.transaction = Some(id);
                    }
                }
                if let Some(tx) = &self.transaction {
                    self.check_at = now_ms.saturating_add(if self.dtls.is_some() { 5000 } else { 50 });
                    return Some((to, stun::binding_request(tx, &self.username, &self.pwd, true)));
                }
            }
        }
        if !self.channel.closed {
            if let Some(audio) = self.audio_out.pop_front() { return Some((to, audio)) }
        }
        let Some(dtls) = &mut self.dtls else {
            self.channel.pending_io = false;
            return None;
        };
        if !self.channel.closed {
            if dtls.next_timeout().is_some_and(|t| now_ms >= t) {
                if let Err(why) = dtls.timeout(now_ms) { self.channel.close(dtls_reason(why)) }
            }
            if !self.channel.closed {
                self.channel.write_records(now_ms, |record| dtls.write(record));
            }
            if self.channel.closed { dtls.close() }
        }
        let packet = dtls.transmit();
        self.channel.pending_io = packet.is_some();
        packet.map(|bytes| (to, bytes))
    }

    pub fn send(&mut self, message: &[u8]) -> Result<(), SendError> { self.channel.send(message) }
    /// One message on a game stream, as the browser's negotiated `game-unrel`/`game-rel` sends it.
    pub fn send_stream(&mut self, stream: u16, policy: SendPolicy, bytes: &[u8]) -> Result<(), SendError> {
        self.channel.send_stream(stream, policy, bytes, self.now_ms)
    }
    pub fn poll(&mut self) -> Option<DataEvent> { self.channel.poll() }
    pub fn readable(&self) -> bool { self.channel.readable() }

    pub fn next_timeout(&self) -> Option<u64> {
        self.home?;
        if self.channel.closed { return self.channel.next_timeout() }
        if !self.audio_out.is_empty() { return Some(0) }
        [Some(self.check_at), (!self.channel.open).then_some(self.connect_until),
         self.channel.next_timeout(), self.dtls.as_ref().and_then(Client::next_timeout)].into_iter().flatten().min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        data::{DataPeer, GAME_REL_STREAM, GAME_UNREL_POLICY, GAME_UNREL_STREAM},
        dtls12::{ServerIdentity, MTU},
        ice::CONSENT_MS,
    };
    use std::collections::VecDeque;

    fn endpoints(id: &ServerIdentity, home: SocketAddr) -> (DataBrowser, DataPeer) {
        let mut phone = DataBrowser::new("home", "test-ice-pwd", id.fingerprint(), 0).unwrap();
        phone.connect(home, 0);
        (phone, DataPeer::new("home", "test-ice-pwd", id, 0).unwrap())
    }

    fn exchange(phone: &mut DataBrowser, peer: &mut DataPeer, home: SocketAddr, client: SocketAddr, now: u64) {
        while let Some((to, bytes)) = phone.transmit(now) {
            assert!(bytes.len() <= MTU && to == home);
            peer.receive(client, &bytes, now);
        }
        while let Some((to, bytes)) = peer.transmit(now) {
            assert!(bytes.len() <= MTU && to == client);
            phone.receive(home, &bytes, now);
        }
    }

    const HOME_AUDIO: AudioParams = AudioParams { payload_type: 111, local_ssrc: 34 };
    const PHONE_AUDIO: AudioParams = AudioParams { payload_type: 111, local_ssrc: 56 };

    struct Link {
        phone: DataBrowser,
        peer: DataPeer,
        home: SocketAddr,
        client: SocketAddr,
    }

    impl Link {
        fn open(srtp: bool) -> Self {
            let id = ServerIdentity::generate().unwrap();
            let home = SocketAddr::from(([192, 0, 2, 1], 7000));
            let client = SocketAddr::from(([192, 0, 2, 2], 8000));
            let start = if srtp { DataBrowser::with_srtp } else { DataBrowser::new };
            let mut phone = start("home", "test-ice-pwd", id.fingerprint(), 0).unwrap();
            phone.connect(home, 0);
            let mut peer = DataPeer::new("home", "test-ice-pwd", &id, 0).unwrap();
            assert_eq!(peer.can_audio(), Err(crate::media::AudioRefusal::NotOpen));
            for _ in 0..20 {
                exchange(&mut phone, &mut peer, home, client, 0);
                if phone.channel.open { break }
            }
            assert_eq!(peer.poll(), Some(DataEvent::Open));
            assert_eq!(phone.poll(), Some(DataEvent::Open));
            exchange(&mut phone, &mut peer, home, client, 0);
            Self { phone, peer, home, client }
        }

        fn exchange(&mut self, now: u64) {
            exchange(&mut self.phone, &mut self.peer, self.home, self.client, now);
        }
    }

    #[test]
    fn audio_round_trips() {
        let mut link = Link::open(true);
        link.peer.open_audio(HOME_AUDIO, None).unwrap();
        let mut previous: Option<[u16; 2]> = None;
        for n in 0..500u32 {
            let timestamp = u32::MAX.wrapping_sub(480).wrapping_add(n * 960);
            let payload = n.to_le_bytes();
            let mark = n % 19 == 0;
            assert!(link.phone.send_audio(PHONE_AUDIO, timestamp, mark, &payload));
            assert!(link.peer.send_audio(timestamp, !mark, &payload));
            link.exchange(u64::from(n) * 20);
            let incoming = link.peer.poll_audio().unwrap();
            let outgoing = link.phone.poll_audio().unwrap();
            for (i, audio) in [&incoming, &outgoing].into_iter().enumerate() {
                assert_eq!((audio.timestamp, audio.marker, audio.payload.as_slice()),
                           (timestamp, if i == 0 { mark } else { !mark }, &payload[..]));
                if let Some(prev) = previous { assert_eq!(audio.seq, prev[i].wrapping_add(1)); }
            }
            previous = Some([incoming.seq, outgoing.seq]);
        }
        assert_eq!((link.peer.audio_stats().sent, link.peer.audio_stats().received), (500, 500));
        for n in 0..68 { assert!(link.phone.send_audio(PHONE_AUDIO, n, false, &[1])); }
        link.exchange(10_000);
        assert_eq!(link.peer.audio_stats().receive_dropped, 4);
        for n in 4..68 { assert_eq!(link.peer.poll_audio().unwrap().timestamp, n); }
        assert!(link.peer.poll_audio().is_none());
        link.peer.close_audio();
        assert!(!link.peer.send_audio(0, true, &[2]));
        link.peer.open_audio(HOME_AUDIO, None).unwrap();
        assert!(link.peer.send_audio(100, false, &[3]));
        link.exchange(10_020);
        assert_eq!(link.phone.poll_audio().unwrap().seq, previous.unwrap()[1].wrapping_add(1));
    }

    #[test]
    fn rtp_before_open_audio_is_dropped_and_counted() {
        let mut link = Link::open(true);
        assert!(link.phone.send_audio(PHONE_AUDIO, 123, false, &[1]));
        let (_, packet) = link.phone.transmit(1).unwrap();
        let stranger = SocketAddr::from(([192, 0, 2, 3], 8000));
        let before = link.peer.dropped();
        link.peer.receive(stranger, &packet, 1);
        assert_eq!((link.peer.dropped(), link.peer.audio_stats().not_open), (before + 1, 0));
        link.peer.receive(link.client, &packet, 1);
        assert_eq!(link.peer.audio_stats().not_open, 1);
        assert!(link.peer.poll_audio().is_none() && link.peer.transmit(1).is_none());
        link.peer.open_audio(HOME_AUDIO, None).unwrap();
        link.peer.receive(stranger, &packet, 1);
        assert!(link.peer.poll_audio().is_none() && link.peer.transmit(1).is_none());
        link.peer.receive(link.client, &packet, 1);
        assert_eq!(link.peer.poll_audio().unwrap().timestamp, 123, "only checked, open media consumed replay state");
        // A new nomination with audio already queued determines its destination at transmit.
        assert!(link.peer.send_audio(321, false, &[3]));
        let check = stun::binding_request(&[9; 12], &link.phone.username, &link.phone.pwd, true);
        link.peer.receive(stranger, &check, 1);
        let (to, answer) = link.peer.transmit(1).unwrap();
        assert_eq!((to, &answer[..2]), (stranger, &[1, 1][..]), "ICE answers first");
        let (to, media) = link.peer.transmit(1).unwrap();
        assert!(to == stranger && media[0] & 0xc0 == 0x80);
        link.peer.close_audio();
        link.peer.receive(link.client, &packet, 1);
        assert_eq!(link.peer.audio_stats().not_open, 2);
    }

    #[test]
    fn a_session_without_srtp_refuses_audio() {
        let mut link = Link::open(false);
        assert_eq!(link.peer.can_audio(), Err(crate::media::AudioRefusal::NoSrtp));
        assert_eq!(link.peer.open_audio(HOME_AUDIO, None), Err(crate::media::AudioRefusal::NoSrtp));
        let before = link.peer.dropped();
        link.peer.receive(link.client, &[0x80; 40], 0);
        assert_eq!((link.peer.dropped(), link.peer.audio_stats().not_open), (before + 1, 0));
    }

    #[test]
    fn a_peer_with_no_call_wakes_as_before() {
        let mut plain = Link::open(false);
        let mut media = Link::open(true);
        assert_eq!(media.peer.can_audio(), Ok(()));
        for tick in 0..=100 {
            let now = tick * 100;
            plain.exchange(now);
            media.exchange(now);
            assert_eq!(media.peer.next_timeout(), plain.peer.next_timeout(), "deadline at {now} ms");
        }
    }

    #[test]
    fn a_bad_srtp_packet_never_touches_chat() {
        let mut link = Link::open(true);
        link.peer.open_audio(HOME_AUDIO, None).unwrap();
        let mut rng = makepad_fuzz::Rng::new(1735);
        let mut echoed = 0;
        for n in 0..16u8 {
            let bytes = vec![n; 16 * 1024];
            link.phone.send(&bytes).unwrap();
            for _ in 0..100 {
                link.exchange(1);
                if let Some(event) = link.peer.poll() {
                    let DataEvent::Message(message) = event else { panic!("{event:?}") };
                    assert_eq!(message, bytes);
                    link.peer.send(&message).unwrap();
                }
                if let Some(event) = link.phone.poll() {
                    assert_eq!(event, DataEvent::Message(bytes.clone()));
                    echoed += 1;
                    break;
                }
            }
            link.exchange(1);
            for _ in 0..(62 + usize::from(n < 8)) {
                let mut garbage: Vec<_> = (0..1 + rng.below(256)).map(|_| rng.byte()).collect();
                garbage[0] = 0x80 | (garbage[0] & 63);
                let deadline = link.peer.next_timeout();
                let dropped = link.peer.dropped();
                link.peer.receive(link.client, &garbage, 1);
                assert_eq!(link.peer.next_timeout(), deadline);
                assert_eq!(link.peer.dropped(), dropped, "no transport drop");
                assert!(link.peer.poll().is_none() && link.peer.poll_audio().is_none());
                assert!(link.peer.transmit(1).is_none(), "no media-triggered reply");
            }
        }
        assert_eq!((echoed, link.peer.audio_stats().bad_auth), (16, 1000));
        assert!(!link.peer.is_closed() && link.peer.can_audio().is_ok());
    }

    // Unread messages keep their bytes charged to the SCTP receive window (A26): the phone is slowed
    // by the window, nothing is dropped, and a queued message is not a timer.
    #[test]
    fn data_unread_messages_hold_the_window() {
        const MESSAGE: usize = 65_536; // sixteen messages fill the receive window
        const WINDOW: usize = 1 << 20; // the SCTP receive window
        let mut link = Link::open(false);
        let dropped = link.peer.dropped();
        let note = |n: u32| { let mut m = vec![0u8; MESSAGE]; m[..4].copy_from_slice(&n.to_le_bytes()); m };
        // A delayed SACK frees the phone's buffer within 200 ms, so the pump steps by 200 ms. It stays
        // well inside the phone's RTO: a zero-window probe the home refuses would count in `dropped()`.
        let mut now = 1;
        let mut sent = 0u32;
        for step in 0..5 {
            if step > 0 { now += 200 }
            for _ in 0..300 {
                while link.phone.send(&note(sent)).is_ok() { sent += 1; }
                link.exchange(now);
            }
        }
        assert!(sent as usize > WINDOW / MESSAGE, "the phone has more than one window to send");
        assert!(link.peer.readable(), "(1) received messages wait to be polled");
        let later = link.peer.next_timeout();
        assert!(later.is_some_and(|at| at > now), "(2) a waiting message is not a timer: {later:?}");
        for _ in 0..3 {
            assert!(link.peer.transmit(now).is_none());
            assert_eq!(link.peer.next_timeout(), later, "(2) still not a timer after transmit");
        }
        // The real case: a hold longer than the phone's timer. The phone's retransmissions meet the shut
        // window and are refused; that is flow control, counted in `no_room()`, never in `dropped()`.
        let no_room = link.peer.no_room();
        for _ in 0..4 {
            now += 1500;
            for _ in 0..3 { link.exchange(now); }
        }
        assert!(link.peer.no_room() > no_room, "(5) refusals for lack of room are counted apart");
        assert_eq!(link.peer.dropped(), dropped, "(5) a long hold is not loss");
        assert!(!link.peer.is_closed(), "(5) the association stays open");
        let mut next = 0u32;
        let mut take = |link: &mut Link| {
            let mut taken = 0;
            while let Some(event) = link.peer.poll() {
                let DataEvent::Message(bytes) = event else { panic!("{event:?}") };
                assert_eq!(bytes, note(next), "message {next} in order");
                next += 1;
                taken += 1;
            }
            taken
        };
        assert_eq!(take(&mut link), WINDOW / MESSAGE, "(3) the unread window holds exactly 16 messages");
        let mut taken = WINDOW / MESSAGE;
        for _ in 0..100 {
            if taken == sent as usize { break }
            link.exchange(now);
            taken += take(&mut link);
        }
        assert_eq!(taken, sent as usize, "(4) every message arrives, in order");
        assert_eq!(link.peer.dropped(), dropped, "(4) the window refused nothing the peer counted");
    }

    #[test]
    fn chat_and_audio_share_the_path() {
        let mut link = Link::open(true);
        link.peer.open_audio(HOME_AUDIO, None).unwrap();
        for n in 0..64u8 { link.phone.send(&vec![n; 16 * 1024]).unwrap(); }
        let mut echoed = 0;
        let mut voice = 0;
        let mut received = 0;
        // One DTLS datagram per direction per tick keeps a real SCTP backlog.
        for now in 1..5000 {
            let due = now % 20 == 0;
            let tag = (now / 20) as u8;
            if due {
                assert!(link.phone.send_audio(PHONE_AUDIO, now as u32 * 48, false, &[tag]));
                assert!(link.peer.send_audio(now as u32 * 48, true, &[tag]));
                voice += 1;
            }
            if let Some((_, packet)) = link.phone.transmit(now) {
                if due { assert!(matches!(packet[0], 128..=191), "uplink audio goes first"); }
                link.peer.receive(link.client, &packet, now);
            }
            if let Some((_, packet)) = link.peer.transmit(now) {
                if due { assert!(matches!(packet[0], 128..=191), "downlink audio goes first"); }
                link.phone.receive(link.home, &packet, now);
            }
            if due {
                assert_eq!(link.peer.poll_audio().unwrap().payload, [tag]);
                assert_eq!(link.phone.poll_audio().unwrap().payload, [tag]);
            }
            if let Some(event) = link.peer.poll() {
                let DataEvent::Message(bytes) = event else { panic!("{event:?}") };
                assert_eq!(bytes, vec![received; 16 * 1024]);
                received += 1;
                link.peer.send(&bytes).unwrap();
            }
            if let Some(event) = link.phone.poll() {
                assert_eq!(event, DataEvent::Message(vec![echoed; 16 * 1024]));
                echoed += 1;
                if echoed == 64 { break }
            }
        }
        assert_eq!((received, echoed), (64, 64), "1 MiB in each direction");
        assert!(voice > 40, "sustained 50 packets/s alongside chat");
        assert_eq!((link.peer.audio_stats().sent, link.peer.audio_stats().received), (voice, voice));
    }

    #[test]
    fn authenticated_dtls_traffic_refreshes_consent_without_ice_checks() {
        let mut link = Link::open(false);
        link.peer.pin_ip(link.client.ip());
        link.phone.check_at = u64::MAX; // No more ICE checks after the initial nomination.
        let last = 3 * CONSENT_MS;
        for now in (15_000..=last).step_by(15_000) {
            let message = now.to_be_bytes();
            link.phone.send(&message).unwrap();
            link.exchange(now);
            assert!(!link.peer.is_closed(), "peer closed at {now} ms");
            assert_eq!(link.peer.poll(), Some(DataEvent::Message(message.to_vec())), "delivery at {now} ms");
            if now < last {
                link.exchange(now + 200); // Deliver the delayed SCTP ACK before the next send.
            }
        }

        link.peer.transmit(last + CONSENT_MS + 1);
        assert_eq!(link.peer.poll(), Some(DataEvent::Closed("no ICE check for 30 s")));
    }

    #[test]
    fn unauthenticated_or_replayed_dtls_does_not_refresh_consent() {
        let mut link = Link::open(false);
        link.peer.pin_ip(link.client.ip());
        link.phone.send(b"once").unwrap();
        let (_, mut record) = link.phone.transmit(0).unwrap();
        link.peer.receive(link.client, &record, 0);
        assert_eq!(link.peer.poll(), Some(DataEvent::Message(b"once".to_vec())));

        let dropped = link.peer.dropped();
        link.peer.receive(link.client, &record, 20_000);
        // Change one bit of the authenticated sequence number so this copy reaches the tag check.
        record[9] ^= 1;
        link.peer.receive(link.client, &record, 20_000);
        assert_eq!(link.peer.dropped(), dropped + 2);

        link.peer.transmit(CONSENT_MS + 1);
        assert_eq!(link.peer.poll(), Some(DataEvent::Closed("no ICE check for 30 s")));
    }

    #[test]
    fn data_peer_session() {
        let id = ServerIdentity::generate().unwrap();
        let home = SocketAddr::from(([192, 0, 2, 1], 7000));
        let client = SocketAddr::from(([192, 0, 2, 2], 8000));
        let (mut phone, mut peer) = endpoints(&id, home);
        assert_eq!(phone.send(b""), Err(SendError::Closed));
        assert_eq!(peer.send(b""), Err(SendError::Closed));
        let (_, check) = phone.transmit(0).unwrap();
        assert_eq!(phone.next_timeout(), Some(50));
        assert_eq!(phone.transmit(49), None);
        assert_eq!(phone.transmit(50), Some((home, check.clone())), "only retransmit ICE before a success");
        peer.receive(client, &check, 50);
        assert!(peer.transmit(50).is_some());
        assert!(peer.transmit(CONNECT_MS - 1).is_none());
        assert_eq!(peer.next_timeout(), Some(CONNECT_MS));
        assert!(peer.transmit(CONNECT_MS).is_none());
        assert_eq!(peer.poll(), Some(DataEvent::Closed("not open within 20 s")));
        peer.receive(client, &check, CONNECT_MS + 1);
        assert!(peer.is_closed() && peer.transmit(CONNECT_MS + 1).is_none());
        assert_eq!(peer.send(b""), Err(SendError::Closed));
        assert_eq!(peer.next_timeout(), None);

        let (mut phone, mut peer) = endpoints(&id, home);
        let mut now = 0;
        fn open(phone: &mut DataBrowser, peer: &mut DataPeer, home: SocketAddr, client: SocketAddr, now: &mut u64) {
            while !phone.channel.open {
                assert!(*now < 1000, "ICE, pinned DTLS and SCTP open");
                exchange(phone, peer, home, client, *now);
                *now += 1;
            }
            assert_eq!(peer.poll(), Some(DataEvent::Open));
            assert_eq!(phone.poll(), Some(DataEvent::Open));
        }
        open(&mut phone, &mut peer, home, client, &mut now);

        // Only binary messages of stream zero and the game streams reach the data API; text, DCEP
        // and other streams are counted and dropped. An empty binary message is valid. The game
        // streams go first.
        let before = peer.dropped();
        let sctp = phone.channel.sctp.as_mut().unwrap();
        sctp.send(0, false, b"text").unwrap();
        sctp.send(3, true, b"other stream").unwrap();
        sctp.send(GAME_REL_STREAM, false, b"game text").unwrap();
        sctp.send_dcep(4, &[3, 0, 0, 0], now).unwrap();
        phone.send(&[]).unwrap();
        phone.send_stream(GAME_UNREL_STREAM, GAME_UNREL_POLICY, &[]).unwrap();
        let mut got = Vec::new();
        while got.len() < 2 {
            assert!(now < 1000);
            exchange(&mut phone, &mut peer, home, client, now);
            now += 1;
            while let Some(event) = peer.poll() { got.push(event) }
        }
        assert_eq!(got, [DataEvent::StreamMessage { stream: GAME_UNREL_STREAM, bytes: vec![] }, DataEvent::Message(vec![])]);
        assert_eq!(peer.dropped(), before + 4, "text, DCEP and the other stream were counted");
        assert_eq!(peer.poll(), None);

        const COUNT: usize = 64;
        const SIZE: usize = 16 * 1024;
        let mut sent = 0;
        let mut echoed = 0;
        let mut pending = VecDeque::new();
        while echoed < COUNT {
            assert!(now < CONNECT_MS, "echo delivered {echoed} of {COUNT}");
            while sent < COUNT {
                match phone.send(&vec![sent as u8; SIZE]) {
                    Ok(()) => sent += 1,
                    Err(SendError::Full) => break,
                    other => panic!("send: {other:?}"),
                }
            }
            while let Some(bytes) = pending.front() {
                match peer.send(Vec::as_slice(bytes)) {
                    Ok(()) => { pending.pop_front(); }
                    Err(SendError::Full) => break,
                    other => panic!("echo: {other:?}"),
                }
            }
            exchange(&mut phone, &mut peer, home, client, now);
            while let Some(event) = peer.poll() {
                let DataEvent::Message(bytes) = event else { panic!("home: {event:?}") };
                pending.push_back(bytes);
            }
            while let Some(event) = phone.poll() {
                let DataEvent::Message(bytes) = event else { panic!("browser: {event:?}") };
                assert!(bytes.len() == SIZE && bytes.iter().all(|&b| b == echoed as u8), "ordered echo {echoed}");
                echoed += 1;
            }
            now += 1;
        }
        let check = phone.transmit(now + 5000).unwrap().1;
        assert!(stun::binding_username(&check).is_some());
        peer.receive(client, &check, now + 5000);
        let deadline = now + 5000 + CONSENT_MS;
        while peer.transmit(deadline - 1).is_some() {}
        assert!(!peer.is_closed());
        let (to, alert) = peer.transmit(deadline).expect("close_notify on consent expiry");
        assert_eq!((to, alert[0]), (client, 21));
        assert_eq!(peer.poll(), Some(DataEvent::Closed("no ICE check for 30 s")));
        assert_eq!(peer.transmit(deadline), None, "close_notify goes out once");
        assert_eq!(peer.send(b"late"), Err(SendError::Closed));
        assert_eq!(peer.next_timeout(), None);
        let (mut phone, mut peer) = endpoints(&id, home);
        now = 0;
        open(&mut phone, &mut peer, home, client, &mut now);
        phone.close("dtls: closed here");
        exchange(&mut phone, &mut peer, home, client, now);
        assert_eq!(peer.poll(), Some(DataEvent::Closed("dtls: peer closed")));
    }
}
