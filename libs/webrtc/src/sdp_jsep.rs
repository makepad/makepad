//! RFC 8829 Unified Plan JSEP SDP parser and generator for arbitrary audio/video
//! transceivers (0..=32) plus optional SCTP data channel application m-line.
//! Enforces strict SHA-256 DTLS fingerprint pinning (rejects SHA-1 / MD5) and
//! bounded parsing with zero panics on untrusted SDP input.

use crate::{
    dtls12::{format_sdp_fingerprint, parse_sdp_fingerprint},
    ice_full::IceCandidate,
};
use std::fmt::Write as _;

pub const MAX_SDP_BYTES: usize = 262_144;
pub const MAX_MEDIA_SECTIONS: usize = 33;
pub const MAX_CANDIDATES_PER_MEDIA: usize = 128;
pub const MAX_CODECS_PER_MEDIA: usize = 64;

pub const EXT_MID: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";
pub const EXT_RID: &str = "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id";
pub const EXT_AUDIO_LEVEL: &str = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind { Audio, Video, Application }

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self { Self::Audio => "audio", Self::Video => "video", Self::Application => "application" }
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsepMedia {
    pub kind: MediaKind,
    pub port: u16,
    pub proto: String,
    pub mid: String,
    pub direction: Direction,
    pub ice_ufrag: Option<String>,
    pub ice_pwd: Option<String>,
    pub ice_options: Vec<String>,
    pub fingerprint_sha256: Option<[u8; 32]>,
    pub setup: Option<SetupRole>,
    pub rtcp_mux: bool,
    pub codecs: Vec<CodecInfo>,
    pub extmaps: Vec<ExtmapEntry>,
    pub msid: Option<(String, String)>,
    pub ssrcs: Vec<u32>,
    pub ssrc_groups: Vec<SsrcGroup>,
    pub cname: Option<String>,
    pub rids: Vec<String>,
    pub simulcast: Option<String>,
    pub candidates: Vec<IceCandidate>,
    pub end_of_candidates: bool,
    pub sctp_port: Option<u16>,
    pub max_message_size: Option<u32>,
}

