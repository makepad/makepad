#![forbid(unsafe_code)]

//! Lightweight Pure-Rust H.264 Constrained Baseline Encoder (`profile_idc = 66`,
//! `constraint_set0 = 1`, `constraint_set1 = 1`, `poc_type = 2`, CAVLC, closed-loop reconstruction
//! + in-loop deblocking for zero drift against any standards-compliant decoder).

pub mod cavlc_write;
pub mod me_mode;

use crate::bitstream::BitWriter;
use crate::h264::cavlc::ZIGZAG_4X4;
use crate::h264::deblock::{deblock_frame, MbDeblockInfo};
use crate::h264::inter::{mc_chroma_block, mc_luma_block, median_mv_pred, MotionVec};
use crate::h264::intra::{
    chroma_qp, dequant_idct_4x4_add, inv_hadamard_dequant_2x2, inv_hadamard_dequant_4x4,
    predict_intra_16x16, predict_intra_chroma_8x8,
};
use crate::h264::{BLK4X4_XY, CHROMA4X4_XY};
use crate::h264_enc::cavlc_write::{encode_cavlc_block, encode_cbp_me};
use crate::h264_enc::me_mode::{
    decide_p_macroblock, fdct_4x4, forward_hadamard_2x2, forward_hadamard_4x4, quant_2x2_dc,
    quant_4x4, quant_4x4_dc, select_i16x16_mode, PmbDecision,
};
use crate::{CodecError, ColorMatrix, FrameColorInfo};

#[derive(Clone, Copy, Debug)]
pub struct H264EncodeConfig {
    pub width: u32,        // even, 16..=1920
    pub height: u32,       // even, 16..=1080
    pub fps: u32,          // 1..=60
    pub bitrate_kbps: u32, // 64..=12_000
    pub keyint: u32,       // 0 = only first frame & force_idr
    pub min_qp: u8,        // default 18
    pub max_qp: u8,        // default 44
    pub color: FrameColorInfo,
}

