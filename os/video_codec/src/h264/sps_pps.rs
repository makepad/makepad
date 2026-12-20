#![forbid(unsafe_code)]

//! H.264 Sequence Parameter Set (SPS) and Picture Parameter Set (PPS) parsers (ITU-T H.264 7.3.2).

use crate::bitstream::BitReader;
use crate::{CodecError, ColorMatrix, FrameColorInfo, MAX_DPB_FRAMES, MAX_SW_HEIGHT, MAX_SW_WIDTH};

#[derive(Clone, Debug)]
pub struct Sps {
    pub sps_id: u8,
    pub profile_idc: u8, // 66 Baseline, 77 Main, 100 High (4:2:0 8-bit subset)
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub log2_max_frame_num: u8,      // 4..=16
    pub pic_order_cnt_type: u8,      // 0, 1, 2
    pub log2_max_poc_lsb: u8,        // 4..=16 (type 0)
    pub delta_pic_order_always_zero: bool,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom: i32,
    pub offsets_for_ref_frame: Vec<i32>,
    pub max_num_ref_frames: u8,      // 0..=16
    pub gaps_in_frame_num_allowed: bool,
    pub pic_width_in_mbs: u16,
    pub pic_height_in_map_units: u16,
    pub frame_mbs_only: bool,
    pub direct_8x8_inference: bool,
    pub crop_left: u32,
    pub crop_right: u32,
    pub crop_top: u32,
    pub crop_bottom: u32,
    pub color: FrameColorInfo,
    pub max_num_reorder_frames: u8,
}

fn skip_scaling_list(br: &mut BitReader<'_>, size: usize) -> Result<(), CodecError> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = br.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        last_scale = if next_scale == 0 { last_scale } else { next_scale };
    }
    Ok(())
}

fn skip_hrd_params(br: &mut BitReader<'_>) -> Result<(), CodecError> {
    let cpb_cnt_minus1 = br.read_ue()?;
    if cpb_cnt_minus1 > 31 {
        return Err(CodecError::InvalidSyntax("hrd cpb_cnt_minus1 > 31"));
    }
    let _bit_rate_scale = br.read_bits(4)?;
    let _cpb_size_scale = br.read_bits(4)?;
    for _ in 0..=cpb_cnt_minus1 {
        let _ = br.read_ue()?;
        let _ = br.read_ue()?;
        let _ = br.read_bit()?;
    }
    let _ = br.read_bits(5)?;
    let _ = br.read_bits(5)?;
    let _ = br.read_bits(5)?;
    let _ = br.read_bits(5)?;
    Ok(())
}

fn is_high_profile(profile_idc: u8) -> bool {
    matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134
    )
}

