//! Sequence metadata needed to initialize a packet decoder from raw VP9 or
//! AV1, including streams without a container-level codec configuration.

#![forbid(unsafe_code)]

use crate::sps::Bits;
use crate::VideoColor;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub ten_bit: bool,
    pub color: VideoColor,
    /// ISO BMFF vpcC (including FullBox header) or av1C payload.
    pub config: Vec<u8>,
}

/// VP9 uncompressed_header(), for a profile 0 or 2 key frame.
pub(crate) fn vp9(packet: &[u8]) -> Option<VideoFormat> {
    let mut b = Bits::bytes(packet)?;
    if b.read(2)? != 2 { return None; }
    let profile = b.read(1)? | b.read(1)? << 1;
    if profile & 1 != 0 || b.flag()? || b.flag()? { return None; }
    b.skip(2)?; // show_frame, error_resilient_mode
    if b.read(24)? != 0x498342 { return None; }
    let ten_bit = profile == 2;
    if ten_bit && b.flag()? { return None; } // twelve-bit
    let (primaries, transfer, matrix) = match b.read(3)? {
        0 => (2, 2, 2),
        1 => (5, 6, 5),
        2 => (1, 1, 1),
        3 => (6, 6, 6),
        4 => (7, 7, 7),
        5 => (9, 14, 9),
        _ => return None,
    };
    let full = b.flag()?;
    let width = b.read(16)? + 1;
    let height = b.read(16)? + 1;
    let depth = if ten_bit { 10 } else { 8 };
    // VP9 carries no level in the bitstream. Zero denotes an undefined level.
    let config = vec![1, 0, 0, 0, profile as u8, 0, depth << 4 | 2 | u8::from(full),
        primaries, transfer, matrix, 0, 0];
    Some(VideoFormat {
        width, height, ten_bit, config,
        color: VideoColor::from_h273(primaries.into(), transfer.into(), matrix.into(), full, width, height),
    })
}

/// The first sequence header in a low-overhead AV1 temporal unit. OBU sizes
/// use at most eight LEB128 bytes. A size-less OBU must be the last one.
fn sequence_header(mut packet: &[u8]) -> Option<(&[u8], &[u8])> {
    while let Some(&first) = packet.first() {
        if first & 0x81 != 0 { return None; }
        let kind = (first >> 3) & 15;
        if matches!(kind, 3 | 6) { return None; } // frame header or frame
        let mut start = 1 + usize::from(first & 4 != 0);
        let len = if first & 2 != 0 {
            let mut size = 0u64;
            for shift in (0..56).step_by(7) {
                let byte = *packet.get(start)?;
                start += 1;
                size |= ((byte & 127) as u64) << shift;
                if byte & 128 == 0 { break; }
                if shift == 49 { return None; }
            }
            usize::try_from(size).ok()?
        } else {
            packet.len().checked_sub(start)?
        };
        let obu = packet.get(..start.checked_add(len)?)?;
        if kind == 1 { return Some((obu, &obu[start..])); }
        packet = &packet[obu.len()..];
    }
    None
}

/// AV1 sequence_header_obu() through color_config(). Only Main 4:2:0
/// pictures are representable by the two biplanar output formats.
pub(crate) fn av1(packet: &[u8]) -> Option<VideoFormat> {
    let (obu, header) = sequence_header(packet)?;
    let mut b = Bits::bytes(header)?;
    if b.read(3)? != 0 { return None; }
    b.skip(1)?; // still_picture
    let reduced = b.flag()?;
    let mut level = 0;
    let mut tier = 0;
    if reduced {
        level = b.read(5)?;
    } else {
        let mut delay_bits = None;
        if b.flag()? {
            b.skip(64)?; // timing_info
            if b.flag()? { b.ue()?; }
            if b.flag()? {
                delay_bits = Some(b.read(5)? as usize + 1);
                b.skip(32 + 5 + 5)?;
            }
        }
        let initial_delay = b.flag()?;
        let last = b.read(5)?;
        for i in 0..=last {
            b.skip(12)?; // operating_point_idc
            let l = b.read(5)?;
            let t = if l > 7 { b.read(1)? } else { 0 };
            if i == 0 { (level, tier) = (l, t); }
            if let Some(bits) = delay_bits {
                if b.flag()? { b.skip(2 * bits + 1)?; }
            }
            if initial_delay && b.flag()? { b.skip(4)?; }
        }
    }
    let w_bits = b.read(4)? as usize + 1;
    let h_bits = b.read(4)? as usize + 1;
    let width = b.read(w_bits)? + 1;
    let height = b.read(h_bits)? + 1;
    if !reduced && b.flag()? { b.skip(7)?; } // frame IDs
    b.skip(3)?; // superblock size, filter intra, intra edge
    if !reduced {
        b.skip(4)?; // interintra, masked compound, warped motion, dual filter
        let order_hint = b.flag()?;
        if order_hint { b.skip(2)?; }
        let screen_tools = b.flag()? || b.flag()?;
        if screen_tools && !b.flag()? { b.skip(1)?; }
        if order_hint { b.skip(3)?; }
    }
    b.skip(3)?; // superres, cdef, restoration
    let ten_bit = b.flag()?;
    if b.flag()? { return None; } // monochrome
    let (p, t, m) = if b.flag()? { (b.read(8)?, b.read(8)?, b.read(8)?) } else { (2, 2, 2) };
    if (p, t, m) == (1, 13, 0) { return None; } // RGB
    let full = b.flag()?;
    let position = b.read(2)?;
    b.skip(2)?; // separate_uv_delta_q, film_grain_params_present
    let flags = (tier << 7) | (u32::from(ten_bit) << 6) | 0x0c | position;
    let mut config = vec![0x81, level as u8, flags as u8, 0];
    config.extend_from_slice(obu);
    Some(VideoFormat { width, height, ten_bit, config, color: VideoColor::from_h273(p, t, m, full, width, height) })
}

