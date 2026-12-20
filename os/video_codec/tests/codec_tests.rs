#![forbid(unsafe_code)]

//! `makepad-os-video-codec`: bitstream helpers, H.264 header parsers, VP9/AV1 decoders, hostile
//! input and the hardware register and ABI seams.

use makepad_os_video_codec::bitstream::{
    escape_epb, parse_annex_b_nals, strip_epb, BitReader, BitWriter, NalUnitType,
};
use makepad_os_video_codec::h264::slice::{peek_slice_pps_id, MmcoOp, SliceHeader, SliceType};
use makepad_os_video_codec::h264::sps_pps::{Pps, Sps};
use makepad_os_video_codec::rk3399_vpu::{
    RgaBlitDesc, RgaDstFormat, RgaRotation, RkvdecH264Params, RkvdecH264Regs, RkvdecVp9Params,
    RkvdecVp9Regs, VdpuH264Regs, VepuH264EncRegs, RKVDEC_MODE_H264, RKVDEC_MODE_VP9,
    RKVDEC_REG_DECOUT_BASE, RKVDEC_REG_STRM_RLC_BASE, RKVDEC_REG_SYSCTRL,
};
use makepad_os_video_codec::vp9_av1::av1::{
    encode_av1_keyframe_dc, parse_av1_obus, Av1Decoder, Av1FrameHeader, Av1SequenceHeader, ObuType,
};
use makepad_os_video_codec::vp9_av1::vp9::{
    encode_vp9_keyframe_dc, pack_vp9_superframe, parse_vp9_superframe, Vp9Decoder,
};
use makepad_os_video_codec::{
    CodecError, ColorMatrix, HwBackendKind, HwEncodeCaps, HwPixelFormat, SwVideoDecoder,
    VideoCodecId, MAX_FRAME_ALLOC_BYTES,
};

#[test]
fn bitstream_annex_b_epb_and_expgolomb_roundtrip() {
    // 1. 3-byte & 4-byte Annex-B start codes + EPB unescape/re-escape byte-identity.
    let rbsp_samples: &[&[u8]] = &[
        &[0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x03, 0xAA],
        &[0x42, 0xC0, 0x1E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xFF],
    ];
    for &orig in rbsp_samples {
        let mut escaped = Vec::new();
        escape_epb(orig, &mut escaped);
        // Verify no raw start code sequence exists inside escaped bytes.
        assert!(!escaped.windows(3).any(|w| w == [0, 0, 0] || w == [0, 0, 1]));
        let unescaped = strip_epb(&escaped);
        assert_eq!(unescaped, orig, "EPB strip(escape(x)) must be byte-identical");
    }

    let mut annex_b = Vec::new();
    // 3-byte start code NAL 1 (SPS)
    annex_b.extend_from_slice(&[0x00, 0x00, 0x01, 0x67]);
    escape_epb(rbsp_samples[0], &mut annex_b);
    // 4-byte start code NAL 2 (PPS)
    annex_b.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x68]);
    escape_epb(rbsp_samples[1], &mut annex_b);
    let nals = parse_annex_b_nals(&annex_b);
    assert_eq!(nals.len(), 2);
    assert_eq!(nals[0].nal_type, NalUnitType::Sps);
    assert_eq!(nals[0].nal_ref_idc, 3);
    assert_eq!(nals[0].rbsp, rbsp_samples[0]);
    assert_eq!(nals[1].nal_type, NalUnitType::Pps);
    assert_eq!(nals[1].rbsp, rbsp_samples[1]);

    // 2. ue(v) round-trip across 0..=65535 and se(v) across -32768..=32767.
    let mut bw_u = BitWriter::new();
    for v in 0u32..=65535 {
        bw_u.write_ue(v);
    }
    bw_u.write_rbsp_trailing_bits();
    let bytes_u = bw_u.into_bytes();
    let mut br_u = BitReader::new(&bytes_u);
    for v in 0u32..=65535 {
        assert_eq!(br_u.read_ue().expect("read_ue"), v);
    }

    let mut bw_s = BitWriter::new();
    for v in -32768i32..=32767 {
        bw_s.write_se(v);
    }
    bw_s.write_rbsp_trailing_bits();
    let bytes_s = bw_s.into_bytes();
    let mut br_s = BitReader::new(&bytes_s);
    for v in -32768i32..=32767 {
        assert_eq!(br_s.read_se().expect("read_se"), v);
    }

    // 3. 32 leading zero bits must reject cleanly with Err(InvalidSyntax).
    let overflow = [0u8, 0, 0, 0, 0x80];
    let mut br_ov = BitReader::new(&overflow);
    assert!(matches!(br_ov.read_ue(), Err(CodecError::InvalidSyntax(_))));
}

