#![forbid(unsafe_code)]

//! H.264 In-Loop Deblocking Filter (ITU-T H.264 Section 8.7, Table 8-16).

use crate::h264::inter::MotionVec;

/// Per-macroblock metadata required to compute deblocking boundary strengths `bS` and QP thresholds.
#[derive(Clone, Copy, Debug)]
pub struct MbDeblockInfo {
    pub is_intra: bool,
    pub qp_y: i8,
    pub qp_c: i8,
    /// Bitmask of 4x4 luma sub-blocks `(by4 * 4 + bx4)` with non-zero transform coefficients.
    pub cbp_luma_4x4_mask: u16,
    pub mv_l0: [MotionVec; 16],
    pub ref_l0: [i8; 16],
    pub mv_l1: [MotionVec; 16],
    pub ref_l1: [i8; 16],
    pub slice_id: u16,
}

impl Default for MbDeblockInfo {
    fn default() -> Self {
        Self {
            is_intra: false,
            qp_y: 26,
            qp_c: 26,
            cbp_luma_4x4_mask: 0,
            mv_l0: [MotionVec::default(); 16],
            ref_l0: [-1; 16],
            mv_l1: [MotionVec::default(); 16],
            ref_l1: [-1; 16],
            slice_id: 0,
        }
    }
}

/// ITU-T H.264 Table 8-16: `alpha(indexA)`.
pub const ALPHA_TABLE: [i32; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    4, 4, 5, 6, 7, 8, 9, 10, 12, 13, 15, 17, 20, 22, 25, 28,
    32, 36, 40, 45, 50, 56, 63, 71, 80, 90, 101, 113, 127, 144, 162, 182,
    203, 226, 255, 255,
];

/// ITU-T H.264 Table 8-16: `beta(indexB)`.
pub const BETA_TABLE: [i32; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 6, 6, 7, 7, 8, 8,
    9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 14, 14, 15, 15, 16, 16,
    17, 17, 18, 18,
];

/// ITU-T H.264 Table 8-16: `tC0(indexA, bS - 1)` for `bS in 1..=3`.
pub const TC0_TABLE: [[i32; 3]; 52] = [
    [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0],
    [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0],
    [0, 0, 0], [0, 0, 1], [0, 0, 1], [0, 0, 1], [0, 0, 1], [0, 1, 1], [0, 1, 1], [1, 1, 1],
    [1, 1, 1], [1, 1, 1], [1, 1, 1], [1, 1, 2], [1, 1, 2], [1, 1, 2], [1, 1, 2], [1, 2, 3],
    [1, 2, 3], [2, 2, 3], [2, 2, 4], [2, 3, 4], [2, 3, 4], [3, 3, 5], [3, 4, 6], [3, 4, 6],
    [4, 5, 7], [4, 5, 8], [4, 6, 9], [5, 7, 10], [6, 8, 11], [6, 8, 13], [7, 10, 14], [8, 11, 16],
    [9, 12, 18], [10, 13, 20], [11, 15, 23], [13, 17, 25],
];

