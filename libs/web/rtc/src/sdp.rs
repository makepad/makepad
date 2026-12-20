//! SDP text: what `createOffer` / `createAnswer` write, what a remote description says beyond
//! `JsepSession`, and the candidate lines added to descriptions while ICE gathers.
//!
//! Sections are written line for line in the order browsers use. They name only the codecs,
//! feedback and header extensions this engine runs: a peer sends whatever an offer lists.

use crate::{
    audio_codec::AudioCodec,
    candidate::CandidateInfo,
    datachannel::MAX_DC_MESSAGE_BYTES, peer_state::IceCandidateInit, stream::TrackKind, RtcError,
};
use makepad_network::tls::os_random;
use makepad_webrtc::{
    dtls12::{format_sdp_fingerprint, Fingerprints},
    ice_full::{CandidateKind, IceCandidate},
    sdp_jsep::{
        self, CodecInfo, Direction, JsepMedia, JsepSession, MediaKind, SetupRole,
    },
};
pub(crate) use makepad_webrtc::sdp_jsep::{EXT_AUDIO_LEVEL, EXT_MID, EXT_RID, EXT_TWCC};
use std::{collections::HashSet, fmt::Write as _, net::IpAddr};

pub(crate) const SCTP_PORT: u16 = 5000;
/// The stream id a remote track gets when its section names none at all.
pub(crate) const DEFAULT_STREAM_ID: &str = "default";
pub(crate) const EXT_REPAIRED_RID: &str = "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id";
/// The header extensions offered, under the ids browsers give them.
const EXTENSIONS: [(u8, &str); 5] = [(1, EXT_AUDIO_LEVEL), (4, EXT_MID), (10, EXT_RID), (11, EXT_REPAIRED_RID), (3, EXT_TWCC)];
const FIRST_DYNAMIC_PT: u8 = 96;

/// `n` random RFC 8839 `ice-char`s (6 bits each).
pub(crate) fn ice_chars(n: usize) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b = vec![0u8; n];
    let _ = os_random(&mut b);
    b.iter().map(|x| char::from(ALPHABET[usize::from(x & 63)])).collect()
}

/// One local ICE generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IceCredentials {
    pub ufrag: String,
    pub pwd: String,
}

impl IceCredentials {
    pub fn generate() -> Self {
        Self { ufrag: ice_chars(4), pwd: ice_chars(24) }
    }
}

/// One `m=` section of a local description.
pub(crate) struct LocalSection {
    pub mid: String,
    pub kind: MediaKind,
    pub proto: String,
    /// Port 0: refused, or its transceiver stopped.
    pub rejected: bool,
    pub direction: Direction,
    pub extmaps: Vec<(u8, &'static str)>,
    pub codecs: Vec<CodecInfo>,
    pub streams: Vec<String>,
    /// The sender's id, the track half of `a=msid`.
    pub sender: String,
    pub ssrc: u32,
    pub rtx_ssrc: Option<u32>,
    /// The simulcast layers that are sent. They are told apart by these names, not by SSRC.
    pub rids: Vec<String>,
    /// The type and formats of a section nobody here knows. It is always refused.
    pub unknown: Option<(String, String)>,
}

impl LocalSection {
    /// Refuses a section of a description.
    pub fn refusing(m: &JsepMedia) -> Self {
        let unknown = (m.kind == MediaKind::Other).then(|| (m.media_type.clone(), m.formats.clone()));
        Self { rejected: true, unknown, ..Self::new(m.mid.clone(), m.kind, m.proto.clone()) }
    }

    pub fn new(mid: String, kind: MediaKind, proto: String) -> Self {
        Self {
            mid, kind, proto, rejected: false, direction: Direction::Inactive, extmaps: Vec::new(),
            codecs: Vec::new(), streams: Vec::new(), sender: String::new(), ssrc: 0, rtx_ssrc: None,
            rids: Vec::new(), unknown: None,
        }
    }
}

pub(crate) struct LocalSession<'a> {
    pub id: u64,
    pub version: u64,
    pub ice: &'a IceCredentials,
    /// Of each certificate, the one that is shown first.
    pub fingerprints: &'a [[u8; 32]],
    pub cname: &'a str,
    pub setup: SetupRole,
    pub bundle: Vec<String>,
    pub sections: Vec<LocalSection>,
}

