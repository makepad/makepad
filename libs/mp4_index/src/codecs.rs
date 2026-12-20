//! Codec box parsers for YouTube / MSE fMP4 (`avcC`, `vpcC`, `av1C`, `dOps`, `colr`)
//! and DRM / encryption detection (`encv`, `enca`, `sinf`, `schm`, `tenc`).

use crate::mse::MseTrackCodec;
use crate::tracks::aac_setup_entry;
use crate::{
    be_u16, be_u32, child, children, first_sample_entry, full_box, need, parse_hvcc, Mp4Error,
    PcmFormat, VideoCodec,
};

/// ITU-T H.273 colour box (`colr` with `nclx` type).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorBox {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
}

/// Opus audio configuration parsed from an ISOBMFF `dOps` box (RFC 7845 / Opus-in-ISOBMFF).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusTrack {
    pub channels: u8,
    pub pre_skip: u16,
    pub input_sample_rate: u32,
    pub output_gain: i16,
    pub channel_mapping_family: u8,
    pub timescale: u32,
    /// Raw `dOps` payload (for reconstructing `OpusHead` if needed).
    pub dops: Vec<u8>,
}

/// VP9 configuration parsed from a `vpcC` fullbox (version 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vp9Config {
    pub profile: u8,
    pub level: u8,
    pub bit_depth: u8,
    pub chroma_subsampling: u8,
    pub full_range: bool,
    pub colour_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    /// Raw `vpcC` payload (excluding 4-byte fullbox version/flags) for VideoToolbox/HW init.
    pub vpcc_payload: Vec<u8>,
}

/// AV1 configuration parsed from an `av1C` box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Av1Config {
    pub profile: u8,
    pub level: u8,
    pub tier: u8,
    pub bit_depth: u8,
    pub chroma_subsampling_x: bool,
    pub chroma_subsampling_y: bool,
    /// `configOBUs` from `av1C` (typically Sequence Header OBU).
    pub config_obus: Vec<u8>,
    /// Complete raw `av1C` box payload.
    pub av1c_payload: Vec<u8>,
}

/// Full video codec description for MSE fMP4 tracks (`avc1`/`avc3`, `hvc1`/`hev1`, `vp09`, `av01`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MseVideoCodec {
    H264 {
        sps: Vec<Vec<u8>>,
        pps: Vec<Vec<u8>>,
        nal_length_size: u8,
    },
    Hevc {
        vps: Vec<Vec<u8>>,
        sps: Vec<Vec<u8>>,
        pps: Vec<Vec<u8>>,
        sei: Vec<Vec<u8>>,
        nal_length_size: u8,
    },
    Vp9(Vp9Config),
    Av1(Av1Config),
    Other(String),
}

impl MseVideoCodec {
    /// Annex-B parameter sets for H.264 / HEVC; empty for VP9 / AV1 / Other.
    pub fn parameter_sets_annex_b(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let groups: &[&[Vec<u8>]] = match self {
            MseVideoCodec::H264 { sps, pps, .. } => &[sps, pps],
            MseVideoCodec::Hevc {
                vps, sps, pps, sei, ..
            } => &[vps, sps, pps, sei],
            MseVideoCodec::Vp9(_) | MseVideoCodec::Av1(_) | MseVideoCodec::Other(_) => &[],
        };
        for group in groups {
            for nal in *group {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(nal);
            }
        }
        out
    }

    pub fn nal_length_size(&self) -> u8 {
        match self {
            MseVideoCodec::H264 { nal_length_size, .. }
            | MseVideoCodec::Hevc { nal_length_size, .. } => *nal_length_size,
            _ => 0,
        }
    }
}

/// Returns true if any child box signals an encrypted sample entry (`sinf`, `schm`, `tenc`).
pub(crate) fn has_encryption_child(kids: &[([u8; 4], &[u8])]) -> bool {
    kids.iter()
        .any(|(k, _)| matches!(k, b"sinf" | b"schm" | b"tenc"))
}

