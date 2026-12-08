#![forbid(unsafe_code)]

//! H.264 Constrained Baseline forward 4x4 DCT / Hadamard / quantization,
//! `I_16x16` mode selection, and bounded `<= 25`-SAD diamond motion estimation.

use crate::h264::inter::{mc_luma_block, MotionVec};
use crate::h264::intra::predict_intra_16x16;

/// H.264 JM/x264 forward quantization scaling factors `M_f[qp % 6][pos_type]`.
pub const QUANT_MF: [[i32; 3]; 6] = [
    [13107, 5243, 8066],
    [11916, 4660, 7490],
    [10082, 4194, 6554],
    [9362, 3647, 5825],
    [8192, 3355, 5243],
    [7282, 2893, 4559],
];

const POS_SCALE_TYPE: [usize; 16] = [
    0, 2, 0, 2,
    2, 1, 2, 1,
    0, 2, 0, 2,
    2, 1, 2, 1,
];

/// Forward 4x4 H.264 integer transform (exact inverse of `dequant_idct_4x4_add` transform).
pub fn fdct_4x4(res: &[i32; 16]) -> [i32; 16] {
    let mut tmp = [0i32; 16];
    for r in 0..4 {
        let i = r * 4;
        let s0 = res[i] + res[i + 3];
        let s3 = res[i] - res[i + 3];
        let s1 = res[i + 1] + res[i + 2];
        let s2 = res[i + 1] - res[i + 2];
        tmp[i] = s0 + s1;
        tmp[i + 1] = (s3 << 1) + s2;
        tmp[i + 2] = s0 - s1;
        tmp[i + 3] = s3 - (s2 << 1);
    }
    let mut out = [0i32; 16];
    for c in 0..4 {
        let s0 = tmp[c] + tmp[12 + c];
        let s3 = tmp[c] - tmp[12 + c];
        let s1 = tmp[4 + c] + tmp[8 + c];
        let s2 = tmp[4 + c] - tmp[8 + c];
        out[c] = s0 + s1;
        out[4 + c] = (s3 << 1) + s2;
        out[8 + c] = s0 - s1;
        out[12 + c] = s3 - (s2 << 1);
    }
    out
}

/// Forward 4x4 Hadamard transform for `I_16x16` luma DC (`(H * DC * H^T) / 2`).
pub fn forward_hadamard_4x4(dc: &[i32; 16]) -> [i32; 16] {
    let mut tmp = [0i32; 16];
    for r in 0..4 {
        let i = r * 4;
        let a = dc[i] + dc[i + 3];
        let b = dc[i + 1] + dc[i + 2];
        let c = dc[i + 1] - dc[i + 2];
        let d = dc[i] - dc[i + 3];
        tmp[i] = a + b;
        tmp[i + 1] = c + d;
        tmp[i + 2] = a - b;
        tmp[i + 3] = d - c;
    }
    let mut out = [0i32; 16];
    for c in 0..4 {
        let a = tmp[c] + tmp[12 + c];
        let b = tmp[4 + c] + tmp[8 + c];
        let e = tmp[4 + c] - tmp[8 + c];
        let d = tmp[c] - tmp[12 + c];
        out[c] = (a + b) >> 1;
        out[4 + c] = (e + d) >> 1;
        out[8 + c] = (a - b) >> 1;
        out[12 + c] = (d - e) >> 1;
    }
    out
}

/// Forward 2x2 Hadamard transform for 4:2:0 chroma DC.
pub fn forward_hadamard_2x2(dc: &[i32; 4]) -> [i32; 4] {
    [
        dc[0] + dc[1] + dc[2] + dc[3],
        dc[0] - dc[1] + dc[2] - dc[3],
        dc[0] + dc[1] - dc[2] - dc[3],
        dc[0] - dc[1] - dc[2] + dc[3],
    ]
}

/// Quantize a 4x4 transformed block in raster order.
pub fn quant_4x4(dct: &[i32; 16], qp: u8, is_intra: bool) -> [i32; 16] {
    let q_per = i32::from(qp / 6);
    let q_rem = (qp % 6) as usize;
    let qbits = 15 + q_per;
    let f = (1i32 << qbits) / if is_intra { 3 } else { 6 };
    let mut out = [0i32; 16];
    for i in 0..16 {
        let mf = QUANT_MF[q_rem][POS_SCALE_TYPE[i]];
        let v = dct[i];
        let mag = ((i64::from(v.abs()) * i64::from(mf) + i64::from(f)) >> qbits) as i32;
        out[i] = if v < 0 { -mag } else { mag };
    }
    out
}

