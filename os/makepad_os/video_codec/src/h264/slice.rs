#![forbid(unsafe_code)]

//! H.264 Slice Header parser (ITU-T H.264 7.3.3).

use crate::bitstream::{BitReader, NalUnitType};
use crate::h264::sps_pps::{Pps, Sps};
use crate::CodecError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliceType {
    P,
    B,
    I,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefPicListMod {
    ShortTermSub(u32),
    ShortTermAdd(u32),
    LongTerm(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmcoOp {
    UnmarkShortTerm(u32),
    UnmarkLongTerm(u32),
    AssignLongTerm {
        diff_pic_num_minus1: u32,
        long_term_frame_idx: u32,
    },
    SetMaxLongTermIdx(i32),
    UnmarkAll,
    MarkCurrentAsLongTerm(u32),
}

#[derive(Clone, Debug)]
pub struct PredWeightTable {
    pub luma_log2_weight_denom: u8,
    pub chroma_log2_weight_denom: u8,
    pub l0: Vec<PredWeightEntry>,
    pub l1: Vec<PredWeightEntry>,
}

#[derive(Clone, Copy, Debug)]
pub struct PredWeightEntry {
    pub luma_weight: i16,
    pub luma_offset: i16,
    pub chroma_weight: [i16; 2],
    pub chroma_offset: [i16; 2],
}

#[derive(Clone, Debug)]
pub struct SliceHeader {
    pub first_mb_in_slice: u32,
    pub slice_type: SliceType,
    pub pps_id: u8,
    pub frame_num: u32,
    pub idr_pic_id: Option<u32>,
    pub pic_order_cnt_lsb: u32,
    pub delta_poc_bottom: i32,
    pub delta_poc: [i32; 2],
    pub direct_spatial_mv_pred: bool,
    pub num_ref_idx_l0: u8,
    pub num_ref_idx_l1: u8,
    pub ref_mod_l0: Vec<RefPicListMod>,
    pub ref_mod_l1: Vec<RefPicListMod>,
    pub weight_table: Option<PredWeightTable>,
    pub no_output_of_prior_pics: bool,
    pub long_term_reference_flag: bool,
    pub adaptive_ref_marking: Vec<MmcoOp>,
    pub cabac_init_idc: u8,         // 0..=2
    pub slice_qp: i8,               // 0..=51
    pub disable_deblocking_idc: u8, // 0, 1, 2
    pub slice_alpha_c0_offset: i8,
    pub slice_beta_offset: i8,
}

fn parse_ref_list_mod(br: &mut BitReader<'_>, out: &mut Vec<RefPicListMod>) -> Result<(), CodecError> {
    if !br.read_bool()? {
        return Ok(());
    }
    for _ in 0..32 {
        let op = br.read_ue()?;
        match op {
            0 => out.push(RefPicListMod::ShortTermSub(br.read_ue()?)),
            1 => out.push(RefPicListMod::ShortTermAdd(br.read_ue()?)),
            2 => out.push(RefPicListMod::LongTerm(br.read_ue()?)),
            3 => return Ok(()),
            _ => return Err(CodecError::InvalidSyntax("invalid modification_of_pic_nums_idc")),
        }
    }
    Err(CodecError::InvalidSyntax("ref_pic_list_modification too long"))
}

fn parse_weight_list(
    br: &mut BitReader<'_>,
    count: usize,
    luma_denom: u8,
    chroma_denom: u8,
) -> Result<Vec<PredWeightEntry>, CodecError> {
    let default_lw = 1i16 << luma_denom;
    let default_cw = 1i16 << chroma_denom;
    let mut list = Vec::with_capacity(count);
    for _ in 0..count {
        let mut entry = PredWeightEntry {
            luma_weight: default_lw,
            luma_offset: 0,
            chroma_weight: [default_cw, default_cw],
            chroma_offset: [0, 0],
        };
        if br.read_bool()? {
            let w = br.read_se()?;
            let o = br.read_se()?;
            if !(-128..=127).contains(&w) || !(-128..=127).contains(&o) {
                return Err(CodecError::InvalidSyntax("luma weight/offset out of i8 range"));
            }
            entry.luma_weight = w as i16;
            entry.luma_offset = o as i16;
        }
        if br.read_bool()? {
            for j in 0..2 {
                let w = br.read_se()?;
                let o = br.read_se()?;
                if !(-128..=127).contains(&w) || !(-128..=127).contains(&o) {
                    return Err(CodecError::InvalidSyntax("chroma weight/offset out of i8 range"));
                }
                entry.chroma_weight[j] = w as i16;
                entry.chroma_offset[j] = o as i16;
            }
        }
        list.push(entry);
    }
    Ok(list)
}

impl SliceHeader {
    pub fn parse(
        br: &mut BitReader<'_>,
        nal_ref_idc: u8,
        nal_type: NalUnitType,
        sps: &Sps,
        pps: &Pps,
    ) -> Result<Self, CodecError> {
        let first_mb_in_slice = br.read_ue()?;
        let total_mbs = u32::from(sps.pic_width_in_mbs) * u32::from(sps.pic_height_in_map_units);
        if first_mb_in_slice >= total_mbs {
            return Err(CodecError::InvalidSyntax("first_mb_in_slice out of bounds"));
        }

        let raw_slice_type = br.read_ue()?;
        if raw_slice_type > 9 {
            return Err(CodecError::InvalidSyntax("slice_type > 9"));
        }
        let slice_type = match raw_slice_type % 5 {
            0 => SliceType::P,
            1 => SliceType::B,
            2 => SliceType::I,
            _ => return Err(CodecError::UnsupportedFeature("SP/SI slice not supported")),
        };

        let pps_id_u32 = br.read_ue()?;
        if pps_id_u32 >= 256 || pps_id_u32 as u8 != pps.pps_id {
            return Err(CodecError::InvalidSyntax("slice pps_id mismatch"));
        }
        let pps_id = pps_id_u32 as u8;

        let frame_num = br.read_bits(sps.log2_max_frame_num)?;
        let idr_pic_id = if nal_type == NalUnitType::IdrSlice {
            Some(br.read_ue()?)
        } else {
            None
        };

        let mut pic_order_cnt_lsb = 0u32;
        let mut delta_poc_bottom = 0i32;
        let mut delta_poc = [0i32; 2];
        match sps.pic_order_cnt_type {
            0 => {
                pic_order_cnt_lsb = br.read_bits(sps.log2_max_poc_lsb)?;
                if pps.bottom_field_pic_order_in_frame {
                    delta_poc_bottom = br.read_se()?;
                }
            }
            1 if !sps.delta_pic_order_always_zero => {
                delta_poc[0] = br.read_se()?;
                if pps.bottom_field_pic_order_in_frame {
                    delta_poc[1] = br.read_se()?;
                }
            }
            _ => {}
        }

        if pps.redundant_pic_cnt_present {
            let _redundant_pic_cnt = br.read_ue()?;
        }

        let direct_spatial_mv_pred = if slice_type == SliceType::B {
            br.read_bool()?
        } else {
            true
        };

        let mut num_ref_idx_l0 = pps.num_ref_idx_l0_default;
        let mut num_ref_idx_l1 = pps.num_ref_idx_l1_default;
        if matches!(slice_type, SliceType::P | SliceType::B) && br.read_bool()? {
            let l0_m1 = br.read_ue()?;
            if l0_m1 > 31 {
                return Err(CodecError::InvalidSyntax("num_ref_idx_l0_active_minus1 > 31"));
            }
            num_ref_idx_l0 = (l0_m1 + 1) as u8;
            if slice_type == SliceType::B {
                let l1_m1 = br.read_ue()?;
                if l1_m1 > 31 {
                    return Err(CodecError::InvalidSyntax("num_ref_idx_l1_active_minus1 > 31"));
                }
                num_ref_idx_l1 = (l1_m1 + 1) as u8;
            }
        }

        let mut ref_mod_l0 = Vec::new();
        let mut ref_mod_l1 = Vec::new();
        if slice_type != SliceType::I {
            parse_ref_list_mod(br, &mut ref_mod_l0)?;
            if slice_type == SliceType::B {
                parse_ref_list_mod(br, &mut ref_mod_l1)?;
            }
        }

        let weight_table = if (pps.weighted_pred && slice_type == SliceType::P)
            || (pps.weighted_bipred_idc == 1 && slice_type == SliceType::B)
        {
            let luma_denom = br.read_ue()?;
            let chroma_denom = br.read_ue()?;
            if luma_denom > 7 || chroma_denom > 7 {
                return Err(CodecError::InvalidSyntax("pred_weight_table denom > 7"));
            }
            let l0 = parse_weight_list(br, num_ref_idx_l0 as usize, luma_denom as u8, chroma_denom as u8)?;
            let l1 = if slice_type == SliceType::B {
                parse_weight_list(br, num_ref_idx_l1 as usize, luma_denom as u8, chroma_denom as u8)?
            } else {
                Vec::new()
            };
            Some(PredWeightTable {
                luma_log2_weight_denom: luma_denom as u8,
                chroma_log2_weight_denom: chroma_denom as u8,
                l0,
                l1,
            })
        } else {
            None
        };

        let mut no_output_of_prior_pics = false;
        let mut long_term_reference_flag = false;
        let mut adaptive_ref_marking = Vec::new();
        if nal_ref_idc != 0 {
            if nal_type == NalUnitType::IdrSlice {
                no_output_of_prior_pics = br.read_bool()?;
                long_term_reference_flag = br.read_bool()?;
            } else if br.read_bool()? {
                for _ in 0..32 {
                    let op = br.read_ue()?;
                    match op {
                        0 => break,
                        1 => adaptive_ref_marking.push(MmcoOp::UnmarkShortTerm(br.read_ue()?)),
                        2 => adaptive_ref_marking.push(MmcoOp::UnmarkLongTerm(br.read_ue()?)),
                        3 => {
                            let diff = br.read_ue()?;
                            let lt_idx = br.read_ue()?;
                            adaptive_ref_marking.push(MmcoOp::AssignLongTerm {
                                diff_pic_num_minus1: diff,
                                long_term_frame_idx: lt_idx,
                            });
                        }
                        4 => {
                            let max_lt_plus1 = br.read_ue()?;
                            adaptive_ref_marking
                                .push(MmcoOp::SetMaxLongTermIdx(max_lt_plus1 as i32 - 1));
                        }
                        5 => adaptive_ref_marking.push(MmcoOp::UnmarkAll),
                        6 => adaptive_ref_marking.push(MmcoOp::MarkCurrentAsLongTerm(br.read_ue()?)),
                        _ => return Err(CodecError::InvalidSyntax("invalid MMCO operation")),
                    }
                }
            }
        }

        let cabac_init_idc = if pps.entropy_coding_cabac && slice_type != SliceType::I {
            let idc = br.read_ue()?;
            if idc > 2 {
                return Err(CodecError::InvalidSyntax("cabac_init_idc > 2"));
            }
            idc as u8
        } else {
            0
        };

        let slice_qp_delta = br.read_se()?;
        let slice_qp = i32::from(pps.pic_init_qp).saturating_add(slice_qp_delta);
        if !(0..=51).contains(&slice_qp) {
            return Err(CodecError::InvalidSyntax("slice_qp out of range 0..=51"));
        }

        let mut disable_deblocking_idc = 0u8;
        let mut slice_alpha_c0_offset = 0i8;
        let mut slice_beta_offset = 0i8;
        if pps.deblocking_filter_control_present {
            let idc = br.read_ue()?;
            if idc > 2 {
                return Err(CodecError::InvalidSyntax("disable_deblocking_filter_idc > 2"));
            }
            disable_deblocking_idc = idc as u8;
            if disable_deblocking_idc != 1 {
                let alpha_div2 = br.read_se()?;
                let beta_div2 = br.read_se()?;
                if !(-6..=6).contains(&alpha_div2) || !(-6..=6).contains(&beta_div2) {
                    return Err(CodecError::InvalidSyntax("deblocking offset out of range -6..=6"));
                }
                slice_alpha_c0_offset = (alpha_div2 * 2) as i8;
                slice_beta_offset = (beta_div2 * 2) as i8;
            }
        }

        Ok(Self {
            first_mb_in_slice,
            slice_type,
            pps_id,
            frame_num,
            idr_pic_id,
            pic_order_cnt_lsb,
            delta_poc_bottom,
            delta_poc,
            direct_spatial_mv_pred,
            num_ref_idx_l0,
            num_ref_idx_l1,
            ref_mod_l0,
            ref_mod_l1,
            weight_table,
            no_output_of_prior_pics,
            long_term_reference_flag,
            adaptive_ref_marking,
            cabac_init_idc,
            slice_qp: slice_qp as i8,
            disable_deblocking_idc,
            slice_alpha_c0_offset,
            slice_beta_offset,
        })
    }
}

/// Peek `pps_id` from the start of a slice RBSP (`first_mb_in_slice`, `slice_type`, `pps_id`)
/// so the decoder can locate the active PPS/SPS before calling `SliceHeader::parse`.
pub fn peek_slice_pps_id(rbsp: &[u8]) -> Result<u8, CodecError> {
    let mut br = BitReader::new(rbsp);
    let _first_mb = br.read_ue()?;
    let _slice_type = br.read_ue()?;
    let pps_id = br.read_ue()?;
    if pps_id >= 256 {
        return Err(CodecError::InvalidSyntax("slice pps_id >= 256"));
    }
    Ok(pps_id as u8)
}

use crate::h264::cabac::{CabacDecoder, ResidualBlockCat};
use crate::h264::dpb::Dpb;
use crate::h264::inter::MotionVec;
use crate::h264::intra::{
    chroma_qp, dequant_idct_4x4_add, predict_intra_16x16, predict_intra_4x4,
    predict_intra_chroma_8x8,
};
use crate::h264::{
    apply_chroma_residual, apply_i16x16_residual, decode_skip_mb, scan_to_raster, FrameDecodeState,
    BLK4X4_XY,
};

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_slice_cabac(
    st: &mut FrameDecodeState,
    cabac: &mut CabacDecoder<'_>,
    header: &SliceHeader,
    pps: &Pps,
    dpb: &Dpb,
    ref_l0: &[usize],
    ref_l1: &[usize],
) -> Result<(), CodecError> {
    let total_mbs = st.mb_w * st.mb_h;
    let mut mb_addr = header.first_mb_in_slice as usize;
    let mut qp_y = header.slice_qp;
    let mut prev_qp_delta_nz = false;

    while mb_addr < total_mbs {
        let mb_x = mb_addr % st.mb_w;
        let mb_y = mb_addr / st.mb_w;
        let mb_idx = mb_addr;
        st.mb_info[mb_idx].slice_id = st.slice_counter;
        let avail_l = st.avail_left(mb_x, mb_y);
        let avail_t = st.avail_top(mb_x, mb_y);

        if header.slice_type != SliceType::I {
            let inc_l = usize::from(avail_l && !st.mb_skipped[mb_idx - 1]);
            let inc_t = usize::from(avail_t && !st.mb_skipped[mb_idx - st.mb_w]);
            if cabac.decode_mb_skip_flag(inc_l + inc_t, header.slice_type == SliceType::B)? {
                decode_skip_mb(st, header, pps, dpb, ref_l0, ref_l1, mb_x, mb_y, qp_y);
                prev_qp_delta_nz = false;
                if cabac.decode_terminate()? == 1 {
                    break;
                }
                mb_addr += 1;
                continue;
            }
        }

        let ctx_a = if avail_l { u8::from(st.mb_type_raw[mb_idx - 1] != 0) } else { 0 };
        let ctx_b = if avail_t { u8::from(st.mb_type_raw[mb_idx - st.mb_w] != 0) } else { 0 };
        let mb_type = cabac.decode_mb_type(header.slice_type, ctx_a, ctx_b)?;
        st.mb_type_raw[mb_idx] = mb_type;

        let is_intra_i_type = match header.slice_type {
            SliceType::I => Some(mb_type),
            SliceType::P if mb_type >= 5 => Some(mb_type - 5),
            SliceType::B if mb_type >= 23 => Some(mb_type - 23),
            _ => None,
        };

        if let Some(i_type) = is_intra_i_type {
            st.mb_info[mb_idx].is_intra = true;
            if i_type == 0 {
                let stride4 = st.mb_w * 4;
                let mut modes = [2u8; 16];
                for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
                    let gx = mb_x * 4 + bx4;
                    let gy = mb_y * 4 + by4;
                    let has_l = bx4 > 0 || avail_l;
                    let has_t = by4 > 0 || avail_t;
                    let pred = if has_l && has_t {
                        st.i4_modes[gy * stride4 + gx - 1].min(st.i4_modes[(gy - 1) * stride4 + gx])
                    } else {
                        2
                    };
                    let mode = match cabac.decode_intra4x4_pred_mode()? {
                        None => pred,
                        Some(rem) => if rem < pred { rem } else { rem + 1 },
                    };
                    modes[idx] = mode;
                    st.i4_modes[gy * stride4 + gx] = mode;
                }
                let cm = cabac.decode_intra_chroma_pred_mode(
                    avail_l && st.mb_chroma_mode[mb_idx - 1] != 0,
                    avail_t && st.mb_chroma_mode[mb_idx - st.mb_w] != 0,
                )?;
                st.mb_chroma_mode[mb_idx] = cm;
                let cbp = cabac.decode_cbp([0; 4], [0; 2])?;
                st.mb_cbp[mb_idx] = cbp;
                let cbp_luma = cbp & 0x0F;
                let cbp_chroma = cbp >> 4;
                if cbp != 0 {
                    let d = cabac.decode_mb_qp_delta(prev_qp_delta_nz)?;
                    prev_qp_delta_nz = d != 0;
                    qp_y = ((i32::from(qp_y) + i32::from(d) + 52) % 52) as i8;
                } else {
                    prev_qp_delta_nz = false;
                }
                let qp_c = chroma_qp(qp_y, pps.chroma_qp_index_offset);
                st.mb_info[mb_idx].qp_y = qp_y;
                st.mb_info[mb_idx].qp_c = qp_c as i8;
                for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
                    let has_l = bx4 > 0 || avail_l;
                    let has_t = by4 > 0 || avail_t;
                    let has_tl = (bx4 > 0 && by4 > 0) || (bx4 == 0 && by4 > 0 && avail_l) || (by4 == 0 && bx4 > 0 && avail_t) || (bx4 == 0 && by4 == 0 && avail_l && avail_t);
                    let has_tr = has_t && !(bx4 == 3 && by4 > 0) && !(bx4 == 1 && (by4 == 1 || by4 == 3)) && (mb_x * 4 + bx4 + 1 < st.mb_w * 4);
                    predict_intra_4x4(&mut st.y, st.coded_w, mb_x * 16 + bx4 * 4, mb_y * 16 + by4 * 4, modes[idx], has_l, has_t, has_tr, has_tl);
                    if (cbp_luma & (1 << (idx / 4))) != 0 {
                        let mut scan = [0i32; 16];
                        if cabac.decode_residual_block_4x4(ResidualBlockCat::Luma4x4, 0, 16, &mut scan)? {
                            st.mb_info[mb_idx].cbp_luma_4x4_mask |= 1u16 << (by4 * 4 + bx4);
                            let raster = scan_to_raster(&scan, 0);
                            dequant_idct_4x4_add(&raster, qp_y as u8, false, &mut st.y, st.coded_w, mb_x * 16 + bx4 * 4, mb_y * 16 + by4 * 4);
                        }
                    }
                }
                let cw = st.coded_w / 2;
                predict_intra_chroma_8x8(&mut st.u, cw, mb_x, mb_y, cm, avail_l, avail_t);
                predict_intra_chroma_8x8(&mut st.v, cw, mb_x, mb_y, cm, avail_l, avail_t);
                decode_chroma_residual_cabac(st, cabac, mb_x, mb_y, cbp_chroma, qp_c)?;
            } else if i_type <= 24 {
                let mode = (i_type - 1) & 3;
                let cbp_chroma = ((i_type - 1) >> 2) % 3;
                let cbp_luma = if i_type >= 13 { 15u8 } else { 0u8 };
                let cm = cabac.decode_intra_chroma_pred_mode(
                    avail_l && st.mb_chroma_mode[mb_idx - 1] != 0,
                    avail_t && st.mb_chroma_mode[mb_idx - st.mb_w] != 0,
                )?;
                st.mb_chroma_mode[mb_idx] = cm;
                let d = cabac.decode_mb_qp_delta(prev_qp_delta_nz)?;
                prev_qp_delta_nz = d != 0;
                qp_y = ((i32::from(qp_y) + i32::from(d) + 52) % 52) as i8;
                let qp_c = chroma_qp(qp_y, pps.chroma_qp_index_offset);
                st.mb_info[mb_idx].qp_y = qp_y;
                st.mb_info[mb_idx].qp_c = qp_c as i8;

                predict_intra_16x16(&mut st.y, st.coded_w, mb_x, mb_y, mode, avail_l, avail_t);
                let mut dc_scan = [0i32; 16];
                let _ = cabac.decode_residual_block_4x4(ResidualBlockCat::Luma16x16Dc, 0, 16, &mut dc_scan)?;
                let mut ac_blocks = [[0i32; 16]; 16];
                if cbp_luma != 0 {
                    for blk in &mut ac_blocks {
                        let _ = cabac.decode_residual_block_4x4(ResidualBlockCat::Luma16x16Ac, 0, 15, blk)?;
                    }
                }
                apply_i16x16_residual(st, mb_x, mb_y, qp_y as u8, &dc_scan, &ac_blocks, cbp_luma);
                let cw = st.coded_w / 2;
                predict_intra_chroma_8x8(&mut st.u, cw, mb_x, mb_y, cm, avail_l, avail_t);
                predict_intra_chroma_8x8(&mut st.v, cw, mb_x, mb_y, cm, avail_l, avail_t);
                decode_chroma_residual_cabac(st, cabac, mb_x, mb_y, cbp_chroma, qp_c)?;
            } else {
                return Err(CodecError::UnsupportedFeature("CABAC I_PCM not supported"));
            }
        } else {
            st.mb_info[mb_idx].is_intra = false;
            if header.slice_type == SliceType::P && mb_type == 0 {
                let r0 = if header.num_ref_idx_l0 > 1 { cabac.decode_ref_idx(0, false, false)? as i8 } else { 0 };
                let dx = cabac.decode_mvd(40, 0)?;
                let dy = cabac.decode_mvd(47, 0)?;
                let mvp = st.predict_mv(mb_x, mb_y, 0, 0, 4, 0, r0);
                let mv = MotionVec { x: mvp.x.wrapping_add(dx), y: mvp.y.wrapping_add(dy) };
                st.set_part_mv(mb_idx, 0, 0, 4, 4, 0, r0, mv);
                st.mb_mvd_l0[mb_idx].fill(MotionVec { x: dx, y: dy });
                st.render_inter_part(dpb, ref_l0, &[], header, mb_x, mb_y, 0, 0, 4, 4, r0, mv, -1, MotionVec::default());
            } else if header.slice_type == SliceType::B && mb_type <= 3 {
                let use_l0 = mb_type == 0 || mb_type == 1 || mb_type == 3;
                let use_l1 = mb_type == 0 || mb_type == 2 || mb_type == 3;
                let r0 = if mb_type == 0 {
                    if ref_l0.is_empty() { -1 } else { 0 }
                } else if use_l0 && header.num_ref_idx_l0 > 1 {
                    cabac.decode_ref_idx(0, false, false)? as i8
                } else if use_l0 {
                    0
                } else {
                    -1
                };
                let r1 = if mb_type == 0 {
                    if ref_l1.is_empty() { -1 } else { 0 }
                } else if use_l1 && header.num_ref_idx_l1 > 1 {
                    cabac.decode_ref_idx(1, false, false)? as i8
                } else if use_l1 {
                    0
                } else {
                    -1
                };
                let mv0 = if mb_type > 0 && use_l0 {
                    let dx = cabac.decode_mvd(40, 0)?;
                    let dy = cabac.decode_mvd(47, 0)?;
                    let p = st.predict_mv(mb_x, mb_y, 0, 0, 4, 0, r0);
                    MotionVec { x: p.x.wrapping_add(dx), y: p.y.wrapping_add(dy) }
                } else if r0 >= 0 {
                    st.predict_mv(mb_x, mb_y, 0, 0, 4, 0, r0)
                } else {
                    MotionVec::default()
                };
                let mv1 = if mb_type > 0 && use_l1 {
                    let dx = cabac.decode_mvd(40, 0)?;
                    let dy = cabac.decode_mvd(47, 0)?;
                    let p = st.predict_mv(mb_x, mb_y, 0, 0, 4, 1, r1);
                    MotionVec { x: p.x.wrapping_add(dx), y: p.y.wrapping_add(dy) }
                } else if r1 >= 0 {
                    st.predict_mv(mb_x, mb_y, 0, 0, 4, 1, r1)
                } else {
                    MotionVec::default()
                };
                st.set_part_mv(mb_idx, 0, 0, 4, 4, 0, r0, mv0);
                st.set_part_mv(mb_idx, 0, 0, 4, 4, 1, r1, mv1);
                st.render_inter_part(dpb, ref_l0, ref_l1, header, mb_x, mb_y, 0, 0, 4, 4, r0, mv0, r1, mv1);
            } else {
                return Err(CodecError::UnsupportedFeature("CABAC sub-16x16 inter partition"));
            }

            let cbp = cabac.decode_cbp([0; 4], [0; 2])?;
            st.mb_cbp[mb_idx] = cbp;
            let cbp_luma = cbp & 0x0F;
            let cbp_chroma = cbp >> 4;
            if cbp != 0 {
                let d = cabac.decode_mb_qp_delta(prev_qp_delta_nz)?;
                prev_qp_delta_nz = d != 0;
                qp_y = ((i32::from(qp_y) + i32::from(d) + 52) % 52) as i8;
            } else {
                prev_qp_delta_nz = false;
            }
            let qp_c = chroma_qp(qp_y, pps.chroma_qp_index_offset);
            st.mb_info[mb_idx].qp_y = qp_y;
            st.mb_info[mb_idx].qp_c = qp_c as i8;
            for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
                if (cbp_luma & (1 << (idx / 4))) != 0 {
                    let mut scan = [0i32; 16];
                    if cabac.decode_residual_block_4x4(ResidualBlockCat::Luma4x4, 0, 16, &mut scan)? {
                        st.mb_info[mb_idx].cbp_luma_4x4_mask |= 1u16 << (by4 * 4 + bx4);
                        let raster = scan_to_raster(&scan, 0);
                        dequant_idct_4x4_add(&raster, qp_y as u8, false, &mut st.y, st.coded_w, mb_x * 16 + bx4 * 4, mb_y * 16 + by4 * 4);
                    }
                }
            }
            decode_chroma_residual_cabac(st, cabac, mb_x, mb_y, cbp_chroma, qp_c)?;
        }

        if cabac.decode_terminate()? == 1 {
            break;
        }
        mb_addr += 1;
    }
    Ok(())
}

