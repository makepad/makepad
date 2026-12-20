//! Offer/answer rules, ICE gathering and restarts, TURN relaying and data channel life cycles of
//! `RtcPeerConnection`, over loopback UDP.

mod common;

use makepad_web_rtc::{
    rtp_capabilities, yuv, BundlePolicy, DataChannelId, DataChannelInit, DataChannelPayload, DataChannelState, DtlsFailure, DtlsTransportState,
    IceCandidateInit, IceConnectionState, IceGatheringState, IceServerConfig, IceTransportPolicy, LiveAudioTrackSource,
    LiveVideoTrackSource, MediaStreamTrack, OfferOptions, Operation, OperationResult, PeerConnectionState, RtcCertificate, RtcConfiguration,
    RtcError, RtcEvent, RtcPeerConnection, RtcStatEntry, RtcStats, RtpCodecCapability, RtpEncoding, RtpTransceiver, SctpTransportState, SdpType, SessionDescription,
    SignalingState, StatsSelector, StatsValue, TrackKind, TrackReadyState, TransceiverDirection, TransceiverInit,
};
use makepad_web_types::rtc::{CapturedAudioChunk, IcePrivacyPolicy, RtcPolicyConfig};
use std::{
    net::{SocketAddr, UdpSocket},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use SignalingState::*;

const ORIGIN: &str = "http://localhost:8080";

fn peer_with(config: RtcConfiguration) -> RtcPeerConnection {
    RtcPeerConnection::new(ORIGIN, config, RtcPolicyConfig::for_loopback_tests(), true).unwrap()
}

fn peer() -> RtcPeerConnection { peer_with(RtcConfiguration::default()) }

fn desc(sdp_type: SdpType, sdp: &str) -> SessionDescription { SessionDescription { sdp_type, sdp: sdp.into() } }
fn rollback() -> SessionDescription { desc(SdpType::Rollback, "") }

fn mic() -> Arc<MediaStreamTrack> {
    Arc::new(MediaStreamTrack::new_audio("mic".into(), LiveAudioTrackSource::new_remote(48_000, 1)))
}

fn cam() -> Arc<MediaStreamTrack> {
    Arc::new(MediaStreamTrack::new_video("cam".into(), LiveVideoTrackSource::new_remote(16, 16, 30)))
}

/// Gives a camera of `cam` its next picture.
fn film(track: &MediaStreamTrack, n: u32) {
    let nv12 = yuv::synthetic_nv12(64, 48, n).unwrap();
    track.video_source().unwrap().push_frame(yuv::make_cpu_nv12_surface(n.into(), 0, 64, 48, nv12, None));
}

/// What `stats` says of the one `kind` object there is.
fn number(stats: &[RtcStats], kind: &str, member: &str) -> Option<f64> {
    match stats.iter().find(|s| s.kind == kind)?.get(member)? {
        StatsValue::Number(n) => Some(*n),
        other => panic!("{member}: {other:?}"),
    }
}

fn count(events: &[RtcEvent], f: impl Fn(&RtcEvent) -> bool) -> usize { events.iter().filter(|e| f(e)).count() }
fn candidate_event(c: &Option<IceCandidateInit>) -> &'static str {
    match c { Some(c) if c.candidate.is_empty() => "last", Some(_) => "candidate", None => "end" }
}

fn asks_negotiation(pc: &mut RtcPeerConnection) -> bool { count(&pc.poll_events(), |e| matches!(e, RtcEvent::NegotiationNeeded)) == 1 }

/// The value of the first `prefix` line.
fn value<'a>(sdp: &'a str, prefix: &str) -> &'a str {
    sdp.lines().find_map(|l| l.strip_prefix(prefix)).unwrap_or_else(|| panic!("no {prefix} in\n{sdp}"))
}

/// Moves the events of one side to its log, and its candidates to the other side.
fn carry(from: &mut RtcPeerConnection, to: &mut RtcPeerConnection, log: &mut Vec<RtcEvent>) {
    for ev in from.poll_events() {
        if let RtcEvent::IceCandidate(c) = &ev {
            let end = IceCandidateInit { candidate: String::new(), sdp_mid: None, sdp_mline_index: None, username_fragment: None };
            to.add_ice_candidate(c.clone().unwrap_or(end)).unwrap();
        }
        log.push(ev);
    }
}

/// Two connections, the events of both, and the signalling between them.
struct Pair { a: RtcPeerConnection, b: RtcPeerConnection, ev_a: Vec<RtcEvent>, ev_b: Vec<RtcEvent> }

impl Pair {
    fn new(a: RtcPeerConnection, b: RtcPeerConnection) -> Self { Self { a, b, ev_a: Vec::new(), ev_b: Vec::new() } }

    fn negotiate(&mut self) { exchange(&mut self.a, &mut self.b); }

    fn pump(&mut self) {
        carry(&mut self.a, &mut self.b, &mut self.ev_a);
        carry(&mut self.b, &mut self.a, &mut self.ev_b);
    }

    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.pump();
            if done(self) { return; }
            assert!(Instant::now() < deadline, "timed out: {what}; a {:?} {:?}, b {:?} {:?}", self.a.ice_connection_state(),
                self.a.connection_state(), self.b.ice_connection_state(), self.b.connection_state());
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// A connected pair with a channel that `a` opened.
    fn with_channel(a: RtcPeerConnection, b: RtcPeerConnection) -> (Self, DataChannelId, DataChannelId) {
        let mut pair = Self::new(a, b);
        let id = pair.a.create_data_channel("chat", DataChannelInit::default()).unwrap();
        pair.negotiate();
        pair.until("the channel opens", |p| p.a.data_channel_state(id) == Some(DataChannelState::Open) && p.remote_channel("chat").is_some());
        let remote = pair.remote_channel("chat").unwrap();
        (pair, id, remote)
    }

    fn remote_channel(&self, name: &str) -> Option<DataChannelId> {
        self.ev_b.iter().find_map(|e| match e {
            RtcEvent::DataChannelOpened { id, label, .. } if label == name => Some(*id),
            _ => None,
        })
    }
}

fn exchange(a: &mut RtcPeerConnection, b: &mut RtcPeerConnection) {
    let offer = a.create_offer().unwrap();
    a.set_local_description(offer.clone()).unwrap();
    b.set_remote_description(offer).unwrap();
    let answer = b.create_answer().unwrap();
    b.set_local_description(answer.clone()).unwrap();
    a.set_remote_description(answer).unwrap();
}

fn messages(events: &[RtcEvent], channel: DataChannelId) -> Vec<DataChannelPayload> {
    events.iter().filter_map(|e| match e {
        RtcEvent::DataChannelMessage { id, payload } if *id == channel => Some(payload.clone()),
        _ => None,
    }).collect()
}

fn states(events: &[RtcEvent], channel: DataChannelId) -> Vec<DataChannelState> {
    events.iter().filter_map(|e| match e {
        RtcEvent::DataChannelState { id, state } if *id == channel => Some(*state),
        _ => None,
    }).collect()
}

// ----- Descriptions -----

#[test]
fn offer_is_laid_out_the_way_browsers_write_it() {
    let mut pc = peer();
    pc.create_data_channel("first", DataChannelInit::default()).unwrap();
    pc.add_track(mic(), vec!["stream".into()]).unwrap();
    pc.add_transceiver(TrackKind::Video, TransceiverDirection::RecvOnly).unwrap();
    let sdp = pc.create_offer().unwrap().sdp;
    assert!(sdp.ends_with("\r\n") && sdp.matches('\n').count() == sdp.matches("\r\n").count());
    let (ufrag, pwd) = (value(&sdp, "a=ice-ufrag:"), value(&sdp, "a=ice-pwd:"));
    assert_eq!((ufrag.len(), pwd.len()), (4, 24));
    let fingerprint = value(&sdp, "a=fingerprint:sha-256 ");
    assert!(fingerprint.len() == 95 && fingerprint.split(':').all(|h| h.len() == 2 && !h.contains(|c: char| c.is_ascii_lowercase())));
    let (_, track) = value(&sdp, "a=msid:").split_once(' ').unwrap();
    let uuid: Vec<usize> = track.split('-').map(str::len).collect();
    assert_eq!(uuid, [8, 4, 4, 4, 12]);
    let (ssrc, cname) = value(&sdp, "a=ssrc:").split_once(" cname:").unwrap();
    assert_eq!(cname.len(), 16);
    let origin = value(&sdp, "o=- ");
    assert!(origin.ends_with(" 2 IN IP4 127.0.0.1"));

    let transport = format!("a=ice-ufrag:{ufrag}|a=ice-pwd:{pwd}|a=ice-options:trickle|a=fingerprint:sha-256 {fingerprint}|a=setup:actpass");
    let h264 = |pt: u8, rtx: u8, profile: &str| format!("a=rtpmap:{pt} H264/90000|a=rtcp-fb:{pt} goog-remb|a=rtcp-fb:{pt} ccm fir|a=rtcp-fb:{pt} nack|a=rtcp-fb:{pt} nack pli|\
        a=fmtp:{pt} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile}|a=rtpmap:{rtx} rtx/90000|a=fmtp:{rtx} apt={pt}");
    let expected = format!("v=0|o=- {origin}|s=-|t=0 0|a=group:BUNDLE 0 1 2|a=extmap-allow-mixed|a=msid-semantic: WMS stream|\
        m=audio 9 UDP/TLS/RTP/SAVPF 111 0 8 110 126|c=IN IP4 0.0.0.0|a=rtcp:9 IN IP4 0.0.0.0|{transport}|a=mid:0|\
        a=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level|a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid|a=sendrecv|a=msid:stream {track}|a=rtcp-mux|a=rtcp-rsize|\
        a=rtpmap:111 opus/48000/2|a=fmtp:111 minptime=10;useinbandfec=1|a=rtpmap:0 PCMU/8000|a=rtpmap:8 PCMA/8000|\
        a=rtpmap:110 telephone-event/48000|a=rtpmap:126 telephone-event/8000|a=ssrc:{ssrc} cname:{cname}|a=ssrc:{ssrc} msid:stream {track}|\
        m=video 9 UDP/TLS/RTP/SAVPF 103 104 109 114 117 118 119 120|c=IN IP4 0.0.0.0|a=rtcp:9 IN IP4 0.0.0.0|{transport}|a=mid:1|\
        a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid|a=extmap:10 urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id|\
        a=extmap:11 urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id|a=recvonly|a=rtcp-mux|a=rtcp-rsize|{}|{}|{}|{}|\
        m=application 9 UDP/DTLS/SCTP webrtc-datachannel|c=IN IP4 0.0.0.0|{transport}|a=mid:2|a=sctp-port:5000|a=max-message-size:262144",
        h264(103, 104, "420033"), h264(109, 114, "42e033"), h264(117, 118, "4d0033"), h264(119, 120, "640033"));
    assert_eq!(sdp.lines().collect::<Vec<_>>(), expected.split('|').collect::<Vec<_>>());

    // Nothing in it names this engine or counts its objects across connections.
    assert!(!sdp.to_ascii_lowercase().contains("makepad") && !sdp.contains("track-"));
}

#[test]
fn creating_an_offer_changes_nothing_until_it_is_applied() {
    let mut pc = peer();
    pc.add_track(mic(), vec![]).unwrap();
    let first = pc.create_offer().unwrap();
    assert_eq!((pc.transceivers()[0].mid.as_deref(), pc.signaling_state()), (None, Stable));
    let second = pc.create_offer().unwrap();
    assert_eq!(value(&first.sdp, "a=mid:"), value(&second.sdp, "a=mid:"));
    assert_eq!(value(&first.sdp, "a=ice-ufrag:"), value(&second.sdp, "a=ice-ufrag:"));
    pc.set_local_description(second.clone()).unwrap();
    assert_eq!(pc.transceivers()[0].mid.as_deref(), Some("0"));
    assert_eq!(pc.pending_local_description().map(|d| d.sdp_type), Some(SdpType::Offer));
    assert!(pc.current_local_description().is_none());

    // One more track makes a new offer, which the older one can no longer stand in for.
    pc.add_track(cam(), vec![]).unwrap();
    let third = pc.create_offer().unwrap();
    assert!(matches!(pc.set_local_description(second), Err(RtcError::InvalidModificationError(_))));
    let mut foreign = peer();
    foreign.add_track(mic(), vec![]).unwrap();
    foreign.add_track(cam(), vec![]).unwrap();
    assert!(matches!(pc.set_local_description(foreign.create_offer().unwrap()), Err(RtcError::InvalidModificationError(_))));
    pc.set_local_description(third).unwrap();
}

