#![forbid(unsafe_code)]

//! Comprehensive Slice 1 verification tests covering all 10 `makepad-os-video-codec` named tests
//! from `local/plans/makepados-video-wm-desktop.md` §1.5.

use makepad_os_video_codec::bitstream::{
    escape_epb, parse_annex_b_nals, strip_epb, BitReader, BitWriter, NalUnitType,
};
use makepad_os_video_codec::h264::cabac::{init_cabac_contexts, CabacEncoder};
use makepad_os_video_codec::h264::cavlc::decode_cavlc_block;
use makepad_os_video_codec::h264::deblock::{deblock_frame, MbDeblockInfo, TC0_TABLE};
use makepad_os_video_codec::h264::slice::{SliceHeader, SliceType};
use makepad_os_video_codec::h264::sps_pps::{Pps, Sps};
use makepad_os_video_codec::h264::H264Decoder;
use makepad_os_video_codec::h264_enc::cavlc_write::encode_cavlc_block;
use makepad_os_video_codec::h264_enc::{H264BaselineEncoder, H264EncodeConfig};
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
    CodecError, ColorMatrix, FrameColorInfo, SwVideoDecoder, VideoCodecId, MAX_FRAME_ALLOC_BYTES,
};

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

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

#[test]
fn h264_cavlc_encode_decode_roundtrip_all_nc_buckets() {
    let blocks_16: &[[i32; 16]] = &[
        [0; 16], // all-zero
        [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], // single trailing one
        [5, -3, 1, -1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], // 3 trailing ones + larger levels
        [0, 0, 7, 0, 0, -2, 0, 1, 0, 0, 0, -1, 0, 0, 0, 1], // sparse with runs
        [42, -19, 12, -8, 6, -5, 4, -3, 2, -2, 2, -1, 1, -1, 1, -1], // dense full 16 coeffs
        [250, -180, 95, -40, 18, -7, 3, -1, 0, 0, 0, 0, 0, 0, 0, 0], // large escape levels
    ];
    for &nc in &[0i8, 2, 4, 8] {
        for blk in blocks_16 {
            let mut bw = BitWriter::new();
            let tc_w = encode_cavlc_block(&mut bw, blk, 16, nc);
            let bits_written = bw.bit_len();
            bw.write_rbsp_trailing_bits();
            let bytes = bw.into_bytes();
            let mut br = BitReader::new(&bytes);
            let mut decoded = [0i32; 16];
            let tc_r = decode_cavlc_block(&mut br, 16, nc, &mut decoded)
                .expect("decode_cavlc_block");
            assert_eq!(tc_r, tc_w, "nC={nc} tc mismatch");
            assert_eq!(br.bit_pos(), bits_written, "nC={nc} bit length mismatch");
            assert_eq!(&decoded, blk, "nC={nc} block roundtrip mismatch");
        }
    }

    // ChromaDC (nC = -1, max_num_coeff = 4)
    let blocks_4: &[[i32; 16]] = &[
        [0; 16],
        [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [4, -1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [-12, 7, -1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    ];
    for blk in blocks_4 {
        let mut bw = BitWriter::new();
        let tc_w = encode_cavlc_block(&mut bw, blk, 4, -1);
        bw.write_rbsp_trailing_bits();
        let bytes = bw.into_bytes();
        let mut br = BitReader::new(&bytes);
        let mut decoded = [0i32; 16];
        let tc_r = decode_cavlc_block(&mut br, 4, -1, &mut decoded).expect("chroma DC");
        assert_eq!(tc_r, tc_w);
        assert_eq!(&decoded[..4], &blk[..4]);
    }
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

#[test]
fn h264_cabac_mcoder_and_residual_syntax_vectors() {
    // 1. Verify exact H.264 Table 9-11..23 context initialization for QP=26 across cabac_init_idc=0..2.
    let (st_i, mps_i) = init_cabac_contexts(26, SliceType::I, 0);
    // ctxIdx=3 (mb_type I): m=20, n=-15 -> ((20*26)>>4) - 15 = 32 - 15 = 17 <= 63 -> pState=46, mps=0
    assert_eq!((st_i[3], mps_i[3]), (46, 0));
    // ctxIdx=6: m=-28, n=127 -> ((-28*26)>>4) + 127 = -46 + 127 = 81 >= 64 -> pState=17, mps=1
    assert_eq!((st_i[6], mps_i[6]), (17, 1));

    let (st_p0, mps_p0) = init_cabac_contexts(26, SliceType::P, 0);
    let (st_p1, mps_p1) = init_cabac_contexts(26, SliceType::P, 1);
    let (st_p2, mps_p2) = init_cabac_contexts(26, SliceType::P, 2);
    // ctxIdx=11 (mb_skip P):
    // idc=0: m=23, n=33 -> ((23*26)>>4)+33 = 37+33 = 70 -> (6, 1)
    // idc=1: m=22, n=25 -> ((22*26)>>4)+25 = 35+25 = 60 -> (3, 0)
    // idc=2: m=29, n=16 -> ((29*26)>>4)+16 = 47+16 = 63 -> (0, 0)
    assert_eq!((st_p0[11], mps_p0[11]), (6, 1));
    assert_eq!((st_p1[11], mps_p1[11]), (3, 0));
    assert_eq!((st_p2[11], mps_p2[11]), (0, 0));

    // 2. Synthesize a valid CABAC 16x16 I-slice (I_16x16_DC, DC coeff = +20 -> bright luma!)
    //    followed by a CABAC P-slice (P_Skip) and decode both via H264Decoder!
    let sps_pps = build_main_sps_pps_cabac(1, 1, 2, 1, 0, true);
    let mut i_au = sps_pps.clone();
    let mut hdr = BitWriter::new();
    hdr.write_ue(0); // first_mb_in_slice
    hdr.write_ue(7); // I slice
    hdr.write_ue(0); // pps_id
    hdr.write_bits(0, 4); // frame_num = 0
    hdr.write_ue(0); // idr_pic_id
    hdr.write_bit(0); // no_output_of_prior
    hdr.write_bit(0); // long_term_ref
    hdr.write_se(0); // slice_qp_delta = 0 (QP = 26)
    hdr.write_ue(1); // disable_deblocking_filter_idc = 1 (exact residual check)
    hdr.align_zero();

    // CABAC payload for 1 MB: I_16x16 mode=2 (DC), cbp_chroma=0, cbp_luma=0 -> mb_type = 3.
    let mut ce = CabacEncoder::new(26, SliceType::I, 0);
    // mb_type I = 3:
    ce.encode_decision(3, 1); // not I_4x4 (ctx 3+0)
    ce.encode_terminate(0);   // not I_PCM
    ce.encode_decision(6, 0); // cbp_luma == 0
    ce.encode_decision(7, 0); // cbp_chroma == 0
    ce.encode_decision(9, 1); // mode bit 1 = 1 (+2)
    ce.encode_decision(10, 0); // mode bit 0 = 0 (+0) -> val = 1 + 2 = 3 (mode 2 = DC)
    // intra_chroma_pred_mode = 0 (DC):
    ce.encode_decision(64, 0);
    // mb_qp_delta = 0:
    ce.encode_decision(60, 0);
    // Luma16x16Dc residual block: cbf = 1 (ctx 85), sig[0] = 1 (ctx 105), last[0] = 1 (ctx 166),
    // level = +3 (gt1 = 1 at ctx 227+1, level-2 = 1 -> decision 1 then 0 at ctx 227+5, sign = 0):
    ce.encode_decision(85, 1);
    ce.encode_decision(105, 1);
    ce.encode_decision(166, 1);
    ce.encode_decision(227 + 1, 1); // abs > 1
    ce.encode_decision(227 + 5, 1); // >= 3
    ce.encode_decision(227 + 5, 0); // == 3
    ce.encode_bypass(0);            // positive (+3)
    // end_of_slice_flag = 1
    ce.encode_terminate(1);
    hdr.write_aligned_bytes(&ce.finish());
    hdr.finish_annex_b_nal(3, 5, &mut i_au);

    // CABAC P-slice (frame_num = 1, single P_Skip MB).
    let mut p_au = Vec::new();
    let mut phdr = BitWriter::new();
    phdr.write_ue(0);
    phdr.write_ue(5); // P slice
    phdr.write_ue(0);
    phdr.write_bits(1, 4); // frame_num = 1
    phdr.write_bit(0); // num_ref_override
    phdr.write_bit(0); // ref_mod_l0
    phdr.write_bit(0); // adaptive_ref_marking
    phdr.write_ue(0); // cabac_init_idc = 0
    phdr.write_se(0); // qp_delta = 0
    phdr.write_ue(1); // disable deblock
    phdr.align_zero();

    let mut pce = CabacEncoder::new(26, SliceType::P, 0);
    pce.encode_decision(11, 1); // mb_skip_flag = 1 (ctx 11 + 0)
    pce.encode_terminate(1);    // end_of_slice_flag = 1
    phdr.write_aligned_bytes(&pce.finish());
    phdr.finish_annex_b_nal(3, 1, &mut p_au);

    let mut dec = H264Decoder::new();
    let mut frames = Vec::new();
    dec.decode_annex_b(&i_au, 0, &mut Vec::new, &mut frames)
        .expect("decode CABAC I-slice");
    dec.decode_annex_b(&p_au, 333_333, &mut Vec::new, &mut frames)
        .expect("decode CABAC P-slice");

    assert_eq!(frames.len(), 2);
    // At QP=26 (q_per=4, q_rem=2, scale=13*16=208): dc_deq = (3*208 + 2) >> 2 = 156;
    // idct delta = (156 + 32) >> 6 = 2 -> luma = 128 + 2 = 130 everywhere, chroma = 128!
    assert_eq!(frames[0].width, 16);
    assert_eq!(frames[0].height, 16);
    assert!(frames[0].data[..256].iter().all(|&p| p == 130));
    assert!(frames[0].data[256..].iter().all(|&p| p == 128));
    // P_Skip must reproduce the I-slice pixels bit-identically!
    assert_eq!(fnv1a_64(&frames[0].data), fnv1a_64(&frames[1].data));
    assert_eq!(frames[0].data, frames[1].data);
}

#[test]
fn h264_encoder_to_decoder_closed_loop_psnr_and_zero_drift() {
    let w = 160u32;
    let h = 120u32;
    let mut enc = H264BaselineEncoder::new(H264EncodeConfig {
        width: w,
        height: h,
        fps: 30,
        bitrate_kbps: 1500,
        keyint: 0, // 1 IDR + 29 P-frames!
        min_qp: 18,
        max_qp: 28,
        color: FrameColorInfo {
            matrix: ColorMatrix::Bt709,
            full_range: false,
            bit_depth: 8,
        },
    })
    .expect("create H264BaselineEncoder");
    let mut dec = H264Decoder::new();

    let y_len = (w * h) as usize;
    let uv_len = (w * (h / 2)) as usize;
    let mut src_nv12 = vec![128u8; y_len + uv_len];
    let mut total_out = 0usize;
    let mut prev_pts = i64::MIN;
    let mut min_psnr = f64::INFINITY;

    for frame_idx in 0..30usize {
        // Synthetic moving color bars (smooth horizontal shift of 2 px/frame).
        let shift = frame_idx * 2;
        for row in 0..h as usize {
            for col in 0..w as usize {
                let bar = ((col + shift) / 32) % 5;
                let y_val = match bar {
                    0 => 220u8,
                    1 => 176,
                    2 => 132,
                    3 => 88,
                    _ => 44,
                };
                src_nv12[row * w as usize + col] = y_val;
            }
        }
        for row in 0..(h / 2) as usize {
            for col in 0..(w / 2) as usize {
                let bar = ((col * 2 + shift) / 32) % 5;
                let (u_val, v_val) = match bar {
                    0 => (128u8, 128u8),
                    1 => (92, 164),
                    2 => (160, 100),
                    3 => (108, 112),
                    _ => (148, 152),
                };
                let off = y_len + row * w as usize + col * 2;
                src_nv12[off] = u_val;
                src_nv12[off + 1] = v_val;
            }
        }

        let pts = (frame_idx as i64) * 333_333;
        let au = enc.encode_nv12(&src_nv12, pts).expect("encode_nv12");
        assert_eq!(au.is_key, frame_idx == 0);

        let mut decoded = Vec::new();
        dec.decode_annex_b(&au.annex_b, pts, &mut Vec::new, &mut decoded)
            .expect("decode_annex_b");
        assert_eq!(decoded.len(), 1, "frame {frame_idx} must output 1 frame");
        let f = &decoded[0];
        assert_eq!((f.width, f.height), (w, h));
        assert!(f.pts_100ns > prev_pts, "PTS must be strictly monotonic");
        prev_pts = f.pts_100ns;

        // Bit-exact zero drift between encoder reconstructed reference and decoder output!
        assert_eq!(
            enc.ref_y_cropped(),
            &f.data[..y_len],
            "luma drift detected at frame {frame_idx}"
        );
        assert_eq!(
            enc.ref_uv_cropped(),
            &f.data[y_len..],
            "chroma drift detected at frame {frame_idx}"
        );

        let mse: f64 = src_nv12[..y_len]
            .iter()
            .zip(&f.data[..y_len])
            .map(|(&a, &b)| {
                let d = f64::from(a) - f64::from(b);
                d * d
            })
            .sum::<f64>()
            / (y_len as f64);
        let psnr = if mse == 0.0 {
            99.0
        } else {
            10.0 * ((255.0 * 255.0) / mse).log10()
        };
        min_psnr = min_psnr.min(psnr);
        total_out += 1;
    }

    assert_eq!(total_out, 30);
    assert!(
        min_psnr >= 34.0,
        "minimum luma PSNR must be >= 34.0 dB, got {min_psnr:.2} dB"
    );
}

#[test]
fn h264_bframe_dpb_poc_reorder_and_mmco() {
    // Synthetic I-P-B-B-P stream with POC 0, 6, 2, 4, 8 and max_num_ref_frames = 2,
    // using MmcoOp::UnmarkShortTerm on the final P-frame (POC 8) to unmark frame_num = 0.
    let sps_pps = build_main_sps_pps_cabac(1, 1, 0, 2, 2, false);

    let make_slice = |nal_ref_idc: u8,
                      nal_type: u8,
                      slice_type: u32,
                      frame_num: u32,
                      poc_lsb: u32,
                      mmco_unmark_diff: Option<u32>|
     -> Vec<u8> {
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
        // Single MB payload: I_16x16 DC (zero residual) for I, or mb_skip_run = 1 for P/B!
        if slice_type == 7 {
            bw.write_ue(3); // I_16x16_2_0_0 (DC, cbp=0)
            bw.write_ue(0); // intra_chroma_pred_mode = DC
            bw.write_se(0); // mb_qp_delta
            bw.write_bit(1); // CAVLC Luma16x16Dc coeff_token = 0 (nC=0 -> '1')
        } else {
            bw.write_ue(1); // mb_skip_run = 1
        }
        bw.write_rbsp_trailing_bits();
        let mut out = Vec::new();
        bw.finish_annex_b_nal(nal_ref_idc, nal_type, &mut out);
        out
    };

    let mut idr = sps_pps;
    idr.extend_from_slice(&make_slice(3, 5, 7, 0, 0, None)); // I  (fn=0, POC=0)
    let p1 = make_slice(3, 1, 5, 1, 6, None);                // P  (fn=1, POC=6)
    let b1 = make_slice(0, 1, 6, 2, 2, None);                // B  (fn=2, POC=2, non-ref)
    let b2 = make_slice(0, 1, 6, 2, 4, None);                // B  (fn=2, POC=4, non-ref)
    let p2 = make_slice(3, 1, 5, 2, 8, Some(1));             // P  (fn=2, POC=8, unmark fn=0 via diff_m1=1)

    let mut dec = H264Decoder::new();
    let mut frames = Vec::new();
    for (au, pts) in [(&idr, 0i64), (&p1, 6), (&b1, 2), (&b2, 4), (&p2, 8)] {
        dec.decode_annex_b(au, pts, &mut Vec::new, &mut frames)
            .expect("decode I-P-B-B-P");
        assert!(
            dec.dpb().reference_count() <= 2,
            "DPB references must not exceed max_num_ref_frames=2"
        );
    }
    dec.flush(&mut Vec::new, &mut frames);
    let out_pts: Vec<i64> = frames.iter().map(|f| f.pts_100ns).collect();
    assert_eq!(out_pts, vec![0, 2, 4, 6, 8]);
    // After MMCO UnmarkShortTerm(1) on fn=2, fn=0 was unmarked so only fn=1 and fn=2 remain as refs.
    let ref_fns: Vec<u32> = dec
        .dpb()
        .slots()
        .iter()
        .filter(|s| s.is_reference)
        .map(|s| s.frame_num)
        .collect();
    assert!(!ref_fns.contains(&0), "MMCO must have unmarked frame_num=0");
    assert_eq!(ref_fns.len(), 2);
}

#[test]
fn h264_deblock_boundary_strength_and_filter_clamping() {
    let w = 32usize;
    let h = 16usize;
    let make_step_plane = |left_v: u8, right_v: u8| -> Vec<u8> {
        let mut y = vec![0u8; w * h];
        for r in 0..h {
            y[r * w..r * w + 16].fill(left_v);
            y[r * w + 16..r * w + 32].fill(right_v);
        }
        y
    };

    // 1. bS = 4 (Intra MB boundary at x = 16) smooths a 12-unit step (100 | 112) at QP=32.
    let mut y_bs4 = make_step_plane(100, 112);
    let mut uv = vec![128u8; w * (h / 2)];
    let mb_intra = [
        MbDeblockInfo { is_intra: true, qp_y: 32, qp_c: 32, ..MbDeblockInfo::default() },
        MbDeblockInfo { is_intra: true, qp_y: 32, qp_c: 32, ..MbDeblockInfo::default() },
    ];
    deblock_frame(&mut y_bs4, &mut uv, w, h, &mb_intra, 0, 0, 0);
    assert!(y_bs4[15] > 100 && y_bs4[16] < 112, "bS=4 must smooth intra step edge");
    assert!(y_bs4[15] <= y_bs4[16]);

    // 2. bS = 2 (inter coded residual) smooths strictly within tC = tC0 + ap + aq clamp.
    let mut y_bs2 = make_step_plane(100, 120);
    let mut uv2 = vec![128u8; w * (h / 2)];
    let mb_coded = [
        MbDeblockInfo { is_intra: false, qp_y: 32, qp_c: 32, cbp_luma_4x4_mask: 0xFFFF, ..MbDeblockInfo::default() },
        MbDeblockInfo { is_intra: false, qp_y: 32, qp_c: 32, cbp_luma_4x4_mask: 0, ..MbDeblockInfo::default() },
    ];
    deblock_frame(&mut y_bs2, &mut uv2, w, h, &mb_coded, 0, 0, 0);
    let max_delta = TC0_TABLE[32][1] + 2; // tC0(32, bS=2) + ap + aq
    assert!(y_bs2[15] > 100 && i32::from(y_bs2[15]) - 100 <= max_delta);
    assert!(y_bs2[16] < 120 && 120 - i32::from(y_bs2[16]) <= max_delta);

    // 3. Large edge |p0 - q0| >= alpha (20 vs 220 -> diff 200 >= alpha(32)=32) stays untouched!
    let orig_large = make_step_plane(20, 220);
    let mut y_large = orig_large.clone();
    deblock_frame(&mut y_large, &mut uv, w, h, &mb_intra, 0, 0, 0);
    assert_eq!(y_large, orig_large, "edge >= alpha must remain untouched");

    // 4. disable_deblocking_idc == 1 leaves pixels untouched!
    let orig_dis = make_step_plane(100, 112);
    let mut y_dis = orig_dis.clone();
    deblock_frame(&mut y_dis, &mut uv, w, h, &mb_intra, 0, 0, 1);
    assert_eq!(y_dis, orig_dis, "disable_deblocking_idc==1 must be a no-op");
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
    // Seed valid H.264, VP9, and AV1 frames so mutations hit deep parser & decode branches too.
    let mut enc = H264BaselineEncoder::new(H264EncodeConfig::new(64, 64, 30, 500)).unwrap();
    let valid_h264 = enc.encode_nv12(&vec![128u8; 64 * 64 * 3 / 2], 0).unwrap().annex_b;
    let valid_vp9 = encode_vp9_keyframe_dc(64, 64, 150, 128, 128);
    let valid_av1 = encode_av1_keyframe_dc(64, 64, 150, 128, 128);

    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next_u64 = || -> u64 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    let mut h264_dec = SwVideoDecoder::new(VideoCodecId::H264);
    let mut vp9_dec = SwVideoDecoder::new(VideoCodecId::Vp9);
    let mut av1_dec = SwVideoDecoder::new(VideoCodecId::Av1);
    let mut out = Vec::new();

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

        out.clear();
        let _ = h264_dec.decode_packet(&buf, iter as i64, &mut Vec::new, &mut out);
        for f in &out {
            assert!(f.data.len() <= MAX_FRAME_ALLOC_BYTES);
        }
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
