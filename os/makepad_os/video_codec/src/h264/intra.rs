#![forbid(unsafe_code)]

//! H.264 Intra prediction (Spec 8.3) and 4x4 integer inverse transform / Hadamard DC /
//! dequantization (Spec 8.5.12).

/// Spec 8.5.8 Table 8-15: `QP_C` from `qP_I` (clamped `0..=51`).
pub const CHROMA_QP_TABLE: [u8; 52] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
    16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 29, 30,
    31, 32, 32, 33, 34, 34, 35, 35, 36, 36, 37, 37, 37, 38, 38, 38,
    39, 39, 39, 39,
];

/// Spec 8.5.12.1 `LevelScale4x4[qp % 6][pos_type]` (`0=even-even, 1=odd-odd, 2=mixed`).
pub const LEVEL_SCALE_4X4: [[i32; 3]; 6] = [
    [10, 16, 13],
    [11, 18, 14],
    [13, 20, 16],
    [14, 23, 18],
    [16, 25, 20],
    [18, 29, 23],
];

/// Map 4x4 raster index (0..16) -> `LEVEL_SCALE_4X4` column (`0, 1, or 2`).
const POS_SCALE_TYPE: [usize; 16] = [
    0, 2, 0, 2,
    2, 1, 2, 1,
    0, 2, 0, 2,
    2, 1, 2, 1,
];

pub fn chroma_qp(luma_qp: i8, chroma_offset: i8) -> u8 {
    let qpi = (i32::from(luma_qp) + i32::from(chroma_offset)).clamp(0, 51) as usize;
    CHROMA_QP_TABLE[qpi]
}