/// Parse an `avcC` configuration record.
/// When `allow_empty_ps` is true (e.g. `avc3` with in-band SPS/PPS), empty SPS/PPS arrays succeed.
pub fn parse_avcc_with(
    avcc: &[u8],
    allow_empty_ps: bool,
) -> Result<(Vec<Vec<u8>>, Vec<Vec<u8>>, u8), Mp4Error> {
    need(avcc, 0, 6, "avcC")?;
    let nal_length_size = (avcc[4] & 0x03) + 1;
    let sps_count = (avcc[5] & 0x1f) as usize;
    let mut pos = 6;
    let mut sps = Vec::new();
    for _ in 0..sps_count {
        need(avcc, pos, 2, "avcC sps length")?;
        let len = be_u16(avcc, pos) as usize;
        pos += 2;
        need(avcc, pos, len, "avcC sps")?;
        sps.push(avcc[pos..pos + len].to_vec());
        pos += len;
    }
    need(avcc, pos, 1, "avcC pps count")?;
    let pps_count = avcc[pos] as usize;
    pos += 1;
    let mut pps = Vec::new();
    for _ in 0..pps_count {
        need(avcc, pos, 2, "avcC pps length")?;
        let len = be_u16(avcc, pos) as usize;
        pos += 2;
        need(avcc, pos, len, "avcC pps")?;
        pps.push(avcc[pos..pos + len].to_vec());
        pos += len;
    }
    if !allow_empty_ps && (sps.is_empty() || pps.is_empty()) {
        return Err(Mp4Error::Malformed("avcC without sps/pps"));
    }
    Ok((sps, pps, nal_length_size))
}

/// Parse a `vpcC` fullbox (VP Codec ISO Media File Format Binding, version 1).
pub fn parse_vpcc(data: &[u8]) -> Result<Vp9Config, Mp4Error> {
    let (version, b) = full_box(data, "vpcC")?;
    if version != 1 {
        return Err(Mp4Error::Malformed("vpcC version"));
    }
    need(b, 0, 8, "vpcC")?;
    let profile = b[0];
    let level = b[1];
    let bit_depth = b[2] >> 4;
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Err(Mp4Error::Malformed("vpcC bit depth"));
    }
    let chroma_subsampling = (b[2] >> 1) & 7;
    let full_range = (b[2] & 1) != 0;
    let colour_primaries = b[3];
    let transfer_characteristics = b[4];
    let matrix_coefficients = b[5];
    let codec_init_len = be_u16(b, 6) as usize;
    need(b, 8, codec_init_len, "vpcC codec init")?;
    Ok(Vp9Config {
        profile,
        level,
        bit_depth,
        chroma_subsampling,
        full_range,
        colour_primaries,
        transfer_characteristics,
        matrix_coefficients,
        vpcc_payload: b.to_vec(),
    })
}

/// Parse an `av1C` box (AV1 Codec ISO Media File Format Binding).
pub fn parse_av1c(data: &[u8]) -> Result<Av1Config, Mp4Error> {
    need(data, 0, 4, "av1C")?;
    if (data[0] & 0x80) == 0 || (data[0] & 0x7f) != 1 {
        return Err(Mp4Error::Malformed("av1C marker/version"));
    }
    let profile = data[1] >> 5;
    let level = data[1] & 0x1f;
    let tier = data[2] >> 7;
    let high_bitdepth = (data[2] >> 6) & 1;
    let twelve_bit = (data[2] >> 5) & 1;
    let bit_depth = if high_bitdepth == 0 {
        8
    } else if twelve_bit == 1 {
        12
    } else {
        10
    };
    let chroma_subsampling_x = (data[2] >> 3) & 1 != 0;
    let chroma_subsampling_y = (data[2] >> 2) & 1 != 0;
    Ok(Av1Config {
        profile,
        level,
        tier,
        bit_depth,
        chroma_subsampling_x,
        chroma_subsampling_y,
        config_obus: data[4..].to_vec(),
        av1c_payload: data.to_vec(),
    })
}

/// Parse a `dOps` box (Encapsulation of Opus in ISO Base Media File Format).
pub fn parse_dops(data: &[u8], timescale: u32) -> Result<OpusTrack, Mp4Error> {
    need(data, 0, 11, "dOps")?;
    if data[0] != 0 {
        return Err(Mp4Error::Malformed("dOps version"));
    }
    let channels = data[1];
    if channels == 0 {
        return Err(Mp4Error::Malformed("dOps channels"));
    }
    let pre_skip = be_u16(data, 2);
    let input_sample_rate = be_u32(data, 4);
    let output_gain = be_u16(data, 8) as i16;
    let channel_mapping_family = data[10];
    if channel_mapping_family != 0 {
        need(data, 11, 2 + usize::from(channels), "dOps channel mapping")?;
    }
    Ok(OpusTrack {
        channels,
        pre_skip,
        input_sample_rate,
        output_gain,
        channel_mapping_family,
        timescale,
        dops: data.to_vec(),
    })
}

