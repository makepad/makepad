/***********************************************************************
Copyright (c) 2006-2011, Skype Limited. All rights reserved.
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:
- Redistributions of source code must retain the above copyright notice,
this list of conditions and the following disclaimer.
- Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.
- Neither the name of Internet Society, IETF or IETF Trust, nor the
names of specific contributors, may be used to endorse or promote
products derived from this software without specific prior written
permission.
THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE
LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF
SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS
INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)
ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
POSSIBILITY OF SUCH DAMAGE.
***********************************************************************/
// Ported to Rust from libopus 1.5.2 silk/resampler.c, silk/resampler_private_IIR_FIR.c, silk/resampler_private_up2_HQ.c.

use super::macros::{rshift_round, sat16, smulwb};
use super::resampler_rom::*;

// The 48 kHz output column of delay_matrix_dec, for 8, 12 and 16 kHz.
pub(super) const DELAY_48: [usize; 3] = [0, 4, 7];
const FIR_ORDER: usize = 8;
const MAX_BATCH_MS: usize = 10;

#[derive(Clone, Default)]
pub(super) struct Resampler {
    rate_khz: usize,
    delay: usize,
    step_q16: usize,
    delay_buf: [i16; 16],
    iir: [i32; 6],
    fir: [i16; FIR_ORDER],
}

impl Resampler {
    pub(super) fn new(rate_khz: usize) -> Self {
        Self {
            rate_khz,
            delay: DELAY_48[(rate_khz - 8) / 4],
            // Smallest Q16 increment covering the doubled input rate.
            step_q16: (rate_khz << 17).div_ceil(48),
            ..Self::default()
        }
    }

    pub(super) fn process(&mut self, input: &[i16], out: &mut [i16]) -> usize {
        let first = self.rate_khz - self.delay;
        self.delay_buf[self.delay..self.rate_khz].copy_from_slice(&input[..first]);
        let initial = self.delay_buf;
        self.iir_fir(&initial[..self.rate_khz], &mut out[..48]);
        let end = input.len() - self.delay;
        let written = self.iir_fir(&input[first..end], &mut out[48..]);
        self.delay_buf[..self.delay].copy_from_slice(&input[end..]);
        48 + written
    }

    fn iir_fir(&mut self, input: &[i16], out: &mut [i16]) -> usize {
        let mut buffer = [0; 2 * 16 * MAX_BATCH_MS + FIR_ORDER];
        let mut written = 0;
        for batch in input.chunks(self.rate_khz * MAX_BATCH_MS) {
            buffer[..FIR_ORDER].copy_from_slice(&self.fir);
            for (pair, &input) in buffer[FIR_ORDER..].chunks_exact_mut(2).zip(batch) {
                for (phase, coefs) in [RESAMPLER_UP2_HQ_0, RESAMPLER_UP2_HQ_1].iter().enumerate() {
                    let mut value = i32::from(input) << 10;
                    for (j, &coef) in coefs.iter().enumerate() {
                        let memory = &mut self.iir[phase * 3 + j];
                        let diff = value - *memory;
                        let mut x = smulwb(diff, i32::from(coef));
                        if j == 2 {
                            x += diff;
                        }
                        let next = *memory + x;
                        *memory = value + x;
                        value = next;
                    }
                    pair[phase] = sat16(rshift_round(value, 10));
                }
            }
            for pos in (0..batch.len() << 17).step_by(self.step_q16) {
                let phase = ((pos & 65535) * 12) >> 16;
                let samples = &buffer[pos >> 16..];
                let mut sum = 0;
                for j in 0..4 {
                    sum += i32::from(samples[j]) * i32::from(RESAMPLER_FRAC_FIR_12[phase][j]);
                    sum +=
                        i32::from(samples[7 - j]) * i32::from(RESAMPLER_FRAC_FIR_12[11 - phase][j]);
                }
                out[written] = sat16(rshift_round(sum, 15));
                written += 1;
            }
            self.fir
                .copy_from_slice(&buffer[2 * batch.len()..2 * batch.len() + FIR_ORDER]);
        }
        written
    }
}
