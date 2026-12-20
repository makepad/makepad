//! H.264 sample format and stream encoder picture reordering limits from an SPS.

use crate::{annex_b, hevc_config};
#[cfg(test)]
use crate::StreamVideoCodec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AvcFormat {
    pub(crate) chroma_format_idc: u8,
    pub(crate) bit_depth_luma_minus8: u8,
    pub(crate) bit_depth_chroma_minus8: u8,
}

pub(crate) fn avc_format(sps_nal: &[u8]) -> Option<AvcFormat> {
    let data = h264_rbsp(sps_nal)?;
    // The format only needs the prefix, even if the rest of the SPS is unavailable.
    let mut b = Bits::bytes(&data)?;
    let (format, _) = h264_format_fields(&mut b)?;
    Some(format)
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReorderLimits {
    /// Maximum pictures reordered. Meaningful only when `signalled` is true.
    pub max_num_reorder: u32,
    /// Maximum decoded pictures buffered (a count, including for HEVC).
    /// Meaningful only when `signalled` is true.
    pub max_dec_buffering: u32,
    pub signalled: bool,
    /// H.264's pic_order_cnt_type.
    pub poc_type: Option<u32>,
}

/// Read one SPS NAL, including its header and excluding its start code.
#[cfg(test)]
pub fn reorder_limits(codec: StreamVideoCodec, sps_nal: &[u8]) -> Option<ReorderLimits> {
    if codec == StreamVideoCodec::H264 {
        let data = h264_rbsp(sps_nal)?;
        return h264(&mut Bits::new(&data)?);
    }
    if sps_nal.first()? & 0x80 != 0 || annex_b::hevc_nal_unit_type(sps_nal) != annex_b::HEVC_NAL_TYPE_SPS
        || sps_nal.get(1)? & 7 == 0 {
        return None;
    }
    let data = hevc_config::rbsp(&sps_nal[2..]);
    hevc(&mut Bits::new(&data)?)
}

pub(crate) struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    end: usize,
}

impl<'a> Bits<'a> {
    pub(crate) fn bytes(data: &'a [u8]) -> Option<Self> {
        Some(Self { data, at: 0, end: data.len().checked_mul(8)? })
    }

    #[cfg(any(test, all(target_vendor = "apple", not(makepad_os))))]
    fn new(data: &'a [u8]) -> Option<Self> {
        // Keep the RBSP stop bit and alignment padding out of the syntax fields.
        let last = data.iter().rposition(|b| *b != 0)?;
        let end = last.checked_mul(8)?.checked_add(7 - data[last].trailing_zeros() as usize)?;
        Some(Self { data, at: 0, end })
    }

    pub(crate) fn skip(&mut self, n: usize) -> Option<()> {
        if n > self.end - self.at {
            return None;
        }
        self.at += n;
        Some(())
    }

    pub(crate) fn flag(&mut self) -> Option<bool> {
        let i = self.at;
        self.skip(1)?;
        Some(self.data[i / 8] & (0x80 >> (i % 8)) != 0)
    }

    pub(crate) fn read(&mut self, n: usize) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | u32::from(self.flag()?);
        }
        Some(v)
    }

    pub(crate) fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        u32::try_from((1u64 << zeros) - 1 + u64::from(self.read(zeros)?)).ok()
    }

    #[cfg(any(test, all(target_vendor = "apple", not(makepad_os))))]
    fn skip_codes(&mut self, count: u32) -> Option<()> {
        for _ in 0..count {
            self.ue()?; // signed and unsigned Exp-Golomb codes occupy the same bits
        }
        Some(())
    }
}

// H.264 7.3.2.1.1. Only scaling lists need the signed values to find their end.
#[cfg(test)]
fn scaling_list(b: &mut Bits<'_>, size: usize) -> Option<()> {
    let mut scale = 8i64;
    for _ in 0..size {
        let code = i64::from(b.ue()?);
        let delta = if code & 1 == 0 { -(code / 2) } else { (code + 1) / 2 };
        scale = (scale + delta).rem_euclid(256);
        if scale == 0 {
            break; // every remaining coefficient inherits the previous scale
        }
    }
    Some(())
}

fn h264_rbsp(nal: &[u8]) -> Option<Vec<u8>> {
    if nal.first()? & 0x80 != 0 || nal[0] & 0x60 == 0 || annex_b::nal_unit_type(nal) != annex_b::NAL_TYPE_SPS {
        return None;
    }
    Some(hevc_config::rbsp(&nal[1..]))
}

