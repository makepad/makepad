#![forbid(unsafe_code)]

//! H.264 Decoded Picture Buffer (DPB): bounded `<= 16` frames, POC calculation (type 0/1/2),
//! RefPicList0/1 construction + modification, sliding window + MMCO marking, display-order output.

use crate::h264::slice::{MmcoOp, RefPicListMod, SliceHeader, SliceType};
use crate::h264::sps_pps::Sps;
use crate::{FrameColorInfo, Nv12Frame, MAX_DPB_FRAMES};

#[derive(Clone, Debug)]
pub struct DpbSlot {
    pub frame_num: u32,
    pub poc: i32,
    pub is_long_term: bool,
    pub long_term_idx: u32,
    pub is_reference: bool,
    pub output_needed: bool,
    pub pts_100ns: i64,
    pub width: u32,
    pub height: u32,
    pub color: FrameColorInfo,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Dpb {
    slots: Vec<DpbSlot>,
    max_frames: usize,
    max_long_term_idx: i32,
}

impl Default for Dpb {
    fn default() -> Self {
        Self::new()
    }
}

impl Dpb {
    pub fn new() -> Self {
        Self {
            slots: Vec::with_capacity(MAX_DPB_FRAMES),
            max_frames: MAX_DPB_FRAMES,
            max_long_term_idx: -1,
        }
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.max_long_term_idx = -1;
    }

    pub fn set_max_frames(&mut self, max_frames: usize) {
        self.max_frames = max_frames.clamp(1, MAX_DPB_FRAMES);
    }

    pub fn slots(&self) -> &[DpbSlot] {
        &self.slots
    }

