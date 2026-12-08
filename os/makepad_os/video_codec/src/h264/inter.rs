#![forbid(unsafe_code)]

//! H.264 Inter motion compensation (Spec 8.4): 1/4-pel 6-tap FIR luma, 1/8-pel bilinear chroma,
//! B-slice bi-prediction, weighted prediction, and median motion vector prediction.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MotionVec {
    pub x: i16,
    pub y: i16,
}

#[inline]
fn clip_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline]
fn sample_clamped(plane: &[u8], w: usize, h: usize, x: i32, y: i32) -> i32 {
    let cx = x.clamp(0, (w - 1) as i32) as usize;
    let cy = y.clamp(0, (h - 1) as i32) as usize;
    i32::from(plane[cy * w + cx])
}

#[inline]
fn fir6(s0: i32, s1: i32, s2: i32, s3: i32, s4: i32, s5: i32) -> i32 {
    s0 - 5 * s1 + 20 * s2 + 20 * s3 - 5 * s4 + s5
}

/// Spec 8.4.2.2.1: Luma quarter-pel motion compensation using 6-tap FIR `(1,-5,20,20,-5,1)`.
#[allow(clippy::too_many_arguments)]
pub fn mc_luma_block(
    ref_y: &[u8],
    ref_w: usize,
    ref_h: usize,
    x: i32,
    y: i32,
    bw: usize,
    bh: usize,
    mv: MotionVec,
    out: &mut [u8],
    out_stride: usize,
) {
    if ref_w == 0 || ref_h == 0 || bw == 0 || bh == 0 {
        return;
    }
    let ix = x + (i32::from(mv.x) >> 2);
    let iy = y + (i32::from(mv.y) >> 2);
    let fx = (mv.x & 3) as usize;
    let fy = (mv.y & 3) as usize;

    if fx == 0 && fy == 0 {
        for r in 0..bh {
            let cy = (iy + r as i32).clamp(0, (ref_h - 1) as i32) as usize;
            let dst_row = r * out_stride;
            for c in 0..bw {
                let cx = (ix + c as i32).clamp(0, (ref_w - 1) as i32) as usize;
                out[dst_row + c] = ref_y[cy * ref_w + cx];
            }
        }
        return;
    }

    let h_interp_raw = |px: i32, py: i32| -> i32 {
        fir6(
            sample_clamped(ref_y, ref_w, ref_h, px - 2, py),
            sample_clamped(ref_y, ref_w, ref_h, px - 1, py),
            sample_clamped(ref_y, ref_w, ref_h, px, py),
            sample_clamped(ref_y, ref_w, ref_h, px + 1, py),
            sample_clamped(ref_y, ref_w, ref_h, px + 2, py),
            sample_clamped(ref_y, ref_w, ref_h, px + 3, py),
        )
    };
    let v_interp_raw = |px: i32, py: i32| -> i32 {
        fir6(
            sample_clamped(ref_y, ref_w, ref_h, px, py - 2),
            sample_clamped(ref_y, ref_w, ref_h, px, py - 1),
            sample_clamped(ref_y, ref_w, ref_h, px, py),
            sample_clamped(ref_y, ref_w, ref_h, px, py + 1),
            sample_clamped(ref_y, ref_w, ref_h, px, py + 2),
            sample_clamped(ref_y, ref_w, ref_h, px, py + 3),
        )
    };
    let hv_interp = |px: i32, py: i32| -> i32 {
        let v = fir6(
            h_interp_raw(px, py - 2),
            h_interp_raw(px, py - 1),
            h_interp_raw(px, py),
            h_interp_raw(px, py + 1),
            h_interp_raw(px, py + 2),
            h_interp_raw(px, py + 3),
        );
        ((v + 512) >> 10).clamp(0, 255)
    };

    for r in 0..bh {
        let py = iy + r as i32;
        let dst_row = r * out_stride;
        for c in 0..bw {
            let px = ix + c as i32;
            let val = match (fx, fy) {
                (2, 0) => ((h_interp_raw(px, py) + 16) >> 5).clamp(0, 255),
                (1, 0) => {
                    let g = sample_clamped(ref_y, ref_w, ref_h, px, py);
                    let b = ((h_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    (g + b + 1) >> 1
                }
                (3, 0) => {
                    let g = sample_clamped(ref_y, ref_w, ref_h, px + 1, py);
                    let b = ((h_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    (g + b + 1) >> 1
                }
                (0, 2) => ((v_interp_raw(px, py) + 16) >> 5).clamp(0, 255),
                (0, 1) => {
                    let g = sample_clamped(ref_y, ref_w, ref_h, px, py);
                    let h = ((v_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    (g + h + 1) >> 1
                }
                (0, 3) => {
                    let g = sample_clamped(ref_y, ref_w, ref_h, px, py + 1);
                    let h = ((v_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    (g + h + 1) >> 1
                }
                (2, 2) => hv_interp(px, py),
                (1, 2) => {
                    let h = ((v_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    let j = hv_interp(px, py);
                    (h + j + 1) >> 1
                }
                (3, 2) => {
                    let m = ((v_interp_raw(px + 1, py) + 16) >> 5).clamp(0, 255);
                    let j = hv_interp(px, py);
                    (m + j + 1) >> 1
                }
                (2, 1) => {
                    let b = ((h_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    let j = hv_interp(px, py);
                    (b + j + 1) >> 1
                }
                (2, 3) => {
                    let s = ((h_interp_raw(px, py + 1) + 16) >> 5).clamp(0, 255);
                    let j = hv_interp(px, py);
                    (s + j + 1) >> 1
                }
                (1, 1) => {
                    let b = ((h_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    let h = ((v_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    (b + h + 1) >> 1
                }
                (3, 1) => {
                    let b = ((h_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    let m = ((v_interp_raw(px + 1, py) + 16) >> 5).clamp(0, 255);
                    (b + m + 1) >> 1
                }
                (1, 3) => {
                    let h = ((v_interp_raw(px, py) + 16) >> 5).clamp(0, 255);
                    let s = ((h_interp_raw(px, py + 1) + 16) >> 5).clamp(0, 255);
                    (h + s + 1) >> 1
                }
                _ => {
                    // (3, 3)
                    let m = ((v_interp_raw(px + 1, py) + 16) >> 5).clamp(0, 255);
                    let s = ((h_interp_raw(px, py + 1) + 16) >> 5).clamp(0, 255);
                    (m + s + 1) >> 1
                }
            };
            out[dst_row + c] = val as u8;
        }
    }
}

/// Spec 8.4.2.2.2: 1/8-pel bilinear chroma motion compensation reading interleaved NV12 `ref_uv`
/// (`ref_w` x `ref_h` in luma dimensions -> `ref_w / 2` x `ref_h / 2` chroma pixels, stride `ref_w`).
#[allow(clippy::too_many_arguments)]
pub fn mc_chroma_block(
    ref_uv: &[u8],
    ref_w: usize,
    ref_h: usize,
    x: i32,
    y: i32,
    bw: usize,
    bh: usize,
    mv: MotionVec,
    out_u: &mut [u8],
    out_v: &mut [u8],
    out_stride: usize,
) {
    let cw = ref_w / 2;
    let ch = ref_h / 2;
    if cw == 0 || ch == 0 || bw == 0 || bh == 0 {
        return;
    }
    let ix = x + (i32::from(mv.x) >> 3);
    let iy = y + (i32::from(mv.y) >> 3);
    let dx = i32::from(mv.x & 7);
    let dy = i32::from(mv.y & 7);
    let w00 = (8 - dx) * (8 - dy);
    let w10 = dx * (8 - dy);
    let w01 = (8 - dx) * dy;
    let w11 = dx * dy;

    let sample_uv = |px: i32, py: i32| -> (i32, i32) {
        let cx = px.clamp(0, (cw - 1) as i32) as usize;
        let cy = py.clamp(0, (ch - 1) as i32) as usize;
        let off = cy * ref_w + cx * 2;
        (i32::from(ref_uv[off]), i32::from(ref_uv[off + 1]))
    };

    for r in 0..bh {
        let py = iy + r as i32;
        let dst_row = r * out_stride;
        for c in 0..bw {
            let px = ix + c as i32;
            let (u00, v00) = sample_uv(px, py);
            let (u10, v10) = sample_uv(px + 1, py);
            let (u01, v01) = sample_uv(px, py + 1);
            let (u11, v11) = sample_uv(px + 1, py + 1);
            out_u[dst_row + c] =
                ((w00 * u00 + w10 * u10 + w01 * u01 + w11 * u11 + 32) >> 6) as u8;
            out_v[dst_row + c] =
                ((w00 * v00 + w10 * v10 + w01 * v01 + w11 * v11 + 32) >> 6) as u8;
        }
    }
}

/// Spec 8.4.2.3: Bi-prediction blending (default average or explicit `(w0, o0, w1, o1, denom)`).
#[allow(clippy::too_many_arguments)]
pub fn blend_bipred(
    l0: &[u8],
    l1: &[u8],
    bw: usize,
    bh: usize,
    stride: usize,
    weight: Option<(i16, i16, i16, i16, u8)>,
    dst: &mut [u8],
    dst_stride: usize,
) {
    match weight {
        None => {
            for r in 0..bh {
                let s = r * stride;
                let d = r * dst_stride;
                for c in 0..bw {
                    dst[d + c] = ((u16::from(l0[s + c]) + u16::from(l1[s + c]) + 1) >> 1) as u8;
                }
            }
        }
        Some((w0, o0, w1, o1, denom)) => {
            let shift = i32::from(denom) + 1;
            let round = 1i32 << denom;
            let off = (i32::from(o0) + i32::from(o1) + 1) >> 1;
            for r in 0..bh {
                let s = r * stride;
                let d = r * dst_stride;
                for c in 0..bw {
                    let num = i32::from(w0) * i32::from(l0[s + c])
                        + i32::from(w1) * i32::from(l1[s + c])
                        + round;
                    dst[d + c] = clip_u8((num >> shift) + off);
                }
            }
        }
    }
}

/// Spec 8.4.2.3.1: Explicit weighted uni-prediction for P/B slices.
pub fn apply_unipred_weight(
    buf: &mut [u8],
    bw: usize,
    bh: usize,
    stride: usize,
    w: i16,
    o: i16,
    denom: u8,
) {
    if denom == 0 {
        for r in 0..bh {
            let row = r * stride;
            for c in 0..bw {
                buf[row + c] = clip_u8(i32::from(w) * i32::from(buf[row + c]) + i32::from(o));
            }
        }
    } else {
        let round = 1i32 << (denom - 1);
        for r in 0..bh {
            let row = r * stride;
            for c in 0..bw {
                let v = ((i32::from(w) * i32::from(buf[row + c]) + round) >> denom) + i32::from(o);
                buf[row + c] = clip_u8(v);
            }
        }
    }
}

#[inline]
fn median3(a: i16, b: i16, c: i16) -> i16 {
    a.max(b).min(a.min(b).max(c))
}

/// Spec 8.4.1.3.1: Median MV predictor from neighbors `A` (left), `B` (top), `C` (top-right or top-left).
/// A neighbor is marked unavailable when its `ref_idx < 0`.
pub fn median_mv_pred(
    target_ref: i8,
    a: Option<(i8, MotionVec)>,
    b: Option<(i8, MotionVec)>,
    c: Option<(i8, MotionVec)>,
) -> MotionVec {
    let a = a.filter(|&(r, _)| r >= 0);
    let b = b.filter(|&(r, _)| r >= 0);
    let c = c.filter(|&(r, _)| r >= 0);

    match (a, b, c) {
        (None, None, None) => MotionVec::default(),
        (Some((_, mv)), None, None) => mv,
        (None, Some((_, mv)), None) => mv,
        (None, None, Some((_, mv))) => mv,
        _ => {
            let mut match_cnt = 0u8;
            let mut match_mv = MotionVec::default();
            for n in [a, b, c].into_iter().flatten() {
                if n.0 == target_ref {
                    match_cnt += 1;
                    match_mv = n.1;
                }
            }
            if match_cnt == 1 {
                return match_mv;
            }
            let mva = a.map_or(MotionVec::default(), |v| v.1);
            let mvb = b.map_or(MotionVec::default(), |v| v.1);
            let mvc = c.map_or(MotionVec::default(), |v| v.1);
            MotionVec {
                x: median3(mva.x, mvb.x, mvc.x),
                y: median3(mva.y, mvb.y, mvc.y),
            }
        }
    }
}