#[test]
fn signaling_state_allows_exactly_the_w3c_transitions() {
    use SdpType::*;
    // A remote side to make real offers and answers with.
    let reach = |state: SignalingState| {
        let (mut pc, mut other) = (peer(), peer());
        for p in [&mut pc, &mut other] { p.create_data_channel("d", DataChannelInit::default()).unwrap(); }
        let remote = other.create_offer().unwrap();
        match state {
            Stable | Closed => (),
            HaveLocalOffer | HaveRemotePranswer => {
                let offer = pc.create_offer().unwrap();
                pc.set_local_description(offer.clone()).unwrap();
                other.set_remote_description(offer).unwrap();
                if state == HaveRemotePranswer {
                    pc.set_remote_description(desc(Pranswer, &other.create_answer().unwrap().sdp)).unwrap();
                }
            }
            HaveRemoteOffer | HaveLocalPranswer => {
                pc.set_remote_description(remote.clone()).unwrap();
                if state == HaveLocalPranswer { pc.set_local_description(desc(Pranswer, "")).unwrap(); }
            }
        }
        if state == Closed { pc.close(); }
        assert_eq!(pc.signaling_state(), state);
        let answer = if matches!(state, HaveLocalOffer | HaveRemotePranswer) { other.create_answer().unwrap() } else { desc(Answer, &remote.sdp) };
        (pc, remote, answer)
    };
    // State, then what a local and a remote offer, pranswer, answer and rollback lead to.
    for (state, local, remote) in [
        (Stable, [Some(HaveLocalOffer), None, None, None], [Some(HaveRemoteOffer), None, None, None]),
        (HaveLocalOffer, [Some(HaveLocalOffer), None, None, Some(Stable)], [Some(HaveRemoteOffer), Some(HaveRemotePranswer), Some(Stable), None]),
        (HaveRemoteOffer, [None, Some(HaveLocalPranswer), Some(Stable), None], [Some(HaveRemoteOffer), None, None, Some(Stable)]),
        (HaveLocalPranswer, [None, Some(HaveLocalPranswer), Some(Stable), None], [None; 4]),
        (HaveRemotePranswer, [None; 4], [None, Some(HaveRemotePranswer), Some(Stable), None]),
        (Closed, [None; 4], [None; 4]),
    ] {
        for (i, ty) in [Offer, Pranswer, Answer, Rollback].into_iter().enumerate() {
            let (mut pc, _, _) = reach(state);
            let result = pc.set_local_description(desc(ty, ""));
            assert_eq!(result.is_ok().then(|| pc.signaling_state()), local[i], "{state:?}, local {ty:?}: {result:?}");
            assert!(local[i].is_some() || matches!(result, Err(RtcError::InvalidStateError(_))), "{result:?}");
            let (mut pc, offer, answer) = reach(state);
            let result = pc.set_remote_description(desc(ty, if ty == Offer { &offer.sdp } else { &answer.sdp }));
            assert_eq!(result.is_ok().then(|| pc.signaling_state()), remote[i], "{state:?}, remote {ty:?}: {result:?}");
            assert!(remote[i].is_some() || matches!(result, Err(RtcError::InvalidStateError(_))), "{result:?}");
        }
        let (mut pc, _, _) = reach(state);
        assert_eq!(pc.create_offer().is_ok(), matches!(state, Stable | HaveLocalOffer), "createOffer in {state:?}");
        assert_eq!(pc.create_answer().is_ok(), matches!(state, HaveRemoteOffer | HaveLocalPranswer), "createAnswer in {state:?}");
    }
}

#[test]
fn rollback_takes_back_the_offer_but_not_what_the_app_did() {
    let (mut a, mut b) = (peer(), peer());
    a.add_track(mic(), vec![]).unwrap();
    a.add_track(cam(), vec![]).unwrap();
    let offer = a.create_offer().unwrap();
    b.set_remote_description(offer.clone()).unwrap();
    assert_eq!(b.transceivers().len(), 2);
    // The app answers the microphone with its own; the camera's transceiver is only the offer's.
    b.add_track(mic(), vec![]).unwrap();
    b.add_transceiver(TrackKind::Video, TransceiverDirection::SendRecv).unwrap();
    b.set_remote_description(rollback()).unwrap();
    assert_eq!(b.signaling_state(), Stable);
    assert!(b.remote_description().is_none());
    let left: Vec<_> = b.transceivers().iter().map(|t| (t.kind, t.mid.clone(), t.direction)).collect();
    assert_eq!(left, [(TrackKind::Audio, None, TransceiverDirection::SendRecv), (TrackKind::Video, None, TransceiverDirection::SendRecv)]);
    assert!(asks_negotiation(&mut b));

    // Glare: an offer that meets our own takes its place.
    a.set_local_description(offer).unwrap();
    let theirs = b.create_offer().unwrap();
    b.set_local_description(theirs.clone()).unwrap();
    a.poll_events();
    a.set_remote_description(theirs).unwrap();
    let seen: Vec<_> = a.poll_events().into_iter().filter_map(|e| match e { RtcEvent::SignalingStateChange(s) => Some(s), _ => None }).collect();
    assert_eq!(seen, [Stable, HaveRemoteOffer]);
    assert!(a.pending_local_description().is_none());
    assert_eq!(a.transceivers().len(), 2, "both tracks took the sections of the offer");
    let answer = a.create_answer().unwrap();
    a.set_local_description(answer.clone()).unwrap();
    b.set_remote_description(answer).unwrap();
    assert!(a.transceivers().iter().chain(b.transceivers()).all(|t| t.current_direction == Some(TransceiverDirection::SendRecv)));
    assert!(!asks_negotiation(&mut a) && !asks_negotiation(&mut b));
}

/// An offer as another browser writes it: codecs, extensions and attributes unknown here included.
fn foreign_offer() -> String {
    let transport = "a=ice-ufrag:abcd\r\na=ice-pwd:0123456789012345678901ab\r\na=ice-options:trickle\r\na=setup:actpass\r\na=fingerprint:sha-256 \
        00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF";
    let section = |mid: &str, m: &str, rest: &str| format!("{m}\r\nc=IN IP4 0.0.0.0\r\na=rtcp:9 IN IP4 0.0.0.0\r\n{transport}\r\na=mid:{mid}\r\n{}\r\n", rest.replace('|', "\r\n"));
    ["v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE v a x\r\na=extmap-allow-mixed\r\na=msid-semantic: WMS s\r\n".to_string(),
        section("v", "m=video 9 UDP/TLS/RTP/SAVPF 96 97 100 123 35 36", "a=extmap:9 urn:ietf:params:rtp-hdrext:sdes:mid|a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01|\
            a=sendrecv|a=msid:s cam|a=rtcp-mux|a=rtcp-rsize|a=rtpmap:96 VP8/90000|a=rtpmap:97 rtx/90000|a=fmtp:97 apt=96|a=rtpmap:100 H264/90000|a=rtcp-fb:100 nack pli|\
            a=fmtp:100 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f|a=rtpmap:123 H264/90000|a=fmtp:123 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f|\
            a=rtpmap:35 rtx/90000|a=fmtp:35 apt=123|a=rtpmap:36 AV1/90000|a=ssrc-group:FID 11 12|a=ssrc:11 cname:c|a=ssrc:12 cname:c"),
        section("a", "m=audio 9 UDP/TLS/RTP/SAVPF 63 109 0", "a=extmap:2 urn:ietf:params:rtp-hdrext:ssrc-audio-level|a=extmap:9 urn:ietf:params:rtp-hdrext:sdes:mid|a=sendonly|a=msid:s mic|a=rtcp-mux|\
            a=rtpmap:63 red/48000/2|a=rtpmap:109 opus/48000/2|a=fmtp:109 minptime=10;useinbandfec=1|a=rtpmap:0 PCMU/8000|a=ssrc:13 cname:c"),
        section("x", "m=video 9 UDP/TLS/RTP/SAVPF 98", "a=sendrecv|a=rtcp-mux|a=rtpmap:98 VP9/90000"),
    ].concat()
}

#[test]
fn answer_takes_what_it_can_play_from_a_foreign_offer() {
    let mut pc = peer();
    let offer = foreign_offer();
    pc.set_remote_description(desc(SdpType::Offer, &offer)).unwrap();
    let events = pc.poll_events();
    let tracks: Vec<_> = events.iter().filter_map(|e| match e { RtcEvent::Track { mid, stream_ids, .. } => Some((mid.as_str(), stream_ids.join(","))), _ => None }).collect();
    assert_eq!(tracks, [("v", "s".to_string()), ("a", "s".to_string()), ("x", "default".to_string())], "a missing codec is for the answer to say");
    let (video, audio) = (&pc.transceivers()[0].receiver.track, &pc.transceivers()[1].receiver.track);
    assert_eq!((video.label(), audio.label()), ("remote video", "remote audio"));
    assert!(video.id_string() != "cam" && video.id_string() != audio.id_string(), "a received track has an id of its own");
    pc.add_track(cam(), vec!["mine".into()]).unwrap();
    assert_eq!(pc.transceivers().len(), 3, "addTrack takes the transceiver the offer made");

    let answer = pc.create_answer().unwrap().sdp;
    let sections: Vec<&str> = answer.split("\r\nm=").skip(1).collect();
    assert_eq!(sections.len(), 3);
    assert!(sections[0].starts_with("video 9 UDP/TLS/RTP/SAVPF 123 35\r\n"), "{answer}");
    assert!(sections[0].contains("a=sendrecv\r\na=msid:mine ") && sections[0].contains("a=extmap:9 urn:ietf:params:rtp-hdrext:sdes:mid\r\n"));
    assert!(sections[1].starts_with("audio 9 UDP/TLS/RTP/SAVPF 109 0\r\n") && sections[1].contains("a=recvonly\r\n") && sections[1].contains("a=extmap:2 "));
    assert!(sections[2].starts_with("video 0 ") && sections[2].contains("a=mid:x"));
    assert_eq!(value(&answer, "a=group:BUNDLE "), "v a");
    assert_eq!(value(&answer, "a=setup:"), "active");
    for absent in ["VP8", "VP9", "AV1", "red/", "transport-wide", " packetization-mode=0"] { assert!(!answer.contains(absent), "{absent}"); }

    pc.set_local_description(desc(SdpType::Answer, &answer)).unwrap();
    let sends = pc.sender_parameters(pc.transceivers()[0].sender.id).unwrap();
    let types: Vec<(u8, &str)> = sends.codecs.iter().map(|c| (c.payload_type, c.codec.mime_type.as_str())).collect();
    assert_eq!(types, [(123, "video/H264"), (35, "video/rtx")], "we send the codec we can encode, not the first offered");
    assert!(sends.header_extensions.iter().any(|e| e.id == 9 && e.uri.ends_with("sdes:mid")));
    let ([v, a], [x]) = (pc.transceivers(), pc.removed_transceivers()) else { panic!("the refused section still has a transceiver") };
    assert_eq!((v.receiver.remote_ssrc, v.receiver.remote_rtx_ssrc, a.receiver.remote_ssrc), (Some(11), Some(12), Some(13)));
    assert_eq!((v.current_direction, a.current_direction), (Some(TransceiverDirection::SendRecv), Some(TransceiverDirection::RecvOnly)));
    assert_eq!((x.current_direction, x.direction, x.mid.as_deref()), (Some(TransceiverDirection::Stopped), TransceiverDirection::Stopped, None));
    let hears: Vec<_> = pc.receiver_parameters(a.receiver.id).unwrap().codecs.into_iter().map(|c| (c.codec.mime_type, c.codec.channels)).collect();
    assert_eq!(hears, [("audio/opus".to_string(), Some(2)), ("audio/PCMU".to_string(), Some(1))]);
    assert_eq!(pc.can_trickle_ice_candidates(), Some(true));
}

#[test]
fn remote_descriptions_that_cannot_work_are_refused_whole() {
    let good = foreign_offer();
    for (what, sdp, access) in [
        ("no fingerprint", good.replace("a=fingerprint:sha-256 ", "a=x-fingerprint:"), true),
        ("no password", good.replace("a=ice-pwd:", "a=x-pwd:"), true),
        ("a short password", good.replace("0123456789012345678901ab", "0123"), true),
        ("a password of other characters", good.replace("0123456789012345678901ab", "0123456789012345678901a-"), true),
        ("no rtcp-mux", good.replace("a=rtcp-mux\r\n", ""), true),
        ("a payload type that looks like RTCP", good.replace("SAVPF 98", "SAVPF 72"), true),
        ("a mid twice", good.replace("a=mid:x", "a=mid:v"), false),
        ("a track twice", good.replace("a=mid:x\r\n", "a=mid:x\r\na=msid:s cam\r\n"), false),
    ] {
        let mut pc = peer();
        let result = pc.set_remote_description(desc(SdpType::Offer, &sdp));
        assert!(if access { matches!(result, Err(RtcError::InvalidAccessError(_))) } else { matches!(result, Err(RtcError::OperationError(_))) }, "{what}: {result:?}");
        assert_eq!((pc.signaling_state(), pc.transceivers().len()), (Stable, 0), "{what}");
        assert!(pc.remote_description().is_none() && pc.poll_events().is_empty(), "{what}");
    }
    for (line, sdp) in [(1, "hello".to_string()), (8, good.replacen("m=video 9", "m=video nine", 1))] {
        let at = match peer().set_remote_description(desc(SdpType::Offer, &sdp)) { Err(RtcError::SdpSyntaxError { line, .. }) => line, other => panic!("{other:?}") };
        assert_eq!(at, line);
    }

    // Answers that do not match the offer.
    let (mut a, mut b) = (peer(), peer());
    a.add_track(mic(), vec![]).unwrap();
    a.create_data_channel("d", DataChannelInit::default()).unwrap();
    a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    b.set_remote_description(a.local_description().unwrap().clone()).unwrap();
    let answer = b.create_answer().unwrap().sdp;
    let data_first = { let at = answer.find("m=audio").unwrap(); let data = answer.find("m=application").unwrap(); format!("{}{}{}", &answer[..at], &answer[data..], &answer[at..data]) };
    let sends = answer.replace("a=recvonly", "a=sendonly");
    a.set_local_description(rollback()).unwrap();
    let id = a.transceivers()[0].id;
    a.set_transceiver_direction(id, TransceiverDirection::SendOnly).unwrap();
    a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    for bad in [answer.replace("a=setup:active", "a=setup:actpass"), answer.replace("a=mid:1", "a=mid:7"), data_first, sends] {
        assert!(matches!(a.set_remote_description(desc(SdpType::Answer, &bad)), Err(RtcError::InvalidAccessError(_))), "{bad}");
        assert_eq!(a.signaling_state(), HaveLocalOffer);
    }
    a.set_remote_description(desc(SdpType::Answer, &answer)).unwrap();
}

#[test]
fn a_section_of_an_unknown_kind_is_refused_under_its_own_name() {
    let unicorns = |name: &str, mid: &str| format!("m={name} 9 TCP/HORN 7 glitter\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\n");
    let offer = |name: &str, mid: &str| foreign_offer() + &unicorns(name, mid);
    let mut pc = peer();
    pc.set_remote_description(desc(SdpType::Offer, &offer("unicorns", "u"))).unwrap();
    let answer = pc.create_answer().unwrap();
    assert!(answer.sdp.ends_with("m=unicorns 0 TCP/HORN 7 glitter\r\nc=IN IP4 0.0.0.0\r\na=mid:u\r\na=inactive\r\n"), "{}", answer.sdp);
    let renamed = desc(SdpType::Answer, &answer.sdp.replace("m=unicorns", "m=dragons"));
    assert!(matches!(pc.set_local_description(renamed), Err(RtcError::InvalidModificationError(_))));
    pc.set_local_description(answer).unwrap();
    assert!(!pc.local_description().unwrap().sdp.contains("m=application"));
    let ours = pc.create_offer().unwrap().sdp;
    assert!(ours.contains("\r\nm=unicorns 0 TCP/HORN 7 glitter\r\n"));
    // The places that were refused, this one and the video's, are free for anything, under other mids.
    pc.set_remote_description(desc(SdpType::Offer, &offer("dragons", "d"))).unwrap();
    pc.set_remote_description(rollback()).unwrap();
    for _ in 0..2 { pc.add_transceiver(TrackKind::Audio, TransceiverDirection::SendRecv).unwrap(); }
    let ours = pc.create_offer().unwrap().sdp;
    let mids: Vec<&str> = ours.lines().filter_map(|l| l.strip_prefix("a=mid:")).collect();
    assert_eq!(mids, ["v", "a", "0", "1"]);
}