impl H264EncodeConfig {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Self {
        Self {
            width,
            height,
            fps,
            bitrate_kbps,
            keyint: fps.saturating_mul(2),
            min_qp: 18,
            max_qp: 44,
            color: FrameColorInfo::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct EncodedAu {
    pub annex_b: Vec<u8>,
    pub pts_100ns: i64,
    pub is_key: bool,
    pub qp_used: u8,
}

pub struct H264BaselineEncoder {
    cfg: H264EncodeConfig,
    coded_w: usize,
    coded_h: usize,
    mb_w: usize,
    mb_h: usize,
    frame_num: u32,
    idr_pic_id: u32,
    frames_since_idr: u32,
    force_idr: bool,
    sps_nal: Vec<u8>,
    pps_nal: Vec<u8>,
    ref_y: Vec<u8>,  // padded to (mb_w * 16) x (mb_h * 16)
    ref_uv: Vec<u8>, // interleaved NV12 UV, (mb_w * 16) x (mb_h * 8)
    cur_y: Vec<u8>,
    cur_uv: Vec<u8>,
    rc_bits_budget: i64,
    current_qp: u8,
}

impl H264BaselineEncoder {
    pub fn new(cfg: H264EncodeConfig) -> Result<Self, CodecError> {
        if cfg.width < 16
            || cfg.height < 16
            || cfg.width > 1920
            || cfg.height > 1080
            || (cfg.width & 1) != 0
            || (cfg.height & 1) != 0
        {
            return Err(CodecError::DimensionOutOfBounds {
                width: cfg.width,
                height: cfg.height,
            });
        }
        if cfg.fps == 0 || cfg.fps > 120 {
            return Err(CodecError::InvalidSyntax("encoder fps out of bounds"));
        }
        let mb_w = cfg.width.div_ceil(16) as usize;
        let mb_h = cfg.height.div_ceil(16) as usize;
        let coded_w = mb_w * 16;
        let coded_h = mb_h * 16;
        let sps_nal = build_sps_nal(&cfg, mb_w, mb_h);
        let pps_nal = build_pps_nal();
        let min_qp = cfg.min_qp.min(51);
        let max_qp = cfg.max_qp.clamp(min_qp, 51);
        let init_qp = 24u8.clamp(min_qp, max_qp);

        Ok(Self {
            cfg: H264EncodeConfig {
                min_qp,
                max_qp,
                ..cfg
            },
            coded_w,
            coded_h,
            mb_w,
            mb_h,
            frame_num: 0,
            idr_pic_id: 0,
            frames_since_idr: 0,
            force_idr: true,
            sps_nal,
            pps_nal,
            ref_y: vec![128u8; coded_w * coded_h],
            ref_uv: vec![128u8; coded_w * (coded_h / 2)],
            cur_y: vec![128u8; coded_w * coded_h],
            cur_uv: vec![128u8; coded_w * (coded_h / 2)],
            rc_bits_budget: 0,
            current_qp: init_qp,
        })
    }

    pub fn request_keyframe(&mut self) {
        self.force_idr = true;
    }

    pub fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.cfg.bitrate_kbps = kbps.clamp(64, 12_000);
    }

    pub fn set_max_qp(&mut self, max_qp: u8) {
        self.cfg.max_qp = max_qp.clamp(self.cfg.min_qp, 51);
        self.current_qp = self.current_qp.min(self.cfg.max_qp);
    }

    /// Reconstructed reference luma plane cropped to display `(width, height)` for drift verification.
    pub fn ref_y_cropped(&self) -> Vec<u8> {
        let w = self.cfg.width as usize;
        let h = self.cfg.height as usize;
        let mut out = Vec::with_capacity(w * h);
        for r in 0..h {
            out.extend_from_slice(&self.ref_y[r * self.coded_w..r * self.coded_w + w]);
        }
        out
    }

    /// Reconstructed reference UV plane cropped to display `(width, height/2)` for drift verification.
    pub fn ref_uv_cropped(&self) -> Vec<u8> {
        let w = self.cfg.width as usize;
        let ch = (self.cfg.height / 2) as usize;
        let mut out = Vec::with_capacity(w * ch);
        for r in 0..ch {
            out.extend_from_slice(&self.ref_uv[r * self.coded_w..r * self.coded_w + w]);
        }
        out
    }

    /// Encode tightly packed NV12 (`width * height * 3 / 2`) into one Annex-B access unit.
    /// Keyframes always prepend SPS + PPS before the IDR slice (RFC 6184 / WebRTC compliant).
    pub fn encode_nv12(&mut self, nv12: &[u8], pts_100ns: i64) -> Result<EncodedAu, CodecError> {
        let w = self.cfg.width as usize;
        let h = self.cfg.height as usize;
        let expected = w * h + w * (h / 2);
        if nv12.len() != expected {
            return Err(CodecError::InvalidInputSize {
                expected,
                actual: nv12.len(),
            });
        }

        // Pad input NV12 to coded MB multiples (replicating right/bottom edge pixels).
        let (src_y, src_u, src_v) = pad_nv12_to_planar(nv12, w, h, self.coded_w, self.coded_h);

        let is_key = self.force_idr
            || (self.cfg.keyint > 0 && self.frames_since_idr >= self.cfg.keyint);
        self.force_idr = false;
        if is_key {
            self.frame_num = 0;
            self.frames_since_idr = 0;
        } else {
            self.frame_num = (self.frame_num + 1) & 15;
            self.frames_since_idr += 1;
        }

        let qp = self.current_qp.clamp(self.cfg.min_qp, self.cfg.max_qp);
        let qp_c = chroma_qp(qp as i8, 0);

        let mut annex_b = Vec::with_capacity(expected / 4);
        if is_key {
            annex_b.extend_from_slice(&self.sps_nal);
            annex_b.extend_from_slice(&self.pps_nal);
        }

        let mut bw = BitWriter::with_capacity(expected / 4);
        // Slice header (matching SliceHeader::parse for Constrained Baseline poc_type=2)
        bw.write_ue(0); // first_mb_in_slice
        bw.write_ue(if is_key { 7 } else { 5 }); // slice_type: 7=I, 5=P
        bw.write_ue(0); // pps_id
        bw.write_bits(self.frame_num, 4); // log2_max_frame_num = 4
        if is_key {
            bw.write_ue(self.idr_pic_id);
            self.idr_pic_id = (self.idr_pic_id + 1) & 1;
            bw.write_bit(0); // no_output_of_prior_pics
            bw.write_bit(0); // long_term_reference_flag
        } else {
            bw.write_bit(0); // num_ref_idx_active_override_flag
            bw.write_bit(0); // ref_pic_list_modification_flag_l0
            bw.write_bit(0); // adaptive_ref_pic_marking_mode_flag
        }
        bw.write_se(i32::from(qp) - 26); // slice_qp_delta (pps pic_init_qp = 26)
        bw.write_ue(0); // disable_deblocking_filter_idc = 0 (enabled)
        bw.write_se(0); // slice_alpha_c0_offset_div2
        bw.write_se(0); // slice_beta_offset_div2

        let cw = self.coded_w / 2;
        let ch = self.coded_h / 2;
        let total_mbs = self.mb_w * self.mb_h;
        let mut cur_u = vec![128u8; cw * ch];
        let mut cur_v = vec![128u8; cw * ch];
        let mut mb_info = vec![MbDeblockInfo::default(); total_mbs];
        let mut nz_y = vec![0u8; (self.mb_w * 4) * (self.mb_h * 4)];
        let mut nz_u = vec![0u8; (self.mb_w * 2) * (self.mb_h * 2)];
        let mut nz_v = vec![0u8; (self.mb_w * 2) * (self.mb_h * 2)];
        let mut skip_run = 0u32;

        for mb_y in 0..self.mb_h {
            for mb_x in 0..self.mb_w {
                let mb_idx = mb_y * self.mb_w + mb_x;
                mb_info[mb_idx].slice_id = 1;
                mb_info[mb_idx].qp_y = qp as i8;
                mb_info[mb_idx].qp_c = qp_c as i8;

                if is_key {
                    let (mode, _) =
                        select_i16x16_mode(&src_y, &mut self.cur_y, self.coded_w, mb_x, mb_y);
                    encode_i16x16_mb(
                        &mut bw,
                        &src_y,
                        &src_u,
                        &src_v,
                        &mut self.cur_y,
                        &mut cur_u,
                        &mut cur_v,
                        self.coded_w,
                        self.mb_w,
                        mb_x,
                        mb_y,
                        mode,
                        qp,
                        qp_c,
                        true,
                        &mut mb_info[mb_idx],
                        &mut nz_y,
                        &mut nz_u,
                        &mut nz_v,
                    );
                } else {
                    let mvp = enc_predict_mv(&mb_info, self.mb_w, mb_x, mb_y);
                    let skip_mv = enc_p_skip_mv(&mb_info, self.mb_w, mb_x, mb_y);
                    match decide_p_macroblock(
                        &src_y,
                        &self.ref_y,
                        &mut self.cur_y,
                        self.coded_w,
                        self.coded_h,
                        mb_x,
                        mb_y,
                        mvp,
                        skip_mv,
                        qp,
                    ) {
                        PmbDecision::Skip => {
                            skip_run += 1;
                            mb_info[mb_idx].is_intra = false;
                            mb_info[mb_idx].ref_l0.fill(0);
                            mb_info[mb_idx].mv_l0.fill(skip_mv);
                            copy_inter_16x16(
                                &self.ref_y,
                                &self.ref_uv,
                                &mut self.cur_y,
                                &mut cur_u,
                                &mut cur_v,
                                self.coded_w,
                                self.coded_h,
                                mb_x,
                                mb_y,
                                skip_mv,
                            );
                        }
                        PmbDecision::Intra16x16 { mode, .. } => {
                            bw.write_ue(skip_run);
                            skip_run = 0;
                            encode_i16x16_mb(
                                &mut bw,
                                &src_y,
                                &src_u,
                                &src_v,
                                &mut self.cur_y,
                                &mut cur_u,
                                &mut cur_v,
                                self.coded_w,
                                self.mb_w,
                                mb_x,
                                mb_y,
                                mode,
                                qp,
                                qp_c,
                                false,
                                &mut mb_info[mb_idx],
                                &mut nz_y,
                                &mut nz_u,
                                &mut nz_v,
                            );
                        }
                        PmbDecision::Inter16x16 { mv, .. } => {
                            bw.write_ue(skip_run);
                            skip_run = 0;
                            encode_p16x16_mb(
                                &mut bw,
                                &src_y,
                                &src_u,
                                &src_v,
                                &self.ref_y,
                                &self.ref_uv,
                                &mut self.cur_y,
                                &mut cur_u,
                                &mut cur_v,
                                self.coded_w,
                                self.coded_h,
                                self.mb_w,
                                mb_x,
                                mb_y,
                                mv,
                                mvp,
                                qp,
                                qp_c,
                                &mut mb_info[mb_idx],
                                &mut nz_y,
                                &mut nz_u,
                                &mut nz_v,
                            );
                        }
                    }
                }
            }
        }
        if !is_key && skip_run > 0 {
            bw.write_ue(skip_run);
        }

        bw.write_rbsp_trailing_bits();
        let nal_type = if is_key { 5 } else { 1 };
        let nal_ref_idc = 3;
        bw.finish_annex_b_nal(nal_ref_idc, nal_type, &mut annex_b);

        // Interleave reconstructed chroma and run exact same in-loop deblocking as decoder!
        for r in 0..ch {
            let dst_row = r * self.coded_w;
            let src_row = r * cw;
            for c in 0..cw {
                self.cur_uv[dst_row + c * 2] = cur_u[src_row + c];
                self.cur_uv[dst_row + c * 2 + 1] = cur_v[src_row + c];
            }
        }
        deblock_frame(
            &mut self.cur_y,
            &mut self.cur_uv,
            self.coded_w,
            self.coded_h,
            &mb_info,
            0,
            0,
            0,
        );
        std::mem::swap(&mut self.cur_y, &mut self.ref_y);
        std::mem::swap(&mut self.cur_uv, &mut self.ref_uv);

        // Simple leaky-bucket rate control update.
        let target_bits = (i64::from(self.cfg.bitrate_kbps) * 1000) / i64::from(self.cfg.fps.max(1));
        let actual_bits = (annex_b.len() as i64) * 8;
        self.rc_bits_budget = (self.rc_bits_budget + actual_bits - target_bits)
            .clamp(-target_bits * 4, target_bits * 4);
        if self.rc_bits_budget > target_bits / 2 && self.current_qp < self.cfg.max_qp {
            self.current_qp += 1;
        } else if self.rc_bits_budget < -target_bits / 2 && self.current_qp > self.cfg.min_qp {
            self.current_qp -= 1;
        }

        Ok(EncodedAu {
            annex_b,
            pts_100ns,
            is_key,
            qp_used: qp,
        })
    }
}

fn build_sps_nal(cfg: &H264EncodeConfig, mb_w: usize, mb_h: usize) -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.write_bits(66, 8); // profile_idc = Baseline
    bw.write_bits(0xC0, 8); // constraint_set0_flag=1, constraint_set1_flag=1 (Constrained Baseline)
    let mbs = mb_w * mb_h;
    let level_idc = if mbs <= 1620 { 30 } else if mbs <= 3600 { 31 } else { 40 };
    bw.write_bits(level_idc, 8);
    bw.write_ue(0); // sps_id
    bw.write_ue(0); // log2_max_frame_num_minus4 = 0 (4 bits)
    bw.write_ue(2); // pic_order_cnt_type = 2 (zero reorder)
    bw.write_ue(1); // max_num_ref_frames = 1
    bw.write_bit(0); // gaps_in_frame_num_value_allowed_flag
    bw.write_ue((mb_w - 1) as u32);
    bw.write_ue((mb_h - 1) as u32);
    bw.write_bit(1); // frame_mbs_only_flag = 1
    bw.write_bit(1); // direct_8x8_inference_flag = 1