    pub fn reference_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_reference).count()
    }

    pub fn slot(&self, idx: usize) -> Option<&DpbSlot> {
        self.slots.get(idx)
    }

    /// Compute Picture Order Count (POC) per ITU-T H.264 8.2.1.
    pub fn compute_poc(
        header: &SliceHeader,
        sps: &Sps,
        is_idr: bool,
        nal_ref_idc: u8,
        prev_poc_msb: &mut i32,
        prev_poc_lsb: &mut u32,
        prev_frame_num: &mut u32,
        frame_num_offset: &mut i32,
    ) -> i32 {
        let max_frame_num = 1i32 << sps.log2_max_frame_num;
        let poc = match sps.pic_order_cnt_type {
            0 => {
                let max_lsb = 1i32 << sps.log2_max_poc_lsb;
                let (p_msb, p_lsb) = if is_idr {
                    (0, 0)
                } else {
                    (*prev_poc_msb, *prev_poc_lsb as i32)
                };
                let lsb = header.pic_order_cnt_lsb as i32;
                let msb = if lsb < p_lsb && (p_lsb - lsb) >= (max_lsb / 2) {
                    p_msb.wrapping_add(max_lsb)
                } else if lsb > p_lsb && (lsb - p_lsb) > (max_lsb / 2) {
                    p_msb.wrapping_sub(max_lsb)
                } else {
                    p_msb
                };
                if nal_ref_idc != 0 {
                    *prev_poc_msb = msb;
                    *prev_poc_lsb = header.pic_order_cnt_lsb;
                }
                msb.wrapping_add(lsb)
            }
            1 => {
                let cur_off = if is_idr {
                    0
                } else if *prev_frame_num > header.frame_num {
                    frame_num_offset.wrapping_add(max_frame_num)
                } else {
                    *frame_num_offset
                };
                let cycle_len = sps.offsets_for_ref_frame.len() as i32;
                let mut abs_fn = if cycle_len != 0 {
                    cur_off.wrapping_add(header.frame_num as i32)
                } else {
                    0
                };
                if nal_ref_idc == 0 && abs_fn > 0 {
                    abs_fn -= 1;
                }
                let expected = if abs_fn > 0 && cycle_len > 0 {
                    let cycles = (abs_fn - 1) / cycle_len;
                    let idx_in_cycle = ((abs_fn - 1) % cycle_len) as usize;
                    let cycle_sum: i32 = sps.offsets_for_ref_frame.iter().copied().sum();
                    let partial: i32 = sps.offsets_for_ref_frame[..=idx_in_cycle].iter().copied().sum();
                    cycles.wrapping_mul(cycle_sum).wrapping_add(partial)
                } else {
                    0
                };
                let expected = if nal_ref_idc == 0 {
                    expected.wrapping_add(sps.offset_for_non_ref_pic)
                } else {
                    expected
                };
                *frame_num_offset = cur_off;
                *prev_frame_num = header.frame_num;
                expected.wrapping_add(header.delta_poc[0])
            }
            _ => {
                // Type 2: zero-reorder POC derived directly from frame_num
                let cur_off = if is_idr {
                    0
                } else if *prev_frame_num > header.frame_num {
                    frame_num_offset.wrapping_add(max_frame_num)
                } else {
                    *frame_num_offset
                };
                let temp = if is_idr {
                    0
                } else if nal_ref_idc == 0 {
                    2 * cur_off.wrapping_add(header.frame_num as i32) - 1
                } else {
                    2 * cur_off.wrapping_add(header.frame_num as i32)
                };
                *frame_num_offset = cur_off;
                *prev_frame_num = header.frame_num;
                temp
            }
        };
        if sps.pic_order_cnt_type == 0 {
            *prev_frame_num = header.frame_num;
        }
        poc
    }

    /// Build `RefPicList0` and `RefPicList1` (indices into `self.slots`) for P/B slices.
    pub fn build_ref_lists(
        &self,
        header: &SliceHeader,
        sps: &Sps,
        cur_poc: i32,
    ) -> (Vec<usize>, Vec<usize>) {
        if header.slice_type == SliceType::I {
            return (Vec::new(), Vec::new());
        }
        let max_frame_num = 1i32 << sps.log2_max_frame_num;
        let pic_num = |slot: &DpbSlot| -> i32 {
            let fn_i = slot.frame_num as i32;
            if fn_i > header.frame_num as i32 {
                fn_i - max_frame_num
            } else {
                fn_i
            }
        };

        let mut short_refs: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_reference && !s.is_long_term)
            .map(|(i, _)| i)
            .collect();
        let mut long_refs: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_reference && s.is_long_term)
            .map(|(i, _)| i)
            .collect();
        long_refs.sort_by_key(|&i| self.slots[i].long_term_idx);

        let mut l0 = Vec::new();
        let mut l1 = Vec::new();

        if header.slice_type == SliceType::P {
            short_refs.sort_by(|&a, &b| pic_num(&self.slots[b]).cmp(&pic_num(&self.slots[a])));
            l0.extend(&short_refs);
            l0.extend(&long_refs);
        } else {
            // B-slice L0: POC < cur descending, then POC > cur ascending, then long-term
            let mut before: Vec<usize> = short_refs
                .iter()
                .copied()
                .filter(|&i| self.slots[i].poc < cur_poc)
                .collect();
            let mut after: Vec<usize> = short_refs
                .iter()
                .copied()
                .filter(|&i| self.slots[i].poc >= cur_poc)
                .collect();
            before.sort_by(|&a, &b| self.slots[b].poc.cmp(&self.slots[a].poc));
            after.sort_by(|&a, &b| self.slots[a].poc.cmp(&self.slots[b].poc));
            l0.extend(&before);
            l0.extend(&after);
            l0.extend(&long_refs);

            // B-slice L1: POC > cur ascending, then POC < cur descending, then long-term
            l1.extend(&after);
            l1.extend(&before);
            l1.extend(&long_refs);
            if l1.len() > 1 && l0 == l1 {
                l1.swap(0, 1);
            }
        }

        self.apply_ref_mod(&mut l0, &header.ref_mod_l0, header.frame_num, max_frame_num);
        if header.slice_type == SliceType::B {
            self.apply_ref_mod(&mut l1, &header.ref_mod_l1, header.frame_num, max_frame_num);
        }

        l0.truncate(usize::from(header.num_ref_idx_l0));
        l1.truncate(usize::from(header.num_ref_idx_l1));
        (l0, l1)
    }

    fn apply_ref_mod(
        &self,
        list: &mut Vec<usize>,
        mods: &[RefPicListMod],
        cur_frame_num: u32,
        max_frame_num: i32,
    ) {
        if mods.is_empty() {
            return;
        }
        let mut pred_pic_num = cur_frame_num as i32;
        for (ref_idx, &op) in mods.iter().enumerate() {
            let target_slot = match op {
                RefPicListMod::ShortTermSub(diff_m1) => {
                    let mut p = pred_pic_num - (diff_m1 as i32 + 1);
                    if p < 0 {
                        p += max_frame_num;
                    }
                    pred_pic_num = p;
                    let wrap = p as u32;
                    self.slots
                        .iter()
                        .position(|s| s.is_reference && !s.is_long_term && s.frame_num == wrap)
                }
                RefPicListMod::ShortTermAdd(diff_m1) => {
                    let mut p = pred_pic_num + (diff_m1 as i32 + 1);
                    if p >= max_frame_num {
                        p -= max_frame_num;
                    }
                    pred_pic_num = p;
                    let wrap = p as u32;
                    self.slots
                        .iter()
                        .position(|s| s.is_reference && !s.is_long_term && s.frame_num == wrap)
                }
                RefPicListMod::LongTerm(lt_idx) => self
                    .slots
                    .iter()
                    .position(|s| s.is_reference && s.is_long_term && s.long_term_idx == lt_idx),
            };
            if let Some(slot_idx) = target_slot {
                if let Some(existing) = list.iter().position(|&x| x == slot_idx) {
                    list.remove(existing);
                }
                let ins = ref_idx.min(list.len());
                list.insert(ins, slot_idx);
            }
        }
    }

    /// Insert a decoded picture, execute IDR/sliding-window/MMCO marking, and emit ready
    /// display-order NV12 frames (cropped per `crop`).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_and_output(
        &mut self,
        mut slot: DpbSlot,
        header: &SliceHeader,
        sps: &Sps,
        is_idr: bool,
        nal_ref_idc: u8,
        crop: (u32, u32, u32, u32),
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) {
        let max_refs = usize::from(sps.max_num_ref_frames).clamp(1, MAX_DPB_FRAMES);
        let max_frame_num = 1i32 << sps.log2_max_frame_num;

        if is_idr {
            if header.no_output_of_prior_pics {
                for s in &mut self.slots {
                    s.output_needed = false;
                }
            } else {
                self.flush_with_crop(crop, recycle_buf, out);
            }
            self.slots.clear();
            self.max_long_term_idx = if header.long_term_reference_flag { 0 } else { -1 };
            slot.is_reference = nal_ref_idc != 0;
            slot.is_long_term = header.long_term_reference_flag && slot.is_reference;
            slot.long_term_idx = 0;
        } else if nal_ref_idc != 0 {
            slot.is_reference = true;
            if !header.adaptive_ref_marking.is_empty() {
                for &op in &header.adaptive_ref_marking {
                    match op {
                        MmcoOp::UnmarkShortTerm(diff_m1) => {
                            let target = (header.frame_num as i32 - (diff_m1 as i32 + 1))
                                .rem_euclid(max_frame_num) as u32;
                            for s in &mut self.slots {
                                if s.is_reference && !s.is_long_term && s.frame_num == target {
                                    s.is_reference = false;
                                }
                            }
                        }
                        MmcoOp::UnmarkLongTerm(lt_idx) => {
                            for s in &mut self.slots {
                                if s.is_reference && s.is_long_term && s.long_term_idx == lt_idx {
                                    s.is_reference = false;
                                }
                            }
                        }
                        MmcoOp::AssignLongTerm {
                            diff_pic_num_minus1,
                            long_term_frame_idx,
                        } => {
                            let target = (header.frame_num as i32 - (diff_pic_num_minus1 as i32 + 1))
                                .rem_euclid(max_frame_num) as u32;
                            for s in &mut self.slots {
                                if s.is_reference && s.is_long_term && s.long_term_idx == long_term_frame_idx {
                                    s.is_reference = false;
                                }
                            }
                            for s in &mut self.slots {
                                if s.is_reference && !s.is_long_term && s.frame_num == target {
                                    s.is_long_term = true;
                                    s.long_term_idx = long_term_frame_idx;
                                }
                            }
                        }
                        MmcoOp::SetMaxLongTermIdx(max_lt) => {
                            self.max_long_term_idx = max_lt;
                            for s in &mut self.slots {
                                if s.is_reference && s.is_long_term && (s.long_term_idx as i32) > max_lt {
                                    s.is_reference = false;
                                }
                            }
                        }
                        MmcoOp::UnmarkAll => {
                            for s in &mut self.slots {
                                s.is_reference = false;
                            }
                            self.max_long_term_idx = -1;
                        }
                        MmcoOp::MarkCurrentAsLongTerm(lt_idx) => {
                            for s in &mut self.slots {
                                if s.is_reference && s.is_long_term && s.long_term_idx == lt_idx {
                                    s.is_reference = false;
                                }
                            }
                            slot.is_long_term = true;
                            slot.long_term_idx = lt_idx;
                        }
                    }
                }
            }
            // Enforce max_num_ref_frames via sliding window if still full.
            while self.reference_count() >= max_refs {
                let oldest_short = self
                    .slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_reference && !s.is_long_term)
                    .min_by_key(|(_, s)| {
                        let fn_i = s.frame_num as i32;
                        if fn_i > header.frame_num as i32 {
                            fn_i - max_frame_num
                        } else {
                            fn_i
                        }
                    })
                    .map(|(i, _)| i);
                if let Some(idx) = oldest_short {
                    self.slots[idx].is_reference = false;
                } else {
                    break;
                }
            }
        } else {
            slot.is_reference = false;
        }

        self.prune_unused();
        while self.slots.len() >= self.max_frames {
            if !self.emit_lowest_poc(crop, recycle_buf, out) {
                self.slots.remove(0);
            }
            self.prune_unused();
        }
        self.slots.push(slot);

        let reorder_limit = usize::from(sps.max_num_reorder_frames);
        while self.slots.iter().filter(|s| s.output_needed).count() > reorder_limit {
            if !self.emit_lowest_poc(crop, recycle_buf, out) {
                break;
            }
            self.prune_unused();
        }
    }

    pub fn flush_with_crop(
        &mut self,
        crop: (u32, u32, u32, u32),
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) {
        while self.emit_lowest_poc(crop, recycle_buf, out) {}
        self.prune_unused();
    }

    fn emit_lowest_poc(
        &mut self,
        crop: (u32, u32, u32, u32),
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) -> bool {
        let best = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.output_needed)
            .min_by_key(|(_, s)| s.poc)
            .map(|(i, _)| i);
        let Some(idx) = best else {
            return false;
        };
        let s = &mut self.slots[idx];
        s.output_needed = false;
        let frame = pack_cropped_nv12(s, crop, recycle_buf);
        out.push(frame);
        true
    }

    fn prune_unused(&mut self) {
        self.slots.retain(|s| s.is_reference || s.output_needed);
    }
}

