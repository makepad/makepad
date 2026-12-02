//! The browser's offer read, and our answer written (RFC 8866, JSEP RFC 8829).
//!
//! We answer as an ICE-lite peer (RFC 8445) on one host candidate, DTLS
//! passive (the browser connects), everything bundled and RTCP muxed on
//! the one port. The camera answer takes one video section and
//! one H.264 format of it (packetization-mode 1, constrained baseline when
//! offered, then any baseline, then any); every other section is rejected
//! (port 0), as JSEP lets an answerer do. The session answer negotiates
//! an SCTP data channel and a bidirectional Opus stream.

use crate::media::{AudioParams, MidExt, VideoParams};
use std::collections::HashSet;
use std::fmt::Write;
use std::net::SocketAddr;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Codec {
    pub payload_type: u8,
    /// As written, e.g. "H264".
    pub name: String,
    pub clock: u32,
    pub channels: Option<u16>,
    pub fmtp: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Media {
    /// "video", "audio", "application", ...
    pub kind: String,
    pub port: u16,
    pub proto: String,
    pub formats: Vec<String>,
    pub mid: Option<String>,
    pub ice_ufrag: Option<String>,
    pub ice_pwd: Option<String>,
    /// (hash name, digest) of the browser's DTLS certificate.
    pub fingerprint: Option<(String, Vec<u8>)>,
    pub setup: Option<String>,
    pub codecs: Vec<Codec>,
    pub sctp_port: Option<u16>,
    pub rtcp_mux: bool,
    pub bundle_only: bool,
    pub direction: Option<String>,
    /// (extension ID, offered direction) for the RTP MID extension.
    pub mid_extension: Option<(u8, String)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Offer {
    /// Session-level attributes count for every section without its own.
    pub session: Media,
    pub media: Vec<Media>,
    pub bundle: Vec<String>,
    pub session_version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SdpError {
    /// No video section with H.264 in packetization-mode 1.
    NoH264,
    /// The video section has no ICE credentials or no DTLS fingerprint.
    NoSecurity,
    NoOpus,
    NoData,
    VideoUnsupported,
    InvalidSession,
}

const MID_URI: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";
const OPUS_FMTP: &str = "minptime=20;maxplaybackrate=16000;sprop-maxcapturerate=16000;stereo=0;sprop-stereo=0;useinbandfec=1;usedtx=0;maxaveragebitrate=32000";

fn fingerprint(value: &str) -> Option<(String, Vec<u8>)> {
    let (hash, hex) = value.trim().split_once(' ')?;
    let bytes: Option<Vec<u8>> = hex.trim().split(':').map(|b| u8::from_str_radix(b, 16).ok()).collect();
    Some((hash.to_ascii_lowercase(), bytes?))
}

/// Reads an offer; unknown lines are skipped.
pub fn parse_offer(text: &str) -> Offer {
    let mut offer = Offer::default();
    for line in text.lines().map(str::trim_end) {
        let Some((kind, value)) = line.split_once('=') else { continue };
        if kind == "o" {
            offer.session_version = value.split_whitespace().nth(2).and_then(|v| v.parse().ok()).unwrap_or(0);
        }
        if kind == "m" {
            let mut parts = value.split_whitespace();
            let kind = parts.next().unwrap_or_default().to_string();
            let port = parts.next().and_then(|p| p.split('/').next()?.parse().ok()).unwrap_or(0);
            let proto = parts.next().unwrap_or_default().to_string();
            let formats = parts.map(str::to_string).collect();
            offer.media.push(Media { kind, port, proto, formats, ..Media::default() });
            continue;
        }
        if kind != "a" {
            continue;
        }
        let session_level = offer.media.is_empty();
        let target = offer.media.last_mut().unwrap_or(&mut offer.session);
        let (name, arg) = value.split_once(':').unwrap_or((value, ""));
        match name {
            "mid" => target.mid = Some(arg.to_string()),
            "group" if session_level => {
                let mut group = arg.split_whitespace();
                if group.next() == Some("BUNDLE") { offer.bundle = group.map(str::to_owned).collect(); }
            }
            "bundle-only" => target.bundle_only = true,
            "sctp-port" => target.sctp_port = arg.parse().ok(),
            "rtcp-mux" => target.rtcp_mux = true,
            "sendrecv" | "sendonly" | "recvonly" | "inactive" => target.direction = Some(name.to_string()),
            "extmap" => {
                let mut words = arg.split_whitespace();
                if let (Some(id), Some(MID_URI)) = (words.next(), words.next()) {
                    let (id, direction) = id.split_once('/').unwrap_or((id, "sendrecv"));
                    if let Ok(id @ 1..=255) = id.parse::<u8>() {
                        target.mid_extension = Some((id, direction.to_owned()));
                    }
                }
            }
            "ice-ufrag" => target.ice_ufrag = Some(arg.to_string()),
            "ice-pwd" => target.ice_pwd = Some(arg.to_string()),
            "fingerprint" => target.fingerprint = fingerprint(arg),
            "setup" => target.setup = Some(arg.to_string()),
            "rtpmap" => {
                let Some((pt, codec)) = arg.split_once(' ') else { continue };
                let mut parts = codec.split('/');
                let (Ok(payload_type), Some(name)) = (pt.parse(), parts.next()) else { continue };
                let clock = parts.next().and_then(|c| c.parse().ok()).unwrap_or(0);
                let channels = parts.next().and_then(|n| n.parse().ok());
                target.codecs.push(Codec { payload_type, name: name.to_string(), clock, channels, ..Codec::default() });
            }
            "fmtp" => {
                let Some((pt, params)) = arg.split_once(' ') else { continue };
                if let Some(codec) = target.codecs.iter_mut().find(|c| pt.parse() == Ok(c.payload_type)) {
                    codec.fmtp = params.to_string();
                }
            }
            _ => {}
        }
    }
    offer
}

fn fmtp_value<'a>(fmtp: &'a str, key: &str) -> Option<&'a str> {
    fmtp.split(';').filter_map(|p| p.trim().split_once('=')).find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
}

/// How much we like an offered format: None when we cannot take it.
fn h264_rank(codec: &Codec) -> Option<u8> {
    if !codec.name.eq_ignore_ascii_case("H264") || fmtp_value(&codec.fmtp, "packetization-mode") != Some("1") {
        return None;
    }
    let profile = fmtp_value(&codec.fmtp, "profile-level-id").unwrap_or("42e01f").to_ascii_lowercase();
    Some(if profile.starts_with("42e0") {
        0
    } else if profile.starts_with("42") {
        1
    } else {
        2
    })
}

/// What we put in the answer about ourselves.
pub struct Local<'a> {
    pub ice_ufrag: &'a str,
    pub ice_pwd: &'a str,
    /// SHA-256 of our DTLS certificate.
    pub fingerprint: &'a [u8; 32],
    /// Where the browser reaches us (one host candidate each).
    pub candidates: &'a [SocketAddr],
    pub session_id: u64,
}

