/*Copyright (c) 2003-2004, Mark Borgerding
  Lots of modifications by Jean-Marc Valin
  Copyright (c) 2005-2007, Xiph.Org Foundation
  Copyright (c) 2008,      Xiph.Org Foundation, CSIRO

  All rights reserved.

  Redistribution and use in source and binary forms, with or without
   modification, are permitted provided that the following conditions are met:

    * Redistributions of source code must retain the above copyright notice,
       this list of conditions and the following disclaimer.
    * Redistributions in binary form must reproduce the above copyright notice,
       this list of conditions and the following disclaimer in the
       documentation and/or other materials provided with the distribution.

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
  POSSIBILITY OF SUCH DAMAGE.*/

/*Copyright (c) 2003-2004, Mark Borgerding

  All rights reserved.

  Redistribution and use in source and binary forms, with or without
   modification, are permitted provided that the following conditions are met:

    * Redistributions of source code must retain the above copyright notice,
       this list of conditions and the following disclaimer.
    * Redistributions in binary form must reproduce the above copyright notice,
       this list of conditions and the following disclaimer in the
       documentation and/or other materials provided with the distribution.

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
  POSSIBILITY OF SUCH DAMAGE.*/
/* This code is originally from Mark Borgerding's KISS-FFT but has been
   heavily modified to better suit Opus */
// Ported to Rust from libopus 1.5.2 celt/kiss_fft.c, _kiss_fft_guts.h.

use std::ops::{Add, Sub};

#[derive(Clone, Copy, Default)]
pub(crate) struct Complex {
    pub(crate) r: f32,
    pub(crate) i: f32,
}

impl Complex {
    pub(crate) fn new(r: f32, i: f32) -> Self {
        Self { r, i }
    }

    fn mul(self, rhs: Self) -> Self {
        Self::new(
            self.r * rhs.r - self.i * rhs.i,
            self.r * rhs.i + self.i * rhs.r,
        )
    }

    fn scale(self, x: f32) -> Self {
        Self::new(self.r * x, self.i * x)
    }

    fn minus_i(self) -> Self {
        Self::new(self.i, -self.r)
    }
}

impl Add for Complex {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self::new(self.r + rhs.r, self.i + rhs.i)
    }
}

impl Sub for Complex {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        Self::new(self.r - rhs.r, self.i - rhs.i)
    }
}

pub(crate) struct FftState {
    pub(crate) nfft: usize,
    pub(crate) scale: f32,
    pub(crate) shift: i32,
    pub(crate) factors: Vec<(usize, usize)>,
    pub(crate) bitrev: Vec<usize>,
}

pub(crate) fn compute_twiddles<const N: usize>() -> [Complex; N] {
    std::array::from_fn(|i| {
        let phase = (-std::f64::consts::TAU / N as f64) * i as f64;
        Complex::new(phase.cos() as f32, phase.sin() as f32)
    })
}

fn kf_factor(nfft: usize) -> Vec<(usize, usize)> {
    let mut factors = Vec::new();
    let mut p = 4;
    let mut n = nfft;
    while n > 1 {
        while n % p != 0 {
            p = match p {
                4 => 2,
                2 => 3,
                _ => p + 2,
            };
            if p * p > n {
                p = n;
            }
        }
        n /= p;
        if p == 2 && factors.len() > 1 {
            factors[1] = (2, 0);
            factors.push((4, 0));
        } else {
            factors.push((p, 0));
        }
    }
    factors.reverse();
    n = nfft;
    for (radix, size) in &mut factors {
        n /= *radix;
        *size = n;
    }
    factors
}

fn compute_bitrev_table(
    table: &mut [usize],
    out: usize,
    stride: usize,
    factors: &[(usize, usize)],
) {
    let (p, m) = factors[0];
    for j in 0..p {
        if m == 1 {
            table[j * stride] = out + j;
        } else {
            compute_bitrev_table(
                &mut table[j * stride..],
                out + j * m,
                stride * p,
                &factors[1..],
            );
        }
    }
}

impl FftState {
    pub(crate) fn new(nfft: usize, shift: i32) -> Self {
        let factors = kf_factor(nfft);
        let mut bitrev = vec![0; nfft];
        compute_bitrev_table(&mut bitrev, 0, 1, &factors);
        Self {
            nfft,
            scale: 1.0 / nfft as f32,
            shift,
            factors,
            bitrev,
        }
    }