fn h264_format_fields(b: &mut Bits<'_>) -> Option<(AvcFormat, bool)> {
    let profile = b.read(8)?;
    b.skip(16)?; // constraint flags, reserved_zero_2bits and level
    if b.ue()? > 31 { return None; } // SPS id
    if !matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        return Some((AvcFormat { chroma_format_idc: 1, bit_depth_luma_minus8: 0, bit_depth_chroma_minus8: 0 }, false));
    }
    let chroma = b.ue()?;
    if chroma > 3 { return None; }
    if chroma == 3 { b.skip(1)?; } // separate_colour_plane_flag
    let luma = b.ue()?;
    let chroma_depth = b.ue()?;
    if luma > 6 || chroma_depth > 6 { return None; }
    Some((AvcFormat { chroma_format_idc: chroma as u8, bit_depth_luma_minus8: luma as u8, bit_depth_chroma_minus8: chroma_depth as u8 }, true))
}

#[cfg(test)]
fn h264(b: &mut Bits<'_>) -> Option<ReorderLimits> {
    let (format, explicit_format) = h264_format_fields(b)?;
    if explicit_format {
        b.skip(1)?; // transform bypass
        if b.flag()? {
            let lists = if format.chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if b.flag()? {
                    scaling_list(b, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    let poc = b.ue()?;
    match poc {
        0 => { b.ue()?; } // log2_max_pic_order_cnt_lsb_minus4
        1 => {
            b.skip(1)?; // delta_pic_order_always_zero_flag
            b.skip_codes(2)?; // non-reference and top-to-bottom offsets
            let cycle = b.ue()?;
            if cycle > 255 {
                return None;
            }
            b.skip_codes(cycle)?;
        }
        2 => {}
        _ => return None,
    }
    b.ue()?; // max_num_ref_frames
    b.skip(1)?; // gaps_in_frame_num_value_allowed_flag
    b.skip_codes(2)?; // width and height in map units
    if !b.flag()? {
        b.skip(1)?; // mb_adaptive_frame_field_flag
    }
    b.skip(1)?; // direct_8x8_inference_flag
    if b.flag()? {
        b.skip_codes(4)?; // crop offsets
    }
    let signalled = b.flag()? && h264_restriction_present(b)?;
    let (max_num_reorder, max_dec_buffering) = if signalled {
        b.skip(1)?; // motion_vectors_over_pic_boundaries_flag
        b.skip_codes(4)?; // two denominators and the horizontal/vertical MV lengths
        (b.ue()?, b.ue()?)
    } else {
        (0, 0)
    };
    (b.at == b.end).then_some(ReorderLimits { max_num_reorder, max_dec_buffering, signalled, poc_type: Some(poc) })
}

// H.264 E.1.1, through bitstream_restriction_flag.
#[cfg(test)]
fn h264_restriction_present(b: &mut Bits<'_>) -> Option<bool> {
    if b.flag()? && b.read(8)? == 255 {
        b.skip(32)?; // extended SAR width and height
    }
    if b.flag()? {
        b.skip(1)?; // overscan_appropriate_flag
    }
    if b.flag()? {
        b.skip(4)?; // video format and range
        if b.flag()? {
            b.skip(24)?; // colour primaries, transfer, matrix
        }
    }
    if b.flag()? {
        b.skip_codes(2)?; // chroma sample locations
    }
    if b.flag()? {
        b.skip(65)?; // num_units_in_tick, time_scale, fixed_frame_rate_flag
    }
    let mut has_hrd = false;
    for _ in 0..2 { // NAL and VCL HRD each have their own presence flag
        if b.flag()? {
            has_hrd = true;
            let cpb_cnt_minus1 = b.ue()?;
            if cpb_cnt_minus1 > 31 {
                return None;
            }
            b.skip(8)?; // bit rate and CPB size scales
            for _ in 0..=cpb_cnt_minus1 {
                b.skip_codes(2)?;
                b.skip(1)?; // cbr_flag
            }
            b.skip(20)?; // delay lengths and time_offset_length
        }
    }
    if has_hrd {
        b.skip(1)?; // low_delay_hrd_flag
    }
    b.skip(1)?; // pic_struct_present_flag
    b.flag()
}

// H.265 7.3.2.2.1. Return the highest layer and both sample depths.
#[cfg(any(test, all(target_vendor = "apple", not(makepad_os))))]
fn hevc_format(b: &mut Bits<'_>) -> Option<(u32, u32, u32)> {
    b.skip(4)?; // VPS id
    let highest = b.read(3)?;
    if highest > 6 {
        return None;
    }
    b.skip(1 + 96)?; // temporal nesting, general profile/tier/level
    if highest > 0 {
        let flags = b.read(16)?; // two bits per sub-layer, then reserved_zero_2bits
        for i in 0..highest {
            let pair = (flags >> (14 - 2 * i)) & 3;
            if pair & 2 != 0 {
                b.skip(88)?; // sub_layer_profile
            }
            if pair & 1 != 0 {
                b.skip(8)?; // sub_layer_level_idc
            }
        }
    }
    b.ue()?; // SPS id
    match b.ue()? {
        0..=2 => {}
        3 => b.skip(1)?, // separate_colour_plane_flag
        _ => return None,
    }
    b.skip_codes(2)?; // picture width and height
    if b.flag()? {
        b.skip_codes(4)?; // conformance window
    }
    Some((highest, b.ue()?.checked_add(8)?, b.ue()?.checked_add(8)?))
}

#[cfg(any(test, all(target_vendor = "apple", not(makepad_os))))]
pub(crate) fn hevc_ten_bit(sps: &[u8]) -> bool {
    let Some(payload) = sps.get(2..) else { return false };
    let data = hevc_config::rbsp(payload);
    matches!(Bits::new(&data).and_then(|mut b| hevc_format(&mut b)), Some((_, 10, 10)))
}

// When only one ordering entry is present it belongs to the highest layer.
#[cfg(test)]
fn hevc(b: &mut Bits<'_>) -> Option<ReorderLimits> {
    let (highest, _, _) = hevc_format(b)?;
    b.ue()?; // POC LSB width
    if b.flag()? {
        for _ in 0..highest {
            b.skip_codes(3)?; // lower layers' buffering, reordering and latency
        }
    }
    let max_dec_buffering = b.ue()?.checked_add(1)?;
    let max_num_reorder = b.ue()?;
    b.ue()?; // sps_max_latency_increase_plus1
    Some(ReorderLimits { max_num_reorder, max_dec_buffering, signalled: true, poc_type: None })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // 16x16 High 10, 4:2:0 with 10-bit components, POC type 2, no VUI.
    pub(crate) const HIGH10_SPS: &[u8] = &[0x67, 110, 0, 30, 0xa6, 0xcb, 0x4f, 0x20];

    #[test]
    fn h264_vulkan_sps_with_and_without_vui() {
        // makepad_hal::h264_bits::tests::params(2560, 1440).parameter_sets(), first NAL.
        // The video crate has no HAL dependency on Apple.
        let sps = [0x67, 0x64, 0x00, 0x33, 0xac, 0x1a, 0xd0, 0x05, 0x00, 0x16,
            0xb4, 0xd4, 0x04, 0x04, 0x04, 0x1b, 0x41, 0x10, 0x8d, 0x40];
        let yuv420 = AvcFormat { chroma_format_idc: 1, bit_depth_luma_minus8: 0, bit_depth_chroma_minus8: 0 };
        assert_eq!(avc_format(&sps), Some(yuv420), "High explicitly signals its format");
        let prefix = [0x67, 0x64, 0x03, 0x33, 0xac]; // reserved bits set, cut after the bit depths
        assert_eq!(avc_format(&prefix), Some(yuv420), "the format is complete before the rest of the SPS");
        assert_eq!(reorder_limits(StreamVideoCodec::H264, &prefix), None, "reorder limits need the whole SPS");
        let baseline = [0x67, 66, 0, 30, 0xda, 0x79]; // 16x16, POC type 2, no VUI
        assert_eq!(avc_format(&baseline), Some(yuv420), "Baseline uses the default format");
        assert_eq!(avc_format(HIGH10_SPS), Some(AvcFormat {
            chroma_format_idc: 1, bit_depth_luma_minus8: 2, bit_depth_chroma_minus8: 2,
        }));
        assert_eq!(avc_format(&HIGH10_SPS[..5]), None, "truncated depth fields");
        assert_eq!(reorder_limits(StreamVideoCodec::H264, &sps), Some(ReorderLimits {
            max_num_reorder: 0, max_dec_buffering: 1, signalled: true, poc_type: Some(2),
        }));

        // Same prefix through frame_cropping_flag. Finish with no VUI, then with
        // a VUI containing no bitstream_restriction; both end in rbsp_trailing_bits.
        for suffix in [&[0xb2][..], &[0xb4, 0x01]] {
            let nal = [&sps[..10], suffix].concat();
            let limits = reorder_limits(StreamVideoCodec::H264, &nal).expect("SPS without limits");
            assert!(!limits.signalled);
            assert_eq!(limits.poc_type, Some(2));
        }
    }

    #[test]
    fn hevc_fixture_with_emulation_prevention() {
        // SPS_NAL from hevc_config's x265 fixture, with escape bytes in profile_tier_level.
        let sps = [0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x3c, 0xa0, 0x08, 0x08,
            0x06, 0x01, 0xe5, 0x96, 0x56, 0x69, 0x24, 0xca, 0xe0, 0x10, 0x00,
            0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x80];
        assert!(!hevc_ten_bit(&sps));
        assert_eq!(reorder_limits(StreamVideoCodec::Hevc, &sps), Some(ReorderLimits {
            max_num_reorder: 0, max_dec_buffering: 5, signalled: true, poc_type: None,
        }));
    }

    #[test]
    fn h264_limits_after_scaling_lists_poc_cycle_and_both_hrds() {
        // 4:4:4, separate colour planes, 4x4 and 8x8 lists (one ends with delta_scale=-8).
        // POC type 1 with two cycle offsets, field coding and cropping. The VUI includes
        // extended SAR, overscan, colour, chroma location, timing and two CPBs in each HRD.
        let sps = [0x67, 0xf4, 0x00, 0x1e, 0x93, 0xbf, 0xff, 0xf0, 0x42, 0x21, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xa3, 0x4c, 0xa8, 0x81, 0x45,
            0x7e, 0xff, 0xf0, 0x00, 0x10, 0x00, 0x1f, 0x50, 0x10, 0x10, 0x1b, 0x70,
            0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xcd, 0x00, 0x7e,
            0x00, 0x00, 0x14, 0x01, 0xf8, 0x00, 0x00, 0x5b, 0x41, 0x10, 0x8b, 0x2c];
        assert_eq!(avc_format(&sps), Some(AvcFormat {
            chroma_format_idc: 3, bit_depth_luma_minus8: 0, bit_depth_chroma_minus8: 0,
        }), "4:4:4 with separate colour planes");
        assert_eq!(reorder_limits(StreamVideoCodec::H264, &sps), Some(ReorderLimits {
            max_num_reorder: 2, max_dec_buffering: 4, signalled: true, poc_type: Some(1),
        }));
        assert_eq!(reorder_limits(StreamVideoCodec::H264, &sps[..sps.len() - 1]), None);
        assert_eq!(reorder_limits(StreamVideoCodec::Hevc, &sps), None);
    }

    #[test]
    fn hevc_reads_highest_layer_in_both_ordering_modes() {
        let profile = [0x01, 0x60, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0];
        let mut prefix = vec![0x42, 1, 5]; // highest layer 2
        prefix.extend(profile);
        prefix.extend([60, 0xd0, 0]); // level 60, sub-layer 0 profile + level, sub-layer 1 level only
        prefix.extend(profile);
        prefix.extend([60, 60]);
        // 4:4:4 with conformance window. The lower layers, when present, allow 0 and 1
        // reordered pictures. The highest always has buffering_minus1=4, reorder=3, latency=0.
        for fields in [&[0x90, 0x11, 0x08, 0xff, 0xd6, 0xd4, 0xa4, 0xc0][..],
                       &[0x90, 0x11, 0x08, 0xff, 0x8a, 0x4c]] {
            let sps = [prefix.as_slice(), fields].concat();
            assert_eq!(reorder_limits(StreamVideoCodec::Hevc, &sps), Some(ReorderLimits {
                max_num_reorder: 3, max_dec_buffering: 5, signalled: true, poc_type: None,
            }));
        }
    }

    #[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os))))]
    pub(crate) fn assert_live_encoder_limits(codec: StreamVideoCodec) {
        use crate::{VideoStreamEncoder, VideoStreamEncoderOptions};
        let options = VideoStreamEncoderOptions {
            codec, width: 320, height: 240, keyint: 0, low_latency: true, ..Default::default()
        };
        let mut encoder = VideoStreamEncoder::new(options).expect("open live encoder");
        encoder.set_max_qp(26);
        let mut frame = vec![128; crate::nv12::nv12_frame_size(options.width, options.height)];
        let mut first_key = None;
        for i in 0..3 {
            frame[0] = 64 + i;
            let pts = i64::from(i) * 10_000_000 / i64::from(options.fps);
            let packets = encoder.push_frame_nv12(&frame, pts).expect("encode picture");
            if first_key.is_none() {
                first_key = packets.into_iter().find(|p| p.is_key);
            }
        }
        let key = first_key.expect("first key picture");
        let sps = annex_b::split_annex_b(&key.data).into_iter().find(|n| match codec {
            StreamVideoCodec::H264 => annex_b::nal_unit_type(n) == annex_b::NAL_TYPE_SPS,
            StreamVideoCodec::Hevc => annex_b::hevc_nal_unit_type(n) == annex_b::HEVC_NAL_TYPE_SPS,
            StreamVideoCodec::Vp9 | StreamVideoCodec::Av1 => false,
        }).expect("SPS in first key picture");
        let limits = reorder_limits(codec, sps).expect("read first key picture's SPS");
        eprintln!("{}: {limits:?}, SPS {sps:02x?}", encoder.description());
        assert!(limits.signalled && limits.max_num_reorder == 0, "{codec:?}: {limits:?}, SPS {sps:02x?}");
    }
}
