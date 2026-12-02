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
// Ported to Rust from libopus 1.5.2 celt/quant_bands.c, mathops.h.

use super::mode::{MAX_FINE_BITS, NB_BANDS};
use super::tables::{BETA_COEF, BETA_INTRA, E_MEANS, E_PROB_MODEL, PRED_COEF, SMALL_ENERGY_ICDF};
use crate::range::{RangeDecoder, RangeEncoder};

pub(crate) fn amp2_log2(
    eff_end: usize,
    end: usize,
    band_e: &[f32],
    band_log_e: &mut [f32],
    channels: usize,
) {
    for c in 0..channels {
        let base = c * NB_BANDS;
        for i in 0..eff_end {
            let log = std::f64::consts::LOG2_E * f64::from(band_e[base + i]).ln();
            band_log_e[base + i] = log as f32 - E_MEANS[i];
        }
        band_log_e[base + eff_end..base + end].fill(-14.0);
    }
}

fn loss_distortion(
    energies: &[f32],
    old: &[f32],
    start: usize,
    end: usize,
    channels: usize,
) -> f32 {
    let mut dist = 0.0;
    for c in 0..channels {
        for i in start..end {
            let j = c * NB_BANDS + i;
            let d = energies[j] - old[j];
            dist += d * d;
        }
    }
    dist.min(200.0)
}

fn coefficients(lm: usize, intra: bool) -> (f32, f32) {
    if intra {
        (0.0, BETA_INTRA)
    } else {
        (PRED_COEF[lm], BETA_COEF[lm])
    }
}

fn update_prediction(old: &mut f32, prev: &mut f32, coef: f32, beta: f32, qi: i32) {
    let q = qi as f32;
    *old = coef * old.max(-9.0) + *prev + q;
    *prev = *prev + q - beta * q;
}

fn quant_coarse_energy_impl(
    start: usize,
    end: usize,
    energies: &[f32],
    old: &mut [f32],
    budget: i32,
    error: &mut [f32],
    enc: &mut RangeEncoder<'_>,
    channels: usize,
    lm: usize,
    intra: bool,
    max_decay: f32,
    lfe: bool,
) -> i32 {
    if enc.tell() + 3 <= budget {
        enc.bit_logp(intra, 3);
    }
    let (coef, beta) = coefficients(lm, intra);
    let model = &E_PROB_MODEL[lm][usize::from(intra)];
    let mut prev = [0.0; 2];
    let mut badness = 0;
    for i in start..end {
        for c in 0..channels {
            let j = c * NB_BANDS + i;
            let x = energies[j];
            let f = x - coef * old[j].max(-9.0) - prev[c];
            let mut qi = (0.5 + f).floor() as i32;
            let decay_bound = old[j].max(-28.0) - max_decay;
            if qi < 0 && x < decay_bound {
                qi = (qi + (decay_bound - x) as i32).min(0);
            }
            let qi0 = qi;
            let remaining = budget - enc.tell();
            let bits_left = remaining - 3 * (channels * (end - i)) as i32;
            if i != start && bits_left < 30 {
                if bits_left < 24 {
                    qi = qi.min(1);
                }
                if bits_left < 16 {
                    qi = qi.max(-1);
                }
            }
            if lfe && i >= 2 {
                qi = qi.min(0);
            }
            if remaining >= 15 {
                let pi = 2 * i.min(20);
                qi = enc.laplace_encode(
                    qi,
                    u32::from(model[pi]) << 7,
                    u32::from(model[pi + 1]) << 6,
                );
            } else if remaining >= 2 {
                qi = qi.clamp(-1, 1);
                let symbol = (2 * qi) ^ -i32::from(qi < 0);
                enc.icdf(symbol as usize, &SMALL_ENERGY_ICDF, 2);
            } else if remaining >= 1 {
                qi = qi.min(0);
                enc.bit_logp(qi != 0, 1);
            } else {
                qi = -1;
            }
            error[j] = f - qi as f32;
            badness += (qi0 - qi).abs();
            update_prediction(&mut old[j], &mut prev[c], coef, beta, qi);
        }
    }
    if lfe {
        0
    } else {
        badness
    }
}