#[inline]
fn clip_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// Spec 8.3.1: `Intra_4x4` prediction modes `0..=8`.
#[allow(clippy::too_many_arguments)]
pub fn predict_intra_4x4(
    dst: &mut [u8],
    stride: usize,
    bx: usize,
    by: usize,
    mode: u8,
    avail_l: bool,
    avail_t: bool,
    avail_tr: bool,
    avail_tl: bool,
) {
    let mut t = [128i32; 8];
    let mut l = [128i32; 4];
    if avail_t && by > 0 {
        for x in 0..4 {
            t[x] = i32::from(dst[(by - 1) * stride + bx + x]);
        }
        if avail_tr && bx + 7 < stride {
            for x in 0..4 {
                t[4 + x] = i32::from(dst[(by - 1) * stride + bx + 4 + x]);
            }
        } else {
            for x in 4..8 {
                t[x] = t[3];
            }
        }
    }
    if avail_l && bx > 0 {
        for y in 0..4 {
            l[y] = i32::from(dst[(by + y) * stride + bx - 1]);
        }
    }
    let tl = if avail_tl && bx > 0 && by > 0 {
        i32::from(dst[(by - 1) * stride + bx - 1])
    } else if avail_t {
        t[0]
    } else if avail_l {
        l[0]
    } else {
        128
    };

    let mut p = [[0u8; 4]; 4];
    match mode {
        0 => {
            // Vertical
            for y in 0..4 {
                for x in 0..4 {
                    p[y][x] = t[x] as u8;
                }
            }
        }
        1 => {
            // Horizontal
            for y in 0..4 {
                for x in 0..4 {
                    p[y][x] = l[y] as u8;
                }
            }
        }
        2 => {
            // DC
            let dc = match (avail_l, avail_t) {
                (true, true) => {
                    let s: i32 = t[0..4].iter().sum::<i32>() + l[0..4].iter().sum::<i32>();
                    ((s + 4) >> 3) as u8
                }
                (true, false) => ((l[0..4].iter().sum::<i32>() + 2) >> 2) as u8,
                (false, true) => ((t[0..4].iter().sum::<i32>() + 2) >> 2) as u8,
                (false, false) => 128,
            };
            p = [[dc; 4]; 4];
        }
        3 => {
            // Diagonal Down-Left
            for y in 0..4 {
                for x in 0..4 {
                    let v = if x == 3 && y == 3 {
                        (t[6] + 3 * t[7] + 2) >> 2
                    } else {
                        let k = x + y;
                        (t[k] + 2 * t[k + 1] + t[k + 2] + 2) >> 2
                    };
                    p[y][x] = v as u8;
                }
            }
        }
        4 => {
            // Diagonal Down-Right
            // Ordered samples: [l3, l2, l1, l0, tl, t0, t1, t2, t3] at indices 0..=8
            let s = [l[3], l[2], l[1], l[0], tl, t[0], t[1], t[2], t[3]];
            for y in 0..4 {
                for x in 0..4 {
                    let idx = 4 + x - y; // 1..=7
                    p[y][x] = ((s[idx - 1] + 2 * s[idx] + s[idx + 1] + 2) >> 2) as u8;
                }
            }
        }
        5 => {
            // Vertical-Right
            let s = [l[3], l[2], l[1], l[0], tl, t[0], t[1], t[2], t[3]];
            for y in 0..4 {
                for x in 0..4 {
                    let zvr = 2 * (x as i32) - (y as i32);
                    let v = match zvr {
                        0 | 2 | 4 | 6 => {
                            let idx = (4 + (x as i32) - ((y as i32) >> 1)) as usize;
                            (s[idx - 1] + s[idx] + 1) >> 1
                        }
                        1 | 3 | 5 => {
                            let idx = (4 + (x as i32) - ((y as i32) >> 1)) as usize;
                            (s[idx - 2] + 2 * s[idx - 1] + s[idx] + 2) >> 2
                        }
                        -1 => (l[0] + 2 * tl + t[0] + 2) >> 2,
                        -2 => (l[1] + 2 * l[0] + tl + 2) >> 2,
                        _ => (l[2] + 2 * l[1] + l[0] + 2) >> 2,
                    };
                    p[y][x] = v as u8;
                }
            }
        }
        6 => {
            // Horizontal-Down
            let s = [l[3], l[2], l[1], l[0], tl, t[0], t[1], t[2], t[3]];
            for y in 0..4 {
                for x in 0..4 {
                    let zhd = 2 * (y as i32) - (x as i32);
                    let v = match zhd {
                        0 | 2 | 4 | 6 => {
                            let idx = (4 - (y as i32) + ((x as i32) >> 1)) as usize;
                            (s[idx] + s[idx - 1] + 1) >> 1
                        }
                        1 | 3 | 5 => {
                            let idx = (4 - (y as i32) + ((x as i32) >> 1)) as usize;
                            (s[idx + 1] + 2 * s[idx] + s[idx - 1] + 2) >> 2
                        }
                        -1 => (l[0] + 2 * tl + t[0] + 2) >> 2,
                        -2 => (tl + 2 * t[0] + t[1] + 2) >> 2,
                        _ => (t[0] + 2 * t[1] + t[2] + 2) >> 2,
                    };
                    p[y][x] = v as u8;
                }
            }
        }
        7 => {
            // Vertical-Left
            for y in 0..4 {
                for x in 0..4 {
                    let k = x + (y >> 1);
                    let v = if (y & 1) == 0 {
                        (t[k] + t[k + 1] + 1) >> 1
                    } else {
                        (t[k] + 2 * t[k + 1] + t[k + 2] + 2) >> 2
                    };
                    p[y][x] = v as u8;
                }
            }
        }
        _ => {
            // 8: Horizontal-Up
            for y in 0..4 {
                for x in 0..4 {
                    let zhu = x + 2 * y;
                    let v = match zhu {
                        0 | 2 | 4 => (l[zhu >> 1] + l[(zhu >> 1) + 1] + 1) >> 1,
                        1 | 3 => (l[zhu >> 1] + 2 * l[(zhu >> 1) + 1] + l[(zhu >> 1) + 2] + 2) >> 2,
                        5 => (l[2] + 3 * l[3] + 2) >> 2,
                        _ => l[3],
                    };
                    p[y][x] = v as u8;
                }
            }
        }
    }

    for y in 0..4 {
        let row = (by + y) * stride + bx;
        dst[row..row + 4].copy_from_slice(&p[y]);
    }
}