impl JsepMedia {
    fn new(kind: MediaKind, port: u16, proto: String, mid: String) -> Self {
        Self {
            kind, port, proto, mid, direction: Direction::SendRecv,
            ice_ufrag: None, ice_pwd: None, ice_options: Vec::new(),
            fingerprint_sha256: None, setup: None, rtcp_mux: false,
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsepSession {
    pub session_id: u64,
    pub session_version: u64,
    pub bundle_mids: Vec<String>,
    pub ice_ufrag: Option<String>,
    pub ice_pwd: Option<String>,
    pub ice_options: Vec<String>,
    pub fingerprint_sha256: Option<[u8; 32]>,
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
    pub fn effective_fingerprint(&self) -> Option<[u8; 32]> {
        self.fingerprint_sha256.or_else(|| self.media.iter().find_map(|m| m.fingerprint_sha256))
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
pub fn parse_sdp(sdp: &str) -> Result<JsepSession, SdpError> {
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
        fingerprint_sha256: None,
        setup: None,
        ice_lite: false,
        media: Vec::new(),
    };
    let mut saw_v0 = false;
    let mut pending_fmtp: Vec<(usize, u8, String)> = Vec::new();
    let mut rtx_pts: Vec<(usize, u8)> = Vec::new();

    for raw_line in sdp.lines() {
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
                if session.media.len() >= MAX_MEDIA_SECTIONS {
                    return Err(SdpError::TooManyMedia);
                }
                let parts: Vec<&str> = val.split_whitespace().collect();
                if parts.len() < 4 {
                    return Err(SdpError::InvalidSyntax("truncated m= line"));
                }
                let kind = MediaKind::parse(parts[0]).ok_or(SdpError::InvalidSyntax("unknown media kind"))?;
                let port: u16 = parts[1].parse().map_err(|_| SdpError::InvalidSyntax("bad m= port"))?;
                let proto = parts[2].to_string();
                let default_mid = session.media.len().to_string();
                let mut m = JsepMedia::new(kind, port, proto, default_mid);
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
                    let fp = parse_sdp_fingerprint(algo, hex).ok_or(SdpError::UnsupportedFingerprint)?;
                    if let Some(idx) = cur_idx {
                        session.media[idx].fingerprint_sha256 = Some(fp);
                    } else {
                        session.fingerprint_sha256 = Some(fp);
                    }
                } else if let Some(rest) = val.strip_prefix("group:BUNDLE") {
                    for mid in rest.split_whitespace().take(MAX_MEDIA_SECTIONS) {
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
                    let list: Vec<String> = opts.split_whitespace().take(8).map(str::to_string).collect();
                    if let Some(idx) = cur_idx { session.media[idx].ice_options = list; }
                    else { session.ice_options = list; }
                } else if let Some(role) = val.strip_prefix("setup:").and_then(SetupRole::parse) {
                    if let Some(idx) = cur_idx { session.media[idx].setup = Some(role); }
                    else { session.setup = Some(role); }
                } else if let Some(idx) = cur_idx {
                    let m = &mut session.media[idx];
                    if let Some(mid) = val.strip_prefix("mid:") {
                        m.mid = mid.trim().to_string();
                    } else if let Some(dir) = Direction::parse(val) {
                        m.direction = dir;
                    } else if val == "rtcp-mux" {
                        m.rtcp_mux = true;
                    } else if val == "end-of-candidates" {
                        m.end_of_candidates = true;
                    } else if let Some(rest) = val.strip_prefix("rtpmap:") {
                        if m.codecs.len() < MAX_CODECS_PER_MEDIA {
                            if let Some((pt_s, spec)) = rest.split_once(' ') {
                                if let Ok(pt) = pt_s.parse::<u8>() {
                                    let mut parts = spec.split('/');
                                    let name = parts.next().unwrap_or_default().to_string();
                                    let clock = parts.next().and_then(|c| c.parse::<u32>().ok()).unwrap_or(90_000);
                                    let ch = parts.next().and_then(|c| c.parse::<u8>().ok());
                                    if name.eq_ignore_ascii_case("rtx") {
                                        rtx_pts.push((idx, pt));
                                    } else {
                                        m.codecs.push(CodecInfo { pt, name, clock_rate: clock, channels: ch, fmtp: None, rtx_pt: None });
                                    }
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
                        if m.extmaps.len() < 32 {
                            let mut parts = rest.split_whitespace();
                            if let (Some(id_s), Some(uri)) = (parts.next(), parts.next()) {
                                let id_clean = id_s.split('/').next().unwrap_or(id_s);
                                if let Ok(id) = id_clean.parse::<u8>() {
                                    m.extmaps.push(ExtmapEntry { id, uri: uri.to_string() });
                                }
                            }
                        }
                    } else if let Some(rest) = val.strip_prefix("msid:") {
                        let mut parts = rest.split_whitespace();
                        if let Some(stream) = parts.next() {
                            let track = parts.next().unwrap_or("-").to_string();
                            m.msid = Some((stream.to_string(), track));
                        }
                    } else if let Some(rest) = val.strip_prefix("ssrc-group:") {
                        if m.ssrc_groups.len() < 16 {
                            let mut parts = rest.split_whitespace();
                            if let Some(sem) = parts.next() {
                                let ssrcs: Vec<u32> = parts.filter_map(|p| p.parse::<u32>().ok()).take(16).collect();
                                if !ssrcs.is_empty() {
                                    m.ssrc_groups.push(SsrcGroup { semantics: sem.to_string(), ssrcs });
                                }
                            }
                        }
                    } else if let Some(rest) = val.strip_prefix("ssrc:") {
                        if let Some((ssrc_s, attr_rest)) = rest.split_once(' ') {
                            if let Ok(ssrc) = ssrc_s.parse::<u32>() {
                                if m.ssrcs.len() < 32 && !m.ssrcs.contains(&ssrc) {
                                    m.ssrcs.push(ssrc);
                                }
                                if let Some(cname) = attr_rest.strip_prefix("cname:") {
                                    m.cname = Some(cname.trim().to_string());
                                }
                            }
                        }
                    } else if let Some(rest) = val.strip_prefix("rid:") {
                        if m.rids.len() < 8 {
                            if let Some(rid) = rest.split_whitespace().next() {
                                m.rids.push(rid.to_string());
                            }
                        }
                    } else if let Some(rest) = val.strip_prefix("simulcast:") {
                        m.simulcast = Some(rest.to_string());
                    } else if val.starts_with("candidate:") {
                        if m.candidates.len() < MAX_CANDIDATES_PER_MEDIA {
                            if let Some(cand) = IceCandidate::parse_sdp(val) {
                                m.candidates.push(cand);
                            }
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

    // Attach fmtp lines and resolve RTX apt=<base_pt> links.
    for (idx, pt, params) in pending_fmtp {
        let is_rtx = rtx_pts.iter().any(|&(mi, rpt)| mi == idx && rpt == pt);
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
            if let Some(fp) = m.fingerprint_sha256.or(self.fingerprint_sha256) {
                let _ = writeln!(out, "a=fingerprint:sha-256 {}", format_sdp_fingerprint(&fp));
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
                        let _ = writeln!(out, "a=rtcp-fb:{} goog-remb", c.pt);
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
    let mut media = Vec::new();
    let mut bundle_mids = Vec::new();
    for (idx, tr) in params.transceivers.iter().take(32).enumerate() {
        let mut m = JsepMedia::new(tr.kind, 9, "UDP/TLS/RTP/SAVPF".into(), tr.mid.clone());
        m.direction = tr.direction;
        m.rtcp_mux = true;
        m.setup = Some(SetupRole::ActPass);
        m.ice_ufrag = Some(params.ice_ufrag.clone());
        m.ice_pwd = Some(params.ice_pwd.clone());
        m.ice_options = vec!["trickle".into()];
        m.fingerprint_sha256 = Some(params.fingerprint_sha256);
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
            m.codecs = default_video_codecs();
            m.extmaps = vec![
                ExtmapEntry { id: 1, uri: EXT_MID.into() },
                ExtmapEntry { id: 3, uri: EXT_RID.into() },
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
        m.fingerprint_sha256 = Some(params.fingerprint_sha256);
        m.sctp_port = Some(5000);
        m.max_message_size = Some(262_144);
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
        fingerprint_sha256: Some(params.fingerprint_sha256),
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
        am.fingerprint_sha256 = Some(params.fingerprint_sha256);
        am.setup = Some(answer_setup);

        match om.kind {
            MediaKind::Application => {
                am.port = if om.port == 0 { 0 } else { 9 };
                am.sctp_port = Some(om.sctp_port.unwrap_or(5000));
                am.max_message_size = Some(262_144);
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
                    .filter(|c| c.name.eq_ignore_ascii_case("h264") && is_h264_supported_fmtp(c.fmtp.as_deref()))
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
                        if matches!(ext.uri.as_str(), EXT_MID | EXT_RID) {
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
        fingerprint_sha256: Some(params.fingerprint_sha256),
        setup: Some(answer_setup),
        ice_lite: false,
        media,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let answer = create_answer(&parsed, &AnswerParams {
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
        }).expect("Unified Plan answer created");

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

        // Reject SHA-1 / MD5 fingerprints strictly.
        let sha1_sdp = meet_offer.replace("a=fingerprint:sha-256", "a=fingerprint:sha-1");
        assert_eq!(parse_sdp(&sha1_sdp), Err(SdpError::UnsupportedFingerprint));
    }
}