/// Parse an `nclx` `colr` box payload.
pub fn parse_colr(data: &[u8]) -> Option<ColorBox> {
    if data.len() >= 11 && &data[0..4] == b"nclx" {
        Some(ColorBox {
            primaries: be_u16(data, 4),
            transfer: be_u16(data, 6),
            matrix: be_u16(data, 8),
            full_range: (data[10] & 0x80) != 0,
        })
    } else {
        None
    }
}

/// Parse a video track's `stsd` payload for MSE (`avc1`, `avc3`, `hvc1`, `hev1`, `vp09`, `av01`).
pub(crate) fn parse_mse_video_entry(
    stsd: &[u8],
    (mut width, mut height): (u32, u32),
) -> Result<(MseVideoCodec, u32, u32, Option<ColorBox>), Mp4Error> {
    let (fourcc, entry) = first_sample_entry(stsd)?;
    if &fourcc == b"encv" {
        return Err(Mp4Error::Encrypted);
    }
    need(entry, 0, 78, "visual sample entry")?;
    if width == 0 || height == 0 {
        width = be_u16(entry, 24) as u32;
        height = be_u16(entry, 26) as u32;
    }
    let ext = children(&entry[78..])?;
    if has_encryption_child(&ext) {
        return Err(Mp4Error::Encrypted);
    }
    let mut color = child(&ext, b"colr").and_then(parse_colr);
    let codec = match &fourcc {
        b"avc1" | b"avc3" => {
            let avcc = child(&ext, b"avcC").ok_or(Mp4Error::Missing("avcC"))?;
            let (sps, pps, nal_length_size) = parse_avcc_with(avcc, &fourcc == b"avc3")?;
            MseVideoCodec::H264 {
                sps,
                pps,
                nal_length_size,
            }
        }
        b"hvc1" | b"hev1" => {
            let hvcc = child(&ext, b"hvcC").ok_or(Mp4Error::Missing("hvcC"))?;
            match parse_hvcc(hvcc)? {
                VideoCodec::Hevc {
                    vps,
                    sps,
                    pps,
                    sei,
                    nal_length_size,
                } => MseVideoCodec::Hevc {
                    vps,
                    sps,
                    pps,
                    sei,
                    nal_length_size,
                },
                _ => return Err(Mp4Error::Malformed("hvcC")),
            }
        }
        b"vp09" => {
            let vpcc = child(&ext, b"vpcC").ok_or(Mp4Error::Missing("vpcC"))?;
            let cfg = parse_vpcc(vpcc)?;
            if color.is_none()
                && (cfg.colour_primaries != 0
                    || cfg.transfer_characteristics != 0
                    || cfg.matrix_coefficients != 0)
            {
                color = Some(ColorBox {
                    primaries: u16::from(cfg.colour_primaries),
                    transfer: u16::from(cfg.transfer_characteristics),
                    matrix: u16::from(cfg.matrix_coefficients),
                    full_range: cfg.full_range,
                });
            }
            MseVideoCodec::Vp9(cfg)
        }
        b"av01" => {
            let av1c = child(&ext, b"av1C").ok_or(Mp4Error::Missing("av1C"))?;
            MseVideoCodec::Av1(parse_av1c(av1c)?)
        }
        _ => MseVideoCodec::Other(String::from_utf8_lossy(&fourcc).into_owned()),
    };
    Ok((codec, width, height, color))
}

/// FLAC in ISOBMFF: the `dfLa` STREAMINFO of a `fLaC` sample entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlacTrack {
    pub sample_rate: u32,
    pub channels: u8,
    /// A native FLAC stream header: any one frame appended to it is a decodable stream.
    pub header: Vec<u8>,
}