#[test]
fn an_edited_local_description_keeps_to_attributes_that_mean_something() {
    let mut pc = peer();
    pc.add_track(cam(), vec![]).unwrap();
    let offer = pc.create_offer().unwrap().sdp;
    let odd = offer.replace("a=mid:0\r\n", "a=mid:0\r\na=munged:yes\r\n");
    assert!(matches!(pc.set_local_description(desc(SdpType::Offer, &odd)), Err(RtcError::InvalidModificationError(_))));
    // What applications do: take out a codec.
    let fewer = offer.replace(" 103 104 109 114", " 109 114").replace("a=rtpmap:103 H264/90000\r\n", "");
    pc.set_local_description(desc(SdpType::Offer, &fewer)).unwrap();
}

#[test]
fn sections_without_a_mid_are_known_by_their_place() {
    let (mut a, mut b) = (peer(), peer());
    a.add_track(mic(), vec![]).unwrap();
    b.add_transceiver(TrackKind::Video, TransceiverDirection::SendRecv).unwrap();
    b.create_offer().unwrap();
    let unnamed = |sdp: &str| sdp.replace("a=mid:", "a=x-mid:").replace("a=group:", "a=x-group:");
    for _ in 0..2 {
        a.set_local_description(desc(SdpType::Offer, "")).unwrap();
        b.set_remote_description(desc(SdpType::Offer, &unnamed(&a.local_description().unwrap().sdp))).unwrap();
        b.set_local_description(desc(SdpType::Answer, "")).unwrap();
        a.set_remote_description(desc(SdpType::Answer, &unnamed(&b.local_description().unwrap().sdp))).unwrap();
        assert_eq!((a.transceivers()[0].mid.as_deref(), a.transceivers()[0].current_direction), (Some("0"), Some(TransceiverDirection::SendOnly)));
        let mids: Vec<_> = b.transceivers().iter().map(|t| t.mid.clone()).collect();
        assert_eq!(mids, [None, Some("1".to_string())], "0 is taken by an offer that was made");
    }
}

/// The streams of each `track` and `removetrack`, in the order script hears of them.
fn track_news(pc: &mut RtcPeerConnection) -> Vec<(&'static str, String)> {
    pc.poll_events().into_iter().filter_map(|e| match e {
        RtcEvent::Track { stream_ids, .. } => Some(("in", stream_ids.join(" "))),
        RtcEvent::TrackRemoved { stream_ids, .. } => Some(("out", stream_ids.join(" "))),
        _ => None,
    }).collect()
}

#[test]
fn remote_streams_follow_the_descriptions_and_the_rollback() {
    let (mut a, mut b) = (peer(), peer());
    let sender = a.add_track(mic(), vec!["one".into(), "two".into()]).unwrap();
    exchange(&mut a, &mut b);
    assert_eq!(track_news(&mut b), [("in", "one two".to_string())]);
    exchange(&mut a, &mut b);
    assert_eq!(track_news(&mut b), [], "nothing changed");
    let offer = |a: &mut RtcPeerConnection| { a.set_local_description(desc(SdpType::Offer, "")).unwrap(); a.local_description().unwrap().clone() };

    a.set_streams(sender, vec!["two".into(), "three".into()]).unwrap();
    b.set_remote_description(offer(&mut a)).unwrap();
    assert_eq!(track_news(&mut b), [("out", "one".to_string()), ("in", "two three".to_string())]);
    b.set_remote_description(rollback()).unwrap();
    assert_eq!(track_news(&mut b), [("out", "three".to_string()), ("in", "one two".to_string())]);

    a.set_transceiver_direction(a.transceivers()[0].id, TransceiverDirection::Inactive).unwrap();
    b.set_remote_description(offer(&mut a)).unwrap();
    let track = Arc::clone(&b.transceivers()[0].receiver.track);
    assert_eq!((track_news(&mut b), track.muted()), (vec![("out", "one two".to_string())], true));
    b.set_remote_description(rollback()).unwrap();
    assert_eq!(track_news(&mut b), [("in", "one two".to_string())]);

    // A transceiver that only the offer made goes with it.
    let mut c = peer();
    c.set_remote_description(a.local_description().unwrap().clone()).unwrap();
    c.poll_events();
    a.set_transceiver_direction(a.transceivers()[0].id, TransceiverDirection::SendOnly).unwrap();
    c.set_remote_description(offer(&mut a)).unwrap();
    assert_eq!(track_news(&mut c), [("in", "two three".to_string())]);
    c.set_remote_description(rollback()).unwrap();
    assert_eq!((track_news(&mut c), c.transceivers().len()), (vec![("out", "two three".to_string())], 0));
}

