#![forbid(unsafe_code)]

//! Pure-Rust H.264 Baseline/Main (CAVLC + CABAC, I/P/B slices) software decoder.

pub mod cabac;
pub mod cabac_tables;
pub mod cavlc;
pub mod deblock;
pub mod dpb;
pub mod inter;
pub mod intra;
pub mod slice;
pub mod sps_pps;

use crate::bitstream::{parse_annex_b_nals, BitReader, NalUnit, NalUnitType};
use crate::h264::cabac::CabacDecoder;
use crate::h264::cavlc::{decode_slice_cavlc, ZIGZAG_4X4};
use crate::h264::deblock::{deblock_frame, MbDeblockInfo};
use crate::h264::dpb::{Dpb, DpbSlot};
use crate::h264::inter::{
    apply_unipred_weight, blend_bipred, mc_chroma_block, mc_luma_block, median_mv_pred, MotionVec,
};
use crate::h264::intra::{
    chroma_qp, dequant_idct_4x4_add, inv_hadamard_dequant_2x2, inv_hadamard_dequant_4x4,
};
use crate::h264::slice::{decode_slice_cabac, peek_slice_pps_id, SliceHeader, SliceType};
use crate::h264::sps_pps::{Pps, Sps};
use crate::{validate_coded_dims, CodecError, Nv12Frame};

/// Map H.264 4x4 block scan index `0..16` -> `(bx4, by4)` inside a 16x16 macroblock.
pub(crate) const BLK4X4_XY: [(usize, usize); 16] = [
    (0, 0), (1, 0), (0, 1), (1, 1),
    (2, 0), (3, 0), (2, 1), (3, 1),
    (0, 2), (1, 2), (0, 3), (1, 3),
    (2, 2), (3, 2), (2, 3), (3, 3),
];

/// Map chroma 4x4 subblock index `0..4` -> `(bx4, by4)` inside an 8x8 chroma macroblock.
pub(crate) const CHROMA4X4_XY: [(usize, usize); 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];

/// Top-level stateful H.264 Baseline/Main decoder.
pub struct H264Decoder {
    sps: [Option<Sps>; 32],
    pps: [Option<Pps>; 256],
    dpb: Dpb,
    active_sps: Option<u8>,
    prev_poc_msb: i32,
    prev_poc_lsb: u32,
    prev_frame_num: u32,
    frame_num_offset: i32,
    last_crop: (u32, u32, u32, u32),
}

impl Default for H264Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl H264Decoder {
    pub fn new() -> Self {
        Self {
            sps: std::array::from_fn(|_| None),
            pps: std::array::from_fn(|_| None),
            dpb: Dpb::new(),
            active_sps: None,
            prev_poc_msb: 0,
            prev_poc_lsb: 0,
            prev_frame_num: 0,
            frame_num_offset: 0,
            last_crop: (0, 0, 0, 0),
        }
    }

    pub fn reset(&mut self) {
        self.dpb.clear();
        self.prev_poc_msb = 0;
        self.prev_poc_lsb = 0;
        self.prev_frame_num = 0;
        self.frame_num_offset = 0;
    }

    pub fn dpb(&self) -> &Dpb {
        &self.dpb
    }

    pub fn active_sps(&self) -> Option<&Sps> {
        self.active_sps.and_then(|id| self.sps[usize::from(id)].as_ref())
    }

    pub fn pps(&self, id: u8) -> Option<&Pps> {
        self.pps[usize::from(id)].as_ref()
    }

    /// Feed one Annex-B access unit (SPS/PPS + one or more slices). Appends ready display-order NV12 frames.
    pub fn decode_annex_b(
        &mut self,
        annex_b: &[u8],
        pts_100ns: i64,
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) -> Result<(), CodecError> {
        let nals = parse_annex_b_nals(annex_b);
        self.decode_nals(&nals, pts_100ns, recycle_buf, out)
    }

