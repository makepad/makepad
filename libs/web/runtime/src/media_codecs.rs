//! RFC 6381 MIME + `codecs="..."` parser and capability matrix for
//! `HTMLMediaElement.canPlayType`, `MediaSource.isTypeSupported`, and
//! `navigator.mediaCapabilities.decodingInfo`.

use makepad_web_types::media::{CodecCapability, MediaCodecSupport};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContainerKind {
    Fmp4,
    Webm,
    /// `audio/aac`: bare ADTS frames.
    Adts,
    /// `audio/mpeg`: bare MPEG audio frames.
    Mpeg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedCodec {
    H264 { ten_bit: bool },
    Hevc { ten_bit: bool },
    Vp8,
    Vp9 { ten_bit: bool },
    Av1 { ten_bit: bool },
    Aac,
    Opus,
    Vorbis,
    Mp3,
    Flac,
    Pcm,
}

/// The colours a codec string states, as code points of ITU-T H.273.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodecColour {
    primaries: u8,
    transfer: u8,
}

impl CodecColour {
    /// What VP9 and AV1 strings mean when they end before the colour fields.
    const BT709: Self = Self { primaries: 1, transfer: 1 };

    /// Unspecified (2) says nothing against the standard range.
    fn holds(self, gamut: Option<&str>, transfer: Option<&str>) -> bool {
        gamut.is_none_or(|g| match g {
            "p3" => matches!(self.primaries, 11 | 12),
            "rec2020" => self.primaries == 9,
            _ => matches!(self.primaries, 1 | 2 | 5..=7),
        }) && transfer.is_none_or(|t| match t {
            "pq" => self.transfer == 16,
            "hlg" => self.transfer == 18,
            _ => matches!(self.transfer, 1 | 2 | 6 | 13..=15),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Naming {
    Exact,
    /// Complete, with a level no table has. Pages use such strings with Media Source, which takes them.
    UnknownLevel,
    /// Leaves open which streams it means, like a bare `avc1`.
    Open,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NamedCodec {
    codec: ParsedCodec,
    naming: Naming,
    colour: Option<CodecColour>,
}

impl From<ParsedCodec> for NamedCodec {
    fn from(codec: ParsedCodec) -> Self {
        Self { codec, naming: Naming::Exact, colour: None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TypeProbe {
    pub supported: bool,
    pub hardware: bool,
    pub maybe: bool,
    pub container: Option<ContainerKind>,
    pub has_video: bool,
    pub has_audio: bool,
    pub colour: Option<CodecColour>,
}

impl TypeProbe {
    const UNSUPPORTED: Self = Self {
        supported: false,
        hardware: false,
        maybe: false,
        container: None,
        has_video: false,
        has_audio: false,
        colour: None,
    };
}

/// The file formats behind the MIME types, which decide the codecs they may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format { Mp4, Webm, Ogg, Mpeg, Adts, Flac, Wav }

impl Format {
    /// The format of a lower-case `type/subtype`, and whether it may hold video.
    fn of(essence: &str) -> Option<(Self, bool)> {
        Some(match essence {
            "video/mp4" | "video/x-m4v" => (Self::Mp4, true),
            "audio/mp4" | "audio/x-m4a" => (Self::Mp4, false),
            "video/webm" => (Self::Webm, true),
            "audio/webm" => (Self::Webm, false),
            "audio/ogg" | "application/ogg" => (Self::Ogg, false),
            "audio/mpeg" | "audio/mp3" | "audio/x-mp3" => (Self::Mpeg, false),
            "audio/aac" => (Self::Adts, false),
            "audio/flac" => (Self::Flac, false),
            "audio/wav" | "audio/wave" | "audio/x-wav" => (Self::Wav, false),
            _ => return None,
        })
    }

    /// The format holds one codec, so a type needs no `codecs` to name it.
    fn implies_codec(self) -> bool {
        matches!(self, Self::Mpeg | Self::Adts | Self::Flac)
    }
}

/// The parts of `text` between `separator`s that stand outside double quotes.
fn split_unquoted(text: &str, separator: char) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    text.split(move |c| {
        quoted ^= c == '"';
        c == separator && !quoted
    })
}

fn unquote(value: &str) -> &str {
    value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value)
}

/// Split `mime; codecs="a, b"; param=v` into `(essence_lower, Option<Vec<codec_str>>)`.
/// Returns `None` on syntactically invalid MIME strings.
fn parse_mime_type(raw: &str) -> Option<(String, Option<Vec<String>>)> {
    let mut parts = split_unquoted(raw.trim(), ';');
    let essence = parse_essence(parts.next()?.trim())?;
    let mut codecs: Option<Vec<String>> = None;
    for param in parts {
        // A parameter without a value is ignored.
        let Some((k, v)) = param.split_once('=') else { continue };
        if k.trim().eq_ignore_ascii_case("codecs") {
            let list: Vec<String> = unquote(v.trim())
                .split(',')
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .collect();
            codecs = (!list.is_empty()).then_some(list);
        }
    }
    Some((essence, codecs))
}

fn is_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn parse_essence(raw: &str) -> Option<String> {
    let (ty, sub) = raw.split_once('/')?;
    (is_token(ty) && is_token(sub)).then(|| raw.to_ascii_lowercase())
}

/// A valid MIME type string as its lower-case essence and its parameters, unlike
/// `parse_mime_type`, which lets a page get away with more.
fn parse_strict_mime_type(raw: &str) -> Option<(String, Vec<(String, &str)>)> {
    let mut parts = split_unquoted(raw.trim(), ';');
    let essence = parse_essence(parts.next()?.trim_end())?;
    let params = parts.map(|param| {
        let (name, value) = param.trim().split_once('=')?;
        let quoted = value.len() >= 2 && value.starts_with('"') && value.ends_with('"');
        (is_token(name) && (quoted || is_token(value))).then(|| (name.to_ascii_lowercase(), unquote(value)))
    }).collect::<Option<Vec<_>>>()?;
    Some((essence, params))
}

/// Key system negotiation ignores malformed parameters but refuses valid
/// parameters it cannot interpret. A track capability names a single codec.
pub(crate) fn key_system_type(raw: &str, video: bool) -> bool {
    let mut parts = split_unquoted(raw.trim(), ';');
    let essence = parts.next().unwrap_or_default().trim_end();
    if !essence.split_once('/').is_some_and(|(ty, _)| ty.eq_ignore_ascii_case(if video { "video" } else { "audio" })) {
        return false;
    }
    let mut codecs = false;
    for param in parts {
        let Some((key, value)) = param.trim().split_once('=') else { continue };
        if !is_token(key) { continue; }
        if !key.eq_ignore_ascii_case("codecs") || codecs || value.contains(',') { return false; }
        codecs = true;
    }
    codecs
}

/// Whether a codec string is one of a video codec, known to play here or not.
fn names_video_codec(codec: &str) -> bool {
    let name = codec.split('.').next().unwrap_or_default().to_ascii_lowercase();
    matches!(name.as_str(), "avc1" | "avc3" | "hvc1" | "hev1" | "dvh1" | "dvhe" | "dva1" | "dvav" | "vp8" | "vp08" | "vp9" | "vp09"
        | "av01" | "theora" | "mp4v" | "encv")
}

/// Whether `raw` is a content type of a video (else audio) configuration of
/// `navigator.mediaCapabilities`: it must name exactly one codec, whether or not that one is
/// supported.
pub(crate) fn is_valid_content_type(raw: &str, video: bool) -> bool {
    let Some((essence, params)) = parse_strict_mime_type(raw) else { return false };
    let codec = match params.as_slice() {
        [] => return essence.starts_with(if video { "video/" } else { "audio/" })
            && Format::of(&essence).is_some_and(|(format, _)| format.implies_codec()),
        [(name, value)] if name == "codecs" => value.trim(),
        _ => return false,
    };
    if codec.is_empty() || codec.contains(',') { return false; }
    match essence.split_once('/') {
        Some(("application", _)) => names_video_codec(codec) == video,
        Some((top, _)) => top == if video { "video" } else { "audio" },
        None => false,
    }
}

/// `is_valid_content_type` for `type: "webrtc"`, whose types are those of RTP payloads, like
/// `video/H264; packetization-mode=1`.
pub(crate) fn is_valid_rtp_content_type(raw: &str, video: bool) -> bool {
    let Some((essence, _)) = parse_strict_mime_type(raw) else { return false };
    if matches!(Format::of(&essence), Some((Format::Mp4 | Format::Webm | Format::Ogg, _))) {
        return is_valid_content_type(raw, video);
    }
    essence.starts_with(if video { "video/" } else { "audio/" })
}

/// `s` as `N` decimal digits.
fn digits<const N: usize>(s: &str) -> Option<u8> {
    (s.len() == N && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

fn parse_h264_codec(s: &str) -> Option<NamedCodec> {
    let Some((_, rest)) = s.split_once('.') else {
        return matches!(s, "avc1" | "avc3").then_some(NamedCodec { codec: ParsedCodec::H264 { ten_bit: false }, naming: Naming::Open, colour: None });
    };
    if !(s.starts_with("avc1.") || s.starts_with("avc3.")) || rest.len() != 6 || !rest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |at: usize| u8::from_str_radix(&rest[at..at + 2], 16).ok();
    let ten_bit = match byte(0)? {
        0x42 | 0x4D | 0x58 | 0x64 => false,
        0x6E => true,
        _ => return None,
    };
    let known_level = matches!(byte(4)?, 9..=13 | 20..=22 | 30..=32 | 40..=42 | 50..=52 | 60..=62);
    let naming = if known_level { Naming::Exact } else { Naming::UnknownLevel };
    Some(NamedCodec { codec: ParsedCodec::H264 { ten_bit }, naming, colour: None })
}

/// `hvc1.<profile>.<compatibility>.<tier and level>[.<constraint byte>]{0,6}` (ISO/IEC 14496-15).
fn parse_hevc_codec(s: &str) -> Option<NamedCodec> {
    let rest = s.strip_prefix("hvc1.").or_else(|| s.strip_prefix("hev1."))?;
    let hex = |s: &str, max: usize| (1..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit());
    let mut fields = rest.split('.');
    let ten_bit = match fields.next()? { "1" => false, "2" => true, _ => return None };
    if !hex(fields.next()?, 8) { return None; }
    let level = fields.next()?;
    let level = level.strip_prefix('L').or_else(|| level.strip_prefix('H'))?;
    if !matches!(level, "30" | "60" | "63" | "90" | "93" | "120" | "123" | "150" | "153" | "156" | "180" | "183" | "186") { return None; }
    let constraints: Vec<&str> = fields.collect();
    (constraints.len() <= 6 && constraints.iter().all(|c| hex(c, 2))).then_some(ParsedCodec::Hevc { ten_bit }.into())
}

/// `vp09.PP.LL.DD[.CC[.cp[.tc[.mc[.FF]]]]]`, two digits each. This engine decodes 4:2:0.
fn parse_vp9_codec(s: &str) -> Option<NamedCodec> {
    let fields: Vec<u8> = s.strip_prefix("vp09.")?.split('.').map(digits::<2>).collect::<Option<_>>()?;
    let (&[profile, level, depth], optional) = fields.split_first_chunk()?;
    if optional.len() > 5 || !matches!(level, 10 | 11 | 20 | 21 | 30 | 31 | 40 | 41 | 50..=52 | 60..=62) { return None; }
    if !matches!((profile, depth), (0, 8) | (2, 10)) || optional.first().is_some_and(|&chroma| chroma > 1) || optional.get(4).is_some_and(|&range| range > 1) {
        return None;
    }
    let colour = |at: usize| optional.get(at).copied().unwrap_or(1);
    Some(NamedCodec {
        codec: ParsedCodec::Vp9 { ten_bit: depth == 10 }, naming: Naming::Exact,
        colour: Some(CodecColour { primaries: colour(1), transfer: colour(2) }),
    })
}

/// `av01.P.LLT.DD[.M.CCC.cp.tc.mc.F]`: the optional fields come all or none. This engine decodes
/// the Main profile.
fn parse_av1_codec(s: &str) -> Option<NamedCodec> {
    let fields: Vec<&str> = s.strip_prefix("av01.")?.split('.').collect();
    let (&[profile, level_tier, depth], optional) = fields.split_first_chunk()?;
    let level = digits::<2>(level_tier.strip_suffix(['M', 'H'])?)?;
    let depth = digits::<2>(depth)?;
    if profile != "0" || !matches!(level, 0..=23 | 31) || !matches!(depth, 8 | 10) { return None; }
    let colour = match *optional {
        [] => CodecColour::BT709,
        [mono, chroma, primaries, transfer, matrix, range] => {
            let flag = |s: &str| matches!(s, "0" | "1");
            if !flag(mono) || !flag(range) || digits::<3>(chroma).is_none() || digits::<2>(matrix).is_none() { return None; }
            CodecColour { primaries: digits::<2>(primaries)?, transfer: digits::<2>(transfer)? }
        }
        _ => return None,
    };
    Some(NamedCodec { codec: ParsedCodec::Av1 { ten_bit: depth == 10 }, naming: Naming::Exact, colour: Some(colour) })
}

/// The codec `s` names, if files of `format` may hold it. Codec strings are case-sensitive.
fn parse_codec(format: Format, video: bool, s: &str) -> Option<NamedCodec> {
    let opus = || matches!(s, "opus" | "Opus").then_some(ParsedCodec::Opus);
    let vorbis = || (s == "vorbis").then_some(ParsedCodec::Vorbis);
    let flac = || matches!(s, "flac" | "fLaC").then_some(ParsedCodec::Flac);
    let aac = || match s {
        "mp4a.40.2" | "mp4a.40.02" | "mp4a.40.5" | "mp4a.40.05" | "mp4a.40.29" | "mp4a.67" => Some(NamedCodec::from(ParsedCodec::Aac)),
        "mp4a.40" => Some(NamedCodec { naming: Naming::Open, ..ParsedCodec::Aac.into() }),
        _ => None,
    };
    if video {
        let picture = match format {
            Format::Mp4 => parse_h264_codec(s).or_else(|| parse_hevc_codec(s)),
            Format::Webm if matches!(s, "vp8" | "vp8.0") => Some(ParsedCodec::Vp8.into()),
            _ => matches!(s, "vp9" | "vp9.0")
                .then_some(NamedCodec { colour: Some(CodecColour::BT709), ..ParsedCodec::Vp9 { ten_bit: false }.into() }),
        }.or_else(|| parse_vp9_codec(s)).or_else(|| parse_av1_codec(s));
        if picture.is_some() { return picture; }
    }
    match format {
        Format::Mp4 => return aac().or_else(|| opus().or_else(flac).map(Into::into)),
        Format::Webm | Format::Ogg => opus().or_else(vorbis),
        Format::Mpeg => matches!(s, "mp3" | "mp4a.69" | "mp4a.6B").then_some(ParsedCodec::Mp3),
        Format::Adts => return aac(),
        Format::Flac => flac(),
        Format::Wav => (s == "1").then_some(ParsedCodec::Pcm),
    }.map(Into::into)
}

fn check_video_cap(cap: &CodecCapability, ten_bit: bool, dims: Option<(u32, u32)>) -> (bool, bool) {
    if !cap.supported || (ten_bit && !cap.ten_bit) {
        return (false, false);
    }
    // A decoder that takes 3840x2160 takes it upright too.
    let over = |size: u32, max: u32| max > 0 && size > max;
    if dims.is_some_and(|(w, h)| {
        over(w.max(h), cap.max_width.max(cap.max_height)) || over(w.min(h), cap.max_width.min(cap.max_height))
    }) {
        return (false, false);
    }
    (true, cap.hardware)
}

/// Raw VP8 and VP9 pictures have the same packet format as WebM blocks.
pub(crate) fn chunk_video_codec(codec: &str, support: &MediaCodecSupport, size: (u32, u32)) -> Option<(makepad_web_types::media::VideoCodecKind, u8)> {
    use makepad_web_types::media::VideoCodecKind;
    let (kind, cap, ten_bit) = match parse_codec(Format::Webm, true, codec)?.codec {
        ParsedCodec::Vp8 => (VideoCodecKind::Vp8, &support.vp8, false),
        ParsedCodec::Vp9 { ten_bit } => (VideoCodecKind::Vp9, &support.vp9, ten_bit),
        _ => return None,
    };
    check_video_cap(cap, ten_bit, Some(size)).0.then_some((kind, if ten_bit { 10 } else { 8 }))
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
    let Some((format, video)) = Format::of(&essence) else {
        return TypeProbe::UNSUPPORTED;
    };
    let container = match (format, essence.as_str()) {
        (Format::Mp4, "video/mp4" | "audio/mp4") => Some(ContainerKind::Fmp4),
        (Format::Webm, _) => Some(ContainerKind::Webm),
        (Format::Adts, _) if mse_only => Some(ContainerKind::Adts),
        (Format::Mpeg, "audio/mpeg") if mse_only => Some(ContainerKind::Mpeg),
        _ => None,
    };
    if mse_only && container.is_none() {
        return TypeProbe::UNSUPPORTED;
    }
    let (h264, hevc, vp9, av1) = (&support.h264, &support.hevc, &support.vp9, &support.av1);
    let Some(codec_list) = codecs else {
        // Of the MSE byte streams, only those of bare audio frames imply their codec.
        if mse_only && !format.implies_codec() {
            return TypeProbe::UNSUPPORTED;
        }
        let audio_ok = match format {
            Format::Mp4 => support.aac || support.opus || support.flac,
            Format::Webm | Format::Ogg => support.opus || support.vorbis,
            Format::Mpeg => support.mp3,
            Format::Adts => support.aac,
            Format::Flac => support.flac,
            Format::Wav => true,
        };
        let video_ok = video && (vp9.supported || av1.supported || (format == Format::Webm && support.vp8.supported)
            || (format == Format::Mp4 && (h264.supported || hevc.supported)));
        if !audio_ok && !video_ok {
            return TypeProbe::UNSUPPORTED;
        }
        return TypeProbe {
            supported: true,
            hardware: false,
            maybe: !format.implies_codec(),
            container,
            has_video: video,
            has_audio: !video,
            colour: None,
        };
    };
    if mse_only && format.implies_codec() {
        return TypeProbe::UNSUPPORTED;
    }

    let mut probe = TypeProbe { supported: true, hardware: true, container, ..TypeProbe::UNSUPPORTED };
    for raw in &codec_list {
        let Some(named) = parse_codec(format, video, raw) else {
            return TypeProbe::UNSUPPORTED;
        };
        let (ok, hardware, is_video) = match named.codec {
            ParsedCodec::H264 { ten_bit } => { let (ok, hw) = check_video_cap(h264, ten_bit, dims); (ok, hw, true) }
            ParsedCodec::Hevc { ten_bit } => { let (ok, hw) = check_video_cap(hevc, ten_bit, dims); (ok, hw, true) }
            ParsedCodec::Vp8 => { let (ok, hw) = check_video_cap(&support.vp8, false, dims); (ok, hw, true) }
            ParsedCodec::Vp9 { ten_bit } => { let (ok, hw) = check_video_cap(vp9, ten_bit, dims); (ok, hw, true) }
            ParsedCodec::Av1 { ten_bit } => { let (ok, hw) = check_video_cap(av1, ten_bit, dims); (ok, hw, true) }
            ParsedCodec::Aac => (support.aac, true, false),
            ParsedCodec::Opus => (support.opus, true, false),
            ParsedCodec::Vorbis => (support.vorbis, true, false),
            ParsedCodec::Mp3 => (support.mp3, true, false),
            ParsedCodec::Flac => (support.flac, true, false),
            ParsedCodec::Pcm => (true, true, false),
        };
        if !ok || (mse_only && named.naming == Naming::Open) {
            return TypeProbe::UNSUPPORTED;
        }
        probe.hardware &= hardware;
        probe.maybe |= named.naming != Naming::Exact;
        if is_video { probe.has_video = true; } else { probe.has_audio = true; }
        probe.colour = named.colour.or(probe.colour);
    }
    probe
}

#[cfg(test)]
fn is_type_supported(mime: &str, support: &MediaCodecSupport) -> bool {
    probe_mime(mime, support, true, None).supported
}

/// Whether an `AudioConfiguration`'s `channels`, a count like `6` or `5.1`, asks for more than an
/// Opus decoder of one stream gives.
pub(crate) fn beyond_stereo_opus(content_type: &str, channels: &str) -> bool {
    // A type of RTP names the codec itself, one of a container its `codecs`.
    let opus = parse_mime_type(content_type).is_some_and(|(essence, codecs)| essence == "audio/opus"
        || codecs.is_some_and(|codecs| codecs.iter().any(|c| matches!(c.as_str(), "opus" | "Opus"))));
    opus && channels.trim().split('.').try_fold(0u32, |sum, n| Some(sum.saturating_add(n.parse().ok()?))).is_some_and(|n| n > 2)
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

/// The `video` member of a `MediaDecodingConfiguration`.
#[derive(Clone, Debug, Default)]
pub(crate) struct VideoConfig {
    pub content_type: String,
    pub size: (u32, u32),
    pub hdr_metadata: Option<String>,
    pub gamut: Option<String>,
    pub transfer: Option<String>,
}

/// Evaluate `navigator.mediaCapabilities.decodingInfo(cfg)` of type `file` or `media-source`
/// -> `(supported, smooth, power_efficient)`.
pub(crate) fn decoding_info(
    mse_only: bool,
    video: Option<&VideoConfig>,
    audio: Option<&str>,
    support: &MediaCodecSupport,
) -> (bool, bool, bool) {
    let mut hardware = true;
    if let Some(v) = video {
        let probe = probe_mime(&v.content_type, support, mse_only, Some(v.size));
        let colours_ok = probe.colour.is_none_or(|c| c.holds(v.gamut.as_deref(), v.transfer.as_deref()))
            // Dynamic metadata would be ignored.
            && v.hdr_metadata.as_deref().is_none_or(|m| m == "smpteSt2086");
        if !probe.supported || probe.maybe || !probe.has_video || !colours_ok {
            return (false, false, false);
        }
        hardware = probe.hardware;
    }
    if let Some(mime) = audio {
        let probe = probe_mime(mime, support, mse_only, None);
        if !probe.supported || probe.maybe || !probe.has_audio {
            return (false, false, false);
        }
    }
    (true, hardware, hardware)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_codec() -> MediaCodecSupport {
        let cap = |ten_bit| CodecCapability { supported: true, hardware: true, max_width: 4096, max_height: 2160, ten_bit };
        MediaCodecSupport {
            h264: cap(false), hevc: cap(true), vp8: CodecCapability::default(), vp9: cap(true), av1: cap(false),
            aac: true, opus: true, vorbis: true, mp3: true, flac: true,
        }
    }

    #[test]
    fn webm_vp8_requires_its_own_video_decoder() {
        let support = MediaCodecSupport {
            vp8: CodecCapability { supported: true, hardware: false, max_width: 1920, max_height: 1080, ten_bit: false },
            vorbis: true, ..Default::default()
        };
        for mime in ["video/webm; codecs=vp8", r#"video/webm; codecs="vp8.0,vorbis""#, r#"video/webm; codecs="vorbis, vp8""#] {
            assert!(is_type_supported(mime, &support), "{mime}");
            assert_eq!(can_play_type(mime, &support), "probably");
        }
        for mime in ["audio/webm; codecs=vp8", "video/webm; codecs=vp9", "video/mp4; codecs=vp8", "video/webm; codecs=vp8.1"] {
            assert!(!is_type_supported(mime, &support), "{mime}");
        }
    }

    #[test]
    fn can_play_type_tells_probably_from_maybe() {
        let support = every_codec();
        for (expected, types) in [
            ("probably", &[
                "video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\"", "video/mp4; codecs=\"mp4a.40.2 , avc1.4d001e \"", "video/mp4;codecs=avc1.640033",
                "video/mp4; codecs=\"avc3.64001F\"", "video/x-m4v; codecs=\"avc1.42E01E\"", "video/mp4; codecs=\"hvc1.1.6.L93.B0\"",
                "video/mp4; codecs=\"hev1.2.4.H153.90.0.0.0.0.0\"", "video/mp4; codecs=\"vp09.00.10.08\"", "video/mp4; codecs=\"av01.0.08M.08\"",
                "video/webm; codecs=\"vp9, opus\"", "video/webm; codecs=\"vp9.0\"", "video/webm; codecs=\"vp09.02.51.10.01.09.16.09.00\"",
                "video/webm; codecs=\"av01.0.31H.08.0.110.01.01.01.0\"", "VIDEO/WebM; CODECS=\"vorbis\"", "audio/webm; codecs=\"opus\"",
                "audio/mp4; codecs=\"mp4a.40.5\"", "audio/x-m4a; codecs=\"mp4a.40.2\"", "audio/mp4; codecs=\"fLaC\"", "audio/mp4; codecs=\"Opus\"",
                "audio/ogg; codecs=\"vorbis\"", "audio/ogg; codecs=opus", "application/ogg; codecs=\"opus\"", "audio/wav; codecs=\"1\"",
                "audio/mpeg", "audio/mp3", "audio/x-mp3", "audio/mpeg; codecs=\"mp3\"", "audio/aac", "audio/aac; codecs=\"mp4a.40.2\"",
                "audio/flac", "audio/flac; codecs=\"flac\"", "audio/webm; codecs=opus; x=\"a;codecs=b\"",
            ][..]),
            ("maybe", &[
                "video/mp4", "audio/mp4", "video/webm", "audio/webm", "audio/ogg", "application/ogg", "audio/wav", "audio/x-wav", "audio/x-m4a", "video/x-m4v",
                "video/mp4;", "video/mp4; codecs=", "video/mp4; codecs=\"\"", "video/mp4; codecs", "video/mp4; codecs=\"avc1\"",
                "video/mp4; codecs=\"avc1, mp4a.40\"", "video/mp4; codecs=\"avc1.42E01E, mp4a.40\"", "video/mp4; codecs=\"avc1.42E0FF\"",
            ]),
            ("", &[
                "", "video", "video/", "/mp4", "video/ogg", "video/quicktime", "application/octet-stream; codecs=\"mp4a.40.2\"", "audio/mp4; codecs=\"bogus\"",
                "video/mp4; codecs='avc1.42E01E'", "video/mp4; codecs=\"avc1.42E01\"", "video/mp4; codecs=\"AVC1.42E01E\"", "video/mp4; codecs=\"avc1.FFE01E\"",
                "audio/mp4; codecs=\"avc1.42E01E\"", "video/mp4; codecs=\"vorbis\"", "video/mp4; codecs=\"vp9\"", "video/mp4; codecs=\"mp4a\"", "video/mp4; codecs=\"mp4a.40.\"",
                "video/mp4; codecs=\"hvc1\"", "video/mp4; codecs=\"hvc1.1\"", "video/mp4; codecs=\"hvc1.3.4.L93\"", "video/mp4; codecs=\"hvc1.1.6.L94\"", "video/mp4; codecs=\"hvc1.1.6.93\"",
                "video/mp4; codecs=\"hvc1.1.6.L93.0.0.0.0.0.0.0\"",
                "video/webm; codecs=\"vp09\"", "video/webm; codecs=\"vp09.00.10\"", "video/webm; codecs=\"vp09.0.10.08\"", "video/webm; codecs=\"vp09.00.12.08\"",
                "video/webm; codecs=\"vp09.00.10.10\"", "video/webm; codecs=\"vp09.01.10.08\"", "video/webm; codecs=\"vp09.00.10.08.01.01.01.01.00.00\"",
                "video/webm; codecs=\"av01\"", "video/webm; codecs=\"av01.0.08m.08\"", "video/webm; codecs=\"av01.0.24M.08\"", "video/webm; codecs=\"av01.1.08M.08\"",
                "video/webm; codecs=\"av01.0.08M.08.0\"", "video/webm; codecs=\"av01.0.08M.10\"", "video/webm; codecs=\"vp8\"", "video/webm; codecs=\"avc1.42E01E\"",
                "audio/webm; codecs=\"vp9\"", "audio/ogg; codecs=\"flac\"", "audio/wav; codecs=\"2\"", "audio/mpeg; codecs=\"opus\"",
            ]),
        ] {
            for mime in types { assert_eq!(can_play_type(mime, &support), expected, "{mime}"); }
        }
        let none = MediaCodecSupport::default();
        assert_eq!(can_play_type("audio/wav", &none), "maybe");
        for mime in ["video/mp4", "audio/mp4", "video/webm", "audio/ogg", "audio/mpeg", "audio/aac", "audio/aac; codecs=\"mp4a.40.2\""] {
            assert_eq!(can_play_type(mime, &none), "", "{mime}");
        }
    }

    #[test]
    fn media_source_wants_exact_codecs_or_a_type_that_implies_one() {
        let support = every_codec();
        for mime in ["audio/mpeg", "audio/aac", "video/mp4; codecs=\"avc1.4d001e,mp4a.40.2\"", "audio/webm;codecs=vorbis;test=\"6\"", "AUDIO/WEBM;CODECS=\"vorbis\"",
            "video/mp4;codecs=\"fLaC\"", "video/webm; codecs=\"av01.0.08M.08\"", "video/mp4;codecs=\"avc1.4D4001,mp4a.40.2\""] {
            assert!(is_type_supported(mime, &support), "{mime}");
        }
        for mime in ["video/mp4", "video/webm;codecs=\"", "video/webm;codecs=\",\"", "audio/webm;aaacodecsbbb=opus", "audio/mpeg; codecs=\"mp3\"", "audio/aac; codecs=\"mp4a.40.2\"",
            "audio/mp3", "audio/ogg; codecs=\"opus\"", "audio/flac", "audio/wav", "audio/x-m4a; codecs=\"mp4a.40.2\"", "video/mp4; codecs=\"avc1\"", "audio/mp4; codecs=\"mp4a.40\""] {
            assert!(!is_type_supported(mime, &support), "{mime}");
        }
    }

    #[test]
    fn media_capabilities_take_content_types_of_one_codec() {
        for (mime, video) in [("video/webm; codecs=\"vp09.00.10.08\"", true), ("audio/webm; codecs=\"opus\"", false), ("audio/mp3", false), ("video/webm; codecs=kittens", true),
            ("application/ogg; codecs=vp8", true), ("application/ogg; codecs=vorbis", false), ("video/webm;codecs=\"vp9\"", true)] {
            assert!(is_valid_content_type(mime, video), "{mime}");
            assert!(!is_valid_content_type(mime, !video), "{mime}");
        }
        for mime in ["fgeoa", "video/webm", "video/webm;", "video/webm; foo=\"bar\"", "video/webm; codecs=\"vp9\"; foo=\"bar\"", "video/webm; codecs=\"vp9, opus\"", "video/webm; codecs=\"\""] {
            assert!(!is_valid_content_type(mime, true), "{mime}");
        }
        assert!(!is_valid_content_type("audio/mpeg;", false));
        for mime in ["video/VP9", "video/VP9; profile-level=\"0\"", "video/H264; level-asymmetry-allowed=1;packetization-mode=1", "video/webm; codecs=\"vp9\""] {
            assert!(is_valid_rtp_content_type(mime, true), "{mime}");
        }
        for mime in ["video/VP9\"", "video/webm; foo=\"bar\"", "audio/opus", "application/ogg; codecs=vorbis", "fgeoa"] {
            assert!(!is_valid_rtp_content_type(mime, true), "{mime}");
        }
    }

    #[test]
    fn decoding_info_weighs_size_and_colour() {
        let support = every_codec();
        let video = |content_type: &str, size, gamut: Option<&str>, transfer: Option<&str>| VideoConfig {
            content_type: content_type.into(), size, hdr_metadata: None, gamut: gamut.map(Into::into), transfer: transfer.map(Into::into),
        };
        let ok = |v: VideoConfig| decoding_info(true, Some(&v), None, &support).0;
        let avc = "video/mp4; codecs=\"avc1.640033\"";
        for size in [(4096, 2160), (2160, 4096), (2160, 2160)] { assert!(ok(video(avc, size, None, None)), "{size:?}"); }
        for size in [(4097, 2160), (2161, 4096), (4096, 4096)] { assert!(!ok(video(avc, size, None, None)), "{size:?}"); }
        let hdr = "video/webm; codecs=\"vp09.02.10.10.00.09.16.09.00\"";
        assert!(ok(video(hdr, (800, 600), Some("rec2020"), Some("pq"))));
        assert!(!ok(video(hdr, (800, 600), Some("srgb"), Some("pq"))));
        assert!(!ok(video(hdr, (800, 600), Some("rec2020"), Some("hlg"))));
        assert!(!ok(video("video/webm; codecs=\"vp09.00.10.08\"", (800, 600), Some("rec2020"), Some("pq"))));
        let unspecified = "video/webm; codecs=\"vp09.00.10.08.01.02.02.02.00\"";
        assert!(ok(video(unspecified, (800, 600), Some("srgb"), Some("srgb"))));
        assert!(!ok(video(unspecified, (800, 600), Some("p3"), None)) && !ok(video(unspecified, (800, 600), None, Some("pq"))));
        assert!(ok(video("video/webm; codecs=\"vp9\"", (800, 600), Some("srgb"), Some("srgb"))));
        assert!(ok(video(avc, (800, 600), Some("rec2020"), Some("pq"))), "H.264 strings state no colour");
        assert!(!ok(VideoConfig { hdr_metadata: Some("smpteSt2094-40".into()), ..video(hdr, (800, 600), None, None) }));
        assert!(!ok(video("video/mp4; codecs=\"avc1\"", (800, 600), None, None)));
        assert!(!ok(video("video/webm; codecs=\"opus\"", (800, 600), None, None)));
        assert_eq!(decoding_info(false, None, Some("audio/ogg; codecs=\"opus\""), &support), (true, true, true));
        assert!(!decoding_info(true, None, Some("audio/ogg; codecs=\"opus\""), &support).0);
    }

    #[test]
    fn opus_beyond_stereo_is_told_from_what_plays() {
        let (opus, aac) = ("audio/webm; codecs=\"opus\"", "audio/mp4; codecs=\"mp4a.40.2\"");
        let rtp = ["audio/opus", "Audio/Opus; useinbandfec=1", "audio/opus; codecs=\"opus\""];
        for channels in ["6", "5.1", "2.1", " 8 ", "4294967295.1"] {
            for opus in rtp.into_iter().chain([opus]) { assert!(beyond_stereo_opus(opus, channels), "{opus} {channels}"); }
            assert!(!beyond_stereo_opus(aac, channels), "{channels}");
        }
        for channels in ["1", "2", "2.0", "", "stereo"] {
            for opus in rtp.into_iter().chain([opus]) { assert!(!beyond_stereo_opus(opus, channels), "{opus} {channels}"); }
        }
    }
}
