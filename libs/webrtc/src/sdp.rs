//! The browser's offer read, and our answer written (RFC 8866, JSEP RFC 8829).
//!
//! We answer as an ICE-lite peer (RFC 8445) on one host candidate, DTLS
//! passive (the browser connects), everything bundled and RTCP muxed on
//! the one port. The camera answer takes one video section and
//! one H.264 format of it (packetization-mode 1, constrained baseline when
//! offered, then any baseline, then any); every other section is rejected
//! (port 0), as JSEP lets an answerer do. The session answer negotiates
//! an SCTP data channel and a bidirectional Opus stream. The multi-slot answer
//! ([`answer_multi_session`]) takes the data channel and up to four media sections the caller
//! names by MID: two Opus streams (voice, share sound) and two H.264 streams (camera, share),
//! each in the direction the offer and the caller's policy both allow.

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
    /// The sources the section declares (`a=ssrc:`), each once, the first four.
    pub ssrcs: Vec<u32>,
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
/// The declared sources kept of one section.
const MAX_DECLARED_SSRCS: usize = 4;
const VOICE_FMTP: &str = "minptime=10;useinbandfec=1;usedtx=1;stereo=0;sprop-stereo=0;maxaveragebitrate=32000";
const SHARE_AUDIO_FMTP: &str = "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1;maxaveragebitrate=96000";
/// The stream every track we send belongs to, and each slot's track in it.
const MSID_STREAM: &str = "town-guest";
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
            "ssrc" => {
                if let Some(ssrc) = arg.split_whitespace().next().and_then(|n| n.parse::<u32>().ok()) {
                    if target.ssrcs.len() < MAX_DECLARED_SSRCS && !target.ssrcs.contains(&ssrc) { target.ssrcs.push(ssrc); }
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

/// One of the two Opus streams of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioSlot {
    Voice = 0,
    /// The sound of a shared screen, window or tab: stereo.
    Share = 1,
}

/// One of the two H.264 streams of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoSlot {
    Camera = 0,
    Share = 1,
}

impl AudioSlot {
    pub const ALL: [AudioSlot; 2] = [AudioSlot::Voice, AudioSlot::Share];
    pub fn index(self) -> usize { self as usize }
    /// The track name in our `a=msid`.
    pub fn track_id(self) -> &'static str { ["voice-audio", "share-audio"][self.index()] }
}

impl VideoSlot {
    pub const ALL: [VideoSlot; 2] = [VideoSlot::Camera, VideoSlot::Share];
    pub fn index(self) -> usize { self as usize }
    /// The track name in our `a=msid`.
    pub fn track_id(self) -> &'static str { ["camera-video", "share-video"][self.index()] }
}

/// A media section's direction, always as this end (the answerer, the desktop) sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Direction {
    #[default]
    Inactive,
    /// We send, the browser receives.
    SendOnly,
    /// The browser sends, we receive.
    RecvOnly,
    SendRecv,
}

impl Direction {
    pub fn can_send(self) -> bool { matches!(self, Self::SendOnly | Self::SendRecv) }
    pub fn can_recv(self) -> bool { matches!(self, Self::RecvOnly | Self::SendRecv) }

    fn of(send: bool, recv: bool) -> Self {
        match (send, recv) {
            (true, true) => Self::SendRecv,
            (true, false) => Self::SendOnly,
            (false, true) => Self::RecvOnly,
            (false, false) => Self::Inactive,
        }
    }

    /// What both allow: the direction the browser offered (already turned to our side, see
    /// [`Direction::from_offer`]) and the most our policy permits.
    pub fn negotiate(browser_offered: Self, desktop_policy: Self) -> Self {
        Self::of(browser_offered.can_send() && desktop_policy.can_send(), browser_offered.can_recv() && desktop_policy.can_recv())
    }

    /// An offer's direction attribute seen from our side: the browser's `sendonly` is our
    /// `RecvOnly`. `None` for another word.
    pub fn from_offer(attribute: &str) -> Option<Self> {
        Some(match attribute {
            "sendrecv" => Self::SendRecv,
            "sendonly" => Self::RecvOnly,
            "recvonly" => Self::SendOnly,
            "inactive" => Self::Inactive,
            _ => return None,
        })
    }

    /// The attribute our answer writes.
    pub fn attribute(self) -> &'static str {
        match self {
            Self::SendRecv => "sendrecv",
            Self::SendOnly => "sendonly",
            Self::RecvOnly => "recvonly",
            Self::Inactive => "inactive",
        }
    }
}

