/* Copyright (c) 2007-2008 CSIRO
   Copyright (c) 2007-2009 Xiph.Org Foundation
   Copyright (c) 2008-2009 Gregory Maxwell
   Written by Jean-Marc Valin and Gregory Maxwell */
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
// Ported to Rust from libopus 1.5.2 celt/bands.c, mathops.h, pitch.h.

use super::mode::{Mode48, NB_BANDS, OVERLAP, QTHETA_OFFSET, QTHETA_OFFSET_TWOPHASE};
use super::rate::{bits2pulses, get_pulses, pulses2bits};
use super::tables::E_MEANS;
use super::vq::{
    alg_quant, alg_unquant, celt_inner_prod, celt_sqrt, renormalise_vector, stereo_itheta, EPSILON,
    MAX_BAND_SIZE,
};
use crate::{range::Coder, MAX_FRAME};
use std::ops::Range;

pub(crate) fn hysteresis_decision(
    value: f32,
    thresholds: &[f32],
    hysteresis: &[f32],
    prev: usize,
) -> usize {
    let i = thresholds
        .iter()
        .position(|&t| value < t)
        .unwrap_or(thresholds.len());
    if (i > prev && value < thresholds[prev] + hysteresis[prev])
        || (i < prev && value > thresholds[prev - 1] - hysteresis[prev - 1])
    {
        prev
    } else {
        i
    }
}

pub(crate) fn celt_lcg_rand(seed: u32) -> u32 {
    seed.wrapping_mul(1664525).wrapping_add(1013904223)
}

fn frac_mul16(a: i32, b: i32) -> i32 {
    (16384 + i32::from(a as i16) * i32::from(b as i16)) >> 15
}

pub(crate) fn bitexact_cos(x: i32) -> i32 {
    let x2 = (4096 + x * x) >> 13;
    1 + (32767 - x2) + frac_mul16(x2, -7651 + frac_mul16(x2, 8277 + frac_mul16(-626, x2)))
}

pub(crate) fn bitexact_log2tan(mut isin: i32, mut icos: i32) -> i32 {
    let ls = (32 - isin.leading_zeros()) as i32;
    let lc = (32 - icos.leading_zeros()) as i32;
    isin <<= 15 - ls;
    icos <<= 15 - lc;
    (ls - lc) * 2048 + frac_mul16(isin, frac_mul16(isin, -2597) + 7932)
        - frac_mul16(icos, frac_mul16(icos, -2597) + 7932)
}

fn band_range(m: &Mode48, band: usize, scale: usize) -> Range<usize> {
    m.bands[band] as usize * scale..m.bands[band + 1] as usize * scale
}

fn celt_exp2(x: f32) -> f32 {
    (std::f64::consts::LN_2 * f64::from(x)).exp() as f32
}

pub(crate) fn compute_band_energies(
    m: &Mode48,
    x: &[f32],
    energies: &mut [f32],
    end: usize,
    channels: usize,
    lm: usize,
) {
    let scale = 1 << lm;
    for c in 0..channels {
        let channel = &x[c * OVERLAP * scale..];
        for i in 0..end {
            let band = &channel[band_range(m, i, scale)];
            energies[c * NB_BANDS + i] = celt_sqrt(1e-27 + celt_inner_prod(band, band));
        }
    }
}

pub(crate) fn normalise_bands(
    m: &Mode48,
    freq: &[f32],
    x: &mut [f32],
    energies: &[f32],
    end: usize,
    channels: usize,
    scale: usize,
) {
    for c in 0..channels {
        let base = c * OVERLAP * scale;
        for i in 0..end {
            let gain = 1.0 / (1e-27 + energies[c * NB_BANDS + i]);
            for j in band_range(m, i, scale) {
                x[base + j] = freq[base + j] * gain;
            }
        }
    }
}

pub(crate) fn denormalise_bands(
    m: &Mode48,
    x: &[f32],
    freq: &mut [f32],
    log_e: &[f32],
    bands: Range<usize>,
    scale: usize,
    silence: bool,
) {
    let freq = &mut freq[..OVERLAP * scale];
    if silence {
        freq.fill(0.0);
        return;
    }
    freq[..m.bands[bands.start] as usize * scale].fill(0.0);
    freq[m.bands[bands.end] as usize * scale..].fill(0.0);
    for i in bands {
        let gain = celt_exp2((log_e[i] + E_MEANS[i]).min(32.0));
        for j in band_range(m, i, scale) {
            freq[j] = x[j] * gain;
        }
    }
}

pub(crate) fn anti_collapse(
    m: &Mode48,
    x: &mut [f32],
    masks: &[u8],
    lm: usize,
    channels: usize,
    size: usize,
    bands: Range<usize>,
    log_e: &[f32],
    prev1: &[f32],
    prev2: &[f32],
    pulses: &[i32],
    mut seed: u32,
) {
    let scale = 1 << lm;
    for i in bands {
        let width = m.width(i);
        let depth = ((1 + pulses[i]) / width) >> lm;
        let threshold = 0.5 * celt_exp2(-0.125 * depth as f32);
        let inv_sqrt = 1.0 / celt_sqrt((width << lm) as f32);
        for c in 0..channels {
            let idx = c * NB_BANDS + i;
            let (mut p1, mut p2) = (prev1[idx], prev2[idx]);
            if channels == 1 {
                p1 = p1.max(prev1[NB_BANDS + i]);
                p2 = p2.max(prev2[NB_BANDS + i]);
            }
            let diff = (log_e[idx] - p1.min(p2)).max(0.0);
            let mut r = 2.0 * celt_exp2(-diff);
            if lm == 3 {
                r *= std::f32::consts::SQRT_2;
            }
            r = r.min(threshold) * inv_sqrt;
            let band = &mut x[c * size..][band_range(m, i, scale)];
            let mut changed = false;
            for k in 0..scale {
                if masks[i * channels + c] & (1 << k) == 0 {
                    for j in 0..width as usize {
                        seed = celt_lcg_rand(seed);
                        band[(j << lm) + k] = if seed & 0x8000 != 0 { r } else { -r };
                    }
                    changed = true;
                }
            }
            if changed {
                renormalise_vector(band, 1.0);
            }
        }
    }
}