    let crop_r = (mb_w * 16 - cfg.width as usize) / 2;
    let crop_b = (mb_h * 16 - cfg.height as usize) / 2;
    if crop_r > 0 || crop_b > 0 {
        bw.write_bit(1);
        bw.write_ue(0);
        bw.write_ue(crop_r as u32);
        bw.write_ue(0);
        bw.write_ue(crop_b as u32);
    } else {
        bw.write_bit(0);
    }

    // VUI parameters: color matrix + full range + bitstream restriction (0 reorder)
    bw.write_bit(1); // vui_parameters_present_flag
    bw.write_bit(0); // aspect_ratio_info_present_flag
    bw.write_bit(0); // overscan_info_present_flag
    bw.write_bit(1); // video_signal_type_present_flag
    bw.write_bits(5, 3); // video_format = unspecified
    bw.write_bool(cfg.color.full_range);
    bw.write_bit(1); // colour_description_present_flag
    let (prim, xfer, mat) = match cfg.color.matrix {
        ColorMatrix::Bt709 => (1u32, 1u32, 1u32),
        ColorMatrix::Bt601 => (6u32, 6u32, 6u32),
        ColorMatrix::Bt2020 => (9u32, 14u32, 9u32),
    };
    bw.write_bits(prim, 8);
    bw.write_bits(xfer, 8);
    bw.write_bits(mat, 8);
    bw.write_bit(0); // chroma_loc_info_present_flag
    bw.write_bit(0); // timing_info_present_flag
    bw.write_bit(0); // nal_hrd_parameters_present_flag
    bw.write_bit(0); // vcl_hrd_parameters_present_flag
    bw.write_bit(0); // pic_struct_present_flag
    bw.write_bit(1); // bitstream_restriction_flag
    bw.write_bit(1); // motion_vectors_over_pic_boundaries_flag
    bw.write_ue(0); // max_bytes_per_pic_denom
    bw.write_ue(0); // max_bits_per_mb_denom
    bw.write_ue(10); // log2_max_mv_length_horizontal
    bw.write_ue(10); // log2_max_mv_length_vertical
    bw.write_ue(0); // max_num_reorder_frames = 0
    bw.write_ue(1); // max_dec_frame_buffering = 1
    bw.write_rbsp_trailing_bits();