impl LocalSession<'_> {
    pub fn write(&self) -> String {
        let mut o = String::with_capacity(512 + self.sections.len() * 1024);
        macro_rules! line {
            ($($t:tt)*) => {{ let _ = write!(o, $($t)*); o.push_str("\r\n"); }};
        }
        line!("v=0");
        line!("o=- {} {} IN IP4 127.0.0.1", self.id, self.version);
        line!("s=-");
        line!("t=0 0");
        if !self.bundle.is_empty() {
            line!("a=group:BUNDLE {}", self.bundle.join(" "));
        }
        line!("a=extmap-allow-mixed");
        let mut streams: Vec<&str> = Vec::new();
        for s in self.sections.iter().filter(|s| s.direction.sends()).flat_map(|s| &s.streams) {
            if !streams.contains(&s.as_str()) {
                streams.push(s);
            }
        }
        let wms: String = streams.iter().flat_map(|s| [" ", s]).collect();
        line!("a=msid-semantic: WMS{wms}");
        for s in &self.sections {
            let port = if s.rejected { 0 } else { 9 };
            let media = matches!(s.kind, MediaKind::Audio | MediaKind::Video);
            if let Some((name, formats)) = &s.unknown {
                line!("m={name} {port} {} {formats}", s.proto);
            } else if media {
                let pts: String = s.codecs.iter().flat_map(|c| [Some(c.pt), c.rtx_pt]).flatten()
                    .map(|pt| format!(" {pt}")).collect();
                let pts = if pts.is_empty() { " 0" } else { &pts };
                line!("m={} {port} {}{pts}", s.kind.as_str(), s.proto);
            } else {
                line!("m=application {port} {} webrtc-datachannel", s.proto);
            }
            line!("c=IN IP4 0.0.0.0");
            if media {
                line!("a=rtcp:9 IN IP4 0.0.0.0");
            }
            if s.rejected {
                line!("a=mid:{}", s.mid);
                if s.kind != MediaKind::Application {
                    line!("a=inactive");
                }
                continue;
            }
            line!("a=ice-ufrag:{}", self.ice.ufrag);
            line!("a=ice-pwd:{}", self.ice.pwd);
            line!("a=ice-options:trickle");
            for fingerprint in self.fingerprints { line!("a=fingerprint:sha-256 {}", format_sdp_fingerprint(fingerprint)); }
            line!("a=setup:{}", self.setup.as_str());
            line!("a=mid:{}", s.mid);
            if !media {
                line!("a=sctp-port:{SCTP_PORT}");
                line!("a=max-message-size:{MAX_DC_MESSAGE_BYTES}");
                continue;
            }
            for (id, uri) in &s.extmaps {
                line!("a=extmap:{id} {uri}");
            }
            line!("a={}", s.direction.as_str());
            let no_stream = ["-".to_string()];
            let streams: &[String] = if s.streams.is_empty() { &no_stream } else { &s.streams };
            if s.direction.sends() {
                for stream in streams {
                    line!("a=msid:{stream} {}", s.sender);
                }
            }
            line!("a=rtcp-mux");
            line!("a=rtcp-rsize");
            for c in &s.codecs {
                let channels = c.channels.map(|n| format!("/{n}")).unwrap_or_default();
                line!("a=rtpmap:{} {}/{}{channels}", c.pt, c.name, c.clock_rate);
                if s.kind == MediaKind::Video {
                    let rate = if s.extmaps.iter().any(|(_, uri)| *uri == EXT_TWCC) { "transport-cc" } else { "goog-remb" };
                    for fb in [rate, "ccm fir", "nack", "nack pli"] {
                        line!("a=rtcp-fb:{} {fb}", c.pt);
                    }
                }
                if let Some(fmtp) = &c.fmtp {
                    line!("a=fmtp:{} {fmtp}", c.pt);
                }
                if let Some(rtx) = c.rtx_pt {
                    line!("a=rtpmap:{rtx} rtx/90000");
                    line!("a=fmtp:{rtx} apt={}", c.pt);
                }
            }
            if s.direction.sends() && !s.rids.is_empty() {
                for rid in &s.rids { line!("a=rid:{rid} send"); }
                if s.rids.len() > 1 { line!("a=simulcast:send {}", s.rids.join(";")); }
            }
            if s.direction.sends() && s.rids.len() < 2 {
                let rtx = s.rtx_ssrc.filter(|_| s.codecs.iter().any(|c| c.rtx_pt.is_some()));
                if let Some(rtx) = rtx {
                    line!("a=ssrc-group:FID {} {rtx}", s.ssrc);
                }
                for ssrc in [Some(s.ssrc), rtx].into_iter().flatten() {
                    line!("a=ssrc:{ssrc} cname:{}", self.cname);
                    line!("a=ssrc:{ssrc} msid:{} {}", streams[0], s.sender);
                }
            }
        }
        o
    }
}

/// A parsed description plus, per section, the streams its track belongs to.
#[derive(Clone)]
pub(crate) struct ParsedSdp {
    pub session: JsepSession,
    pub streams: Vec<Vec<String>>,
}

impl ParsedSdp {
    pub fn section(&self, mid: &str) -> Option<(&JsepMedia, &[String])> {
        let i = self.session.media.iter().position(|m| m.mid == mid)?;
        Some((&self.session.media[i], &self.streams[i]))
    }

    /// The data channel section that is in use.
    pub fn data(&self) -> Option<&JsepMedia> {
        self.session.media.iter().find(|m| m.kind == MediaKind::Application && m.port != 0)
    }

    /// The section whose transport every bundled section shares.
    pub fn transport(&self) -> Option<(usize, &JsepMedia)> {
        self.session.media.iter().enumerate().find(|(_, m)| m.port != 0)
    }

    pub fn ufrag(&self) -> Option<&str> {
        self.transport()?.1.ice_ufrag.as_deref().or(self.session.ice_ufrag.as_deref())
    }

    pub fn pwd(&self) -> Option<&str> {
        self.transport()?.1.ice_pwd.as_deref().or(self.session.ice_pwd.as_deref())
    }

    pub fn fingerprints(&self) -> &Fingerprints {
        self.transport().map(|(_, m)| &m.fingerprints).filter(|f| !f.is_empty()).unwrap_or(&self.session.fingerprints)
    }

    /// Whether the certificate is named, if only by a hash function that is not used here.
    pub fn names_certificate(&self) -> bool {
        !self.fingerprints().is_empty() || self.session.other_fingerprint || self.transport().is_some_and(|(_, m)| m.other_fingerprint)
    }

    pub fn trickles(&self) -> bool {
        let section = self.transport().into_iter().flat_map(|(_, m)| &m.ice_options);
        self.session.ice_options.iter().chain(section).any(|o| o == "trickle")
    }

    pub fn setup(&self) -> Option<SetupRole> {
        self.transport()?.1.setup.or(self.session.setup)
    }
}