fn intensity_stereo(x: &mut [f32], y: &[f32], left: f32, right: f32) {
    let norm = EPSILON + celt_sqrt(EPSILON + left * left + right * right);
    let (a1, a2) = (left / norm, right / norm);
    for (l, &r) in x.iter_mut().zip(y) {
        *l = a1 * *l + a2 * r;
    }
}

fn stereo_split(x: &mut [f32], y: &mut [f32]) {
    for (a, b) in x.iter_mut().zip(y) {
        let l = std::f32::consts::FRAC_1_SQRT_2 * *a;
        let r = std::f32::consts::FRAC_1_SQRT_2 * *b;
        *a = l + r;
        *b = r - l;
    }
}

fn stereo_merge(x: &mut [f32], y: &mut [f32], mid: f32) {
    let (mut xp, mut side) = (0.0, 0.0);
    for (&r, &l) in y.iter().zip(x.iter()) {
        xp += r * l;
        side += r * r;
    }
    xp *= mid;
    let el = mid * mid + side - 2.0 * xp;
    let er = mid * mid + side + 2.0 * xp;
    if er < 6e-4 || el < 6e-4 {
        y.copy_from_slice(x);
        return;
    }
    let (lgain, rgain) = (1.0 / celt_sqrt(el), 1.0 / celt_sqrt(er));
    for (a, b) in x.iter_mut().zip(y) {
        let (l, r) = (mid * *a, *b);
        *a = lgain * (l - r);
        *b = rgain * (l + r);
    }
}

pub(crate) fn spreading_decision(
    m: &Mode48,
    x: &[f32],
    average: &mut i32,
    last: i32,
    hf_average: &mut i32,
    tapset: &mut i32,
    update_hf: bool,
    end: usize,
    channels: usize,
    scale: usize,
    weight: &[i32],
) -> usize {
    if scale * m.width(end - 1) as usize <= 8 {
        return 0;
    }
    let (mut sum, mut nb_bands, mut hf_sum) = (0, 0, 0);
    for c in 0..channels {
        for i in 0..end {
            let band = &x[c * scale * OVERLAP..][band_range(m, i, scale)];
            let n = band.len() as i32;
            if n <= 8 {
                continue;
            }
            let mut count = [0; 3];
            for &v in band {
                let x2n = v * v * n as f32;
                count[0] += i32::from(x2n < 0.25);
                count[1] += i32::from(x2n < 0.0625);
                count[2] += i32::from(x2n < 0.015625);
            }
            if i > NB_BANDS - 4 {
                hf_sum += 32 * (count[0] + count[1]) / n;
            }
            let tmp = count.iter().filter(|&&v| 2 * v >= n).count() as i32;
            sum += tmp * weight[i];
            nb_bands += weight[i];
        }
    }
    if update_hf {
        if hf_sum != 0 {
            hf_sum /= (channels * (4 + end - NB_BANDS)) as i32;
        }
        *hf_average = (*hf_average + hf_sum) >> 1;
        hf_sum = *hf_average
            + match *tapset {
                2 => 4,
                0 => -4,
                _ => 0,
            };
        *tapset = if hf_sum > 22 {
            2
        } else if hf_sum > 18 {
            1
        } else {
            0
        };
    }
    sum = (sum << 8) / nb_bands;
    *average = (sum + *average) >> 1;
    sum = (3 * *average + (((3 - last) << 7) + 64) + 2) >> 2;
    if sum < 80 {
        3
    } else if sum < 256 {
        2
    } else if sum < 384 {
        1
    } else {
        0
    }
}

const ORDERY: [usize; 30] = [
    1, 0, 3, 0, 2, 1, 7, 0, 4, 3, 6, 1, 5, 2, 15, 0, 8, 7, 12, 3, 11, 4, 14, 1, 9, 6, 13, 2, 10, 5,
];

fn reorder_hadamard(x: &mut [f32], stride: usize, hadamard: bool, interleave: bool) {
    let n0 = x.len() / stride;
    let mut tmp = [0.0; MAX_BAND_SIZE];
    for i in 0..stride {
        let order = if hadamard { ORDERY[stride - 2 + i] } else { i };
        for j in 0..n0 {
            let (block, bin) = (order * n0 + j, j * stride + i);
            if interleave {
                tmp[bin] = x[block];
            } else {
                tmp[block] = x[bin];
            }
        }
    }
    x.copy_from_slice(&tmp[..x.len()]);
}

pub(crate) fn haar1(x: &mut [f32], n0: usize, stride: usize) {
    for i in 0..stride {
        for j in 0..n0 / 2 {
            let a = stride * 2 * j + i;
            let b = a + stride;
            let t1 = std::f32::consts::FRAC_1_SQRT_2 * x[a];
            let t2 = std::f32::consts::FRAC_1_SQRT_2 * x[b];
            x[a] = t1 + t2;
            x[b] = t1 - t2;
        }
    }
}

fn compute_qn(n: usize, b: i32, offset: i32, pulse_cap: i32, stereo: bool) -> i32 {
    const EXP2: [i32; 8] = [16384, 17866, 19483, 21247, 23170, 25267, 27554, 30048];
    let n2 = 2 * n as i32 - 1 - i32::from(stereo && n == 2);
    let qb = ((b + n2 * offset) / n2).min(b - pulse_cap - 32).min(64);
    if qb < 4 {
        1
    } else {
        let qn = EXP2[(qb & 7) as usize] >> (14 - (qb >> 3));
        ((qn + 1) >> 1) << 1
    }
}

struct BandCtx<'a, 'ec, 'buf> {
    m: &'a Mode48,
    coder: Coder<'ec, 'buf>,
    resynth: bool,
    band: usize,
    intensity: usize,
    spread: usize,
    tf_change: i32,
    remaining: i32,
    energies: &'a [f32],
    seed: u32,
    disable_inv: bool,
    avoid_split_noise: bool,
}

struct Split {
    inv: bool,
    mid: f32,
    side: f32,
    delta: i32,
    theta: i32,
    qalloc: i32,
}

