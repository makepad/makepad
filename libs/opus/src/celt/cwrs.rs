/* Copyright (c) 2007-2008 CSIRO
   Copyright (c) 2007-2009 Xiph.Org Foundation
   Copyright (c) 2007-2009 Timothy B. Terriberry
   Written by Timothy B. Terriberry and Jean-Marc Valin */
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
// Ported to Rust from libopus 1.5.2 celt/cwrs.c.

use crate::range::{RangeDecoder, RangeEncoder};

// The offset for row n is biased by -n, so its column is k itself.
const ROW: [usize; 15] = [
    0, 176, 351, 525, 698, 870, 1041, 1131, 1178, 1207, 1226, 1240, 1248, 1254, 1257,
];
const LAST: [usize; 15] = [
    176, 176, 176, 176, 176, 176, 96, 54, 37, 28, 24, 19, 18, 16, 14,
];

const fn slot(n: usize, k: usize) -> usize {
    if n <= k {
        ROW[n] + k
    } else {
        ROW[k] + n
    }
}

const fn build_u() -> [u32; 1272] {
    let mut data = [0; 1272];
    data[0] = 1;
    let mut n = 1;
    while n < ROW.len() {
        let mut k = n;
        while k <= LAST[n] {
            data[slot(n, k)] =
                data[slot(n - 1, k)] + data[slot(n, k - 1)] + data[slot(n - 1, k - 1)];
            k += 1;
        }
        n += 1;
    }
    data
}

pub(crate) const CELT_PVQ_U: [u32; 1272] = build_u();

fn u(n: usize, k: usize) -> u32 {
    CELT_PVQ_U[slot(n, k)]
}

fn v(n: usize, k: usize) -> u32 {
    u(n, k) + u(n, k + 1)
}

// Upper bound on log2(value), in units of 2^-frac bits.
pub(crate) fn log2_frac(mut value: u32, frac: u32) -> i16 {
    let len = 32 - value.leading_zeros();
    let mut log = ((len as i32 - 1) << frac) as i16;
    if value & value.wrapping_sub(1) == 0 {
        return log;
    }
    value = if len > 16 {
        ((value - 1) >> (len - 16)) + 1
    } else {
        value << (16 - len)
    };
    for bit in (0..=frac).rev() {
        let b = value >> 16;
        log += (b << bit) as i16;
        value = (value + b) >> b;
        value = (value * value + 0x7fff) >> 15;
    }
    log + i16::from(value > 0x8000)
}

pub(crate) fn get_required_bits(bits: &mut [i16], n: usize, frac: u32) {
    bits[0] = 0;
    for k in 1..bits.len() {
        bits[k] = log2_frac(v(n, k), frac);
    }
}

fn icwrs(y: &[i32]) -> u32 {
    let last = y.len() - 1;
    let mut index = u32::from(y[last] < 0);
    let mut k = y[last].unsigned_abs() as usize;
    for j in (0..last).rev() {
        let n = y.len() - j;
        index += u(n, k);
        k += y[j].unsigned_abs() as usize;
        if y[j] < 0 {
            index += u(n, k + 1);
        }
    }
    index
}

pub(crate) fn encode_pulses(y: &[i32], k: usize, enc: &mut RangeEncoder<'_>) {
    debug_assert!(y.len() >= 2 && k > 0);
    enc.uint(icwrs(y), v(y.len(), k));
}

fn cwrsi(mut k: usize, mut index: u32, y: &mut [i32]) -> f32 {
    let len = y.len();
    let mut norm = 0;
    for j in 0..len - 2 {
        let n = len - j;
        let initial_k = k;
        let negative;
        if k >= n {
            let row = &CELT_PVQ_U[ROW[n]..];
            negative = index >= row[k + 1];
            if negative {
                index -= row[k + 1];
            }
            if index < row[n] {
                k = n - 1;
                while u(k, n) > index {
                    k -= 1;
                }
            } else {
                while row[k] > index {
                    k -= 1;
                }
            }
        } else {
            let zero = u(k, n);
            let neg = u(k + 1, n);
            if (zero..neg).contains(&index) {
                index -= zero;
                y[j] = 0;
                continue;
            }
            negative = index >= neg;
            if negative {
                index -= neg;
            }
            k -= 1;
            while u(k, n) > index {
                k -= 1;
            }
        }
        index -= u(k, n);
        let magnitude = (initial_k - k) as i32;
        y[j] = if negative { -magnitude } else { magnitude };
        norm += magnitude * magnitude;
    }

    let neg = (2 * k + 1) as u32;
    let negative = index >= neg;
    if negative {
        index -= neg;
    }
    let last = ((index + 1) >> 1) as i32;
    let magnitude = k as i32 - last;
    y[len - 2] = if negative { -magnitude } else { magnitude };
    if last > 0 {
        index -= (2 * last - 1) as u32;
    }
    y[len - 1] = if index == 0 { last } else { -last };
    (norm + magnitude * magnitude + last * last) as f32
}

pub(crate) fn decode_pulses(y: &mut [i32], k: usize, dec: &mut RangeDecoder<'_>) -> f32 {
    debug_assert!(y.len() >= 2 && k > 0);
    cwrsi(k, dec.uint(v(y.len(), k)), y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::celt::mode::{Mode48, NB_BANDS};
    use crate::celt::rate::get_pulses;

    #[test]
    fn pvq_counts_and_indices() {
        assert_eq!((v(2, 1), v(3, 2), v(4, 2)), (4, 18, 32));
        let mut bits = [0; 5];
        get_required_bits(&mut bits, 2, 3);
        assert_eq!(bits, [0, 16, 24, 29, 32]);
        for k in 1..=128 {
            assert_eq!(v(2, k), 4 * k as u32);
        }
        let mut seed = 0x97f4_c1e1_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mode = Mode48::get();
        let mut widths = std::collections::BTreeMap::new();
        for (band, &offset) in mode.cache.index.iter().enumerate() {
            let n = ((mode.width(band % NB_BANDS) as usize) << (band / NB_BANDS)) >> 1;
            if n >= 2 {
                widths.insert(n, mode.cache.bits[offset as usize] as usize);
            }
        }
        for (n, max_index) in widths {
            let mut vector = vec![0i32; n];
            let mut decoded = vec![0; n];
            for pseudo in 1..=max_index {
                let k = get_pulses(pseudo);
                let count = v(n, k);
                for _ in 0..200 {
                    vector.fill(0);
                    for _ in 0..k {
                        let r = next();
                        let coord = &mut vector[(r >> 1) as usize % n];
                        if *coord < 0 || (*coord == 0 && r & 1 != 0) {
                            *coord -= 1;
                        } else {
                            *coord += 1;
                        }
                    }
                    let index = icwrs(&vector);
                    assert!(index < count);
                    let mut packet = [0; 8];
                    let mut enc = RangeEncoder::new(&mut packet);
                    encode_pulses(&vector, k, &mut enc);
                    let rng = enc.rng();
                    enc.done();
                    assert!(!enc.error());
                    let mut dec = RangeDecoder::new(&packet);
                    let norm = decode_pulses(&mut decoded, k, &mut dec);
                    assert_eq!(decoded, vector);
                    assert_eq!(norm, vector.iter().map(|x| x * x).sum::<i32>() as f32);
                    assert_eq!(dec.rng(), rng);
                    assert!(!dec.error());
                }
            }
        }
    }
}