/// Compute H.264 8.7.2.1 boundary strength `bS` (`0..=4`) between 4x4 subblocks `p` and `q`.
pub fn compute_bs(
    mb_p: &MbDeblockInfo,
    blk_p: usize,
    mb_q: &MbDeblockInfo,
    blk_q: usize,
    is_mb_edge: bool,
) -> u8 {
    if mb_p.is_intra || mb_q.is_intra {
        return if is_mb_edge { 4 } else { 3 };
    }
    let p_coded = (mb_p.cbp_luma_4x4_mask & (1u16 << blk_p)) != 0;
    let q_coded = (mb_q.cbp_luma_4x4_mask & (1u16 << blk_q)) != 0;
    if p_coded || q_coded {
        return 2;
    }
    let ref_p0 = mb_p.ref_l0[blk_p];
    let ref_q0 = mb_q.ref_l0[blk_q];
    let ref_p1 = mb_p.ref_l1[blk_p];
    let ref_q1 = mb_q.ref_l1[blk_q];
    let mv_p0 = mb_p.mv_l0[blk_p];
    let mv_q0 = mb_q.mv_l0[blk_q];
    let mv_p1 = mb_p.mv_l1[blk_p];
    let mv_q1 = mb_q.mv_l1[blk_q];

    let same_direct = ref_p0 == ref_q0
        && ref_p1 == ref_q1
        && (ref_p0 < 0 || ((mv_p0.x - mv_q0.x).abs() < 4 && (mv_p0.y - mv_q0.y).abs() < 4))
        && (ref_p1 < 0 || ((mv_p1.x - mv_q1.x).abs() < 4 && (mv_p1.y - mv_q1.y).abs() < 4));
    let same_swapped = ref_p0 == ref_q1
        && ref_p1 == ref_q0
        && (ref_p0 < 0 || ((mv_p0.x - mv_q1.x).abs() < 4 && (mv_p0.y - mv_q1.y).abs() < 4))
        && (ref_p1 < 0 || ((mv_p1.x - mv_q0.x).abs() < 4 && (mv_p1.y - mv_q0.y).abs() < 4));
    if same_direct || same_swapped {
        0
    } else {
        1
    }
}

