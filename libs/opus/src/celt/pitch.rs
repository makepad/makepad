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
// Ported to Rust from libopus 1.5.2 celt/pitch.c, celt/pitch.h.

use super::comb::MIN_PERIOD;
use super::lpc::{celt_autocorr, celt_lpc};
use super::vq::{celt_inner_prod, celt_sqrt};

pub(super) const MAX_PERIOD: usize = 1024;

// At 48 kHz PLC searches 1328 samples at offsets below 620. The encoder
// searches at most 960 samples at offsets below 979.
const MAX_SEARCH_LEN: usize = 1328;
const MAX_SEARCH_PITCH: usize = 979;
const MAX_SEARCH_SPAN: usize = 1328 + 620;

#[inline]
fn accumulate_four(sample: f32, y: &[f32], sum: &mut [f32; 4]) {
    sum[0] += sample * y[0];
    sum[1] += sample * y[1];
    sum[2] += sample * y[2];
    sum[3] += sample * y[3];
}

// Four adjacent correlations. Index directly into the shared delay line
// where the C kernel rotates four registers.
pub(super) fn xcorr_kernel(x: &[f32], y: &[f32], sum: &mut [f32; 4]) {
    let mut i = 0;
    while i + 4 <= x.len() {
        accumulate_four(x[i], &y[i..], sum);
        accumulate_four(x[i + 1], &y[i + 1..], sum);
        accumulate_four(x[i + 2], &y[i + 2..], sum);
        accumulate_four(x[i + 3], &y[i + 3..], sum);
        i += 4;
    }
    for &sample in &x[i..] {
        accumulate_four(sample, &y[i..], sum);
        i += 1;
    }
}

pub(super) fn celt_pitch_xcorr(x: &[f32], y: &[f32], corr: &mut [f32]) {
    let mut i = 0;
    while i + 4 <= corr.len() {
        let mut sum = [0.0; 4];
        xcorr_kernel(x, &y[i..], &mut sum);
        corr[i..i + 4].copy_from_slice(&sum);
        i += 4;
    }
    for lag in i..corr.len() {
        corr[lag] = celt_inner_prod(x, &y[lag..]);
    }
}

fn find_best_pitch(corr: &[f32], y: &[f32], len: usize) -> [usize; 2] {
    let mut energy = 1.0;
    for &v in &y[..len] {
        energy += v * v;
    }
    let mut num = [-1.0; 2];
    let mut den = [0.0; 2];
    let mut best = [0, 1];
    for (i, &xy) in corr.iter().enumerate() {
        if xy > 0.0 {
            let scaled = xy * 1e-12;
            let score = scaled * scaled;
            if score * den[1] > num[1] * energy {
                let place = if score * den[0] > num[0] * energy {
                    num[1] = num[0];
                    den[1] = den[0];
                    best[1] = best[0];
                    0
                } else {
                    1
                };
                num[place] = score;
                den[place] = energy;
                best[place] = i;
            }
        }
        energy += y[i + len] * y[i + len] - y[i] * y[i];
        energy = energy.max(1.0);
    }
    best
}

fn celt_fir5(x: &mut [f32], num: &[f32; 5]) {
    let mut mem = [0.0; 5];
    for sample in x {
        let mut sum = *sample;
        for (&coef, &prev) in num.iter().zip(&mem) {
            sum += coef * prev;
        }
        mem.copy_within(..4, 1);
        mem[0] = *sample;
        *sample = sum;
    }
}

pub(super) fn pitch_downsample(left: &[f32], right: Option<&[f32]>, low: &mut [f32]) {
    fn half_rate(x: &[f32], i: usize) -> f32 {
        0.25 * x[2 * i - 1] + 0.25 * x[2 * i + 1] + 0.5 * x[2 * i]
    }

    low[0] = 0.25 * left[1] + 0.5 * left[0];
    for (i, v) in low.iter_mut().enumerate().skip(1) {
        *v = half_rate(left, i);
    }
    if let Some(right) = right {
        low[0] += 0.25 * right[1] + 0.5 * right[0];
        for (i, v) in low.iter_mut().enumerate().skip(1) {
            *v += half_rate(right, i);
        }
    }
    let mut ac = [0.0; 5];
    celt_autocorr(low, &[], &mut ac);
    ac[0] *= 1.0001;
    for (i, value) in ac.iter_mut().enumerate().skip(1) {
        let lag = 0.008 * i as f32;
        *value -= *value * lag * lag;
    }
    let mut lpc = [0.0; 4];
    celt_lpc(&ac, &mut lpc);
    let mut gain = 1.0;
    for coef in &mut lpc {
        gain *= 0.9;
        *coef *= gain;
    }
    let [a, b, c, d] = lpc;
    celt_fir5(low, &[a + 0.8, b + 0.8 * a, c + 0.8 * b, d + 0.8 * c, 0.8 * d]);
}