// The same interval is used for ec_encode and ec_dec_update. Only the decoder
// has to locate the symbol in the CDF first.
fn code_theta(
    coder: &mut Coder<'_, '_>,
    mut theta: i32,
    qn: i32,
    stereo: bool,
    n: usize,
    blocks: usize,
) -> i32 {
    let half = qn / 2;
    // Stereo weights the mid half three-to-one. A time split is uniform,
    // and the remaining frequency splits use a triangular distribution.
    let (lo, width, total) = if stereo && n > 2 {
        let cutoff = 3 * (half + 1);
        let total = cutoff + half;
        if let Coder::Dec(dec) = coder {
            let fs = dec.decode(total as u32) as i32;
            theta = if fs < cutoff {
                fs / 3
            } else {
                half + 1 + fs - cutoff
            };
        }
        if theta <= half {
            (3 * theta, 3, total)
        } else {
            (theta - 1 - half + cutoff, 1, total)
        }
    } else if blocks > 1 || stereo {
        return coder.uint(theta as u32, (qn + 1) as u32) as i32;
    } else {
        let total = (half + 1) * (half + 1);
        if let Coder::Dec(dec) = coder {
            let fm = dec.decode(total as u32) as i32;
            theta = if fm < half * (half + 1) / 2 {
                (((8 * fm + 1) as u32).isqrt() as i32 - 1) >> 1
            } else {
                (2 * (qn + 1) - ((8 * (total - fm - 1) + 1) as u32).isqrt() as i32) >> 1
            };
        }
        if theta <= half {
            (theta * (theta + 1) / 2, theta + 1, total)
        } else {
            let width = qn + 1 - theta;
            (total - width * (width + 1) / 2, width, total)
        }
    };
    match coder {
        Coder::Enc(enc) => enc.encode(lo as u32, (lo + width) as u32, total as u32),
        Coder::Dec(dec) => dec.update(lo as u32, (lo + width) as u32, total as u32),
    }
    theta
}

fn compute_theta(
    ctx: &mut BandCtx<'_, '_, '_>,
    x: &mut [f32],
    y: &mut [f32],
    b: &mut i32,
    blocks: usize,
    orig_blocks: usize,
    lm: i32,
    stereo: bool,
    fill: &mut u32,
) -> Split {
    let n = x.len();
    let i = ctx.band;
    let pulse_cap = i32::from(ctx.m.log_n[i]) + lm * 8;
    let offset = (pulse_cap >> 1)
        - if stereo && n == 2 {
            QTHETA_OFFSET_TWOPHASE
        } else {
            QTHETA_OFFSET
        };
    let qn = if stereo && i >= ctx.intensity {
        1
    } else {
        compute_qn(n, *b, offset, pulse_cap, stereo)
    };
    let encode = ctx.coder.encoding();
    let mut theta = if encode {
        stereo_itheta(x, y, stereo)
    } else {
        0
    };
    let tell = ctx.coder.tell_frac() as i32;
    let mut inv = false;
    if qn != 1 {
        if encode {
            theta = (theta * qn + 8192) >> 14;
            if !stereo && ctx.avoid_split_noise && theta > 0 && theta < qn {
                let angle = theta * 16384 / qn;
                let delta = frac_mul16(
                    (n as i32 - 1) << 7,
                    bitexact_log2tan(bitexact_cos(16384 - angle), bitexact_cos(angle)),
                );
                if delta > *b {
                    theta = qn;
                } else if delta < -*b {
                    theta = 0;
                }
            }
        }
        theta = code_theta(&mut ctx.coder, theta, qn, stereo, n, orig_blocks) * 16384 / qn;
        if encode && stereo {
            if theta == 0 {
                intensity_stereo(x, y, ctx.energies[i], ctx.energies[NB_BANDS + i]);
            } else {
                stereo_split(x, y);
            }
        }
    } else if stereo {
        if encode {
            inv = theta > 8192 && !ctx.disable_inv;
            if inv {
                for v in &mut *y {
                    *v = -*v;
                }
            }
            intensity_stereo(x, y, ctx.energies[i], ctx.energies[NB_BANDS + i]);
        }
        inv = *b > 16 && ctx.remaining > 16 && ctx.coder.bit_logp(inv, 2);
        if ctx.disable_inv {
            inv = false;
        }
        theta = 0;
    }
    let qalloc = ctx.coder.tell_frac() as i32 - tell;
    *b -= qalloc;
    let mask = (1 << blocks) - 1;
    let (mid, side, delta) = match theta {
        0 => {
            *fill &= mask;
            (32767, 0, -16384)
        }
        16384 => {
            *fill &= mask << blocks;
            (0, 32767, 16384)
        }
        _ => {
            let (mid, side) = (bitexact_cos(theta), bitexact_cos(16384 - theta));
            (
                mid,
                side,
                frac_mul16((n as i32 - 1) << 7, bitexact_log2tan(side, mid)),
            )
        }
    };
    Split {
        inv,
        mid: mid as f32 / 32768.0,
        side: side as f32 / 32768.0,
        delta,
        theta,
        qalloc,
    }
}

fn quant_band_n1(
    ctx: &mut BandCtx<'_, '_, '_>,
    x: &mut [f32],
    y: Option<&mut [f32]>,
    low_out: Option<&mut [f32]>,
) -> u32 {
    for channel in std::iter::once(&mut *x).chain(y) {
        let mut sign = false;
        if ctx.remaining >= 8 {
            sign = ctx.coder.raw_bit(channel[0] < 0.0);
            ctx.remaining -= 8;
        }
        if ctx.resynth {
            channel[0] = if sign { -1.0 } else { 1.0 };
        }
    }
    if let Some(out) = low_out {
        out[0] = x[0];
    }
    1
}