/// One slot the caller wants answered: which of the offer's sections it is, and the most the
/// caller allows on it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlotRequest {
    pub mid: String,
    pub policy: Direction,
}

/// What to take of an offer. A media section no slot names is rejected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionAccept {
    pub data: bool,
    /// By [`AudioSlot`].
    pub audio: [Option<SlotRequest>; 2],
    /// By [`VideoSlot`].
    pub video: [Option<SlotRequest>; 2],
    pub local_audio_ssrcs: [u32; 2],
    pub local_video_ssrcs: [u32; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NegotiatedAudio {
    pub slot: AudioSlot,
    pub mid: String,
    /// The direction our answer wrote.
    pub direction: Direction,
    pub payload_type: u8,
    pub local_ssrc: u32,
    /// The sources the offer declares for the section.
    pub remote_ssrcs: Vec<u32>,
    pub stereo: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NegotiatedVideo {
    pub slot: VideoSlot,
    pub mid: String,
    /// The direction our answer wrote.
    pub direction: Direction,
    pub payload_type: u8,
    pub local_ssrc: u32,
    pub remote_ssrcs: Vec<u32>,
    /// The offered profile taken, lower case: "42e01f", "640c1f".
    pub profile_level_id: String,
    /// The profile is (constrained) baseline: what we send must be encoded as that.
    pub constrained_baseline: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnsweredSession {
    pub sdp: String,
    pub audio: [Option<NegotiatedAudio>; 2],
    pub video: [Option<NegotiatedVideo>; 2],
    /// The RFC 8285 ID of the MID extension, when both ends may write it.
    pub mid_ext_id: Option<u8>,
}

/// How much we like an offered H.264 format for a slot: `None` when we cannot take it.
/// A stream we only receive prefers constrained baseline, which every browser encodes. One we
/// send prefers High, then Main (what our encoders make as they are), then baseline, which
/// needs the encoder told (`constrained_baseline`). Answers (rank, profile, baseline).
fn h264_slot_rank(codec: &Codec, sending: bool) -> Option<(u8, String, bool)> {
    if !codec.name.eq_ignore_ascii_case("H264") || codec.clock != 90_000 || codec.payload_type > 127
        || fmtp_value(&codec.fmtp, "packetization-mode") != Some("1") {
        return None;
    }
    let profile = fmtp_value(&codec.fmtp, "profile-level-id").unwrap_or("42e01f").to_ascii_lowercase();
    if profile.len() != 6 || !profile.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let baseline = profile.starts_with("42");
    let rank = match (sending, &profile[..2]) {
        (true, "64") => 0,
        (true, "4d") => 1,
        (true, "42") => 2,
        (true, _) => return None,
        (false, _) if profile.starts_with("42e0") => 0,
        (false, "42") => 1,
        (false, "4d") => 2,
        (false, "64") => 3,
        (false, _) => return None,
    };
    Some((rank, profile, baseline))
}

fn offered_opus<'a>(media: &'a Media) -> Option<&'a Codec> {
    media.codecs.iter().find(|c| c.name.eq_ignore_ascii_case("opus") && c.clock == 48000
        && c.channels == Some(2) && (96..=127).contains(&c.payload_type)
        && media.formats.iter().any(|f| f.parse::<u8>() == Ok(c.payload_type)))
}

fn offered_direction(offer: &Offer, media: &Media) -> Option<Direction> {
    Direction::from_offer(media.direction.as_deref().or(offer.session.direction.as_deref()).unwrap_or("sendrecv"))
}

/// What a section of the answer is.
enum Taken {
    Rejected,
    Data,
    Audio(NegotiatedAudio),
    Video(NegotiatedVideo),
}

/// The phone's voice answer keeps its own Opus parameters and writes no `a=msid`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Style { Phone, Slots }

fn answer_slots(offer: &Offer, local: &Local, accept: &SessionAccept, style: Style) -> Result<AnsweredSession, SdpError> {
    // Every section has one usable MID of its own.
    let mut seen = HashSet::new();
    for media in &offer.media {
        let mid = media.mid.as_deref().ok_or(SdpError::InvalidSession)?;
        if mid.is_empty() || mid.len() > 255 || !mid.bytes().all(|b| b.is_ascii_graphic()) || !seen.insert(mid) {
            return Err(SdpError::InvalidSession);
        }
    }
    // Every slot names one section of its kind, inside the bundle, and no section twice.
    let section = |request: &Option<SlotRequest>, kind: &str| -> Result<Option<usize>, SdpError> {
        let Some(request) = request else { return Ok(None) };
        let at = offer.media.iter().position(|m| m.mid.as_deref() == Some(request.mid.as_str())).ok_or(SdpError::InvalidSession)?;
        // (The phone's lone voice section needs no bundle; several sections are checked below.)
        if offer.media[at].kind != kind || (style == Style::Slots && !offer.bundle.iter().any(|m| *m == request.mid)) {
            return Err(SdpError::InvalidSession);
        }
        Ok(Some(at))
    };
    let audio_at = [section(&accept.audio[0], "audio")?, section(&accept.audio[1], "audio")?];
    let video_at = [section(&accept.video[0], "video")?, section(&accept.video[1], "video")?];
    let mut named: Vec<usize> = audio_at.iter().chain(&video_at).flatten().copied().collect();
    named.sort_unstable();
    if named.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(SdpError::InvalidSession);
    }

    let mut taken: Vec<Taken> = Vec::with_capacity(offer.media.len());
    let mut data = false;
    let mut mid_ext: Option<u8> = None;
    let mut mid_ext_both_ways = true;
    for (index, media) in offer.media.iter().enumerate() {
        let mid = media.mid.as_deref().unwrap_or_default();
        // A section the browser itself rejected or stopped stays rejected.
        let live = media.port != 0 || (media.bundle_only && offer.bundle.iter().any(|s| s == mid));
        let rtp = media.proto == "UDP/TLS/RTP/SAVPF" && media.rtcp_mux;
        let audio_slot = AudioSlot::ALL.into_iter().find(|slot| audio_at[slot.index()] == Some(index));
        let video_slot = VideoSlot::ALL.into_iter().find(|slot| video_at[slot.index()] == Some(index));
        let section = if !live {
            Taken::Rejected
        } else if let Some(slot) = audio_slot {
            let request = accept.audio[slot.index()].as_ref().ok_or(SdpError::InvalidSession)?;
            let offered = offered_direction(offer, media).ok_or(SdpError::InvalidSession)?;
            let codec = offered_opus(media).filter(|_| rtp).ok_or(SdpError::NoOpus)?;
            Taken::Audio(NegotiatedAudio {
                slot, mid: mid.to_owned(), direction: Direction::negotiate(offered, request.policy),
                payload_type: codec.payload_type, local_ssrc: accept.local_audio_ssrcs[slot.index()],
                remote_ssrcs: media.ssrcs.clone(), stereo: slot == AudioSlot::Share,
            })
        } else if let Some(slot) = video_slot {
            let request = accept.video[slot.index()].as_ref().ok_or(SdpError::InvalidSession)?;
            let offered = offered_direction(offer, media).ok_or(SdpError::InvalidSession)?;
            let direction = Direction::negotiate(offered, request.policy);
            let (_, codec, profile, baseline) = media.codecs.iter().filter(|_| rtp)
                .filter(|c| media.formats.iter().any(|f| f.parse::<u8>() == Ok(c.payload_type)))
                .filter_map(|c| h264_slot_rank(c, direction.can_send()).map(|(rank, profile, baseline)| (rank, c, profile, baseline)))
                .min_by_key(|(rank, ..)| *rank).ok_or(SdpError::NoH264)?;
            Taken::Video(NegotiatedVideo {
                slot, mid: mid.to_owned(), direction, payload_type: codec.payload_type,
                local_ssrc: accept.local_video_ssrcs[slot.index()], remote_ssrcs: media.ssrcs.clone(),
                profile_level_id: profile, constrained_baseline: baseline,
            })
        } else if media.kind == "application" && accept.data && !data && media.proto == "UDP/DTLS/SCTP"
            && media.formats.iter().any(|s| s == "webrtc-datachannel") && media.sctp_port.is_some_and(|p| p != 0) {
            data = true;
            Taken::Data
        } else {
            Taken::Rejected
        };
        if !matches!(section, Taken::Rejected) {
            if media.ice_ufrag.as_ref().or(offer.session.ice_ufrag.as_ref()).is_none()
                || media.ice_pwd.as_ref().or(offer.session.ice_pwd.as_ref()).is_none()
                || media.fingerprint.as_ref().or(offer.session.fingerprint.as_ref()).is_none()
                || !matches!(media.setup.as_deref().or(offer.session.setup.as_deref()), Some("active" | "actpass")) {
                return Err(SdpError::NoSecurity);
            }
        }
        if matches!(section, Taken::Audio(_) | Taken::Video(_)) {
            // One extension ID names the MID on the whole bundle.
            if let Some((id, offered)) = media.mid_extension.as_ref().or(offer.session.mid_extension.as_ref()) {
                if matches!(offered.as_str(), "sendrecv" | "sendonly" | "recvonly") {
                    if mid_ext.is_some_and(|known| known != *id) { return Err(SdpError::InvalidSession) }
                    mid_ext = Some(*id);
                    mid_ext_both_ways &= offered == "sendrecv";
                }
            }
        }
        taken.push(section);
    }
    if accept.data && !data { return Err(SdpError::NoData) }
    let mids: Vec<&str> = offer.media.iter().zip(&taken).filter(|(_, t)| !matches!(t, Taken::Rejected))
        .filter_map(|(m, _)| m.mid.as_deref()).collect();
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
    for (media, section) in offer.media.iter().zip(&taken) {
        let mid = media.mid.as_deref().unwrap_or_default();
        match section {
            Taken::Rejected => {
                reject(media, &mut line);
                continue;
            }
            Taken::Data => line("m=application 9 UDP/DTLS/SCTP webrtc-datachannel".into()),
            Taken::Audio(audio) => line(format!("m=audio 9 UDP/TLS/RTP/SAVPF {}", audio.payload_type)),
            Taken::Video(video) => line(format!("m=video 9 UDP/TLS/RTP/SAVPF {}", video.payload_type)),
        }
        line("c=IN IP4 0.0.0.0".into());
        line(format!("a=mid:{mid}"));
        line(format!("a=ice-ufrag:{}", local.ice_ufrag));
        line(format!("a=ice-pwd:{}", local.ice_pwd));
        line(fingerprint.clone());
        line("a=setup:passive".into());
        // The MID extension, turned to our side of what the section offered.
        let extmap = media.mid_extension.as_ref().or(offer.session.mid_extension.as_ref()).and_then(|(id, offered)| {
            let direction = match offered.as_str() {
                "sendrecv" => "", "sendonly" => "/recvonly", "recvonly" => "/sendonly", _ => return None,
            };
            Some(format!("a=extmap:{id}{direction} {MID_URI}"))
        });
        let (direction, local_ssrc, track) = match section {
            Taken::Audio(audio) => {
                let pt = audio.payload_type;
                line("a=rtcp-mux".into());
                line(format!("a={}", audio.direction.attribute()));
                line(format!("a=rtpmap:{pt} opus/48000/2"));
                match (style, audio.slot) {
                    (Style::Phone, _) => line(format!("a=fmtp:{pt} {OPUS_FMTP}")),
                    (Style::Slots, AudioSlot::Voice) => line(format!("a=fmtp:{pt} {VOICE_FMTP}")),
                    (Style::Slots, AudioSlot::Share) => line(format!("a=fmtp:{pt} {SHARE_AUDIO_FMTP}")),
                }
                line("a=ptime:20".into());
                if style == Style::Slots { line("a=maxptime:20".into()); }
                (audio.direction, audio.local_ssrc, audio.slot.track_id())
            }
            Taken::Video(video) => {
                let pt = video.payload_type;
                line("a=rtcp-mux".into());
                line(format!("a={}", video.direction.attribute()));
                line(format!("a=rtpmap:{pt} H264/90000"));
                line(format!("a=fmtp:{pt} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={}", video.profile_level_id));
                for feedback in ["nack", "nack pli", "ccm fir", "goog-remb"] {
                    line(format!("a=rtcp-fb:{pt} {feedback}"));
                }
                (video.direction, video.local_ssrc, video.slot.track_id())
            }
            _ => {
                line("a=sctp-port:5000".into());
                line(format!("a=max-message-size:{}", crate::MAX_SCTP_MESSAGE_BYTES));
                (Direction::Inactive, 0, "")
            }
        };
        if !matches!(section, Taken::Data) {
            if let Some(extmap) = extmap { line(extmap); }
            if style == Style::Phone {
                line(format!("a=ssrc:{local_ssrc} cname:home"));
            } else if direction.can_send() {
                // A track of its own per section, so the page gets one MediaStreamTrack for each.
                line(format!("a=msid:{MSID_STREAM} {track}"));
                line(format!("a=ssrc:{local_ssrc} cname:home"));
            }
        }
        for (k, addr) in local.candidates.iter().enumerate() {
            line(format!("a=candidate:{} 1 udp {} {} {} typ host", k + 1, 2_130_706_431 - 256 * k as u32, addr.ip(), addr.port()));
        }
        line("a=end-of-candidates".into());
    }
    let mut answered = AnsweredSession { sdp, audio: [None, None], video: [None, None], mid_ext_id: mid_ext.filter(|_| mid_ext_both_ways) };
    for section in taken {
        match section {
            Taken::Audio(audio) => { let at = audio.slot.index(); answered.audio[at] = Some(audio); }
            Taken::Video(video) => { let at = video.slot.index(); answered.video[at] = Some(video); }
            _ => {}
        }
    }
    Ok(answered)
}