/// Whether two descriptions made here differ in no more than the version in their `o=` line.
pub(crate) fn same_content(a: &str, b: &str) -> bool { a.lines().skip(2).eq(b.lines().skip(2)) }

/// The attributes a description made here may come back with: the ones written here, and the ones
/// an application may add that are understood.
const LOCAL_ATTRIBUTES: [&str; 35] = [
    "group", "extmap-allow-mixed", "msid-semantic", "ice-ufrag", "ice-pwd", "ice-options", "fingerprint", "setup", "mid",
    "sctp-port", "max-message-size", "extmap", "sendrecv", "sendonly", "recvonly", "inactive", "msid", "rtcp", "rtcp-mux",
    "rtcp-rsize", "rtpmap", "rtcp-fb", "fmtp", "ssrc", "ssrc-group", "candidate", "end-of-candidates", "bundle-only", "rid",
    "simulcast", "ptime", "maxptime", "rtcp-mux-only", "sctpmap", "ice-lite",
];

/// The first attribute an edited local description asks for that nothing here would do.
pub(crate) fn unknown_attribute(sdp: &str) -> Option<&str> {
    sdp.lines().filter_map(|l| l.trim().strip_prefix("a=")).map(|a| a.split(':').next().unwrap_or(a))
        .find(|name| !LOCAL_ATTRIBUTES.contains(name))
}

/// Whether `s` can be an RFC 8839 ufrag or password of at least `min` characters.
pub(crate) fn is_ice_credential(s: &str, min: usize) -> bool {
    (min..=256).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
}

/// Whether a section of `kind` can have the header extension `uri`.
fn extension_fits(kind: MediaKind, uri: &str) -> bool {
    match uri {
        EXT_AUDIO_LEVEL => kind == MediaKind::Audio,
        EXT_RID | EXT_REPAIRED_RID | EXT_TWCC => kind == MediaKind::Video,
        _ => uri == EXT_MID,
    }
}

fn is_media_line(line: &str) -> bool { line.trim_start().starts_with("m=") }

pub(crate) fn parse(sdp: &str) -> Result<ParsedSdp, RtcError> {
    let read = |sdp: &str| sdp_jsep::parse_sdp_lines(sdp)
        .map_err(|(e, line)| RtcError::SdpSyntaxError { line: line as u32, message: format!("invalid SDP: {e:?}") });
    let invalid = |why: String| Err(RtcError::OperationError(format!("invalid SDP: {why}")));
    let mut session = if sdp.lines().any(is_media_line) {
        read(sdp)?
    } else {
        // A connection with nothing to negotiate yet has no sections; the parser wants one.
        let mut s = read(&format!("{}\r\nm=audio 0 UDP/TLS/RTP/SAVPF 0\r\n", sdp.trim_end()))?;
        s.media.clear();
        s
    };
    // `(stream, track)` of every `a=msid` line, and of the older `a=ssrc ... msid` form.
    let mut msids: Vec<(Vec<(&str, &str)>, Vec<(&str, &str)>)> = Vec::new();
    let mut seen_msids = HashSet::new();
    for line in sdp.lines().map(str::trim) {
        if is_media_line(line) {
            msids.push(Default::default());
            continue;
        }
        // Port 0 here means "only as part of the bundle", not rejected.
        if line == "a=bundle-only" {
            if let Some(m) = msids.len().checked_sub(1).and_then(|i| session.media.get_mut(i)) {
                if m.port == 0 && session.bundle_mids.contains(&m.mid) { m.port = 9; }
            }
        }
        let section = msids.len();
        let Some((ids, old)) = msids.last_mut() else { continue };
        let (list, value) = if let Some(v) = line.strip_prefix("a=msid:") {
            (ids, v)
        } else if let Some((_, v)) = line.strip_prefix("a=ssrc:").and_then(|r| r.split_once(" msid:")) {
            (old, v)
        } else {
            continue;
        };
        let mut parts = value.split_whitespace();
        if let Some(stream) = parts.next() {
            let id = (stream, parts.next().unwrap_or_default());
            if seen_msids.insert((section, line.starts_with("a=msid:"), id)) {
                list.push(id);
            }
        }
    }
    let mut mids = HashSet::new();
    let mut active = HashSet::new();
    for (m, (ids, _)) in session.media.iter().zip(&msids) {
        if m.names_mid && !mids.insert(&m.mid) {
            return invalid(format!("two sections have the mid {:?}", m.mid));
        }
        if m.port != 0 && ids.iter().any(|id| !matches!(id.1, "" | "-") && !active.insert((m.kind.as_str(), *id))) {
            return invalid("two sections have the same msid".into());
        }
    }
    let streams = msids.into_iter().map(|(ids, old)| {
        let ids = if ids.is_empty() { old } else { ids };
        if ids.is_empty() { return vec![DEFAULT_STREAM_ID.to_string()]; }
        let mut out: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for (stream, _) in ids {
            if stream != "-" && seen.insert(stream) { out.push(stream.to_string()); }
        }
        out
    }).collect();
    Ok(ParsedSdp { session, streams })
}

pub(crate) fn fmtp_param<'a>(fmtp: Option<&'a str>, key: &str) -> Option<&'a str> {
    fmtp?.split(';').filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(key)).map(|(_, v)| v.trim())
}

/// RFC 4733: key presses, sent in place of the audio, by its clock.
const EVENTS: &str = "telephone-event";

pub(crate) fn is_event(c: &CodecInfo) -> bool { c.name.eq_ignore_ascii_case(EVENTS) }

/// The payload type of the events that go with audio of `clock_rate`.
pub(crate) fn event_type(codecs: &[CodecInfo], clock_rate: u32) -> Option<u8> {
    codecs.iter().find(|c| is_event(c) && c.clock_rate == clock_rate).map(|c| c.pt)
}