impl Sps {
    pub fn parse(rbsp: &[u8]) -> Result<Self, CodecError> {
        let mut br = BitReader::new(rbsp);
        let profile_idc = br.read_bits(8)? as u8;
        let constraint_flags = br.read_bits(8)? as u8;
        let level_idc = br.read_bits(8)? as u8;
        let sps_id_u32 = br.read_ue()?;
        if sps_id_u32 >= 32 {
            return Err(CodecError::InvalidSyntax("sps_id >= 32"));
        }
        let sps_id = sps_id_u32 as u8;

        let mut bit_depth = 8u8;
        if is_high_profile(profile_idc) {
            let chroma_format_idc = br.read_ue()?;
            if chroma_format_idc == 3 {
                let _separate_colour_plane = br.read_bool()?;
            }
            if chroma_format_idc != 1 {
                return Err(CodecError::UnsupportedFeature(
                    "only 4:2:0 chroma_format_idc == 1 is supported",
                ));
            }
            let bit_depth_luma_minus8 = br.read_ue()?;
            let bit_depth_chroma_minus8 = br.read_ue()?;
            if bit_depth_luma_minus8 != 0 || bit_depth_chroma_minus8 != 0 {
                return Err(CodecError::UnsupportedFeature(
                    "only 8-bit H.264 software decode is supported",
                ));
            }
            bit_depth = 8;
            let qpprime_y_zero_transform_bypass = br.read_bool()?;
            if qpprime_y_zero_transform_bypass {
                return Err(CodecError::UnsupportedFeature(
                    "qpprime_y_zero_transform_bypass not supported",
                ));
            }
            let seq_scaling_matrix_present = br.read_bool()?;
            if seq_scaling_matrix_present {
                for i in 0..8usize {
                    if br.read_bool()? {
                        skip_scaling_list(&mut br, if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }

        let log2_max_frame_num_minus4 = br.read_ue()?;
        if log2_max_frame_num_minus4 > 12 {
            return Err(CodecError::InvalidSyntax("log2_max_frame_num_minus4 > 12"));
        }
        let log2_max_frame_num = (log2_max_frame_num_minus4 + 4) as u8;

        let poc_type_u32 = br.read_ue()?;
        if poc_type_u32 > 2 {
            return Err(CodecError::InvalidSyntax("pic_order_cnt_type > 2"));
        }
        let pic_order_cnt_type = poc_type_u32 as u8;

        let mut log2_max_poc_lsb = 4u8;
        let mut delta_pic_order_always_zero = false;
        let mut offset_for_non_ref_pic = 0i32;
        let mut offset_for_top_to_bottom = 0i32;
        let mut offsets_for_ref_frame = Vec::new();

        match pic_order_cnt_type {
            0 => {
                let v = br.read_ue()?;
                if v > 12 {
                    return Err(CodecError::InvalidSyntax("log2_max_poc_lsb_minus4 > 12"));
                }
                log2_max_poc_lsb = (v + 4) as u8;
            }
            1 => {
                delta_pic_order_always_zero = br.read_bool()?;
                offset_for_non_ref_pic = br.read_se()?;
                offset_for_top_to_bottom = br.read_se()?;
                let num_cycle = br.read_ue()?;
                if num_cycle > 255 {
                    return Err(CodecError::InvalidSyntax(
                        "num_ref_frames_in_pic_order_cnt_cycle > 255",
                    ));
                }
                offsets_for_ref_frame.reserve(num_cycle as usize);
                for _ in 0..num_cycle {
                    offsets_for_ref_frame.push(br.read_se()?);
                }
            }
            _ => {}
        }

        let max_ref_u32 = br.read_ue()?;
        if max_ref_u32 as usize > MAX_DPB_FRAMES {
            return Err(CodecError::InvalidSyntax("max_num_ref_frames > 16"));
        }
        let max_num_ref_frames = max_ref_u32 as u8;
        let gaps_in_frame_num_allowed = br.read_bool()?;

        let width_mbs_minus1 = br.read_ue()?;
        let height_map_minus1 = br.read_ue()?;
        let pic_width_in_mbs_u32 = width_mbs_minus1
            .checked_add(1)
            .ok_or(CodecError::InvalidSyntax("pic_width_in_mbs overflow"))?;
        let pic_height_in_map_units_u32 = height_map_minus1
            .checked_add(1)
            .ok_or(CodecError::InvalidSyntax("pic_height_in_map_units overflow"))?;

        let coded_w = pic_width_in_mbs_u32.saturating_mul(16);
        let coded_h = pic_height_in_map_units_u32.saturating_mul(16);
        if coded_w == 0 || coded_h == 0 || coded_w > MAX_SW_WIDTH || coded_h > MAX_SW_HEIGHT {
            return Err(CodecError::DimensionOutOfBounds {
                width: coded_w,
                height: coded_h,
            });
        }
        let pic_width_in_mbs = pic_width_in_mbs_u32 as u16;
        let pic_height_in_map_units = pic_height_in_map_units_u32 as u16;

        let frame_mbs_only = br.read_bool()?;
        if !frame_mbs_only {
            let _mb_adaptive_frame_field = br.read_bool()?;
            return Err(CodecError::UnsupportedFeature(
                "interlaced H.264 (frame_mbs_only == 0)",
            ));
        }
        let direct_8x8_inference = br.read_bool()?;

        let (crop_left, crop_right, crop_top, crop_bottom) = if br.read_bool()? {
            let l = br.read_ue()?.saturating_mul(2);
            let r = br.read_ue()?.saturating_mul(2);
            let t = br.read_ue()?.saturating_mul(2);
            let b = br.read_ue()?.saturating_mul(2);
            (l, r, t, b)
        } else {
            (0, 0, 0, 0)
        };

        let mut color = FrameColorInfo {
            matrix: if coded_h >= 720 {
                ColorMatrix::Bt709
            } else {
                ColorMatrix::Bt601
            },
            full_range: false,
            bit_depth,
        };
        let is_baseline_no_reorder =
            pic_order_cnt_type == 2 || profile_idc == 66 || (constraint_flags & 0x40) != 0;
        let mut max_num_reorder_frames = if is_baseline_no_reorder {
            0
        } else {
            max_num_ref_frames.max(2).min(MAX_DPB_FRAMES as u8)
        };

        if br.read_bool()? {
            // VUI parameters (E.1.1)
            if br.read_bool()? {
                let aspect_ratio_idc = br.read_bits(8)?;
                if aspect_ratio_idc == 255 {
                    let _ = br.read_bits(16)?;
                    let _ = br.read_bits(16)?;
                }
            }
            if br.read_bool()? {
                let _ = br.read_bool()?;
            }
            if br.read_bool()? {
                let _video_format = br.read_bits(3)?;
                color.full_range = br.read_bool()?;
                if br.read_bool()? {
                    let _primaries = br.read_bits(8)?;
                    let _transfer = br.read_bits(8)?;
                    let matrix_coeffs = br.read_bits(8)?;
                    color.matrix = match matrix_coeffs {
                        1 => ColorMatrix::Bt709,
                        5 | 6 => ColorMatrix::Bt601,
                        9 | 10 => ColorMatrix::Bt2020,
                        _ => color.matrix,
                    };
                }
            }
            if br.read_bool()? {
                let _ = br.read_ue()?;
                let _ = br.read_ue()?;
            }
            if br.read_bool()? {
                let _ = br.read_bits(32)?;
                let _ = br.read_bits(32)?;
                let _ = br.read_bool()?;
            }
            let nal_hrd = br.read_bool()?;
            if nal_hrd {
                skip_hrd_params(&mut br)?;
            }
            let vcl_hrd = br.read_bool()?;
            if vcl_hrd {
                skip_hrd_params(&mut br)?;
            }
            if nal_hrd || vcl_hrd {
                let _ = br.read_bool()?;
            }
            let _pic_struct_present = br.read_bool()?;
            if br.read_bool()? {
                // bitstream_restriction_flag
                let _ = br.read_bool()?; // motion_vectors_over_pic_boundaries
                let _ = br.read_ue()?; // max_bytes_per_pic_denom
                let _ = br.read_ue()?; // max_bits_per_mb_denom
                let _ = br.read_ue()?; // log2_max_mv_length_horizontal
                let _ = br.read_ue()?; // log2_max_mv_length_vertical
                let reorder = br.read_ue()?;
                let _max_dec_frame_buffering = br.read_ue()?;
                max_num_reorder_frames = reorder.min(MAX_DPB_FRAMES as u32) as u8;
            }
        }

        let sps = Self {
            sps_id,
            profile_idc,
            constraint_flags,
            level_idc,
            log2_max_frame_num,
            pic_order_cnt_type,
            log2_max_poc_lsb,
            delta_pic_order_always_zero,
            offset_for_non_ref_pic,
            offset_for_top_to_bottom,
            offsets_for_ref_frame,
            max_num_ref_frames,
            gaps_in_frame_num_allowed,
            pic_width_in_mbs,
            pic_height_in_map_units,
            frame_mbs_only,
            direct_8x8_inference,
            crop_left,
            crop_right,
            crop_top,
            crop_bottom,
            color,
            max_num_reorder_frames,
        };
        let _ = sps.display_dims()?;
        Ok(sps)
    }

    pub fn coded_dims(&self) -> (u32, u32) {
        (
            u32::from(self.pic_width_in_mbs) * 16,
            u32::from(self.pic_height_in_map_units) * 16,
        )
    }

    pub fn display_dims(&self) -> Result<(u32, u32), CodecError> {
        let (cw, ch) = self.coded_dims();
        let crop_x = self.crop_left.saturating_add(self.crop_right);
        let crop_y = self.crop_top.saturating_add(self.crop_bottom);
        if crop_x >= cw || crop_y >= ch {
            return Err(CodecError::DimensionOutOfBounds {
                width: cw,
                height: ch,
            });
        }
        let dw = cw - crop_x;
        let dh = ch - crop_y;
        if dw < 2 || dh < 2 || dw > MAX_SW_WIDTH || dh > MAX_SW_HEIGHT || (dw & 1) != 0 || (dh & 1) != 0 {
            return Err(CodecError::DimensionOutOfBounds {
                width: dw,
                height: dh,
            });
        }
        Ok((dw, dh))
    }
}

#[derive(Clone, Debug)]
pub struct Pps {
    pub pps_id: u8,
    pub sps_id: u8,
    pub entropy_coding_cabac: bool, // false = CAVLC (Baseline/Main), true = CABAC (Main)
    pub bottom_field_pic_order_in_frame: bool,
    pub num_ref_idx_l0_default: u8, // 1..=32
    pub num_ref_idx_l1_default: u8, // 1..=32
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u8, // 0..=2
    pub pic_init_qp: i8,         // 0..=51
    pub chroma_qp_index_offset: i8, // -12..=12
    pub deblocking_filter_control_present: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt_present: bool,
    pub transform_8x8_mode: bool,
    pub second_chroma_qp_offset: i8,
}

impl Pps {
    pub fn parse(rbsp: &[u8]) -> Result<Self, CodecError> {
        let mut br = BitReader::new(rbsp);
        let pps_id_u32 = br.read_ue()?;
        if pps_id_u32 >= 256 {
            return Err(CodecError::InvalidSyntax("pps_id >= 256"));
        }
        let sps_id_u32 = br.read_ue()?;
        if sps_id_u32 >= 32 {
            return Err(CodecError::InvalidSyntax("pps sps_id >= 32"));
        }
        let entropy_coding_cabac = br.read_bool()?;
        let bottom_field_pic_order_in_frame = br.read_bool()?;
        let num_slice_groups_minus1 = br.read_ue()?;
        if num_slice_groups_minus1 != 0 {
            return Err(CodecError::UnsupportedFeature(
                "FMO (num_slice_groups_minus1 > 0) not supported",
            ));
        }
        let l0_minus1 = br.read_ue()?;
        let l1_minus1 = br.read_ue()?;
        if l0_minus1 > 31 || l1_minus1 > 31 {
            return Err(CodecError::InvalidSyntax("num_ref_idx_default > 32"));
        }
        let weighted_pred = br.read_bool()?;
        let weighted_bipred_idc = br.read_bits(2)? as u8;
        if weighted_bipred_idc > 2 {
            return Err(CodecError::InvalidSyntax("weighted_bipred_idc > 2"));
        }
        let pic_init_qp_minus26 = br.read_se()?;
        let pic_init_qp = 26i32.saturating_add(pic_init_qp_minus26);
        if !(0..=51).contains(&pic_init_qp) {
            return Err(CodecError::InvalidSyntax("pic_init_qp out of range 0..=51"));
        }
        let _pic_init_qs_minus26 = br.read_se()?;
        let chroma_qp_off = br.read_se()?;
        if !(-12..=12).contains(&chroma_qp_off) {
            return Err(CodecError::InvalidSyntax(
                "chroma_qp_index_offset out of range -12..=12",
            ));
        }
        let deblocking_filter_control_present = br.read_bool()?;
        let constrained_intra_pred = br.read_bool()?;
        let redundant_pic_cnt_present = br.read_bool()?;

        let mut transform_8x8_mode = false;
        let mut second_chroma_qp_offset = chroma_qp_off as i8;
        if br.more_rbsp_data() {
            transform_8x8_mode = br.read_bool()?;
            let pic_scaling_matrix_present = br.read_bool()?;
            if pic_scaling_matrix_present {
                let count = if transform_8x8_mode { 8 } else { 6 };
                for i in 0..count {
                    if br.read_bool()? {
                        skip_scaling_list(&mut br, if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
            let second_off = br.read_se()?;
            if !(-12..=12).contains(&second_off) {
                return Err(CodecError::InvalidSyntax(
                    "second_chroma_qp_index_offset out of range -12..=12",
                ));
            }
            second_chroma_qp_offset = second_off as i8;
        }

        Ok(Self {
            pps_id: pps_id_u32 as u8,
            sps_id: sps_id_u32 as u8,
            entropy_coding_cabac,
            bottom_field_pic_order_in_frame,
            num_ref_idx_l0_default: (l0_minus1 + 1) as u8,
            num_ref_idx_l1_default: (l1_minus1 + 1) as u8,
            weighted_pred,
            weighted_bipred_idc,
            pic_init_qp: pic_init_qp as i8,
            chroma_qp_index_offset: chroma_qp_off as i8,
            deblocking_filter_control_present,
            constrained_intra_pred,
            redundant_pic_cnt_present,
            transform_8x8_mode,
            second_chroma_qp_offset,
        })
    }
}