/// Answer a browser's offer on the existing ICE/DTLS transport: the data channel when asked,
/// and the sections `accept` names by MID, each in the direction its offer and its policy both
/// allow (an `inactive` one stays in the bundle, so it can open later without a new
/// transport). Every other section is rejected (port 0). The answer keeps the offer's MIDs,
/// order and session version, and names nothing of our transport but `local`, so answering a
/// later offer restarts neither ICE nor DTLS.
///
/// Refused: a slot whose MID is not a section of its kind inside the offer's bundle, or names
/// a section another slot names (`InvalidSession`); a named audio section without Opus
/// (`NoOpus`); a named video section without H.264 in packetization-mode 1 in a profile the
/// direction can use (`NoH264`).
pub fn answer_multi_session(offer: &Offer, local: &Local, accept: &SessionAccept) -> Result<AnsweredSession, SdpError> {
    answer_slots(offer, local, accept, Style::Slots)
}

/// Answer a browser's offer on the existing ICE/DTLS transport. The SSRC pair
/// is (local audio, local video). Accepted sections retain the offer's MIDs.
/// The phone's voice call: the first section offering Opus both ways is the voice slot.
pub fn answer_session(offer: &Offer, local: &Local, accept: Accept, ssrcs: (u32, u32)) -> Result<Answered, SdpError> {
    if accept.video { return Err(SdpError::VideoUnsupported) }
    let voice = offer.media.iter().find(|media| {
        let live = media.port != 0 || (media.bundle_only && media.mid.as_ref().is_some_and(|mid| offer.bundle.contains(mid)));
        accept.audio && live && media.kind == "audio" && media.proto == "UDP/TLS/RTP/SAVPF" && media.rtcp_mux
            && offered_direction(offer, media) == Some(Direction::SendRecv) && offered_opus(media).is_some()
    });
    let mut slots = SessionAccept { data: accept.data, local_audio_ssrcs: [ssrcs.0, 0], ..SessionAccept::default() };
    if let Some(mid) = voice.and_then(|media| media.mid.clone()) {
        slots.audio[0] = Some(SlotRequest { mid, policy: Direction::SendRecv });
    }
    let answered = answer_slots(offer, local, &slots, Style::Phone)?;
    if accept.audio && answered.audio[0].is_none() { return Err(SdpError::NoOpus) }
    let audio = answered.audio[0].as_ref();
    // The MID goes on our packets unless the phone only offered to send it.
    let mid = audio.and_then(|audio| {
        let media = offer.media.iter().find(|m| m.mid.as_deref() == Some(audio.mid.as_str()))?;
        let (id, offered) = media.mid_extension.as_ref().or(offer.session.mid_extension.as_ref())?;
        matches!(offered.as_str(), "sendrecv" | "recvonly").then(|| MidExt { id: *id, audio: audio.mid.as_bytes().to_vec(), video: Vec::new() })
    });
    Ok(Answered {
        sdp: answered.sdp,
        audio: audio.map(|audio| AudioParams { payload_type: audio.payload_type, local_ssrc: audio.local_ssrc }),
        video: None,
        mid,
    })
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
a=sctp-port:5000\r\na=max-message-size:262144\r\na=candidate:1 1 udp 2130706431 192.0.2.1 7000 typ host\r\n\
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
    /// A browser's renegotiation offer for the four media slots: the recorded pre-gathering
    /// offer's session and transport lines, a data section and two audio and two video
    /// sections written the way that browser writes them (its H.264 formats in its order, its
    /// `a=ssrc` lines), under MIDs that are not numbers.
    fn slots_offer(recording: &str, h264: &[(u8, &str)], extra: &str) -> String {
        let transport: String = recording.lines().filter(|l| ["a=ice-ufrag", "a=ice-pwd", "a=fingerprint", "a=setup"].iter().any(|k| l.starts_with(k)))
            .take(4).map(|l| format!("{l}\r\n")).collect();
        let session: String = recording.lines().take_while(|l| !l.starts_with("m=")).filter(|l| !l.starts_with("a=group"))
            .map(|l| format!("{l}\r\n")).collect();
        let mut sdp = format!("{session}a=group:BUNDLE data a b c d\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\n{transport}a=mid:data\r\na=sctp-port:5000\r\n");
        for (mid, direction, ssrc) in [("a", "sendrecv", 1001), ("b", "recvonly", 0)] {
            sdp += &format!("m=audio 9 UDP/TLS/RTP/SAVPF 111 0\r\nc=IN IP4 0.0.0.0\r\n{transport}a=mid:{mid}\r\na=extmap:4 {MID_URI}\r\na={direction}\r\na=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\na=rtpmap:0 PCMU/8000\r\n");
            if ssrc != 0 { sdp += &format!("a=ssrc:{ssrc} cname:x\r\na=ssrc:{ssrc} msid:- t\r\n"); }
        }
        for (mid, direction, ssrcs) in [("c", "sendrecv", &[2001u32, 2002][..]), ("d", "sendonly", &[3001, 3002, 3003, 3004, 3005][..])] {
            let formats: Vec<String> = h264.iter().map(|(pt, _)| pt.to_string()).collect();
            sdp += &format!("m=video 9 UDP/TLS/RTP/SAVPF 96 {}\r\nc=IN IP4 0.0.0.0\r\n{transport}a=mid:{mid}\r\na=extmap:4 {MID_URI}\r\na={direction}\r\na=rtcp-mux\r\na=rtcp-rsize\r\n\
a=rtpmap:96 VP8/90000\r\na=rtcp-fb:96 nack pli\r\n", formats.join(" "));
            for (pt, fmtp) in h264 { sdp += &format!("a=rtpmap:{pt} H264/90000\r\na=rtcp-fb:{pt} nack pli\r\na=fmtp:{pt} {fmtp}\r\n"); }
            sdp += &format!("a=ssrc-group:FID {} {}\r\n", ssrcs[0], ssrcs[1]);
            for ssrc in ssrcs { sdp += &format!("a=ssrc:{ssrc} cname:x\r\na=ssrc:{ssrc} msid:- t\r\n"); }
        }
        sdp + extra
    }

    #[test]
    fn webrtc_multi_slot_sdp_bundle_and_profile_negotiation() {
        // Blink and WebKit offer baseline, constrained baseline, main and high, in both
        // packetization modes; Gecko with OpenH264 offers constrained baseline alone.
        const BLINK: &[(u8, &str)] = &[
            (102, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"),
            (104, "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f"),
            (106, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"),
            (108, "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f"),
            (127, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f"),
            (112, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f"),
            (114, "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=640c1f"),
        ];
        const WEBKIT: &[(u8, &str)] = &[
            (98, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f"),
            (99, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"),
            (100, "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=640c1f"),
        ];
        const GECKO: &[(u8, &str)] = &[
            (126, "profile-level-id=42e01f;level-asymmetry-allowed=1;packetization-mode=1"),
            (97, "profile-level-id=42e01f;level-asymmetry-allowed=1"),
        ];
        let addresses = ["192.0.2.1:7000".parse().unwrap()];
        let local = home(&addresses);
        let request = |mid: &str, policy| Some(SlotRequest { mid: mid.into(), policy });
        let accept = SessionAccept {
            data: true,
            audio: [request("a", Direction::SendRecv), request("b", Direction::SendRecv)],
            video: [request("c", Direction::SendRecv), request("d", Direction::SendRecv)],
            local_audio_ssrcs: [11, 12], local_video_ssrcs: [21, 22],
        };
        // (browser, its formats, the camera's format and profile (we send too), the share's (we only receive))
        for (browser, recording, formats, camera, share) in [
            ("Chrome", CHROME, BLINK, (112, "640c1f", false), (106, "42e01f", true)),
            ("Safari", SAFARI, WEBKIT, (98, "640c1f", false), (99, "42e01f", true)),
            ("Firefox", CHROME, GECKO, (126, "42e01f", true), (126, "42e01f", true)),
        ] {
            let extra = "m=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\na=mid:e\r\na=sendonly\r\na=rtpmap:96 VP8/90000\r\n";
            let offer = parse_offer(&slots_offer(recording, formats, extra));
            assert_eq!(offer.media[4].ssrcs, [3001, 3002, 3003, 3004], "{browser}: declared sources, each once, four at most");
            let answer = answer_multi_session(&offer, &local, &accept).unwrap_or_else(|e| panic!("{browser}: {e:?}"));
            let lines: Vec<&str> = answer.sdp.split("\r\n").collect();
            let count = |wanted: &str| lines.iter().filter(|&&line| line == wanted).count();

            // Our transport is in every accepted section as it was, and the bundle keeps the offer's MIDs.
            assert_eq!((count("a=ice-ufrag:home"), count("a=ice-pwd:homeTestIceCredential0123"), count(&fingerprint_line(&local)), count("a=setup:passive")), (5, 5, 5, 5), "{browser}");
            assert_eq!((count("a=group:BUNDLE data a b c d"), count("a=ice-lite"), count("a=candidate:1 1 udp 2130706431 192.0.2.1 7000 typ host")), (1, 1, 5), "{browser}");
            assert!(answer.sdp.ends_with("m=video 0 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\na=mid:e\r\n"), "{browser}: a section no slot names is rejected");

            // Each slot is the section its MID names, in the direction offer and policy both allow.
            let slots = [answer.audio[0].as_ref().map(|s| (s.mid.as_str(), s.direction, s.local_ssrc, s.remote_ssrcs.clone(), s.stereo)),
                         answer.audio[1].as_ref().map(|s| (s.mid.as_str(), s.direction, s.local_ssrc, s.remote_ssrcs.clone(), s.stereo))];
            assert_eq!(slots, [Some(("a", Direction::SendRecv, 11, vec![1001], false)), Some(("b", Direction::SendOnly, 12, vec![], true))], "{browser}");
            let (cam, shr) = (answer.video[0].as_ref().unwrap(), answer.video[1].as_ref().unwrap());
            assert_eq!((cam.slot, cam.mid.as_str(), cam.direction, cam.local_ssrc, &cam.remote_ssrcs[..]), (VideoSlot::Camera, "c", Direction::SendRecv, 21, &[2001, 2002][..]), "{browser}");
            assert_eq!((shr.slot, shr.mid.as_str(), shr.direction, shr.local_ssrc), (VideoSlot::Share, "d", Direction::RecvOnly, 22), "{browser}");
            assert_eq!((cam.payload_type, cam.profile_level_id.as_str(), cam.constrained_baseline), camera, "{browser}: the profile of a stream we send");
            assert_eq!((shr.payload_type, shr.profile_level_id.as_str(), shr.constrained_baseline), share, "{browser}: the profile of a stream we receive");
            assert_eq!(answer.mid_ext_id, Some(4), "{browser}");

            // What each video section says, once per section that says it.
            for (pt, profile, _) in [camera, share] {
                let sections = if camera.0 == share.0 { 2 } else { 1 };
                for line in [format!("m=video 9 UDP/TLS/RTP/SAVPF {pt}"), format!("a=rtpmap:{pt} H264/90000"),
                    format!("a=fmtp:{pt} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile}"),
                    format!("a=rtcp-fb:{pt} nack"), format!("a=rtcp-fb:{pt} nack pli"), format!("a=rtcp-fb:{pt} ccm fir"), format!("a=rtcp-fb:{pt} goog-remb")] {
                    assert_eq!(count(&line), sections, "{browser}: {line}");
                }
            }
            for (line, times) in [("a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid", 4), ("a=rtcp-mux", 4), ("a=sendrecv", 2), ("a=sendonly", 1), ("a=recvonly", 1),
                ("a=msid:town-guest voice-audio", 1), ("a=msid:town-guest share-audio", 1), ("a=msid:town-guest camera-video", 1), ("a=msid:town-guest share-video", 0),
                ("a=ssrc:11 cname:home", 1), ("a=ssrc:12 cname:home", 1), ("a=ssrc:21 cname:home", 1), ("a=ssrc:22 cname:home", 0),
                ("a=fmtp:111 minptime=10;useinbandfec=1;usedtx=1;stereo=0;sprop-stereo=0;maxaveragebitrate=32000", 1),
                ("a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1;maxaveragebitrate=96000", 1), ("a=ptime:20", 2), ("a=maxptime:20", 2)] {
                assert_eq!(count(line), times, "{browser}: {line}");
            }
            let order: Vec<&str> = lines.iter().filter(|l| l.starts_with("m=")).map(|l| l.split(' ').next().unwrap()).collect();
            assert_eq!(order, ["m=application", "m=audio", "m=audio", "m=video", "m=video", "m=video"], "{browser}: the offer's order");
            let config = crate::media::MediaConfig::from_answer(&answer);
            assert_eq!((config.mid_ext_id, &config.video[1].as_ref().unwrap().mid[..], config.audio[1].as_ref().unwrap().direction), (Some(4), &b"d"[..], Direction::SendOnly), "{browser}");
        }

        // The policy closes what the visitor may not do: nothing is sent or heard on a slot it forbids.
        let offer = parse_offer(&slots_offer(CHROME, BLINK, ""));
        let watch_only = SessionAccept {
            audio: [request("a", Direction::Inactive), request("b", Direction::SendOnly)],
            video: [request("c", Direction::Inactive), request("d", Direction::SendOnly)], ..accept.clone()
        };
        let answer = answer_multi_session(&offer, &local, &watch_only).unwrap();
        assert_eq!([answer.audio[0].as_ref().unwrap().direction, answer.audio[1].as_ref().unwrap().direction,
                    answer.video[0].as_ref().unwrap().direction, answer.video[1].as_ref().unwrap().direction],
            [Direction::Inactive, Direction::SendOnly, Direction::Inactive, Direction::Inactive], "the browser offered to send its share only; we may only send ours");
        assert_eq!(answer.sdp.matches("a=inactive\r\n").count(), 3);
        assert!(answer.sdp.contains("a=group:BUNDLE data a b c d\r\n"), "a closed slot stays in the bundle, to open later");
        // A later offer with a higher version is answered on the same transport.
        let mut later = offer.clone();
        later.session_version += 1;
        let again = answer_multi_session(&later, &local, &watch_only).unwrap();
        assert_eq!(again.sdp.replacen(&format!("o=- 1 {} ", later.session_version), &format!("o=- 1 {} ", offer.session_version), 1), answer.sdp);

        // A slot must name one section of its kind inside the bundle, and no two the same.
        let with = |change: &dyn Fn(&mut SessionAccept)| { let mut a = accept.clone(); change(&mut a); answer_multi_session(&offer, &local, &a) };
        assert_eq!(with(&|a| a.audio[1] = request("zz", Direction::SendRecv)).err(), Some(SdpError::InvalidSession), "an unknown MID");
        assert_eq!(with(&|a| a.audio[1] = request("", Direction::SendRecv)).err(), Some(SdpError::InvalidSession), "an empty MID");
        assert_eq!(with(&|a| a.audio[1] = request("c", Direction::SendRecv)).err(), Some(SdpError::InvalidSession), "a video section as an audio slot");
        assert_eq!(with(&|a| a.video[1] = request("c", Direction::SendRecv)).err(), Some(SdpError::InvalidSession), "one section for two slots");
        assert_eq!(with(&|a| a.video[1] = request("data", Direction::SendRecv)).err(), Some(SdpError::InvalidSession), "the data section as a slot");
        let mut unbundled = offer.clone();
        unbundled.bundle.retain(|mid| mid != "d");
        assert_eq!(answer_multi_session(&unbundled, &local, &accept).err(), Some(SdpError::InvalidSession), "a section outside the bundle");
        let mode0 = slots_offer(CHROME, &[(104, "packetization-mode=0;profile-level-id=42e01f")], "");
        assert_eq!(answer_multi_session(&parse_offer(&mode0), &local, &accept).err(), Some(SdpError::NoH264));
        let only_data = answer_multi_session(&offer, &local, &SessionAccept { data: true, ..SessionAccept::default() }).unwrap();
        assert_eq!((only_data.sdp.matches("\r\nm=audio 0 ").count(), only_data.sdp.matches("\r\nm=video 0 ").count(), only_data.mid_ext_id), (2, 2, None), "no slot named: every media section rejected");

        assert_eq!([Direction::negotiate(Direction::RecvOnly, Direction::SendRecv), Direction::negotiate(Direction::SendRecv, Direction::SendOnly),
                    Direction::negotiate(Direction::RecvOnly, Direction::SendOnly), Direction::negotiate(Direction::SendRecv, Direction::SendRecv)],
            [Direction::RecvOnly, Direction::SendOnly, Direction::Inactive, Direction::SendRecv]);
    }
}
