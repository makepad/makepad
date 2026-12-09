//! RFC 6381 MIME + `codecs="..."` parser and capability matrix for
//! `HTMLMediaElement.canPlayType`, `MediaSource.isTypeSupported`, and
//! `navigator.mediaCapabilities.decodingInfo`.

use makepad_web_types::media::{CodecCapability, MediaCodecSupport};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContainerKind {
    Fmp4,
    Webm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedCodec {
    H264 { ten_bit: bool },
    Hevc { ten_bit: bool },
    Vp9 { ten_bit: bool },
    Av1 { ten_bit: bool },
    Aac,
    Opus,
    Vorbis,
    Mp3,
    Flac,
    Pcm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TypeProbe {
    pub supported: bool,
    pub hardware: bool,
    pub maybe: bool,
    pub container: Option<ContainerKind>,
    pub has_video: bool,
    pub has_audio: bool,
}

impl TypeProbe {
    const UNSUPPORTED: Self = Self {
        supported: false,
        hardware: false,
        maybe: false,
        container: None,
        has_video: false,
        has_audio: false,
    };
}

/// Split `mime; codecs="a, b"; param=v` into `(essence_lower, Option<Vec<codec_str>>)`.
/// Returns `None` on syntactically invalid MIME strings.
fn parse_mime_type(raw: &str) -> Option<(String, Option<Vec<String>>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split(';');
    let essence_raw = parts.next()?.trim();
    let (ty, sub) = essence_raw.split_once('/')?;
    if ty.is_empty() || sub.is_empty() || sub.contains('/') {
        return None;
    }
    let is_token = |s: &str| {
        s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.' | b'_'))
    };
    if !is_token(ty) || !is_token(sub) {
        return None;
    }
    let essence = format!("{}/{}", ty.to_ascii_lowercase(), sub.to_ascii_lowercase());
    let mut codecs: Option<Vec<String>> = None;
    for param in parts {
        let p = param.trim();
        if p.is_empty() {
            continue;
        }
        let (k, v) = p.split_once('=')?;
        let k = k.trim();
        let mut v = v.trim();
        if (v.starts_with('"') && v.ends_with('"') && v.len() >= 2)
            || (v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2)
        {
            v = &v[1..v.len() - 1];
        }
        if k.eq_ignore_ascii_case("codecs") {
            let list: Vec<String> = v
                .split(',')
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .collect();
            if list.is_empty() {
                return None;
            }
            codecs = Some(list);
        }
    }
    Some((essence, codecs))
}

fn parse_h264_codec(s: &str) -> Option<ParsedCodec> {
    let rest = s.strip_prefix("avc1.").or_else(|| s.strip_prefix("avc3."))?;
    if rest.len() != 6 || !rest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let profile = u8::from_str_radix(&rest[0..2], 16).ok()?;
    match profile {
        0x42 | 0x4D | 0x58 | 0x64 => Some(ParsedCodec::H264 { ten_bit: false }),
        0x6E => Some(ParsedCodec::H264 { ten_bit: true }),
        _ => None,
    }
}

fn parse_hevc_codec(s: &str) -> Option<ParsedCodec> {
    let rest = s.strip_prefix("hvc1.").or_else(|| s.strip_prefix("hev1."))?;
    if rest.is_empty() {
        return None;
    }
    let first = rest.split('.').next()?;
    let ten_bit = first == "2";
    Some(ParsedCodec::Hevc { ten_bit })
}

fn parse_vp9_codec(s: &str, allow_bare: bool) -> Option<ParsedCodec> {
    if allow_bare && (s.eq_ignore_ascii_case("vp9") || s.eq_ignore_ascii_case("vp09")) {
        return Some(ParsedCodec::Vp9 { ten_bit: false });
    }
    let rest = s.strip_prefix("vp09.")?;
    let segs: Vec<&str> = rest.split('.').collect();
    if segs.len() < 3 {
        return None;
    }
    let profile: u8 = segs[0].parse().ok()?;
    let _level: u8 = segs[1].parse().ok()?;
    let depth: u8 = segs[2].parse().ok()?;
    if profile > 3 || !matches!(depth, 8 | 10) {
        return None;
    }
    Some(ParsedCodec::Vp9 { ten_bit: depth == 10 })
}

fn parse_av1_codec(s: &str) -> Option<ParsedCodec> {
    let rest = s.strip_prefix("av01.")?;
    let segs: Vec<&str> = rest.split('.').collect();
    if segs.len() < 3 {
        return None;
    }
    let profile: u8 = segs[0].parse().ok()?;
    let level_tier = segs[1];
    let depth: u8 = segs[2].parse().ok()?;
    if profile != 0 || level_tier.len() != 3 || !matches!(depth, 8 | 10) {
        return None;
    }
    let tier = level_tier.as_bytes()[2];
    if !matches!(tier, b'M' | b'H') || !level_tier[..2].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(ParsedCodec::Av1 { ten_bit: depth == 10 })
}

fn parse_codec_for_container(essence: &str, raw: &str) -> Option<ParsedCodec> {
    let lower = raw.to_ascii_lowercase();
    // Explicitly reject encrypted, AC-3/EC-3, and unsupported VP8 strings.
    if lower.starts_with("encv")
        || lower.starts_with("enca")
        || lower.starts_with("ec-3")
        || lower.starts_with("ac-3")
        || lower == "vp8"
        || lower.starts_with("vp08")
    {
        return None;
    }
    match essence {
        "video/mp4" => {
            if let Some(c) = parse_h264_codec(&lower) { return Some(c); }
            if let Some(c) = parse_hevc_codec(&lower) { return Some(c); }
            if let Some(c) = parse_vp9_codec(&lower, false) { return Some(c); }
            if let Some(c) = parse_av1_codec(&lower) { return Some(c); }
            if matches!(lower.as_str(), "mp4a.40.2" | "mp4a.40.02" | "mp4a.40.5" | "mp4a.40.05" | "mp4a.40.29") {
                return Some(ParsedCodec::Aac);
            }
            if lower == "opus" {
                return Some(ParsedCodec::Opus);
            }
            None
        }
        "audio/mp4" => {
            if matches!(lower.as_str(), "mp4a.40.2" | "mp4a.40.02" | "mp4a.40.5" | "mp4a.40.05" | "mp4a.40.29") {
                return Some(ParsedCodec::Aac);
            }
            if lower == "opus" {
                return Some(ParsedCodec::Opus);
            }
            None
        }
        "video/webm" => {
            if let Some(c) = parse_vp9_codec(&lower, true) { return Some(c); }
            if let Some(c) = parse_av1_codec(&lower) { return Some(c); }
            if lower == "opus" { return Some(ParsedCodec::Opus); }
            if lower == "vorbis" { return Some(ParsedCodec::Vorbis); }
            None
        }
        "audio/webm" => {
            if lower == "opus" { return Some(ParsedCodec::Opus); }
            if lower == "vorbis" { return Some(ParsedCodec::Vorbis); }
            None
        }
        "audio/ogg" => {
            if lower == "opus" { return Some(ParsedCodec::Opus); }
            if lower == "vorbis" { return Some(ParsedCodec::Vorbis); }
            None
        }
        "audio/mpeg" | "audio/mp3" => (lower == "mp3").then_some(ParsedCodec::Mp3),
        "audio/flac" => (lower == "flac").then_some(ParsedCodec::Flac),
        "audio/wav" | "audio/wave" | "audio/x-wav" => (lower == "1" || lower == "pcm").then_some(ParsedCodec::Pcm),
        _ => None,
    }
}

fn check_video_cap(cap: &CodecCapability, ten_bit: bool, width: Option<u32>, height: Option<u32>) -> (bool, bool) {
    if !cap.supported || (ten_bit && !cap.ten_bit) {
        return (false, false);
    }
    if let (Some(w), Some(h)) = (width, height) {
        if cap.max_width > 0 && w > cap.max_width {
            return (false, false);
        }
        if cap.max_height > 0 && h > cap.max_height {
            return (false, false);
        }
    }
    (true, cap.hardware)
}

pub(crate) fn probe_mime(
    mime: &str,
    support: &MediaCodecSupport,
    mse_only: bool,
    dims: Option<(u32, u32)>,
) -> TypeProbe {
    let Some((essence, codecs)) = parse_mime_type(mime) else {
        return TypeProbe::UNSUPPORTED;
    };
    let (container, progressive_only) = match essence.as_str() {
        "video/mp4" | "audio/mp4" => (Some(ContainerKind::Fmp4), false),
        "video/webm" | "audio/webm" => (Some(ContainerKind::Webm), false),
        "audio/mpeg" | "audio/mp3" | "audio/ogg" | "audio/flac" | "audio/wav" | "audio/wave" | "audio/x-wav" => {
            (None, true)
        }
        _ => return TypeProbe::UNSUPPORTED,
    };
    if mse_only && progressive_only {
        return TypeProbe::UNSUPPORTED;
    }
    let Some(codec_list) = codecs else {
        if mse_only {
            return TypeProbe::UNSUPPORTED;
        }
        let ok = match essence.as_str() {
            "video/mp4" => support.h264.supported || support.hevc.supported || support.vp9.supported || support.av1.supported,
            "audio/mp4" => support.aac || support.opus,
            "video/webm" => support.vp9.supported || support.av1.supported,
            "audio/webm" => support.opus || support.vorbis,
            "audio/mpeg" | "audio/mp3" => support.mp3,
            "audio/ogg" => support.opus || support.vorbis,
            "audio/flac" => support.flac,
            "audio/wav" | "audio/wave" | "audio/x-wav" => true,
            _ => false,
        };
        if !ok {
            return TypeProbe::UNSUPPORTED;
        }
        let probably = matches!(essence.as_str(), "audio/mpeg" | "audio/mp3" | "audio/flac" | "audio/wav" | "audio/wave" | "audio/x-wav");
        return TypeProbe {
            supported: true,
            hardware: false,
            maybe: !probably,
            container,
            has_video: essence.starts_with("video/"),
            has_audio: essence.starts_with("audio/"),
        };
    };

    let (w, h) = dims.map_or((None, None), |(w, h)| (Some(w), Some(h)));
    let mut all_hw = true;
    let mut has_video = false;
    let mut has_audio = false;
    for raw in &codec_list {
        let Some(parsed) = parse_codec_for_container(&essence, raw) else {
            return TypeProbe::UNSUPPORTED;
        };
        match parsed {
            ParsedCodec::H264 { ten_bit } => {
                let (ok, hw) = check_video_cap(&support.h264, ten_bit, w, h);
                if !ok { return TypeProbe::UNSUPPORTED; }
                has_video = true;
                all_hw &= hw;
            }
            ParsedCodec::Hevc { ten_bit } => {
                let (ok, hw) = check_video_cap(&support.hevc, ten_bit, w, h);
                if !ok { return TypeProbe::UNSUPPORTED; }
                has_video = true;
                all_hw &= hw;
            }
            ParsedCodec::Vp9 { ten_bit } => {
                let (ok, hw) = check_video_cap(&support.vp9, ten_bit, w, h);
                if !ok { return TypeProbe::UNSUPPORTED; }
                has_video = true;
                all_hw &= hw;
            }
            ParsedCodec::Av1 { ten_bit } => {
                let (ok, hw) = check_video_cap(&support.av1, ten_bit, w, h);
                if !ok { return TypeProbe::UNSUPPORTED; }
                has_video = true;
                all_hw &= hw;
            }
            ParsedCodec::Aac => {
                if !support.aac { return TypeProbe::UNSUPPORTED; }
                has_audio = true;
            }
            ParsedCodec::Opus => {
                if !support.opus { return TypeProbe::UNSUPPORTED; }
                has_audio = true;
            }
            ParsedCodec::Vorbis => {
                if !support.vorbis { return TypeProbe::UNSUPPORTED; }
                has_audio = true;
            }
            ParsedCodec::Mp3 => {
                if !support.mp3 { return TypeProbe::UNSUPPORTED; }
                has_audio = true;
            }
            ParsedCodec::Flac => {
                if !support.flac { return TypeProbe::UNSUPPORTED; }
                has_audio = true;
            }
            ParsedCodec::Pcm => {
                has_audio = true;
            }
        }
    }
    TypeProbe {
        supported: true,
        hardware: all_hw,
        maybe: false,
        container,
        has_video,
        has_audio,
    }
}

pub(crate) fn is_type_supported(mime: &str, support: &MediaCodecSupport) -> bool {
    probe_mime(mime, support, true, None).supported
}

pub(crate) fn can_play_type(mime: &str, support: &MediaCodecSupport) -> &'static str {
    let p = probe_mime(mime, support, false, None);
    if !p.supported {
        ""
    } else if p.maybe {
        "maybe"
    } else {
        "probably"
    }
}

/// Evaluate `navigator.mediaCapabilities.decodingInfo(cfg)` -> `(supported, smooth, power_efficient)`.
pub(crate) fn decoding_info(
    media_type: &str,
    video: Option<(&str, Option<(u32, u32)>)>,
    audio: Option<&str>,
    support: &MediaCodecSupport,
) -> (bool, bool, bool) {
    let mse_only = match media_type {
        "media-source" => true,
        "file" | "webrtc" => false,
        _ => return (false, false, false),
    };
    if video.is_none() && audio.is_none() {
        return (false, false, false);
    }
    let mut supported = true;
    let mut hw = true;
    if let Some((v_mime, dims)) = video {
        let vp = probe_mime(v_mime, support, mse_only, dims);
        if !vp.supported || !vp.has_video {
            supported = false;
            hw = false;
        } else {
            hw &= vp.hardware;
        }
    }
    if let Some(a_mime) = audio {
        let ap = probe_mime(a_mime, support, mse_only, None);
        if !ap.supported || !ap.has_audio {
            supported = false;
            hw = false;
        }
    }
    if !supported {
        (false, false, false)
    } else {
        (true, hw, hw)
    }
}