fn quant_partition(
    ctx: &mut BandCtx<'_, '_, '_>,
    x: &mut [f32],
    mut b: i32,
    blocks: usize,
    low: Option<&[f32]>,
    lm: i32,
    gain: f32,
    mut fill: u32,
) -> u32 {
    let n = x.len();
    let row = ctx.m.cache.index[(lm + 1) as usize * NB_BANDS + ctx.band] as usize;
    let cache = &ctx.m.cache.bits[row..];
    if lm != -1 && b > i32::from(cache[cache[0] as usize]) + 12 && n > 2 {
        let half = n / 2;
        let lm = lm - 1;
        let orig_blocks = blocks;
        if blocks == 1 {
            fill = (fill & 1) | (fill << 1);
        }
        let blocks = blocks.div_ceil(2);
        let (x, y) = x.split_at_mut(half);
        let split = compute_theta(ctx, x, y, &mut b, blocks, orig_blocks, lm, false, &mut fill);
        let mut delta = split.delta;
        if orig_blocks > 1 && split.theta & 0x3fff != 0 {
            if split.theta > 8192 {
                delta -= delta >> (4 - lm);
            } else {
                delta = 0.min(delta + (((half as i32) << 3) >> (5 - lm)));
            }
        }
        // Code the more expensive half first. It can lend all but three
        // of its unused bits to the other half.
        let mut mbits = ((b - delta) / 2).min(b).max(0);
        let mut sbits = b - mbits;
        ctx.remaining -= split.qalloc;
        let remaining = ctx.remaining;
        let low2 = low.map(|v| &v[half..]);
        let low1 = low.map(|v| &v[..half]);
        let (cm1, cm2);
        if mbits >= sbits {
            cm1 = quant_partition(ctx, x, mbits, blocks, low1, lm, gain * split.mid, fill);
            let rebalance = mbits - (remaining - ctx.remaining);
            if rebalance > 24 && split.theta != 0 {
                sbits += rebalance - 24;
            }
            cm2 = quant_partition(
                ctx,
                y,
                sbits,
                blocks,
                low2,
                lm,
                gain * split.side,
                fill >> blocks,
            );
        } else {
            cm2 = quant_partition(
                ctx,
                y,
                sbits,
                blocks,
                low2,
                lm,
                gain * split.side,
                fill >> blocks,
            );
            let rebalance = sbits - (remaining - ctx.remaining);
            if rebalance > 24 && split.theta != 16384 {
                mbits += rebalance - 24;
            }
            cm1 = quant_partition(ctx, x, mbits, blocks, low1, lm, gain * split.mid, fill);
        }
        return cm1 | (cm2 << (orig_blocks >> 1));
    }

    let mut q = bits2pulses(ctx.m, ctx.band, lm, b);
    let mut cost = pulses2bits(ctx.m, ctx.band, lm, q);
    ctx.remaining -= cost;
    while ctx.remaining < 0 && q > 0 {
        ctx.remaining += cost;
        q -= 1;
        cost = pulses2bits(ctx.m, ctx.band, lm, q);
        ctx.remaining -= cost;
    }
    if q != 0 {
        let k = get_pulses(q);
        return match &mut ctx.coder {
            Coder::Enc(enc) => alg_quant(x, k, ctx.spread, blocks, enc, gain, ctx.resynth),
            Coder::Dec(dec) => alg_unquant(x, k, ctx.spread, blocks, dec, gain),
        };
    }
    if !ctx.resynth {
        return 0;
    }
    let mask = (1 << blocks) - 1;
    fill &= mask;
    if fill == 0 {
        x.fill(0.0);
        return 0;
    }
    let cm = if let Some(source) = low {
        for (v, &fold) in x.iter_mut().zip(source) {
            ctx.seed = celt_lcg_rand(ctx.seed);
            let dither = if ctx.seed & 0x8000 != 0 {
                1.0 / 256.0
            } else {
                -1.0 / 256.0
            };
            *v = fold + dither;
        }
        fill
    } else {
        for v in &mut *x {
            ctx.seed = celt_lcg_rand(ctx.seed);
            *v = ((ctx.seed as i32) >> 20) as f32;
        }
        mask
    };
    renormalise_vector(x, gain);
    cm
}

fn quant_band(
    ctx: &mut BandCtx<'_, '_, '_>,
    x: &mut [f32],
    b: i32,
    mut blocks: usize,
    mut low: Option<&mut [f32]>,
    lm: i32,
    low_out: Option<&mut [f32]>,
    gain: f32,
    mut fill: u32,
) -> u32 {
    const INTERLEAVE: [u32; 16] = [0, 1, 1, 1, 2, 3, 3, 3, 2, 3, 3, 3, 2, 3, 3, 3];
    const DEINTERLEAVE: [u32; 16] = [
        0, 3, 12, 15, 48, 51, 60, 63, 192, 195, 204, 207, 240, 243, 252, 255,
    ];
    let n = x.len();
    if n == 1 {
        return quant_band_n1(ctx, x, None, low_out);
    }
    let long = blocks == 1;
    let mut per_block = n / blocks;
    let mut tf_change = ctx.tf_change;
    let recombine = tf_change.max(0);
    let encode = ctx.coder.encoding();
    for k in 0..recombine {
        if encode {
            haar1(x, n >> k, 1 << k);
        }
        if let Some(src) = low.as_deref_mut() {
            haar1(src, n >> k, 1 << k);
        }
        fill = INTERLEAVE[(fill & 15) as usize] | (INTERLEAVE[(fill >> 4) as usize] << 2);
    }
    blocks >>= recombine;
    per_block <<= recombine;
    let mut time_divide = 0;
    while per_block & 1 == 0 && tf_change < 0 {
        if encode {
            haar1(x, per_block, blocks);
        }
        if let Some(src) = low.as_deref_mut() {
            haar1(src, per_block, blocks);
        }
        fill |= fill << blocks;
        blocks <<= 1;
        per_block >>= 1;
        time_divide += 1;
        tf_change += 1;
    }
    if blocks > 1 {
        if encode {
            reorder_hadamard(x, blocks << recombine, long, false);
        }
        if let Some(src) = low.as_deref_mut() {
            reorder_hadamard(src, blocks << recombine, long, false);
        }
    }
    let mut cm = quant_partition(ctx, x, b, blocks, low.as_deref(), lm, gain, fill);
    if ctx.resynth {
        if blocks > 1 {
            reorder_hadamard(x, blocks << recombine, long, true);
        }
        for _ in 0..time_divide {
            blocks >>= 1;
            per_block <<= 1;
            cm |= cm >> blocks;
            haar1(x, per_block, blocks);
        }
        for k in 0..recombine {
            cm = DEINTERLEAVE[cm as usize];
            haar1(x, n >> k, 1 << k);
        }
        blocks <<= recombine;
        if let Some(out) = low_out {
            let g = celt_sqrt(n as f32);
            for (v, &sample) in out.iter_mut().zip(x.iter()) {
                *v = g * sample;
            }
        }
        cm &= (1 << blocks) - 1;
    }
    cm
}