fn build_main_sps_pps_cabac(mb_w: usize, mb_h: usize, poc_type: u32, max_ref: u32, max_reorder: u32, cabac: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut sps = BitWriter::new();
    sps.write_bits(77, 8); // Main profile
    sps.write_bits(0x40, 8); // constraint_set1
    sps.write_bits(31, 8); // level 3.1
    sps.write_ue(0); // sps_id
    sps.write_ue(0); // log2_max_frame_num_minus4 = 0 (4 bits)
    sps.write_ue(poc_type);
    if poc_type == 0 {
        sps.write_ue(0); // log2_max_poc_lsb_minus4 = 0 (4 bits, max 16)
    }
    sps.write_ue(max_ref);
    sps.write_bit(0); // gaps
    sps.write_ue((mb_w - 1) as u32);
    sps.write_ue((mb_h - 1) as u32);
    sps.write_bit(1); // frame_mbs_only
    sps.write_bit(1); // direct_8x8_inference
    sps.write_bit(0); // cropping
    sps.write_bit(1); // vui present
    sps.write_bit(0); // aspect
    sps.write_bit(0); // overscan
    sps.write_bit(0); // video_signal
    sps.write_bit(0); // chroma_loc
    sps.write_bit(0); // timing
    sps.write_bit(0); // nal_hrd
    sps.write_bit(0); // vcl_hrd
    sps.write_bit(0); // pic_struct
    sps.write_bit(1); // bitstream_restriction
    sps.write_bit(1);
    sps.write_ue(0);
    sps.write_ue(0);
    sps.write_ue(10);
    sps.write_ue(10);
    sps.write_ue(max_reorder);
    sps.write_ue(max_ref.max(max_reorder));
    sps.write_rbsp_trailing_bits();
    sps.finish_annex_b_nal(3, 7, &mut out);

    let mut pps = BitWriter::new();
    pps.write_ue(0); // pps_id
    pps.write_ue(0); // sps_id
    pps.write_bool(cabac);
    pps.write_bit(0); // bottom_field
    pps.write_ue(0); // slice groups
    pps.write_ue(0); // num_ref_l0_default_minus1
    pps.write_ue(0); // num_ref_l1_default_minus1
    pps.write_bit(0); // weighted_pred
    pps.write_bits(0, 2); // weighted_bipred
    pps.write_se(0); // pic_init_qp = 26
    pps.write_se(0);
    pps.write_se(0);
    pps.write_bit(1); // deblocking_filter_control_present
    pps.write_bit(0);
    pps.write_bit(0);
    pps.write_rbsp_trailing_bits();
    pps.finish_annex_b_nal(3, 8, &mut out);
    out
}