#[test]
fn sections_keep_their_place_and_rejected_ones_are_taken_over() {
    let (mut a, mut b) = (peer(), peer());
    let first = a.add_transceiver(TrackKind::Audio, TransceiverDirection::SendRecv).unwrap();
    a.create_data_channel("d", DataChannelInit::default()).unwrap();
    exchange(&mut a, &mut b);
    a.add_track(cam(), vec![]).unwrap();
    exchange(&mut a, &mut b);
    let kinds = |pc: &RtcPeerConnection| pc.local_description().unwrap().sdp.lines().filter(|l| l.starts_with("m="))
        .map(|l| l.split(' ').take(2).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>();
    assert!(kinds(&a).iter().map(|l| l.split(' ').next().unwrap()).eq(["m=audio", "m=application", "m=video"]), "{:?}", kinds(&a));

    a.set_transceiver_direction(first, TransceiverDirection::Stopped).unwrap();
    exchange(&mut a, &mut b);
    assert_eq!(kinds(&a)[0], "m=audio 0");
    assert_eq!(value(&a.local_description().unwrap().sdp, "a=group:BUNDLE "), "1 2");
    // The place is free, and the new section gets a mid of its own.
    a.add_transceiver(TrackKind::Video, TransceiverDirection::SendRecv).unwrap();
    exchange(&mut a, &mut b);
    assert!(kinds(&a)[0].starts_with("m=video") && kinds(&a).len() == 3, "{:?}", kinds(&a));
    assert_eq!(value(&a.local_description().unwrap().sdp, "a=group:BUNDLE "), "3 1 2");
}

#[test]
fn a_stop_takes_effect_in_steps() {
    use TransceiverDirection::*;
    let directions = |t: &RtpTransceiver| (t.direction, t.current_direction, t.mid.is_some());
    let (mut a, mut b) = (peer(), peer());
    a.add_transceiver(TrackKind::Audio, SendRecv).unwrap();
    let offer = a.create_offer().unwrap();
    a.set_local_description(offer.clone()).unwrap();
    b.set_remote_description(offer).unwrap();
    b.poll_events();
    // The answerer cannot take back a section it was offered, only leave it idle for now.
    let (id, track) = (b.transceivers()[0].id, Arc::clone(&b.transceivers()[0].receiver.track));
    b.set_transceiver_direction(id, Stopped).unwrap();
    assert_eq!(track.ready_state(), TrackReadyState::Live, "for the rest of this task");
    b.poll_events();
    assert_eq!(track.ready_state(), TrackReadyState::Ended);
    let answer = b.create_answer().unwrap();
    assert!(answer.sdp.contains("m=audio 9 ") && answer.sdp.contains("\r\na=inactive\r\n"));
    b.set_local_description(answer.clone()).unwrap();
    a.set_remote_description(answer).unwrap();
    assert_eq!(directions(&b.transceivers()[0]), (Stopped, Some(Inactive), true));
    assert_eq!(directions(&a.transceivers()[0]), (SendRecv, Some(Inactive), true));
    assert!(asks_negotiation(&mut b));
    // Its own offer refuses the section. The other side is stopped from then on, and both lose it
    // with the answer.
    let offer = b.create_offer().unwrap();
    assert!(offer.sdp.contains("m=audio 0 "));
    b.set_local_description(offer.clone()).unwrap();
    a.set_remote_description(offer).unwrap();
    assert_eq!(directions(&a.transceivers()[0]), (Stopped, Some(Stopped), true));
    let answer = a.create_answer().unwrap();
    a.set_local_description(answer.clone()).unwrap();
    b.set_remote_description(answer).unwrap();
    for pc in [&mut a, &mut b] {
        assert!(pc.transceivers().is_empty() && !asks_negotiation(pc));
        assert_eq!(directions(&pc.removed_transceivers()[0]), (Stopped, Some(Stopped), false));
        assert_eq!(pc.removed_transceivers()[0].receiver.track.ready_state(), TrackReadyState::Ended);
    }
    // A section refused from the start is known, and then gone for good.
    let mut pc = peer();
    let offer = foreign_offer().replace("m=audio 9 ", "m=audio 0 ");
    pc.set_remote_description(desc(SdpType::Offer, &offer)).unwrap();
    assert_eq!(count(&pc.poll_events(), |e| matches!(e, RtcEvent::Track { .. })), 2);
    assert_eq!(directions(&pc.transceivers()[1]), (Stopped, Some(Stopped), true));
    pc.set_local_description(desc(SdpType::Answer, "")).unwrap();
    pc.set_remote_description(desc(SdpType::Offer, &offer)).unwrap();
    assert!(pc.transceivers().iter().all(|t| t.kind == TrackKind::Video));
    // So is one that came with an offer which was rolled back.
    let mut pc = peer();
    pc.set_remote_description(desc(SdpType::Offer, &foreign_offer())).unwrap();
    pc.set_remote_description(rollback()).unwrap();
    assert!(pc.transceivers().is_empty() && pc.removed_transceivers().iter().all(|t| directions(t) == (Stopped, Some(Stopped), false)));
}

#[test]
fn an_implicit_description_is_the_one_created_last_while_that_holds() {
    let (mut a, mut b) = (peer(), peer());
    a.add_track(mic(), vec![]).unwrap();
    let offer = a.create_offer().unwrap();
    a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    assert_eq!(a.local_description(), Some(&offer));
    b.set_remote_description(offer).unwrap();
    let answer = b.create_answer().unwrap();
    b.set_local_description(desc(SdpType::Pranswer, "")).unwrap();
    assert_eq!((b.signaling_state(), b.local_description().map(|d| &d.sdp)), (HaveLocalPranswer, Some(&answer.sdp)));
    // The answer changed since it was created.
    b.add_track(mic(), vec![]).unwrap();
    b.set_local_description(desc(SdpType::Answer, "")).unwrap();
    assert!(b.local_description().unwrap().sdp.contains("\r\na=sendrecv\r\n") && !answer.sdp.contains("\r\na=sendrecv\r\n"));
}

#[test]
fn a_header_extension_keeps_its_id() {
    let (mut a, mut b) = (peer(), peer());
    a.add_track(mic(), vec![]).unwrap();
    exchange(&mut a, &mut b);
    let swap = |sdp: &str| sdp.replace("a=extmap:1 ", "a=extmap:x ").replace("a=extmap:4 ", "a=extmap:1 ").replace("a=extmap:x ", "a=extmap:4 ");
    let offer = a.create_offer().unwrap();
    assert!(matches!(b.set_remote_description(desc(SdpType::Offer, &swap(&offer.sdp))), Err(RtcError::InvalidAccessError(_))));
    a.set_local_description(offer.clone()).unwrap();
    b.set_remote_description(offer).unwrap();
    let answer = b.create_answer().unwrap();
    assert!(matches!(a.set_remote_description(desc(SdpType::Answer, &swap(&answer.sdp))), Err(RtcError::InvalidAccessError(_))));
    a.set_remote_description(answer.clone()).unwrap();
    b.set_local_description(answer).unwrap();
    for other in ["a=extmap:9 urn:one", "a=extmap:9 urn:two"] {
        let offer = a.create_offer().unwrap().sdp.replace("a=extmap:1 ", &format!("{other}\r\na=extmap:1 "));
        b.set_remote_description(desc(SdpType::Offer, &offer)).expect("an id only one side names is not in use");
        let answer = b.create_answer().unwrap();
        b.set_local_description(answer).unwrap();
    }
}

#[test]
fn a_remote_offer_takes_the_transceivers_of_add_track() {
    let (mut a, mut b) = (peer(), peer());
    a.add_transceiver(TrackKind::Audio, TransceiverDirection::SendRecv).unwrap();
    b.add_transceiver(TrackKind::Audio, TransceiverDirection::SendRecv).unwrap();
    b.add_track(mic(), vec![]).unwrap();
    assert!(b.transceivers().len() == 1 && !b.transceivers()[0].by_add_track, "addTransceiver made it");
    b.add_track(mic(), vec![]).unwrap();
    assert!(b.transceivers()[1].by_add_track);
    let mut c = peer();
    c.set_remote_description(a.create_offer().unwrap()).unwrap();
    c.add_track(mic(), vec![]).unwrap();
    c.set_remote_description(rollback()).unwrap();
    assert!(c.transceivers().len() == 1 && c.transceivers()[0].by_add_track, "its track waits for the next offer");
}

#[test]
fn negotiation_is_asked_for_when_the_descriptions_are_out_of_date() {
    let (mut a, mut b) = (peer(), peer());
    a.restart_ice();
    assert!(!asks_negotiation(&mut a), "there is nothing to restart yet");
    let sender = a.add_track(mic(), vec![]).unwrap();
    a.add_track(cam(), vec![]).unwrap();
    assert!(asks_negotiation(&mut a), "once for changes made together");
    exchange(&mut a, &mut b);
    assert!(!asks_negotiation(&mut a) && !asks_negotiation(&mut b));
    a.remove_track(sender).unwrap();
    assert!(asks_negotiation(&mut a));
    // Changes made during an exchange are asked for when it is over.
    a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    a.create_data_channel("late", DataChannelInit::default()).unwrap();
    assert!(!asks_negotiation(&mut a));
    b.set_remote_description(a.local_description().unwrap().clone()).unwrap();
    b.set_local_description(desc(SdpType::Answer, "")).unwrap();
    a.set_remote_description(b.local_description().unwrap().clone()).unwrap();
    assert!(asks_negotiation(&mut a));
    exchange(&mut a, &mut b);
    a.create_data_channel("another", DataChannelInit::default()).unwrap();
    assert!(!asks_negotiation(&mut a), "the section is there already");
    a.set_streams(a.transceivers()[1].sender.id, vec!["s".into(), "s".into()]).unwrap();
    assert!(asks_negotiation(&mut a));
    exchange(&mut a, &mut b);
    assert!(!asks_negotiation(&mut a) && a.local_description().unwrap().sdp.matches("a=msid:s ").count() == 1);
    a.restart_ice();
    assert!(asks_negotiation(&mut a));
}

#[test]
fn legacy_receive_options_shape_the_offer() {
    let mut pc = peer();
    let options = OfferOptions { offer_to_receive_audio: Some(true), offer_to_receive_video: Some(true), ..Default::default() };
    for _ in 0..2 {
        let sdp = pc.create_offer_with(options).unwrap().sdp;
        assert_eq!((sdp.matches("\r\nm=").count(), sdp.matches("\r\na=recvonly\r\n").count()), (2, 2));
    }
    let sdp = pc.create_offer_with(OfferOptions { offer_to_receive_audio: Some(false), ..Default::default() }).unwrap().sdp;
    assert_eq!((sdp.matches("\r\na=recvonly\r\n").count(), sdp.matches("\r\na=inactive\r\n").count()), (1, 1));
    // With nothing to offer there are no sections, and both sides take that.
    let (mut a, mut b) = (peer(), peer());
    exchange(&mut a, &mut b);
    assert!(!a.local_description().unwrap().sdp.contains("m="));
}

// ----- ICE -----

#[test]
fn gathering_starts_over_when_its_offer_is_taken_back() {
    let mut pc = peer();
    assert_eq!(pc.can_trickle_ice_candidates(), None);
    pc.create_data_channel("d", DataChannelInit::default()).unwrap();
    let mut seen = Vec::new();
    let gather = |pc: &mut RtcPeerConnection, seen: &mut Vec<&str>| {
        pc.set_local_description(desc(SdpType::Offer, "")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while pc.ice_gathering_state() != IceGatheringState::Complete {
            for e in pc.poll_events() {
                match e {
                    RtcEvent::IceGatheringStateChange(s) => seen.push(s.as_str()),
                    RtcEvent::IceCandidate(c) => seen.push(candidate_event(&c)),
                    _ => (),
                }
            }
            assert!(Instant::now() < deadline, "{seen:?}");
            thread::sleep(Duration::from_millis(2));
        }
    };
    // What the first gathering found may still be on its way when the second begins.
    pc.set_local_description(desc(SdpType::Offer, "")).unwrap();
    pc.set_local_description(rollback()).unwrap();
    assert_eq!(pc.ice_gathering_state(), IceGatheringState::New);
    gather(&mut pc, &mut seen);
    pc.set_local_description(rollback()).unwrap();
    gather(&mut pc, &mut seen);
    assert_eq!(seen, ["gathering", "candidate", "last", "complete", "end", "new", "gathering", "candidate", "last", "complete", "end"]);
}

#[test]
fn candidates_show_up_in_the_descriptions_of_both_sides() {
    let mut p = Pair::new(peer(), peer());
    p.a.create_data_channel("d", DataChannelInit::default()).unwrap();
    p.negotiate();
    p.until("both gather", |p| p.a.ice_gathering_state() == IceGatheringState::Complete && p.b.ice_gathering_state() == IceGatheringState::Complete);
    let candidate = p.ev_a.iter().find_map(|e| match e { RtcEvent::IceCandidate(Some(c)) => Some(c.clone()), _ => None }).unwrap();
    let local = p.a.local_description().unwrap().sdp.clone();
    let ufrag = value(&local, "a=ice-ufrag:");
    assert_eq!((candidate.sdp_mid.as_deref(), candidate.sdp_mline_index, candidate.username_fragment.as_deref()), (Some("0"), Some(0), Some(ufrag)));
    let fields: Vec<&str> = candidate.candidate.split(' ').collect();
    let port = fields[5];
    assert!(fields[0].strip_prefix("candidate:").unwrap().parse::<u32>().is_ok());
    assert_eq!(fields[1..], ["1", "udp", "2122260223", "127.0.0.1", port, "typ", "host", "generation", "0", "ufrag", ufrag]);
    // Ahead of the credentials, and as the default address once gathering is over.
    assert!(local.contains(&format!("m=application {port} UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 127.0.0.1\r\na={}\r\na=ice-ufrag:", candidate.candidate)), "{local}");
    assert!(p.b.remote_description().unwrap().sdp.contains(&format!("a={}\r\n", candidate.candidate)));
    assert!(p.b.remote_description().unwrap().sdp.contains("a=end-of-candidates\r\n"));

    // The last candidate of the section is an empty one; states, then the end of all, once.
    let order: Vec<_> = p.ev_a.iter().filter_map(|e| match e {
        RtcEvent::IceGatheringStateChange(s) => Some(s.as_str()),
        RtcEvent::IceCandidate(c) => Some(candidate_event(c)),
        _ => None,
    }).collect();
    assert_eq!(order, ["gathering", "candidate", "last", "complete", "end"]);
    // A later offer names them from the start.
    assert!(p.a.create_offer().unwrap().sdp.contains(&candidate.candidate));
}

#[test]
fn bad_remote_candidates_are_told_apart() {
    let mut pc = peer();
    let host = "candidate:1 1 udp 2113937151 203.0.113.9 50000 typ host";
    let cand = |c: &str, mid: Option<&str>, index: Option<u16>, ufrag: Option<&str>| IceCandidateInit {
        candidate: c.into(), sdp_mid: mid.map(String::from), sdp_mline_index: index, username_fragment: ufrag.map(String::from),
    };
    assert!(matches!(pc.add_ice_candidate(cand(host, Some("v"), None, None)), Err(RtcError::InvalidStateError(_))));
    pc.set_remote_description(desc(SdpType::Offer, &foreign_offer())).unwrap();
    for bad in [
        cand(host, Some("nope"), None, None), cand(host, None, Some(3), None), cand(host, Some("v"), Some(0), Some("wrong")),
        cand("candidate:1 1 udp 1 203.0.113.9 50000", Some("v"), None, None), cand("nonsense", Some("v"), None, None),
        cand("candidate:1 1 udp x 203.0.113.9 50000 typ host", Some("v"), None, None),
    ] {
        assert!(matches!(pc.add_ice_candidate(bad.clone()), Err(RtcError::OperationError(_))), "{bad:?}");
    }
    let before = pc.remote_description().unwrap().sdp.clone();
    for good in [
        cand(host, Some("v"), None, Some("abcd")), cand(host, None, Some(1), None), cand("", Some("v"), None, None),
        cand("candidate:2 1 tcp 1 203.0.113.9 9 typ host tcptype active", Some("v"), None, None),
        cand("candidate:3 1 udp 1 9b36eaac-bb2e-49bb-bb78-21c41c499900.local 50001 typ host", Some("v"), None, None),
    ] {
        pc.add_ice_candidate(good.clone()).unwrap_or_else(|e| panic!("{good:?}: {e:?}"));
    }
    let after = &pc.remote_description().unwrap().sdp;
    assert_eq!(after.lines().count(), before.lines().count() + 5);
    assert_eq!(after.matches(host).count(), 2, "one in each section named");
}

#[test]
fn addresses_stay_hidden_until_media_is_granted() {
    let policy = RtcPolicyConfig { ice_privacy: IcePrivacyPolicy::MdnsOrRelayUntilPermission, allow_loopback_ice: false, ..RtcPolicyConfig::for_loopback_tests() };
    let mut pc = RtcPeerConnection::new("https://example.com", RtcConfiguration::default(), policy, false).unwrap();
    pc.create_data_channel("probe", DataChannelInit::default()).unwrap();
    pc.set_local_description(desc(SdpType::Offer, "")).unwrap();
    let (mut events, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(5));
    while pc.ice_gathering_state() != IceGatheringState::Complete && Instant::now() < deadline {
        events.extend(pc.poll_events());
        thread::sleep(Duration::from_millis(2));
    }
    let candidates: Vec<String> = events.iter().filter_map(|e| match e { RtcEvent::IceCandidate(Some(c)) if !c.candidate.is_empty() => Some(c.candidate.clone()), _ => None }).collect();
    let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
    let online = probe.connect("192.0.2.1:9").is_ok().then(|| probe.local_addr().unwrap().ip()).filter(|ip| !ip.is_loopback());
    assert_eq!(candidates.len(), usize::from(online.is_some()), "{candidates:?}");
    let sdp = &pc.local_description().unwrap().sdp;
    for c in &candidates {
        let f: Vec<&str> = c.split(' ').collect();
        let name: Vec<usize> = f[4].strip_suffix(".local").unwrap().split('-').map(str::len).collect();
        assert_eq!((name.as_slice(), f[3], &f[6..8]), (&[8usize, 4, 4, 4, 12][..], "2113937151", &["typ", "host"][..]));
        assert!(c.ends_with(" network-cost 999"));
        assert!(sdp.contains("m=application 9 ") && sdp.contains("c=IN IP4 0.0.0.0"), "a name is no default address");
    }
    if let Some(ip) = online { assert!(!sdp.contains(&ip.to_string()) && !candidates.concat().contains(&ip.to_string())); }
}

#[test]
fn ice_restart_moves_to_new_credentials_under_an_open_channel() {
    let (mut p, id, remote) = Pair::with_channel(peer(), peer());
    let ufrag = |pc: &RtcPeerConnection| value(&pc.local_description().unwrap().sdp, "a=ice-ufrag:").to_string();
    let before = (ufrag(&p.a), ufrag(&p.b));
    let setup = value(&p.b.local_description().unwrap().sdp, "a=setup:").to_string();

    // Without a restart an exchange the other way round keeps credentials and DTLS roles.
    exchange(&mut p.b, &mut p.a);
    assert_eq!((ufrag(&p.a), ufrag(&p.b)), before);
    assert_eq!((setup.as_str(), value(&p.a.local_description().unwrap().sdp, "a=setup:")), ("active", "passive"));

    p.a.restart_ice();
    p.ev_a.clear();
    p.ev_b.clear();
    p.negotiate();
    assert!(ufrag(&p.a) != before.0 && ufrag(&p.b) != before.1);
    p.a.send_data_channel(id, DataChannelPayload::Text("during".into())).unwrap();
    p.until("the new generation gathers", |p| p.ev_a.iter().any(|e| matches!(e, RtcEvent::IceCandidate(None))) && messages(&p.ev_b, remote).len() == 1);
    let new = p.ev_a.iter().find_map(|e| match e { RtcEvent::IceCandidate(Some(c)) => Some(c.clone()), _ => None }).unwrap();
    assert_eq!(new.username_fragment.as_deref(), Some(ufrag(&p.a).as_str()));
    p.b.send_data_channel(remote, DataChannelPayload::Text("after".into())).unwrap();
    p.until("data still flows", |p| messages(&p.ev_a, id).len() == 1);
    // The new path is in use: checks with the new credentials take over from the old path's.
    let checks = Instant::now() + Duration::from_millis(400);
    p.until("time for checks", |_| Instant::now() >= checks);
    assert!(matches!(p.a.ice_connection_state(), IceConnectionState::Connected | IceConnectionState::Completed));
    assert_eq!(p.a.data_channel_state(id), Some(DataChannelState::Open));
    let changes = |ev: &[RtcEvent]| count(ev, |e| matches!(e, RtcEvent::ConnectionStateChange(_) | RtcEvent::IceConnectionStateChange(_)));
    assert_eq!((changes(&p.ev_a), changes(&p.ev_b)), (0, 0), "script sees no interruption");
    let pair = p.a.get_stats().entries.into_iter().find_map(|e| match e { RtcStatEntry::CandidatePair { state, nominated, .. } => Some((state, nominated)), _ => None });
    assert_eq!(pair, Some(("succeeded".to_string(), true)));
}

/// A STUN and TURN server for one client that takes any credentials. Peers see `relay`.
struct Relay { control: UdpSocket, relay: UdpSocket, client: Option<SocketAddr>, challenged: bool }

impl Relay {
    fn new() -> Self {
        let bind = || { let s = UdpSocket::bind("127.0.0.1:0").unwrap(); s.set_nonblocking(true).unwrap(); s };
        Self { control: bind(), relay: bind(), client: None, challenged: false }
    }

    fn url(&self, scheme: &str) -> String { format!("{scheme}:127.0.0.1:{}", self.control.local_addr().unwrap().port()) }

    fn packet(kind: u16, id: &[u8], attributes: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (kind, value) in attributes {
            body.extend(kind.to_be_bytes());
            body.extend((value.len() as u16).to_be_bytes());
            body.extend(value);
            body.resize(body.len().next_multiple_of(4), 0);
        }
        [&kind.to_be_bytes()[..], &(body.len() as u16).to_be_bytes(), &[0x21, 0x12, 0xa4, 0x42], id, &body].concat()
    }

    /// An address under the STUN cookie, either way.
    fn masked(addr: SocketAddr) -> Vec<u8> {
        let SocketAddr::V4(a) = addr else { panic!("IPv4 only") };
        let cookie = [0x21u8, 0x12, 0xa4, 0x42];
        let mut out = vec![0, 1];
        out.extend(a.port().to_be_bytes().iter().zip(cookie).map(|(b, c)| b ^ c));
        out.extend(a.ip().octets().iter().zip(cookie).map(|(b, c)| b ^ c));
        out
    }

    fn attribute(packet: &[u8], kind: u16) -> Option<&[u8]> {
        let mut at = 20;
        while at + 4 <= packet.len() {
            let len = usize::from(u16::from_be_bytes([packet[at + 2], packet[at + 3]]));
            if packet[at..at + 2] == kind.to_be_bytes() { return packet.get(at + 4..at + 4 + len); }
            at += 4 + len.next_multiple_of(4);
        }
        None
    }

    fn serve(&mut self) {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = self.control.recv_from(&mut buf) {
            let p = &buf[..n];
            let id = &p[8..20];
            let reply = match u16::from_be_bytes([p[0], p[1]]) {
                // Binding. The address it names is one no socket here has.
                0x0001 => Self::packet(0x0101, id, &[(0x0020, Self::masked("203.0.113.7:40000".parse().unwrap()))]),
                0x0003 if !std::mem::replace(&mut self.challenged, true) =>
                    Self::packet(0x0113, id, &[(0x0009, vec![0, 0, 4, 1]), (0x0014, b"realm".to_vec()), (0x0015, b"nonce".to_vec())]),
                0x0003 => {
                    self.client = Some(from);
                    Self::packet(0x0103, id, &[(0x0016, Self::masked(self.relay.local_addr().unwrap())), (0x000d, 600u32.to_be_bytes().to_vec())])
                }
                0x0004 => Self::packet(0x0104, id, &[]),
                0x0008 => Self::packet(0x0108, id, &[]),
                // Send.
                0x0016 => {
                    let peer = Self::attribute(p, 0x0012).unwrap();
                    let peer = format!("{}.{}.{}.{}:{}", peer[4] ^ 0x21, peer[5] ^ 0x12, peer[6] ^ 0xa4, peer[7] ^ 0x42, u16::from_be_bytes([peer[2] ^ 0x21, peer[3] ^ 0x12]));
                    self.relay.send_to(Self::attribute(p, 0x0013).unwrap(), peer.parse::<SocketAddr>().unwrap()).unwrap();
                    continue;
                }
                other => panic!("request {other:#06x}"),
            };
            self.control.send_to(&reply, from).unwrap();
        }
        while let Ok((n, from)) = self.relay.recv_from(&mut buf) {
            let data = Self::packet(0x0017, &[7; 12], &[(0x0012, Self::masked(from)), (0x0013, buf[..n].to_vec())]);
            if let Some(client) = self.client { self.control.send_to(&data, client).unwrap(); }
        }
    }

    /// Runs until the returned guard drops.
    fn run(mut self) -> impl Drop {
        struct Stop(std::sync::mpsc::Sender<()>);
        impl Drop for Stop { fn drop(&mut self) { let _ = self.0.send(()); } }
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || while rx.recv_timeout(Duration::from_millis(1)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) { self.serve(); });
        Stop(tx)
    }
}

fn ice_servers(urls: Vec<String>) -> Vec<IceServerConfig> {
    vec![IceServerConfig { urls, username: Some("user".into()), credential: Some("secret".into()) }]
}

#[test]
fn one_server_gives_reflexive_and_relayed_candidates_at_once() {
    let server = Relay::new();
    let (urls, relay) = (vec![server.url("stun"), server.url("turn")], server.relay.local_addr().unwrap());
    let _running = server.run();
    let mut pc = peer_with(RtcConfiguration { ice_servers: ice_servers(urls), ..Default::default() });
    pc.create_data_channel("d", DataChannelInit::default()).unwrap();
    pc.set_local_description(desc(SdpType::Offer, "")).unwrap();
    let (start, mut events) = (Instant::now(), Vec::new());
    while pc.ice_gathering_state() != IceGatheringState::Complete {
        events.extend(pc.poll_events());
        assert!(start.elapsed() < Duration::from_secs(3), "gathering ends when every server has answered, not at its time limit");
        thread::sleep(Duration::from_millis(2));
    }
    let mut seen: Vec<(String, String)> = events.iter().filter_map(|e| match e {
        RtcEvent::IceCandidate(Some(c)) if !c.candidate.is_empty() => {
            let f: Vec<&str> = c.candidate.split(' ').collect();
            Some((format!("{} {}:{}", f[7], f[4], f[5]), f[3].to_string()))
        }
        _ => None,
    }).collect();
    seen.sort();
    assert_eq!(seen.len(), 3);
    assert!(seen[0].0.starts_with("host 127.0.0.1:"));
    assert_eq!(seen[1..], [(format!("relay {relay}"), "41885439".to_string()), ("srflx 203.0.113.7:40000".to_string(), "1686052607".to_string())]);
    let sdp = &pc.local_description().unwrap().sdp;
    assert!(sdp.contains(&format!("m=application {} ", relay.port())), "the relayed address is the default one");
}

#[test]
fn relay_only_connects_through_turn_and_never_sends_to_the_peer_itself() {
    let server = Relay::new();
    let (url, relay) = (server.url("turn"), server.relay.local_addr().unwrap());
    let _running = server.run();
    let config = || RtcConfiguration { ice_servers: ice_servers(vec![url.clone()]), ice_transport_policy: IceTransportPolicy::Relay, ..Default::default() };

    // A peer that is a bare socket sees who talks to it.
    let bare = UdpSocket::bind("127.0.0.1:0").unwrap();
    bare.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut hidden = peer_with(config());
    let offer = foreign_offer().replace("a=mid:v\r\n", &format!("a=mid:v\r\na=candidate:1 1 udp 2113937151 127.0.0.1 {} typ host\r\n", bare.local_addr().unwrap().port()));
    hidden.set_remote_description(desc(SdpType::Offer, &offer)).unwrap();
    hidden.set_local_description(desc(SdpType::Answer, "")).unwrap();
    let mut buf = [0u8; 2048];
    for _ in 0..3 { assert_eq!(bare.recv_from(&mut buf).unwrap().1, relay, "a check from the relay, not from the connection"); }
    hidden.close();

    let server = Relay::new();
    let url = server.url("turn");
    let _running_too = server.run();
    let config = RtcConfiguration { ice_servers: ice_servers(vec![url]), ice_transport_policy: IceTransportPolicy::Relay, ..Default::default() };
    let (mut p, _, remote) = Pair::with_channel(peer(), peer_with(config));
    assert!(p.ev_b.iter().all(|e| !matches!(e, RtcEvent::IceCandidate(Some(c)) if !c.candidate.is_empty() && !c.candidate.contains(" typ relay"))));
    let big = DataChannelPayload::Binary((0..60_000u32).map(|i| i as u8).collect());
    p.b.send_data_channel(remote, big.clone()).unwrap();
    p.until("a large message arrives over the relay", |p| count(&p.ev_a, |e| matches!(e, RtcEvent::DataChannelMessage { payload, .. } if *payload == big)) == 1);
}

#[test]
fn relay_only_without_a_relay_fails_and_recovers_when_the_policy_is_lifted() {
    let relay_only = || RtcConfiguration { ice_transport_policy: IceTransportPolicy::Relay, ..Default::default() };
    let mut p = Pair::new(peer_with(relay_only()), peer());
    p.a.create_data_channel("d", Default::default()).unwrap();
    p.negotiate();
    let is = |state| move |e: &RtcEvent| matches!(e, RtcEvent::IceConnectionStateChange(s) if *s == state);
    p.until("the search is over", |p| count(&p.ev_a, is(IceConnectionState::Failed)) == 1);
    p.a.set_configuration(RtcConfiguration::default()).unwrap();
    p.negotiate();
    p.until("the next one finds a path", |p| [&p.ev_a, &p.ev_b].iter().all(|ev| count(ev, is(IceConnectionState::Connected)) == 1));
}

#[test]
fn ice_server_configuration_is_checked() {
    let new = |urls: &[&str], username: Option<&str>, credential: Option<&str>| RtcPeerConnection::new(ORIGIN, RtcConfiguration {
        ice_servers: vec![IceServerConfig { urls: urls.iter().map(|u| u.to_string()).collect(), username: username.map(String::from), credential: credential.map(String::from) }],
        ..Default::default()
    }, RtcPolicyConfig::for_loopback_tests(), true).map(drop);
    assert!(matches!(new(&["not-a-server"], None, None), Err(RtcError::SyntaxError(_))));
    assert!(matches!(new(&["turn:turn.example.org"], None, None), Err(RtcError::InvalidAccessError(_))));
    assert!(matches!(new(&["turns:turn.example.org"], Some("u"), None), Err(RtcError::InvalidAccessError(_))));
    assert!(matches!(new(&["turn:turn.example.org"], Some("u"), Some("")), Err(RtcError::InvalidAccessError(_))));
    assert!(matches!(new(&["turn:turn.example.org"], Some(&"u".repeat(510)), Some("c")), Err(RtcError::InvalidAccessError(_))));
    // Servers this engine does not contact are no reason to fail.
    new(&["stuns:stun.example.org", "turn:turn.example.org?transport=tcp", "turns:turn.example.org:443?transport=tcp"], Some("u"), Some("c")).unwrap();
}

// ----- Media -----

#[test]
fn a_callee_sends_with_add_track_on_the_sections_it_was_offered() {
    let mut p = Pair::new(peer(), peer());
    let (mine, yours) = (mic(), mic());
    p.a.add_track(mine, vec!["a".into()]).unwrap();
    p.a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    p.b.set_remote_description(p.a.local_description().unwrap().clone()).unwrap();
    p.b.add_track(Arc::clone(&yours), vec!["b".into()]).unwrap();
    assert!(matches!(p.b.add_track(Arc::clone(&yours), vec![]), Err(RtcError::InvalidAccessError(_))));
    p.b.set_local_description(desc(SdpType::Answer, "")).unwrap();
    p.a.set_remote_description(p.b.local_description().unwrap().clone()).unwrap();
    assert_eq!((p.a.transceivers().len(), p.b.transceivers().len()), (1, 1));
    p.until("the caller hears of the track", |p| p.ev_a.iter().any(|e| matches!(e, RtcEvent::Track { stream_ids, .. } if stream_ids == &["b"])));

    let heard = p.a.transceivers()[0].receiver.track.audio_source().unwrap();
    assert!(heard.is_muted(), "until something is heard");
    let mut chunks = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !chunks.iter().any(|c: &CapturedAudioChunk| c.samples.iter().any(|s| s.abs() > 0.05)) {
        assert!(Instant::now() < deadline, "no sound from the callee");
        yours.audio_source().unwrap().push_chunk(CapturedAudioChunk {
            samples: (0..960).map(|i| (i as f32 * 0.06).sin() * 0.5).collect(), channels: 1, sample_rate: 48_000, timestamp_us: 0,
        });
        p.pump();
        heard.drain_chunks(&mut chunks);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!heard.is_muted());
    // Taking the track away mutes the caller's end; it does not end it.
    let sender = p.b.transceivers()[0].sender.id;
    p.b.remove_track(sender).unwrap();
    exchange(&mut p.b, &mut p.a);
    let t = &p.a.transceivers()[0];
    assert_eq!(t.current_direction, Some(TransceiverDirection::SendOnly));
    assert!(t.receiver.track.muted() && !t.stopped);
}

#[test]
fn a_data_channel_can_join_a_connection_that_had_only_media() {
    let mut p = Pair::new(peer(), peer());
    p.a.add_track(mic(), vec![]).unwrap();
    p.negotiate();
    p.until("connected", |p| p.a.connection_state() == PeerConnectionState::Connected && p.b.connection_state() == PeerConnectionState::Connected);
    let id = p.a.create_data_channel("late", DataChannelInit::default()).unwrap();
    p.negotiate();
    p.until("the late channel opens", |p| p.a.data_channel_state(id) == Some(DataChannelState::Open) && p.remote_channel("late").is_some());
    let pair = p.a.get_stats().entries.into_iter().find_map(|e| match e { RtcStatEntry::CandidatePair { state, nominated, .. } => Some((state, nominated)), _ => None });
    assert_eq!(pair, Some(("succeeded".to_string(), true)));
}

// ----- Data channels -----

#[test]
fn data_channel_options_are_checked_and_reach_the_peer() {
    let mut p = Pair::new(peer(), peer());
    let init = DataChannelInit::default;
    let long = "x".repeat(65_536);
    let refused = |r: Result<DataChannelId, RtcError>| r.unwrap_err();
    assert!(matches!(refused(p.a.create_data_channel(long.as_str(), init())), RtcError::TypeError(_)));
    assert!(matches!(refused(p.a.create_data_channel("", DataChannelInit { protocol: long, ..init() })), RtcError::TypeError(_)));
    assert!(matches!(refused(p.a.create_data_channel("", DataChannelInit { max_retransmits: Some(0), max_packet_life_time: Some(0), ..init() })), RtcError::TypeError(_)));
    assert!(matches!(refused(p.a.create_data_channel("", DataChannelInit { negotiated: true, ..init() })), RtcError::TypeError(_)));
    assert!(matches!(refused(p.a.create_data_channel("", DataChannelInit { negotiated: true, id: Some(65_535), ..init() })), RtcError::TypeError(_)));
    let fixed = |id| DataChannelInit { negotiated: true, id: Some(id), ..init() };
    let (na, nb) = (p.a.create_data_channel("fixed", fixed(0)).unwrap(), p.b.create_data_channel("fixed", fixed(0)).unwrap());
    assert!(matches!(refused(p.a.create_data_channel("", fixed(0))), RtcError::OperationError(_)));
    // How many streams there are shows when the connection is made.
    let beyond = p.a.create_data_channel("", fixed(65_534)).unwrap();

    // An id only means something on a negotiated channel.
    let lossy = p.a.create_data_channel("lossy", DataChannelInit { ordered: false, max_retransmits: Some(3), protocol: "game".into(), id: Some(9), ..init() }).unwrap();
    let timed = p.a.create_data_channel("timed", DataChannelInit { max_packet_life_time: Some(250), ..init() }).unwrap();
    let too_long = p.a.create_data_channel("y".repeat(65_535), init()).unwrap();
    assert_eq!(p.a.data_channel(lossy).unwrap().stream_id, None, "no id before the DTLS role is known");
    assert!(matches!(p.a.send_data_channel(lossy, DataChannelPayload::Text("x".into())), Err(RtcError::InvalidStateError(_))));
    p.negotiate();
    let ids: Vec<_> = [na, lossy, timed, too_long].iter().map(|c| p.a.data_channel(*c).unwrap().stream_id.unwrap()).collect();
    assert_eq!(ids, [0, 1, 3, 5], "the answerer is the DTLS client and has the even ones");
    p.until("they open", |p| [na, lossy, timed].iter().all(|c| p.a.data_channel_state(*c) == Some(DataChannelState::Open))
        && p.b.data_channel_state(nb) == Some(DataChannelState::Open) && p.remote_channel("timed").is_some() && p.remote_channel("lossy").is_some());
    let options = |name: &str| { let m = p.b.data_channel(p.remote_channel(name).unwrap()).unwrap(); (m.ordered, m.max_retransmits, m.max_packet_life_time, m.protocol.clone(), m.negotiated) };
    assert_eq!(options("lossy"), (false, Some(3), None, "game".into(), false));
    assert_eq!(options("timed"), (true, None, Some(250), String::new(), false));
    assert_eq!(p.remote_channel("fixed"), None, "a negotiated channel is not announced");
    assert_eq!(p.a.data_channel_state(too_long), Some(DataChannelState::Closed), "a label no open message can hold");
    assert_eq!(p.a.data_channel_state(beyond), Some(DataChannelState::Closed), "a stream the connection does not have");
    assert!(matches!(refused(p.a.create_data_channel("", fixed(1_024))), RtcError::OperationError(_)));

    // Both empty forms survive, and the kinds stay apart.
    let sent = [DataChannelPayload::Text(String::new()), DataChannelPayload::Binary(Vec::new()), DataChannelPayload::Text("é".into()), DataChannelPayload::Binary(vec![0])];
    for m in &sent { p.a.send_data_channel(na, m.clone()).unwrap(); }
    p.until("messages arrive", |p| messages(&p.ev_b, nb).len() == sent.len());
    assert_eq!(messages(&p.ev_b, nb), sent);
    assert_eq!(p.a.max_message_size(), 262_144);
    assert!(matches!(p.a.send_data_channel(na, DataChannelPayload::Binary(vec![0; 262_145])), Err(RtcError::TypeError(_))));
}

#[test]
fn max_message_size_respects_the_peer_and_the_rfc_default() {
    let mut a = peer();
    a.create_data_channel("d", DataChannelInit::default()).unwrap();
    let offer = a.create_offer().unwrap().sdp;
    for (line, limit) in [("", 65_536), ("a=max-message-size:32768\r\n", 32_768),
                          ("a=max-message-size:0\r\n", 262_144), ("a=max-message-size:524288\r\n", 262_144)] {
        let mut b = peer();
        let sdp = offer.replace("a=max-message-size:262144\r\n", line);
        b.set_remote_description(desc(SdpType::Offer, &sdp)).unwrap();
        assert_eq!(b.max_message_size(), 65_536, "until the offer is answered");
        b.set_local_description(desc(SdpType::Answer, "")).unwrap();
        assert_eq!(b.max_message_size(), limit);
    }
}

#[test]
fn channels_close_when_the_answer_refuses_the_data_section() {
    let (mut a, mut b) = (peer(), peer());
    a.add_track(mic(), vec![]).unwrap();
    let id = a.create_data_channel("unwanted", DataChannelInit::default()).unwrap();
    a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    b.set_remote_description(a.local_description().unwrap().clone()).unwrap();
    let answer = b.create_answer().unwrap().sdp.replace("m=application 9 ", "m=application 0 ").replace("BUNDLE 0 1", "BUNDLE 0");
    a.poll_events();
    a.set_remote_description(desc(SdpType::Answer, &answer)).unwrap();
    let events = a.poll_events();
    assert_eq!((a.data_channel_state(id), states(&events, id)), (Some(DataChannelState::Closed), vec![DataChannelState::Closed]));
    assert_eq!(count(&events, |e| matches!(e, RtcEvent::NegotiationNeeded)), 0);
    // A new channel asks again.
    a.create_data_channel("again", DataChannelInit::default()).unwrap();
    assert!(asks_negotiation(&mut a));
}

#[test]
fn closing_delivers_what_was_sent_and_frees_the_id() {
    let (mut p, id, remote) = Pair::with_channel(peer(), peer());
    let stream = p.a.data_channel(id).unwrap().stream_id;
    let sent: Vec<_> = (0..200).map(|i| DataChannelPayload::Text(format!("{i}:{}", "z".repeat(1_000)))).collect();
    for m in &sent { p.a.send_data_channel(id, m.clone()).unwrap(); }
    p.a.close_data_channel(id);
    assert_eq!(p.a.data_channel_state(id), Some(DataChannelState::Closing), "at once, for script");
    assert!(matches!(p.a.send_data_channel(id, DataChannelPayload::Text("x".into())), Err(RtcError::InvalidStateError(_))));
    p.until("both ends close", |p| p.a.data_channel_state(id) == Some(DataChannelState::Closed) && p.b.data_channel_state(remote) == Some(DataChannelState::Closed));
    assert_eq!(messages(&p.ev_b, remote), sent);
    assert_eq!(states(&p.ev_a, id), [DataChannelState::Open, DataChannelState::Closed]);
    assert_eq!(states(&p.ev_b, remote), [DataChannelState::Open, DataChannelState::Closing, DataChannelState::Closed]);

    let again = p.a.create_data_channel("again", DataChannelInit::default()).unwrap();
    assert_eq!(p.a.data_channel(again).unwrap().stream_id, stream);
    p.until("the next channel opens on the same stream", |p| p.a.data_channel_state(again) == Some(DataChannelState::Open) && p.remote_channel("again").is_some());
    let remote = p.remote_channel("again").unwrap();
    p.b.send_data_channel(remote, DataChannelPayload::Text("hi".into())).unwrap();
    p.until("and works", |p| messages(&p.ev_a, again).len() == 1);
}

#[test]
fn a_burst_larger_than_the_command_queue_arrives_whole() {
    let (mut p, id, remote) = Pair::with_channel(peer(), peer());
    let n = 5_000u32;
    for i in 0..n { p.a.send_data_channel(id, DataChannelPayload::Binary(i.to_be_bytes().to_vec())).unwrap(); }
    p.until("all of it arrives", |p| messages(&p.ev_b, remote).len() == n as usize);
    let got = messages(&p.ev_b, remote);
    assert!(got.iter().zip(0..n).all(|(m, i)| *m == DataChannelPayload::Binary(i.to_be_bytes().to_vec())), "in order");
    p.until("and is acknowledged", |p| p.a.data_channel_buffered_amount(id) == 0);
}

#[test]
fn closing_a_connection_does_not_wait_and_tells_the_peer() {
    let (mut p, id, remote) = Pair::with_channel(peer(), peer());
    for _ in 0..1_000 { p.a.send_data_channel(id, DataChannelPayload::Binary(vec![1; 1_000])).unwrap(); }
    let start = Instant::now();
    p.a.close();
    assert!(start.elapsed() < Duration::from_millis(100));
    assert_eq!((p.a.signaling_state(), p.a.connection_state(), p.a.data_channel_state(id)), (Closed, PeerConnectionState::Closed, Some(DataChannelState::Closed)));
    assert!(p.a.poll_events().is_empty());
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.b.data_channel_state(remote) != Some(DataChannelState::Closed) {
        p.ev_b.extend(p.b.poll_events());
        assert!(Instant::now() < deadline, "the peer's channel closes with the connection");
        thread::sleep(Duration::from_millis(2));
    }
    assert!(matches!(p.a.create_data_channel("x", DataChannelInit::default()), Err(RtcError::InvalidStateError(_))));
}

// ----- Certificates -----

#[test]
fn a_certificate_without_a_sha_256_fingerprint_is_never_trusted() {
    let mut pair = Pair::new(peer(), peer());
    pair.a.create_data_channel("d", DataChannelInit::default()).unwrap();
    pair.a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    let weak = pair.a.local_description().unwrap().sdp.replace("a=fingerprint:sha-256 ", "a=fingerprint:sha-1 ");
    pair.b.set_remote_description(desc(SdpType::Offer, &weak)).unwrap();
    pair.b.set_local_description(desc(SdpType::Answer, "")).unwrap();
    pair.a.set_remote_description(pair.b.local_description().unwrap().clone()).unwrap();
    pair.until("the side that cannot tell its peer gives up", |p| p.b.connection_state() == PeerConnectionState::Failed);
    assert_ne!(pair.a.connection_state(), PeerConnectionState::Connected);
}

#[test]
fn another_certificate_takes_an_ice_restart_and_then_starts_over() {
    let (mut pair, old, _) = Pair::with_channel(peer(), peer());
    // The same ICE generation with another certificate is someone in the middle.
    pair.a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    pair.b.set_remote_description(pair.a.local_description().unwrap().clone()).unwrap();
    let answer = pair.b.create_answer().unwrap().sdp;
    let swapped = answer.replace(value(&answer, "a=fingerprint:sha-256 "), &vec!["AB"; 32].join(":"));
    assert!(matches!(pair.a.set_remote_description(desc(SdpType::Answer, &swapped)), Err(RtcError::InvalidAccessError(_))));
    pair.a.set_remote_description(desc(SdpType::Answer, &answer)).unwrap();

    // Another callee takes over.
    let mut first = std::mem::replace(&mut pair.b, peer());
    (pair.ev_a, pair.ev_b) = Default::default();
    pair.a.restart_ice();
    let new = pair.b.create_data_channel("back", DataChannelInit::default()).unwrap();
    pair.negotiate();
    assert!(!first.poll_events().iter().any(|e| matches!(e, RtcEvent::DataChannelMessage { .. })));
    pair.until("the new callee's channel opens", |p| p.b.data_channel_state(new) == Some(DataChannelState::Open));
    assert_eq!(pair.a.data_channel_state(old), Some(DataChannelState::Closed));
    pair.b.send_data_channel(new, DataChannelPayload::Text("hello".into())).unwrap();
    pair.until("its message arrives", |p| p.ev_a.iter().any(|e| matches!(e, RtcEvent::DataChannelMessage { .. })));
}

#[test]
fn media_of_the_next_callee_arrives_after_a_handover() {
    if !common::sends_h264() { return; }
    let (track, mut n) = (cam(), 0);
    let callee = || {
        let mut pc = peer();
        pc.add_track(track.clone(), Vec::new()).unwrap();
        pc
    };
    let mut pair = Pair::new(peer(), callee());
    pair.a.add_transceiver(TrackKind::Video, TransceiverDirection::RecvOnly).unwrap();
    let mut heard: Vec<f64> = Vec::new();
    let mut callees = Vec::new();
    for _ in 0..2 {
        pair.negotiate();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            pair.pump();
            film(&track, n);
            n += 1;
            let stats = pair.a.stats(None);
            let ssrc = number(&stats, "inbound-rtp", "ssrc").filter(|s| !heard.contains(s));
            if ssrc.is_some() && number(&stats, "inbound-rtp", "framesDecoded").unwrap() > 0.0 {
                heard.extend(ssrc);
                break;
            }
            assert!(Instant::now() < deadline, "no video from callee {}: {stats:?}", heard.len() + 1);
            thread::sleep(Duration::from_millis(5));
        }
        pair.a.restart_ice();
        callees.push(std::mem::replace(&mut pair.b, callee()));
    }
}

