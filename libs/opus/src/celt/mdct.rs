/* Copyright (c) 2007-2008 CSIRO
   Copyright (c) 2007-2008 Xiph.Org Foundation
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
// Ported to Rust from libopus 1.5.2 celt/mdct.c.

use super::fft::{compute_twiddles, Complex, FftState};
use super::mode::MAX_LM;
use crate::MAX_FRAME;

const NFFT: usize = MAX_FRAME / 2;

pub(crate) struct Mdct {
    pub(crate) fft: [FftState; MAX_LM + 1],
    pub(crate) twiddles: [Complex; NFFT],
    pub(crate) trig: Vec<f32>,
}

impl Mdct {
    pub(crate) fn new() -> Self {
        let fft = std::array::from_fn(|shift| {
            FftState::new(NFFT >> shift, if shift == 0 { -1 } else { shift as i32 })
        });
        let mut trig = Vec::with_capacity(2 * MAX_FRAME - (MAX_FRAME >> MAX_LM));
        // In mathops.h PI is a float. Only the product with (i + .125)
        // promotes the angle to double.
        let tau = f64::from(std::f32::consts::TAU);
        for shift in 0..=MAX_LM {
            let n = 2 * MAX_FRAME >> shift;
            for i in 0..n / 2 {
                trig.push((tau * (i as f64 + 0.125) / n as f64).cos() as f32);
            }
        }
        Self {
            fft,
            twiddles: compute_twiddles(),
            trig,
        }
    }

    fn trig_for_shift(&self, shift: usize) -> &[f32] {
        let n = 2 * MAX_FRAME >> shift;
        let offset = 2 * MAX_FRAME - n;
        &self.trig[offset..offset + n / 2]
    }

    /// Analyse one hop plus the overlap. A stride above one interleaves short blocks.
    pub(crate) fn clt_mdct_forward(
        &self,
        input: &[f32],
        out: &mut [f32],
        window: &[f32],
        shift: usize,
        stride: usize,
    ) {
        let st = &self.fft[shift];
        let n4 = st.nfft;
        let n2 = 2 * n4;
        let t = self.trig_for_shift(shift);
        let overlap = window.len();
        let edge = overlap.div_ceil(4);
        let mut work = [Complex::default(); NFFT];
        for i in 0..n4 {
            let left = overlap / 2 + 2 * i;
            let right = overlap / 2 + n2 - 1 - 2 * i;
            let (re, im) = if i < edge {
                let w1 = window[overlap / 2 + 2 * i];
                let w2 = window[overlap / 2 - 1 - 2 * i];
                (
                    w2 * input[left + n2] + w1 * input[right],
                    w1 * input[left] - w2 * input[right - n2],
                )
            } else if i < n4 - edge {
                (input[right], input[left])
            } else {
                let j = 2 * (i - (n4 - edge));
                let w1 = window[j];
                let w2 = window[overlap - 1 - j];
                (
                    -(w1 * input[left - n2]) + w2 * input[right],
                    w2 * input[left] + w1 * input[right + n2],
                )
            };
            let yr = re * t[i] - im * t[n4 + i];
            let yi = im * t[i] + re * t[n4 + i];
            work[st.bitrev[i]] = Complex::new(st.scale * yr, st.scale * yi);
        }
        st.opus_fft_impl(&mut work, &self.twiddles);
        for (i, x) in work[..n4].iter().enumerate() {
            out[2 * i * stride] = x.i * t[n4 + i] - x.r * t[i];
            out[(n2 - 1 - 2 * i) * stride] = x.r * t[n4 + i] + x.i * t[i];
        }
    }

    /// The first half-overlap in out holds the previous hop's synthesis tail.
    pub(crate) fn clt_mdct_backward(
        &self,
        input: &[f32],
        out: &mut [f32],
        window: &[f32],
        shift: usize,
        stride: usize,
    ) {
        let st = &self.fft[shift];
        let n4 = st.nfft;
        let n2 = 2 * n4;
        let t = self.trig_for_shift(shift);
        let overlap = window.len();
        let mut work = [Complex::default(); NFFT];
        for i in 0..n4 {
            let x1 = input[2 * i * stride];
            let x2 = input[(n2 - 1 - 2 * i) * stride];
            let yr = x2 * t[i] + x1 * t[n4 + i];
            let yi = x1 * t[i] - x2 * t[n4 + i];
            work[st.bitrev[i]] = Complex::new(yi, yr);
        }
        st.opus_fft_impl(&mut work, &self.twiddles);
        // Separate complex storage avoids reinterpreting the scalar output.
        for (i, x) in work[..n4].iter().enumerate() {
            out[overlap / 2 + 2 * i] = x.i * t[i] + x.r * t[n4 + i];
            out[overlap / 2 + n2 - 1 - 2 * i] = x.i * t[n4 + i] - x.r * t[i];
        }
        for i in 0..overlap / 2 {
            let j = overlap - 1 - i;
            let (x1, x2) = (out[j], out[i]);
            out[i] = window[j] * x2 - window[i] * x1;
            out[j] = window[i] * x2 + window[j] * x1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::celt::mode::{Mode48, OVERLAP};

    #[test]
    fn the_mdct_inverts() {
        let mode = Mode48::get();
        let mdct = &mode.mdct;
        let mut seed = 0xa63b102fu32;
        let mut sample = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed as i32 as f32) / 2147483648.0
        };
        for (shift, fft) in mdct.fft.iter().enumerate() {
            let n = fft.nfft;
            let input: Vec<_> = (0..n).map(|_| Complex::new(sample(), sample())).collect();
            let mut freq = vec![Complex::default(); n];
            fft.opus_fft_c(&input, &mut freq, &mdct.twiddles);
            let roots: Vec<_> = (0..n)
                .map(|k| {
                    let angle = -std::f64::consts::TAU * k as f64 / n as f64;
                    angle.sin_cos()
                })
                .collect();
            for (k, actual) in freq.iter().enumerate() {
                let (mut re, mut im) = (0.0, 0.0);
                for (j, x) in input.iter().enumerate() {
                    let (sin, cos) = roots[(j * k) % n];
                    re += f64::from(x.r) * cos - f64::from(x.i) * sin;
                    im += f64::from(x.r) * sin + f64::from(x.i) * cos;
                }
                re /= n as f64;
                im /= n as f64;
                let err = (f64::from(actual.r) - re).hypot(f64::from(actual.i) - im);
                assert!(err <= 1e-4 * re.hypot(im), "FFT {n} bin {k}: {err}");
            }

            let hop = 2 * n;
            let stride = 1 << shift;
            let mut signal = vec![0.0; 3 * hop + OVERLAP];
            for x in &mut signal[OVERLAP..3 * hop] {
                *x = sample();
            }
            let mut coefficients = vec![0.0; hop * stride];
            let mut restored = vec![0.0; 3 * hop + OVERLAP / 2];
            for frame in 0..3 {
                let start = frame * hop;
                let offset = frame % stride;
                mdct.clt_mdct_forward(
                    &signal[start..],
                    &mut coefficients[offset..],
                    &mode.window,
                    shift,
                    stride,
                );
                mdct.clt_mdct_backward(
                    &coefficients[offset..],
                    &mut restored[start..],
                    &mode.window,
                    shift,
                    stride,
                );
            }
            for i in 0..3 * hop {
                assert!(
                    (restored[i] - signal[i]).abs() < 1e-4,
                    "MDCT shift {shift} sample {i}"
                );
            }
        }
    }
}