/// Standalone callers negotiate the portable H.264 profile. The browser
/// additionally negotiates platform codecs with a matching send and receive path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaProfile { Baseline, Browser }

impl MediaProfile {
    fn vp8(self) -> bool {
        #[cfg(feature = "video-codec")]
        { self == Self::Browser && makepad_video::vp8_available() }
        #[cfg(not(feature = "video-codec"))]
        { false }
    }
}

/// Whether this engine encodes and decodes the codec a payload type names, or takes its events.
pub(crate) fn supports(profile: MediaProfile, kind: MediaKind, c: &CodecInfo) -> bool {
    match kind {
        MediaKind::Audio => is_event(c) && matches!(c.clock_rate, 8_000 | 48_000) || AudioCodec::named(&c.name, c.clock_rate).is_some(),
        MediaKind::Video if c.clock_rate != 90_000 || c.channels.is_some() => false,
        MediaKind::Video if c.name.eq_ignore_ascii_case("vp8") => profile.vp8(),
        // Access units are split over packets, so mode 0 (one NAL unit per packet) cannot work.
        MediaKind::Video => c.name.eq_ignore_ascii_case("h264")
            && fmtp_param(c.fmtp.as_deref(), "packetization-mode").is_none_or(|m| m == "1")
            && fmtp_param(c.fmtp.as_deref(), "profile-level-id").is_none_or(|p| ["42", "4d", "4D", "64"].iter().any(|x| p.starts_with(x))),
        MediaKind::Application | MediaKind::Other => false,
    }
}

/// The codecs of a remote section this engine encodes and decodes, in the peer's order.
pub(crate) fn supported_codecs(profile: MediaProfile, m: &JsepMedia) -> Vec<CodecInfo> {
    m.codecs.iter().filter(|c| supports(profile, m.kind, c)).cloned().collect()
}

/// An `RTCRtpCodecCapability`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpCodecCapability {
    pub mime_type: String,
    pub clock_rate: u32,
    pub channels: Option<u8>,
    pub sdp_fmtp_line: Option<String>,
}

impl RtpCodecCapability {
    pub(crate) fn of(kind: TrackKind, c: &CodecInfo) -> Self {
        Self { mime_type: format!("{}/{}", kind.as_str(), c.name), clock_rate: c.clock_rate,
            // Audio that names no number of channels has one (RFC 8866 section 6.6).
            channels: c.channels.or((kind == TrackKind::Audio).then_some(1)), sdp_fmtp_line: c.fmtp.clone() }
    }

    /// The codec that repeats the packets of `c`.
    pub(crate) fn repeating(kind: TrackKind, c: &CodecInfo) -> Self {
        Self { mime_type: format!("{}/rtx", kind.as_str()), clock_rate: c.clock_rate, channels: None, sdp_fmtp_line: Some(format!("apt={}", c.pt)) }
    }

    /// Whether it only repeats packets of others.
    pub(crate) fn is_repair(&self) -> bool { self.mime_type.to_ascii_lowercase().ends_with("/rtx") }

    /// Whether it carries media of its own: neither the packets of others nor events.
    pub(crate) fn is_media(&self) -> bool { !self.is_repair() && !self.mime_type.to_ascii_lowercase().ends_with(EVENTS) }

    /// W3C "codec dictionary match".
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.mime_type.eq_ignore_ascii_case(&other.mime_type) && self.clock_rate == other.clock_rate
            && self.channels == other.channels && self.sdp_fmtp_line == other.sdp_fmtp_line
    }

    /// Whether a section calls this codec `c`. Sides write parameters their own way, and the level
    /// of H.264 is settled apart from the profile.
    pub(crate) fn names(&self, kind: TrackKind, c: &CodecInfo) -> bool {
        let Some((top, name)) = self.mime_type.split_once('/') else { return false };
        top.eq_ignore_ascii_case(kind.as_str()) && matches_codec(name, self.clock_rate, self.sdp_fmtp_line.as_deref(), c)
    }
}

/// Without a level it is level 1 of the Baseline profile.
pub(crate) fn profile_level_id(fmtp: Option<&str>) -> u32 {
    fmtp_param(fmtp, "profile-level-id").and_then(|p| u32::from_str_radix(p, 16).ok()).unwrap_or(0x42_000a)
}

/// The H.264 profile of a payload type, and whether it keeps to the constrained tools.
fn h264_profile(fmtp: Option<&str>) -> (u32, bool) {
    let id = profile_level_id(fmtp);
    (id >> 16, id & 0x4000 != 0)
}

fn matches_codec(name: &str, clock_rate: u32, fmtp: Option<&str>, c: &CodecInfo) -> bool {
    name.eq_ignore_ascii_case(&c.name) && clock_rate == c.clock_rate
        && (!name.eq_ignore_ascii_case("h264") || h264_profile(fmtp) == h264_profile(c.fmtp.as_deref()))
}

pub(crate) fn same_codec(a: &CodecInfo, b: &CodecInfo) -> bool {
    matches_codec(&a.name, a.clock_rate, a.fmtp.as_deref(), b)
}

/// `codecs` as `setCodecPreferences` wants them: only those, in that order, and repeated only when
/// that is among them.
pub(crate) fn prefer(kind: TrackKind, codecs: Vec<CodecInfo>, preferences: &[RtpCodecCapability]) -> Vec<CodecInfo> {
    if preferences.is_empty() { return codecs; }
    let repair = preferences.iter().any(RtpCodecCapability::is_repair);
    let mut out: Vec<CodecInfo> = Vec::new();
    for p in preferences {
        for c in codecs.iter().filter(|c| p.names(kind, c)) {
            if out.iter().any(|o| o.pt == c.pt) { continue; }
            out.push(CodecInfo { rtx_pt: c.rtx_pt.filter(|_| repair), ..c.clone() });
        }
    }
    out
}