    pub fn decode_nals(
        &mut self,
        nals: &[NalUnit],
        pts_100ns: i64,
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) -> Result<(), CodecError> {
        let mut frame_ctx: Option<FrameDecodeState> = None;

        for nal in nals {
            match nal.nal_type {
                NalUnitType::Sps => {
                    let parsed = Sps::parse(&nal.rbsp)?;
                    let id = parsed.sps_id;
                    self.sps[usize::from(id)] = Some(parsed);
                }
                NalUnitType::Pps => {
                    let parsed = Pps::parse(&nal.rbsp)?;
                    let id = parsed.pps_id;
                    self.pps[usize::from(id)] = Some(parsed);
                }
                NalUnitType::IdrSlice | NalUnitType::NonIdrSlice => {
                    let pps_id = peek_slice_pps_id(&nal.rbsp)?;
                    let pps = self.pps[usize::from(pps_id)]
                        .as_ref()
                        .ok_or(CodecError::MissingParameterSet("PPS not found"))?
                        .clone();
                    let sps = self.sps[usize::from(pps.sps_id)]
                        .as_ref()
                        .ok_or(CodecError::MissingParameterSet("SPS not found"))?
                        .clone();
                    if pps.transform_8x8_mode {
                        return Err(CodecError::UnsupportedFeature(
                            "H.264 High 8x8 transform not supported in SW decoder",
                        ));
                    }
                    let mut br = BitReader::new(&nal.rbsp);
                    let header = SliceHeader::parse(&mut br, nal.nal_ref_idc, nal.nal_type, &sps, &pps)?;

                    if header.first_mb_in_slice == 0 {
                        if let Some(prev) = frame_ctx.take() {
                            self.commit_frame(prev, recycle_buf, out);
                        }
                    }

                    let is_idr = nal.nal_type == NalUnitType::IdrSlice;
                    if frame_ctx.is_none() {
                        let (cw, ch) = sps.coded_dims();
                        let _ = validate_coded_dims(cw, ch)?;
                        let poc = Dpb::compute_poc(
                            &header,
                            &sps,
                            is_idr,
                            nal.nal_ref_idc,
                            &mut self.prev_poc_msb,
                            &mut self.prev_poc_lsb,
                            &mut self.prev_frame_num,
                            &mut self.frame_num_offset,
                        );
                        self.active_sps = Some(sps.sps_id);
                        self.last_crop = (sps.crop_left, sps.crop_right, sps.crop_top, sps.crop_bottom);
                        let mb_w = usize::from(sps.pic_width_in_mbs);
                        let mb_h = usize::from(sps.pic_height_in_map_units);
                        frame_ctx = Some(FrameDecodeState::new(
                            cw as usize,
                            ch as usize,
                            mb_w,
                            mb_h,
                            pts_100ns,
                            poc,
                            is_idr,
                            nal.nal_ref_idc,
                            sps.clone(),
                            header.clone(),
                        ));
                    }

                    let st = frame_ctx.as_mut().unwrap();
                    let (ref_l0, ref_l1) = self.dpb.build_ref_lists(&header, &sps, st.poc);
                    st.slice_counter = st.slice_counter.wrapping_add(1);
                    if pps.entropy_coding_cabac {
                        br.align_to_byte();
                        let slice_bytes = br.byte_slice_from_aligned()?;
                        let mut cabac = CabacDecoder::new(
                            slice_bytes,
                            header.slice_qp,
                            header.slice_type,
                            header.cabac_init_idc,
                        )?;
                        decode_slice_cabac(st, &mut cabac, &header, &pps, &self.dpb, &ref_l0, &ref_l1)?;
                    } else {
                        decode_slice_cavlc(st, &mut br, &header, &pps, &self.dpb, &ref_l0, &ref_l1)?;
                    }
                }
                NalUnitType::Sei
                | NalUnitType::Aud
                | NalUnitType::Filler
                | NalUnitType::EndOfSeq
                | NalUnitType::EndOfStream
                | NalUnitType::Other(_) => {}
            }
        }

        if let Some(f) = frame_ctx.take() {
            self.commit_frame(f, recycle_buf, out);
        }
        Ok(())
    }

