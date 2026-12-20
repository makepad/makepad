//! RFC 8829 Unified Plan JSEP SDP parser and generator for arbitrary audio/video
//! transceivers plus optional SCTP data channel application m-line.
//! Only SHA-256 fingerprints become DTLS pins (SHA-1 / MD5 never do); parsing is
//! bounded, with zero panics on untrusted SDP input.

use crate::{
    dtls12::{format_sdp_fingerprint, parse_sdp_fingerprint, Fingerprints},
    ice_full::IceCandidate,
};
use std::{collections::HashSet, fmt::Write as _};

pub const MAX_SDP_BYTES: usize = 262_144;

pub const EXT_TWCC: &str = "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";
pub const EXT_MID: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";
pub const EXT_RID: &str = "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id";
pub const EXT_AUDIO_LEVEL: &str = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Audio,
    Video,
    Application,
    /// A type nobody here knows, which `JsepMedia::media_type` names. Its section can only be refused.
    Other,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self { Self::Audio => "audio", Self::Video => "video", Self::Application => "application", Self::Other => "other" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s { "audio" => Some(Self::Audio), "video" => Some(Self::Video), "application" => Some(Self::Application), _ => None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction { SendRecv, SendOnly, RecvOnly, Inactive }

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self { Self::SendRecv => "sendrecv", Self::SendOnly => "sendonly", Self::RecvOnly => "recvonly", Self::Inactive => "inactive" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s { "sendrecv" => Some(Self::SendRecv), "sendonly" => Some(Self::SendOnly), "recvonly" => Some(Self::RecvOnly), "inactive" => Some(Self::Inactive), _ => None }
    }
    pub fn sends(self) -> bool { matches!(self, Self::SendRecv | Self::SendOnly) }
    pub fn receives(self) -> bool { matches!(self, Self::SendRecv | Self::RecvOnly) }
    pub fn negotiate(offer: Self, local: Self) -> Self {
        match (offer.receives() && local.sends(), offer.sends() && local.receives()) {
            (true, true) => Self::SendRecv,
            (true, false) => Self::SendOnly,
            (false, true) => Self::RecvOnly,
            (false, false) => Self::Inactive,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupRole { ActPass, Active, Passive }

impl SetupRole {
    pub fn as_str(self) -> &'static str {
        match self { Self::ActPass => "actpass", Self::Active => "active", Self::Passive => "passive" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s { "actpass" => Some(Self::ActPass), "active" => Some(Self::Active), "passive" => Some(Self::Passive), _ => None }
    }
    pub fn answer_for(offer: Self, prefer_active: bool) -> Self {
        match offer {
            Self::Active => Self::Passive,
            Self::Passive => Self::Active,
            Self::ActPass => if prefer_active { Self::Active } else { Self::Passive },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecInfo {
    pub pt: u8,
    pub name: String,
    pub clock_rate: u32,
    pub channels: Option<u8>,
    pub fmtp: Option<String>,
    pub rtx_pt: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtmapEntry {
    pub id: u8,
    pub uri: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SsrcGroup {
    pub semantics: String,
    pub ssrcs: Vec<u32>,
}

/// An `a=rid` line: one simulcast layer of its section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RidLine {
    pub id: String,
    pub send: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsepMedia {
    pub kind: MediaKind,
    /// The first word of the `m=` line, and everything after the protocol.
    pub media_type: String,
    pub formats: String,
    pub port: u16,
    pub proto: String,
    pub mid: String,
    /// Whether an `a=mid` line gave the mid. Without one it is made up here.
    pub names_mid: bool,
    pub direction: Direction,
    pub ice_ufrag: Option<String>,
    pub ice_pwd: Option<String>,
    pub ice_options: Vec<String>,
    /// Of the certificates the peer may show, by SHA-256.
    pub fingerprints: Fingerprints,
    /// It has fingerprints of other hash functions. They pin nothing, so without a SHA-256 one
    /// DTLS has to fail.
    pub other_fingerprint: bool,
    pub setup: Option<SetupRole>,
    pub rtcp_mux: bool,
    pub transport_cc: bool,
    pub codecs: Vec<CodecInfo>,
    pub extmaps: Vec<ExtmapEntry>,
    pub msid: Option<(String, String)>,
    pub ssrcs: Vec<u32>,
    pub ssrc_groups: Vec<SsrcGroup>,
    pub cname: Option<String>,
    pub rids: Vec<RidLine>,
    pub simulcast: Option<String>,
    pub candidates: Vec<IceCandidate>,
    pub end_of_candidates: bool,
    pub sctp_port: Option<u16>,
    pub max_message_size: Option<u32>,
}

impl JsepMedia {
    fn new(kind: MediaKind, port: u16, proto: String, mid: String) -> Self {
        Self {
            kind, media_type: kind.as_str().into(), formats: String::new(),
            port, proto, mid, names_mid: true, direction: Direction::SendRecv,
            ice_ufrag: None, ice_pwd: None, ice_options: Vec::new(),
            fingerprints: Fingerprints::default(), other_fingerprint: false, setup: None, rtcp_mux: false, transport_cc: false,
            codecs: Vec::new(), extmaps: Vec::new(), msid: None,
            ssrcs: Vec::new(), ssrc_groups: Vec::new(), cname: None,
            rids: Vec::new(), simulcast: None, candidates: Vec::new(),
            end_of_candidates: false, sctp_port: None, max_message_size: None,
        }
    }

    pub fn extmap_id(&self, uri: &str) -> Option<u8> {
        self.extmaps.iter().find(|e| e.uri == uri).map(|e| e.id)
    }

    /// Returns `(primary_ssrc, optional_rtx_ssrc)` from `ssrc-group:FID` or first `a=ssrc`.
    pub fn primary_and_rtx_ssrc(&self) -> (Option<u32>, Option<u32>) {
        if let Some(fid) = self.ssrc_groups.iter().find(|g| g.semantics == "FID" && g.ssrcs.len() >= 2) {
            return (Some(fid.ssrcs[0]), Some(fid.ssrcs[1]));
        }
        (self.ssrcs.first().copied(), None)
    }

    /// The layers `a=simulcast` (RFC 8853) names for the side that wrote it to send, or to
    /// receive, and whether each is paused. Of alternatives the first counts. A layer needs its
    /// `a=rid` line, and one named twice counts once.
    pub fn simulcast_rids(&self, send: bool) -> Vec<(&str, bool)> {
        let mut words = self.simulcast.as_deref().unwrap_or_default().split_whitespace();
        let mut out: Vec<(&str, bool)> = Vec::new();
        while let (Some(direction), Some(layers)) = (words.next(), words.next()) {
            if direction != if send { "send" } else { "recv" } { continue; }
            for layer in layers.split(';') {
                let first = layer.split(',').next().unwrap_or_default();
                let id = first.strip_prefix('~').unwrap_or(first);
                let known = self.rids.iter().any(|r| r.id == id && r.send == send);
                if known && !out.iter().any(|(o, _)| *o == id) { out.push((id, id != first)); }
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsepSession {
    pub session_id: u64,
    pub session_version: u64,
    pub bundle_mids: Vec<String>,
    pub ice_ufrag: Option<String>,
    pub ice_pwd: Option<String>,
    pub ice_options: Vec<String>,
    pub fingerprints: Fingerprints,
    pub other_fingerprint: bool,
    pub setup: Option<SetupRole>,
    pub ice_lite: bool,
    pub media: Vec<JsepMedia>,
}

impl JsepSession {
    pub fn effective_ufrag(&self) -> Option<&str> {
        self.ice_ufrag.as_deref().or_else(|| self.media.iter().find_map(|m| m.ice_ufrag.as_deref()))
    }
    pub fn effective_pwd(&self) -> Option<&str> {
        self.ice_pwd.as_deref().or_else(|| self.media.iter().find_map(|m| m.ice_pwd.as_deref()))
    }
    pub fn effective_fingerprints(&self) -> &Fingerprints {
        std::iter::once(&self.fingerprints).chain(self.media.iter().map(|m| &m.fingerprints)).find(|f| !f.is_empty()).unwrap_or(&self.fingerprints)
    }
    pub fn effective_setup(&self) -> Option<SetupRole> {
        self.setup.or_else(|| self.media.iter().find_map(|m| m.setup))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SdpError {
    TooLarge,
    TooManyMedia,
    UnsupportedFingerprint,
    InvalidSyntax(&'static str),
}

fn fmtp_param<'a>(fmtp: &'a str, key: &str) -> Option<&'a str> {
    for part in fmtp.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                return Some(v.trim());
            }
        }
    }
    None
}

fn is_h264_supported_fmtp(fmtp: Option<&str>) -> bool {
    let Some(f) = fmtp else { return true; };
    if let Some(pm) = fmtp_param(f, "packetization-mode") {
        if pm != "1" {
            return false;
        }
    }
    if let Some(plid) = fmtp_param(f, "profile-level-id") {
        let lower = plid.to_ascii_lowercase();
        // Accept Constrained Baseline (42e0..), Baseline (4200.. / 42c0..), Main (4d..), High (640c.. / 6400..).
        return lower.starts_with("42") || lower.starts_with("4d") || lower.starts_with("64");
    }
    true
}

/// Parses a Unified Plan SDP document into a `JsepSession`. Never panics on hostile input.
pub fn parse_sdp(sdp: &str) -> Result<JsepSession, SdpError> { parse_counting(sdp, &mut 0) }

/// `parse_sdp` that also tells the number of the line it stopped at, counted from 1.
pub fn parse_sdp_lines(sdp: &str) -> Result<JsepSession, (SdpError, usize)> {
    let mut line = 0;
    parse_counting(sdp, &mut line).map_err(|e| (e, line))
}

fn parse_counting(sdp: &str, at: &mut usize) -> Result<JsepSession, SdpError> {
    if sdp.len() > MAX_SDP_BYTES {
        return Err(SdpError::TooLarge);
    }
    let mut session = JsepSession {
        session_id: 1,
        session_version: 2,
        bundle_mids: Vec::new(),
        ice_ufrag: None,
        ice_pwd: None,
        ice_options: Vec::new(),
        fingerprints: Fingerprints::default(),
        other_fingerprint: false,
        setup: None,
        ice_lite: false,
        media: Vec::new(),
    };
    let mut saw_v0 = false;
    let mut pending_fmtp: Vec<(usize, u8, String)> = Vec::new();
    let mut rtx_pts = HashSet::new();
    let mut seen_ssrc = HashSet::new();
    let mut seen_pt = HashSet::new();

    for raw_line in sdp.lines() {
        *at += 1;
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        let Some((ty, val)) = line.split_once('=') else {
            return Err(SdpError::InvalidSyntax("missing '=' in SDP line"));
        };
        if ty.len() != 1 {
            return Err(SdpError::InvalidSyntax("invalid SDP field type"));
        }
        match ty {
            "v" => {
                if val != "0" {
                    return Err(SdpError::InvalidSyntax("unsupported SDP version"));
                }
                saw_v0 = true;
            }
            "o" => {
                let parts: Vec<&str> = val.split_whitespace().collect();
                if parts.len() >= 3 {
                    if let Ok(id) = parts[1].parse::<u64>() { session.session_id = id; }
                    if let Ok(ver) = parts[2].parse::<u64>() { session.session_version = ver; }
                }
            }
            "m" => {
                let parts: Vec<&str> = val.split_whitespace().collect();
                if parts.len() < 4 {
                    return Err(SdpError::InvalidSyntax("truncated m= line"));
                }
                let kind = MediaKind::parse(parts[0]).unwrap_or(MediaKind::Other);
                let port: u16 = parts[1].parse().map_err(|_| SdpError::InvalidSyntax("bad m= port"))?;
                let proto = parts[2].to_string();
                let default_mid = session.media.len().to_string();
                let mut m = JsepMedia::new(kind, port, proto, default_mid);
                m.media_type = parts[0].to_string();
                m.formats = parts[3..].join(" ");
                m.names_mid = false;
                if kind == MediaKind::Application {
                    if let Ok(p) = parts[3].parse::<u16>() {
                        m.sctp_port = Some(p);
                    }
                }
                session.media.push(m);
            }
            "a" => {
                let cur_idx = session.media.len().checked_sub(1);
                if let Some(rest) = val.strip_prefix("fingerprint:") {
                    let Some((algo, hex)) = rest.split_once(' ') else {
                        return Err(SdpError::UnsupportedFingerprint);
                    };
                    if !algo.trim().eq_ignore_ascii_case("sha-256") {
                        match cur_idx {
                            Some(idx) => session.media[idx].other_fingerprint = true,
                            None => session.other_fingerprint = true,
                        }
                        continue;
                    }
                    let fp = parse_sdp_fingerprint(algo, hex).ok_or(SdpError::UnsupportedFingerprint)?;
                    match cur_idx {
                        Some(idx) => session.media[idx].fingerprints.insert(fp),
                        None => session.fingerprints.insert(fp),
                    }
                } else if let Some(rest) = val.strip_prefix("group:BUNDLE") {
                    for mid in rest.split_whitespace() {
                        session.bundle_mids.push(mid.to_string());
                    }
                } else if val == "ice-lite" {
                    session.ice_lite = true;
                } else if let Some(u) = val.strip_prefix("ice-ufrag:") {
                    if let Some(idx) = cur_idx { session.media[idx].ice_ufrag = Some(u.to_string()); }
                    else { session.ice_ufrag = Some(u.to_string()); }
                } else if let Some(p) = val.strip_prefix("ice-pwd:") {
                    if let Some(idx) = cur_idx { session.media[idx].ice_pwd = Some(p.to_string()); }
                    else { session.ice_pwd = Some(p.to_string()); }
                } else if let Some(opts) = val.strip_prefix("ice-options:") {
                    let list: Vec<String> = opts.split_whitespace().map(str::to_string).collect();
                    if let Some(idx) = cur_idx { session.media[idx].ice_options = list; }
                    else { session.ice_options = list; }
                } else if let Some(role) = val.strip_prefix("setup:").and_then(SetupRole::parse) {
                    if let Some(idx) = cur_idx { session.media[idx].setup = Some(role); }
                    else { session.setup = Some(role); }
                } else if let Some(idx) = cur_idx {
                    let m = &mut session.media[idx];
                    if let Some(mid) = val.strip_prefix("mid:") {
                        m.mid = mid.trim().to_string();
                        m.names_mid = true;
                    } else if let Some(dir) = Direction::parse(val) {
                        m.direction = dir;
                    } else if val == "rtcp-mux" {
                        m.rtcp_mux = true;
                    } else if let Some(feedback) = val.strip_prefix("rtcp-fb:") {
                        if feedback.split_whitespace().nth(1) == Some("transport-cc") { m.transport_cc = true; }
                    } else if val == "end-of-candidates" {
                        m.end_of_candidates = true;
                    } else if let Some(rest) = val.strip_prefix("rtpmap:") {
                        if let Some((pt_s, spec)) = rest.split_once(' ') {
                            if let Ok(pt) = pt_s.parse::<u8>() {
                                if pt > 127 || !seen_pt.insert((idx, pt)) {
                                    return Err(SdpError::InvalidSyntax("bad or repeated RTP payload type"));
                                }
                                let mut parts = spec.split('/');
                                let name = parts.next().unwrap_or_default().to_string();
                                let clock = parts.next().and_then(|c| c.parse::<u32>().ok()).unwrap_or(90_000);
                                let ch = parts.next().and_then(|c| c.parse::<u8>().ok());
                                if name.eq_ignore_ascii_case("rtx") {
                                    rtx_pts.insert((idx, pt));
                                } else {
                                    m.codecs.push(CodecInfo { pt, name, clock_rate: clock, channels: ch, fmtp: None, rtx_pt: None });
                                }
                            }
                        }
                    } else if let Some(rest) = val.strip_prefix("fmtp:") {
                        if let Some((pt_s, params)) = rest.split_once(' ') {
                            if let Ok(pt) = pt_s.parse::<u8>() {
                                pending_fmtp.push((idx, pt, params.trim().to_string()));
                            }
                        }
                    } else if let Some(rest) = val.strip_prefix("extmap:") {
                        let mut parts = rest.split_whitespace();
                        if let (Some(id_s), Some(uri)) = (parts.next(), parts.next()) {
                            let id_clean = id_s.split('/').next().unwrap_or(id_s);
                            if let Ok(id) = id_clean.parse::<u8>() {
                                m.extmaps.push(ExtmapEntry { id, uri: uri.to_string() });
                            }
                        }
                    } else if let Some(rest) = val.strip_prefix("msid:") {
                        let mut parts = rest.split_whitespace();
                        if let Some(stream) = parts.next() {
                            let track = parts.next().unwrap_or("-").to_string();
                            m.msid = Some((stream.to_string(), track));
                        }
                    } else if let Some(rest) = val.strip_prefix("ssrc-group:") {
                        let mut parts = rest.split_whitespace();
                        if let Some(sem) = parts.next() {
                            let ssrcs: Vec<u32> = parts.filter_map(|p| p.parse::<u32>().ok()).collect();
                            if !ssrcs.is_empty() {
                                m.ssrc_groups.push(SsrcGroup { semantics: sem.to_string(), ssrcs });
                            }
                        }
                    } else if let Some(rest) = val.strip_prefix("ssrc:") {
                        if let Some((ssrc_s, attr_rest)) = rest.split_once(' ') {
                            if let Ok(ssrc) = ssrc_s.parse::<u32>() {
                                if seen_ssrc.insert((idx, ssrc)) {
                                    m.ssrcs.push(ssrc);
                                }
                                if let Some(cname) = attr_rest.strip_prefix("cname:") {
                                    m.cname = Some(cname.trim().to_string());
                                }
                            }
                        }
                    } else if let Some(rest) = val.strip_prefix("rid:") {
                        let mut words = rest.split_whitespace();
                        if let (Some(id), Some(direction @ ("send" | "recv"))) = (words.next(), words.next()) {
                            m.rids.push(RidLine { id: id.to_string(), send: direction == "send" });
                        }
                    } else if let Some(rest) = val.strip_prefix("simulcast:") {
                        m.simulcast = Some(rest.to_string());
                    } else if val.starts_with("candidate:") {
                        if let Some(cand) = IceCandidate::parse_sdp(val) {
                            m.candidates.push(cand);
                        }
                    } else if let Some(p) = val.strip_prefix("sctp-port:") {
                        if let Ok(port) = p.trim().parse::<u16>() { m.sctp_port = Some(port); }
                    } else if let Some(sz) = val.strip_prefix("max-message-size:") {
                        if let Ok(max_sz) = sz.trim().parse::<u32>() { m.max_message_size = Some(max_sz); }
                    }
                }
            }
            _ => {}
        }
    }

    if !saw_v0 || session.media.is_empty() {
        return Err(SdpError::InvalidSyntax("missing v=0 or m= sections"));
    }

    // RFC 3551: these payload types need no rtpmap line.
    for m in session.media.iter_mut().filter(|m| m.kind == MediaKind::Audio) {
        for (pt, name) in [(0, "PCMU"), (8, "PCMA")] {
            if !m.formats.split(' ').any(|f| f.parse() == Ok(pt)) || m.codecs.iter().any(|c| c.pt == pt) { continue; }
            m.codecs.push(CodecInfo { pt, name: name.into(), clock_rate: 8_000, channels: None, fmtp: None, rtx_pt: None });
        }
    }
    // The m= line has the order of preference (RFC 8866 section 5.14).
    for m in &mut session.media {
        let mut order = [usize::MAX; 128];
        for (i, format) in m.formats.split_whitespace().enumerate() {
            if let Some(slot) = format.parse::<usize>().ok().and_then(|pt| order.get_mut(pt)) {
                *slot = (*slot).min(i);
            }
        }
        m.codecs.sort_by_key(|c| order[c.pt as usize]);
    }
    // Attach fmtp lines and resolve RTX apt=<base_pt> links.
    for (idx, pt, params) in pending_fmtp {
        let is_rtx = rtx_pts.contains(&(idx, pt));
        if is_rtx {
            if let Some(apt) = fmtp_param(&params, "apt").and_then(|s| s.parse::<u8>().ok()) {
                if let Some(codec) = session.media[idx].codecs.iter_mut().find(|c| c.pt == apt) {
                    codec.rtx_pt = Some(pt);
                }
            }
        } else if let Some(codec) = session.media[idx].codecs.iter_mut().find(|c| c.pt == pt) {
            codec.fmtp = Some(params);
        }
    }
    Ok(session)
}

impl JsepSession {
    /// Serializes a Unified Plan SDP (never emits `a=ice-lite`).
    pub fn serialize(&self) -> String {
        let mut out = String::with_capacity(2048);
        let _ = writeln!(out, "v=0");
        let _ = writeln!(out, "o=- {} {} IN IP4 127.0.0.1", self.session_id, self.session_version);
        let _ = writeln!(out, "s=-");
        let _ = writeln!(out, "t=0 0");
        if !self.bundle_mids.is_empty() {
            let _ = writeln!(out, "a=group:BUNDLE {}", self.bundle_mids.join(" "));
        }
        let _ = writeln!(out, "a=msid-semantic: WMS *");
        if !self.ice_options.is_empty() {
            let _ = writeln!(out, "a=ice-options:{}", self.ice_options.join(" "));
        }
        for m in &self.media {
            match m.kind {
                MediaKind::Application => {
                    let _ = writeln!(out, "m=application {} {} webrtc-datachannel", m.port, m.proto);
                }
                MediaKind::Other => {
                    let _ = writeln!(out, "m={} {} {} {}", m.media_type, m.port, m.proto, m.formats);
                }
                MediaKind::Audio | MediaKind::Video => {
                    let mut pts = Vec::new();
                    for c in &m.codecs {
                        pts.push(c.pt.to_string());
                        if let Some(rtx) = c.rtx_pt {
                            pts.push(rtx.to_string());
                        }
                    }
                    let fmt_list = if pts.is_empty() { "0".to_string() } else { pts.join(" ") };
                    let _ = writeln!(out, "m={} {} {} {}", m.kind.as_str(), m.port, m.proto, fmt_list);
                }
            }
            let _ = writeln!(out, "c=IN IP4 0.0.0.0");
            if let Some(u) = m.ice_ufrag.as_deref().or(self.ice_ufrag.as_deref()) {
                let _ = writeln!(out, "a=ice-ufrag:{u}");
            }
            if let Some(p) = m.ice_pwd.as_deref().or(self.ice_pwd.as_deref()) {
                let _ = writeln!(out, "a=ice-pwd:{p}");
            }
            if !m.ice_options.is_empty() {
                let _ = writeln!(out, "a=ice-options:{}", m.ice_options.join(" "));
            }
            for fp in if m.fingerprints.is_empty() { &self.fingerprints } else { &m.fingerprints }.iter() {
                let _ = writeln!(out, "a=fingerprint:sha-256 {}", format_sdp_fingerprint(fp));
            }
            if let Some(setup) = m.setup.or(self.setup) {
                let _ = writeln!(out, "a=setup:{}", setup.as_str());
            }
            let _ = writeln!(out, "a=mid:{}", m.mid);
            if m.kind == MediaKind::Application {
                if let Some(port) = m.sctp_port {
                    let _ = writeln!(out, "a=sctp-port:{port}");
                }
                if let Some(sz) = m.max_message_size {
                    let _ = writeln!(out, "a=max-message-size:{sz}");
                }
            } else {
                let _ = writeln!(out, "a={}", m.direction.as_str());
                if m.rtcp_mux {
                    let _ = writeln!(out, "a=rtcp-mux");
                }
                if let Some((stream_id, track_id)) = &m.msid {
                    let _ = writeln!(out, "a=msid:{stream_id} {track_id}");
                }
                for ext in &m.extmaps {
                    let _ = writeln!(out, "a=extmap:{} {}", ext.id, ext.uri);
                }
                for c in &m.codecs {
                    if let Some(ch) = c.channels {
                        let _ = writeln!(out, "a=rtpmap:{} {}/{}/{}", c.pt, c.name, c.clock_rate, ch);
                    } else {
                        let _ = writeln!(out, "a=rtpmap:{} {}/{}", c.pt, c.name, c.clock_rate);
                    }
                    if let Some(fmtp) = &c.fmtp {
                        let _ = writeln!(out, "a=fmtp:{} {fmtp}", c.pt);
                    }
                    if m.kind == MediaKind::Video {
                        let _ = writeln!(out, "a=rtcp-fb:{} nack", c.pt);
                        let _ = writeln!(out, "a=rtcp-fb:{} nack pli", c.pt);
                        let _ = writeln!(out, "a=rtcp-fb:{} ccm fir", c.pt);
                        if m.transport_cc {
                            let _ = writeln!(out, "a=rtcp-fb:{} transport-cc", c.pt);
                        } else {
                            let _ = writeln!(out, "a=rtcp-fb:{} goog-remb", c.pt);
                        }
                    }
                    if let Some(rtx) = c.rtx_pt {
                        let _ = writeln!(out, "a=rtpmap:{rtx} rtx/90000");
                        let _ = writeln!(out, "a=fmtp:{rtx} apt={}", c.pt);
                    }
                }
                for g in &m.ssrc_groups {
                    let ids: Vec<String> = g.ssrcs.iter().map(u32::to_string).collect();
                    let _ = writeln!(out, "a=ssrc-group:{} {}", g.semantics, ids.join(" "));
                }
                let cname = m.cname.as_deref().unwrap_or("makepad");
                for &ssrc in &m.ssrcs {
                    let _ = writeln!(out, "a=ssrc:{ssrc} cname:{cname}");
                    if let Some((sid, tid)) = &m.msid {
                        let _ = writeln!(out, "a=ssrc:{ssrc} msid:{sid} {tid}");
                    }
                }
            }
            for cand in &m.candidates {
                let _ = writeln!(out, "a={}", cand.to_sdp_value());
            }
            if m.end_of_candidates {
                let _ = writeln!(out, "a=end-of-candidates");
            }
        }
        out
    }
}

/// Specification for one local transceiver when generating a Unified Plan offer/answer.
#[derive(Clone, Debug)]
pub struct LocalTransceiverSpec {
    pub mid: String,
    pub kind: MediaKind,
    pub direction: Direction,
    pub ssrc: u32,
    pub rtx_ssrc: Option<u32>,
    pub msid: Option<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct OfferParams {
    pub session_id: u64,
    pub session_version: u64,
    pub ice_ufrag: String,
    pub ice_pwd: String,
    pub fingerprint_sha256: [u8; 32],
    pub cname: String,
    pub transceivers: Vec<LocalTransceiverSpec>,
    pub include_datachannel: bool,
    pub datachannel_mid: String,
    pub candidates: Vec<IceCandidate>,
    pub end_of_candidates: bool,
}

fn default_audio_codecs() -> Vec<CodecInfo> {
    vec![CodecInfo { pt: 111, name: "opus".into(), clock_rate: 48_000, channels: Some(2), fmtp: Some("minptime=10;useinbandfec=1".into()), rtx_pt: None }]
}

fn default_video_codecs() -> Vec<CodecInfo> {
    vec![
        CodecInfo { pt: 102, name: "H264".into(), clock_rate: 90_000, channels: None, fmtp: Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".into()), rtx_pt: Some(103) },
        CodecInfo { pt: 104, name: "H264".into(), clock_rate: 90_000, channels: None, fmtp: Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f".into()), rtx_pt: Some(105) },
    ]
}

/// Builds a RFC 8829 Unified Plan SDP Offer with `a=setup:actpass`, BUNDLE, rtcp-mux, RTX, and trickle ICE.
pub fn create_offer(params: &OfferParams) -> JsepSession {
    offer_with_video(params, VideoCodecs::H264)
}

/// The caller supplies encoded frames and consumes the negotiated bitstream.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VideoCodecs { H264, H264AndVp8, Vp8 }

pub fn offer_with_video(params: &OfferParams, video: VideoCodecs) -> JsepSession {
    let mut media = Vec::new();
    let mut bundle_mids = Vec::new();
    for (idx, tr) in params.transceivers.iter().enumerate() {
        let mut m = JsepMedia::new(tr.kind, 9, "UDP/TLS/RTP/SAVPF".into(), tr.mid.clone());
        m.direction = tr.direction;
        m.rtcp_mux = true;
        m.setup = Some(SetupRole::ActPass);
        m.ice_ufrag = Some(params.ice_ufrag.clone());
        m.ice_pwd = Some(params.ice_pwd.clone());
        m.ice_options = vec!["trickle".into()];
        m.fingerprints = params.fingerprint_sha256.into();
        m.msid = tr.msid.clone();
        m.cname = Some(params.cname.clone());
        if tr.kind == MediaKind::Audio {
            m.codecs = default_audio_codecs();
            m.extmaps = vec![
                ExtmapEntry { id: 1, uri: EXT_MID.into() },
                ExtmapEntry { id: 2, uri: EXT_AUDIO_LEVEL.into() },
            ];
            if tr.direction.sends() {
                m.ssrcs.push(tr.ssrc);
            }
        } else {
            if video != VideoCodecs::Vp8 { m.codecs = default_video_codecs(); }
            if video != VideoCodecs::H264 {
                m.codecs.push(CodecInfo { pt: 96, name: "VP8".into(), clock_rate: 90_000, channels: None, fmtp: None, rtx_pt: Some(97) });
            }
            m.transport_cc = true;
            m.extmaps = vec![
                ExtmapEntry { id: 1, uri: EXT_MID.into() },
                ExtmapEntry { id: 3, uri: EXT_RID.into() },
                ExtmapEntry { id: 4, uri: EXT_TWCC.into() },
            ];
            if tr.direction.sends() {
                m.ssrcs.push(tr.ssrc);
                if let Some(rtx) = tr.rtx_ssrc {
                    m.ssrcs.push(rtx);
                    m.ssrc_groups.push(SsrcGroup { semantics: "FID".into(), ssrcs: vec![tr.ssrc, rtx] });
                }
            }
        }
        if idx == 0 {
            m.candidates = params.candidates.clone();
            m.end_of_candidates = params.end_of_candidates;
        }
        bundle_mids.push(tr.mid.clone());
        media.push(m);
    }
    if params.include_datachannel {
        let mut m = JsepMedia::new(MediaKind::Application, 9, "UDP/DTLS/SCTP".into(), params.datachannel_mid.clone());
        m.setup = Some(SetupRole::ActPass);
        m.ice_ufrag = Some(params.ice_ufrag.clone());
        m.ice_pwd = Some(params.ice_pwd.clone());
        m.ice_options = vec!["trickle".into()];
        m.fingerprints = params.fingerprint_sha256.into();
        m.sctp_port = Some(5000);
        m.max_message_size = Some(crate::MAX_SCTP_MESSAGE_BYTES as u32);
        if media.is_empty() {
            m.candidates = params.candidates.clone();
            m.end_of_candidates = params.end_of_candidates;
        }
        bundle_mids.push(params.datachannel_mid.clone());
        media.push(m);
    }
    JsepSession {
        session_id: params.session_id,
        session_version: params.session_version,
        bundle_mids,
        ice_ufrag: Some(params.ice_ufrag.clone()),
        ice_pwd: Some(params.ice_pwd.clone()),
        ice_options: vec!["trickle".into()],
        fingerprints: params.fingerprint_sha256.into(),
        other_fingerprint: false,
        setup: Some(SetupRole::ActPass),
        ice_lite: false,
        media,
    }
}

#[derive(Clone, Debug)]
pub struct AnswerParams {
    pub session_id: u64,
    pub session_version: u64,
    pub ice_ufrag: String,
    pub ice_pwd: String,
    pub fingerprint_sha256: [u8; 32],
    pub cname: String,
    pub prefer_dtls_active: bool,
    pub transceivers: Vec<LocalTransceiverSpec>,
    pub candidates: Vec<IceCandidate>,
    pub end_of_candidates: bool,
}

/// Generates a RFC 8829 Unified Plan SDP Answer matching every offer m-line & `mid` in order.
pub fn create_answer(offer: &JsepSession, params: &AnswerParams) -> Result<JsepSession, SdpError> {
    answer_with_video(offer, params, VideoCodecs::H264)
}

pub fn answer_with_video(offer: &JsepSession, params: &AnswerParams, video: VideoCodecs) -> Result<JsepSession, SdpError> {
    let offer_setup = offer.effective_setup().unwrap_or(SetupRole::ActPass);
    let answer_setup = SetupRole::answer_for(offer_setup, params.prefer_dtls_active);
    let mut media = Vec::with_capacity(offer.media.len());
    let mut bundle_mids = Vec::new();
    let mut placed_cands = false;

    for om in &offer.media {
        let local = params.transceivers.iter().find(|t| t.mid == om.mid);
        let mut am = JsepMedia::new(om.kind, 9, om.proto.clone(), om.mid.clone());
        am.ice_ufrag = Some(params.ice_ufrag.clone());
        am.ice_pwd = Some(params.ice_pwd.clone());
        am.ice_options = vec!["trickle".into()];
        am.fingerprints = params.fingerprint_sha256.into();
        am.setup = Some(answer_setup);

        match om.kind {
            MediaKind::Application => {
                am.port = if om.port == 0 { 0 } else { 9 };
                am.sctp_port = Some(om.sctp_port.unwrap_or(5000));
                am.max_message_size = Some(crate::MAX_SCTP_MESSAGE_BYTES as u32);
            }
            MediaKind::Other => {
                am.media_type = om.media_type.clone();
                am.formats = om.formats.clone();
                am.port = 0;
                am.direction = Direction::Inactive;
            }
            MediaKind::Audio => {
                am.rtcp_mux = om.rtcp_mux;
                let negotiated: Vec<CodecInfo> = om
                    .codecs
                    .iter()
                    .filter(|c| c.name.eq_ignore_ascii_case("opus") && c.clock_rate == 48_000)
                    .cloned()
                    .collect();
                if negotiated.is_empty() || om.port == 0 {
                    am.port = 0;
                    am.direction = Direction::Inactive;
                } else {
                    am.codecs = negotiated;
                    let local_dir = local.map_or(Direction::RecvOnly, |l| l.direction);
                    am.direction = Direction::negotiate(om.direction, local_dir);
                    for ext in &om.extmaps {
                        if matches!(ext.uri.as_str(), EXT_MID | EXT_AUDIO_LEVEL) {
                            am.extmaps.push(ext.clone());
                        }
                    }
                    if let Some(l) = local {
                        if am.direction.sends() {
                            am.msid = l.msid.clone();
                            am.cname = Some(params.cname.clone());
                            am.ssrcs.push(l.ssrc);
                        }
                    }
                }
            }
            MediaKind::Video => {
                am.rtcp_mux = om.rtcp_mux;
                let negotiated: Vec<CodecInfo> = om
                    .codecs
                    .iter()
                    .filter(|c| c.clock_rate == 90_000 && (
                        (video != VideoCodecs::Vp8 && c.name.eq_ignore_ascii_case("h264") && is_h264_supported_fmtp(c.fmtp.as_deref())) ||
                        (video != VideoCodecs::H264 && c.name.eq_ignore_ascii_case("vp8") && c.channels.is_none())
                    ))
                    .cloned()
                    .collect();
                if negotiated.is_empty() || om.port == 0 {
                    am.port = 0;
                    am.direction = Direction::Inactive;
                } else {
                    am.codecs = negotiated;
                    let local_dir = local.map_or(Direction::RecvOnly, |l| l.direction);
                    am.direction = Direction::negotiate(om.direction, local_dir);
                    for ext in &om.extmaps {
                        if om.transport_cc && ext.uri == EXT_TWCC {
                            am.transport_cc = true;
                            am.extmaps.push(ext.clone());
                        } else if matches!(ext.uri.as_str(), EXT_MID | EXT_RID) {
                            am.extmaps.push(ext.clone());
                        }
                    }
                    if let Some(l) = local {
                        if am.direction.sends() {
                            am.msid = l.msid.clone();
                            am.cname = Some(params.cname.clone());
                            am.ssrcs.push(l.ssrc);
                            if let Some(rtx) = l.rtx_ssrc {
                                if am.codecs.iter().any(|c| c.rtx_pt.is_some()) {
                                    am.ssrcs.push(rtx);
                                    am.ssrc_groups.push(SsrcGroup { semantics: "FID".into(), ssrcs: vec![l.ssrc, rtx] });
                                }
                            }
                        }
                    }
                }
            }
        }
        if am.port != 0 {
            if offer.bundle_mids.is_empty() || offer.bundle_mids.contains(&am.mid) {
                bundle_mids.push(am.mid.clone());
            }
            if !placed_cands {
                am.candidates = params.candidates.clone();
                am.end_of_candidates = params.end_of_candidates;
                placed_cands = true;
            }
        }
        media.push(am);
    }

    Ok(JsepSession {
        session_id: params.session_id,
        session_version: params.session_version,
        bundle_mids,
        ice_ufrag: Some(params.ice_ufrag.clone()),
        ice_pwd: Some(params.ice_pwd.clone()),
        ice_options: vec!["trickle".into()],
        fingerprints: params.fingerprint_sha256.into(),
        other_fingerprint: false,
        setup: Some(answer_setup),
        ice_lite: false,
        media,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_bundle_keeps_all_sections_codecs_and_sources() {
        let mut text = String::from("v=0\r\n");
        for mid in 0..48 {
            let _ = write!(text, "m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:{mid}\r\n");
        }
        for i in 0..80 {
            let _ = write!(text, "a=rtpmap:{i} VP8/90000\r\na=ssrc:{i} cname:test\r\na=ssrc:{i} msid:s t\r\n");
        }
        let session = parse_sdp(&text).unwrap();
        assert_eq!(session.media.len(), 48);
        let last = session.media.last().unwrap();
        assert_eq!((last.codecs.len(), last.ssrcs.len()), (80, 80));
        assert_eq!(last.ssrcs[79], 79);
        assert!(parse_sdp(&format!("{text}a=rtpmap:128 VP8/90000\r\n")).is_err());
    }

    #[test]
    fn a_syntax_error_names_its_line() {
        let offer = |port: &str| format!("v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio {port} UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\n");
        assert!(parse_sdp_lines(&offer("9")).is_ok());
        let bad = offer("nine");
        let (error, line) = parse_sdp_lines(&bad).unwrap_err();
        assert!(matches!(error, SdpError::InvalidSyntax(_)));
        assert_eq!(line, 5);
        assert_eq!(parse_sdp(&bad), Err(error));
    }

    #[test]
    fn sdp_jsep_unified_plan_multi_track_and_rtx() {
        let offer_fp = [0x11u8; 32];
        let ans_fp = [0x22u8; 32];
        let fp_hex = format_sdp_fingerprint(&offer_fp);
        let meet_offer = format!(
            "v=0\r\n\
             o=- 424242 2 IN IP4 127.0.0.1\r\n\
             s=-\r\n\
             t=0 0\r\n\
             a=group:BUNDLE 0 1 2 3 4\r\n\
             a=ice-options:trickle\r\n\
             m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
             c=IN IP4 0.0.0.0\r\n\
             a=mid:0\r\n\
             a=sendrecv\r\n\
             a=rtcp-mux\r\n\
             a=ice-ufrag:meetUfrag\r\n\
             a=ice-pwd:meetSuperSecretPassword1234\r\n\
             a=fingerprint:sha-256 {fp_hex}\r\n\
             a=setup:actpass\r\n\
             a=msid:streamA audioTrack0\r\n\
             a=extmap:1 {EXT_MID}\r\n\
             a=extmap:2 {EXT_AUDIO_LEVEL}\r\n\
             a=rtpmap:111 opus/48000/2\r\n\
             a=fmtp:111 minptime=10;useinbandfec=1\r\n\
             a=ssrc:1001 cname:meet\r\n\
             m=video 9 UDP/TLS/RTP/SAVPF 102 103 96\r\n\
             c=IN IP4 0.0.0.0\r\n\
             a=mid:1\r\n\
             a=sendrecv\r\n\
             a=rtcp-mux\r\n\
             a=msid:streamA videoCam\r\n\
             a=extmap:1 {EXT_MID}\r\n\
             a=extmap:4 {EXT_RID}\r\n\
             a=rid:q send\r\n\
             a=rid:h send\r\n\
             a=simulcast:send q;h\r\n\
             a=rtpmap:102 H264/90000\r\n\
             a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
             a=rtpmap:103 rtx/90000\r\n\
             a=fmtp:103 apt=102\r\n\
             a=rtpmap:96 VP8/90000\r\n\
             a=ssrc-group:FID 2001 2002\r\n\
             a=ssrc:2001 cname:meet\r\n\
             a=ssrc:2002 cname:meet\r\n\
             m=video 9 UDP/TLS/RTP/SAVPF 102 103\r\n\
             c=IN IP4 0.0.0.0\r\n\
             a=mid:2\r\n\
             a=sendonly\r\n\
             a=rtcp-mux\r\n\
             a=msid:streamB videoPeer2\r\n\
             a=extmap:1 {EXT_MID}\r\n\
             a=rtpmap:102 H264/90000\r\n\
             a=fmtp:102 packetization-mode=1;profile-level-id=42e01f\r\n\
             a=rtpmap:103 rtx/90000\r\n\
             a=fmtp:103 apt=102\r\n\
             a=ssrc-group:FID 3001 3002\r\n\
             a=ssrc:3001 cname:meet2\r\n\
             a=ssrc:3002 cname:meet2\r\n\
             m=video 9 UDP/TLS/RTP/SAVPF 102 103\r\n\
             c=IN IP4 0.0.0.0\r\n\
             a=mid:3\r\n\
             a=sendonly\r\n\
             a=rtcp-mux\r\n\
             a=msid:streamC screenShare\r\n\
             a=extmap:1 {EXT_MID}\r\n\
             a=rtpmap:102 H264/90000\r\n\
             a=fmtp:102 packetization-mode=1;profile-level-id=42e01f\r\n\
             a=rtpmap:103 rtx/90000\r\n\
             a=fmtp:103 apt=102\r\n\
             a=ssrc-group:FID 4001 4002\r\n\
             a=ssrc:4001 cname:meet3\r\n\
             a=ssrc:4002 cname:meet3\r\n\
             m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
             c=IN IP4 0.0.0.0\r\n\
             a=mid:4\r\n\
             a=sctp-port:5000\r\n\
             a=max-message-size:262144\r\n"
        );
        let parsed = parse_sdp(&meet_offer).expect("Meet/Jitsi offer parses cleanly");
        assert_eq!(parsed.media.len(), 5);
        assert_eq!(parsed.bundle_mids, vec!["0", "1", "2", "3", "4"]);
        assert_eq!(parsed.media[1].codecs[0].rtx_pt, Some(103));
        assert_eq!(parsed.media[1].primary_and_rtx_ssrc(), (Some(2001), Some(2002)));
        assert_eq!(parsed.media[1].simulcast.as_deref(), Some("send q;h"));

        let params = AnswerParams {
            session_id: 99,
            session_version: 2,
            ice_ufrag: "locU".into(),
            ice_pwd: "localSuperSecretPassword9999".into(),
            fingerprint_sha256: ans_fp,
            cname: "makepad-browser".into(),
            prefer_dtls_active: true,
            transceivers: vec![
                LocalTransceiverSpec { mid: "0".into(), kind: MediaKind::Audio, direction: Direction::SendRecv, ssrc: 9001, rtx_ssrc: None, msid: Some(("locS".into(), "locA".into())) },
                LocalTransceiverSpec { mid: "1".into(), kind: MediaKind::Video, direction: Direction::SendRecv, ssrc: 9101, rtx_ssrc: Some(9102), msid: Some(("locS".into(), "locV".into())) },
            ],
            candidates: Vec::new(),
            end_of_candidates: true,
        };
        let vp8 = answer_with_video(&parsed, &params, VideoCodecs::Vp8).unwrap();
        assert_eq!(vp8.media[1].codecs.len(), 1);
        assert_eq!(vp8.media[1].codecs[0].name, "VP8");
        assert_eq!(vp8.media[1].codecs[0].pt, 96);
        assert!(vp8.serialize().contains("a=rtpmap:96 VP8/90000"));
        let answer = create_answer(&parsed, &params).expect("Unified Plan answer created");

        let wire = answer.serialize();
        assert!(!wire.contains("a=ice-lite"), "JSEP answer must never emit a=ice-lite");
        assert!(wire.contains("a=setup:active"));
        assert!(wire.contains("a=group:BUNDLE 0 1 2 3 4"));
        assert!(wire.contains("a=fmtp:103 apt=102"));
        assert!(wire.contains("a=ssrc-group:FID 9101 9102"));
        assert!(wire.contains("m=application 9 UDP/DTLS/SCTP webrtc-datachannel"));

        let reparsed = parse_sdp(&wire).expect("Answer round-trip parses cleanly");
        assert_eq!(reparsed.media.len(), 5);
        assert_eq!(reparsed.media.iter().map(|m| m.mid.as_str()).collect::<Vec<_>>(), vec!["0", "1", "2", "3", "4"]);
        assert_eq!(reparsed.media[0].codecs[0].name, "opus");
        assert_eq!(reparsed.media[1].codecs[0].name, "H264");
        assert_eq!(reparsed.media[1].codecs[0].rtx_pt, Some(103));
        assert_eq!(reparsed.media[2].direction, Direction::RecvOnly);
        assert_eq!(reparsed.media[4].sctp_port, Some(5000));

        // SHA-1 / MD5 fingerprints never become a pin, and a malformed SHA-256 one is an error.
        for weak in ["sha-1", "md5"] {
            let weak = parse_sdp(&meet_offer.replace("a=fingerprint:sha-256", &format!("a=fingerprint:{weak}"))).unwrap();
            assert!(weak.effective_fingerprints().is_empty() && weak.media[0].other_fingerprint);
        }
        assert_eq!(parse_sdp(&meet_offer.replace(&fp_hex, "AB:CD")), Err(SdpError::UnsupportedFingerprint));
    }

    #[test]
    fn unknown_media_types_and_simulcast_layers_are_kept() {
        let p = parse_sdp("v=0\r\nm=unicorns 9 TCP/DTLS/RTP/SAVPF 96 97\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:v\r\n\
            a=rid:q send pt=96\r\na=rid:h send\r\na=rid:f recv\r\na=rid:bad\r\n\
            a=simulcast:send q,h;~h;q;none recv f\r\n").unwrap();
        let [other, video] = &p.media[..] else { panic!("{:?}", p.media) };
        assert_eq!((other.kind, other.media_type.as_str(), other.formats.as_str()), (MediaKind::Other, "unicorns", "96 97"));
        assert_eq!((other.names_mid, other.mid.as_str(), video.names_mid), (false, "0", true));
        assert!(p.serialize().contains("m=unicorns 9 TCP/DTLS/RTP/SAVPF 96 97\n"));
        assert_eq!(video.simulcast_rids(true), [("q", false), ("h", true)]);
        assert_eq!(video.simulcast_rids(false), [("f", false)]);
        assert!(other.simulcast_rids(true).is_empty());
    }

    #[test]
    fn codecs_follow_the_m_line_and_static_types_need_no_rtpmap() {
        let p = parse_sdp("v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 8 0 111 9\r\na=rtpmap:111 opus/48000/2\r\na=rtpmap:8 L8/8000\r\nm=video 9 UDP/TLS/RTP/SAVPF 0\r\n").unwrap();
        let named: Vec<_> = p.media.iter().map(|m| m.codecs.iter().map(|c| (c.pt, c.name.as_str(), c.clock_rate)).collect::<Vec<_>>()).collect();
        assert_eq!(named, [vec![(8, "L8", 8_000), (0, "PCMU", 8_000), (111, "opus", 48_000)], vec![]], "in the order of the m= line");
    }
}