/// Spec 8.3.3: `Intra_16x16` prediction modes `0..=3` (`0=V, 1=H, 2=DC, 3=Plane`).
pub fn predict_intra_16x16(
    dst: &mut [u8],
    stride: usize,
    mb_x: usize,
    mb_y: usize,
    mode: u8,
    avail_l: bool,
    avail_t: bool,
) {
    let bx = mb_x * 16;
    let by = mb_y * 16;
    match mode {
        0 => {
            // Vertical
            for y in 0..16 {
                for x in 0..16 {
                    let v = if avail_t && by > 0 {
                        dst[(by - 1) * stride + bx + x]
                    } else {
                        128
                    };
                    dst[(by + y) * stride + bx + x] = v;
                }
            }
        }
        1 => {
            // Horizontal
            for y in 0..16 {
                let v = if avail_l && bx > 0 {
                    dst[(by + y) * stride + bx - 1]
                } else {
                    128
                };
                let row = (by + y) * stride + bx;
                dst[row..row + 16].fill(v);
            }
        }
        2 => {
            // DC
            let dc = match (avail_l && bx > 0, avail_t && by > 0) {
                (true, true) => {
                    let mut sum = 0i32;
                    for i in 0..16 {
                        sum += i32::from(dst[(by - 1) * stride + bx + i]);
                        sum += i32::from(dst[(by + i) * stride + bx - 1]);
                    }
                    ((sum + 16) >> 5) as u8
                }
                (true, false) => {
                    let mut sum = 0i32;
                    for i in 0..16 {
                        sum += i32::from(dst[(by + i) * stride + bx - 1]);
                    }
                    ((sum + 8) >> 4) as u8
                }
                (false, true) => {
                    let mut sum = 0i32;
                    for i in 0..16 {
                        sum += i32::from(dst[(by - 1) * stride + bx + i]);
                    }
                    ((sum + 8) >> 4) as u8
                }
                (false, false) => 128,
            };
            for y in 0..16 {
                let row = (by + y) * stride + bx;
                dst[row..row + 16].fill(dc);
            }
        }
        _ => {
            // 3: Plane (requires both top & left; falls back gracefully if unavailable)
            if !(avail_l && avail_t && bx > 0 && by > 0) {
                predict_intra_16x16(dst, stride, mb_x, mb_y, 2, avail_l, avail_t);
                return;
            }
            let top = |i: isize| -> i32 {
                if i < 0 {
                    i32::from(dst[(by - 1) * stride + bx - 1])
                } else {
                    i32::from(dst[(by - 1) * stride + bx + i as usize])
                }
            };
            let left = |i: isize| -> i32 {
                if i < 0 {
                    i32::from(dst[(by - 1) * stride + bx - 1])
                } else {
                    i32::from(dst[(by + i as usize) * stride + bx - 1])
                }
            };
            let mut h_acc = 0i32;
            let mut v_acc = 0i32;
            for i in 0..8isize {
                h_acc += (i as i32 + 1) * (top(8 + i) - top(6 - i));
                v_acc += (i as i32 + 1) * (left(8 + i) - left(6 - i));
            }
            let a = 16 * (top(15) + left(15));
            let b = (5 * h_acc + 32) >> 6;
            let c = (5 * v_acc + 32) >> 6;
            for y in 0..16i32 {
                let row = (by + y as usize) * stride + bx;
                for x in 0..16i32 {
                    dst[row + x as usize] = clip_u8((a + b * (x - 7) + c * (y - 7) + 16) >> 5);
                }
            }
        }
    }
}

