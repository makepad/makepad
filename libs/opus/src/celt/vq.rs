/* Copyright (c) 2007-2008 CSIRO
   Copyright (c) 2007-2009 Xiph.Org Foundation
   Written by Jean-Marc Valin */
/*
   Redistribution and use in source and binary forms, with or without
   modification, are permitted provided that the following conditions
   are met:

   - Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

   - Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the distribution.

   THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
   ``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
   LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
   A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER
   OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
   EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
   PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
   PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
   LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
   NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
   SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
*/

/* Copyright (c) 2002-2008 Jean-Marc Valin
   Copyright (c) 2007-2008 CSIRO
   Copyright (c) 2007-2009 Xiph.Org Foundation
   Written by Jean-Marc Valin */
/*
   Redistribution and use in source and binary forms, with or without
   modification, are permitted provided that the following conditions
   are met:

   - Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

   - Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the distribution.

   THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
   ``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
   LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
   A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER
   OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
   EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
   PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
   PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
   LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
   NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
   SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
*/
// Ported to Rust from libopus 1.5.2 celt/vq.c, mathops.h, pitch.h.

use super::cwrs::{decode_pulses, encode_pulses};
use super::mode::{MAX_LM, NB_BANDS};
use super::tables::EBAND5MS;
use crate::range::{RangeDecoder, RangeEncoder};

// The final band of the longest transform is the widest in the standard mode.
pub(crate) const MAX_BAND_SIZE: usize =
    ((EBAND5MS[NB_BANDS] - EBAND5MS[NB_BANDS - 1]) as usize) << MAX_LM;
pub(crate) const EPSILON: f32 = 1e-15;

pub(crate) fn celt_inner_prod(x: &[f32], y: &[f32]) -> f32 {
    let mut sum = 0.0;
    for (&a, &b) in x.iter().zip(y) {
        sum += a * b;
    }
    sum
}

pub(crate) fn celt_sqrt(x: f32) -> f32 {
    f64::from(x).sqrt() as f32
}

fn fast_atan2f(y: f32, x: f32) -> f32 {
    const A: f32 = 0.43157974;
    const B: f32 = 0.67848403;
    const C: f32 = 0.08595542;
    let x2 = x * x;
    let y2 = y * y;
    if x2 + y2 < 1e-18 {
        return 0.0;
    }
    let half_pi = std::f32::consts::FRAC_PI_2;
    let offset = if y < 0.0 { -half_pi } else { half_pi };
    if x2 < y2 {
        let den = (y2 + B * x2) * (y2 + C * x2);
        -x * y * (y2 + A * x2) / den + offset
    } else {
        let den = (x2 + B * y2) * (x2 + C * y2);
        x * y * (x2 + A * y2) / den + offset - if x * y < 0.0 { -half_pi } else { half_pi }
    }
}

fn exp_rotation1(x: &mut [f32], stride: usize, c: f32, s: f32) {
    let forward = x.len() - stride;
    let backward = x.len().saturating_sub(2 * stride);
    for i in (0..forward).chain((0..backward).rev()) {
        let (x1, x2) = (x[i], x[i + stride]);
        x[i + stride] = c * x2 + s * x1;
        x[i] = c * x1 + (-s) * x2;
    }
}

fn exp_rotation(x: &mut [f32], inverse: bool, blocks: usize, k: usize, spread: usize) {
    let n = x.len();
    if 2 * k >= n || spread == 0 {
        return;
    }
    let factor = [15, 10, 5][spread - 1];
    let gain = n as f32 / (n + factor * k) as f32;
    let theta = 0.5 * (gain * gain);
    let cos_norm = |x| f64::from(std::f32::consts::FRAC_PI_2 * x).cos() as f32;
    let (c, s) = (cos_norm(theta), cos_norm(1.0 - theta));
    let mut stride2 = 0;
    if n >= 8 * blocks {
        stride2 = 1;
        while (stride2 * stride2 + stride2) * blocks + blocks / 4 < n {
            stride2 += 1;
        }
    }
    for block in x.chunks_exact_mut(n / blocks) {
        if inverse {
            if stride2 != 0 {
                exp_rotation1(block, stride2, s, c);
            }
            exp_rotation1(block, 1, c, s);
        } else {
            exp_rotation1(block, 1, c, -s);
            if stride2 != 0 {
                exp_rotation1(block, stride2, s, -c);
            }
        }
    }
}