fn decode_chroma_residual_cabac(
    st: &mut FrameDecodeState,
    cabac: &mut CabacDecoder<'_>,
    mb_x: usize,
    mb_y: usize,
    cbp_chroma: u8,
    qp_c: u8,
) -> Result<(), CodecError> {
    if cbp_chroma == 0 {
        return Ok(());
    }
    let mut u_dc_tmp = [0i32; 16];
    let mut v_dc_tmp = [0i32; 16];
    let _ = cabac.decode_residual_block_4x4(ResidualBlockCat::ChromaDc, 0, 4, &mut u_dc_tmp)?;
    let _ = cabac.decode_residual_block_4x4(ResidualBlockCat::ChromaDc, 0, 4, &mut v_dc_tmp)?;
    let u_dc = [u_dc_tmp[0], u_dc_tmp[1], u_dc_tmp[2], u_dc_tmp[3]];
    let v_dc = [v_dc_tmp[0], v_dc_tmp[1], v_dc_tmp[2], v_dc_tmp[3]];
    let mut u_ac = [[0i32; 16]; 4];
    let mut v_ac = [[0i32; 16]; 4];
    if cbp_chroma >= 2 {
        for blk in &mut u_ac {
            let _ = cabac.decode_residual_block_4x4(ResidualBlockCat::ChromaAc, 0, 15, blk)?;
        }
        for blk in &mut v_ac {
            let _ = cabac.decode_residual_block_4x4(ResidualBlockCat::ChromaAc, 0, 15, blk)?;
        }
    }
    let cw = st.coded_w / 2;
    apply_chroma_residual(&mut st.u, cw, mb_x, mb_y, qp_c, &u_dc, &u_ac, cbp_chroma >= 2);
    apply_chroma_residual(&mut st.v, cw, mb_x, mb_y, qp_c, &v_dc, &v_ac, cbp_chroma >= 2);
    Ok(())
}