// ----- The operations chain -----

#[test]
fn operations_run_one_after_another_each_in_its_own_task() {
    let mut pc = peer();
    let line = "candidate:1 1 udp 1 192.0.2.1 9 typ host";
    let candidate = |candidate: &str, mid: Option<&str>| Operation::AddIceCandidate(IceCandidateInit {
        candidate: candidate.into(), sdp_mid: mid.map(String::from), sdp_mline_index: None, username_fragment: None });
    let local = |sdp_type| Operation::SetLocalDescription { sdp_type, sdp: String::new() };
    let voice = pc.add_transceiver(TrackKind::Audio, TransceiverDirection::SendRecv).unwrap();
    let sender_id = pc.transceivers()[0].sender.id;
    let camera = cam();
    pc.register_track(&camera);
    // What fails without any work is known at once, if nothing runs before it.
    for op in [Operation::CreateAnswer, candidate("", None), candidate(line, Some("0")), local(Some(SdpType::Rollback)), Operation::SetRemoteDescription(rollback())] {
        assert!(matches!(pc.chain(op), Err(RtcError::InvalidStateError(_))));
    }
    assert!(matches!(pc.chain(candidate(line, None)), Err(RtcError::TypeError(_))));
    assert!(matches!(pc.chain(Operation::ReplaceTrack { sender_id, track: Some(camera.id()) }), Err(RtcError::TypeError(_))));
    assert!(!pc.has_pending_operations() || pc.poll_events().len() == 1, "the chain is still empty");

    let done = |pc: &mut RtcPeerConnection| -> (Vec<RtcEvent>, Option<(u64, Result<OperationResult, RtcError>)>) {
        let mut events = pc.poll_events();
        assert!(!events.iter().any(|e| matches!(e, RtcEvent::OperationDone { .. })), "it comes after the tasks that were queued before");
        events.extend(pc.run_operation());
        let last = events.iter().position(|e| matches!(e, RtcEvent::OperationDone { .. })).map(|at| match events.remove(at) {
            RtcEvent::OperationDone { id, result } => (id.0, result),
            _ => unreachable!(),
        });
        (events, last)
    };
    pc.set_transceiver_direction(voice, TransceiverDirection::SendOnly).unwrap();
    let ids = [pc.chain(Operation::CreateOffer(OfferOptions::default())), pc.chain(local(None)), pc.chain(Operation::CreateAnswer)].map(|id| id.unwrap().0);
    let (events, Some((id, Ok(OperationResult::Description(offer))))) = done(&mut pc) else { panic!("no offer") };
    assert!((events.len(), id, offer.sdp_type, pc.signaling_state()) == (0, ids[0], SdpType::Offer, Stable), "nothing asks for negotiation while the chain is in use");
    let (events, result) = done(&mut pc);
    assert!(matches!(events[..], [RtcEvent::SignalingStateChange(HaveLocalOffer)]));
    assert_eq!(result, Some((ids[1], Ok(OperationResult::Done))));
    assert_eq!(pc.local_description().unwrap().sdp, offer.sdp, "the offer made before it");
    assert!(matches!(done(&mut pc).1, Some((id, Err(RtcError::InvalidStateError(_)))) if id == ids[2]), "the state counts that its turn finds");

    // An offer that meets our own: script sees every state in between.
    let mut other = peer();
    other.add_transceiver(TrackKind::Video, TransceiverDirection::SendRecv).unwrap();
    other.set_local_description(desc(SdpType::Offer, "")).unwrap();
    pc.chain(Operation::SetRemoteDescription(other.local_description().unwrap().clone())).unwrap();
    pc.chain(local(None)).unwrap();
    let news = |events: Vec<RtcEvent>| events.into_iter().filter(|e| !matches!(e, RtcEvent::IceGatheringStateChange(_) | RtcEvent::IceCandidate(_))).collect::<Vec<_>>();
    let (events, result) = done(&mut pc);
    assert!(matches!(news(events)[..], [RtcEvent::SignalingStateChange(Stable)]) && result.is_none() && pc.signaling_state() == Stable);
    let (events, result) = done(&mut pc);
    assert!(matches!(news(events)[..], [RtcEvent::SignalingStateChange(HaveRemoteOffer), RtcEvent::Track { .. }]) && result.is_some());
    let (events, result) = done(&mut pc);
    assert!(matches!(news(events)[..], [RtcEvent::SignalingStateChange(Stable), RtcEvent::NegotiationNeeded]) && result.is_some(), "the voice is still to be offered");
    assert!(!pc.has_pending_operations() && pc.confirm_negotiation_needed());

    pc.chain(Operation::ReplaceTrack { sender_id, track: None }).unwrap();
    assert!(!pc.confirm_negotiation_needed(), "not while the chain is in use");
    let (events, _) = done(&mut pc);
    assert!(matches!(news(events)[..], [RtcEvent::NegotiationNeeded]));
    pc.chain(Operation::ReplaceTrack { sender_id, track: None }).unwrap();
    pc.close();
    assert!(!pc.has_pending_operations() && pc.run_operation().is_empty() && pc.poll_events().is_empty(), "a closed connection settles nothing");
    assert!(matches!(pc.chain(Operation::CreateOffer(OfferOptions::default())), Err(RtcError::InvalidStateError(_))));
}