/// What the answer took of the offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub sdp: String,
    pub mid: String,
    pub codec: Codec,
    pub remote_ufrag: String,
    pub remote_pwd: String,
    pub remote_fingerprint: (String, Vec<u8>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Accept {
    pub data: bool,
    pub audio: bool,
    pub video: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answered {
    pub sdp: String,
    pub audio: Option<AudioParams>,
    pub video: Option<VideoParams>,
    pub mid: Option<MidExt>,
}

fn fingerprint_line(local: &Local) -> String {
    let bytes: Vec<_> = local.fingerprint.iter().map(|b| format!("{b:02X}")).collect();
    format!("a=fingerprint:sha-256 {}", bytes.join(":"))
}

fn reject(media: &Media, line: &mut impl FnMut(String)) {
    line(format!("m={} 0 {} {}", media.kind, media.proto, media.formats.first().map_or("0", String::as_str)));
    line("c=IN IP4 0.0.0.0".into());
    if let Some(mid) = &media.mid { line(format!("a=mid:{mid}")); }
}

/// Answer a browser's offer on the existing ICE/DTLS transport. The SSRC pair
/// is (local audio, local video). Accepted sections retain the offer's MIDs.
pub fn answer_session(offer: &Offer, local: &Local, accept: Accept, ssrcs: (u32, u32)) -> Result<Answered, SdpError> {
    if accept.video { return Err(SdpError::VideoUnsupported) }
    let mut audio = None;
    let mut data = None;
    let mut mids = Vec::new();
    let mut seen = HashSet::new();
    for (index, media) in offer.media.iter().enumerate() {
        let mid = media.mid.as_deref().ok_or(SdpError::InvalidSession)?;
        if mid.is_empty() || !mid.bytes().all(|b| b.is_ascii_graphic()) || !seen.insert(mid) {
            return Err(SdpError::InvalidSession);
        }
        if media.port == 0 && !(media.bundle_only && offer.bundle.iter().any(|s| s == mid)) { continue }
        match media.kind.as_str() {
            "application" if accept.data && data.is_none() && media.proto == "UDP/DTLS/SCTP"
                && media.formats.iter().any(|s| s == "webrtc-datachannel") && media.sctp_port.is_some_and(|p| p != 0) => {
                data = Some(index);
            }
            "audio" if accept.audio && audio.is_none() && media.proto == "UDP/TLS/RTP/SAVPF" && media.rtcp_mux
                && media.direction.as_deref().or(offer.session.direction.as_deref()).unwrap_or("sendrecv") == "sendrecv" => {
                let Some(codec) = media.codecs.iter().find(|c| c.name.eq_ignore_ascii_case("opus") && c.clock == 48000
                    && c.channels == Some(2) && (96..=127).contains(&c.payload_type)
                    && media.formats.iter().any(|f| f.parse::<u8>() == Ok(c.payload_type))) else { continue };
                audio = Some((index, AudioParams { payload_type: codec.payload_type, local_ssrc: ssrcs.0 }));
            }
            _ => continue,
        }
        if media.ice_ufrag.as_ref().or(offer.session.ice_ufrag.as_ref()).is_none()
            || media.ice_pwd.as_ref().or(offer.session.ice_pwd.as_ref()).is_none()
            || media.fingerprint.as_ref().or(offer.session.fingerprint.as_ref()).is_none()
            || !matches!(media.setup.as_deref().or(offer.session.setup.as_deref()), Some("active" | "actpass")) {
            return Err(SdpError::NoSecurity);
        }
        mids.push(mid);
    }
    if accept.audio && audio.is_none() { return Err(SdpError::NoOpus) }
    if accept.data && data.is_none() { return Err(SdpError::NoData) }
    let bundle: Vec<_> = offer.bundle.iter().map(String::as_str).filter(|m| mids.contains(m)).collect();
    if mids.len() > 1 && (bundle.len() != mids.len() || !mids.iter().all(|m| bundle.contains(m))) {
        return Err(SdpError::InvalidSession);
    }

    let mut sdp = String::new();
    let mut line = |s: String| { sdp.push_str(&s); sdp.push_str("\r\n"); };
    line("v=0".into());
    line(format!("o=- {} {} IN IP4 127.0.0.1", local.session_id, offer.session_version));
    line("s=-".into());
    line("t=0 0".into());
    if !bundle.is_empty() { line(format!("a=group:BUNDLE {}", bundle.join(" "))); }
    line("a=ice-lite".into());
    let fingerprint = fingerprint_line(local);
    let mut mid_ext = None;
    for (index, media) in offer.media.iter().enumerate() {
        let params = audio.filter(|(at, _)| *at == index).map(|(_, p)| p);
        if let Some(params) = params {
            line(format!("m=audio 9 UDP/TLS/RTP/SAVPF {}", params.payload_type));
        } else if data == Some(index) {
            line("m=application 9 UDP/DTLS/SCTP webrtc-datachannel".into());
        } else {
            reject(media, &mut line);
            continue;
        }
        let mid = media.mid.as_deref().unwrap();
        line("c=IN IP4 0.0.0.0".into());
        line(format!("a=mid:{mid}"));
        line(format!("a=ice-ufrag:{}", local.ice_ufrag));
        line(format!("a=ice-pwd:{}", local.ice_pwd));
        line(fingerprint.clone());
        line("a=setup:passive".into());
        if let Some(params) = params {
            let pt = params.payload_type;
            line("a=rtcp-mux".into());
            line("a=sendrecv".into());
            line(format!("a=rtpmap:{pt} opus/48000/2"));
            line(format!("a=fmtp:{pt} {OPUS_FMTP}"));
            line("a=ptime:20".into());
            if let Some((id, offered)) = media.mid_extension.as_ref().or(offer.session.mid_extension.as_ref()) {
                let direction = match offered.as_str() {
                    "sendrecv" => Some(""), "sendonly" => Some("/recvonly"), "recvonly" => Some("/sendonly"), _ => None,
                };
                if let Some(direction) = direction {
                    line(format!("a=extmap:{id}{direction} {MID_URI}"));
                    if offered != "sendonly" {
                        if mid.len() > 255 { return Err(SdpError::InvalidSession) }
                        mid_ext = Some(MidExt { id: *id, audio: mid.as_bytes().to_vec(), video: Vec::new() });
                    }
                }
            }
            line(format!("a=ssrc:{} cname:home", params.local_ssrc));
        } else {
            line("a=sctp-port:5000".into());
            line("a=max-message-size:65536".into());
        }
        for (k, addr) in local.candidates.iter().enumerate() {
            line(format!("a=candidate:{} 1 udp {} {} {} typ host", k + 1, 2_130_706_431 - 256 * k as u32, addr.ip(), addr.port()));
        }
        line("a=end-of-candidates".into());
    }
    Ok(Answered { sdp, audio: audio.map(|(_, params)| params), video: None, mid: mid_ext })
}

/// Our answer to `offer`.
pub fn answer(offer: &Offer, local: &Local) -> Result<Answer, SdpError> {
    let video = offer
        .media
        .iter()
        .enumerate()
        .filter(|(_, m)| m.kind == "video" && m.port != 0)
        .filter_map(|(i, m)| m.codecs.iter().filter_map(|c| Some((h264_rank(c)?, i, c))).min_by_key(|(rank, _, _)| *rank))
        .min_by_key(|(rank, i, _)| (*rank, *i));
    let Some((_, at, codec)) = video else { return Err(SdpError::NoH264) };
    let m = &offer.media[at];
    let s = &offer.session;
    let (Some(ufrag), Some(pwd), Some(remote_fingerprint)) = (
        m.ice_ufrag.as_ref().or(s.ice_ufrag.as_ref()),
        m.ice_pwd.as_ref().or(s.ice_pwd.as_ref()),
        m.fingerprint.as_ref().or(s.fingerprint.as_ref()),
    ) else {
        return Err(SdpError::NoSecurity);
    };
    let mid = m.mid.clone().unwrap_or_else(|| at.to_string());
    let pt = codec.payload_type;

    let mut sdp = String::new();
    let mut line = |text: String| {
        sdp.push_str(&text);
        sdp.push_str("\r\n");
    };
    line("v=0".into());
    line(format!("o=- {} 2 IN IP4 127.0.0.1", local.session_id));
    line("s=-".into());
    line("t=0 0".into());
    line("a=ice-lite".into());
    line(format!("a=group:BUNDLE {mid}"));
    for (i, media) in offer.media.iter().enumerate() {
        if i != at {
            // Not taken: rejected, its mid kept so the browser can match it.
            reject(media, &mut line);
            continue;
        }
        line(format!("m=video 9 {} {pt}", media.proto));
        line("c=IN IP4 0.0.0.0".into());
        line("a=rtcp:9 IN IP4 0.0.0.0".into());
        line(format!("a=ice-ufrag:{}", local.ice_ufrag));
        line(format!("a=ice-pwd:{}", local.ice_pwd));
        line(fingerprint_line(local));
        line("a=setup:passive".into());
        line(format!("a=mid:{mid}"));
        line("a=recvonly".into());
        line("a=rtcp-mux".into());
        line("a=rtcp-rsize".into());
        line(format!("a=rtpmap:{pt} {}/{}", codec.name, codec.clock));
        if !codec.fmtp.is_empty() {
            line(format!("a=fmtp:{pt} {}", codec.fmtp));
        }
        for fb in ["nack", "nack pli", "goog-remb"] {
            line(format!("a=rtcp-fb:{pt} {fb}"));
        }
        for (k, addr) in local.candidates.iter().enumerate() {
            let mut c = String::new();
            let _ = write!(c, "a=candidate:{} 1 udp {} {} {} typ host", k + 1, 2_130_706_431 - k as u32, addr.ip(), addr.port());
            line(c);
        }
        line("a=end-of-candidates".into());
    }
    Ok(Answer {
        sdp,
        mid,
        codec: codec.clone(),
        remote_ufrag: ufrag.clone(),
        remote_pwd: pwd.clone(),
        remote_fingerprint: remote_fingerprint.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHROME: &str = include_str!("chrome-offer.sdp");
    const SAFARI: &str = include_str!("safari-offer.sdp");
    const VOICE: Accept = Accept { data: true, audio: true, video: false };

    fn home(candidates: &[SocketAddr]) -> Local<'_> {
        Local { ice_ufrag: "home", ice_pwd: "homeTestIceCredential0123", fingerprint: &[0xab; 32], candidates, session_id: 1 }
    }

    /// Pre-gathering createOffer() from desktop Chrome (Blink) and Safari (WebKit).
    /// The origin's `127.0.0.1` is the browser's fixed placeholder, which nothing here requires
    /// (another browser may write `0.0.0.0`). The transport addresses are unspecified.
    #[test]
    fn the_answer_sdp_for_recorded_offers() {
        for (browser, recording) in [("Chrome", CHROME), ("Safari", SAFARI)] {
            let output = answer_session(&parse_offer(recording), &home(&[]), VOICE, (909, 0))
                .unwrap_or_else(|e| panic!("{browser}: {e:?}"));
            assert_eq!(output.audio, Some(AudioParams { payload_type: 111, local_ssrc: 909 }), "{browser}");
            assert_eq!(output.video, None, "{browser}");
            assert_eq!(output.mid, Some(MidExt { id: 4, audio: b"0".to_vec(), video: vec![] }), "{browser}");
            let lines: Vec<_> = output.sdp.split("\r\n").collect();
            for wanted in [
                "a=group:BUNDLE 0 1", "m=audio 9 UDP/TLS/RTP/SAVPF 111", "a=mid:0", "a=sendrecv",
                "a=rtcp-mux", "a=rtpmap:111 opus/48000/2",
                "a=fmtp:111 minptime=20;maxplaybackrate=16000;sprop-maxcapturerate=16000;stereo=0;sprop-stereo=0;useinbandfec=1;usedtx=0;maxaveragebitrate=32000",
                "a=ptime:20", "a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid", "a=ssrc:909 cname:home",
                "m=application 9 UDP/DTLS/SCTP webrtc-datachannel", "a=mid:1", "a=sctp-port:5000",
            ] {
                assert_eq!(lines.iter().filter(|&&line| line == wanted).count(), 1, "{browser}: {wanted}");
            }
            assert_eq!(lines.iter().filter(|&&l| l == "a=setup:passive").count(), 2, "{browser}");
            assert!(output.sdp.find("m=audio") < output.sdp.find("m=application"), "{browser}: m-line order");
        }
    }

    #[test]
    fn an_offer_without_opus_is_refused() {
        for text in [CHROME.replace("opus/48000/2", "PCMU/8000"), CHROME.replace("opus/48000/2", "opus/48000/1"),
                     CHROME.replace("SAVPF 111 ", "SAVPF ")] {
            assert_eq!(answer_session(&parse_offer(&text), &home(&[]), VOICE, (1, 2)), Err(SdpError::NoOpus));
        }
        let changed = CHROME.replace("111", "113").replace("a=extmap:4 urn:", "a=extmap:4 other:");
        let answer = answer_session(&parse_offer(&changed), &home(&[]), VOICE, (11, 0)).unwrap();
        assert_eq!(answer.audio.unwrap().payload_type, 113);
        assert!(answer.mid.is_none() && !answer.sdp.contains("a=extmap:"));
    }

    #[test]
    fn the_application_section_is_unchanged_by_renegotiation() {
        let addresses = ["192.0.2.1:7000".parse().unwrap(), "192.0.2.2:7001".parse().unwrap()];
        let local = home(&addresses);
        let mut offer = parse_offer(CHROME);
        // Start with the negotiated data channel on MID 0. The next offer appends audio.
        let mut audio = offer.media.remove(0);
        offer.media[0].mid = Some("0".into());
        offer.bundle = vec!["0".into()];
        let data = Accept { audio: false, ..VOICE };
        let first = answer_session(&offer, &local, data, (0, 0)).unwrap();
        let expected = format!("m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\n\
a=ice-ufrag:home\r\na=ice-pwd:homeTestIceCredential0123\r\na=fingerprint:sha-256 {}\r\na=setup:passive\r\n\
a=sctp-port:5000\r\na=max-message-size:65536\r\na=candidate:1 1 udp 2130706431 192.0.2.1 7000 typ host\r\n\
a=candidate:2 1 udp 2130706175 192.0.2.2 7001 typ host\r\na=end-of-candidates\r\n", ["AB"; 32].join(":"));
        assert!(first.sdp.ends_with(&expected), "initial application section as written by the page");
        audio.mid = Some("1".into());
        offer.bundle.push("1".into());
        offer.media.push(audio);
        offer.session_version += 1;
        let renegotiated = answer_session(&offer, &local, VOICE, (33, 0)).unwrap();
        let app_start = renegotiated.sdp.find("m=application").unwrap();
        let audio_start = renegotiated.sdp.find("m=audio").unwrap();
        assert_eq!(&renegotiated.sdp[app_start..audio_start], expected);
        assert!(renegotiated.sdp.contains("a=group:BUNDLE 0 1\r\n"));
        assert_eq!(renegotiated.mid.unwrap().audio, b"1");
    }

    #[test]
    fn video_cannot_be_accepted_yet() {
        let text = format!("{CHROME}m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:2\r\n");
        let offer = parse_offer(&text);
        let unsupported = Accept { video: true, ..VOICE };
        assert_eq!(answer_session(&offer, &home(&[]), unsupported, (1, 2)), Err(SdpError::VideoUnsupported));
        let answer = answer_session(&offer, &home(&[]), VOICE, (1, 2)).unwrap();
        assert!(answer.sdp.ends_with("m=video 0 UDP/TLS/RTP/SAVPF 102\r\nc=IN IP4 0.0.0.0\r\na=mid:2\r\n"));
        assert!(answer.video.is_none());
    }

    /// An offer shaped like a phone browser's: audio first, video with
    /// several H.264 formats and VP8, a data channel.
    const OFFER: &str = "v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1 2\r\n\
a=extmap-allow-mixed\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111 0\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:Gd7q\r\n\
a=ice-pwd:ZLRb2lXo8x9C1Y4o1dkV2X0m\r\n\
a=fingerprint:sha-256 0A:1B:2C:3D:4E:5F:60:71:82:93:A4:B5:C6:D7:E8:F9:0A:1B:2C:3D:4E:5F:60:71:82:93:A4:B5:C6:D7:E8:F9\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendrecv\r\n\
a=rtpmap:111 opus/48000/2\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 97 102 103 125\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:Gd7q\r\n\
a=ice-pwd:ZLRb2lXo8x9C1Y4o1dkV2X0m\r\n\
a=fingerprint:sha-256 0A:1B:2C:3D:4E:5F:60:71:82:93:A4:B5:C6:D7:E8:F9:0A:1B:2C:3D:4E:5F:60:71:82:93:A4:B5:C6:D7:E8:F9\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtcp-fb:96 nack\r\n\
a=rtpmap:97 rtx/90000\r\n\
a=fmtp:97 apt=96\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f\r\n\
a=rtpmap:103 H264/90000\r\n\
a=fmtp:103 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f\r\n\
a=rtpmap:125 H264/90000\r\n\
a=fmtp:125 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:2\r\n";

    #[test]
    fn the_answer_takes_one_h264_stream_and_rejects_the_rest() {
        let offer = parse_offer(OFFER);
        assert_eq!(offer.media.len(), 3);
        let fp = [0xabu8; 32];
        let local = Local {
            ice_ufrag: "ours",
            ice_pwd: "a-password-of-twenty-two",
            fingerprint: &fp,
            candidates: &["192.0.2.10:50000".parse().unwrap()],
            session_id: 42,
        };
        let a = answer(&offer, &local).unwrap();
        assert_eq!((a.mid.as_str(), a.codec.payload_type), ("1", 125), "constrained baseline in mode 1 wins over high and mode 0");
        assert_eq!((a.remote_ufrag.as_str(), a.remote_pwd.as_str()), ("Gd7q", "ZLRb2lXo8x9C1Y4o1dkV2X0m"));
        assert_eq!(a.remote_fingerprint.0, "sha-256");
        assert_eq!(a.remote_fingerprint.1[..2], [0x0a, 0x1b]);

        let lines: Vec<&str> = a.sdp.split("\r\n").collect();
        assert!(a.sdp.ends_with("\r\n") && !a.sdp.contains("\n\n"), "CRLF lines");
        for want in [
            "a=ice-lite",
            "a=group:BUNDLE 1",
            "m=audio 0 UDP/TLS/RTP/SAVPF 111",
            "m=video 9 UDP/TLS/RTP/SAVPF 125",
            "m=application 0 UDP/DTLS/SCTP webrtc-datachannel",
            "a=setup:passive",
            "a=recvonly",
            "a=rtcp-mux",
            "a=rtpmap:125 H264/90000",
            "a=fmtp:125 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
            "a=rtcp-fb:125 nack pli",
            "a=rtcp-fb:125 goog-remb",
            "a=candidate:1 1 udp 2130706431 192.0.2.10 50000 typ host",
            "a=mid:0",
            "a=mid:2",
        ] {
            assert!(lines.contains(&want), "answer line {want:?} missing:\n{}", a.sdp);
        }
        let ours = lines.iter().find(|l| l.starts_with("a=fingerprint:")).unwrap();
        assert_eq!(ours.len(), "a=fingerprint:sha-256 ".len() + 32 * 3 - 1, "32 bytes as AB:AB:..");
        assert!(ours.ends_with(":AB:AB"));

        let no_h264 = OFFER.replace("packetization-mode=1", "packetization-mode=0");
        assert_eq!(answer(&parse_offer(&no_h264), &local), Err(SdpError::NoH264));
        let no_fingerprint: String = OFFER.lines().filter(|l| !l.starts_with("a=fingerprint")).map(|l| format!("{l}\n")).collect();
        assert_eq!(answer(&parse_offer(&no_fingerprint), &local), Err(SdpError::NoSecurity));
    }
}