/// Quantize a 4x4 `I_16x16` Hadamard DC block.
pub fn quant_4x4_dc(hadamard: &[i32; 16], qp: u8) -> [i32; 16] {
    let q_per = i32::from(qp / 6);
    let q_rem = (qp % 6) as usize;
    let qbits = 16 + q_per;
    let mf = QUANT_MF[q_rem][0];
    let f = (1i32 << qbits) / 3;
    let mut out = [0i32; 16];
    for i in 0..16 {
        let v = hadamard[i];
        let mag = ((i64::from(v.abs()) * i64::from(mf) + i64::from(f)) >> qbits) as i32;
        out[i] = if v < 0 { -mag } else { mag };
    }
    out
}

/// Quantize a 2x2 chroma Hadamard DC block.
pub fn quant_2x2_dc(hadamard: &[i32; 4], qp_c: u8, is_intra: bool) -> [i32; 4] {
    let q_per = i32::from(qp_c / 6);
    let q_rem = (qp_c % 6) as usize;
    let qbits = 16 + q_per;
    let mf = QUANT_MF[q_rem][0];
    let f = (1i32 << qbits) / if is_intra { 3 } else { 6 };
    let mut out = [0i32; 4];
    for i in 0..4 {
        let v = hadamard[i];
        let mag = ((i64::from(v.abs()) * i64::from(mf) + i64::from(f)) >> qbits) as i32;
        out[i] = if v < 0 { -mag } else { mag };
    }
    out
}

/// Compute 16x16 Sum of Absolute Differences between `src` at `(sx, sy)` and `pred` (stride 16).
pub fn sad_16x16_vs_buf(src: &[u8], src_stride: usize, sx: usize, sy: usize, pred: &[u8; 256]) -> u32 {
    let mut sad = 0u32;
    for r in 0..16 {
        let s_row = (sy + r) * src_stride + sx;
        let p_row = r * 16;
        for c in 0..16 {
            sad += u32::from(src[s_row + c].abs_diff(pred[p_row + c]));
        }
    }
    sad
}