// ----- Configuration -----

#[test]
fn configuration_changes_reach_the_next_offer() {
    let certificate = RtcCertificate::generate(None).unwrap();
    assert_eq!(certificate.expires().fract(), 0.0);
    let stale = RtcConfiguration { certificates: vec![RtcCertificate::generate(Some(0)).unwrap()], ..Default::default() };
    let refused = RtcPeerConnection::new(ORIGIN, stale, RtcPolicyConfig::for_loopback_tests(), true).err();
    assert!(matches!(refused, Some(RtcError::InvalidAccessError(_))));

    let config = RtcConfiguration { certificates: vec![certificate.clone()], bundle_policy: BundlePolicy::MaxBundle, ..Default::default() };
    let mut pc = peer_with(config.clone());
    pc.create_data_channel("d", DataChannelInit::default()).unwrap();
    pc.set_configuration(RtcConfiguration { ice_candidate_pool_size: 2, ..config.clone() }).unwrap();
    assert_eq!((pc.configuration().ice_candidate_pool_size, &pc.configuration().certificates), (2, &config.certificates));
    let offer = |pc: &mut RtcPeerConnection| pc.create_offer().unwrap().sdp;
    let first = offer(&mut pc);
    let shown = certificate.fingerprints();
    assert_eq!((shown[0].0, shown[0].1.to_uppercase().as_str()), ("sha-256", value(&first, "a=fingerprint:sha-256 ")));
    pc.set_local_description(desc(SdpType::Offer, &first)).unwrap();

    let now = RtcConfiguration { ice_candidate_pool_size: 2, ..config };
    for change in [
        RtcConfiguration { ice_candidate_pool_size: 3, ..now.clone() }, RtcConfiguration { bundle_policy: BundlePolicy::Balanced, ..now.clone() },
        RtcConfiguration { certificates: vec![RtcCertificate::generate(None).unwrap()], ..now.clone() },
    ] { assert!(matches!(pc.set_configuration(change), Err(RtcError::InvalidModificationError(_)))); }
    let servers = |url: &str| RtcConfiguration { ice_servers: vec![IceServerConfig { urls: vec![url.into()], ..Default::default() }], certificates: Vec::new(), ..now.clone() };
    assert!(matches!(pc.set_configuration(servers("http:x")), Err(RtcError::SyntaxError(_))));
    pc.set_configuration(now.clone()).unwrap();
    let ufrag = value(&first, "a=ice-ufrag:");
    assert_eq!(value(&offer(&mut pc), "a=ice-ufrag:"), ufrag);
    pc.set_configuration(servers("stun:127.0.0.1:9")).unwrap();
    assert_eq!(pc.configuration().ice_servers.len(), 1);
    assert_ne!(value(&offer(&mut pc), "a=ice-ufrag:"), ufrag, "other servers are asked for another ICE generation");
    pc.close();
    assert!(matches!(pc.set_configuration(now), Err(RtcError::InvalidStateError(_))));
}