// Main 10 hardware probes. Limited-range 320x240 white/black halves made
// with GStreamer videotestsrc pattern=black, videobox left=-160 fill=white,
// vp9enc / x265enc (I420_10LE, SEI removed) or nvav1enc (P010, BT.2100 PQ).
pub(crate) const VP9_10: &[u8] = &[
    146, 73, 131, 66, 16, 9, 248, 7, 123, 0, 28, 18, 14, 12, 41, 0, 0, 56, 97, 246,
    58, 246, 128, 0, 0, 104, 246, 156, 20, 106, 48, 21, 47, 228, 95, 242, 234, 121, 186, 133,
    159, 122, 31, 252, 124, 156, 237, 163, 117, 56, 212, 112,
];
pub(crate) const HEVC_10: &[u8] = &[
    0, 0, 0, 1, 64, 1, 12, 1, 255, 255, 2, 32, 0, 0, 3, 0, 144, 0, 0, 3,
    0, 0, 3, 0, 63, 149, 152, 9, 0, 0, 0, 1, 66, 1, 1, 2, 32, 0, 0, 3,
    0, 144, 0, 0, 3, 0, 0, 3, 0, 63, 160, 10, 8, 15, 19, 101, 149, 154, 73, 50,
    191, 252, 0, 4, 0, 5, 168, 48, 48, 48, 32, 0, 0, 3, 0, 32, 0, 0, 3, 3,
    193, 0, 0, 0, 1, 68, 1, 193, 114, 180, 34, 64, 0, 0, 0, 1, 40, 1, 175, 31,
    128, 223, 164, 147, 95, 251, 33, 234, 123, 207, 71, 181, 243, 153, 62, 229, 250, 84, 97, 1,
    185, 167, 75, 255, 209, 24, 92, 85, 145, 0, 0, 8, 176, 0, 6, 144, 81, 227, 34, 250,
    165, 33, 0, 0, 3, 0, 5, 91, 43, 252, 200, 116, 0, 1, 38, 169, 64, 6, 11, 206,
    77, 194, 110, 33, 56, 28, 120,
];
pub(crate) const AV1_10: &[u8] = &[
    18, 0, 10, 14, 0, 0, 0, 4, 60, 255, 188, 2, 25, 208, 145, 0, 144, 64, 50, 188,
    1, 16, 1, 5, 129, 0, 130, 8, 32, 64, 0, 64, 8, 1, 32, 24, 32, 108, 17, 163,
    23, 81, 14, 199, 248, 24, 0, 63, 106, 109, 241, 240, 177, 204, 28, 9, 122, 178, 144, 141,
    241, 228, 189, 116, 40, 246, 184, 235, 72, 161, 106, 54, 245, 190, 145, 203, 74, 103, 194, 180,
    24, 120, 212, 50, 28, 251, 188, 65, 67, 222, 147, 231, 85, 210, 84, 217, 189, 90, 244, 245,
    8, 195, 144, 189, 110, 89, 11, 104, 133, 131, 203, 241, 207, 160, 237, 240, 79, 64, 166, 188,
    171, 41, 217, 224, 63, 32, 41, 184, 156, 116, 79, 229, 93, 50, 131, 208, 65, 203, 198, 105,
    213, 12, 13, 201, 116, 121, 69, 12, 183, 138, 72, 88, 168, 209, 245, 167, 240, 194, 168, 75,
    161, 104, 209, 248, 86, 176, 209, 3, 255, 26, 171, 238, 167, 60, 175, 157, 92, 196, 17, 138,
    206, 209, 14, 162, 0, 180, 156, 158, 164, 183, 251, 5, 218, 186, 0, 56, 208, 7, 85, 151,
    42, 101, 148, 194, 15, 161, 66, 241, 160,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StreamVideoCodec, VideoStreamDecoder, VideoRange};

    // 320x240 limited-range white and black halves. Encoded with GStreamer's
    // videotestsrc pattern=black, videobox left=-160 fill=white, vp9enc,
    // av1enc, I420.
    const VP9: &[u8] = &[
        130, 73, 131, 66, 32, 19, 240, 14, 246, 0, 56, 36, 28, 24, 66, 0, 0, 112, 97, 246,
        58, 246, 128, 0, 0, 103, 26, 222, 135, 20, 169, 127, 42, 201, 11, 178, 69, 111, 42, 189,
        30, 186, 237, 240,
    ];
    const AV1: &[u8] = &[
        18, 0, 10, 12, 0, 0, 0, 4, 60, 255, 191, 131, 247, 243, 0, 128, 50, 29, 19, 95,
        88, 1, 0, 0, 0, 100, 218, 94, 170, 15, 191, 255, 255, 249, 42, 192, 92, 7, 14, 24,
        247, 47, 245, 145, 111, 182, 92,
    ];
    #[test]
    fn configuration_matches_the_sequence() {
        for (packet, depth) in [(VP9, 8), (VP9_10, 10)] {
            let f = vp9(packet).unwrap();
            assert_eq!((f.width, f.height, f.ten_bit), (320, 240, depth == 10));
            let vpcc = makepad_mp4_index::parse_vpcc(&f.config).unwrap();
            assert_eq!(vpcc.bit_depth, depth);
            assert_eq!(vpcc.profile, if depth == 10 { 2 } else { 0 });
            assert!(!vpcc.full_range);
            for len in 0..9 { assert!(vp9(&packet[..len]).is_none()); }
        }
        let f = av1(AV1).unwrap();
        assert_eq!((f.width, f.height, f.ten_bit), (320, 240, false));
        let av1c = makepad_mp4_index::parse_av1c(&f.config).unwrap();
        assert_eq!((av1c.profile, av1c.bit_depth), (0, 8));
        assert_eq!(av1c.config_obus, &AV1[2..16]);
        for len in 0..16 { assert!(av1(&AV1[..len]).is_none()); }
        assert!(av1(&[10, 255, 255, 255, 255, 255, 255, 255, 255, 1]).is_none());
        let hdr = av1(AV1_10).unwrap();
        assert_eq!((hdr.width, hdr.height, hdr.ten_bit), (320, 240, true));
        assert_eq!(hdr.color.transfer, crate::VideoTransfer::Pq);
        assert_eq!(hdr.color.matrix, crate::VideoMatrix::Bt2020);
        let hevc = crate::annex_b::split_annex_b(HEVC_10);
        assert!(crate::sps::hevc_ten_bit(hevc[1]));
    }

    #[test]
    fn raw_video_keeps_reference_luma_and_timestamps_or_refuses_to_open() {
        for (codec, packet, high) in [
            (StreamVideoCodec::Vp9, VP9, false), (StreamVideoCodec::Av1, AV1, false),
            (StreamVideoCodec::Vp9, VP9_10, true), (StreamVideoCodec::Hevc, HEVC_10, true),
            (StreamVideoCodec::Av1, AV1_10, true),
        ] {
            let mut decoder = if !VideoStreamDecoder::decodes(codec) {
                assert!(VideoStreamDecoder::new_gpu(codec).is_err());
                assert!(!VideoStreamDecoder::decodes_hardware(codec));
                assert!(!VideoStreamDecoder::decodes_p010(codec));
                eprintln!("{codec:?} unavailable");
                continue;
            } else if high && !VideoStreamDecoder::decodes_p010(codec) {
                continue;
            } else {
                VideoStreamDecoder::new_gpu(codec).expect("advertised decoder")
            };
            let mut frames = decoder.push_packet(packet, 900_000).unwrap();
            decoder.flush_into(&mut frames).unwrap();
            assert_eq!(frames.len(), 1, "{codec:?}");
            let frame = frames.pop().unwrap();
            assert_eq!((frame.width, frame.height, frame.pts_100ns), (320, 240, 900_000));
            assert_eq!(frame.color.range, VideoRange::Limited);
            if codec == StreamVideoCodec::Av1 && high {
                assert_eq!(frame.color.transfer, crate::VideoTransfer::Pq);
                assert_eq!(frame.color.matrix, crate::VideoMatrix::Bt2020);
            }
            let pixels = if let Some(pic) = frame.gpu {
                assert_eq!(pic.p010, high);
                assert!(!pic.full_chroma && pic.handle != 0);
                assert_eq!(pic.read_rgb8().unwrap().len(), 320 * 240 * 3);
                pic.read_nv12().unwrap()
            } else {
                assert!(!high, "a 10-bit GPU request must keep the original P010");
                frame.nv12
            };
            assert_eq!(pixels.len(), 320 * 240 * 3 / 2);
            let error: f64 = pixels[..320 * 240].iter().enumerate().map(|(i, &y)| {
                let reference = if i % 320 < 160 { 235.0 } else { 16.0 };
                (f64::from(y) - reference).powi(2)
            }).sum();
            let psnr = 10.0 * (255.0 * 255.0 * 320.0 * 240.0 / error).log10();
            eprintln!("{codec:?} high={high}, hardware={:?}, luma PSNR {psnr}, {:?}", decoder.hardware(), frame.color);
            assert!(psnr >= 38.0, "{codec:?} luma PSNR {psnr}");
        }
    }
}