fn quant_band_stereo(
    ctx: &mut BandCtx<'_, '_, '_>,
    x: &mut [f32],
    y: &mut [f32],
    mut b: i32,
    blocks: usize,
    low: Option<&mut [f32]>,
    lm: i32,
    low_out: Option<&mut [f32]>,
    mut fill: u32,
) -> u32 {
    let n = x.len();
    if n == 1 {
        return quant_band_n1(ctx, x, Some(y), low_out);
    }
    let orig_fill = fill;
    let split = compute_theta(ctx, x, y, &mut b, blocks, blocks, lm, true, &mut fill);
    let cm;
    if n == 2 {
        let sbits = if split.theta != 0 && split.theta != 16384 {
            8
        } else {
            0
        };
        ctx.remaining -= split.qalloc + sbits;
        let (main, ortho) = if split.theta > 8192 {
            (&mut *y, &mut *x)
        } else {
            (&mut *x, &mut *y)
        };
        let negative = sbits != 0
            && ctx
                .coder
                .raw_bit(main[0] * ortho[1] - main[1] * ortho[0] < 0.0);
        let sign = if negative { -1.0 } else { 1.0 };
        cm = quant_band(
            ctx,
            main,
            b - sbits,
            blocks,
            low,
            lm,
            low_out,
            1.0,
            orig_fill,
        );
        ortho[0] = -sign * main[1];
        ortho[1] = sign * main[0];
        if ctx.resynth {
            for j in 0..2 {
                let (mid, side) = (split.mid * x[j], split.side * y[j]);
                x[j] = mid - side;
                y[j] = mid + side;
            }
        }
    } else {
        let mut mbits = ((b - split.delta) / 2).min(b).max(0);
        let mut sbits = b - mbits;
        ctx.remaining -= split.qalloc;
        let remaining = ctx.remaining;
        let (cm1, cm2);
        if mbits >= sbits {
            cm1 = quant_band(ctx, x, mbits, blocks, low, lm, low_out, 1.0, fill);
            let rebalance = mbits - (remaining - ctx.remaining);
            if rebalance > 24 && split.theta != 0 {
                sbits += rebalance - 24;
            }
            cm2 = quant_band(
                ctx,
                y,
                sbits,
                blocks,
                None,
                lm,
                None,
                split.side,
                fill >> blocks,
            );
        } else {
            cm2 = quant_band(
                ctx,
                y,
                sbits,
                blocks,
                None,
                lm,
                None,
                split.side,
                fill >> blocks,
            );
            let rebalance = sbits - (remaining - ctx.remaining);
            if rebalance > 24 && split.theta != 16384 {
                mbits += rebalance - 24;
            }
            cm1 = quant_band(ctx, x, mbits, blocks, low, lm, low_out, 1.0, fill);
        }
        cm = cm1 | cm2;
        if ctx.resynth {
            stereo_merge(x, y, split.mid);
        }
    }
    if ctx.resynth && split.inv {
        for v in y {
            *v = -*v;
        }
    }
    cm
}

fn special_hybrid_folding(m: &Mode48, norm: &mut [f32], start: usize, scale: usize) {
    let first = band_range(m, start, scale);
    let n1 = first.len();
    let n2 = m.width(start + 1) as usize * scale;
    norm.copy_within(first.end - (n2 - n1)..first.end, first.end);
}

/// Return a private copy because the time/frequency transforms reorder the
/// folding source, and a hybrid band's source can overlap its destination.
fn fold_source<'a>(
    norm: &[f32],
    offset: Option<usize>,
    scratch: &'a mut [f32],
) -> Option<&'a mut [f32]> {
    let start = offset?;
    scratch.copy_from_slice(&norm[start..start + scratch.len()]);
    Some(scratch)
}

