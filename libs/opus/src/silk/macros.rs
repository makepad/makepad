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
// Ported to Rust from libopus 1.5.2 silk/SigProc_FIX.h, silk/macros.h, silk/Inlines.h.

#[inline]
pub(super) fn silk_rand(seed: i32) -> i32 {
    seed.wrapping_mul(196314165).wrapping_add(907633515)
}

#[inline]
pub(super) fn smulbb(a: i32, b: i32) -> i32 {
    i32::from(a as i16) * i32::from(b as i16)
}

#[inline]
pub(super) fn smulwb(a: i32, b: i32) -> i32 {
    ((i64::from(a) * i64::from(b as i16)) >> 16) as i32
}

#[inline]
pub(super) fn smlawb(acc: i32, a: i32, b: i32) -> i32 {
    (i64::from(acc) + ((i64::from(a) * i64::from(b as i16)) >> 16)) as i32
}

#[inline]
pub(super) fn smulww(a: i32, b: i32) -> i32 {
    ((i64::from(a) * i64::from(b)) >> 16) as i32
}

#[inline]
pub(super) fn smlaww(acc: i32, a: i32, b: i32) -> i32 {
    (i64::from(acc) + ((i64::from(a) * i64::from(b)) >> 16)) as i32
}

#[inline]
pub(super) fn smmul(a: i32, b: i32) -> i32 {
    ((i64::from(a) * i64::from(b)) >> 32) as i32
}

#[inline]
pub(super) fn rshift_round(a: i32, shift: i32) -> i32 {
    if shift == 1 {
        (a >> 1) + (a & 1)
    } else {
        ((a >> (shift - 1)) + 1) >> 1
    }
}

#[inline]
pub(super) fn rshift_round64(a: i64, shift: i32) -> i64 {
    if shift == 1 {
        (a >> 1) + (a & 1)
    } else {
        ((a >> (shift - 1)) + 1) >> 1
    }
}