/// One H.264 slice NAL, header only: `slice_type` 5 = P, 6 = B, 7 = I; `mmco_unmark_diff`
/// adds an `UnmarkShortTerm` operation to a reference picture's marking.
fn h264_slice_nal(
    nal_ref_idc: u8,
    nal_type: u8,
    slice_type: u32,
    frame_num: u32,
    poc_lsb: u32,
    mmco_unmark_diff: Option<u32>,
) -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.write_ue(0); // first_mb_in_slice
    bw.write_ue(slice_type);
    bw.write_ue(0); // pps_id
    bw.write_bits(frame_num, 4);
    if nal_type == 5 {
        bw.write_ue(0); // idr_pic_id
    }
    bw.write_bits(poc_lsb, 4); // pic_order_cnt_lsb
    if slice_type == 6 {
        bw.write_bit(1); // direct_spatial_mv_pred_flag (B slice)
    }
    if slice_type != 7 {
        bw.write_bit(0); // num_ref_idx_active_override_flag
        bw.write_bit(0); // ref_pic_list_mod_l0
        if slice_type == 6 {
            bw.write_bit(0); // ref_pic_list_mod_l1
        }
    }
    if nal_ref_idc != 0 {
        if nal_type == 5 {
            bw.write_bit(0); // no_output_of_prior_pics
            bw.write_bit(0); // long_term_reference_flag
        } else if let Some(diff_m1) = mmco_unmark_diff {
            bw.write_bit(1); // adaptive_ref_pic_marking_mode_flag = 1
            bw.write_ue(1); // MMCO op 1: UnmarkShortTerm
            bw.write_ue(diff_m1);
            bw.write_ue(0); // end MMCO
        } else {
            bw.write_bit(0);
        }
    }
    bw.write_se(0); // slice_qp_delta
    bw.write_ue(1); // disable_deblocking_filter_idc = 1
    bw.write_rbsp_trailing_bits();
    let mut out = Vec::new();
    bw.finish_annex_b_nal(nal_ref_idc, nal_type, &mut out);
    out
}

/// Parses an H.264 access unit's parameter sets and slice headers the way a hardware decode job
/// is built: each slice against the SPS and PPS seen before it.
fn parse_h264_headers(au: &[u8], sps: &mut Option<Sps>, pps: &mut Option<Pps>, out: &mut Vec<SliceHeader>) {
    for nal in parse_annex_b_nals(au) {
        match nal.nal_type {
            NalUnitType::Sps => *sps = Sps::parse(&nal.rbsp).ok(),
            NalUnitType::Pps => *pps = Pps::parse(&nal.rbsp).ok(),
            NalUnitType::IdrSlice | NalUnitType::NonIdrSlice => {
                let (Some(sps), Some(pps)) = (sps.as_ref(), pps.as_ref()) else { continue };
                if peek_slice_pps_id(&nal.rbsp) != Ok(pps.pps_id) {
                    continue;
                }
                let mut br = BitReader::new(&nal.rbsp);
                if let Ok(header) = SliceHeader::parse(&mut br, nal.nal_ref_idc, nal.nal_type, sps, pps) {
                    out.push(header);
                }
            }
            _ => {}
        }
    }
}

#[test]
fn h264_slice_headers_carry_poc_reference_lists_and_mmco() {
    // An I-P-B-B-P stream with POC 0, 6, 2, 4, 8 whose last P unmarks frame_num 0 (MMCO 1).
    let mut idr = build_main_sps_pps_cabac(1, 1, 0, 2, 2, false);
    idr.extend_from_slice(&h264_slice_nal(3, 5, 7, 0, 0, None));
    let stream = [
        idr,
        h264_slice_nal(3, 1, 5, 1, 6, None),
        h264_slice_nal(0, 1, 6, 2, 2, None),
        h264_slice_nal(0, 1, 6, 2, 4, None),
        h264_slice_nal(3, 1, 5, 2, 8, Some(1)),
    ];
    let (mut sps, mut pps, mut headers) = (None, None, Vec::new());
    for au in &stream {
        parse_h264_headers(au, &mut sps, &mut pps, &mut headers);
    }
    let sps = sps.expect("SPS");
    assert_eq!((sps.max_num_ref_frames, sps.max_num_reorder_frames), (2, 2));
    assert!(!pps.expect("PPS").entropy_coding_cabac);
    let seen: Vec<_> = headers.iter().map(|h| (h.slice_type, h.frame_num, h.pic_order_cnt_lsb)).collect();
    assert_eq!(seen, [
        (SliceType::I, 0, 0), (SliceType::P, 1, 6), (SliceType::B, 2, 2), (SliceType::B, 2, 4), (SliceType::P, 2, 8),
    ]);
    assert_eq!(headers[0].idr_pic_id, Some(0));
    assert!(headers[2].direct_spatial_mv_pred && headers[3].direct_spatial_mv_pred);
    assert!(headers.iter().all(|h| h.disable_deblocking_idc == 1 && h.slice_qp == 26));
    assert!(headers[..4].iter().all(|h| h.adaptive_ref_marking.is_empty()));
    assert_eq!(headers[4].adaptive_ref_marking, [MmcoOp::UnmarkShortTerm(1)]);
}

