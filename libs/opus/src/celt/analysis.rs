/* Copyright (c) 2007-2008 CSIRO
   Copyright (c) 2007-2010 Xiph.Org Foundation
   Copyright (c) 2008 Gregory Maxwell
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
// Ported to Rust from libopus 1.5.2 celt/celt_encoder.c.

use super::bands::haar1;
use super::mode::{Mode48, NB_BANDS, OVERLAP};
use super::tables::{E_MEANS, TF_SELECT_TABLE};
use super::vq::{celt_inner_prod, celt_sqrt, EPSILON, MAX_BAND_SIZE};
use crate::MAX_FRAME;

// Trained approximation to 6 * 64 / x from transient_analysis.
#[rustfmt::skip]
const INV_TABLE: [u8; 128] = [
    255,255,156,110, 86, 70, 59, 51, 45, 40, 37, 33, 31, 28, 26, 25,
     23, 22, 21, 20, 19, 18, 17, 16, 16, 15, 15, 14, 13, 13, 12, 12,
     12, 12, 11, 11, 11, 10, 10, 10,  9,  9,  9,  9,  9,  9,  8,  8,
      8,  8,  8,  7,  7,  7,  7,  7,  7,  6,  6,  6,  6,  6,  6,  6,
      6,  6,  6,  6,  6,  6,  6,  6,  6,  5,  5,  5,  5,  5,  5,  5,
      5,  5,  5,  5,  5,  4,  4,  4,  4,  4,  4,  4,  4,  4,  4,  4,
      4,  4,  4,  4,  4,  4,  4,  4,  4,  4,  4,  4,  4,  4,  3,  3,
      3,  3,  3,  3,  3,  3,  3,  3,  3,  3,  3,  3,  3,  3,  3,  2,
];

// Each channel includes the saved overlap. Return the block decision, its
// continuous TF estimate, and the input channel with the strongest attack.
pub(super) fn transient_analysis(input: &[f32], len: usize) -> (bool, f32, usize) {
    let len2 = len / 2;
    let mut tmp = [0.0; MAX_FRAME + OVERLAP];
    let mut mask_metric = 0;
    let mut tf_chan = 0;
    for (channel, samples) in input.chunks_exact(len).enumerate() {
        let (mut mem0, mut mem1) = (0.0, 0.0);
        for (dst, &x) in tmp.iter_mut().zip(samples) {
            *dst = mem0 + x;
            let previous = mem0;
            mem0 = mem0 - x + 0.5 * mem1;
            mem1 = x - previous;
        }
        tmp[..12].fill(0.0); // Filter startup has no preceding state.

        let mut mean = 0.0;
        mem0 = 0.0;
        for i in 0..len2 {
            let a = tmp[2 * i];
            let b = tmp[2 * i + 1];
            let energy = a * a + b * b;
            mean += energy;
            mem0 = energy + 0.9375 * mem0;
            tmp[i] = 0.0625 * mem0;
        }
        mem0 = 0.0;
        let mut peak = 0.0_f32;
        for x in tmp[..len2].iter_mut().rev() {
            mem0 = *x + 0.875 * mem0;
            *x = 0.125 * mem0;
            peak = peak.max(*x);
        }

        // The reference multiplies mean and peak in float before the double .5.
        mean = (f64::from(mean * peak) * 0.5 * len2 as f64).sqrt() as f32;
        let norm = len2 as f32 / (EPSILON + mean);
        let mut unmask = 0;
        for i in (12..len2 - 5).step_by(4) {
            let id = (64.0 * norm * (tmp[i] + EPSILON)).floor().clamp(0.0, 127.0);
            unmask += i32::from(INV_TABLE[id as usize]);
        }
        unmask = 64 * unmask * 4 / (6 * (len2 as i32 - 17));
        if unmask > mask_metric {
            mask_metric = unmask;
            tf_chan = channel;
        }
    }
    let tf_max = (celt_sqrt((27 * mask_metric) as f32) - 42.0).max(0.0);
    let tf_estimate = (f64::from(0.0069_f32 * tf_max.min(163.0)) - 0.139).max(0.0).sqrt() as f32;
    (mask_metric > 200, tf_estimate, tf_chan)
}

pub(super) fn patch_transient_decision(
    new_e: &[f32],
    old_e: &[f32],
    end: usize,
    channels: usize,
) -> bool {
    let mut spread = [0.0; NB_BANDS];
    spread[..end].copy_from_slice(&old_e[..end]);
    if channels == 2 {
        for (e, &right) in spread[..end].iter_mut().zip(&old_e[NB_BANDS..]) {
            *e = e.max(right);
        }
    }
    for i in 1..end {
        spread[i] = spread[i].max(spread[i - 1] - 1.0);
    }
    for i in (0..end - 1).rev() {
        spread[i] = spread[i].max(spread[i + 1] - 1.0);
    }
    let mut rise = 0.0;
    for c in 0..channels {
        for i in 2..end - 1 {
            rise += (new_e[c * NB_BANDS + i].max(0.0) - spread[i].max(0.0)).max(0.0);
        }
    }
    rise / (channels * (end - 3)) as f32 > 1.0
}

fn l1_metric(x: &[f32], level: usize, bias: f32) -> f32 {
    let mut l1 = 0.0;
    for sample in x {
        l1 += sample.abs();
    }
    l1 + (level as f32 * bias) * l1
}

pub(super) fn tf_analysis(
    mode: &Mode48,
    x: &[f32],
    lm: usize,
    transient: bool,
    tf_estimate: f32,
    lambda: i32,
    importance: &[i32],
    tf_res: &mut [i32],
) -> usize {
    let len = importance.len();
    let bias = 0.04 * (0.5 - tf_estimate).max(-0.25);
    let mut metric = [0; NB_BANDS];
    let mut scratch = [0.0; MAX_BAND_SIZE];
    for i in 0..len {
        let start = (mode.bands[i] as usize) << lm;
        let end = (mode.bands[i + 1] as usize) << lm;
        let band = &x[start..end];
        let n = band.len();
        let narrow = mode.width(i) == 1;
        let tmp = &mut scratch[..n];
        let mut best_l1 = l1_metric(band, if transient { lm } else { 0 }, bias);
        let mut best_level = 0;
        if transient && !narrow {
            tmp.copy_from_slice(band);
            haar1(tmp, n >> lm, 1 << lm);
            let l1 = l1_metric(tmp, lm + 1, bias);
            if l1 < best_l1 {
                best_l1 = l1;
                best_level = -1;
            }
        }
        // Start again from the original band, then apply successive Haar levels.
        tmp.copy_from_slice(band);
        for k in 0..lm + usize::from(!transient && !narrow) {
            haar1(tmp, n >> k, 1 << k);
            let level = if transient { lm - k - 1 } else { k + 1 };
            let l1 = l1_metric(tmp, level, bias);
            if l1 < best_l1 {
                best_l1 = l1;
                best_level = (k + 1) as i32;
            }
        }
        metric[i] = if transient { 2 * best_level } else { -2 * best_level };
        // Q1 leaves a midpoint for a band too narrow for the extra split.
        if narrow && (metric[i] == 0 || metric[i] == -2 * lm as i32) {
            metric[i] -= 1;
        }
    }

    let mut tf_select = 0;
    let mut best_cost = i32::MAX;
    // Only short frames may choose the second table. Keep each candidate's
    // predecessors in its cost pass so the winner needs no repeat search.
    for sel in 0..=usize::from(transient) {
        let table = &TF_SELECT_TABLE[lm][4 * usize::from(transient) + 2 * sel..];
        let distance = |i: usize, flag: usize| {
            importance[i] * (metric[i] - 2 * i32::from(table[flag])).abs()
        };
        let mut cost0 = distance(0, 0);
        let mut cost1 = distance(0, 1) + if transient { 0 } else { lambda };
        let mut path = [[0; 2]; NB_BANDS];
        for i in 1..len {
            // On a tie both predecessor comparisons in the C take state 1.
            path[i][0] = i32::from(cost0 >= cost1 + lambda);
            path[i][1] = i32::from(cost0 + lambda >= cost1);
            let next0 = cost0.min(cost1 + lambda) + distance(i, 0);
            let next1 = (cost0 + lambda).min(cost1) + distance(i, 1);
            cost0 = next0;
            cost1 = next1;
        }
        let cost = cost0.min(cost1);
        if cost < best_cost {
            best_cost = cost;
            tf_select = sel;
            tf_res[len - 1] = i32::from(cost0 >= cost1);
            for i in (1..len).rev() {
                tf_res[i - 1] = path[i][tf_res[i] as usize];
            }
        }
    }
    let last = tf_res[len - 1];
    tf_res[len..].fill(last);
    tf_select
}

pub(super) fn alloc_trim_analysis(
    mode: &Mode48,
    x: &[f32],
    log_e: &[f32],
    end: usize,
    lm: usize,
    channels: usize,
    tf_estimate: f32,
    equiv_rate: i32,
) -> usize {
    let mut trim = if equiv_rate < 64_000 {
        4.0
    } else if equiv_rate < 80_000 {
        4.0 + ((equiv_rate - 64_000) >> 10) as f32 / 16.0
    } else {
        5.0
    };
    if channels == 2 {
        let (left, right) = x.split_at(OVERLAP << lm);
        let mut sum = 0.0;
        for edges in mode.bands[..=8].windows(2) {
            let start = (edges[0] as usize) << lm;
            let stop = (edges[1] as usize) << lm;
            sum += celt_inner_prod(&left[start..stop], &right[start..stop]);
        }
        let correlation = (sum * 0.125).abs().min(1.0);
        let log_xc = (std::f64::consts::LOG2_E
            * f64::from(1.001_f32 - correlation * correlation).ln()) as f32;
        trim += (0.75 * log_xc).max(-4.0);
        // Per the CBR ruling, defer minXC, logXC2 and stereo_saving to O5v.
        // Only compute_vbr (libopus celt_encoder.c lines 1360–1363) uses
        // the stereo_saving estimate updated at line 851.
    }

    let mut tilt = 0.0;
    for bands in log_e.chunks_exact(NB_BANDS).take(channels) {
        for (i, &energy) in bands[..end - 1].iter().enumerate() {
            tilt += energy * ((2 + 2 * i) as i32 - end as i32) as f32;
        }
    }
    tilt /= (channels * (end - 1)) as f32;
    trim -= ((tilt + 1.0) / 6.0).clamp(-2.0, 2.0);
    trim -= 2.0 * tf_estimate;
    (0.5 + trim).floor().clamp(0.0, 10.0) as usize
}

// Compare the L1 costs of L/R and M/S over the first 13 bands, including
// the cost of signalling a stereo angle in the M/S representation.
pub(super) fn stereo_analysis(mode: &Mode48, x: &[f32], lm: usize) -> bool {
    let bins = (mode.bands[13] as usize) << lm;
    let (left, right) = x.split_at(OVERLAP << lm);
    let (mut sum_lr, mut sum_ms) = (EPSILON, EPSILON);
    for (&l, &r) in left[..bins].iter().zip(&right[..bins]) {
        sum_lr += l.abs() + r.abs();
        sum_ms += (l + r).abs() + (l - r).abs();
    }
    sum_ms *= 0.707107;
    let thetas = if lm <= 1 { 5 } else { 13 };
    (2 * bins + thetas) as f32 * sum_ms > (2 * bins) as f32 * sum_lr
}

fn median_of_5(x: &[f32]) -> f32 {
    let (mut lo1, mut hi1) = (x[0].min(x[1]), x[0].max(x[1]));
    let (mut lo2, mut hi2) = (x[3].min(x[4]), x[3].max(x[4]));
    if lo1 > lo2 {
        std::mem::swap(&mut lo1, &mut lo2);
        std::mem::swap(&mut hi1, &mut hi2);
    }
    let mid = x[2];
    if mid > hi1 {
        if hi1 < lo2 { mid.min(lo2) } else { hi2.min(hi1) }
    } else if mid < lo2 {
        hi1.min(lo2)
    } else {
        mid.min(hi2)
    }
}

fn median_of_3(x: &[f32]) -> f32 {
    x[0].min(x[1]).max(x[2]).min(x[0].max(x[1]))
}

// Return the requested boost counts, TF importance, spreading weights and
// total boost in eighth-bits.
pub(super) fn dynalloc_analysis(
    mode: &Mode48,
    log_e: &[f32],
    band_log_e2: &[f32],
    old_band_e: &[f32],
    end: usize,
    channels: usize,
    lm: usize,
    effective_bytes: usize,
    transient: bool,
) -> ([i32; NB_BANDS], [i32; NB_BANDS], [i32; NB_BANDS], i32) {
    let mut offsets = [0; NB_BANDS];
    let mut importance = [13; NB_BANDS];
    let mut spread_weight = [0; NB_BANDS];
    let mut noise_floor = [0.0; NB_BANDS];
    let mut signal = [0.0; NB_BANDS];
    let mut max_depth = -31.9_f32;
    for i in 0..end {
        // Float build, 24-bit input. The reference's .0062 term is double.
        let floor = 0.0625 * f32::from(mode.log_n[i]) + 0.5 + (9 - 24) as f32 - E_MEANS[i];
        noise_floor[i] = (f64::from(floor) + 0.0062 * ((i + 5) * (i + 5)) as f64) as f32;
        signal[i] = log_e[i] - noise_floor[i];
        if channels == 2 {
            signal[i] = signal[i].max(log_e[NB_BANDS + i] - noise_floor[i]);
        }
        max_depth = max_depth.max(signal[i]);
    }
    let mut mask = signal;
    for i in 1..end {
        mask[i] = mask[i].max(mask[i - 1] - 2.0);
    }
    for i in (0..end - 1).rev() {
        mask[i] = mask[i].max(mask[i + 1] - 3.0);
    }
    for i in 0..end {
        let smr = signal[i] - mask[i].max((max_depth - 12.0).max(0.0));
        let shift = (-(0.5 + smr).floor() as i32).clamp(0, 5);
        spread_weight[i] = 32 >> shift;
    }
    if effective_bytes < 30 + 5 * lm {
        return (offsets, importance, spread_weight, 0);
    }

    let mut follower = [0.0; 2 * NB_BANDS];
    // The reference carries the last rising band across the channel loop.
    let mut last = 0;
    for c in 0..channels {
        let base = c * NB_BANDS;
        let mut band_e = [0.0; NB_BANDS];
        band_e[..end].copy_from_slice(&band_log_e2[base..base + end]);
        if lm == 0 {
            for i in 0..8.min(end) {
                band_e[i] = band_e[i].max(old_band_e[base + i]);
            }
        }
        let f = &mut follower[base..base + end];
        f[0] = band_e[0];
        for i in 1..end {
            if band_e[i] > band_e[i - 1] + 0.5 {
                last = i;
            }
            f[i] = (f[i - 1] + 1.5).min(band_e[i]);
        }
        for i in (0..last).rev() {
            f[i] = f[i].min((f[i + 1] + 2.0).min(band_e[i]));
        }
        for i in 2..end - 2 {
            f[i] = f[i].max(median_of_5(&band_e[i - 2..i + 3]) - 1.0);
        }
        let first = median_of_3(&band_e[..3]) - 1.0;
        f[0] = f[0].max(first);
        f[1] = f[1].max(first);
        let tail = median_of_3(&band_e[end - 3..end]) - 1.0;
        f[end - 2] = f[end - 2].max(tail);
        f[end - 1] = f[end - 1].max(tail);
        for i in 0..end {
            f[i] = f[i].max(noise_floor[i]);
        }
    }

    for i in 0..end {
        // The two envelopes mask one another with 24 dB of attenuation.
        let mut excess = if channels == 2 {
            let right = follower[NB_BANDS + i].max(follower[i] - 4.0);
            let left = follower[i].max(right - 4.0);
            0.5 * ((log_e[i] - left).max(0.0) + (log_e[NB_BANDS + i] - right).max(0.0))
        } else {
            (log_e[i] - follower[i]).max(0.0)
        };
        // No surround mask. Importance precedes the CBR and frequency weights.
        let exp = (std::f64::consts::LN_2 * f64::from(excess.min(4.0))).exp() as f32;
        importance[i] = (0.5 + 13.0 * exp).floor() as i32;
        if !transient {
            excess *= 0.5;
        }
        if i < 8 {
            excess *= 2.0;
        } else if i >= 12 {
            excess *= 0.5;
        }
        // Complexity 6 has no valid analysis->leak_boost.
        follower[i] = excess.min(4.0);
    }

    let byte_cap = (2 * effective_bytes / 3) as i32;
    let mut total_boost = 0;
    for i in 0..end {
        let width = (channels as i32 * mode.width(i)) << lm;
        let (boost, boost_bits) = if width < 6 {
            let boost = follower[i] as i32;
            (boost, (boost * width) << 3)
        } else if width > 48 {
            let boost = (follower[i] * 8.0) as i32;
            (boost, boost * width)
        } else {
            let boost = (follower[i] * width as f32 / 6.0) as i32;
            (boost, (boost * 6) << 3)
        };
        if (total_boost + boost_bits) >> 6 > byte_cap {
            // The C stores the remaining eighth-bits directly in this slot.
            offsets[i] = (byte_cap << 6) - total_boost;
            total_boost = byte_cap << 6;
            break;
        }
        offsets[i] = boost;
        total_boost += boost_bits;
    }
    (offsets, importance, spread_weight, total_boost)
}

#[cfg(test)]
#[test]
fn tf_importance_can_pay_for_a_switch_and_short_blocks_can_select_the_extra_split() {
    let mode = Mode48::get();
    let lm = 3;
    let len = 10;
    let mut x = [0.0; MAX_FRAME];
    for i in 0..len {
        x[(mode.bands[i] as usize) << lm] = 1.0;
    }
    let last = (mode.bands[len - 1] as usize) << lm;
    let end = (mode.bands[len] as usize) << lm;
    x[last..end].fill(0.25);

    let mut importance = [13; 10];
    let mut flags = [-1; NB_BANDS];
    assert_eq!(tf_analysis(mode, &x, lm, false, 0.0, 80, &importance, &mut flags), 0);
    assert_eq!(flags, [0; NB_BANDS], "isolated band cannot pay the switch penalty");
    importance[len - 1] = 20;
    tf_analysis(mode, &x, lm, false, 0.0, 80, &importance, &mut flags);
    assert_eq!(&flags[..len - 1], &[0; 9]);
    assert!(flags[len - 1..].iter().all(|&f| f == 1), "tie picks 1, including the tail");

    // Adjacent frequencies in the same short block combine at level -1.
    x[last..end].fill(0.0);
    for i in 8..len {
        let start = (mode.bands[i] as usize) << lm;
        x[start] = std::f32::consts::FRAC_1_SQRT_2;
        x[start + (1 << lm)] = x[start];
    }
    assert_eq!(tf_analysis(mode, &x, lm, true, 0.8, 80, &importance, &mut flags), 1);
    assert_eq!(flags, [1; NB_BANDS]);

    // When only one short block carries energy, a Haar step towards frequency
    // raises L1 by sqrt(2). No band should spend bits on that resolution.
    let importance = [13; NB_BANDS];
    for phase in 0..8 {
        for band in 0..NB_BANDS {
            let start = (mode.bands[band] as usize) << lm;
            let end = (mode.bands[band + 1] as usize) << lm;
            let block = (band + phase) % 8;
            let amplitude = 1.0 / (mode.width(band) as f32).sqrt();
            for (j, coefficient) in x[start..end].iter_mut().enumerate() {
                *coefficient = if j % 8 == block { amplitude } else { 0.0 };
            }
        }
        for estimate in [0.0, 1.0] {
            let select = tf_analysis(mode, &x, lm, true, estimate, 80, &importance, &mut flags);
            for (band, &flag) in flags.iter().enumerate() {
                let resolution = TF_SELECT_TABLE[lm][4 + 2 * select + flag as usize];
                assert!(resolution <= 0, "band {band}, phase {phase}, estimate {estimate}: {resolution}");
            }
        }
    }
}

#[cfg(test)]
#[test]
fn the_trim_follows_the_c_arithmetic() {
    const LM: usize = 3;
    const FRAME: usize = OVERLAP << LM;
    let mode = Mode48::get();
    let mut x = [0.0; 2 * FRAME];
    let mut log_e = [0.0; 2 * NB_BANDS];
    for &edge in &mode.bands[..NB_BANDS] {
        let bin = (edge as usize) << LM;
        x[bin] = 1.0;
        x[FRAME + bin] = 1.0;
    }

    // Expected indices from libopus celt_encoder.c lines 797–885.
    // Each row gives the rate, correlation, log-energy slope, TF estimate and index.
    let cases = [
        (48_000, 1.0, 0.0, 0.0, 0),
        (96_000, 1.0, 0.0, 0.0, 1),
        (48_000, -1.0, 0.0, 0.0, 0),
        (48_000, 0.0, 0.0, 0.0, 4),
        (96_000, 0.0, 0.0, 0.0, 5),
        (75_000, 0.0, 0.0, 0.0, 4),
        (76_000, 0.0, 0.0, 0.0, 5),
        (96_000, 0.9, 0.0, 0.0, 3),
        (96_000, 0.0, 1.0, 0.0, 3),
        (96_000, 0.0, -1.0, 0.0, 7),
        (96_000, 0.0, 0.0, 0.5, 4),
        (48_000, 1.0, 1.0, 1.0, 0),
    ];
    for (row, (rate, correlation, slope, tf_estimate, expected)) in cases.into_iter().enumerate() {
        // With L = e0, these two coefficients give R unit norm and L·R = correlation.
        let second = (1.0_f32 - correlation * correlation).sqrt();
        for &edge in &mode.bands[..8] {
            let bin = FRAME + ((edge as usize) << LM);
            x[bin] = correlation;
            x[bin + 1] = second;
        }
        for i in 0..NB_BANDS {
            log_e[i] = slope * i as f32;
            log_e[NB_BANDS + i] = log_e[i];
        }
        let index = alloc_trim_analysis(mode, &x, &log_e, NB_BANDS, LM, 2, tf_estimate, rate);
        assert_eq!(index, expected,
            "row {} (rate {rate}, correlation {correlation}, log-energy slope {slope}, TF {tf_estimate})",
            row + 1);
    }
}

#[cfg(test)]
#[test]
fn dynalloc_matches_the_reference_on_a_logged_frame() {
    let mode = Mode48::get();
    let end = 17;
    let mut energy = [0.0; NB_BANDS];
    energy[8] = 3.0;
    let analyse = |bytes, transient| {
        dynalloc_analysis(mode, &energy, &energy, &energy, end, 1, 3, bytes, transient)
    };
    let (off, importance, weights, total) = analyse(44, true);
    assert_eq!(off, [0; NB_BANDS]);
    assert_eq!(total, 0);
    assert_eq!(&importance[..end], &[13; 17]);
    assert_eq!(weights[8], 32);
    assert!(weights[9] < weights[8]);
    let (short, short_importance, _, _) = analyse(45, true);
    let (long, long_importance, _, _) = analyse(45, false);
    assert_eq!((short[8], long[8]), (4, 2));
    assert_eq!((short_importance[8], long_importance[8]), (37, 37));

    let low = [0.0; NB_BANDS];
    let (capped, importance, _, total) =
        dynalloc_analysis(mode, &[4.0; NB_BANDS], &low, &low, end, 1, 3, 47, true);
    assert_eq!(&capped[..8], &[5; 8]);
    assert_eq!(capped[8], 64, "one byte left in the 31-byte boost budget");
    assert_eq!(total, 31 << 6);
    assert!(capped[9..].iter().all(|&n| n == 0));
    assert_eq!(importance[end - 1], 208, "TF importance survives the cap");

    // Second frame of dense at 48 kbit/s. The two MDCT energy inputs are
    // identical on this long frame. The old energies are only read at LM 0.
    let stereo_log_e = [
        1.1053371, 1.3817601, -0.09973097, 2.5630755, 0.9173608, -0.6951065,
        0.5417762, 3.8714142, 1.1588941, 0.96660805, 1.126761, 4.5008516,
        1.860693, 2.3249583, 5.3209534, 3.0548716, 5.0322294, 5.471304,
        5.6097927, 5.94129, 6.130727,
        1.1261191, 1.322763, -0.53992224, 2.4221582, 0.7534275, 0.3087654,
        1.0166883, 3.7887764, 1.1996489, 1.2057877, 1.5895281, 4.6005325,
        2.0677342, 2.791882, 5.3244677, 3.2011747, 4.8746576, 5.5163918,
        5.7073, 5.978757, 6.199197,
    ];
    let (offsets, importance, weights, total) = dynalloc_analysis(
        mode, &stereo_log_e, &stereo_log_e, &[0.0; 2 * NB_BANDS], NB_BANDS, 2, 3, 119, false,
    );
    assert_eq!(offsets, [0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0, 4, 0, 0, 2, 0, 0, 0, 0, 0, 0]);
    assert_eq!(importance, [13, 13, 13, 32, 13, 13, 13, 38, 13, 13, 13, 42, 13, 13, 31, 13, 16, 13, 13, 13, 13]);
    let mut expected_weights = [32; NB_BANDS];
    expected_weights[8] = 16;
    expected_weights[12] = 16;
    assert_eq!(weights, expected_weights);
    assert_eq!(total, 656);
}

#[cfg(test)]
#[test]
fn transient_decisions_follow_the_attack_channel_and_spread_old_energy() {
    let len = MAX_FRAME + OVERLAP;
    let mut input = [0.0; 2 * (MAX_FRAME + OVERLAP)];
    assert_eq!(transient_analysis(&input, len), (false, 0.0, 0));
    input[len + len / 2] = 8192.0;
    let (short, estimate, channel) = transient_analysis(&input, len);
    assert!(short && estimate > 0.0, "isolated attack");
    assert_eq!(channel, 1);
    input[len / 2] = 8192.0;
    assert_eq!(transient_analysis(&input, len), (true, estimate, 0));

    let mut old = [0.0; 2 * NB_BANDS];
    old[NB_BANDS + 10] = 20.0;
    let mut new = [0.0; 2 * NB_BANDS];
    new[9..=11].fill(19.0);
    assert!(!patch_transient_decision(&new, &old, NB_BANDS, 2),
        "the previous right channel masks neighbouring bands on the left");
    new[..NB_BANDS].fill(24.0);
    assert!(patch_transient_decision(&new, &old, NB_BANDS, 2), "broadband rise");
}