fn normalise_residual(iy: &[i32], x: &mut [f32], yy: f32, gain: f32) {
    let g = (1.0 / celt_sqrt(yy)) * gain;
    for (dst, &pulse) in x.iter_mut().zip(iy) {
        *dst = g * pulse as f32;
    }
}

fn extract_collapse_mask(iy: &[i32], blocks: usize) -> u32 {
    if blocks == 1 {
        return 1;
    }
    let mut mask = 0;
    for (i, block) in iy.chunks_exact(iy.len() / blocks).enumerate() {
        mask |= u32::from(block.iter().any(|&p| p != 0)) << i;
    }
    mask
}

fn op_pvq_search(x: &mut [f32], iy: &mut [i32], k: usize) -> f32 {
    let n = x.len();
    let mut negative = [false; MAX_BAND_SIZE];
    let mut y = [0.0; MAX_BAND_SIZE];
    for j in 0..n {
        negative[j] = x[j] < 0.0;
        x[j] = x[j].abs();
        iy[j] = 0;
    }
    let mut pulses_left = k;
    let (mut xy, mut yy) = (0.0, 0.0);
    if k > n / 2 {
        let mut sum = x.iter().fold(0.0, |s, v| s + v);
        if !(sum > EPSILON && sum < 64.0) {
            x.fill(0.0);
            x[0] = 1.0;
            sum = 1.0;
        }
        let rcp = (k as f32 + 0.8) * (1.0 / sum);
        for j in 0..n {
            iy[j] = (rcp * x[j]).floor() as i32;
            y[j] = iy[j] as f32;
            yy += y[j] * y[j];
            xy += x[j] * y[j];
            y[j] *= 2.0;
            pulses_left -= iy[j] as usize;
        }
    }
    if pulses_left > n + 3 {
        let tmp = pulses_left as f32;
        yy += tmp * tmp;
        yy += tmp * y[0];
        iy[0] += pulses_left as i32;
        pulses_left = 0;
    }
    for _ in 0..pulses_left {
        yy += 1.0;
        let mut best = 0;
        let mut best_den = yy + y[0];
        let rxy = xy + x[0];
        let mut best_num = rxy * rxy;
        for j in 1..n {
            let rxy = xy + x[j];
            let num = rxy * rxy;
            let den = yy + y[j];
            if best_den * num > den * best_num {
                best = j;
                best_den = den;
                best_num = num;
            }
        }
        xy += x[best];
        yy += y[best];
        y[best] += 2.0;
        iy[best] += 1;
    }
    for j in 0..n {
        if negative[j] {
            iy[j] = -iy[j];
        }
    }
    yy
}

pub(crate) fn alg_quant(
    x: &mut [f32],
    k: usize,
    spread: usize,
    blocks: usize,
    enc: &mut RangeEncoder<'_>,
    gain: f32,
    resynth: bool,
) -> u32 {
    let mut work = [0; MAX_BAND_SIZE];
    let iy = &mut work[..x.len()];
    exp_rotation(x, false, blocks, k, spread);
    let yy = op_pvq_search(x, iy, k);
    encode_pulses(iy, k, enc);
    if resynth {
        normalise_residual(iy, x, yy, gain);
        exp_rotation(x, true, blocks, k, spread);
    }
    extract_collapse_mask(iy, blocks)
}