#[test]
fn vp9_superframe_header_and_keyframe_nv12_decode() {
    // 1. Valid Profile 0 64x64 VP9 keyframe decodes to exact NV12 dims & DC values.
    let kf1 = encode_vp9_keyframe_dc(64, 64, 180, 96, 160);
    let kf2 = encode_vp9_keyframe_dc(64, 64, 72, 144, 112);

    let mut dec = Vp9Decoder::new();
    let mut out = Vec::new();
    dec.decode_packet(&kf1, 1000, &mut Vec::new, &mut out)
        .expect("decode VP9 Profile 0 keyframe");
    assert_eq!(out.len(), 1);
    assert_eq!((out[0].width, out[0].height), (64, 64));
    assert_eq!(out[0].data.len(), 64 * 64 * 3 / 2);
    assert!(out[0].data[..4096].iter().all(|&y| y == 180));
    for pair in out[0].data[4096..].chunks_exact(2) {
        assert_eq!(pair, &[96, 160]);
    }

    // 2. Superframe index splits 2 subframes cleanly and decodes both.
    let sf = pack_vp9_superframe(&[&kf1, &kf2]).expect("pack superframe");
    let parts = parse_vp9_superframe(&sf).expect("parse superframe");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0], kf1.as_slice());
    assert_eq!(parts[1], kf2.as_slice());
    out.clear();
    dec.decode_packet(&sf, 2000, &mut Vec::new, &mut out)
        .expect("decode superframe");
    assert_eq!(out.len(), 2);
    assert!(out[1].data[..4096].iter().all(|&y| y == 72));

    // 3. Profile 2 (frame_marker=0b10, profile_low=0, profile_high=1 -> byte 0x90) returns UnsupportedFeature.
    let profile2_pkt = [0x90u8, 0x00, 0x00, 0x00];
    let err = dec
        .decode_packet(&profile2_pkt, 3000, &mut Vec::new, &mut out)
        .expect_err("Profile 2 must return UnsupportedFeature");
    assert!(matches!(err, CodecError::UnsupportedFeature(_)));
}

#[test]
fn av1_obu_seq_frame_header_and_keyframe_seam() {
    let pkt = encode_av1_keyframe_dc(64, 64, 164, 112, 144);
    let obus = parse_av1_obus(&pkt).expect("parse_av1_obus");
    assert_eq!(obus.len(), 3);
    assert_eq!(obus[0].obu_type, ObuType::TemporalDelimiter);
    assert_eq!(obus[1].obu_type, ObuType::SequenceHeader);
    assert_eq!(obus[2].obu_type, ObuType::Frame);

    let seq = Av1SequenceHeader::parse(obus[1].payload).expect("parse SequenceHeader");
    assert_eq!((seq.max_frame_width, seq.max_frame_height), (64, 64));
    assert_eq!(seq.color.bit_depth, 8);
    assert_eq!(seq.color.matrix, ColorMatrix::Bt709);

    let mut fbr = BitReader::new(obus[2].payload);
    let fh = Av1FrameHeader::parse(&mut fbr, &seq, &[None; 8]).expect("parse FrameHeader");
    assert_eq!((fh.width, fh.height), (64, 64));
    assert_eq!((fh.tile_cols, fh.tile_rows), (1, 1));

    let mut dec = Av1Decoder::new();
    let mut out = Vec::new();
    dec.decode_packet(&pkt, 5000, &mut Vec::new, &mut out)
        .expect("decode AV1 64x64 keyframe");
    assert_eq!(out.len(), 1);
    assert_eq!((out[0].width, out[0].height), (64, 64));
    assert!(out[0].data[..4096].iter().all(|&y| y == 164));
    for pair in out[0].data[4096..].chunks_exact(2) {
        assert_eq!(pair, &[112, 144]);
    }

    // Truncated LEB128 size field must return Err(TruncatedBitstream).
    let truncated_leb = [0x12u8, 0x80, 0x80];
    assert_eq!(parse_av1_obus(&truncated_leb), Err(CodecError::TruncatedBitstream));
}