pub(super) fn pitch_search(x: &[f32], y: &[f32], len: usize, max_pitch: usize) -> usize {
    let mut x4 = [0.0; MAX_SEARCH_LEN / 4];
    let mut y4 = [0.0; MAX_SEARCH_SPAN / 4];
    let mut corr = [0.0; MAX_SEARCH_PITCH / 2];
    let x4 = &mut x4[..len / 4];
    let y4 = &mut y4[..(len + max_pitch) / 4];
    for (dst, &sample) in x4.iter_mut().zip(x.iter().step_by(2)) {
        *dst = sample;
    }
    for (dst, &sample) in y4.iter_mut().zip(y.iter().step_by(2)) {
        *dst = sample;
    }
    let coarse = &mut corr[..max_pitch / 4];
    celt_pitch_xcorr(x4, y4, coarse);
    let best = find_best_pitch(coarse, y4, len / 4);
    let fine = &mut corr[..max_pitch / 2];
    for (i, xy) in fine.iter_mut().enumerate() {
        *xy = if i.abs_diff(2 * best[0]) <= 2 || i.abs_diff(2 * best[1]) <= 2 {
            celt_inner_prod(&x[..len / 2], &y[i..]).max(-1.0)
        } else {
            0.0
        };
    }
    let i = find_best_pitch(fine, y, len / 2)[0];
    if i > 0 && i + 1 < fine.len() {
        let (a, b, c) = (fine[i - 1], fine[i], fine[i + 1]);
        if c - a > 0.7 * (b - a) {
            return 2 * i - 1;
        }
        if a - c > 0.7 * (b - c) {
            return 2 * i + 1;
        }
    }
    2 * i
}

fn dual_inner_prod_c(x: &[f32], y1: &[f32], y2: &[f32]) -> (f32, f32) {
    let mut xy1 = 0.0;
    let mut xy2 = 0.0;
    for (i, &sample) in x.iter().enumerate() {
        xy1 += sample * y1[i];
        xy2 += sample * y2[i];
    }
    (xy1, xy2)
}

fn compute_pitch_gain(xy: f32, xx: f32, yy: f32) -> f32 {
    xy / celt_sqrt(1.0 + xx * yy)
}