fn pack_cropped_nv12(
    slot: &DpbSlot,
    crop: (u32, u32, u32, u32),
    recycle_buf: &mut dyn FnMut() -> Vec<u8>,
) -> Nv12Frame {
    let cw = slot.width as usize;
    let ch = slot.height as usize;
    let (cl, cr, ct, cb) = (
        crop.0 as usize,
        crop.1 as usize,
        crop.2 as usize,
        crop.3 as usize,
    );
    let (dw, dh, ox, oy) = if cl + cr < cw && ct + cb < ch {
        (cw - cl - cr, ch - ct - cb, cl, ct)
    } else {
        (cw, ch, 0, 0)
    };
    let y_size = dw * dh;
    let uv_size = dw * (dh / 2);
    let total = y_size + uv_size;
    let mut data = recycle_buf();
    data.clear();
    data.resize(total, 0);

    if ox == 0 && oy == 0 && dw == cw && dh == ch {
        let copy_y = y_size.min(slot.y.len());
        data[..copy_y].copy_from_slice(&slot.y[..copy_y]);
        let copy_uv = uv_size.min(slot.uv.len());
        data[y_size..y_size + copy_uv].copy_from_slice(&slot.uv[..copy_uv]);
    } else {
        for r in 0..dh {
            let src_off = (oy + r) * cw + ox;
            let dst_off = r * dw;
            if src_off + dw <= slot.y.len() {
                data[dst_off..dst_off + dw].copy_from_slice(&slot.y[src_off..src_off + dw]);
            }
        }
        let ch_d = dh / 2;
        let oy_c = oy / 2;
        for r in 0..ch_d {
            let src_off = (oy_c + r) * cw + ox;
            let dst_off = y_size + r * dw;
            if src_off + dw <= slot.uv.len() {
                data[dst_off..dst_off + dw].copy_from_slice(&slot.uv[src_off..src_off + dw]);
            }
        }
    }

    Nv12Frame {
        width: dw as u32,
        height: dh as u32,
        pts_100ns: slot.pts_100ns,
        color: slot.color,
        data,
    }
}