#[test]
fn fuzz_hostile_truncated_and_corrupted_bitstreams_never_panic() {
    // Seed valid H.264 headers and VP9 and AV1 frames so mutations hit deep parser & decode branches too.
    let mut valid_h264 = build_main_sps_pps_cabac(4, 4, 0, 2, 2, false);
    valid_h264.extend_from_slice(&h264_slice_nal(3, 5, 7, 0, 0, None));
    valid_h264.extend_from_slice(&h264_slice_nal(3, 1, 5, 1, 2, Some(0)));
    let valid_vp9 = encode_vp9_keyframe_dc(64, 64, 150, 128, 128);
    let valid_av1 = encode_av1_keyframe_dc(64, 64, 150, 128, 128);

    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next_u64 = || -> u64 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    assert!(SwVideoDecoder::new(VideoCodecId::H264).is_none(), "H.264 decodes on hardware only");
    let mut vp9_dec = SwVideoDecoder::new(VideoCodecId::Vp9).unwrap();
    let mut av1_dec = SwVideoDecoder::new(VideoCodecId::Av1).unwrap();
    let mut out = Vec::new();
    let mut headers = Vec::new();
    let mut seed_headers = Vec::new();
    parse_h264_headers(&valid_h264, &mut None, &mut None, &mut seed_headers);
    assert_eq!(seed_headers.len(), 2, "the H.264 seed parses before it is mutated");

    for iter in 0..1000usize {
        let mode = iter % 6;
        let buf: Vec<u8> = match mode {
            0 => {
                // Truncated/mutated H.264
                let mut b = valid_h264.clone();
                let trunc = (next_u64() as usize) % (b.len() + 1);
                b.truncate(trunc);
                if !b.is_empty() {
                    let flips = (next_u64() as usize % 8) + 1;
                    for _ in 0..flips {
                        let idx = (next_u64() as usize) % b.len();
                        b[idx] ^= next_u64() as u8;
                    }
                }
                b
            }
            1 => {
                let mut b = valid_vp9.clone();
                let trunc = (next_u64() as usize) % (b.len() + 1);
                b.truncate(trunc);
                if !b.is_empty() {
                    let idx = (next_u64() as usize) % b.len();
                    b[idx] ^= next_u64() as u8;
                }
                b
            }
            2 => {
                let mut b = valid_av1.clone();
                let trunc = (next_u64() as usize) % (b.len() + 1);
                b.truncate(trunc);
                if !b.is_empty() {
                    let idx = (next_u64() as usize) % b.len();
                    b[idx] ^= next_u64() as u8;
                }
                b
            }
            _ => {
                let len = (next_u64() as usize) % 4097;
                let mut b = vec![0u8; len];
                for byte in &mut b {
                    *byte = next_u64() as u8;
                }
                b
            }
        };

        headers.clear();
        parse_h264_headers(&buf, &mut None, &mut None, &mut headers);
        out.clear();
        let _ = vp9_dec.decode_packet(&buf, iter as i64, &mut Vec::new, &mut out);
        for f in &out {
            assert!(f.data.len() <= MAX_FRAME_ALLOC_BYTES);
        }
        out.clear();
        let _ = av1_dec.decode_packet(&buf, iter as i64, &mut Vec::new, &mut out);
        for f in &out {
            assert!(f.data.len() <= MAX_FRAME_ALLOC_BYTES);
        }
    }
}

