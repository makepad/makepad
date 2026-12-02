/* Copyright (c) 2007-2008 CSIRO
   Copyright (c) 2007-2009 Xiph.Org Foundation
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
// Ported to Rust from libopus 1.5.2 celt/modes.c, rate.c, rate.h.

use super::cwrs::{get_required_bits, log2_frac};
use super::mdct::Mdct;
use super::rate::get_pulses;
use super::tables::{BAND_ALLOCATION, EBAND5MS, PREEMPH};
use std::sync::OnceLock;

pub(crate) const NB_BANDS: usize = 21;
pub(crate) const MAX_LM: usize = 3;
pub(crate) const OVERLAP: usize = 120;
pub(crate) const MAX_FINE_BITS: i32 = 8;
pub(crate) const FINE_OFFSET: i32 = 21;
pub(crate) const QTHETA_OFFSET: i32 = 4;
pub(crate) const QTHETA_OFFSET_TWOPHASE: i32 = 16;

pub(crate) struct PulseCache {
    pub(crate) index: [i16; (MAX_LM + 2) * NB_BANDS],
    pub(crate) bits: Vec<u8>,
    pub(crate) caps: [u8; (MAX_LM + 1) * 2 * NB_BANDS],
}

pub(crate) struct Mode48 {
    pub(crate) mdct: Mdct,
    pub(crate) bands: &'static [i16; NB_BANDS + 1],
    pub(crate) alloc_vectors: &'static [u8; 11 * NB_BANDS],
    pub(crate) preemph: [f32; 4],
    pub(crate) log_n: [i16; NB_BANDS],
    pub(crate) window: [f32; OVERLAP],
    pub(crate) cache: PulseCache,
}

impl Mode48 {
    pub(crate) fn get() -> &'static Self {
        static MODE: OnceLock<Mode48> = OnceLock::new();
        MODE.get_or_init(|| {
            let log_n =
                std::array::from_fn(|j| log2_frac((EBAND5MS[j + 1] - EBAND5MS[j]) as u32, 3));
            let window = std::array::from_fn(|i| {
                let half_pi = std::f64::consts::FRAC_PI_2;
                let sine = (half_pi * (i as f64 + 0.5) / OVERLAP as f64).sin();
                (half_pi * sine * sine).sin() as f32
            });
            Self {
                mdct: Mdct::new(),
                bands: &EBAND5MS,
                alloc_vectors: &BAND_ALLOCATION,
                preemph: PREEMPH,
                log_n,
                window,
                cache: compute_pulse_cache(&log_n),
            }
        })
    }

    pub(crate) fn width(&self, j: usize) -> i32 {
        i32::from(self.bands[j + 1] - self.bands[j])
    }
}

fn fits_in32(n: usize, k: usize) -> bool {
    const MAX_N: [usize; 15] = [
        32767, 32767, 32767, 1476, 283, 109, 60, 40, 29, 24, 20, 18, 16, 14, 13,
    ];
    const MAX_K: [usize; 15] = [
        32767, 32767, 32767, 32767, 1172, 238, 95, 53, 36, 27, 22, 18, 16, 15, 13,
    ];
    if n < 14 {
        k <= MAX_K[n]
    } else {
        k < 14 && n <= MAX_N[k]
    }
}

fn compute_pulse_cache(log_n: &[i16; NB_BANDS]) -> PulseCache {
    let mut cache = PulseCache {
        index: [-1; (MAX_LM + 2) * NB_BANDS],
        bits: Vec::new(),
        caps: [0; (MAX_LM + 1) * 2 * NB_BANDS],
    };
    // Each distinct width shares a single row. Scan in mode order so the
    // first occurrence fixes its byte offset in the compressed cache.
    let mut by_width =
        [-1i16; 1 + (((EBAND5MS[NB_BANDS] - EBAND5MS[NB_BANDS - 1]) as usize) << MAX_LM)];
    for i in 0..=MAX_LM + 1 {
        for j in 0..NB_BANDS {
            let n = (((EBAND5MS[j + 1] - EBAND5MS[j]) as usize) << i) >> 1;
            if n == 0 {
                continue;
            }
            if by_width[n] < 0 {
                by_width[n] = cache.bits.len() as i16;
                let mut max = 0;
                while max < 40 && fits_in32(n, get_pulses(max + 1)) {
                    max += 1;
                }
                let mut costs = [0; 129];
                get_required_bits(&mut costs[..=get_pulses(max)], n, 3);
                cache.bits.push(max as u8);
                for i in 1..=max {
                    cache.bits.push((costs[get_pulses(i)] - 1) as u8);
                }
            }
            cache.index[i * NB_BANDS + j] = by_width[n];
        }
    }
    for lm in 0..=MAX_LM as i32 {
        for channels in 1..=2 {
            for j in 0..NB_BANDS {
                let width = i32::from(EBAND5MS[j + 1] - EBAND5MS[j]);
                let size = width << lm;
                let max_bits = if size == 1 {
                    (channels * (1 + MAX_FINE_BITS)) << 3
                } else {
                    // Start at the lowest-level PVQ and add each split back.
                    let lm0 = if width > 2 {
                        -1
                    } else if width == 1 {
                        lm.min(1)
                    } else {
                        0
                    };
                    let mut n = (width << (lm0 + 1)) >> 1;
                    let row = cache.index[(lm0 + 1) as usize * NB_BANDS + j] as usize;
                    let mut max_bits = i32::from(cache.bits[row + cache.bits[row] as usize]) + 1;
                    for level in lm0..lm {
                        max_bits *= 2;
                        let offset = ((i32::from(log_n[j]) + (level << 3)) >> 1) - QTHETA_OFFSET;
                        let num = 459 * ((2 * n - 1) * offset + max_bits);
                        let den = ((2 * n - 1) << 9) - 459;
                        max_bits += ((num + den / 2) / den).min(57);
                        n *= 2;
                    }
                    if channels == 2 {
                        max_bits *= 2;
                        let (theta, weight, limit) = if n == 2 {
                            (QTHETA_OFFSET_TWOPHASE, 512, 64)
                        } else {
                            (QTHETA_OFFSET, 487, 61)
                        };
                        let offset = ((i32::from(log_n[j]) + (lm << 3)) >> 1) - theta;
                        let ndof = 2 * n - 1 - i32::from(n == 2);
                        let num = weight * (max_bits + ndof * offset);
                        let den = (ndof << 9) - weight;
                        max_bits += ((num + den / 2) / den).min(limit);
                    }
                    let ndof = channels * n + i32::from(channels == 2 && n > 2);
                    let mut offset = ((i32::from(log_n[j]) + (lm << 3)) >> 1) - FINE_OFFSET;
                    if n == 2 {
                        offset += 2;
                    }
                    let num = max_bits + ndof * offset;
                    let den = (ndof - 1) << 3;
                    let fine = ((num + den / 2) / den).min(MAX_FINE_BITS);
                    max_bits + ((channels * fine) << 3)
                };
                let cap = 4 * max_bits / (channels * size) - 64;
                debug_assert!((0..=255).contains(&cap));
                cache.caps[(2 * lm + channels - 1) as usize * NB_BANDS + j] = cap as u8;
            }
        }
    }
    cache
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_has_the_reference_shape() {
        let m = Mode48::get();
        assert_eq!(crate::RATE, 48000);
        assert_eq!((m.bands.len() - 1, m.bands[NB_BANDS]), (21, 100));
        assert_eq!(
            (
                m.window.len(),
                MAX_LM,
                1 << MAX_LM,
                crate::MAX_FRAME >> MAX_LM
            ),
            (120, 3, 8, 120)
        );
        assert_eq!((m.width(20), m.alloc_vectors.len() / NB_BANDS), (22, 11));
        assert_eq!(m.preemph, [0.85000610, 0.0, 1.0, 1.0]);
        assert_eq!((m.window[0], m.window[119]), (6.7286966e-05, 1.0));
        assert_eq!((m.log_n[0], m.log_n[20]), (0, 36));
        let c = &m.cache;
        assert_eq!((c.index.len(), c.bits.len(), c.caps.len()), (105, 392, 168));
        assert_eq!((c.index[0], c.index[104]), (-1, 387));
        assert_eq!((c.bits[0], c.bits[391]), (40, 234));
        assert_eq!((c.caps[0], c.caps[167]), (224, 40));
    }
}