pub(crate) fn quant_coarse_energy(
    start: usize,
    end: usize,
    eff_end: usize,
    energies: &[f32],
    old: &mut [f32],
    budget: i32,
    error: &mut [f32],
    enc: &mut RangeEncoder<'_>,
    channels: usize,
    lm: usize,
    available_bytes: usize,
    force_intra: bool,
    delayed_intra: &mut f32,
    two_pass: bool,
    loss_rate: i32,
    lfe: bool,
) {
    let mut intra = force_intra
        || (!two_pass
            && *delayed_intra > (2 * channels * (end - start)) as f32
            && available_bytes > (end - start) * channels);
    let intra_bias =
        (budget as f32 * *delayed_intra * loss_rate as f32 / (channels * 512) as f32) as i32;
    let distortion = loss_distortion(energies, old, start, eff_end, channels);
    let can_signal = enc.tell() + 3 <= budget;
    intra &= can_signal;
    let two_pass = two_pass && can_signal;
    let mut max_decay = 16.0_f32;
    if end - start > 10 {
        max_decay = max_decay.min(0.125 * available_bytes as f32);
    }
    if lfe {
        max_decay = 3.0;
    }

    if two_pass && !intra {
        let start_state = enc.state();
        let from = enc.bytes_used();
        let active = channels * NB_BANDS;
        let mut intra_old = [0.0; 2 * NB_BANDS];
        let mut intra_error = [0.0; 2 * NB_BANDS];
        intra_old[..active].copy_from_slice(&old[..active]);
        let badness1 = quant_coarse_energy_impl(
            start,
            end,
            energies,
            &mut intra_old,
            budget,
            &mut intra_error,
            enc,
            channels,
            lm,
            true,
            max_decay,
            lfe,
        );
        let intra_state = enc.state();
        let tell_intra = enc.tell_frac() as i32;
        let span = enc.front(from, enc.bytes_used());
        let count = span.len();
        let mut intra_bytes = [0u8; 1275];
        intra_bytes[..count].copy_from_slice(span);

        enc.set_state(start_state);
        let badness2 = quant_coarse_energy_impl(
            start, end, energies, old, budget, error, enc, channels, lm, false, max_decay, lfe,
        );
        if badness1 < badness2
            || (badness1 == badness2 && enc.tell_frac() as i32 + intra_bias > tell_intra)
        {
            enc.set_state(intra_state);
            enc.write_front(from, &intra_bytes[..count]);
            old[..active].copy_from_slice(&intra_old[..active]);
            for c in 0..channels {
                let bands = c * NB_BANDS + start..c * NB_BANDS + end;
                error[bands.clone()].copy_from_slice(&intra_error[bands]);
            }
            intra = true;
        }
    } else {
        quant_coarse_energy_impl(
            start, end, energies, old, budget, error, enc, channels, lm, intra, max_decay, lfe,
        );
    }
    *delayed_intra = if intra {
        distortion
    } else {
        PRED_COEF[lm] * PRED_COEF[lm] * *delayed_intra + distortion
    };
}

// The caller consumes the intra flag before this pass (as in celt_decode_with_ec).
pub(crate) fn unquant_coarse_energy(
    start: usize,
    end: usize,
    old: &mut [f32],
    intra: bool,
    dec: &mut RangeDecoder<'_>,
    channels: usize,
    lm: usize,
) {
    let (coef, beta) = coefficients(lm, intra);
    let model = &E_PROB_MODEL[lm][usize::from(intra)];
    let budget = dec.storage() as i32 * 8;
    let mut prev = [0.0; 2];
    for i in start..end {
        for c in 0..channels {
            let remaining = budget - dec.tell();
            let qi = if remaining >= 15 {
                let pi = 2 * i.min(20);
                dec.laplace_decode(u32::from(model[pi]) << 7, u32::from(model[pi + 1]) << 6)
            } else if remaining >= 2 {
                let s = dec.icdf(&SMALL_ENERGY_ICDF, 2) as i32;
                (s >> 1) ^ -(s & 1)
            } else if remaining >= 1 {
                -i32::from(dec.bit_logp(1))
            } else {
                -1
            };
            update_prediction(&mut old[c * NB_BANDS + i], &mut prev[c], coef, beta, qi);
        }
    }
}

fn fine_offset(q: u32, bits: i32) -> f32 {
    (q as f32 + 0.5) * (1 << (14 - bits)) as f32 * (1.0 / 16384.0) - 0.5
}