#[test]
fn rk3399_vpu_rkvdec_vdpu_rga_register_pack() {
    // 1. Parse a 1920x1080 SPS/PPS/Slice to feed into RkvdecH264Regs.
    let sps_pps = build_main_sps_pps_cabac(120, 68, 0, 4, 2, true);
    let nals = parse_annex_b_nals(&sps_pps);
    let sps = Sps::parse(&nals[0].rbsp).expect("1080p SPS");
    let pps = Pps::parse(&nals[1].rbsp).expect("1080p PPS");
    let mut sl_bw = BitWriter::new();
    sl_bw.write_ue(0);
    sl_bw.write_ue(7); // I slice
    sl_bw.write_ue(0);
    sl_bw.write_bits(0, 4);
    sl_bw.write_ue(0);
    sl_bw.write_bits(0, 4);
    sl_bw.write_bit(0);
    sl_bw.write_bit(0);
    sl_bw.write_se(0);
    sl_bw.write_ue(0);
    sl_bw.write_se(0);
    sl_bw.write_se(0);
    sl_bw.write_rbsp_trailing_bits();
    let sl_bytes = sl_bw.into_bytes();
    let mut sbr = BitReader::new(&sl_bytes);
    let slice = SliceHeader::parse(&mut sbr, 3, NalUnitType::IdrSlice, &sps, &pps).unwrap();

    let h264_regs = RkvdecH264Regs::build(&RkvdecH264Params {
        sps: &sps,
        pps: &pps,
        slice: &slice,
        bitstream_dma: 0x1000_0000,
        bitstream_len: 8192,
        cabac_table_dma: 0x1010_0000,
        pps_buf_dma: 0x1020_0000,
        rps_buf_dma: 0x1030_0000,
        out_y_dma: 0x2000_0000,
        out_uv_dma: 0x2020_0000,
        ref_dmas: [0; 16],
    })
    .expect("RkvdecH264Regs 1080p");
    assert_eq!(h264_regs.regs[RKVDEC_REG_SYSCTRL] & (3 << 20), RKVDEC_MODE_H264);
    assert_eq!(h264_regs.regs[RKVDEC_REG_STRM_RLC_BASE], 0x1000_0000);
    assert_eq!(h264_regs.regs[RKVDEC_REG_DECOUT_BASE], 0x2000_0000);

    // 2. RkvdecVp9Regs for 1920x1080.
    let vp9_regs = RkvdecVp9Regs::build(&RkvdecVp9Params {
        width: 1920,
        height: 1080,
        profile: 0,
        is_keyframe: true,
        base_q_idx: 40,
        tile_cols_log2: 1,
        tile_rows_log2: 0,
        bitstream_dma: 0x1100_0000,
        bitstream_len: 4096,
        prob_dma: 0x1110_0000,
        segid_dma: 0x1120_0000,
        count_dma: 0x1130_0000,
        out_y_dma: 0x2100_0000,
        out_uv_dma: 0x2120_0000,
        ref_dmas: [0x2200_0000, 0x2300_0000, 0x2400_0000],
    })
    .expect("RkvdecVp9Regs 1080p");
    assert_eq!(vp9_regs.regs[RKVDEC_REG_SYSCTRL] & (3 << 20), RKVDEC_MODE_VP9);
    assert_eq!(vp9_regs.regs[RKVDEC_REG_DECOUT_BASE], 0x2100_0000);

    // 3. VDPU + VEPU + RGA2 descriptor pack for 1920x1080.
    let vdpu = VdpuH264Regs::build(1920, 1080, 0x1200_0000, 4096, 0x2500_0000).expect("VDPU");
    assert_eq!(vdpu.regs[63], 0x2500_0000);
    let vepu = VepuH264EncRegs::build(1920, 1080, 26, true, 0x2600_0000, 0x2620_0000, 0x1300_0000, 65536).expect("VEPU");
    assert_eq!(vepu.regs[5], 0x1300_0000);

    let rga = RgaBlitDesc {
        src_width: 1920,
        src_height: 1080,
        src_y_dma: 0x3000_0000,
        src_uv_dma: 0x3020_0000,
        dst_width: 1920,
        dst_height: 1080,
        dst_rgb_dma: 0x3100_0000,
        dst_format: RgaDstFormat::Rgbx8888,
        rotation: RgaRotation::Deg0,
        bt709: true,
        full_range: false,
    };
    let rga_cmd = rga.pack_regs().expect("RGA 1080p");
    assert_eq!(rga_cmd[2], 0x3000_0000);
    assert_eq!(rga_cmd[3], 0x3020_0000);
    assert_eq!(rga_cmd[10], 0x3100_0000);
    assert_eq!(rga_cmd[5], (1920 - 1) | ((1080 - 1) << 16));

    // 4. Reject misaligned addresses AND >= 4 GiB non-DMA32 addresses!
    let bad_align = RgaBlitDesc {
        src_y_dma: 0x3000_0004,
        ..rga
    };
    assert!(matches!(bad_align.pack_regs(), Err(CodecError::HardwareError(_))));

    let bad_above_4g = RgaBlitDesc {
        dst_rgb_dma: 0x1_0000_0000,
        ..rga
    };
    assert!(matches!(bad_above_4g.pack_regs(), Err(CodecError::HardwareError(_))));

    let bad_rkvdec = RkvdecVp9Regs::build(&RkvdecVp9Params {
        width: 1920,
        height: 1080,
        profile: 0,
        is_keyframe: true,
        base_q_idx: 40,
        tile_cols_log2: 0,
        tile_rows_log2: 0,
        bitstream_dma: 0x1_0000_0100, // >= 4 GiB!
        bitstream_len: 4096,
        prob_dma: 0x1110_0000,
        segid_dma: 0x1120_0000,
        count_dma: 0x1130_0000,
        out_y_dma: 0x2100_0000,
        out_uv_dma: 0x2120_0000,
        ref_dmas: [0; 3],
    });
    assert!(matches!(bad_rkvdec, Err(CodecError::HardwareError(_))));
}