/// Spec 8.3.4: `Intra_Chroma_8x8` prediction modes `0..=3` (`0=DC, 1=H, 2=V, 3=Plane`)
/// on a single planar chroma plane (`stride == coded_w / 2`).
pub fn predict_intra_chroma_8x8(
    dst: &mut [u8],
    stride: usize,
    mb_x: usize,
    mb_y: usize,
    mode: u8,
    avail_l: bool,
    avail_t: bool,
) {
    let bx = mb_x * 8;
    let by = mb_y * 8;
    let al = avail_l && bx > 0;
    let at = avail_t && by > 0;
    match mode {
        0 => {
            // DC: per 4x4 sub-block (Spec 8.3.4.1)
            let sum_t0: i32 = if at {
                (0..4).map(|x| i32::from(dst[(by - 1) * stride + bx + x])).sum()
            } else {
                0
            };
            let sum_t1: i32 = if at {
                (4..8).map(|x| i32::from(dst[(by - 1) * stride + bx + x])).sum()
            } else {
                0
            };
            let sum_l0: i32 = if al {
                (0..4).map(|y| i32::from(dst[(by + y) * stride + bx - 1])).sum()
            } else {
                0
            };
            let sum_l1: i32 = if al {
                (4..8).map(|y| i32::from(dst[(by + y) * stride + bx - 1])).sum()
            } else {
                0
            };
            let dc = [
                match (al, at) {
                    (true, true) => ((sum_t0 + sum_l0 + 4) >> 3) as u8,
                    (true, false) => ((sum_l0 + 2) >> 2) as u8,
                    (false, true) => ((sum_t0 + 2) >> 2) as u8,
                    (false, false) => 128,
                },
                if at {
                    ((sum_t1 + 2) >> 2) as u8
                } else if al {
                    ((sum_l0 + 2) >> 2) as u8
                } else {
                    128
                },
                if al {
                    ((sum_l1 + 2) >> 2) as u8
                } else if at {
                    ((sum_t0 + 2) >> 2) as u8
                } else {
                    128
                },
                match (al, at) {
                    (true, true) => ((sum_t1 + sum_l1 + 4) >> 3) as u8,
                    (true, false) => ((sum_l1 + 2) >> 2) as u8,
                    (false, true) => ((sum_t1 + 2) >> 2) as u8,
                    (false, false) => 128,
                },
            ];
            for y in 0..8 {
                let row = (by + y) * stride + bx;
                let idx_l = if y < 4 { 0 } else { 2 };
                dst[row..row + 4].fill(dc[idx_l]);
                dst[row + 4..row + 8].fill(dc[idx_l + 1]);
            }
        }
        1 => {
            // Horizontal
            for y in 0..8 {
                let v = if al {
                    dst[(by + y) * stride + bx - 1]
                } else {
                    128
                };
                let row = (by + y) * stride + bx;
                dst[row..row + 8].fill(v);
            }
        }
        2 => {
            // Vertical
            for y in 0..8 {
                let row = (by + y) * stride + bx;
                for x in 0..8 {
                    dst[row + x] = if at {
                        dst[(by - 1) * stride + bx + x]
                    } else {
                        128
                    };
                }
            }
        }
        _ => {
            // 3: Plane
            if !(al && at) {
                predict_intra_chroma_8x8(dst, stride, mb_x, mb_y, 0, avail_l, avail_t);
                return;
            }
            let top = |i: isize| -> i32 {
                if i < 0 {
                    i32::from(dst[(by - 1) * stride + bx - 1])
                } else {
                    i32::from(dst[(by - 1) * stride + bx + i as usize])
                }
            };
            let left = |i: isize| -> i32 {
                if i < 0 {
                    i32::from(dst[(by - 1) * stride + bx - 1])
                } else {
                    i32::from(dst[(by + i as usize) * stride + bx - 1])
                }
            };
            let mut h_acc = 0i32;
            let mut v_acc = 0i32;
            for i in 0..4isize {
                h_acc += (i as i32 + 1) * (top(4 + i) - top(2 - i));
                v_acc += (i as i32 + 1) * (left(4 + i) - left(2 - i));
            }
            let a = 16 * (top(7) + left(7));
            let b = (34 * h_acc + 32) >> 6;
            let c = (34 * v_acc + 32) >> 6;
            for y in 0..8i32 {
                let row = (by + y as usize) * stride + bx;
                for x in 0..8i32 {
                    dst[row + x as usize] = clip_u8((a + b * (x - 3) + c * (y - 3) + 16) >> 5);
                }
            }
        }
    }
}

/// Spec 8.5.12.2: 4x4 inverse Hadamard + DC dequantization for Intra_16x16 luma DC.
pub fn inv_hadamard_dequant_4x4(dc_in: &[i32; 16], qp: u8) -> [i32; 16] {
    let mut tmp = [0i32; 16];
    for r in 0..4 {
        let i = r * 4;
        let a = dc_in[i] + dc_in[i + 2];
        let b = dc_in[i] - dc_in[i + 2];
        let c = dc_in[i + 1] - dc_in[i + 3];
        let d = dc_in[i + 1] + dc_in[i + 3];
        tmp[i] = a + d;
        tmp[i + 1] = b + c;
        tmp[i + 2] = b - c;
        tmp[i + 3] = a - d;
    }
    let mut f = [0i32; 16];
    for c in 0..4 {
        let a = tmp[c] + tmp[8 + c];
        let b = tmp[c] - tmp[8 + c];
        let e = tmp[4 + c] - tmp[12 + c];
        let d = tmp[4 + c] + tmp[12 + c];
        f[c] = a + d;
        f[4 + c] = b + e;
        f[8 + c] = b - e;
        f[12 + c] = a - d;
    }
    let q_per = i32::from(qp / 6);
    let level_scale = LEVEL_SCALE_4X4[(qp % 6) as usize][0] * 16;
    let mut out = [0i32; 16];
    for i in 0..16 {
        out[i] = if q_per >= 6 {
            (f[i] * level_scale) << (q_per - 6)
        } else {
            (f[i] * level_scale + (1 << (5 - q_per))) >> (6 - q_per)
        };
    }
    out
}