#[inline]
pub(super) fn sat16(a: i32) -> i16 {
    a.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[inline]
pub(super) fn add_sat16(a: i16, b: i16) -> i16 {
    a.saturating_add(b)
}

#[cfg(test)]
#[inline]
pub(super) fn add_sat32(a: i32, b: i32) -> i32 {
    a.saturating_add(b)
}

#[inline]
pub(super) fn sub_sat32(a: i32, b: i32) -> i32 {
    a.saturating_sub(b)
}

#[inline]
pub(super) fn clz32(x: i32) -> i32 {
    x.leading_zeros() as i32
}

#[inline]
pub(super) fn ror32(x: i32, rotation: i32) -> i32 {
    x.rotate_right(rotation as u32)
}

#[inline]
pub(super) fn clz_frac(x: i32) -> (i32, i32) {
    let zeros = clz32(x);
    (zeros, ror32(x, 24 - zeros) & 127)
}

#[inline]
pub(super) fn sqrt_approx(x: i32) -> i32 {
    if x <= 0 {
        return 0;
    }
    let (zeros, fraction_q7) = clz_frac(x);
    let y = (if zeros & 1 != 0 { 32768 } else { 46214 }) >> (zeros >> 1);
    smlawb(y, y, 213 * fraction_q7)
}

// LSHIFT_SAT32 clamps before shifting, so its positive limit has zero low bits.
#[inline]
fn rescale(result: i32, right_shift: i32) -> i32 {
    if right_shift < 0 {
        let left = -right_shift;
        result.clamp(i32::MIN >> left, i32::MAX >> left) << left
    } else if right_shift < 32 {
        result >> right_shift
    } else {
        0
    }
}

#[inline]
pub(super) fn div32_varq(a: i32, b: i32, q: i32) -> i32 {
    debug_assert!(b != 0 && q >= 0);
    let a_headroom = clz32(a.abs()) - 1;
    let b_headroom = clz32(b.abs()) - 1;
    let a_norm = a << a_headroom;
    let b_norm = b << b_headroom;
    let inv = (i32::MAX >> 2) / (b_norm >> 16);
    let approx = smulwb(a_norm, inv);
    let residual = a_norm.wrapping_sub(smmul(b_norm, approx).wrapping_shl(3));
    rescale(
        smlawb(approx, residual, inv),
        29 + a_headroom - b_headroom - q,
    )
}

#[inline]
pub(super) fn inverse32_varq(b: i32, q: i32) -> i32 {
    debug_assert!(b != 0 && q > 0);
    let headroom = clz32(b.abs()) - 1;
    let norm = b << headroom;
    let inv = (i32::MAX >> 2) / (norm >> 16);
    let error_q32 = ((1 << 29) - smulwb(norm, inv)).wrapping_shl(3);
    rescale(
        smlaww(inv.wrapping_shl(16), error_q32, inv),
        61 - headroom - q,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scale_wide(x: i64, shift: i32) -> i32 {
        if shift >= 32 {
            return 0;
        }
        if shift >= 0 {
            return (x >> shift) as i32;
        }
        let unit = 1i64 << -shift;
        (x * unit).clamp(i32::MIN as i64, i32::MAX as i64 / unit * unit) as i32
    }

    #[test]
    fn the_fixed_point_macros_match_wide_arithmetic() {
        let edges = [
            i32::MIN,
            i32::MIN + 1,
            -65536,
            -32768,
            -1,
            0,
            1,
            32767,
            65535,
            i32::MAX,
        ];
        let mut seed = 0x641d_e99bu32;
        for i in 0..(edges.len() * edges.len() + 512) {
            let mut next = || {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                seed as i32
            };
            let (a, b) = if i < edges.len() * edges.len() {
                (edges[i / edges.len()], edges[i % edges.len()])
            } else {
                (next(), next())
            };
            let acc = next();
            let aw = i64::from(a);
            let bw = i64::from(b);
            let low = |x: i64| ((x & 65535) ^ 32768) - 32768;
            let prod = aw * bw;
            let wb = (aw * low(bw)) >> 16;
            assert_eq!(smulbb(a, b), (low(aw) * low(bw)) as i32);
            assert_eq!(smulwb(a, b), wb as i32);
            assert_eq!(smlawb(acc, a, b), (acc as i64 + wb) as i32);
            assert_eq!(smulww(a, b), (prod >> 16) as i32);
            assert_eq!(smlaww(acc, a, b), (acc as i64 + (prod >> 16)) as i32);
            assert_eq!(smmul(a, b), (prod >> 32) as i32);
            let clip = |v: i64| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            assert_eq!(add_sat32(a, b), clip(aw + bw));
            assert_eq!(sub_sat32(a, b), clip(aw - bw));
            assert_eq!(
                add_sat16(a as i16, b as i16),
                (low(aw) + low(bw)).clamp(-32768, 32767) as i16
            );
            assert_eq!(sat16(a), aw.clamp(-32768, 32767) as i16);
            let shift = 1 + (i % 31) as i32;
            assert_eq!(
                rshift_round(a, shift),
                ((aw + (1 << (shift - 1))) >> shift) as i32
            );
            assert_eq!(
                rshift_round64(prod, shift),
                (prod + (1 << (shift - 1))) >> shift
            );
            let rot = (i % 63) as i32 - 31;
            let bits = i64::from(a as u32);
            let r = rot & 31;
            assert_eq!(
                ror32(a, rot),
                ((bits >> r) | ((bits << (32 - r)) & 0xffff_ffff)) as i32
            );
            let zeros = (0..32)
                .rev()
                .take_while(|bit| bits & (1 << bit) == 0)
                .count() as i32;
            assert_eq!(clz32(a), zeros);
            if a > 0 {
                let frac = ((aw << zeros) >> 24) & 127;
                let y = (if zeros % 2 == 1 { 32768i64 } else { 46214 }) >> (zeros / 2);
                assert_eq!(clz_frac(a), (zeros, frac as i32));
                assert_eq!(sqrt_approx(a), (y + ((y * 213 * frac) >> 16)) as i32);
            } else {
                assert_eq!(sqrt_approx(a), 0);
            }

            if b == 0 || b == i32::MIN || a == i32::MIN {
                continue;
            }
            let head = |x: i64| {
                if x == 0 {
                    31
                } else {
                    30 - x.abs().ilog2() as i32
                }
            };
            let bn = bw << head(bw);
            let an = aw << head(aw);
            let inv = 536870911 / (bn >> 16);
            let first = an * low(inv) >> 16;
            let residual = (an - ((bn * first >> 32) << 3)) as i32 as i64;
            let q = (i % 30) as i32;
            assert_eq!(
                div32_varq(a, b, q),
                scale_wide(
                    (first + (residual * low(inv) >> 16)) as i32 as i64,
                    29 + head(aw) - head(bw) - q
                )
            );
            let err = (((1 << 29) - (bn * low(inv) >> 16)) << 3) as i32 as i64;
            let q = 1 + (i % 61) as i32;
            assert_eq!(
                inverse32_varq(b, q),
                scale_wide(
                    ((inv << 16) + (err * inv >> 16)) as i32 as i64,
                    61 - head(bw) - q
                )
            );
        }
    }
}