#[test]
fn hw_encode_caps_abi_codes_roundtrip() {
    let kinds = [
        HwBackendKind::NvidiaNvdec,
        HwBackendKind::NvidiaNvenc,
        HwBackendKind::Rk3399Rkvdec,
        HwBackendKind::Rk3399Vdpu,
        HwBackendKind::Rk3399Vepu,
        HwBackendKind::Rk3399Rga,
        HwBackendKind::AppleAve,
        HwBackendKind::AppleAvd,
        HwBackendKind::AppleScaler,
    ];
    for (i, kind) in kinds.into_iter().enumerate() {
        assert_eq!(kind.code(), i as u32 + 1);
        assert_eq!(HwBackendKind::from_code(kind.code()), Some(kind));
    }
    let formats = [HwPixelFormat::Rgbx8888, HwPixelFormat::Bgra8888, HwPixelFormat::Nv12];
    for (i, format) in formats.into_iter().enumerate() {
        assert_eq!(format.code(), i as u32 + 1);
        assert_eq!(HwPixelFormat::from_code(format.code()), Some(format));
    }
    assert_eq!(HwBackendKind::from_code(0), None);
    assert_eq!(HwPixelFormat::from_code(4), None);

    let vepu = HwEncodeCaps {
        backend: HwBackendKind::Rk3399Vepu,
        name: "RK3399 VEPU H.264",
        max_width: 1920,
        max_height: 1088,
        nominal_kbps: 8_000,
        zero_copy_surface: true,
    };
    assert!(vepu.zero_copy_surface && vepu.backend.code() == 5);
}
