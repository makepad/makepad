/* Copyright (c) 2009-2010 Xiph.Org Foundation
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
// Ported to Rust from libopus 1.5.2 celt/celt_lpc.c.

use super::mode::OVERLAP;
use super::pitch::{celt_pitch_xcorr, xcorr_kernel};
use crate::MAX_FRAME;

pub(super) const CELT_LPC_ORDER: usize = 24;
pub(super) const MAX_PERIOD: usize = 1024;

pub(super) fn celt_autocorr(input: &[f32], window: &[f32], ac: &mut [f32]) {
    let n = input.len();
    let mut scratch = [0.0; MAX_PERIOD];
    let x = if window.is_empty() {
        input
    } else {
        let xx = &mut scratch[..n];
        xx.copy_from_slice(input);
        for (i, &w) in window.iter().enumerate() {
            xx[i] = input[i] * w;
            xx[n - i - 1] = input[n - i - 1] * w;
        }
        xx
    };
    let fast_n = n - (ac.len() - 1);
    celt_pitch_xcorr(&x[..fast_n], x, ac);
    for (lag, value) in ac.iter_mut().enumerate() {
        let mut tail = 0.0;
        for i in lag + fast_n..n {
            tail += x[i] * x[i - lag];
        }
        *value += tail;
    }
}

pub(super) fn celt_lpc(ac: &[f32], lpc: &mut [f32]) {
    let mut error = ac[0];
    lpc.fill(0.0);
    if ac[0] > 1e-10 {
        for i in 0..lpc.len() {
            let mut rr = 0.0;
            for j in 0..i {
                rr += lpc[j] * ac[i - j];
            }
            rr += ac[i + 1];
            let reflection = -rr / error;
            lpc[i] = reflection;
            for j in 0..(i + 1) / 2 {
                let k = i - 1 - j;
                let (a, b) = (lpc[j], lpc[k]);
                lpc[j] = a + reflection * b;
                lpc[k] = b + reflection * a;
            }
            error -= reflection * reflection * error;
            if error <= 0.001 * ac[0] {
                break;
            }
        }
    }
}

// x includes the preceding CELT_LPC_ORDER samples in chronological order.
pub(super) fn celt_fir(x: &[f32], num: &[f32; CELT_LPC_ORDER], out: &mut [f32]) {
    let ord = num.len();
    let mut rev = *num;
    rev.reverse();
    let mut i = 0;
    while i + 4 <= out.len() {
        let mut sum = [x[i + ord], x[i + ord + 1], x[i + ord + 2], x[i + ord + 3]];
        xcorr_kernel(&rev, &x[i..], &mut sum);
        out[i..i + 4].copy_from_slice(&sum);
        i += 4;
    }
    for j in i..out.len() {
        let mut sum = x[j + ord];
        for k in 0..ord {
            sum += rev[k] * x[j + k];
        }
        out[j] = sum;
    }
}

// The history before this frame is supplied oldest first, so each delay
// line is contiguous. PLC consumes the output directly as its new history.
pub(super) fn celt_iir(samples: &mut [f32], den: &[f32; CELT_LPC_ORDER], history: &[f32]) {
    let ord = den.len();
    let mut rev = *den;
    rev.reverse();
    let mut y = [0.0; CELT_LPC_ORDER + MAX_FRAME + OVERLAP];
    for (dst, &sample) in y[..ord].iter_mut().zip(history) {
        *dst = -sample;
    }
    let mut i = 0;
    while i + 4 <= samples.len() {
        let mut sum = [samples[i], samples[i + 1], samples[i + 2], samples[i + 3]];
        xcorr_kernel(&rev, &y[i..], &mut sum);
        // The four correlations exclude feedback within this group.
        for j in 0..4 {
            for k in 0..j {
                sum[j] += y[i + ord + j - k - 1] * den[k];
            }
            y[i + ord + j] = -sum[j];
            samples[i + j] = sum[j];
        }
        i += 4;
    }
    for j in i..samples.len() {
        let mut sum = samples[j];
        for k in 0..ord {
            sum -= rev[k] * y[j + k];
        }
        y[j + ord] = sum;
        samples[j] = sum;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::celt::mode::Mode48;

    #[test]
    fn the_lpc_filters_invert_each_other() {
        let mut seed = 0x4152_0002u32;
        let mut signal = [0.0; CELT_LPC_ORDER + MAX_PERIOD];
        for i in 2..signal.len() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let drive = 0.25 * (seed as i32 as f32 / i32::MAX as f32);
            signal[i] = drive + 0.72 * signal[i - 1] - 0.38 * signal[i - 2];
        }
        let input = &signal[CELT_LPC_ORDER..];
        let mut ac = [0.0; CELT_LPC_ORDER + 1];
        celt_autocorr(input, &Mode48::get().window, &mut ac);
        ac[0] *= 1.0001;
        for (i, a) in ac.iter_mut().enumerate().skip(1) {
            *a -= *a * (0.008f32 * 0.008) * i as f32 * i as f32;
        }
        let mut lpc = [0.0; CELT_LPC_ORDER];
        celt_lpc(&ac, &mut lpc);

        // Directly solve the same positive-definite Yule–Walker system by
        // row elimination in f64, independently of the reflection recursion.
        let mut system = [[0.0; CELT_LPC_ORDER + 1]; CELT_LPC_ORDER];
        for (i, row) in system.iter_mut().enumerate() {
            for (j, v) in row[..CELT_LPC_ORDER].iter_mut().enumerate() {
                *v = f64::from(ac[i.abs_diff(j)]);
            }
            row[CELT_LPC_ORDER] = -f64::from(ac[i + 1]);
        }
        for k in 0..CELT_LPC_ORDER {
            let pivot = system[k][k];
            for v in &mut system[k][k..] {
                *v /= pivot;
            }
            let normalized = system[k];
            for (i, row) in system.iter_mut().enumerate() {
                if i != k {
                    let factor = row[k];
                    for j in k..=CELT_LPC_ORDER {
                        row[j] -= factor * normalized[j];
                    }
                }
            }
        }
        let mut max_gap = 0.0_f64;
        for (i, row) in system.iter().enumerate() {
            let gap = (f64::from(lpc[i]) - row[CELT_LPC_ORDER]).abs();
            assert!(gap <= 1e-5, "lag {} differs from direct solve by {gap}", i + 1);
            max_gap = max_gap.max(gap);
        }
        let mut filtered = [0.0; MAX_PERIOD];
        celt_fir(&signal, &lpc, &mut filtered);
        celt_iir(&mut filtered, &lpc, &signal[..CELT_LPC_ORDER]);
        let error = input.iter().zip(filtered).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        let other = lpc[2..].iter().map(|a| a.abs()).fold(0.0, f32::max);
        eprintln!("AR(2) fit {:?}, largest higher coefficient {other}, max direct-solve gap {max_gap:e}, round-trip peak error {error:e}", &lpc[..2]);
        assert!((lpc[0] + 0.72).abs() < 0.1, "first coefficient {}", lpc[0]);
        assert!((lpc[1] - 0.38).abs() < 0.1, "second coefficient {}", lpc[1]);
        assert!(error < 1e-3, "peak reconstruction error {error}");
    }
}