    fn commit_frame(
        &mut self,
        mut st: FrameDecodeState,
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) {
        let cw = st.coded_w;
        let ch = st.coded_h;
        let uv_w = cw / 2;
        let uv_h = ch / 2;
        let mut uv = vec![128u8; cw * uv_h];
        for r in 0..uv_h {
            let dst_row = r * cw;
            let src_row = r * uv_w;
            for c in 0..uv_w {
                uv[dst_row + c * 2] = st.u[src_row + c];
                uv[dst_row + c * 2 + 1] = st.v[src_row + c];
            }
        }
        deblock_frame(
            &mut st.y,
            &mut uv,
            cw,
            ch,
            &st.mb_info,
            st.header.slice_alpha_c0_offset,
            st.header.slice_beta_offset,
            st.header.disable_deblocking_idc,
        );
        let slot = DpbSlot {
            frame_num: st.header.frame_num,
            poc: st.poc,
            is_long_term: false,
            long_term_idx: 0,
            is_reference: st.nal_ref_idc != 0,
            output_needed: true,
            pts_100ns: st.pts_100ns,
            width: cw as u32,
            height: ch as u32,
            color: st.sps.color,
            y: st.y,
            uv,
        };
        let crop = (
            st.sps.crop_left,
            st.sps.crop_right,
            st.sps.crop_top,
            st.sps.crop_bottom,
        );
        self.dpb.insert_and_output(
            slot,
            &st.header,
            &st.sps,
            st.is_idr,
            st.nal_ref_idc,
            crop,
            recycle_buf,
            out,
        );
    }

    /// Drain remaining reordered frames in ascending POC order (at EOS or seek).
    pub fn flush(&mut self, recycle_buf: &mut dyn FnMut() -> Vec<u8>, out: &mut Vec<Nv12Frame>) {
        self.dpb.flush_with_crop(self.last_crop, recycle_buf, out);
    }
}

pub(crate) struct FrameDecodeState {
    pub(crate) coded_w: usize,
    pub(crate) coded_h: usize,
    pub(crate) mb_w: usize,
    pub(crate) mb_h: usize,
    pub(crate) pts_100ns: i64,
    pub(crate) poc: i32,
    pub(crate) is_idr: bool,
    pub(crate) nal_ref_idc: u8,
    pub(crate) sps: Sps,
    pub(crate) header: SliceHeader,
    pub(crate) slice_counter: u16,
    pub(crate) y: Vec<u8>,
    pub(crate) u: Vec<u8>,
    pub(crate) v: Vec<u8>,
    pub(crate) mb_info: Vec<MbDeblockInfo>,
    pub(crate) nz_y: Vec<u8>,
    pub(crate) nz_u: Vec<u8>,
    pub(crate) nz_v: Vec<u8>,
    pub(crate) i4_modes: Vec<u8>,
    pub(crate) mb_type_raw: Vec<u8>,
    pub(crate) mb_cbp: Vec<u8>,
    pub(crate) mb_chroma_mode: Vec<u8>,
    pub(crate) mb_skipped: Vec<bool>,
    pub(crate) mb_mvd_l0: Vec<[MotionVec; 16]>,
}