/// Evaluate all available `I_16x16` prediction modes (`0=V, 1=H, 2=DC, 3=Plane`) and return `(best_mode, best_sad)`.
pub fn select_i16x16_mode(
    src_y: &[u8],
    recon_y: &mut [u8],
    stride: usize,
    mb_x: usize,
    mb_y: usize,
) -> (u8, u32) {
    let avail_l = mb_x > 0;
    let avail_t = mb_y > 0;
    let mut best_mode = 2u8;
    let mut best_sad = u32::MAX;
    let mut candidates = [2u8, 0, 1, 3];
    let count = match (avail_l, avail_t) {
        (true, true) => 4,
        (false, true) => {
            candidates = [2, 0, 2, 2];
            2
        }
        (true, false) => {
            candidates = [2, 1, 2, 2];
            2
        }
        (false, false) => 1,
    };

    let bx = mb_x * 16;
    let by = mb_y * 16;
    let mut pred = [0u8; 256];
    for &mode in &candidates[..count] {
        predict_intra_16x16(recon_y, stride, mb_x, mb_y, mode, avail_l, avail_t);
        for r in 0..16 {
            let off = (by + r) * stride + bx;
            pred[r * 16..r * 16 + 16].copy_from_slice(&recon_y[off..off + 16]);
        }
        let sad = sad_16x16_vs_buf(src_y, stride, bx, by, &pred);
        if sad < best_sad {
            best_sad = sad;
            best_mode = mode;
        }
    }
    (best_mode, best_sad)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmbDecision {
    Skip,
    Inter16x16 { mv: MotionVec, cost: u32 },
    Intra16x16 { mode: u8, sad: u32 },
}

fn ue_bits(val: u32) -> u32 {
    let code = u64::from(val) + 1;
    2 * (64 - code.leading_zeros()) - 1
}

fn se_bits(v: i32) -> u32 {
    let code = if v <= 0 {
        v.unsigned_abs() * 2
    } else {
        (v as u32) * 2 - 1
    };
    ue_bits(code)
}

fn mv_rate_cost(mv: MotionVec, mvp: MotionVec, qp: u8) -> u32 {
    let bits = se_bits(i32::from(mv.x - mvp.x)) + se_bits(i32::from(mv.y - mvp.y));
    let lambda = match qp {
        0..=18 => 4,
        19..=24 => 8,
        25..=30 => 14,
        31..=36 => 24,
        _ => 38,
    };
    bits * lambda
}

/// Bounded 3-step / diamond integer-pel motion search (`<= 25` SAD evaluations per MB, `±16 px` window)
/// deciding between `P_Skip`, `P_L0_16x16`, and `I_16x16` intra refresh.
#[allow(clippy::too_many_arguments)]
pub fn decide_p_macroblock(
    src_y: &[u8],
    ref_y: &[u8],
    recon_y: &mut [u8],
    width: usize,
    height: usize,
    mb_x: usize,
    mb_y: usize,
    mvp: MotionVec,
    skip_mv: MotionVec,
    qp: u8,
) -> PmbDecision {
    let bx = mb_x * 16;
    let by = mb_y * 16;
    let mut pred = [0u8; 256];

    // 1. Evaluate P_Skip candidate first.
    mc_luma_block(ref_y, width, height, bx as i32, by as i32, 16, 16, skip_mv, &mut pred, 16);
    let skip_sad = sad_16x16_vs_buf(src_y, width, bx, by, &pred);
    let skip_thresh = u32::from(qp).saturating_mul(6).max(48);
    if skip_sad < skip_thresh {
        return PmbDecision::Skip;
    }

    // 2. Bounded 3-step integer-pel search around (0,0) and mvp (at most 25 SAD checks total).
    let mut best_mv = MotionVec::default();
    let mut best_cost = u32::MAX;
    let mut evals = 0u32;

    let mut try_cand = |cx: i16, cy: i16, best_mv: &mut MotionVec, best_cost: &mut u32, evals: &mut u32| {
        if *evals >= 25 {
            return;
        }
        let cx = cx.clamp(-16, 16);
        let cy = cy.clamp(-16, 16);
        let mv = MotionVec { x: cx * 4, y: cy * 4 };
        mc_luma_block(ref_y, width, height, bx as i32, by as i32, 16, 16, mv, &mut pred, 16);
        *evals += 1;
        let sad = sad_16x16_vs_buf(src_y, width, bx, by, &pred);
        let cost = sad.saturating_add(mv_rate_cost(mv, mvp, qp));
        if cost < *best_cost {
            *best_cost = cost;
            *best_mv = mv;
        }
    };

    try_cand(0, 0, &mut best_mv, &mut best_cost, &mut evals);
    let mvp_ix = (mvp.x / 4).clamp(-16, 16);
    let mvp_iy = (mvp.y / 4).clamp(-16, 16);
    if mvp_ix != 0 || mvp_iy != 0 {
        try_cand(mvp_ix, mvp_iy, &mut best_mv, &mut best_cost, &mut evals);
    }

    let mut cx = best_mv.x / 4;
    let mut cy = best_mv.y / 4;
    for step in [8i16, 4, 2, 1] {
        let base_x = cx;
        let base_y = cy;
        for (dx, dy) in [(-step, 0), (step, 0), (0, -step), (0, step)] {
            try_cand(base_x + dx, base_y + dy, &mut best_mv, &mut best_cost, &mut evals);
        }
        cx = best_mv.x / 4;
        cy = best_mv.y / 4;
    }

    // 3. Compare against I_16x16 intra refresh.
    let (intra_mode, intra_sad) = select_i16x16_mode(src_y, recon_y, width, mb_x, mb_y);
    let intra_bias = u32::from(qp) * 16;
    if intra_sad.saturating_add(intra_bias) < best_cost {
        PmbDecision::Intra16x16 {
            mode: intra_mode,
            sad: intra_sad,
        }
    } else {
        PmbDecision::Inter16x16 {
            mv: best_mv,
            cost: best_cost,
        }
    }
}