    let mut out = Vec::new();
    bw.finish_annex_b_nal(3, 7, &mut out);
    out
}

fn build_pps_nal() -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.write_ue(0); // pps_id
    bw.write_ue(0); // sps_id
    bw.write_bit(0); // entropy_coding_mode_flag = CAVLC
    bw.write_bit(0); // bottom_field_pic_order_in_frame_present_flag
    bw.write_ue(0); // num_slice_groups_minus1 = 0
    bw.write_ue(0); // num_ref_idx_l0_default_active_minus1 = 0
    bw.write_ue(0); // num_ref_idx_l1_default_active_minus1 = 0
    bw.write_bit(0); // weighted_pred_flag
    bw.write_bits(0, 2); // weighted_bipred_idc
    bw.write_se(0); // pic_init_qp_minus26 = 0 (init QP 26)
    bw.write_se(0); // pic_init_qs_minus26
    bw.write_se(0); // chroma_qp_index_offset
    bw.write_bit(1); // deblocking_filter_control_present_flag
    bw.write_bit(0); // constrained_intra_pred_flag
    bw.write_bit(0); // redundant_pic_cnt_present_flag
    bw.write_rbsp_trailing_bits();

    let mut out = Vec::new();
    bw.finish_annex_b_nal(3, 8, &mut out);
    out
}