/// What `RTCRtpSender.getCapabilities` and `RTCRtpReceiver.getCapabilities` report: the codecs and
/// header extensions an offer names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpCapabilities {
    pub codecs: Vec<RtpCodecCapability>,
    pub header_extensions: Vec<&'static str>,
}

pub(crate) fn media_kind(kind: TrackKind) -> MediaKind {
    match kind { TrackKind::Audio => MediaKind::Audio, TrackKind::Video => MediaKind::Video }
}

pub fn rtp_capabilities(kind: TrackKind) -> RtpCapabilities {
    capabilities(MediaProfile::Baseline, kind)
}

pub fn browser_rtp_capabilities(kind: TrackKind) -> RtpCapabilities {
    capabilities(MediaProfile::Browser, kind)
}

pub(crate) fn capabilities(profile: MediaProfile, kind: TrackKind) -> RtpCapabilities {
    let offered = offered_codecs(profile, media_kind(kind), &[]);
    let mut codecs: Vec<_> = offered.iter().map(|c| RtpCodecCapability::of(kind, c)).collect();
    // Retransmission is listed once for all codecs, after the first.
    if let Some(c) = offered.iter().find(|c| c.rtx_pt.is_some()) {
        codecs.insert(1, RtpCodecCapability { sdp_fmtp_line: None, ..RtpCodecCapability::repeating(kind, c) });
    }
    let header_extensions = offered_extmaps(media_kind(kind), &[]).into_iter().map(|(_, uri)| uri).collect();
    RtpCapabilities { codecs, header_extensions }
}

/// Whether a connection can carry `content_type`, an RTP media type with format parameters like
/// `video/H264; packetization-mode=1`.
pub fn supports_rtp_type(kind: TrackKind, content_type: &str) -> bool {
    let (essence, params) = content_type.split_once(';').unwrap_or((content_type, ""));
    let Some((top, name)) = essence.trim().split_once('/') else { return false };
    let clock_rates: &[u32] = match kind { TrackKind::Audio => &[48_000, 8_000], TrackKind::Video => &[90_000] };
    top.eq_ignore_ascii_case(kind.as_str()) && clock_rates.iter().any(|clock_rate| {
        let codec = CodecInfo { pt: 0, name: name.into(), clock_rate: *clock_rate, channels: None, fmtp: Some(params.replace('"', "")), rtx_pt: None };
        supports(MediaProfile::Browser, media_kind(kind), &codec) && !is_event(&codec)
    })
}

/// Default after explicit encoding and transceiver preferences. VP8 is negotiated
/// only with a working encoder and decoder. H.264 can be receive-only on hosts
/// whose encoder cannot produce Constrained Baseline.
pub(crate) fn send_codec(codecs: &[CodecInfo]) -> Option<&CodecInfo> {
    codecs.iter().find(|c| c.name.eq_ignore_ascii_case("vp8"))
        .or_else(|| codecs.iter().find(|c| c.name.eq_ignore_ascii_case("h264") && h264_profile(c.fmtp.as_deref()) == (0x42, true)))
        .or_else(|| codecs.iter().find(|c| !is_event(c)))
}

/// The codecs a new section offers. `used` holds the payload types other bundled sections gave a
/// meaning; a clash moves to a free one.
fn offered_codecs(profile: MediaProfile, kind: MediaKind, used: &[u8]) -> Vec<CodecInfo> {
    let mut taken = used.to_vec();
    let mut codecs = match kind {
        MediaKind::Audio => [
            (111, "opus", 48_000, Some(2), Some("minptime=10;useinbandfec=1")),
            (0, "PCMU", 8_000, None, None), (8, "PCMA", 8_000, None, None),
            (110, EVENTS, 48_000, None, None), (126, EVENTS, 8_000, None, None),
        ].into_iter().map(|(pt, name, clock_rate, channels, fmtp)| CodecInfo {
            pt, name: name.into(), clock_rate, channels, fmtp: fmtp.map(str::to_string), rtx_pt: None,
        }).collect(),
        MediaKind::Video => [(103, 104, "420033"), (109, 114, "42e033"), (117, 118, "4d0033"), (119, 120, "640033")]
            .into_iter().map(|(pt, rtx, profile)| CodecInfo {
                pt, name: "H264".into(), clock_rate: 90_000, channels: None,
                fmtp: Some(format!("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile}")),
                rtx_pt: Some(rtx),
            }).collect(),
        MediaKind::Application | MediaKind::Other => Vec::new(),
    };
    if kind == MediaKind::Video && profile.vp8() {
        codecs.push(CodecInfo { pt: 96, name: "VP8".into(), clock_rate: 90_000, channels: None, fmtp: None, rtx_pt: Some(97) });
    }
    let wanted: Vec<u8> = codecs.iter().flat_map(|c| [Some(c.pt), c.rtx_pt]).flatten().collect();
    let mut place = |pt: u8| {
        let pt = if !used.contains(&pt) { pt } else {
            (FIRST_DYNAMIC_PT..128).find(|p| !taken.contains(p) && !wanted.contains(p))?
        };
        taken.push(pt);
        Some(pt)
    };
    codecs.retain_mut(|c| {
        let Some(pt) = place(c.pt) else { return false };
        c.pt = pt;
        c.rtx_pt = c.rtx_pt.and_then(&mut place);
        true
    });
    codecs
}