// The first MAX_PERIOD / 2 samples are the half-rate lag history.
// The input and output periods are in full-rate samples.
pub(super) fn remove_doubling(
    low: &[f32],
    period: usize,
    prev_period: usize,
    prev_gain: f32,
) -> (usize, f32) {
    const SECOND_CHECK: [usize; 16] = [0, 0, 3, 2, 3, 2, 5, 2, 3, 2, 3, 2, 5, 2, 3, 2];
    let max_period = MAX_PERIOD / 2;
    let min_period = MIN_PERIOD / 2;
    let initial = (period / 2).min(max_period - 1);
    let previous = prev_period / 2;
    let x = &low[max_period..];
    let lagged = |lag| &low[max_period - lag..];
    let (xx, mut best_xy) = dual_inner_prod_c(x, x, lagged(initial));
    let mut energies = [0.0; MAX_PERIOD / 2 + 1];
    energies[0] = xx;
    let mut yy = xx;
    for (lag, energy) in energies.iter_mut().enumerate().skip(1) {
        let enter = low[max_period - lag];
        let leave = low[low.len() - lag];
        yy = yy + enter * enter - leave * leave;
        *energy = yy.max(0.0);
    }
    let mut best_yy = energies[initial];
    let initial_gain = compute_pitch_gain(best_xy, xx, best_yy);
    let mut gain = initial_gain;
    let mut best = initial;
    for (k, &multiple) in SECOND_CHECK.iter().enumerate().skip(2) {
        let candidate = (2 * initial + k) / (2 * k);
        if candidate < min_period {
            break;
        }
        let companion = if k == 2 {
            let sum = initial + candidate;
            if sum > max_period { initial } else { sum }
        } else {
            (2 * multiple * initial + k) / (2 * k)
        };
        let (xy1, xy2) = dual_inner_prod_c(x, lagged(candidate), lagged(companion));
        let xy = 0.5 * (xy1 + xy2);
        let yy = 0.5 * (energies[candidate] + energies[companion]);
        let candidate_gain = compute_pitch_gain(xy, xx, yy);
        let continuity = match candidate.abs_diff(previous) {
            0 | 1 => prev_gain,
            2 if 5 * k * k < initial => 0.5 * prev_gain,
            _ => 0.0,
        };
        // pitch.c tests <3*minperiod first. Its later <2*minperiod arm is unreachable.
        let threshold = if candidate < 3 * min_period {
            0.4_f32.max(0.85 * initial_gain - continuity)
        } else {
            0.3_f32.max(0.7 * initial_gain - continuity)
        };
        if candidate_gain > threshold {
            best = candidate;
            best_xy = xy;
            best_yy = yy;
            gain = candidate_gain;
        }
    }
    best_xy = best_xy.max(0.0);
    let pitch_gain = if best_yy <= best_xy { 1.0 } else { best_xy / (best_yy + 1.0) };
    let left = celt_inner_prod(x, lagged(best - 1));
    let center = celt_inner_prod(x, lagged(best));
    let right = celt_inner_prod(x, lagged(best + 1));
    let period = if right - left > 0.7 * (center - left) {
        2 * best + 1
    } else if left - right > 0.7 * (center - right) {
        2 * best - 1
    } else {
        2 * best
    };
    (period.max(MIN_PERIOD), pitch_gain.min(gain))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_doubling_follows_the_c_arithmetic() {
        // pitch.c 442–555. In the 480-sample window A–C2 have twelve impulses,
        // D has sixty, and E has sixty-eight. E's doubled lag of 14 clamps to 15.
        let unit_gain = 12.0 / 145.0_f64.sqrt();
        for (row, spacing, alternate, input_period, prev_period, prev_gain, expected_period, expected_gain) in [
            ("A", 40, 1.0, 160, 0, 0.0, 80, unit_gain),
            ("B", 40, 1.0, 80, 0, 0.0, 80, unit_gain),
            ("C1", 40, 0.4, 160, 0, 0.0, 160, 6.96 / 49.4416_f64.sqrt()),
            ("C2", 40, 0.4, 160, 80, 0.5, 80, 4.8 / 7.96),
            ("D", 8, 1.0, 32, 0, 0.0, 16, 60.0 / 3601.0_f64.sqrt()),
            ("E", 7, 1.0, 28, 0, 0.0, 15, 68.0 / 4625.0_f64.sqrt()),
        ] {
            let low: [f32; 992] = std::array::from_fn(|i| match i % (2 * spacing) {
                0 => 1.0,
                phase if phase == spacing => alternate,
                _ => 0.0,
            });
            let (period, gain) = remove_doubling(&low, input_period, prev_period, prev_gain);
            assert_eq!(period, expected_period, "row {row}, gain {gain}");
            assert!(
                (f64::from(gain) - expected_gain).abs() < 1e-6,
                "row {row}, period {period}: gain {gain}, expected {expected_gain}"
            );
        }
    }

    #[test]
    fn the_pitch_search_finds_the_period() {
        let mut seed = 0x544f_574eu32;
        let pulse = std::array::from_fn::<_, 8, _>(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed as i32 as f32 / i32::MAX as f32 * 16384.0
        });
        let signal = std::array::from_fn::<_, 2048, _>(|i| {
            pulse.get(i % 200).copied().unwrap_or(0.0)
        });
        let mut low = [0.0; 1024];
        pitch_downsample(&signal, None, &mut low);
        let lag = 720 - pitch_search(&low[360..], &low, 1328, 620);
        eprintln!("pulse train period: {lag} samples");
        assert!([200, 400, 600].iter().any(|&p| lag.abs_diff(p) <= 1), "lag {lag}");
        for multiple in [2, 3] {
            let (period, gain) =
                remove_doubling(&low[..(MAX_PERIOD + 960) / 2], multiple * 200, 0, 0.0);
            assert!(period.abs_diff(200) <= 1 && gain > 0.9,
                "harmonic {multiple}: period {period}, gain {gain}");
        }
    }
}