fn pad_nv12_to_planar(
    nv12: &[u8],
    w: usize,
    h: usize,
    coded_w: usize,
    coded_h: usize,
) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut y = vec![0u8; coded_w * coded_h];
    for r in 0..coded_h {
        let sr = r.min(h - 1);
        let src_row = &nv12[sr * w..sr * w + w];
        let dst_row = &mut y[r * coded_w..r * coded_w + coded_w];
        dst_row[..w].copy_from_slice(src_row);
        if coded_w > w {
            dst_row[w..].fill(src_row[w - 1]);
        }
    }
    let cw = coded_w / 2;
    let ch = coded_h / 2;
    let uw = w / 2;
    let uh = h / 2;
    let uv_base = w * h;
    let mut u = vec![128u8; cw * ch];
    let mut v = vec![128u8; cw * ch];
    for r in 0..ch {
        let sr = r.min(uh - 1);
        for c in 0..cw {
            let sc = c.min(uw - 1);
            let off = uv_base + sr * w + sc * 2;
            u[r * cw + c] = nv12[off];
            v[r * cw + c] = nv12[off + 1];
        }
    }
    (y, u, v)
}

fn nc_from_grid(grid: &[u8], stride: usize, mb_x: usize, mb_y: usize, bx4: usize, by4: usize, scale: usize) -> i8 {
    let gx = mb_x * scale + bx4;
    let gy = mb_y * scale + by4;
    let has_l = gx > 0;
    let has_t = gy > 0;
    match (has_l, has_t) {
        (true, true) => ((grid[gy * stride + gx - 1] as i16 + grid[(gy - 1) * stride + gx] as i16 + 1) >> 1) as i8,
        (true, false) => grid[gy * stride + gx - 1] as i8,
        (false, true) => grid[(gy - 1) * stride + gx] as i8,
        (false, false) => 0,
    }
}

fn enc_neighbor_mv(mb_info: &[MbDeblockInfo], mb_w: usize, mb_x: usize, mb_y: usize, dx: isize, dy: isize) -> Option<(i8, MotionVec)> {
    let gx = mb_x as isize + dx;
    let gy = mb_y as isize + dy;
    if gx < 0 || gy < 0 || gx >= mb_w as isize {
        return None;
    }
    let idx = (gy as usize) * mb_w + (gx as usize);
    let info = &mb_info[idx];
    if info.is_intra {
        Some((-1, MotionVec::default()))
    } else {
        Some((info.ref_l0[0], info.mv_l0[0]))
    }
}

fn enc_predict_mv(mb_info: &[MbDeblockInfo], mb_w: usize, mb_x: usize, mb_y: usize) -> MotionVec {
    let a = enc_neighbor_mv(mb_info, mb_w, mb_x, mb_y, -1, 0);
    let b = enc_neighbor_mv(mb_info, mb_w, mb_x, mb_y, 0, -1);
    let c = enc_neighbor_mv(mb_info, mb_w, mb_x, mb_y, 1, -1)
        .or_else(|| enc_neighbor_mv(mb_info, mb_w, mb_x, mb_y, -1, -1));
    median_mv_pred(0, a, b, c)
}