#[test]
fn servers_that_give_no_candidate_are_reported() {
    // A server that turns everyone away.
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    let turn = format!("turn:{}", server.local_addr().unwrap());
    let refusing = thread::spawn(move || {
        let mut buf = [0u8; 2048];
        server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (_, from) = server.recv_from(&mut buf).unwrap();
        server.send_to(&Relay::packet(0x0113, &buf[8..20], &[(0x0009, [&[0u8, 0, 4, 3][..], b"Forbidden"].concat())]), from).unwrap();
    });
    let servers = ice_servers(vec![turn.clone(), "turns:turn.example.org".into(), "stuns:stun.example.org".into()]);
    let mut pc = peer_with(RtcConfiguration { ice_servers: servers, ..Default::default() });
    pc.create_data_channel("d", DataChannelInit::default()).unwrap();
    pc.set_local_description(desc(SdpType::Offer, "")).unwrap();
    let mut errors = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    while pc.ice_gathering_state() != IceGatheringState::Complete {
        errors.extend(pc.poll_events().into_iter().filter_map(|e| match e {
            RtcEvent::IceCandidateError { address, port, url, error_code, error_text } => Some((url, error_code, address.is_some(), port != 0, error_text)),
            _ => None,
        }));
        assert!(Instant::now() < deadline, "a refusal is an answer");
        thread::sleep(Duration::from_millis(2));
    }
    refusing.join().unwrap();
    errors.sort();
    let told: Vec<(&str, u16, bool, bool)> = errors.iter().map(|(url, code, address, port, _)| (url.as_str(), *code, *address, *port)).collect();
    assert_eq!(told, [("stuns:stun.example.org", 701, false, false), (turn.as_str(), 403, true, true), ("turns:turn.example.org?transport=tcp", 701, false, false)]);
    assert_eq!(errors[1].4, "Forbidden");
}

// ----- Transports -----

