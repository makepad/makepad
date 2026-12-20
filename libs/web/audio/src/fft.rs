//! Zero-allocation iterative radix-2 Cooley-Tukey FFT (`2..=32768`) and W3C Blackman window.

use crate::detmath::DetMath;
use std::f64::consts::PI;

/// Precomputed radix-2 Cooley-Tukey FFT plan.
///
/// All tables are built at construction time; [`Self::forward`] and [`Self::inverse`]
/// perform zero heap allocations.
#[derive(Clone, Debug)]
pub struct FftPlan {
    size: usize,
    bit_rev: Vec<usize>,
    /// Precomputed `cos(2*pi*k / N)` for `k in 0..N/2`.
    cos_tab: Vec<f32>,
    /// Precomputed `sin(2*pi*k / N)` for `k in 0..N/2`.
    sin_tab: Vec<f32>,
}

impl FftPlan {
    /// Build a plan for power-of-two transform size `size` (`2..=32768`).
    pub fn new(size: usize) -> Option<Self> {
        if !(2..=32_768).contains(&size) || !size.is_power_of_two() {
            return None;
        }
        let log2 = size.trailing_zeros();
        let mut bit_rev = vec![0usize; size];
        for (i, slot) in bit_rev.iter_mut().enumerate() {
            let mut x = i;
            let mut r = 0usize;
            for _ in 0..log2 {
                r = (r << 1) | (x & 1);
                x >>= 1;
            }
            *slot = r;
        }
        let half = size / 2;
        let mut cos_tab = Vec::with_capacity(half);
        let mut sin_tab = Vec::with_capacity(half);
        let step = 2.0 * PI / (size as f64);
        for k in 0..half {
            let angle = step * (k as f64);
            cos_tab.push(angle.det_cos() as f32);
            sin_tab.push(angle.det_sin() as f32);
        }
        Some(Self {
            size,
            bit_rev,
            cos_tab,
            sin_tab,
        })
    }

    #[inline]
    pub fn size(&self) -> usize {
        self.size
    }

    /// In-place forward DFT: `X[k] = sum_{n=0}^{N-1} x[n] * exp(-j 2*pi*k*n / N)`.
    pub fn forward(&self, re: &mut [f32], im: &mut [f32]) {
        debug_assert_eq!(re.len(), self.size);
        debug_assert_eq!(im.len(), self.size);
        self.transform_inner(re, im, false);
    }

    /// In-place inverse DFT: `x[n] = (1/N) * sum_{k=0}^{N-1} X[k] * exp(+j 2*pi*k*n / N)`.
    pub fn inverse(&self, re: &mut [f32], im: &mut [f32]) {
        debug_assert_eq!(re.len(), self.size);
        debug_assert_eq!(im.len(), self.size);
        self.transform_inner(re, im, true);
        let inv_n = 1.0 / (self.size as f32);
        for i in 0..self.size {
            re[i] *= inv_n;
            im[i] *= inv_n;
        }
    }

    fn transform_inner(&self, re: &mut [f32], im: &mut [f32], inverse: bool) {
        let n = self.size;
        for i in 0..n {
            let j = self.bit_rev[i];
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2usize;
        while len <= n {
            let half = len >> 1;
            let stride = n / len;
            let mut base = 0usize;
            while base < n {
                for j in 0..half {
                    let tw_idx = j * stride;
                    let wr = self.cos_tab[tw_idx];
                    let wi = if inverse {
                        self.sin_tab[tw_idx]
                    } else {
                        -self.sin_tab[tw_idx]
                    };
                    let u = base + j;
                    let v = u + half;
                    let tr = re[v] * wr - im[v] * wi;
                    let ti = re[v] * wi + im[v] * wr;
                    re[v] = re[u] - tr;
                    im[v] = im[u] - ti;
                    re[u] += tr;
                    im[u] += ti;
                }
                base += len;
            }
            len <<= 1;
        }
    }
}

/// Apply the W3C §1.9.1 Blackman window (`alpha = 0.16`) in place.
pub fn apply_blackman_window(samples: &mut [f32]) {
    let n = samples.len();
    if n == 0 {
        return;
    }
    const A0: f64 = 0.42;
    const A1: f64 = 0.5;
    const A2: f64 = 0.08;
    let inv_n = 1.0 / (n as f64);
    for (i, s) in samples.iter_mut().enumerate() {
        let x = 2.0 * PI * (i as f64) * inv_n;
        let w = A0 - A1 * x.det_cos() + A2 * (2.0 * x).det_cos();
        *s = (*s as f64 * w) as f32;
    }
}