fn enc_p_skip_mv(mb_info: &[MbDeblockInfo], mb_w: usize, mb_x: usize, mb_y: usize) -> MotionVec {
    let a = enc_neighbor_mv(mb_info, mb_w, mb_x, mb_y, -1, 0);
    let b = enc_neighbor_mv(mb_info, mb_w, mb_x, mb_y, 0, -1);
    let zero_cond = a.is_none()
        || b.is_none()
        || matches!(a, Some((0, mv)) if mv.x == 0 && mv.y == 0)
        || matches!(b, Some((0, mv)) if mv.x == 0 && mv.y == 0);
    if zero_cond {
        MotionVec::default()
    } else {
        enc_predict_mv(mb_info, mb_w, mb_x, mb_y)
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_inter_16x16(
    ref_y: &[u8],
    ref_uv: &[u8],
    cur_y: &mut [u8],
    cur_u: &mut [u8],
    cur_v: &mut [u8],
    coded_w: usize,
    coded_h: usize,
    mb_x: usize,
    mb_y: usize,
    mv: MotionVec,
) {
    let mut py = [0u8; 256];
    let mut pu = [0u8; 64];
    let mut pv = [0u8; 64];
    mc_luma_block(ref_y, coded_w, coded_h, (mb_x * 16) as i32, (mb_y * 16) as i32, 16, 16, mv, &mut py, 16);
    mc_chroma_block(ref_uv, coded_w, coded_h, (mb_x * 8) as i32, (mb_y * 8) as i32, 8, 8, mv, &mut pu, &mut pv, 8);
    for r in 0..16 {
        let off = (mb_y * 16 + r) * coded_w + mb_x * 16;
        cur_y[off..off + 16].copy_from_slice(&py[r * 16..r * 16 + 16]);
    }
    let cw = coded_w / 2;
    for r in 0..8 {
        let off = (mb_y * 8 + r) * cw + mb_x * 8;
        cur_u[off..off + 8].copy_from_slice(&pu[r * 8..r * 8 + 8]);
        cur_v[off..off + 8].copy_from_slice(&pv[r * 8..r * 8 + 8]);
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_chroma_planes(
    src_u: &[u8],
    src_v: &[u8],
    cur_u: &mut [u8],
    cur_v: &mut [u8],
    cw: usize,
    mb_x: usize,
    mb_y: usize,
    qp_c: u8,
    is_intra: bool,
) -> (u8, [i32; 4], [i32; 4], [[i32; 16]; 4], [[i32; 16]; 4]) {
    let mut u_dc_raw = [0i32; 4];
    let mut v_dc_raw = [0i32; 4];
    let mut u_ac_scan = [[0i32; 16]; 4];
    let mut v_ac_scan = [[0i32; 16]; 4];
    let mut any_ac = false;

    for (i, &(bx4, by4)) in CHROMA4X4_XY.iter().enumerate() {
        let mut res_u = [0i32; 16];
        let mut res_v = [0i32; 16];
        for r in 0..4 {
            let off = (mb_y * 8 + by4 * 4 + r) * cw + mb_x * 8 + bx4 * 4;
            for c in 0..4 {
                res_u[r * 4 + c] = i32::from(src_u[off + c]) - i32::from(cur_u[off + c]);
                res_v[r * 4 + c] = i32::from(src_v[off + c]) - i32::from(cur_v[off + c]);
            }
        }
        let dct_u = fdct_4x4(&res_u);
        let dct_v = fdct_4x4(&res_v);
        u_dc_raw[i] = dct_u[0];
        v_dc_raw[i] = dct_v[0];
        let q_u = quant_4x4(&dct_u, qp_c, is_intra);
        let q_v = quant_4x4(&dct_v, qp_c, is_intra);
        for s in 1..16 {
            let vu = q_u[ZIGZAG_4X4[s]];
            let vv = q_v[ZIGZAG_4X4[s]];
            u_ac_scan[i][s - 1] = vu;
            v_ac_scan[i][s - 1] = vv;
            if vu != 0 || vv != 0 {
                any_ac = true;
            }
        }
    }
    let u_dc_q = quant_2x2_dc(&forward_hadamard_2x2(&u_dc_raw), qp_c, is_intra);
    let v_dc_q = quant_2x2_dc(&forward_hadamard_2x2(&v_dc_raw), qp_c, is_intra);
    let any_dc = u_dc_q.iter().any(|&v| v != 0) || v_dc_q.iter().any(|&v| v != 0);
    let cbp_chroma = if any_ac { 2 } else if any_dc { 1 } else { 0 };

    if cbp_chroma > 0 {
        let u_dc_deq = inv_hadamard_dequant_2x2(&u_dc_q, qp_c);
        let v_dc_deq = inv_hadamard_dequant_2x2(&v_dc_q, qp_c);
        for (i, &(bx4, by4)) in CHROMA4X4_XY.iter().enumerate() {
            let mut blk_u = [0i32; 16];
            let mut blk_v = [0i32; 16];
            blk_u[0] = u_dc_deq[i];
            blk_v[0] = v_dc_deq[i];
            if cbp_chroma == 2 {
                for s in 1..16 {
                    blk_u[ZIGZAG_4X4[s]] = u_ac_scan[i][s - 1];
                    blk_v[ZIGZAG_4X4[s]] = v_ac_scan[i][s - 1];
                }
            }
            dequant_idct_4x4_add(&blk_u, qp_c, true, cur_u, cw, mb_x * 8 + bx4 * 4, mb_y * 8 + by4 * 4);
            dequant_idct_4x4_add(&blk_v, qp_c, true, cur_v, cw, mb_x * 8 + bx4 * 4, mb_y * 8 + by4 * 4);
        }
    }
    (cbp_chroma, u_dc_q, v_dc_q, u_ac_scan, v_ac_scan)
}

#[allow(clippy::too_many_arguments)]
fn write_chroma_cavlc(
    bw: &mut BitWriter,
    cbp_chroma: u8,
    u_dc_q: &[i32; 4],
    v_dc_q: &[i32; 4],
    u_ac_scan: &[[i32; 16]; 4],
    v_ac_scan: &[[i32; 16]; 4],
    mb_w: usize,
    mb_x: usize,
    mb_y: usize,
    nz_u: &mut [u8],
    nz_v: &mut [u8],
) {
    if cbp_chroma == 0 {
        return;
    }
    let mut u_dc_buf = [0i32; 16];
    let mut v_dc_buf = [0i32; 16];
    u_dc_buf[..4].copy_from_slice(u_dc_q);
    v_dc_buf[..4].copy_from_slice(v_dc_q);
    let _ = encode_cavlc_block(bw, &u_dc_buf, 4, -1);
    let _ = encode_cavlc_block(bw, &v_dc_buf, 4, -1);
    if cbp_chroma >= 2 {
        let cs = mb_w * 2;
        for (i, &(bx4, by4)) in CHROMA4X4_XY.iter().enumerate() {
            let nc = nc_from_grid(nz_u, cs, mb_x, mb_y, bx4, by4, 2);
            let tc = encode_cavlc_block(bw, &u_ac_scan[i], 15, nc);
            nz_u[(mb_y * 2 + by4) * cs + mb_x * 2 + bx4] = tc;
        }
        for (i, &(bx4, by4)) in CHROMA4X4_XY.iter().enumerate() {
            let nc = nc_from_grid(nz_v, cs, mb_x, mb_y, bx4, by4, 2);
            let tc = encode_cavlc_block(bw, &v_ac_scan[i], 15, nc);
            nz_v[(mb_y * 2 + by4) * cs + mb_x * 2 + bx4] = tc;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_i16x16_mb(
    bw: &mut BitWriter,
    src_y: &[u8],
    src_u: &[u8],
    src_v: &[u8],
    cur_y: &mut [u8],
    cur_u: &mut [u8],
    cur_v: &mut [u8],
    coded_w: usize,
    mb_w: usize,
    mb_x: usize,
    mb_y: usize,
    mode: u8,
    qp: u8,
    qp_c: u8,
    is_i_slice: bool,
    info: &mut MbDeblockInfo,
    nz_y: &mut [u8],
    nz_u: &mut [u8],
    nz_v: &mut [u8],
) {
    info.is_intra = true;
    let avail_l = mb_x > 0;
    let avail_t = mb_y > 0;
    predict_intra_16x16(cur_y, coded_w, mb_x, mb_y, mode, avail_l, avail_t);

    let mut dc_raw = [0i32; 16];
    let mut ac_scan = [[0i32; 16]; 16];
    let mut any_ac = false;
    for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
        let mut res = [0i32; 16];
        for r in 0..4 {
            let off = (mb_y * 16 + by4 * 4 + r) * coded_w + mb_x * 16 + bx4 * 4;
            for c in 0..4 {
                res[r * 4 + c] = i32::from(src_y[off + c]) - i32::from(cur_y[off + c]);
            }
        }
        let dct = fdct_4x4(&res);
        dc_raw[by4 * 4 + bx4] = dct[0];
        let q = quant_4x4(&dct, qp, true);
        for s in 1..16 {
            let v = q[ZIGZAG_4X4[s]];
            ac_scan[idx][s - 1] = v;
            if v != 0 {
                any_ac = true;
            }
        }
    }
    let dc_q_raster = quant_4x4_dc(&forward_hadamard_4x4(&dc_raw), qp);
    let mut dc_scan = [0i32; 16];
    for s in 0..16 {
        dc_scan[s] = dc_q_raster[ZIGZAG_4X4[s]];
    }

    // Reconstruct luma exactly as decoder does.
    let dc_deq = inv_hadamard_dequant_4x4(&dc_q_raster, qp);
    for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
        let mut blk = [0i32; 16];
        blk[0] = dc_deq[by4 * 4 + bx4];
        if any_ac {
            for s in 1..16 {
                blk[ZIGZAG_4X4[s]] = ac_scan[idx][s - 1];
            }
        }
        if blk[0] != 0 || blk[1..].iter().any(|&v| v != 0) {
            info.cbp_luma_4x4_mask |= 1u16 << (by4 * 4 + bx4);
        }
        dequant_idct_4x4_add(&blk, qp, true, cur_y, coded_w, mb_x * 16 + bx4 * 4, mb_y * 16 + by4 * 4);
    }

    let cw = coded_w / 2;
    predict_intra_chroma_8x8(cur_u, cw, mb_x, mb_y, 0, avail_l, avail_t);
    predict_intra_chroma_8x8(cur_v, cw, mb_x, mb_y, 0, avail_l, avail_t);
    let (cbp_chroma, u_dc_q, v_dc_q, u_ac_scan, v_ac_scan) =
        encode_chroma_planes(src_u, src_v, cur_u, cur_v, cw, mb_x, mb_y, qp_c, true);

    let i_type = 1 + mode + cbp_chroma * 4 + if any_ac { 12 } else { 0 };
    let raw_mb_type = if is_i_slice { i_type } else { i_type + 5 };
    bw.write_ue(u32::from(raw_mb_type));
    bw.write_ue(0); // intra_chroma_pred_mode = DC
    bw.write_se(0); // mb_qp_delta = 0

    let stride4 = mb_w * 4;
    let nc_dc = nc_from_grid(nz_y, stride4, mb_x, mb_y, 0, 0, 4);
    let _ = encode_cavlc_block(bw, &dc_scan, 16, nc_dc);
    if any_ac {
        for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
            let nc = nc_from_grid(nz_y, stride4, mb_x, mb_y, bx4, by4, 4);
            let tc = encode_cavlc_block(bw, &ac_scan[idx], 15, nc);
            nz_y[(mb_y * 4 + by4) * stride4 + mb_x * 4 + bx4] = tc;
        }
    }
    write_chroma_cavlc(bw, cbp_chroma, &u_dc_q, &v_dc_q, &u_ac_scan, &v_ac_scan, mb_w, mb_x, mb_y, nz_u, nz_v);
}

#[allow(clippy::too_many_arguments)]
fn encode_p16x16_mb(
    bw: &mut BitWriter,
    src_y: &[u8],
    src_u: &[u8],
    src_v: &[u8],
    ref_y: &[u8],
    ref_uv: &[u8],
    cur_y: &mut [u8],
    cur_u: &mut [u8],
    cur_v: &mut [u8],
    coded_w: usize,
    coded_h: usize,
    mb_w: usize,
    mb_x: usize,
    mb_y: usize,
    mv: MotionVec,
    mvp: MotionVec,
    qp: u8,
    qp_c: u8,
    info: &mut MbDeblockInfo,
    nz_y: &mut [u8],
    nz_u: &mut [u8],
    nz_v: &mut [u8],
) {
    info.is_intra = false;
    info.ref_l0.fill(0);
    info.mv_l0.fill(mv);
    copy_inter_16x16(ref_y, ref_uv, cur_y, cur_u, cur_v, coded_w, coded_h, mb_x, mb_y, mv);

    let mut y_scan = [[0i32; 16]; 16];
    let mut cbp_luma = 0u8;
    for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
        let mut res = [0i32; 16];
        for r in 0..4 {
            let off = (mb_y * 16 + by4 * 4 + r) * coded_w + mb_x * 16 + bx4 * 4;
            for c in 0..4 {
                res[r * 4 + c] = i32::from(src_y[off + c]) - i32::from(cur_y[off + c]);
            }
        }
        let q = quant_4x4(&fdct_4x4(&res), qp, false);
        let mut nz = false;
        for s in 0..16 {
            let v = q[ZIGZAG_4X4[s]];
            y_scan[idx][s] = v;
            if v != 0 {
                nz = true;
            }
        }
        if nz {
            cbp_luma |= 1u8 << (idx / 4);
            info.cbp_luma_4x4_mask |= 1u16 << (by4 * 4 + bx4);
            dequant_idct_4x4_add(&q, qp, false, cur_y, coded_w, mb_x * 16 + bx4 * 4, mb_y * 16 + by4 * 4);
        }
    }

    let cw = coded_w / 2;
    let (cbp_chroma, u_dc_q, v_dc_q, u_ac_scan, v_ac_scan) =
        encode_chroma_planes(src_u, src_v, cur_u, cur_v, cw, mb_x, mb_y, qp_c, false);

    let cbp = cbp_luma | (cbp_chroma << 4);
    bw.write_ue(0); // P_L0_16x16
    bw.write_se(i32::from(mv.x - mvp.x));
    bw.write_se(i32::from(mv.y - mvp.y));
    encode_cbp_me(bw, cbp, false);
    if cbp != 0 {
        bw.write_se(0); // mb_qp_delta = 0
    }
    let stride4 = mb_w * 4;
    for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
        if (cbp_luma & (1 << (idx / 4))) != 0 {
            let nc = nc_from_grid(nz_y, stride4, mb_x, mb_y, bx4, by4, 4);
            let tc = encode_cavlc_block(bw, &y_scan[idx], 16, nc);
            nz_y[(mb_y * 4 + by4) * stride4 + mb_x * 4 + bx4] = tc;
        }
    }
    write_chroma_cavlc(bw, cbp_chroma, &u_dc_q, &v_dc_q, &u_ac_scan, &v_ac_scan, mb_w, mb_x, mb_y, nz_u, nz_v);
}
