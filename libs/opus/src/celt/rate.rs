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
// Ported to Rust from libopus 1.5.2 celt/rate.c, rate.h, celt.c.

use super::mode::{Mode48, FINE_OFFSET, MAX_FINE_BITS, NB_BANDS};
use super::tables::LOG2_FRAC_TABLE;
use crate::range::Coder;

pub(crate) fn get_pulses(i: usize) -> usize {
    if i < 8 {
        i
    } else {
        (8 + (i & 7)) << ((i >> 3) - 1)
    }
}

fn pulse_row(m: &Mode48, band: usize, lm: i32) -> &[u8] {
    let row = m.cache.index[(lm + 1) as usize * NB_BANDS + band];
    &m.cache.bits[row as usize..]
}

pub(crate) fn bits2pulses(m: &Mode48, band: usize, lm: i32, bits: i32) -> usize {
    let row = pulse_row(m, band, lm);
    let bits = bits - 1;
    let mut lo = 0;
    let mut hi = row[0] as usize;
    for _ in 0..6 {
        let mid = (lo + hi + 1) >> 1;
        if i32::from(row[mid]) >= bits {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let low_cost = if lo == 0 { -1 } else { i32::from(row[lo]) };
    if bits - low_cost <= i32::from(row[hi]) - bits {
        lo
    } else {
        hi
    }
}

pub(crate) fn pulses2bits(m: &Mode48, band: usize, lm: i32, pulses: usize) -> i32 {
    if pulses == 0 {
        0
    } else {
        i32::from(pulse_row(m, band, lm)[pulses]) + 1
    }
}

pub(crate) fn init_caps(m: &Mode48, lm: usize, channels: usize) -> [i32; NB_BANDS] {
    std::array::from_fn(|j| {
        let n = m.width(j) << lm;
        let cap = m.cache.caps[(2 * lm + channels - 1) * NB_BANDS + j];
        ((i32::from(cap) + 64) * channels as i32 * n) >> 2
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Allocation {
    pub(crate) coded_bands: usize,
    pub(crate) intensity: usize,
    pub(crate) dual_stereo: bool,
    pub(crate) balance: i32,
    // PVQ budget in eighths of a bit, fine energy in whole bits per channel.
    pub(crate) pulses: [i32; NB_BANDS],
    pub(crate) fine_quant: [i32; NB_BANDS],
    pub(crate) fine_priority: [i32; NB_BANDS],
}

// While scanning downward, a band above threshold unlocks lower bands.
// Until then each band can spend at most one fine energy bit per channel.
fn threshold_bits(bits: i32, threshold: i32, floor: i32, cap: i32, unlocked: &mut bool) -> i32 {
    if bits >= threshold || *unlocked {
        *unlocked = true;
        bits.min(cap)
    } else if bits >= floor {
        floor
    } else {
        0
    }
}

pub(crate) fn clt_compute_allocation(
    m: &Mode48,
    start: usize,
    end: usize,
    offsets: &[i32],
    cap: &[i32],
    alloc_trim: i32,
    intensity: usize,
    dual_stereo: bool,
    total: i32,
    channels: usize,
    lm: usize,
    mut coder: Coder<'_, '_>,
    prev: usize,
    signal_bandwidth: usize,
) -> Allocation {
    let c = channels as i32;
    let mut total = total.max(0);
    let skip_rsv = if total >= 8 { 8 } else { 0 };
    total -= skip_rsv;
    let mut intensity_rsv = 0;
    let mut dual_rsv = 0;
    if c == 2 {
        let needed = i32::from(LOG2_FRAC_TABLE[end - start]);
        if needed <= total {
            intensity_rsv = needed;
            total -= needed;
            dual_rsv = if total >= 8 { 8 } else { 0 };
            total -= dual_rsv;
        }
    }

    let mut thresh = [0; NB_BANDS];
    let mut trim = [0; NB_BANDS];
    for j in start..end {
        let n = m.width(j);
        thresh[j] = (c << 3).max(((3 * n) << (lm + 3)) >> 4);
        trim[j] =
            (c * n * (alloc_trim - 5 - lm as i32) * (end - j - 1) as i32 * (1 << (lm + 3))) >> 6;
        if n << lm == 1 {
            trim[j] -= c << 3;
        }
    }
    let vector_bits = |i: usize, j: usize| {
        let bits = if i == m.alloc_vectors.len() / NB_BANDS {
            cap[j]
        } else {
            ((c * m.width(j) * i32::from(m.alloc_vectors[i * NB_BANDS + j])) << lm) >> 2
        };
        if bits > 0 {
            (bits + trim[j]).max(0)
        } else {
            bits
        }
    };

    // Bracket total between two allocation vectors.
    let mut lo = 1;
    let mut hi = m.alloc_vectors.len() / NB_BANDS - 1;
    while lo <= hi {
        let mid = (lo + hi) >> 1;
        let mut sum = 0;
        let mut unlocked = false;
        for j in (start..end).rev() {
            let bits = vector_bits(mid, j) + offsets[j];
            sum += threshold_bits(bits, thresh[j], c << 3, cap[j], &mut unlocked);
        }
        if sum > total {
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }

    let mut bits1 = [0; NB_BANDS];
    let mut delta = [0; NB_BANDS];
    let mut skip_start = start;
    for j in start..end {
        bits1[j] = vector_bits(lo - 1, j);
        if lo > 1 {
            bits1[j] += offsets[j];
        }
        delta[j] = (vector_bits(lo, j) + offsets[j] - bits1[j]).max(0);
        if offsets[j] > 0 {
            skip_start = j;
        }
    }

    interp_bits2pulses(
        m,
        start,
        end,
        skip_start,
        &bits1,
        &delta,
        &thresh,
        cap,
        total,
        skip_rsv,
        intensity,
        intensity_rsv,
        dual_stereo,
        dual_rsv,
        c,
        lm,
        &mut coder,
        prev,
        signal_bandwidth,
    )
}

fn interp_bits2pulses(
    m: &Mode48,
    start: usize,
    end: usize,
    skip_start: usize,
    bits1: &[i32],
    delta: &[i32],
    thresh: &[i32],
    cap: &[i32],
    mut total: i32,
    skip_rsv: i32,
    mut intensity: usize,
    mut intensity_rsv: i32,
    mut dual_stereo: bool,
    mut dual_rsv: i32,
    c: i32,
    lm: usize,
    coder: &mut Coder<'_, '_>,
    prev: usize,
    signal_bandwidth: usize,
) -> Allocation {
    let floor = c << 3;
    let mut lo = 0;
    let mut hi = 64;
    for _ in 0..6 {
        let mid = (lo + hi) >> 1;
        let mut sum = 0;
        let mut unlocked = false;
        for j in (start..end).rev() {
            let bits = bits1[j] + ((mid * delta[j]) >> 6);
            sum += threshold_bits(bits, thresh[j], floor, cap[j], &mut unlocked);
        }
        if sum > total {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let mut bits = [0; NB_BANDS];
    let mut sum = 0;
    let mut unlocked = false;
    for j in (start..end).rev() {
        bits[j] = threshold_bits(
            bits1[j] + ((lo * delta[j]) >> 6),
            thresh[j],
            floor,
            cap[j],
            &mut unlocked,
        )
        .min(cap[j]);
        sum += bits[j];
    }

    let mut coded_bands = end;
    loop {
        let j = coded_bands - 1;
        if j <= skip_start {
            total += skip_rsv;
            break;
        }
        let left = total - sum;
        let width = m.width(j);
        let count = i32::from(m.bands[coded_bands] - m.bands[start]);
        let rem = (left % count - i32::from(m.bands[j] - m.bands[start])).max(0);
        let mut band_bits = bits[j] + left / count * width + rem;
        if band_bits >= thresh[j].max(floor + 8) {
            let keep = match coder {
                Coder::Enc(enc) => {
                    let depth = if coded_bands <= 17 {
                        0
                    } else if j < prev {
                        7
                    } else {
                        9
                    };
                    let keep = coded_bands <= start + 2
                        || (band_bits > ((depth * width) << (lm + 3)) >> 4
                            && j <= signal_bandwidth);
                    enc.bit_logp(keep, 1);
                    keep
                }
                Coder::Dec(dec) => dec.bit_logp(1),
            };
            if keep {
                break;
            }
            sum += 8;
            band_bits -= 8;
        }
        sum -= bits[j] + intensity_rsv;
        if intensity_rsv > 0 {
            intensity_rsv = i32::from(LOG2_FRAC_TABLE[j - start]);
        }
        bits[j] = if band_bits >= floor { floor } else { 0 };
        sum += intensity_rsv + bits[j];
        coded_bands -= 1;
    }

    if intensity_rsv > 0 {
        let count = (coded_bands + 1 - start) as u32;
        match coder {
            Coder::Enc(enc) => {
                intensity = intensity.min(coded_bands);
                enc.uint((intensity - start) as u32, count);
            }
            Coder::Dec(dec) => intensity = start + dec.uint(count) as usize,
        }
    } else {
        intensity = 0;
    }
    if intensity <= start {
        total += dual_rsv;
        dual_rsv = 0;
    }
    if dual_rsv > 0 {
        match coder {
            Coder::Enc(enc) => enc.bit_logp(dual_stereo, 1),
            Coder::Dec(dec) => dual_stereo = dec.bit_logp(1),
        }
    } else {
        dual_stereo = false;
    }

    let count = i32::from(m.bands[coded_bands] - m.bands[start]);
    let per_coeff = (total - sum) / count;
    let mut left = (total - sum) % count;
    for j in start..coded_bands {
        let width = m.width(j);
        let extra = left.min(width);
        bits[j] += per_coeff * width + extra;
        left -= extra;
    }
    let stereo = i32::from(c == 2);
    let mut fine_quant = [0; NB_BANDS];
    let mut fine_priority = [0; NB_BANDS];
    let mut balance = 0;
    for j in start..coded_bands {
        let n = m.width(j) << lm;
        let available = bits[j] + balance;
        let mut excess;
        if n > 1 {
            excess = (available - cap[j]).max(0);
            bits[j] = available - excess;
            let den = c * n + i32::from(c == 2 && n > 2 && !dual_stereo && j < intensity);
            let n_log_n = den * (i32::from(m.log_n[j]) + ((lm as i32) << 3));
            let mut offset = (n_log_n >> 1) - den * FINE_OFFSET;
            if n == 2 {
                offset += den * 2;
            }
            if bits[j] + offset < (den * 2) << 3 {
                offset += n_log_n >> 2;
            } else if bits[j] + offset < (den * 3) << 3 {
                offset += n_log_n >> 3;
            }
            let mut fine = ((bits[j] + offset + (den << 2)).max(0) / den) >> 3;
            if c * fine > bits[j] >> 3 {
                fine = bits[j] >> (stereo + 3);
            }
            fine = fine.min(MAX_FINE_BITS);
            fine_quant[j] = fine;
            fine_priority[j] = i32::from(fine * (den << 3) >= bits[j] + offset);
            bits[j] -= (c * fine) << 3;
        } else {
            excess = (available - floor).max(0);
            bits[j] = available - excess;
            fine_priority[j] = 1;
        }
        if excess > 0 {
            let extra_fine = (excess >> (stereo + 3)).min(MAX_FINE_BITS - fine_quant[j]);
            fine_quant[j] += extra_fine;
            let extra_bits = (extra_fine * c) << 3;
            fine_priority[j] = i32::from(extra_bits >= excess - balance);
            excess -= extra_bits;
        }
        balance = excess;
    }
    for j in coded_bands..end {
        fine_quant[j] = bits[j] >> (stereo + 3);
        bits[j] = 0;
        fine_priority[j] = i32::from(fine_quant[j] < 1);
    }
    Allocation {
        coded_bands,
        intensity,
        dual_stereo,
        balance,
        pulses: bits,
        fine_quant,
        fine_priority,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::range::{RangeDecoder, RangeEncoder};

    #[test]
    fn the_allocation_agrees_on_both_sides() {
        let m = Mode48::get();
        let mut seed = 0x4b37_21e9_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for lm in 2..=3 {
            for channels in 1..=2 {
                let cap = init_caps(m, lm, channels);
                for bytes in (8..=575).step_by(13).chain([575]) {
                    for trim in [0, 5, 10] {
                        let offsets: [i32; NB_BANDS] = std::array::from_fn(|j| {
                            if next() % 12 == 0 {
                                (8 * m.width(j)).min(48)
                            } else {
                                0
                            }
                        });
                        let mut packet = [0; 575];
                        let mut enc = RangeEncoder::new(&mut packet[..bytes]);
                        let budget = bytes as i32 * 64 - enc.tell_frac() as i32 - 1;
                        let intensity = (next() % 22) as usize;
                        let dual = next() & 1 != 0;
                        let prev = (next() % 22) as usize;
                        let bw = (next() % 21) as usize;
                        let a = clt_compute_allocation(
                            m,
                            0,
                            NB_BANDS,
                            &offsets,
                            &cap,
                            trim,
                            intensity,
                            dual,
                            budget,
                            channels,
                            lm,
                            Coder::Enc(&mut enc),
                            prev,
                            bw,
                        );
                        let spent = a.pulses.iter().sum::<i32>()
                            + a.fine_quant.iter().sum::<i32>() * channels as i32 * 8
                            + a.balance
                            + enc.tell_frac() as i32;
                        assert!(
                            spent <= bytes as i32 * 64,
                            "{spent} eighth-bits in {bytes} bytes"
                        );
                        assert!(a.pulses.iter().all(|bits| *bits >= 0));
                        let tell = enc.tell_frac();
                        let rng = enc.rng();
                        enc.done();
                        assert!(!enc.error());
                        let mut dec = RangeDecoder::new(&packet[..bytes]);
                        let b = clt_compute_allocation(
                            m,
                            0,
                            NB_BANDS,
                            &offsets,
                            &cap,
                            trim,
                            0,
                            false,
                            budget,
                            channels,
                            lm,
                            Coder::Dec(&mut dec),
                            0,
                            0,
                        );
                        assert_eq!(a, b);
                        assert_eq!((dec.tell_frac(), dec.rng()), (tell, rng));
                    }
                }
            }
        }
        // Each representable pulse cost maps back to that same cost, including
        // the zero-budget edge and the extra split below LM=0.
        for lm in -1..=3 {
            for j in 0..NB_BANDS {
                if m.cache.index[(lm + 1) as usize * NB_BANDS + j] < 0 {
                    continue;
                }
                let row = pulse_row(m, j, lm);
                for p in 0..=row[0] as usize {
                    let bits = pulses2bits(m, j, lm, p);
                    assert_eq!(pulses2bits(m, j, lm, bits2pulses(m, j, lm, bits)), bits);
                }
            }
        }
    }
}