#[test]
fn transports_tell_what_they_do() {
    let mut pc = peer();
    let voice = pc.add_transceiver(TrackKind::Audio, TransceiverDirection::SendRecv).unwrap();
    pc.create_data_channel("d", DataChannelInit::default()).unwrap();
    let offer = pc.create_offer().unwrap();
    assert!(pc.sctp_transport().is_none() && !pc.has_transport(voice) && pc.local_ice_parameters().is_none() && pc.ice_role() == "unknown");
    pc.set_local_description(offer.clone()).unwrap();
    let sctp = pc.sctp_transport().unwrap();
    assert_eq!((sctp.state, sctp.max_message_size, sctp.max_channels), (SctpTransportState::Connecting, 65_536, None));
    assert_eq!(pc.ice_role(), "unknown", "until there is an answer");
    assert!(pc.has_transport(voice) && pc.remote_ice_parameters().is_none() && pc.selected_candidate_pair().is_none());
    assert_eq!(pc.local_ice_parameters().unwrap().username_fragment, value(&offer.sdp, "a=ice-ufrag:"));
    pc.set_local_description(rollback()).unwrap();
    assert!(pc.sctp_transport().is_none() && !pc.has_transport(voice));

    let (mut p, ..) = Pair::with_channel(pc, peer());
    for (pc, events, role) in [(&p.a, &p.ev_a, "controlling"), (&p.b, &p.ev_b, "controlled")] {
        let sctp = pc.sctp_transport().unwrap();
        assert_eq!((sctp.state, sctp.max_channels, pc.ice_role()), (SctpTransportState::Connected, Some(1024), role));
        assert_eq!((pc.dtls_transport_state(), pc.remote_certificates().len()), (DtlsTransportState::Connected, 1));
        let dtls: Vec<_> = events.iter().filter_map(|e| match e { RtcEvent::DtlsStateChange(s) => Some(*s), _ => None }).collect();
        assert_eq!(dtls, [DtlsTransportState::Connecting, DtlsTransportState::Connected]);
        let ice: Vec<_> = events.iter().filter_map(|e| match e { RtcEvent::IceConnectionStateChange(s) => Some(*s), _ => None }).collect();
        assert_eq!(ice, [IceConnectionState::Checking, IceConnectionState::Connected]);
        assert!(count(events, |e| matches!(e, RtcEvent::SelectedCandidatePairChange)) > 0);
    }
    let (a, b) = (p.a.selected_candidate_pair().unwrap(), p.b.selected_candidate_pair().unwrap());
    assert_eq!((&a.local.init.candidate, &a.remote.init.candidate), (&b.remote.init.candidate, &b.local.init.candidate));
    assert_eq!((p.a.local_ice_candidates(), p.a.remote_ice_candidates()), (p.b.remote_ice_candidates(), p.b.local_ice_candidates()));
    assert_eq!((a.local.fields.kind, a.local.fields.address.as_deref()), (Some("host"), Some("127.0.0.1")));
    p.b.close();
    assert_eq!(p.b.sctp_transport().unwrap().state, SctpTransportState::Closed);
    p.ev_a.clear();
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.a.sctp_transport().unwrap().state != SctpTransportState::Closed {
        p.ev_a.extend(p.a.poll_events());
        assert!(Instant::now() < deadline, "the peer is gone");
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(p.a.dtls_transport_state(), DtlsTransportState::Closed);
    assert_eq!(p.a.remote_certificates().len(), 1);
}

#[test]
fn an_address_that_only_the_checks_found_is_not_told() {
    let (mut a, mut b) = (peer(), peer());
    a.create_data_channel("d", DataChannelInit::default()).unwrap();
    exchange(&mut a, &mut b);
    let deadline = Instant::now() + Duration::from_secs(5);
    while b.selected_candidate_pair().is_none() {
        carry(&mut b, &mut a, &mut Vec::new());
        a.poll_events();
        assert!(Instant::now() < deadline, "no pair");
        thread::sleep(Duration::from_millis(2));
    }
    let remote = b.selected_candidate_pair().unwrap().remote;
    assert_eq!((remote.init.candidate.as_str(), remote.fields.kind, remote.fields.address), ("", Some("prflx"), None));
    let stats = b.stats(None);
    let known = stats.iter().find(|s| s.kind == "remote-candidate").unwrap();
    assert!(known.get("address").is_none() && known.get("candidateType") == Some(&StatsValue::Text("prflx".into())));
}

#[test]
fn a_peer_shows_one_of_the_certificates_it_named() {
    let certificates = || vec![RtcCertificate::generate(None).unwrap(), RtcCertificate::generate(None).unwrap()];
    let (ours, theirs) = (certificates(), certificates());
    let with = |certificates: &[RtcCertificate]| peer_with(RtcConfiguration { certificates: certificates.to_vec(), ..Default::default() });
    let (pair, ..) = Pair::with_channel(with(&ours), with(&theirs));
    for (pc, certificates) in [(&pair.a, &ours), (&pair.b, &theirs)] {
        let sdp = &pc.local_description().unwrap().sdp;
        let named: Vec<_> = sdp.lines().filter_map(|l| l.strip_prefix("a=fingerprint:sha-256 ")).map(str::to_lowercase).collect();
        assert_eq!(named, certificates.iter().map(|c| c.fingerprints()[0].1.clone()).collect::<Vec<_>>());
    }
}

#[test]
fn both_sides_hear_why_a_certificate_was_refused() {
    let mut pair = Pair::new(peer(), peer());
    pair.a.create_data_channel("d", DataChannelInit::default()).unwrap();
    pair.a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    let offer = pair.a.local_description().unwrap().sdp.clone();
    let shown = value(&offer, "a=fingerprint:sha-256 ");
    let wrong = format!("{}{}", &shown[..shown.len() - 1], if shown.ends_with('0') { '1' } else { '0' });
    pair.b.set_remote_description(desc(SdpType::Offer, &offer.replace(shown, &wrong))).unwrap();
    pair.b.set_local_description(desc(SdpType::Answer, "")).unwrap();
    pair.a.set_remote_description(pair.b.local_description().unwrap().clone()).unwrap();
    let error = |events: &[RtcEvent]| events.iter().find_map(|e| match e { RtcEvent::DtlsError(why) => Some(*why), _ => None });
    pair.until("both sides fail", |p| error(&p.ev_a).is_some() && error(&p.ev_b).is_some());
    assert_eq!((error(&pair.ev_b), error(&pair.ev_a)), (Some(DtlsFailure::Fingerprint), Some(DtlsFailure::Dtls { received_alert: Some(42) })));
    assert_eq!((pair.a.connection_state(), pair.b.connection_state()), (PeerConnectionState::Failed, PeerConnectionState::Failed));
}

// ----- Senders -----

fn layers(rids: &[&str]) -> TransceiverInit {
    TransceiverInit { send_encodings: rids.iter().map(|rid| RtpEncoding { rid: Some(rid.to_string()), ..Default::default() }).collect(), ..Default::default() }
}

/// An answer that takes simulcast `layers` of the first section.
fn taking(answer: &str, layers: &str) -> String {
    let rids: String = layers.split(';').map(|rid| format!("a=rid:{rid} recv\r\n")).collect();
    answer.replacen("a=rtcp-mux\r\n", &format!("a=rtcp-mux\r\n{rids}a=simulcast:recv {layers}\r\n"), 1)
}

#[test]
fn sender_parameters_change_within_a_task_and_only_the_limits() {
    let mut pc = peer();
    let id = pc.add_transceiver_with(TrackKind::Video, Some(cam()), layers(&["lo", "hi"])).unwrap();
    let sender = pc.transceivers()[0].sender.id;
    let given = pc.sender_parameters(sender).unwrap();
    assert_eq!(given.encodings.iter().map(|e| e.scale_resolution_down_by).collect::<Vec<_>>(), [Some(2.0), Some(1.0)]);
    assert_eq!(pc.sender_parameters(sender).as_ref(), Some(&given), "the same within a task");
    let mut other = given.clone();
    other.transaction_id.push('x');
    let mut renamed = given.clone();
    renamed.encodings[0].rid = Some("mid".into());
    let mut fewer = given.clone();
    fewer.encodings.pop();
    let mut unknown = given.clone();
    unknown.encodings[0].codec = Some(RtpCodecCapability { mime_type: "video/none".into(), ..rtp_capabilities(TrackKind::Video).codecs[0].clone() });
    for bad in [other, renamed, fewer, unknown] { assert!(matches!(pc.set_sender_parameters(sender, bad), Err(RtcError::InvalidModificationError(_)))); }
    let mut limited = given.clone();
    (limited.encodings[0].active, limited.encodings[1].max_bitrate) = (false, Some(90_000));
    pc.set_sender_parameters(sender, limited.clone()).unwrap();
    pc.set_sender_parameters(sender, limited.clone()).expect("again in the same task");
    assert_eq!(pc.sender_parameters(sender).unwrap().transaction_id, given.transaction_id);
    pc.poll_events();
    assert!(matches!(pc.set_sender_parameters(sender, limited.clone()), Err(RtcError::InvalidStateError(_))), "what was set is spent a task later");
    let after = pc.sender_parameters(sender).unwrap();
    assert!(after.encodings == limited.encodings && after.transaction_id != given.transaction_id);
    pc.poll_events();
    pc.set_sender_parameters(sender, after.clone()).expect("tasks queued before getParameters come first");
    pc.run_operation();
    assert!(matches!(pc.set_sender_parameters(sender, after), Err(RtcError::InvalidStateError(_))), "a task later");
    pc.set_transceiver_direction(id, TransceiverDirection::Stopped).unwrap();
    let last = pc.sender_parameters(sender).unwrap();
    assert!(matches!(pc.set_sender_parameters(sender, last), Err(RtcError::InvalidStateError(_))));
}

#[test]
fn a_receiver_keeps_the_last_delay_it_could_take() {
    let mut pc = peer();
    pc.add_transceiver(TrackKind::Audio, TransceiverDirection::RecvOnly).unwrap();
    let id = pc.transceivers()[0].receiver.id;
    for (target, kept) in [(Some(4_000.0), Some(4_000.0)), (Some(4_000.5), Some(4_000.0)), (Some(0.0), Some(0.0)), (Some(-1.0), Some(0.0)), (Some(f64::NAN), Some(0.0)), (None, None)] {
        assert_eq!(pc.set_jitter_buffer_target(id, target).is_ok(), target == kept, "{target:?}");
        assert_eq!(pc.transceivers()[0].receiver.jitter_buffer_target, kept);
    }
}

#[test]
fn codec_preferences_order_and_limit_what_both_sides_name() {
    let formats = |sdp: &str| value(sdp, "m=video 9 UDP/TLS/RTP/SAVPF ").split(' ').count();
    let capabilities = rtp_capabilities(TrackKind::Video).codecs;
    let (repair, codecs): (Vec<_>, Vec<_>) = capabilities.into_iter().partition(|c| c.mime_type == "video/rtx");
    let (mut a, mut b) = (peer(), peer());
    let id = a.add_transceiver(TrackKind::Video, TransceiverDirection::SendRecv).unwrap();
    let all = a.create_offer().unwrap().sdp;
    assert_eq!(formats(&all), codecs.len() * 2);
    assert!(matches!(a.set_codec_preferences(id, repair.clone()), Err(RtcError::InvalidModificationError(_))));
    assert!(matches!(a.set_codec_preferences(id, rtp_capabilities(TrackKind::Audio).codecs), Err(RtcError::InvalidModificationError(_))));
    a.set_codec_preferences(id, vec![codecs[1].clone(), repair[0].clone(), codecs[0].clone()]).unwrap();
    let offer = a.create_offer().unwrap().sdp;
    assert_eq!(formats(&offer), 4);
    let parameters: Vec<&str> = offer.lines().filter(|l| l.contains("profile-level-id")).map(|l| l.split_once(' ').unwrap().1).collect();
    assert_eq!(parameters, [codecs[1].sdp_fmtp_line.as_deref().unwrap(), codecs[0].sdp_fmtp_line.as_deref().unwrap()]);
    a.set_local_description(desc(SdpType::Offer, &offer)).unwrap();
    b.set_remote_description(desc(SdpType::Offer, &offer)).unwrap();
    b.set_codec_preferences(b.transceivers()[0].id, vec![codecs[0].clone()]).unwrap();
    let answer = b.create_answer().unwrap();
    assert_eq!(formats(&answer.sdp), 1, "without a repair codec among the preferences none is named");
    b.set_local_description(answer.clone()).unwrap();
    a.set_remote_description(answer).unwrap();
    let sends = a.sender_parameters(a.transceivers()[0].sender.id).unwrap().codecs;
    assert_eq!(sends.iter().map(|c| &c.codec).collect::<Vec<_>>(), [&codecs[0]]);
    a.set_codec_preferences(id, Vec::new()).unwrap();
    assert_eq!(formats(&a.create_offer().unwrap().sdp), codecs.len() * 2);
}

#[test]
fn simulcast_layers_follow_the_descriptions() {
    let rids = |pc: &RtcPeerConnection| pc.transceivers()[0].sender.encodings.iter().map(|e| e.parameters.rid.clone().unwrap_or_default()).collect::<Vec<_>>();
    let mut pair = Pair::new(peer(), peer());
    pair.a.add_transceiver_with(TrackKind::Video, Some(cam()), layers(&["q", "h", "f"])).unwrap();
    pair.a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    let offer = pair.a.local_description().unwrap().clone();
    assert_eq!(value(&offer.sdp, "a=simulcast:"), "send q;h;f");
    assert!(!offer.sdp.contains("a=ssrc:"), "layers are known by their names");
    pair.b.set_remote_description(offer).unwrap();
    pair.b.set_local_description(desc(SdpType::Answer, "")).unwrap();
    let answer = pair.b.local_description().unwrap().sdp.clone();
    pair.a.set_remote_description(desc(SdpType::Pranswer, &taking(&answer, "f;q"))).unwrap();
    assert_eq!(rids(&pair.a), ["q", "h", "f"], "only an answer settles it");
    pair.a.set_remote_description(desc(SdpType::Answer, &taking(&answer, "f;q"))).unwrap();
    assert_eq!(rids(&pair.a), ["q", "f"]);

    // A remote offer can ask for layers. Taken back, it leaves the sender as it was.
    let mut pc = peer();
    pc.add_track(cam(), Vec::new()).unwrap();
    let ssrc = pc.transceivers()[0].sender.encodings[0].ssrc;
    let asks = taking(&pair.b.create_offer().unwrap().sdp, "x;y");
    pc.set_remote_description(desc(SdpType::Offer, &asks)).unwrap();
    assert_eq!(rids(&pc), ["x", "y"]);
    pc.set_remote_description(rollback()).unwrap();
    assert_eq!((rids(&pc), pc.transceivers()[0].sender.encodings[0].ssrc), (vec![String::new()], ssrc));
    // A peer without simulcast gets the first layer.
    let mut plain = peer();
    plain.add_transceiver_with(TrackKind::Video, None, layers(&["a", "b"])).unwrap();
    exchange(&mut plain, &mut peer());
    assert_eq!(rids(&plain), ["a"]);
}

#[test]
fn every_layer_is_sent_at_its_size_and_counted() {
    if !common::sends_h264() { return; }
    let track = cam();
    let mut pair = Pair::new(peer(), peer());
    pair.a.add_transceiver_with(TrackKind::Video, Some(track.clone()), layers(&["lo", "hi"])).unwrap();
    pair.a.add_track(mic(), Vec::new()).unwrap();
    pair.a.set_local_description(desc(SdpType::Offer, "")).unwrap();
    pair.b.set_remote_description(pair.a.local_description().unwrap().clone()).unwrap();
    pair.b.set_local_description(desc(SdpType::Answer, "")).unwrap();
    let answer = taking(&pair.b.local_description().unwrap().sdp, "lo;hi");
    pair.a.set_remote_description(desc(SdpType::Answer, &answer)).unwrap();
    let outbound = |pc: &RtcPeerConnection, selector| -> Vec<(String, f64, f64)> {
        pc.stats(selector).iter().filter(|s| s.kind == "outbound-rtp").filter_map(|s| match (s.get("rid"), s.get("frameWidth"), s.get("framesEncoded")) {
            (Some(StatsValue::Text(rid)), Some(StatsValue::Number(width)), Some(StatsValue::Number(frames))) => Some((rid.clone(), *width, *frames)),
            _ => None,
        }).collect()
    };
    let video = Some(StatsSelector::Sender(pair.a.transceivers()[0].sender.id));
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut n = 0;
    loop {
        pair.pump();
        film(&track, n);
        n += 1;
        let sent = outbound(&pair.a, video);
        if let [(lo, small, some), (hi, large, more)] = &sent[..] {
            if *some > 2.0 && *more > 2.0 {
                assert_eq!((lo.as_str(), *small, hi.as_str(), *large), ("lo", 32.0, "hi", 64.0));
                break;
            }
        }
        assert!(Instant::now() < deadline, "layers sent: {sent:?}");
        thread::sleep(Duration::from_millis(5));
    }
    // A selector gives the streams of one sender and what they refer to.
    let (all, some) = (pair.a.stats(None), pair.a.stats(video));
    let kinds = |stats: &[RtcStats]| { let mut k: Vec<_> = stats.iter().map(|s| s.kind).collect(); k.sort(); k.dedup(); k };
    for kind in ["candidate-pair", "certificate", "codec", "local-candidate", "media-source", "outbound-rtp", "peer-connection", "remote-candidate", "transport"] {
        assert!(kinds(&all).contains(&kind), "{kind} in {:?}", kinds(&all));
    }
    assert!(!kinds(&some).contains(&"peer-connection") && kinds(&some).contains(&"transport"));
    let outbound_of = |stats: &[RtcStats]| stats.iter().filter(|s| s.kind == "outbound-rtp").count();
    assert_eq!((outbound_of(&all), outbound_of(&some)), (3, 2));
    for s in &all {
        for (name, v) in s.members.iter().filter(|(n, _)| n.ends_with("Id")) {
            let StatsValue::Text(id) = v else { panic!("{name}") };
            assert!(all.iter().any(|o| o.id == *id), "{}.{name} names {id}, which is not there", s.kind);
        }
    }
    let shared = pair.a.transceivers()[0].sender.track.as_ref().unwrap().id();
    assert_eq!(pair.a.stats_selector(shared), Ok(video.unwrap()));
    assert!(matches!(pair.a.stats_selector(cam().id()), Err(RtcError::InvalidAccessError(_))));
}

#[test]
fn a_camera_keeps_to_the_level_of_the_peer() {
    if !common::sends_h264() { return; }
    let track = cam();
    let mut pair = Pair::new(peer(), peer());
    pair.a.add_track(track.clone(), Vec::new()).unwrap();
    let mut n = 0;
    // Level 1 has 99 macroblocks in a picture and 1485 in a second.
    for (level, size, per_second) in [("0a", (176.0, 144.0), 15.0), ("1f", (352.0, 288.0), f64::INFINITY)] {
        pair.a.set_local_description(desc(SdpType::Offer, "")).unwrap();
        pair.b.set_remote_description(pair.a.local_description().unwrap().clone()).unwrap();
        pair.b.set_local_description(desc(SdpType::Answer, "")).unwrap();
        let answer = pair.b.local_description().unwrap().sdp.replace("42e033", &format!("42e0{level}"));
        assert!(answer.contains(&format!("profile-level-id=42e0{level}")));
        pair.a.set_remote_description(desc(SdpType::Answer, &answer)).unwrap();
        let (deadline, mut since) = (Instant::now() + Duration::from_secs(5), None);
        loop {
            pair.pump();
            let nv12 = yuv::synthetic_nv12(352, 288, n).unwrap();
            track.video_source().unwrap().push_frame(yuv::make_cpu_nv12_surface(n.into(), 0, 352, 288, nv12, None));
            n += 1;
            let (sent, taken) = (pair.a.stats(None), pair.b.stats(None));
            let frames = number(&sent, "outbound-rtp", "framesEncoded").unwrap_or_default();
            if (number(&taken, "inbound-rtp", "frameWidth"), number(&taken, "inbound-rtp", "frameHeight")) == (Some(size.0), Some(size.1)) {
                let (start, first) = *since.get_or_insert((Instant::now(), frames));
                let seconds = start.elapsed().as_secs_f64();
                assert!(frames - first <= seconds * per_second + 2.0, "{} pictures in {seconds} s", frames - first);
                if seconds > 0.3 && frames > first { break; }
            }
            assert!(Instant::now() < deadline, "no picture of {size:?}: {taken:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn a_receiver_names_the_source_it_hears() {
    if !common::sends_h264() { return; }
    let track = cam();
    let mut pair = Pair::new(peer(), peer());
    pair.a.add_track(track.clone(), Vec::new()).unwrap();
    let source = pair.a.transceivers()[0].sender.encodings[0].ssrc;
    pair.negotiate();
    let receiver = pair.b.transceivers()[0].receiver.id;
    assert!(pair.b.synchronization_sources(receiver).is_empty());
    let (deadline, mut n) = (Instant::now() + Duration::from_secs(5), 0);
    while pair.b.synchronization_sources(receiver).is_empty() {
        pair.pump();
        film(&track, n);
        n += 1;
        assert!(Instant::now() < deadline, "no source");
        thread::sleep(Duration::from_millis(5));
    }
    let heard = pair.b.synchronization_sources(receiver)[0];
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() * 1000.0;
    assert_eq!((heard.source, heard.audio_level), (source, None));
    assert!(heard.timestamp <= now && now - heard.timestamp < 5_000.0);
}