impl FrameDecodeState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        coded_w: usize,
        coded_h: usize,
        mb_w: usize,
        mb_h: usize,
        pts_100ns: i64,
        poc: i32,
        is_idr: bool,
        nal_ref_idc: u8,
        sps: Sps,
        header: SliceHeader,
    ) -> Self {
        let total_mbs = mb_w * mb_h;
        let b4_count = (mb_w * 4) * (mb_h * 4);
        let c4_count = (mb_w * 2) * (mb_h * 2);
        Self {
            coded_w,
            coded_h,
            mb_w,
            mb_h,
            pts_100ns,
            poc,
            is_idr,
            nal_ref_idc,
            sps,
            header,
            slice_counter: 0,
            y: vec![128u8; coded_w * coded_h],
            u: vec![128u8; (coded_w / 2) * (coded_h / 2)],
            v: vec![128u8; (coded_w / 2) * (coded_h / 2)],
            mb_info: vec![MbDeblockInfo::default(); total_mbs],
            nz_y: vec![0u8; b4_count],
            nz_u: vec![0u8; c4_count],
            nz_v: vec![0u8; c4_count],
            i4_modes: vec![2u8; b4_count],
            mb_type_raw: vec![0u8; total_mbs],
            mb_cbp: vec![0u8; total_mbs],
            mb_chroma_mode: vec![0u8; total_mbs],
            mb_skipped: vec![false; total_mbs],
            mb_mvd_l0: vec![[MotionVec::default(); 16]; total_mbs],
        }
    }

    pub(crate) fn same_slice(&self, mb_a: usize, mb_b: usize) -> bool {
        self.mb_info[mb_a].slice_id == self.mb_info[mb_b].slice_id && self.mb_info[mb_a].slice_id != 0
    }

    pub(crate) fn avail_left(&self, mb_x: usize, mb_y: usize) -> bool {
        mb_x > 0 && self.same_slice(mb_y * self.mb_w + mb_x - 1, mb_y * self.mb_w + mb_x)
    }

    pub(crate) fn avail_top(&self, mb_x: usize, mb_y: usize) -> bool {
        mb_y > 0 && self.same_slice((mb_y - 1) * self.mb_w + mb_x, mb_y * self.mb_w + mb_x)
    }

    pub(crate) fn nc_luma(&self, mb_x: usize, mb_y: usize, bx4: usize, by4: usize) -> i8 {
        let gx = mb_x * 4 + bx4;
        let gy = mb_y * 4 + by4;
        let stride = self.mb_w * 4;
        let has_l = bx4 > 0 || self.avail_left(mb_x, mb_y);
        let has_t = by4 > 0 || self.avail_top(mb_x, mb_y);
        match (has_l, has_t) {
            (true, true) => ((self.nz_y[gy * stride + gx - 1] as i16 + self.nz_y[(gy - 1) * stride + gx] as i16 + 1) >> 1) as i8,
            (true, false) => self.nz_y[gy * stride + gx - 1] as i8,
            (false, true) => self.nz_y[(gy - 1) * stride + gx] as i8,
            (false, false) => 0,
        }
    }

    pub(crate) fn nc_chroma(&self, plane: &[u8], mb_x: usize, mb_y: usize, bx4: usize, by4: usize) -> i8 {
        let gx = mb_x * 2 + bx4;
        let gy = mb_y * 2 + by4;
        let stride = self.mb_w * 2;
        let has_l = bx4 > 0 || self.avail_left(mb_x, mb_y);
        let has_t = by4 > 0 || self.avail_top(mb_x, mb_y);
        match (has_l, has_t) {
            (true, true) => ((plane[gy * stride + gx - 1] as i16 + plane[(gy - 1) * stride + gx] as i16 + 1) >> 1) as i8,
            (true, false) => plane[gy * stride + gx - 1] as i8,
            (false, true) => plane[(gy - 1) * stride + gx] as i8,
            (false, false) => 0,
        }
    }

    pub(crate) fn neighbor_mv(
        &self,
        mb_x: usize,
        mb_y: usize,
        bx4: usize,
        by4: usize,
        list: usize,
        dx: isize,
        dy: isize,
    ) -> Option<(i8, MotionVec)> {
        let gx = (mb_x * 4 + bx4) as isize + dx;
        let gy = (mb_y * 4 + by4) as isize + dy;
        if gx < 0 || gy < 0 || gx >= (self.mb_w * 4) as isize || gy >= (self.mb_h * 4) as isize {
            return None;
        }
        let n_mb_x = (gx as usize) / 4;
        let n_mb_y = (gy as usize) / 4;
        let cur_idx = mb_y * self.mb_w + mb_x;
        let n_idx = n_mb_y * self.mb_w + n_mb_x;
        if n_idx > cur_idx || !self.same_slice(n_idx, cur_idx) {
            return None;
        }
        let sub = ((gy as usize) & 3) * 4 + ((gx as usize) & 3);
        let info = &self.mb_info[n_idx];
        if info.is_intra {
            return Some((-1, MotionVec::default()));
        }
        if list == 0 {
            Some((info.ref_l0[sub], info.mv_l0[sub]))
        } else {
            Some((info.ref_l1[sub], info.mv_l1[sub]))
        }
    }

    pub(crate) fn predict_mv(
        &self,
        mb_x: usize,
        mb_y: usize,
        bx4: usize,
        by4: usize,
        bw4: usize,
        list: usize,
        target_ref: i8,
    ) -> MotionVec {
        let a = self.neighbor_mv(mb_x, mb_y, bx4, by4, list, -1, 0);
        let b = self.neighbor_mv(mb_x, mb_y, bx4, by4, list, 0, -1);
        let c = self
            .neighbor_mv(mb_x, mb_y, bx4, by4, list, bw4 as isize, -1)
            .or_else(|| self.neighbor_mv(mb_x, mb_y, bx4, by4, list, -1, -1));
        median_mv_pred(target_ref, a, b, c)
    }

    pub(crate) fn p_skip_mv(&self, mb_x: usize, mb_y: usize) -> MotionVec {
        let a = self.neighbor_mv(mb_x, mb_y, 0, 0, 0, -1, 0);
        let b = self.neighbor_mv(mb_x, mb_y, 0, 0, 0, 0, -1);
        let zero_cond = a.is_none()
            || b.is_none()
            || matches!(a, Some((0, mv)) if mv.x == 0 && mv.y == 0)
            || matches!(b, Some((0, mv)) if mv.x == 0 && mv.y == 0);
        if zero_cond {
            MotionVec::default()
        } else {
            self.predict_mv(mb_x, mb_y, 0, 0, 4, 0, 0)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set_part_mv(
        &mut self,
        mb_idx: usize,
        bx4: usize,
        by4: usize,
        bw4: usize,
        bh4: usize,
        list: usize,
        ref_idx: i8,
        mv: MotionVec,
    ) {
        let info = &mut self.mb_info[mb_idx];
        for r in by4..by4 + bh4 {
            for c in bx4..bx4 + bw4 {
                let k = r * 4 + c;
                if list == 0 {
                    info.ref_l0[k] = ref_idx;
                    info.mv_l0[k] = mv;
                } else {
                    info.ref_l1[k] = ref_idx;
                    info.mv_l1[k] = mv;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_inter_part(
        &mut self,
        dpb: &Dpb,
        ref_l0: &[usize],
        ref_l1: &[usize],
        header: &SliceHeader,
        mb_x: usize,
        mb_y: usize,
        bx4: usize,
        by4: usize,
        bw4: usize,
        bh4: usize,
        r0: i8,
        mv0: MotionVec,
        r1: i8,
        mv1: MotionVec,
    ) {
        let bw = bw4 * 4;
        let bh = bh4 * 4;
        let px = (mb_x * 16 + bx4 * 4) as i32;
        let py = (mb_y * 16 + by4 * 4) as i32;
        let cbw = bw / 2;
        let cbh = bh / 2;
        let cx = px / 2;
        let cy = py / 2;

        let mut y0 = [128u8; 256];
        let mut u0 = [128u8; 64];
        let mut v0 = [128u8; 64];
        let mut y1 = [128u8; 256];
        let mut u1 = [128u8; 64];
        let mut v1 = [128u8; 64];

        let has_l0 = r0 >= 0;
        let has_l1 = r1 >= 0;

        if has_l0 {
            if let Some(slot) = ref_l0.get(r0 as usize).and_then(|&i| dpb.slot(i)) {
                mc_luma_block(&slot.y, slot.width as usize, slot.height as usize, px, py, bw, bh, mv0, &mut y0, bw);
                mc_chroma_block(&slot.uv, slot.width as usize, slot.height as usize, cx, cy, cbw, cbh, mv0, &mut u0, &mut v0, cbw);
            }
        }
        if has_l1 {
            if let Some(slot) = ref_l1.get(r1 as usize).and_then(|&i| dpb.slot(i)) {
                mc_luma_block(&slot.y, slot.width as usize, slot.height as usize, px, py, bw, bh, mv1, &mut y1, bw);
                mc_chroma_block(&slot.uv, slot.width as usize, slot.height as usize, cx, cy, cbw, cbh, mv1, &mut u1, &mut v1, cbw);
            }
        }

        let mut y_dst = [128u8; 256];
        let mut u_dst = [128u8; 64];
        let mut v_dst = [128u8; 64];

        match (has_l0, has_l1) {
            (true, true) => {
                let lw = header.weight_table.as_ref().and_then(|wt| {
                    let e0 = wt.l0.get(r0 as usize)?;
                    let e1 = wt.l1.get(r1 as usize)?;
                    Some((e0.luma_weight, e0.luma_offset, e1.luma_weight, e1.luma_offset, wt.luma_log2_weight_denom))
                });
                blend_bipred(&y0, &y1, bw, bh, bw, lw, &mut y_dst, bw);
                let cw0 = header.weight_table.as_ref().and_then(|wt| {
                    let e0 = wt.l0.get(r0 as usize)?;
                    let e1 = wt.l1.get(r1 as usize)?;
                    Some((e0.chroma_weight[0], e0.chroma_offset[0], e1.chroma_weight[0], e1.chroma_offset[0], wt.chroma_log2_weight_denom))
                });
                let cw1 = header.weight_table.as_ref().and_then(|wt| {
                    let e0 = wt.l0.get(r0 as usize)?;
                    let e1 = wt.l1.get(r1 as usize)?;
                    Some((e0.chroma_weight[1], e0.chroma_offset[1], e1.chroma_weight[1], e1.chroma_offset[1], wt.chroma_log2_weight_denom))
                });
                blend_bipred(&u0, &u1, cbw, cbh, cbw, cw0, &mut u_dst, cbw);
                blend_bipred(&v0, &v1, cbw, cbh, cbw, cw1, &mut v_dst, cbw);
            }
            (true, false) => {
                if let Some(wt) = header.weight_table.as_ref() {
                    if let Some(e) = wt.l0.get(r0 as usize) {
                        apply_unipred_weight(&mut y0, bw, bh, bw, e.luma_weight, e.luma_offset, wt.luma_log2_weight_denom);
                        apply_unipred_weight(&mut u0, cbw, cbh, cbw, e.chroma_weight[0], e.chroma_offset[0], wt.chroma_log2_weight_denom);
                        apply_unipred_weight(&mut v0, cbw, cbh, cbw, e.chroma_weight[1], e.chroma_offset[1], wt.chroma_log2_weight_denom);
                    }
                }
                y_dst[..bw * bh].copy_from_slice(&y0[..bw * bh]);
                u_dst[..cbw * cbh].copy_from_slice(&u0[..cbw * cbh]);
                v_dst[..cbw * cbh].copy_from_slice(&v0[..cbw * cbh]);
            }
            (false, true) => {
                if let Some(wt) = header.weight_table.as_ref() {
                    if let Some(e) = wt.l1.get(r1 as usize) {
                        apply_unipred_weight(&mut y1, bw, bh, bw, e.luma_weight, e.luma_offset, wt.luma_log2_weight_denom);
                        apply_unipred_weight(&mut u1, cbw, cbh, cbw, e.chroma_weight[0], e.chroma_offset[0], wt.chroma_log2_weight_denom);
                        apply_unipred_weight(&mut v1, cbw, cbh, cbw, e.chroma_weight[1], e.chroma_offset[1], wt.chroma_log2_weight_denom);
                    }
                }
                y_dst[..bw * bh].copy_from_slice(&y1[..bw * bh]);
                u_dst[..cbw * cbh].copy_from_slice(&u1[..cbw * cbh]);
                v_dst[..cbw * cbh].copy_from_slice(&v1[..cbw * cbh]);
            }
            (false, false) => {}
        }

        let ux = px as usize;
        let uy = py as usize;
        for r in 0..bh {
            let dst_off = (uy + r) * self.coded_w + ux;
            self.y[dst_off..dst_off + bw].copy_from_slice(&y_dst[r * bw..r * bw + bw]);
        }
        let u_stride = self.coded_w / 2;
        let ucx = cx as usize;
        let ucy = cy as usize;
        for r in 0..cbh {
            let dst_off = (ucy + r) * u_stride + ucx;
            self.u[dst_off..dst_off + cbw].copy_from_slice(&u_dst[r * cbw..r * cbw + cbw]);
            self.v[dst_off..dst_off + cbw].copy_from_slice(&v_dst[r * cbw..r * cbw + cbw]);
        }
    }
}

pub(crate) fn scan_to_raster(scan: &[i32; 16], start_idx: usize) -> [i32; 16] {
    let mut raster = [0i32; 16];
    for i in start_idx..16 {
        raster[ZIGZAG_4X4[i]] = scan[i - start_idx];
    }
    raster
}

pub(crate) fn apply_i16x16_residual(
    st: &mut FrameDecodeState,
    mb_x: usize,
    mb_y: usize,
    qp_y: u8,
    dc_scan: &[i32; 16],
    ac_blocks: &[[i32; 16]; 16],
    cbp_luma: u8,
) {
    let mut dc_raster = [0i32; 16];
    for i in 0..16 {
        dc_raster[ZIGZAG_4X4[i]] = dc_scan[i];
    }
    let dc_deq = inv_hadamard_dequant_4x4(&dc_raster, qp_y);
    let mb_idx = mb_y * st.mb_w + mb_x;
    for (idx, &(bx4, by4)) in BLK4X4_XY.iter().enumerate() {
        let mut blk = if cbp_luma != 0 {
            scan_to_raster(&ac_blocks[idx], 1)
        } else {
            [0i32; 16]
        };
        blk[0] = dc_deq[by4 * 4 + bx4];
        if blk[0] != 0 || blk[1..].iter().any(|&v| v != 0) {
            st.mb_info[mb_idx].cbp_luma_4x4_mask |= 1u16 << (by4 * 4 + bx4);
        }
        dequant_idct_4x4_add(&blk, qp_y, true, &mut st.y, st.coded_w, mb_x * 16 + bx4 * 4, mb_y * 16 + by4 * 4);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_chroma_residual(
    plane: &mut [u8],
    stride: usize,
    mb_x: usize,
    mb_y: usize,
    qp_c: u8,
    dc_in: &[i32; 4],
    ac_blocks: &[[i32; 16]; 4],
    has_ac: bool,
) {
    let dc_deq = inv_hadamard_dequant_2x2(dc_in, qp_c);
    for (i, &(bx4, by4)) in CHROMA4X4_XY.iter().enumerate() {
        let mut blk = if has_ac {
            scan_to_raster(&ac_blocks[i], 1)
        } else {
            [0i32; 16]
        };
        blk[0] = dc_deq[i];
        dequant_idct_4x4_add(&blk, qp_c, true, plane, stride, mb_x * 8 + bx4 * 4, mb_y * 8 + by4 * 4);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_skip_mb(
    st: &mut FrameDecodeState,
    header: &SliceHeader,
    pps: &Pps,
    dpb: &Dpb,
    ref_l0: &[usize],
    ref_l1: &[usize],
    mb_x: usize,
    mb_y: usize,
    qp_y: i8,
) {
    let mb_idx = mb_y * st.mb_w + mb_x;
    let qp_c = chroma_qp(qp_y, pps.chroma_qp_index_offset);
    st.mb_info[mb_idx].slice_id = st.slice_counter;
    st.mb_info[mb_idx].is_intra = false;
    st.mb_info[mb_idx].qp_y = qp_y;
    st.mb_info[mb_idx].qp_c = qp_c as i8;
    st.mb_skipped[mb_idx] = true;
    if header.slice_type == SliceType::P {
        let mv = st.p_skip_mv(mb_x, mb_y);
        st.set_part_mv(mb_idx, 0, 0, 4, 4, 0, 0, mv);
        st.render_inter_part(dpb, ref_l0, ref_l1, header, mb_x, mb_y, 0, 0, 4, 4, 0, mv, -1, MotionVec::default());
    } else {
        let r0 = if ref_l0.is_empty() { -1 } else { 0 };
        let r1 = if ref_l1.is_empty() { -1 } else { 0 };
        let mv0 = if r0 >= 0 { st.predict_mv(mb_x, mb_y, 0, 0, 4, 0, r0) } else { MotionVec::default() };
        let mv1 = if r1 >= 0 { st.predict_mv(mb_x, mb_y, 0, 0, 4, 1, r1) } else { MotionVec::default() };
        st.set_part_mv(mb_idx, 0, 0, 4, 4, 0, r0, mv0);
        st.set_part_mv(mb_idx, 0, 0, 4, 4, 1, r1, mv1);
        st.render_inter_part(dpb, ref_l0, ref_l1, header, mb_x, mb_y, 0, 0, 4, 4, r0, mv0, r1, mv1);
    }
}