/// Parse the payload of a `dfLa` box.
fn parse_dfla(data: &[u8]) -> Result<FlacTrack, Mp4Error> {
    let (version, blocks) = full_box(data, "dfLa")?;
    need(blocks, 0, 38, "dfLa STREAMINFO")?;
    // The first metadata block is always the 34 byte STREAMINFO.
    if version != 0 || blocks[0] & 0x7f != 0 || blocks[1..4] != [0, 0, 34] {
        return Err(Mp4Error::Malformed("dfLa STREAMINFO"));
    }
    let mut info = blocks[4..38].to_vec();
    let packed = be_u32(&info, 10);
    let (sample_rate, channels) = (packed >> 12, ((packed >> 9) & 7) as u8 + 1);
    if sample_rate == 0 {
        return Err(Mp4Error::Malformed("dfLa sample rate"));
    }
    // The total sample count and MD5 describe the whole stream, not the frames appended.
    info[13] &= 0xf0;
    info[14..].fill(0);
    let mut header = Vec::with_capacity(42);
    header.extend_from_slice(b"fLaC\x80\x00\x00\x22");
    header.extend_from_slice(&info);
    Ok(FlacTrack { sample_rate, channels, header })
}

/// Parse an audio track's `stsd` payload for MSE (`mp4a`, `Opus`, `fLaC`, `ipcm`, rejecting `enca`/`sinf`).
pub(crate) fn parse_mse_audio_entry(
    stsd: &[u8],
    timescale: u32,
) -> Result<MseTrackCodec, Mp4Error> {
    let (fourcc, entry) = first_sample_entry(stsd)?;
    if &fourcc == b"enca" {
        return Err(Mp4Error::Encrypted);
    }
    match &fourcc {
        b"mp4a" => match aac_setup_entry(entry, timescale)? {
            Some(aac) => Ok(MseTrackCodec::Aac(aac)),
            None => Ok(MseTrackCodec::Unsupported("mp4a".into())),
        },
        b"Opus" => {
            need(entry, 0, 28, "Opus")?;
            let fixed = match be_u16(entry, 8) {
                0 => 28,
                1 => {
                    need(entry, 0, 44, "Opus v1")?;
                    44
                }
                2 => {
                    need(entry, 0, 64, "Opus v2")?;
                    64
                }
                _ => return Err(Mp4Error::Malformed("Opus sample entry version")),
            };
            let ext = children(entry.get(fixed..).ok_or(Mp4Error::Malformed("Opus"))?)?;
            if has_encryption_child(&ext) {
                return Err(Mp4Error::Encrypted);
            }
            let dops = child(&ext, b"dOps").ok_or(Mp4Error::Missing("dOps"))?;
            Ok(MseTrackCodec::Opus(parse_dops(dops, timescale)?))
        }
        b"fLaC" => {
            need(entry, 0, 28, "fLaC")?;
            let ext = children(&entry[28..])?;
            if has_encryption_child(&ext) {
                return Err(Mp4Error::Encrypted);
            }
            Ok(MseTrackCodec::Flac(parse_dfla(child(&ext, b"dfLa").ok_or(Mp4Error::Missing("dfLa"))?)?))
        }
        b"ipcm" => {
            need(entry, 0, 28, "ipcm")?;
            let channels = be_u16(entry, 16);
            let rate = be_u32(entry, 24) >> 16;
            let ext = children(&entry[28..])?;
            if has_encryption_child(&ext) {
                return Err(Mp4Error::Encrypted);
            }
            let (version, pcm) =
                full_box(child(&ext, b"pcmC").ok_or(Mp4Error::Missing("pcmC"))?, "pcmC")?;
            need(pcm, 0, 2, "pcmC")?;
            let bits = pcm[1];
            if version != 0 || !matches!(bits, 16 | 24 | 32) || channels == 0 || rate == 0 {
                return Err(Mp4Error::Malformed("ipcm format"));
            }
            Ok(MseTrackCodec::Pcm(PcmFormat {
                rate,
                channels,
                bits,
                little_endian: pcm[0] & 1 != 0,
            }))
        }
        _ => {
            if entry.len() >= 28 {
                if let Ok(ext) = children(&entry[28..]) {
                    if has_encryption_child(&ext) {
                        return Err(Mp4Error::Encrypted);
                    }
                }
            }
            Ok(MseTrackCodec::Unsupported(
                String::from_utf8_lossy(&fourcc).into_owned(),
            ))
        }
    }
}