#[inline]
fn clip_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[allow(clippy::too_many_arguments)]
fn filter_luma_sample(
    plane: &mut [u8],
    q0_idx: usize,
    step: isize,
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
) {
    let at = |buf: &[u8], off: isize| -> i32 { i32::from(buf[(q0_idx as isize + off * step) as usize]) };
    let set = |buf: &mut [u8], off: isize, val: u8| {
        buf[(q0_idx as isize + off * step) as usize] = val;
    };

    let p0 = at(plane, -1);
    let p1 = at(plane, -2);
    let q0 = at(plane, 0);
    let q1 = at(plane, 1);

    if (p0 - q0).abs() >= alpha || (p1 - p0).abs() >= beta || (q1 - q0).abs() >= beta {
        return;
    }

    let p2 = at(plane, -3);
    let q2 = at(plane, 2);
    let ap = (p2 - p0).abs() < beta;
    let aq = (q2 - q0).abs() < beta;

    if bs == 4 {
        let strong = (p0 - q0).abs() < ((alpha >> 2) + 2);
        if ap && strong {
            let p3 = at(plane, -4);
            let np0 = (p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3;
            let np1 = (p2 + p1 + p0 + q0 + 2) >> 2;
            let np2 = (2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3;
            set(plane, -1, np0 as u8);
            set(plane, -2, np1 as u8);
            set(plane, -3, np2 as u8);
        } else {
            let np0 = (2 * p1 + p0 + q1 + 2) >> 2;
            set(plane, -1, np0 as u8);
        }
        if aq && strong {
            let q3 = at(plane, 3);
            let nq0 = (p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3;
            let nq1 = (p0 + q0 + q1 + q2 + 2) >> 2;
            let nq2 = (2 * q3 + 3 * q2 + q1 + q0 + p0 + 4) >> 3;
            set(plane, 0, nq0 as u8);
            set(plane, 1, nq1 as u8);
            set(plane, 2, nq2 as u8);
        } else {
            let nq0 = (2 * q1 + q0 + p1 + 2) >> 2;
            set(plane, 0, nq0 as u8);
        }
    } else {
        let tc = tc0 + i32::from(ap) + i32::from(aq);
        let delta = (((q0 - p0) << 2) + (p1 - q1) + 4) >> 3;
        let delta = delta.clamp(-tc, tc);
        set(plane, -1, clip_u8(p0 + delta));
        set(plane, 0, clip_u8(q0 - delta));
        if ap && tc0 > 0 {
            let dp1 = ((p2 + ((p0 + q0 + 1) >> 1) - (p1 << 1)) >> 1).clamp(-tc0, tc0);
            set(plane, -2, clip_u8(p1 + dp1));
        }
        if aq && tc0 > 0 {
            let dq1 = ((q2 + ((p0 + q0 + 1) >> 1) - (q1 << 1)) >> 1).clamp(-tc0, tc0);
            set(plane, 1, clip_u8(q1 + dq1));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn filter_chroma_sample(
    uv: &mut [u8],
    q0_idx: usize,
    step: isize,
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
) {
    let at = |buf: &[u8], off: isize| -> i32 { i32::from(buf[(q0_idx as isize + off * step) as usize]) };
    let set = |buf: &mut [u8], off: isize, val: u8| {
        buf[(q0_idx as isize + off * step) as usize] = val;
    };

    let p0 = at(uv, -1);
    let p1 = at(uv, -2);
    let q0 = at(uv, 0);
    let q1 = at(uv, 1);

    if (p0 - q0).abs() >= alpha || (p1 - p0).abs() >= beta || (q1 - q0).abs() >= beta {
        return;
    }

    if bs == 4 {
        set(uv, -1, ((2 * p1 + p0 + q1 + 2) >> 2) as u8);
        set(uv, 0, ((2 * q1 + q0 + p1 + 2) >> 2) as u8);
    } else {
        let tc = tc0 + 1;
        let delta = ((((q0 - p0) << 2) + (p1 - q1) + 4) >> 3).clamp(-tc, tc);
        set(uv, -1, clip_u8(p0 + delta));
        set(uv, 0, clip_u8(q0 - delta));
    }
}

/// Spec 8.7 in-loop deblocking filter (vertical edges `0..4` then horizontal edges `0..4` per MB).
/// Operates in-place on tightly packed coded `y` (`width * height`) and interleaved NV12 `uv`
/// (`width * (height / 2)`).
#[allow(clippy::too_many_arguments)]
pub fn deblock_frame(
    y: &mut [u8],
    uv: &mut [u8],
    width: usize,
    height: usize,
    mb_info: &[MbDeblockInfo],
    slice_alpha_c0: i8,
    slice_beta: i8,
    disable_idc: u8,
) {
    if disable_idc == 1 || width < 16 || height < 16 {
        return;
    }
    let mb_w = width / 16;
    let mb_h = height / 16;
    if mb_info.len() < mb_w * mb_h || y.len() < width * height || uv.len() < width * (height / 2) {
        return;
    }

    for mb_y in 0..mb_h {
        for mb_x in 0..mb_w {
            let mb_idx = mb_y * mb_w + mb_x;
            let mb_q = &mb_info[mb_idx];

            // 1. Vertical edges (edge = 0..4, x = mb_x*16 + edge*4)
            for edge in 0..4usize {
                if edge == 0 && mb_x == 0 {
                    continue;
                }
                let mb_p = if edge == 0 {
                    &mb_info[mb_idx - 1]
                } else {
                    mb_q
                };
                if edge == 0 && disable_idc == 2 && mb_p.slice_id != mb_q.slice_id {
                    continue;
                }
                let qp_y = (i32::from(mb_p.qp_y) + i32::from(mb_q.qp_y) + 1) >> 1;
                let idx_a = (qp_y + i32::from(slice_alpha_c0)).clamp(0, 51) as usize;
                let idx_b = (qp_y + i32::from(slice_beta)).clamp(0, 51) as usize;
                let alpha_y = ALPHA_TABLE[idx_a];
                let beta_y = BETA_TABLE[idx_b];

                let qp_c = (i32::from(mb_p.qp_c) + i32::from(mb_q.qp_c) + 1) >> 1;
                let idx_ac = (qp_c + i32::from(slice_alpha_c0)).clamp(0, 51) as usize;
                let idx_bc = (qp_c + i32::from(slice_beta)).clamp(0, 51) as usize;
                let alpha_c = ALPHA_TABLE[idx_ac];
                let beta_c = BETA_TABLE[idx_bc];

                let x = mb_x * 16 + edge * 4;
                let mut edge_bs = [0u8; 4];
                for blk_row in 0..4usize {
                    let bp = blk_row * 4 + if edge == 0 { 3 } else { edge - 1 };
                    let bq = blk_row * 4 + edge;
                    let bs = compute_bs(mb_p, bp, mb_q, bq, edge == 0);
                    edge_bs[blk_row] = bs;
                    if bs == 0 {
                        continue;
                    }
                    let tc0 = if bs < 4 { TC0_TABLE[idx_a][(bs - 1) as usize] } else { 0 };
                    for dy in 0..4usize {
                        let py = mb_y * 16 + blk_row * 4 + dy;
                        filter_luma_sample(y, py * width + x, 1, bs, alpha_y, beta_y, tc0);
                    }
                }
                // Chroma vertical edges at luma edge 0 and edge 2 (chroma x = mb_x*8 + edge*2)
                if edge == 0 || edge == 2 {
                    let cx = mb_x * 8 + edge * 2;
                    for blk_row in 0..4usize {
                        let bs = edge_bs[blk_row];
                        if bs == 0 {
                            continue;
                        }
                        let tc0_c = if bs < 4 { TC0_TABLE[idx_ac][(bs - 1) as usize] } else { 0 };
                        for dy in 0..2usize {
                            let cy = mb_y * 8 + blk_row * 2 + dy;
                            let base = cy * width + cx * 2;
                            filter_chroma_sample(uv, base, 2, bs, alpha_c, beta_c, tc0_c);
                            filter_chroma_sample(uv, base + 1, 2, bs, alpha_c, beta_c, tc0_c);
                        }
                    }
                }
            }

            // 2. Horizontal edges (edge = 0..4, y = mb_y*16 + edge*4)
            for edge in 0..4usize {
                if edge == 0 && mb_y == 0 {
                    continue;
                }
                let mb_p = if edge == 0 {
                    &mb_info[mb_idx - mb_w]
                } else {
                    mb_q
                };
                if edge == 0 && disable_idc == 2 && mb_p.slice_id != mb_q.slice_id {
                    continue;
                }
                let qp_y = (i32::from(mb_p.qp_y) + i32::from(mb_q.qp_y) + 1) >> 1;
                let idx_a = (qp_y + i32::from(slice_alpha_c0)).clamp(0, 51) as usize;
                let idx_b = (qp_y + i32::from(slice_beta)).clamp(0, 51) as usize;
                let alpha_y = ALPHA_TABLE[idx_a];
                let beta_y = BETA_TABLE[idx_b];

                let qp_c = (i32::from(mb_p.qp_c) + i32::from(mb_q.qp_c) + 1) >> 1;
                let idx_ac = (qp_c + i32::from(slice_alpha_c0)).clamp(0, 51) as usize;
                let idx_bc = (qp_c + i32::from(slice_beta)).clamp(0, 51) as usize;
                let alpha_c = ALPHA_TABLE[idx_ac];
                let beta_c = BETA_TABLE[idx_bc];

                let py = mb_y * 16 + edge * 4;
                let mut edge_bs = [0u8; 4];
                for blk_col in 0..4usize {
                    let bp = (if edge == 0 { 3 } else { edge - 1 }) * 4 + blk_col;
                    let bq = edge * 4 + blk_col;
                    let bs = compute_bs(mb_p, bp, mb_q, bq, edge == 0);
                    edge_bs[blk_col] = bs;
                    if bs == 0 {
                        continue;
                    }
                    let tc0 = if bs < 4 { TC0_TABLE[idx_a][(bs - 1) as usize] } else { 0 };
                    for dx in 0..4usize {
                        let px = mb_x * 16 + blk_col * 4 + dx;
                        filter_luma_sample(y, py * width + px, width as isize, bs, alpha_y, beta_y, tc0);
                    }
                }
                if edge == 0 || edge == 2 {
                    let cy = mb_y * 8 + edge * 2;
                    for blk_col in 0..4usize {
                        let bs = edge_bs[blk_col];
                        if bs == 0 {
                            continue;
                        }
                        let tc0_c = if bs < 4 { TC0_TABLE[idx_ac][(bs - 1) as usize] } else { 0 };
                        for dx in 0..2usize {
                            let cx = mb_x * 8 + blk_col * 2 + dx;
                            let base = cy * width + cx * 2;
                            filter_chroma_sample(uv, base, width as isize, bs, alpha_c, beta_c, tc0_c);
                            filter_chroma_sample(uv, base + 1, width as isize, bs, alpha_c, beta_c, tc0_c);
                        }
                    }
                }
            }
        }
    }
}