pub(crate) fn quant_fine_energy(
    start: usize,
    end: usize,
    old: &mut [f32],
    error: &mut [f32],
    fine_quant: &[i32],
    enc: &mut RangeEncoder<'_>,
    channels: usize,
) {
    for i in start..end {
        let bits = fine_quant[i];
        if bits <= 0 {
            continue;
        }
        let frac = 1 << bits;
        for c in 0..channels {
            let j = c * NB_BANDS + i;
            let q = (((error[j] + 0.5) * frac as f32).floor() as i32).clamp(0, frac - 1) as u32;
            enc.bits(q, bits as u32);
            let offset = fine_offset(q, bits);
            old[j] += offset;
            error[j] -= offset;
        }
    }
}

pub(crate) fn unquant_fine_energy(
    start: usize,
    end: usize,
    old: &mut [f32],
    fine_quant: &[i32],
    dec: &mut RangeDecoder<'_>,
    channels: usize,
) {
    for i in start..end {
        let bits = fine_quant[i];
        if bits <= 0 {
            continue;
        }
        for c in 0..channels {
            old[c * NB_BANDS + i] += fine_offset(dec.bits(bits as u32), bits);
        }
    }
}

fn finalise(
    start: usize,
    end: usize,
    fine_quant: &[i32],
    priority: &[i32],
    mut bits_left: i32,
    channels: usize,
    mut refine: impl FnMut(usize, f32),
) {
    for prio in 0..2 {
        for i in start..end {
            if bits_left < channels as i32 {
                return;
            }
            let bits = fine_quant[i];
            if bits >= MAX_FINE_BITS || priority[i] != prio {
                continue;
            }
            let scale = (1 << (14 - bits - 1)) as f32 * (1.0 / 16384.0);
            for c in 0..channels {
                refine(c * NB_BANDS + i, scale);
            }
            bits_left -= channels as i32;
        }
    }
}

pub(crate) fn quant_energy_finalise(
    start: usize,
    end: usize,
    old: &mut [f32],
    error: &mut [f32],
    fine_quant: &[i32],
    priority: &[i32],
    bits_left: i32,
    enc: &mut RangeEncoder<'_>,
    channels: usize,
) {
    finalise(
        start,
        end,
        fine_quant,
        priority,
        bits_left,
        channels,
        |j, scale| {
            let q = if error[j] < 0.0 { 0 } else { 1 };
            enc.bits(q, 1);
            let offset = (q as f32 - 0.5) * scale;
            old[j] += offset;
            error[j] -= offset;
        },
    );
}