/// Spec 8.5.12.1: 2x2 inverse Hadamard + DC dequantization for 4:2:0 chroma DC.
pub fn inv_hadamard_dequant_2x2(dc_in: &[i32; 4], qp_c: u8) -> [i32; 4] {
    let f = [
        dc_in[0] + dc_in[1] + dc_in[2] + dc_in[3],
        dc_in[0] - dc_in[1] + dc_in[2] - dc_in[3],
        dc_in[0] + dc_in[1] - dc_in[2] - dc_in[3],
        dc_in[0] - dc_in[1] - dc_in[2] + dc_in[3],
    ];
    let q_per = i32::from(qp_c / 6);
    let level_scale = LEVEL_SCALE_4X4[(qp_c % 6) as usize][0] * 16;
    let mut out = [0i32; 4];
    for i in 0..4 {
        out[i] = if q_per >= 5 {
            (f[i] * level_scale) << (q_per - 5)
        } else {
            (f[i] * level_scale) >> (5 - q_per)
        };
    }
    out
}

/// Spec 8.5.12: 4x4 dequantization + integer inverse transform, added to `dst` at `(bx, by)`.
/// `coeffs` is in 4x4 raster order (`y*4 + x`). When `is_dc_replaced` is true, `coeffs[0]` is
/// already dequantized (from `inv_hadamard_dequant_4x4` or `inv_hadamard_dequant_2x2`).
#[allow(clippy::too_many_arguments)]
pub fn dequant_idct_4x4_add(
    coeffs: &[i32; 16],
    qp: u8,
    is_dc_replaced: bool,
    dst: &mut [u8],
    stride: usize,
    bx: usize,
    by: usize,
) {
    let q_per = i32::from(qp / 6);
    let q_rem = (qp % 6) as usize;
    let mut d = [0i32; 16];
    for i in 0..16 {
        if i == 0 && is_dc_replaced {
            d[0] = coeffs[0];
        } else if coeffs[i] != 0 {
            let scale = LEVEL_SCALE_4X4[q_rem][POS_SCALE_TYPE[i]];
            d[i] = (coeffs[i] * scale) << q_per;
        }
    }

    // Horizontal 1D inverse transform
    let mut e = [0i32; 16];
    for r in 0..4 {
        let i = r * 4;
        let e0 = d[i] + d[i + 2];
        let e1 = d[i] - d[i + 2];
        let e2 = (d[i + 1] >> 1) - d[i + 3];
        let e3 = d[i + 1] + (d[i + 3] >> 1);
        e[i] = e0 + e3;
        e[i + 1] = e1 + e2;
        e[i + 2] = e1 - e2;
        e[i + 3] = e0 - e3;
    }

    // Vertical 1D inverse transform + rounding + saturation add
    for c in 0..4 {
        let f0 = e[c] + e[8 + c];
        let f1 = e[c] - e[8 + c];
        let f2 = (e[4 + c] >> 1) - e[12 + c];
        let f3 = e[4 + c] + (e[12 + c] >> 1);
        let r0 = (f0 + f3 + 32) >> 6;
        let r1 = (f1 + f2 + 32) >> 6;
        let r2 = (f1 - f2 + 32) >> 6;
        let r3 = (f0 - f3 + 32) >> 6;

        let p0 = &mut dst[by * stride + bx + c];
        *p0 = clip_u8(i32::from(*p0) + r0);
        let p1 = &mut dst[(by + 1) * stride + bx + c];
        *p1 = clip_u8(i32::from(*p1) + r1);
        let p2 = &mut dst[(by + 2) * stride + bx + c];
        *p2 = clip_u8(i32::from(*p2) + r2);
        let p3 = &mut dst[(by + 3) * stride + bx + c];
        *p3 = clip_u8(i32::from(*p3) + r3);
    }
}