    pub(crate) fn opus_fft_impl(&self, out: &mut [Complex], tw: &[Complex]) {
        for &(radix, m) in self.factors.iter().rev() {
            let width = radix * m;
            let stride = (self.nfft / width) << self.shift.max(0);
            for group in out[..self.nfft].chunks_exact_mut(width) {
                match radix {
                    2 => kf_bfly2(group),
                    3 => kf_bfly3(group, m, stride, tw),
                    4 => kf_bfly4(group, m, stride, tw),
                    5 => kf_bfly5(group, m, stride, tw),
                    _ => unreachable!(),
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn opus_fft_c(&self, input: &[Complex], out: &mut [Complex], tw: &[Complex]) {
        for (i, &rev) in self.bitrev.iter().enumerate() {
            out[rev] = input[i].scale(self.scale);
        }
        self.opus_fft_impl(out, tw);
    }
}

fn kf_bfly2(x: &mut [Complex]) {
    debug_assert_eq!(x.len(), 8);
    let tw = std::f32::consts::FRAC_1_SQRT_2;
    let rotated = [
        x[4],
        Complex::new((x[5].r + x[5].i) * tw, (x[5].i - x[5].r) * tw),
        x[6].minus_i(),
        Complex::new((x[7].i - x[7].r) * tw, -(x[7].i + x[7].r) * tw),
    ];
    for (j, t) in rotated.into_iter().enumerate() {
        x[j + 4] = x[j] - t;
        x[j] = x[j] + t;
    }
}

fn kf_bfly3(x: &mut [Complex], m: usize, stride: usize, tw: &[Complex]) {
    let epi = tw[stride * m].i;
    for j in 0..m {
        let k = j * stride;
        let b = x[j + m].mul(tw[k]);
        let c = x[j + 2 * m].mul(tw[2 * k]);
        let sum = b + c;
        let base = x[j] - sum.scale(0.5);
        let delta = (b - c).scale(epi).minus_i();
        x[j] = x[j] + sum;
        x[j + 2 * m] = base + delta;
        x[j + m] = base - delta;
    }
}

fn kf_bfly4(x: &mut [Complex], m: usize, stride: usize, tw: &[Complex]) {
    for j in 0..m {
        let (mut b, mut c, mut d) = (x[j + m], x[j + 2 * m], x[j + 3 * m]);
        if m != 1 {
            let k = j * stride;
            b = b.mul(tw[k]);
            c = c.mul(tw[2 * k]);
            d = d.mul(tw[3 * k]);
        }
        let even_sum = x[j] + c;
        let even_diff = x[j] - c;
        let odd_sum = b + d;
        let odd_diff = (b - d).minus_i();
        x[j] = even_sum + odd_sum;
        x[j + 2 * m] = even_sum - odd_sum;
        x[j + m] = even_diff + odd_diff;
        x[j + 3 * m] = even_diff - odd_diff;
    }
}

fn kf_bfly5(x: &mut [Complex], m: usize, stride: usize, tw: &[Complex]) {
    let ya = tw[stride * m];
    let yb = tw[2 * stride * m];
    for j in 0..m {
        let k = j * stride;
        let a = x[j];
        let b = x[j + m].mul(tw[k]);
        let c = x[j + 2 * m].mul(tw[2 * k]);
        let d = x[j + 3 * m].mul(tw[3 * k]);
        let e = x[j + 4 * m].mul(tw[4 * k]);
        let (be, cd) = (b + e, c + d);
        let (db, dc) = (b - e, c - d);
        x[j] = a + (be + cd);
        let base = a + (be.scale(ya.r) + cd.scale(yb.r));
        let delta = (db.scale(ya.i) + dc.scale(yb.i)).minus_i();
        x[j + m] = base - delta;
        x[j + 4 * m] = base + delta;
        let base = a + (be.scale(yb.r) + cd.scale(ya.r));
        let delta = Complex::new(dc.i * ya.i - db.i * yb.i, db.r * yb.i - dc.r * ya.i);
        x[j + 2 * m] = base + delta;
        x[j + 3 * m] = base - delta;
    }
}