pub(crate) fn unquant_energy_finalise(
    start: usize,
    end: usize,
    old: &mut [f32],
    fine_quant: &[i32],
    priority: &[i32],
    bits_left: i32,
    dec: &mut RangeDecoder<'_>,
    channels: usize,
) {
    finalise(
        start,
        end,
        fine_quant,
        priority,
        bits_left,
        channels,
        |j, scale| {
            old[j] += (dec.bits(1) as f32 - 0.5) * scale;
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energies_round_trip() {
        let band_e = [4.0; 2 * NB_BANDS];
        let mut logs = [123.0; 2 * NB_BANDS];
        amp2_log2(18, 20, &band_e, &mut logs, 2);
        for c in 0..2 {
            for i in 0..18 {
                assert_eq!(logs[c * NB_BANDS + i], 2.0 - E_MEANS[i]);
            }
            assert_eq!(
                &logs[c * NB_BANDS + 18..c * NB_BANDS + 21],
                &[-14.0, -14.0, 123.0]
            );
        }

        for lm in [2, 3] {
            for channels in [1, 2] {
                let initial: [f32; 2 * NB_BANDS] = std::array::from_fn(|j| {
                    if j % 2 == 0 {
                        12.0 + (j % 5) as f32
                    } else {
                        -8.5
                    }
                });
                for want_intra in [false, true] {
                    let input: [f32; 2 * NB_BANDS] = std::array::from_fn(|j| {
                        let predicted = if want_intra {
                            0.0
                        } else {
                            PRED_COEF[lm] * initial[j]
                        };
                        predicted + ((j % 7) as f32 - 3.0) / 8.0
                    });
                    let fine_quant: [i32; NB_BANDS] = std::array::from_fn(|i| i as i32 % 9);
                    let priority: [i32; NB_BANDS] = std::array::from_fn(|i| (i % 2) as i32);
                    let mut straight = [0; 128];
                    let mut trial = [0; 128];
                    let mut expected_range = 0;
                    for two_pass in [false, true] {
                        let packet = if two_pass { &mut trial } else { &mut straight };
                        let mut enc = RangeEncoder::new(packet);
                        for i in 0..12 {
                            enc.uint(i, 31);
                        }
                        let start_byte = enc.bytes_used();
                        let mut old = initial;
                        let mut error = [0.0; 2 * NB_BANDS];
                        let mut delayed = 0.0;
                        quant_coarse_energy(
                            0,
                            NB_BANDS,
                            NB_BANDS,
                            &input,
                            &mut old,
                            1024,
                            &mut error,
                            &mut enc,
                            channels,
                            lm,
                            128,
                            !two_pass && want_intra,
                            &mut delayed,
                            two_pass,
                            0,
                            false,
                        );
                        assert!(
                            enc.bytes_used() > start_byte,
                            "trial must produce front bytes"
                        );
                        let coarse = old;
                        let coarse_tell = enc.tell_frac();
                        quant_fine_energy(
                            0,
                            NB_BANDS,
                            &mut old,
                            &mut error,
                            &fine_quant,
                            &mut enc,
                            channels,
                        );
                        let fine = old;
                        // Enough for both priority groups, short of refining every band.
                        let left = 12 * channels as i32;
                        quant_energy_finalise(
                            0,
                            NB_BANDS,
                            &mut old,
                            &mut error,
                            &fine_quant,
                            &priority,
                            left,
                            &mut enc,
                            channels,
                        );
                        let rng = enc.rng();
                        enc.done();
                        assert!(!enc.error());

                        let mut dec = RangeDecoder::new(packet);
                        for i in 0..12 {
                            assert_eq!(dec.uint(31), i);
                        }
                        let intra = dec.bit_logp(3);
                        assert_eq!(
                            intra, want_intra,
                            "LM={lm}, C={channels}, two_pass={two_pass}"
                        );
                        let mut decoded = initial;
                        unquant_coarse_energy(
                            0,
                            NB_BANDS,
                            &mut decoded,
                            intra,
                            &mut dec,
                            channels,
                            lm,
                        );
                        assert_eq!(decoded, coarse);
                        assert_eq!(dec.tell_frac(), coarse_tell);
                        unquant_fine_energy(
                            0,
                            NB_BANDS,
                            &mut decoded,
                            &fine_quant,
                            &mut dec,
                            channels,
                        );
                        assert_eq!(decoded, fine);
                        unquant_energy_finalise(
                            0,
                            NB_BANDS,
                            &mut decoded,
                            &fine_quant,
                            &priority,
                            left,
                            &mut dec,
                            channels,
                        );
                        assert_eq!(decoded, old);
                        assert_eq!(dec.rng(), rng);
                        assert!(!dec.error());
                        if two_pass {
                            assert_eq!(rng, expected_range);
                        } else {
                            expected_range = rng;
                        }
                    }
                    assert_eq!(trial, straight, "saved trial must match a single pass");
                }
            }
        }
        // Put the first band at each of the budget transitions, including the
        // unsignalled inter fallback. Start above band zero as a hybrid caller can.
        for remaining in [0, 1, 2, 3, 14, 15, 16, 24] {
            let mut packet = [0; 4];
            let mut enc = RangeEncoder::new(&mut packet);
            let prefix = 31 - remaining;
            enc.bits(0, 16.min(prefix));
            if prefix > 16 {
                enc.bits(0, prefix - 16);
            }
            let mut old = [0.0; NB_BANDS];
            let mut error = [0.0; NB_BANDS];
            quant_coarse_energy(
                6,
                NB_BANDS,
                NB_BANDS,
                &[0.5; NB_BANDS],
                &mut old,
                32,
                &mut error,
                &mut enc,
                1,
                2,
                4,
                true,
                &mut 0.0,
                true,
                0,
                true,
            );
            enc.done();
            assert!(!enc.error());
            let mut dec = RangeDecoder::new(&packet);
            dec.bits(16.min(prefix));
            if prefix > 16 {
                dec.bits(prefix - 16);
            }
            let intra = remaining >= 3 && dec.bit_logp(3);
            let mut decoded = [0.0; NB_BANDS];
            unquant_coarse_energy(6, NB_BANDS, &mut decoded, intra, &mut dec, 1, 2);
            assert_eq!(decoded, old, "{remaining} bits left");
        }
    }
}