pub(crate) fn quant_all_bands(
    m: &Mode48,
    bands: Range<usize>,
    x: &mut [f32],
    mut y: Option<&mut [f32]>,
    masks: &mut [u8],
    energies: &[f32],
    pulses: &[i32],
    short_blocks: bool,
    spread: usize,
    mut dual_stereo: bool,
    intensity: usize,
    tf_res: &[i32],
    total_bits: i32,
    mut balance: i32,
    coder: Coder<'_, '_>,
    lm: usize,
    coded_bands: usize,
    seed: &mut u32,
    disable_inv: bool,
    resynth: bool,
) {
    let scale = 1 << lm;
    let blocks = if short_blocks { scale } else { 1 };
    let channels = 1 + usize::from(y.is_some());
    let mut ctx = BandCtx {
        m,
        coder,
        resynth,
        band: bands.start,
        intensity,
        spread,
        tf_change: 0,
        remaining: 0,
        energies,
        seed: *seed,
        disable_inv,
        avoid_split_noise: blocks > 1,
    };
    // Absolute bin indices keep channel history and the hybrid start offset
    // in the same coordinate system as the input spectra.
    let mut norm = [0.0; MAX_FRAME];
    let mut norm2 = [0.0; MAX_FRAME];
    let mut scratch = [0.0; MAX_BAND_SIZE];
    let mut lowband_offset = 0;
    let mut update_lowband = true;
    let start = bands.start;
    let end = bands.end;
    let first_bin = m.bands[start] as usize * scale;
    for i in bands {
        ctx.band = i;
        let bins = band_range(m, i, scale);
        let n = bins.len();
        let tell = ctx.coder.tell_frac() as i32;
        if i != start {
            balance -= tell;
        }
        ctx.remaining = total_bits - tell - 1;
        let b = if i < coded_bands {
            let curr_balance = balance / (coded_bands - i).min(3) as i32;
            (ctx.remaining + 1)
                .min(pulses[i] + curr_balance)
                .clamp(0, 16383)
        } else {
            0
        };
        if resynth
            && (bins.start >= first_bin + n || i == start + 1)
            && (update_lowband || lowband_offset == 0)
        {
            lowband_offset = i;
        }
        if i == start + 1 {
            special_hybrid_folding(m, &mut norm, start, scale);
            if dual_stereo {
                special_hybrid_folding(m, &mut norm2, start, scale);
            }
        }
        ctx.tf_change = tf_res[i];
        let (mut x_cm, mut y_cm) = ((1 << blocks) - 1, (1 << blocks) - 1);
        // Select the most recent usable source and OR the masks of every
        // preceding band that contributes coefficients to it.
        let mut effective = None;
        if lowband_offset != 0 && (spread != 3 || blocks > 1 || ctx.tf_change < 0) {
            let source = (m.bands[lowband_offset] as usize * scale)
                .saturating_sub(n)
                .max(first_bin);
            effective = Some(source);
            let mut fold_start = lowband_offset - 1;
            while m.bands[fold_start] as usize * scale > source {
                fold_start -= 1;
            }
            let mut fold_end = lowband_offset;
            while fold_end < i && (m.bands[fold_end] as usize * scale) < source + n {
                fold_end += 1;
            }
            x_cm = 0;
            y_cm = 0;
            for j in fold_start..fold_end {
                x_cm |= u32::from(masks[j * channels]);
                y_cm |= u32::from(masks[j * channels + channels - 1]);
            }
        }
        if dual_stereo && i == intensity {
            dual_stereo = false;
            if resynth {
                for j in first_bin..bins.start {
                    norm[j] = 0.5 * (norm[j] + norm2[j]);
                }
            }
        }
        let low = fold_source(&norm, effective, &mut scratch[..n]);
        let out = (i + 1 < end).then(|| &mut norm[bins.clone()]);
        let xb = &mut x[bins.clone()];
        if let Some(channel) = y.as_deref_mut() {
            let yb = &mut channel[bins.clone()];
            if dual_stereo {
                x_cm = quant_band(&mut ctx, xb, b / 2, blocks, low, lm as i32, out, 1.0, x_cm);
                let low2 = fold_source(&norm2, effective, &mut scratch[..n]);
                let out2 = (i + 1 < end).then(|| &mut norm2[bins]);
                y_cm = quant_band(
                    &mut ctx,
                    yb,
                    b / 2,
                    blocks,
                    low2,
                    lm as i32,
                    out2,
                    1.0,
                    y_cm,
                );
            } else {
                x_cm = quant_band_stereo(
                    &mut ctx,
                    xb,
                    yb,
                    b,
                    blocks,
                    low,
                    lm as i32,
                    out,
                    x_cm | y_cm,
                );
                y_cm = x_cm;
            }
        } else {
            x_cm = quant_band(
                &mut ctx,
                xb,
                b,
                blocks,
                low,
                lm as i32,
                out,
                1.0,
                x_cm | y_cm,
            );
            y_cm = x_cm;
        }
        masks[i * channels] = x_cm as u8;
        masks[i * channels + channels - 1] = y_cm as u8;
        balance += pulses[i] + tell;
        update_lowband = b > (n as i32) << 3;
        ctx.avoid_split_noise = false;
    }
    *seed = ctx.seed;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::celt::energy::{amp2_log2, quant_fine_energy, unquant_fine_energy};
    use crate::celt::rate::{clt_compute_allocation, init_caps};
    use crate::range::{RangeDecoder, RangeEncoder};

    struct Case {
        lm: usize,
        channels: usize,
        short: bool,
        spread: usize,
        dual: bool,
        intensity: usize,
        bytes: usize,
        frame: usize,
        start: usize,
    }

    impl Case {
        fn run(
            &self,
            shapes: &mut [f32],
            energies: &[f32],
            mut coder: Coder<'_, '_>,
            resynth: bool,
            seed: &mut u32,
        ) -> Vec<u8> {
            let m = Mode48::get();
            let bands = self.start..NB_BANDS;
            let reserve = if self.short && self.lm >= 2 { 8 } else { 0 };
            let total = self.bytes as i32 * 64 - reserve;
            let budget = total - coder.tell_frac() as i32 - 1;
            let cap = init_caps(m, self.lm, self.channels);
            let allocation = clt_compute_allocation(
                m,
                self.start,
                NB_BANDS,
                &[0; NB_BANDS],
                &cap,
                5,
                self.intensity,
                self.dual,
                budget,
                self.channels,
                self.lm,
                match &mut coder {
                    Coder::Enc(enc) => Coder::Enc(enc),
                    Coder::Dec(dec) => Coder::Dec(dec),
                },
                NB_BANDS,
                NB_BANDS - 1,
            );
            if self.bytes == 12 && self.start == 0 {
                assert_eq!(
                    allocation.pulses[NB_BANDS - 1],
                    0,
                    "folding case needs an uncoded upper band"
                );
            }
            let mut old = [0.0; 2 * NB_BANDS];
            match &mut coder {
                Coder::Enc(enc) => quant_fine_energy(
                    self.start,
                    NB_BANDS,
                    &mut old,
                    &mut [0.13; 2 * NB_BANDS],
                    &allocation.fine_quant,
                    enc,
                    self.channels,
                ),
                Coder::Dec(dec) => unquant_fine_energy(
                    self.start,
                    NB_BANDS,
                    &mut old,
                    &allocation.fine_quant,
                    dec,
                    self.channels,
                ),
            }
            let tf_res: [i32; NB_BANDS] = std::array::from_fn(|i| {
                if self.short {
                    if self.frame == 0 {
                        if i % 3 == 0 {
                            self.lm as i32
                        } else {
                            0
                        }
                    } else if i % 2 == 0 {
                        1
                    } else {
                        -1
                    }
                } else if i % 3 == 0 {
                    -(self.lm as i32)
                } else {
                    0
                }
            });
            let size = OVERLAP << self.lm;
            let (x, rest) = shapes.split_at_mut(size);
            let mut masks = vec![0; NB_BANDS * self.channels];
            quant_all_bands(
                m,
                bands,
                x,
                (self.channels == 2).then_some(rest),
                &mut masks,
                energies,
                &allocation.pulses,
                self.short,
                self.spread,
                allocation.dual_stereo,
                allocation.intensity,
                &tf_res,
                total,
                allocation.balance,
                coder,
                self.lm,
                allocation.coded_bands,
                seed,
                false,
                resynth,
            );
            masks
        }

        fn round_trip(&self, random: &mut u32) {
            let m = Mode48::get();
            let size = OVERLAP << self.lm;
            let freq: Vec<_> = (0..size * self.channels)
                .map(|_| {
                    *random = celt_lcg_rand(*random);
                    (*random as i32 as f32) / 2147483648.0
                })
                .collect();
            let mut energy = [0.0; 2 * NB_BANDS];
            compute_band_energies(m, &freq, &mut energy, NB_BANDS, self.channels, self.lm);
            let mut original = vec![0.0; freq.len()];
            normalise_bands(
                m,
                &freq,
                &mut original,
                &energy,
                NB_BANDS,
                self.channels,
                1 << self.lm,
            );
            let mut bytes_off = vec![0; self.bytes];
            let mut bytes_on = bytes_off.clone();
            let seed = *random;
            let (mut seed_off, mut seed_on, mut seed_dec) = (seed, seed, seed);
            let mut enc = RangeEncoder::new(&mut bytes_off);
            self.run(
                &mut original.clone(),
                &energy,
                Coder::Enc(&mut enc),
                false,
                &mut seed_off,
            );
            let range = enc.rng();
            enc.done();
            assert!(!enc.error());
            assert_eq!(
                seed_off, seed,
                "encoding without resynthesis advanced the noise seed"
            );

            let mut on = original;
            let mut enc = RangeEncoder::new(&mut bytes_on);
            let masks = self.run(&mut on, &energy, Coder::Enc(&mut enc), true, &mut seed_on);
            assert_eq!(range, enc.rng(), "resynthesis changed the final range");
            enc.done();
            assert!(!enc.error());
            assert_eq!(bytes_on, bytes_off, "resynthesis changed the packet");
            if self.bytes == 12 {
                assert_ne!(
                    seed, seed_on,
                    "the folding case must advance the noise seed"
                );
            }

            let mut dec = RangeDecoder::new(&bytes_on);
            let mut decoded = vec![0.0; freq.len()];
            let decoded_masks =
                self.run(&mut decoded, &[], Coder::Dec(&mut dec), true, &mut seed_dec);
            assert_eq!(range, dec.rng(), "decoder final range");
            assert_eq!(seed_on, seed_dec, "decoder noise seed");
            assert_eq!(masks, decoded_masks, "decoder collapse masks");
            for c in 0..self.channels {
                for j in (m.bands[self.start] as usize) << self.lm
                    ..(m.bands[NB_BANDS] as usize) << self.lm
                {
                    let i = c * size + j;
                    assert_eq!(
                        on[i].to_bits(),
                        decoded[i].to_bits(),
                        "LM={} band coefficient {j}, channel {c}",
                        self.lm
                    );
                }
            }
        }
    }

    #[test]
    fn the_stereo_split_follows_the_reference() {
        use std::f32::consts::FRAC_1_SQRT_2;

        const BAND: usize = 17; // LM=0, bins 40..48, logN=24.
        const BUDGET: i32 = 481; // All budgets below are in eighths of a bit.
        const ENERGIES: [f32; 2 * NB_BANDS] = {
            let mut energies = [7.0; 2 * NB_BANDS];
            energies[NB_BANDS + BAND] = 24.0;
            energies
        };
        fn context<'ec, 'buf>(enc: &'ec mut RangeEncoder<'buf>) -> BandCtx<'static, 'ec, 'buf> {
            BandCtx {
                m: Mode48::get(),
                coder: Coder::Enc(enc),
                resynth: false,
                band: BAND,
                intensity: NB_BANDS,
                spread: 0,
                tf_change: 0,
                remaining: 16 * 64 - 8 - 1,
                energies: &ENERGIES,
                seed: 0,
                disable_inv: false,
                avoid_split_noise: false,
            }
        }

        // bands.c:658-667,729-731: offset=24/2-4=8, qb=(481+15*8)/15=40, qn=32.
        // The step PDF totals 3*17+16=67 (777-786). A fresh coder pays 36 for width 3
        // or 49 for width 1 (entenc.c:128-136, entcode.c:69-83, bands.c:874-875).
        let x = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        for (name, right, raw, theta, interval, qalloc, delta, (mbits, sbits)) in [
            // vq.c:417-438: X-Y=0. Index 0 codes [0,3); delta=-16384 clamps
            // all 481-36 to mid (bands.c:749,782-786,839,882,1335-1336).
            ("all mid", [1.0, 0.0], 0, 0, (0, 3), 36, -16384, (445, 0)),
            // Unit Y, |X-Y|/|X+Y|=1/48: raw=217 (vq.c:417-438).
            // 217*32+8192=15136 < 16384, so the same endpoint applies (bands.c:749).
            ("near mid", [2303.0/2305.0, 96.0/2305.0], 217, 0, (0, 3), 36, -16384, (445, 0)),
            // X+Y=0: raw=16384, index 32 codes [66,67); delta=16384 clamps
            // all 481-49 to side (vq.c:417-438, bands.c:749,782-786,839,888,1335-1336).
            ("all side", [-1.0, 0.0], 16384, 16384, (66, 67), 49, 16384, (0, 432)),
            // Ratio 2/3 gives raw=6133, index 12, theta=6144 (vq.c:417-438, bands.c:749,839).
            // cos(6144)=27246, cos(10240)=18205, log2tan=-1195 (bands.c:68-90).
            // (16384+896*(-1195))>>15=-33; (445+33)/2=239, leaving 206 (894,1335-1336).
            ("interior", [5.0/13.0, 12.0/13.0], 6133, 6144, (36, 39), 36, -33, (239, 206)),
        ] {
            let mut y = [0.0; 8];
            y[..2].copy_from_slice(&right);
            assert_eq!(stereo_itheta(&x, &y, true), raw, "{name} raw stereo theta");
            let mut probe_bytes = [0; 16];
            let mut probe = RangeEncoder::new(&mut probe_bytes);
            let mut left = BUDGET;
            let mut fill = 1;
            let split = compute_theta(
                &mut context(&mut probe), &mut x.clone(), &mut y.clone(), &mut left,
                1, 1, 0, true, &mut fill,
            );
            assert_eq!(split.theta, theta, "{name} quantised theta");
            assert_eq!(split.qalloc, qalloc, "{name} theta symbol cost");
            assert_eq!(split.delta, delta, "{name} allocation delta");
            let mid = ((left - split.delta) / 2).clamp(0, left); // bands.c:1335-1336
            assert_eq!((mid, left - mid), (mbits, sbits), "{name} mid/side budgets");

            let mut bytes = [0; 16];
            let mut enc = RangeEncoder::new(&mut bytes);
            quant_band_stereo(
                &mut context(&mut enc), &mut x.clone(), &mut y.clone(), BUDGET, 1, None, 0, None, 1,
            );
            let tell = enc.tell_frac();
            enc.done();
            assert!(!enc.error(), "{name} stereo packet overflow");

            // Replay the literal allocation with mono calls so this checks the budgets
            // actually passed by quant_band_stereo, including the rebalance at 1346-1359.
            // At 239/206, moving one eighth-bit either way crosses a PVQ pulse threshold.
            let mut expected = [0; 16];
            let mut mono = RangeEncoder::new(&mut expected);
            mono.encode(interval.0, interval.1, 67);
            let mut ctx = context(&mut mono);
            ctx.remaining -= qalloc;
            if mbits > 0 {
                let mut mid: [f32; 8] = std::array::from_fn(|i| {
                    if theta == 0 {
                        // bands.c:398-408: sqrt(7²+24²)=25.
                        0.28 * x[i] + 0.96 * y[i]
                    } else {
                        FRAC_1_SQRT_2 * x[i] + FRAC_1_SQRT_2 * y[i]
                    }
                });
                quant_band(&mut ctx, &mut mid, mbits, 1, None, 0, None, 1.0, 1);
            }
            if sbits > 0 {
                // bands.c:419-422,1274-1275: signed side and its Q15 gain.
                let mut side: [f32; 8] =
                    std::array::from_fn(|i| FRAC_1_SQRT_2 * y[i] - FRAC_1_SQRT_2 * x[i]);
                let gain = if theta == 16384 { 32767.0 } else { 18205.0 } / 32768.0;
                let before = ctx.remaining;
                quant_band(&mut ctx, &mut side, sbits, 1, None, 0, None, gain, 0);
                if theta == 16384 {
                    // bands.c:1357-1359: only the angle prevents lending this surplus.
                    assert!(sbits - (before - ctx.remaining) > 24, "{name} rebalance surplus");
                }
            }
            assert_eq!(tell, mono.tell_frac(), "{name} tell_frac for {mbits} mid / {sbits} side");
            mono.done();
            assert!(!mono.error(), "{name} reference packet overflow");
            assert_eq!(bytes, expected, "{name} bytes for {mbits} mid / {sbits} side");
        }
    }

    #[test]
    fn the_band_quantiser_round_trips() {
        let mut random = 0x7920d143;
        for lm in 2..=3 {
            for channels in 1..=2 {
                for short in [false, true] {
                    for (budget, &bytes) in [12, 73, 320].iter().enumerate() {
                        for frame in 0..2 {
                            let case = Case {
                                lm,
                                channels,
                                short,
                                bytes,
                                frame,
                                start: 0,
                                spread: [0, 2, 3][(budget + frame + usize::from(short)) % 3],
                                dual: channels == 2 && (budget + frame) % 2 == 0,
                                intensity: if (budget + usize::from(short) + frame) % 2 == 0 {
                                    NB_BANDS
                                } else {
                                    12
                                },
                            };
                            for _ in 0..2 {
                                case.round_trip(&mut random);
                            }
                        }
                    }
                }
            }
        }
        // Smaller modes also reach the one-bin sign and two-bin stereo code.
        for lm in 0..=1 {
            Case {
                lm,
                channels: 2,
                short: false,
                bytes: 73,
                frame: 0,
                start: 0,
                spread: 2,
                dual: false,
                intensity: NB_BANDS,
            }
            .round_trip(&mut random);
        }
        Case {
            lm: 3,
            channels: 2,
            short: true,
            bytes: 73,
            frame: 1,
            start: 17,
            spread: 2,
            dual: true,
            intensity: 20,
        }
        .round_trip(&mut random);

        let m = Mode48::get();
        let mut x = vec![0.0; MAX_FRAME];
        for v in &mut x {
            random = celt_lcg_rand(random);
            *v = random as i32 as f32 / 2147483648.0;
        }
        let original = x.clone();
        let history = [0.0; 2 * NB_BANDS];
        anti_collapse(
            m,
            &mut x,
            &[0xff; NB_BANDS],
            3,
            1,
            MAX_FRAME,
            0..NB_BANDS,
            &history,
            &history,
            &history,
            &[0; NB_BANDS],
            random,
        );
        assert_eq!(x, original, "full masks preserve all shapes");

        let mut energies = [0.0; NB_BANDS];
        compute_band_energies(m, &original, &mut energies, NB_BANDS, 1, 3);
        let mut shapes = vec![0.0; MAX_FRAME];
        normalise_bands(m, &original, &mut shapes, &energies, NB_BANDS, 1, 8);
        let mut log_e = [0.0; NB_BANDS];
        amp2_log2(NB_BANDS, NB_BANDS, &energies, &mut log_e, 1);
        denormalise_bands(m, &shapes, &mut x, &log_e, 1..NB_BANDS, 8, false);
        let active = (8 * m.bands[1] as usize)..(8 * m.bands[NB_BANDS] as usize);
        for j in 0..MAX_FRAME {
            let expected = if active.contains(&j) {
                original[j]
            } else {
                0.0
            };
            assert!(
                (x[j] - expected).abs() < 1e-6,
                "energy reconstruction bin {j}"
            );
        }
        denormalise_bands(m, &shapes, &mut x, &log_e, 0..NB_BANDS, 8, true);
        assert!(x.iter().all(|&v| v == 0.0), "silence clears the spectrum");
        // Empty spectra have all magnitudes below each of the spread thresholds.
        let (mut average, mut hf, mut tapset) = (768, 32, 2);
        assert_eq!(
            spreading_decision(
                m,
                &x,
                &mut average,
                0,
                &mut hf,
                &mut tapset,
                true,
                NB_BANDS,
                1,
                8,
                &[1; NB_BANDS]
            ),
            0
        );
        assert_eq!((average, hf, tapset), (768, 40, 2));
        assert_eq!(hysteresis_decision(1.1, &[1.0], &[0.2], 0), 0);
        assert_eq!(hysteresis_decision(0.7, &[1.0], &[0.2], 1), 0);
    }
}
