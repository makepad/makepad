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