/// Every codec of `kind` this side has, under the payload types the sections in use gave them. The
/// rest gets types that are free in the bundle (`used`).
pub(crate) fn codec_table(profile: MediaProfile, kind: MediaKind, live: &[&JsepMedia], used: &mut Vec<u8>) -> Vec<CodecInfo> {
    let mut table: Vec<CodecInfo> = Vec::new();
    for c in live.iter().filter(|m| m.kind == kind).flat_map(|m| &m.codecs) {
        match table.iter_mut().find(|t| t.pt == c.pt) {
            Some(known) => known.rtx_pt = known.rtx_pt.or(c.rtx_pt),
            None => table.push(c.clone()),
        }
    }
    for c in offered_codecs(profile, kind, used) {
        match table.iter_mut().find(|t| same_codec(t, &c)) {
            Some(known) => known.rtx_pt = known.rtx_pt.or(c.rtx_pt),
            None => table.push(c),
        }
    }
    used.extend(table.iter().flat_map(|c| [Some(c.pt), c.rtx_pt]).flatten());
    table
}

/// The header extensions a new section offers. A bundle maps each URI to one id, so `existing`
/// (the maps of the other sections) decides first.
pub(crate) fn offered_extmaps(kind: MediaKind, existing: &[(u8, &str)]) -> Vec<(u8, &'static str)> {
    let mut out: Vec<(u8, &'static str)> = Vec::new();
    for (id, uri) in EXTENSIONS.into_iter().filter(|(_, uri)| extension_fits(kind, uri)) {
        let known = existing.iter().find(|(_, u)| *u == uri).map(|(i, _)| *i);
        let free = |i: &u8| !existing.iter().any(|(e, _)| e == i) && !out.iter().any(|(o, _)| o == i);
        if let Some(id) = known.or_else(|| Some(id).filter(free)).or_else(|| (1..=14).find(free)) {
            out.push((id, uri));
        }
    }
    out
}

/// The header extensions of a remote section this engine understands, under the peer's ids.
pub(crate) fn supported_extmaps(m: &JsepMedia) -> Vec<(u8, &'static str)> {
    m.extmaps.iter().filter_map(|e| {
        if e.uri == EXT_TWCC && !m.transport_cc { return None; }
        EXTENSIONS.into_iter().find(|(_, uri)| *uri == e.uri && extension_fits(m.kind, uri)).map(|(_, uri)| (e.id, uri))
    }).collect()
}

/// The `candidate:` line script sees. An address kept from script leaves no trace in the related
/// address, and no hint about the network behind it.
pub(crate) fn candidate_line(c: &IceCandidate, ufrag: &str, hidden: bool) -> String {
    let host = c.mdns_host.clone().unwrap_or_else(|| c.addr.ip().to_string());
    let mut s = format!("candidate:{} {} udp {} {host} {} typ {}", c.foundation, c.component, c.priority, c.addr.port(), c.kind.as_sdp());
    if c.kind != CandidateKind::Host {
        match c.related_addr {
            Some(a) if !hidden => { let _ = write!(s, " raddr {} rport {}", a.ip(), a.port()); }
            _ => s.push_str(if c.addr.is_ipv4() { " raddr 0.0.0.0 rport 0" } else { " raddr :: rport 0" }),
        }
    }
    let _ = write!(s, " generation 0 ufrag {ufrag}");
    if hidden { s.push_str(" network-cost 999"); }
    s
}

/// Whether `line` has what it takes to be a candidate, `a=` or not. Kinds that cannot be used here
/// (TCP, or a host name that is not an mDNS one) count, and so do ones that bend the grammar.
pub(crate) fn is_candidate(line: &str) -> bool {
    let words: Vec<&str> = line.strip_prefix("a=").unwrap_or(line).strip_prefix("candidate:").unwrap_or_default().split_whitespace().collect();
    let [_, component, _, priority, _, port, typ, kind, ..] = words[..] else { return false };
    component.parse().is_ok_and(|c: u16| (1..=256).contains(&c)) && priority.parse::<u32>().is_ok() && port.parse::<u16>().is_ok()
        && typ.eq_ignore_ascii_case("typ") && CandidateKind::parse_sdp(kind).is_some()
}

/// The candidates in the text of a remote description, each once: bundled sections repeat them.
pub(crate) fn candidates_of(text: &str, parsed: &ParsedSdp) -> Vec<CandidateInfo> {
    let mut found: Vec<CandidateInfo> = Vec::new();
    let mut sections = parsed.session.media.iter().enumerate();
    let mut section = None;
    for line in text.lines().map(str::trim) {
        if is_media_line(line) { section = sections.next(); }
        let (Some((i, m)), Some(candidate)) = (section, line.strip_prefix("a=").filter(|l| l.starts_with("candidate:"))) else { continue };
        if found.iter().any(|c| c.init.candidate == candidate) { continue; }
        found.push(CandidateInfo::new(IceCandidateInit {
            candidate: candidate.into(), sdp_mid: Some(m.mid.clone()), sdp_mline_index: Some(i as u16),
            username_fragment: m.ice_ufrag.clone().or(parsed.session.ice_ufrag.clone()),
        }));
    }
    found
}

/// The sections of a description a candidate from script speaks about.
/// `None` when it names a section or an ICE generation the description does not have.
pub(crate) fn candidate_sections(remote: &ParsedSdp, c: &IceCandidateInit) -> Option<Vec<usize>> {
    let media = &remote.session.media;
    let mut at: Vec<usize> = match (&c.sdp_mid, c.sdp_mline_index) {
        (Some(mid), _) => vec![media.iter().position(|m| m.mid == *mid)?],
        (None, Some(i)) => vec![Some(usize::from(i)).filter(|i| *i < media.len())?],
        (None, None) => (0..media.len()).collect(),
    };
    if let Some(u) = &c.username_fragment {
        at.retain(|i| media[*i].ice_ufrag.as_deref().or(remote.session.ice_ufrag.as_deref()) == Some(u.as_str()));
        if at.is_empty() { return None; }
    }
    Some(at)
}

/// The byte range of section `index` in `sdp`.
fn section_range(sdp: &str, index: usize) -> Option<(usize, usize)> {
    let mut at = 0;
    let mut starts = sdp.split_inclusive('\n').filter_map(|l| {
        let start = at;
        at += l.len();
        is_media_line(l).then_some(start)
    });
    let start = starts.nth(index)?;
    Some((start, starts.next().unwrap_or(sdp.len())))
}

/// Adds `a=<line>` (`candidate:...` or `end-of-candidates`) to section `index` of a description,
/// once. Candidates go where browsers keep them: ahead of the ICE credentials.
pub(crate) fn add_candidate_line(sdp: &mut String, index: usize, line: &str) {
    let Some((start, end)) = section_range(sdp, index) else { return };
    let line = line.trim();
    let line = line.strip_prefix("a=").unwrap_or(line);
    let newline = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let candidate = line.starts_with("candidate:");
    let (mut at, mut insert) = (start, if candidate { start } else { end });
    for l in sdp[start..end].split_inclusive('\n') {
        at += l.len();
        let l = l.trim();
        if l.strip_prefix("a=") == Some(line) { return; }
        if candidate && ["m=", "c=", "a=rtcp:", "a=candidate:"].iter().any(|p| l.starts_with(p)) { insert = at; }
    }
    let gap = if insert > 0 && !sdp[..insert].ends_with('\n') { newline } else { "" };
    sdp.insert_str(insert, &format!("{gap}a={line}{newline}"));
}

/// Points section `index` at its default candidate (RFC 8829 section 5.2.2), for peers that read the
/// `m=` and `c=` lines instead of the candidates. Relayed beats reflexive beats host.
pub(crate) fn set_default_candidate<'a>(sdp: &mut String, index: usize, candidates: impl IntoIterator<Item = &'a IceCandidate>) {
    let best = candidates.into_iter().filter(|c| c.mdns_host.is_none() && c.addr.is_ipv4())
        .min_by_key(|c| c.kind.type_preference());
    let (Some(best), Some((start, end))) = (best, section_range(sdp, index)) else { return };
    let (IpAddr::V4(ip), port) = (best.addr.ip(), best.addr.port()) else { return };
    let section: String = sdp[start..end].split_inclusive('\n').map(|l| {
        let newline = &l[l.trim_end().len()..];
        if let Some(rest) = l.strip_prefix("m=") {
            let mut parts = rest.trim_end().splitn(3, ' ');
            if let (Some(kind), Some(old), Some(tail)) = (parts.next(), parts.next(), parts.next()) {
                if old != "0" { return format!("m={kind} {port} {tail}{newline}"); }
            }
        } else if l.starts_with("c=") {
            return format!("c=IN IP4 {ip}{newline}");
        } else if l.starts_with("a=rtcp:") {
            return format!("a=rtcp:{port} IN IP4 {ip}{newline}");
        }
        l.to_string()
    }).collect();
    sdp.replace_range(start..end, &section);
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFER: &str = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=ice-ufrag:sess\r\na=group:BUNDLE 0 1\r\n\
        m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=rtcp:9 IN IP4 0.0.0.0\r\na=mid:0\r\na=rtpmap:111 opus/48000/2\r\na=msid:s1 t1\r\na=msid:s2 t1\r\n\
        m=video 0 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\na=bundle-only\r\na=mid:1\r\na=rtpmap:96 VP8/90000\r\na=ssrc:5 msid:old v\r\n\
        m=audio 0 UDP/TLS/RTP/SAVPF 0\r\nc=IN IP4 0.0.0.0\r\na=mid:2\r\na=msid:- t3\r\n\
        m=audio 9 UDP/TLS/RTP/SAVPF 0\r\nc=IN IP4 0.0.0.0\r\na=mid:3\r\n";

    #[test]
    fn sections_tell_their_streams_and_whether_they_are_in_use() {
        let p = parse(OFFER).unwrap();
        let streams: Vec<String> = p.streams.iter().map(|s| s.join(" ")).collect();
        assert_eq!(streams, ["s1 s2", "old", "", "default"]);
        let live: Vec<bool> = p.session.media.iter().map(|m| m.port != 0).collect();
        assert_eq!(live, [true, true, false, true], "port 0 with bundle-only is not a refusal");
        assert_eq!(p.ufrag(), Some("sess"));
        assert!(parse("v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n").unwrap().session.media.is_empty());
    }

    #[test]
    fn default_sender_uses_the_negotiated_codec_with_a_working_pair() {
        let baseline = offered_codecs(MediaProfile::Baseline, MediaKind::Video, &[]);
        let selected = send_codec(&baseline).unwrap();
        assert_eq!(h264_profile(selected.fmtp.as_deref()), (0x42, true));
        let browser = offered_codecs(MediaProfile::Browser, MediaKind::Video, &[]);
        let preferred = if MediaProfile::Browser.vp8() { "VP8" } else { "H264" };
        assert_eq!(send_codec(&browser).unwrap().name, preferred);
    }

    #[test]
    fn candidate_lines_go_once_into_their_section_and_set_its_default_address() {
        let mut sdp = OFFER.to_string();
        let host = IceCandidate::new(CandidateKind::Host, "192.0.2.5:5000".parse().unwrap(), 1);
        let mut relay = IceCandidate::new(CandidateKind::Relay, "198.51.100.9:6000".parse().unwrap(), 1);
        relay.related_addr = Some(host.addr);
        let hidden = IceCandidate { mdns_host: Some("a-b.local".into()), ..host.clone() };
        let lines = [candidate_line(&host, "ab", false), candidate_line(&relay, "ab", false)];
        assert!(lines[0].ends_with(" 192.0.2.5 5000 typ host generation 0 ufrag ab"));
        assert!(lines[1].ends_with(" 198.51.100.9 6000 typ relay raddr 192.0.2.5 rport 5000 generation 0 ufrag ab"));
        assert!(candidate_line(&relay, "ab", true).ends_with(" typ relay raddr 0.0.0.0 rport 0 generation 0 ufrag ab network-cost 999"));
        assert!(candidate_line(&hidden, "ab", true).contains(" a-b.local 5000 typ host generation "));
        assert!(lines.iter().all(|l| is_candidate(l)));
        for line in lines.iter().chain(&lines) { add_candidate_line(&mut sdp, 1, line); }
        add_candidate_line(&mut sdp, 1, "end-of-candidates");
        add_candidate_line(&mut sdp, 9, "end-of-candidates");
        set_default_candidate(&mut sdp, 1, &[host.clone(), relay, hidden.clone()]);
        // Section 0 has its own default, of a host nobody may see.
        set_default_candidate(&mut sdp, 0, &[hidden]);
        let at = |i| { let (a, b) = section_range(&sdp, i).unwrap(); &sdp[a..b] };
        assert_eq!(at(0), { let (a, b) = section_range(OFFER, 0).unwrap(); &OFFER[a..b] });
        assert_eq!(at(1), format!("m=video 0 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 198.51.100.9\r\na={}\r\na={}\r\na=bundle-only\r\na=mid:1\r\n\
            a=rtpmap:96 VP8/90000\r\na=ssrc:5 msid:old v\r\na=end-of-candidates\r\n", lines[0], lines[1]));
        set_default_candidate(&mut sdp, 3, &[host]);
        assert!(sdp.contains("m=audio 5000 UDP/TLS/RTP/SAVPF 0\r\nc=IN IP4 192.0.2.5\r\n"));
    }

    #[test]
    fn new_sections_avoid_the_numbers_of_the_bundle() {
        let codecs = offered_codecs(MediaProfile::Baseline, MediaKind::Video, &[103, 109, 96]);
        let pts: Vec<_> = codecs.iter().map(|c| (c.pt, c.rtx_pt.unwrap())).collect();
        assert_eq!(pts, [(97, 104), (98, 114), (117, 118), (119, 120)]);
        assert_eq!(offered_extmaps(MediaKind::Audio, &[(4, "x".into()), (7, EXT_AUDIO_LEVEL.into())]), [(7, EXT_AUDIO_LEVEL), (1, EXT_MID)]);
        // Every payload type is taken: the codecs left are those that fit.
        let full: Vec<u8> = (0..128).filter(|p| *p != 111).collect();
        assert!(offered_codecs(MediaProfile::Baseline, MediaKind::Video, &full).len() <= 1);
        assert_eq!(offered_codecs(MediaProfile::Baseline, MediaKind::Audio, &full).len(), 1);
    }

    #[test]
    fn capabilities_name_what_an_offer_holds() {
        let audio = rtp_capabilities(TrackKind::Audio);
        let types: Vec<_> = audio.codecs.iter().map(|c| (c.mime_type.as_str(), c.clock_rate)).collect();
        assert_eq!(types, [("audio/opus", 48_000), ("audio/PCMU", 8_000), ("audio/PCMA", 8_000), ("audio/telephone-event", 48_000), ("audio/telephone-event", 8_000)]);
        assert_eq!((audio.codecs[0].channels, audio.codecs[0].sdp_fmtp_line.as_deref()), (Some(2), Some("minptime=10;useinbandfec=1")));
        assert_eq!(audio.header_extensions, [EXT_AUDIO_LEVEL, EXT_MID]);
        let video = rtp_capabilities(TrackKind::Video);
        let types: Vec<&str> = video.codecs.iter().map(|c| c.mime_type.as_str()).collect();
        assert_eq!(types, ["video/H264", "video/rtx", "video/H264", "video/H264", "video/H264"]);
        assert_eq!(video.codecs[1].sdp_fmtp_line, None);
        assert_eq!(video.header_extensions, [EXT_MID, EXT_RID, EXT_REPAIRED_RID, EXT_TWCC]);
        for (kind, caps) in [(TrackKind::Audio, audio), (TrackKind::Video, video)] {
            for c in caps.codecs.iter() {
                assert_eq!(supports_rtp_type(kind, &format!("{}; {}", c.mime_type, c.sdp_fmtp_line.as_deref().unwrap_or_default())), c.is_media());
                assert_eq!(supports_rtp_type(kind, &c.mime_type.to_uppercase()), c.is_media());
            }
        }
        assert!(supports_rtp_type(TrackKind::Video, "video/H264; profile-level-id=\"42e01f\""));
        for other in ["video/VP9; profile-level=\"0\"", "video/rtx", "audio/opus", "video", "video/H264; packetization-mode=0", "video/H264; profile-level-id=f4001f"] {
            assert!(!supports_rtp_type(TrackKind::Video, other), "{other}");
        }
        assert!(!supports_rtp_type(TrackKind::Audio, "audio/webm; codecs=\"opus\""));
    }
}