pub(crate) fn alg_unquant(
    x: &mut [f32],
    k: usize,
    spread: usize,
    blocks: usize,
    dec: &mut RangeDecoder<'_>,
    gain: f32,
) -> u32 {
    let mut work = [0; MAX_BAND_SIZE];
    let iy = &mut work[..x.len()];
    let yy = decode_pulses(iy, k, dec);
    normalise_residual(iy, x, yy, gain);
    exp_rotation(x, true, blocks, k, spread);
    extract_collapse_mask(iy, blocks)
}

pub(crate) fn renormalise_vector(x: &mut [f32], gain: f32) {
    let g = (1.0 / celt_sqrt(EPSILON + celt_inner_prod(x, x))) * gain;
    for v in x {
        *v *= g;
    }
}

pub(crate) fn stereo_itheta(x: &[f32], y: &[f32], stereo: bool) -> i32 {
    let (mut mid, mut side) = (EPSILON, EPSILON);
    if stereo {
        for (&a, &b) in x.iter().zip(y) {
            let (m, s) = (a + b, a - b);
            mid += m * m;
            side += s * s;
        }
    } else {
        mid += celt_inner_prod(x, x);
        side += celt_inner_prod(y, y);
    }
    (0.5 + 16384.0 * 0.63662 * fast_atan2f(celt_sqrt(side), celt_sqrt(mid))).floor() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pvq_shapes_round_trip() {
        let x = [1.0, 0.0];
        assert_eq!(
            stereo_itheta(&x, &x, true),
            0,
            "identical stereo is all mid"
        );
        assert_eq!(
            stereo_itheta(&x, &[-1.0, 0.0], true),
            16384,
            "opposite stereo is all side"
        );
        assert_eq!(
            stereo_itheta(&x, &x, false),
            8192,
            "equal partition energies"
        );
        let mut seed = 0x9205ae77u32;
        let mut uniform = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (f64::from(seed) + 0.5) / 4294967296.0
        };
        for (n, k, blocks) in [
            (2, 1, 1),
            (4, 1, 1),
            (4, 16, 2),
            (8, 6, 4),
            (16, 9, 1),
            (24, 3, 4),
            (48, 5, 4),
            (88, 2, 8),
            (176, 1, 8),
        ] {
            for spread in 0..=3 {
                for gaussian in [false, true] {
                    let mut original: Vec<f32> = (0..n)
                        .map(|_| {
                            if gaussian {
                                ((-2.0 * uniform().ln()).sqrt()
                                    * (std::f64::consts::TAU * uniform()).cos())
                                    as f32
                            } else {
                                (2.0 * uniform() - 1.0) as f32
                            }
                        })
                        .collect();
                    renormalise_vector(&mut original, 1.0);
                    let mut x = original.clone();
                    let mut bytes = [0; 16];
                    let mut enc = RangeEncoder::new(&mut bytes);
                    let gain = 0.75;
                    let cm = alg_quant(&mut x, k, spread, blocks, &mut enc, gain, true);
                    let range = enc.rng();
                    enc.done();
                    assert!(!enc.error());
                    let mut dec = RangeDecoder::new(&bytes);
                    let mut y = vec![0.0; n];
                    assert_eq!(alg_unquant(&mut y, k, spread, blocks, &mut dec, gain), cm);
                    assert_eq!(range, dec.rng());
                    for (&a, &b) in x.iter().zip(&y) {
                        assert_eq!(a.to_bits(), b.to_bits(), "PVQ resynthesis");
                    }
                    let norm = celt_sqrt(celt_inner_prod(&y, &y));
                    assert!((norm - gain).abs() < 1e-5, "PVQ gain");
                    let corr = celt_inner_prod(&original, &y)
                        / (norm * celt_sqrt(celt_inner_prod(&original, &original)));
                    let bound = 0.85 * ((2 * k) as f32 / (2 * k + n) as f32).sqrt();
                    assert!(corr>=bound,"N={n} K={k} blocks={blocks} spread={spread} gaussian={gaussian}: {corr} < {bound}");
                }
            }
        }
    }
}
