//! Mixed-radix 960-point FFT (`64 × 15`, the 15-point stage as `3 × 5`) and the SpectroStream
//! STFT pair: exact `reverse_causal` analysis (`StreamingStft`) and exact `causal` Griffin-Lim
//! synthesis (`StreamingIstft`). Stereo runs as two reals packed in one complex FFT.
//!
//! Spectrum layout of one STFT step: `[480 bins, 4]` with channels `[L_re, L_im, R_re, R_im]`
//! (the two stereo channel groups the SpectroStream convs split on). A codec frame is 4 steps.

use super::{MRT3_FRAME_SAMPLES, MRT3_STFT_BINS, MRT3_STFT_HOP, MRT3_STFT_WINDOW};

const N: usize = MRT3_STFT_WINDOW;
const N1: usize = 64;
const N2: usize = 15;
const HOPS: usize = MRT3_FRAME_SAMPLES / MRT3_STFT_HOP;
/// Floats of one STFT step (`[480, 4]`).
pub const STEP_FLOATS: usize = MRT3_STFT_BINS * 4;
/// Floats of one codec frame of STFT steps (`[4, 480, 4]`).
pub const FRAME_SPEC_FLOATS: usize = HOPS * STEP_FLOATS;

type C = (f32, f32);

#[inline]
fn cmul(a: C, b: C) -> C {
    (a.0 * b.0 - a.1 * b.1, a.0 * b.1 + a.1 * b.0)
}
#[inline]
fn cadd(a: C, b: C) -> C {
    (a.0 + b.0, a.1 + b.1)
}
#[inline]
fn csub(a: C, b: C) -> C {
    (a.0 - b.0, a.1 - b.1)
}
/// `-i * a`
#[inline]
fn mul_neg_i(a: C) -> C {
    (a.1, -a.0)
}
#[inline]
fn cscale(a: C, s: f32) -> C {
    (a.0 * s, a.1 * s)
}

/// `exp(-2πi num / den)` computed in f64.
fn twiddle(num: usize, den: usize) -> C {
    let angle = -2.0 * std::f64::consts::PI * (num % den) as f64 / den as f64;
    (angle.cos() as f32, angle.sin() as f32)
}

pub struct Fft960 {
    tw64: [C; N1 / 2],
    bitrev64: [usize; N1],
    tw960: Vec<C>, // [n2 * 64 + k1] = W_960^(n2 k1)
    tw15: [C; 15], // [nb * 3 + ka] = W_15^(nb ka)
    sin3: f32,
    c5: [f32; 4], // cos(2π/5), cos(4π/5), sin(2π/5), sin(4π/5)
}

impl Default for Fft960 {
    fn default() -> Self {
        Self::new()
    }
}

impl Fft960 {
    pub fn new() -> Self {
        let mut tw64 = [(0.0, 0.0); N1 / 2];
        for (j, w) in tw64.iter_mut().enumerate() {
            *w = twiddle(j, N1);
        }
        let mut bitrev64 = [0usize; N1];
        for (i, r) in bitrev64.iter_mut().enumerate() {
            *r = (i as u32).reverse_bits().wrapping_shr(32 - 6) as usize;
        }
        let mut tw960 = vec![(0.0, 0.0); N2 * N1];
        for n2 in 0..N2 {
            for k1 in 0..N1 {
                tw960[n2 * N1 + k1] = twiddle(n2 * k1, N);
            }
        }
        let mut tw15 = [(0.0, 0.0); 15];
        for nb in 0..5 {
            for ka in 0..3 {
                tw15[nb * 3 + ka] = twiddle(nb * ka, 15);
            }
        }
        let tau = 2.0 * std::f64::consts::PI;
        Self {
            tw64,
            bitrev64,
            tw960,
            tw15,
            sin3: (tau / 3.0).sin() as f32,
            c5: [
                (tau / 5.0).cos() as f32,
                (2.0 * tau / 5.0).cos() as f32,
                (tau / 5.0).sin() as f32,
                (2.0 * tau / 5.0).sin() as f32,
            ],
        }
    }

    fn fft64(&self, x: &mut [C; N1]) {
        for i in 0..N1 {
            let j = self.bitrev64[i];
            if i < j {
                x.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= N1 {
            let half = len / 2;
            let step = N1 / len;
            for start in (0..N1).step_by(len) {
                for j in 0..half {
                    let u = x[start + j];
                    let v = cmul(x[start + j + half], self.tw64[j * step]);
                    x[start + j] = cadd(u, v);
                    x[start + j + half] = csub(u, v);
                }
            }
            len *= 2;
        }
    }

    /// 15-point DFT as `3 × 5`: `n = 5 na + nb`, `k = ka + 3 kb`.
    fn dft15(&self, x: &mut [C; 15]) {
        let mut u = [[(0.0f32, 0.0f32); 3]; 5];
        for nb in 0..5 {
            let (x0, x1, x2) = (x[nb], x[5 + nb], x[10 + nb]);
            let t = cadd(x1, x2);
            let d = cscale(mul_neg_i(csub(x1, x2)), self.sin3);
            let m = csub(x0, cscale(t, 0.5));
            u[nb] = [cadd(x0, t), cadd(m, d), csub(m, d)];
            for ka in 1..3 {
                u[nb][ka] = cmul(u[nb][ka], self.tw15[nb * 3 + ka]);
            }
        }
        let [c1, c2, s1, s2] = self.c5;
        for ka in 0..3 {
            let (x0, x1, x2, x3, x4) = (u[0][ka], u[1][ka], u[2][ka], u[3][ka], u[4][ka]);
            let (t1, t2, t3, t4) = (cadd(x1, x4), cadd(x2, x3), csub(x1, x4), csub(x2, x3));
            let a1 = cadd(x0, cadd(cscale(t1, c1), cscale(t2, c2)));
            let a2 = cadd(x0, cadd(cscale(t1, c2), cscale(t2, c1)));
            let b1 = mul_neg_i(cadd(cscale(t3, s1), cscale(t4, s2)));
            let b2 = mul_neg_i(csub(cscale(t3, s2), cscale(t4, s1)));
            x[ka] = cadd(x0, cadd(t1, t2));
            x[ka + 3] = cadd(a1, b1);
            x[ka + 6] = cadd(a2, b2);
            x[ka + 9] = csub(a2, b2);
            x[ka + 12] = csub(a1, b1);
        }
    }

    /// Forward DFT `X[k] = Σ x[n] e^{-2πi nk/960}` (unnormalized), in place.
    pub fn fft_complex(&self, buf: &mut [(f32, f32); 960]) {
        let mut y = [[(0.0f32, 0.0f32); N1]; N2];
        for (n2, row) in y.iter_mut().enumerate() {
            for (n1, v) in row.iter_mut().enumerate() {
                *v = buf[N2 * n1 + n2];
            }
            self.fft64(row);
            for (k1, v) in row.iter_mut().enumerate().skip(1) {
                *v = cmul(*v, self.tw960[n2 * N1 + k1]);
            }
        }
        let mut col = [(0.0f32, 0.0f32); N2];
        for k1 in 0..N1 {
            for n2 in 0..N2 {
                col[n2] = y[n2][k1];
            }
            self.dft15(&mut col);
            for (k2, v) in col.iter().enumerate() {
                buf[k1 + N1 * k2] = *v;
            }
        }
    }

    /// Inverse DFT with `1/960` normalization, in place.
    pub fn ifft_complex(&self, buf: &mut [(f32, f32); 960]) {
        for v in buf.iter_mut() {
            v.1 = -v.1;
        }
        self.fft_complex(buf);
        let s = 1.0 / N as f32;
        for v in buf.iter_mut() {
            *v = (v.0 * s, -v.1 * s);
        }
    }

    /// Two real 960-sample signals -> bins `0..480` of each (`[480, 4]` = `[L_re, L_im, R_re, R_im]`).
    pub fn rfft_stereo_480(&self, left: &[f32; 960], right: &[f32; 960], out: &mut [f32; 480 * 4]) {
        let mut z = [(0.0f32, 0.0f32); N];
        for n in 0..N {
            z[n] = (left[n], right[n]);
        }
        self.fft_complex(&mut z);
        for k in 0..MRT3_STFT_BINS {
            let a = z[k];
            let b = z[(N - k) % N];
            let bc = (b.0, -b.1);
            let l = cscale(cadd(a, bc), 0.5);
            let d = csub(a, bc); // R = -0.5i * d
            let r = cscale(mul_neg_i(d), 0.5);
            out[k * 4..k * 4 + 4].copy_from_slice(&[l.0, l.1, r.0, r.1]);
        }
    }

    /// Inverse of [`Self::rfft_stereo_480`] with the Nyquist bin at zero (and the imaginary part
    /// of DC ignored, as `irfft` does).
    pub fn irfft_stereo_480(&self, spec: &[f32; 480 * 4], left: &mut [f32; 960], right: &mut [f32; 960]) {
        let mut z = [(0.0f32, 0.0f32); N];
        for k in 0..MRT3_STFT_BINS {
            let s = &spec[k * 4..k * 4 + 4];
            let (l, r) = if k == 0 { ((s[0], 0.0), (s[2], 0.0)) } else { ((s[0], s[1]), (s[2], s[3])) };
            // Z[k] = L[k] + i R[k]; Z[N-k] = conj(L[k]) + i conj(R[k])
            z[k] = (l.0 - r.1, l.1 + r.0);
            if k != 0 {
                z[N - k] = (l.0 + r.1, -l.1 + r.0);
            }
        }
        self.ifft_complex(&mut z);
        for n in 0..N {
            left[n] = z[n].0;
            right[n] = z[n].1;
        }
    }
}

/// Periodic Hann: `w[n] = 0.5 - 0.5 cos(2πn / 960)`.
pub fn periodic_hann() -> [f32; 960] {
    let mut w = [0.0f32; N];
    for (n, v) in w.iter_mut().enumerate() {
        *v = (0.5 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / N as f64).cos()) as f32;
    }
    w
}

/// Griffin-Lim synthesis window `w_inv[n] = w[n] / (w[n]^2 + w[(n+480)%960]^2)` (hop 480).
pub fn griffin_lim_inverse_window() -> [f32; 960] {
    let mut w_inv = [0.0f32; N];
    let w = |n: usize| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / N as f64).cos();
    for (n, v) in w_inv.iter_mut().enumerate() {
        let a = w(n);
        let b = w((n + MRT3_STFT_HOP) % N);
        *v = (a / (a * a + b * b)) as f32;
    }
    w_inv
}

/// Exact `reverse_causal` STFT (`convolution_explicit_padding('reverse_causal', 960, 480, 1) = (0, 959)`).
/// Frame `k` reads `[480*k .. 480*k + 960)`.
pub struct StreamingStft {
    fft: Fft960,
    window: [f32; 960],
    pending: Vec<f32>, // interleaved stereo, 1920 pairs
    has_pending: bool,
}

impl Default for StreamingStft {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingStft {
    pub fn new() -> Self {
        Self {
            fft: Fft960::new(),
            window: periodic_hann(),
            pending: vec![0.0; MRT3_FRAME_SAMPLES * 2],
            has_pending: false,
        }
    }

    pub fn reset(&mut self) {
        self.pending.fill(0.0);
        self.has_pending = false;
    }

    /// Frame 0 buffers the 1920 stereo samples and returns `false` (1-codec-frame priming delay,
    /// covering the 480-sample lookahead for step `k=3`).
    /// Frame `m >= 1` writes the exact 4 STFT steps of frame `m-1` (`[4, 480, 4]`) and returns `true`.
    pub fn push_frame(&mut self, interleaved_stereo_1920: &[f32], out_4x480x4: &mut [f32]) -> bool {
        assert_eq!(interleaved_stereo_1920.len(), MRT3_FRAME_SAMPLES * 2, "stft frame length");
        if !self.has_pending {
            self.pending.copy_from_slice(interleaved_stereo_1920);
            self.has_pending = true;
            return false;
        }
        self.emit(Some(&interleaved_stereo_1920[..MRT3_STFT_HOP * 2]), out_4x480x4);
        self.pending.copy_from_slice(interleaved_stereo_1920);
        true
    }

    /// Offline flush: feeds 480 zero lookahead samples to emit the final buffered frame's 4 STFT steps.
    pub fn flush_frame(&mut self, out_4x480x4: &mut [f32]) -> bool {
        if !self.has_pending {
            return false;
        }
        self.emit(None, out_4x480x4);
        self.has_pending = false;
        true
    }

    fn emit(&self, next_h0: Option<&[f32]>, out: &mut [f32]) {
        assert_eq!(out.len(), FRAME_SPEC_FLOATS, "stft output length");
        let mut left = [0.0f32; N];
        let mut right = [0.0f32; N];
        for step in 0..HOPS {
            for n in 0..N {
                let p = step * MRT3_STFT_HOP + n;
                let (l, r) = if p < MRT3_FRAME_SAMPLES {
                    (self.pending[2 * p], self.pending[2 * p + 1])
                } else {
                    let q = p - MRT3_FRAME_SAMPLES;
                    next_h0.map_or((0.0, 0.0), |h| (h[2 * q], h[2 * q + 1]))
                };
                left[n] = l * self.window[n];
                right[n] = r * self.window[n];
            }
            let dst: &mut [f32; STEP_FLOATS] =
                (&mut out[step * STEP_FLOATS..(step + 1) * STEP_FLOATS]).try_into().unwrap();
            self.fft.rfft_stereo_480(&left, &right, dst);
        }
    }
}

/// Exact `causal` InverseSTFT with Griffin-Lim synthesis window `w_inv[n] = w[n] / (w[n]^2 + w[(n+480)%960]^2)`.
pub struct StreamingIstft {
    fft: Fft960,
    w_inv: [f32; 960],
    ola_l: [f32; 480],
    ola_r: [f32; 480],
}

impl Default for StreamingIstft {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingIstft {
    pub fn new() -> Self {
        Self { fft: Fft960::new(), w_inv: griffin_lim_inverse_window(), ola_l: [0.0; 480], ola_r: [0.0; 480] }
    }

    pub fn reset(&mut self) {
        self.ola_l = [0.0; 480];
        self.ola_r = [0.0; 480];
    }

    /// Consumes 4 STFT steps `[4, 480, 4]`; writes 1920 interleaved stereo f32 samples.
    pub fn push_frame(&mut self, spec_4x480x4: &[f32], out_interleaved_1920: &mut [f32]) {
        assert_eq!(spec_4x480x4.len(), FRAME_SPEC_FLOATS, "istft input length");
        assert_eq!(out_interleaved_1920.len(), MRT3_FRAME_SAMPLES * 2, "istft output length");
        let mut left = [0.0f32; N];
        let mut right = [0.0f32; N];
        for step in 0..HOPS {
            let spec: &[f32; STEP_FLOATS] =
                (&spec_4x480x4[step * STEP_FLOATS..(step + 1) * STEP_FLOATS]).try_into().unwrap();
            self.fft.irfft_stereo_480(spec, &mut left, &mut right);
            for n in 0..MRT3_STFT_HOP {
                let o = 2 * (step * MRT3_STFT_HOP + n);
                out_interleaved_1920[o] = self.ola_l[n] + self.w_inv[n] * left[n];
                out_interleaved_1920[o + 1] = self.ola_r[n] + self.w_inv[n] * right[n];
                self.ola_l[n] = self.w_inv[n + MRT3_STFT_HOP] * left[n + MRT3_STFT_HOP];
                self.ola_r[n] = self.w_inv[n + MRT3_STFT_HOP] * right[n + MRT3_STFT_HOP];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mrt3::ops::splitmix64;

    fn uniform(rng: &mut u64) -> f32 {
        (splitmix64(rng) >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0
    }

    fn naive_dft(x: &[(f64, f64)]) -> Vec<(f64, f64)> {
        let n = x.len();
        (0..n)
            .map(|k| {
                x.iter().enumerate().fold((0.0, 0.0), |acc, (j, v)| {
                    let a = -2.0 * std::f64::consts::PI * ((j * k) % n) as f64 / n as f64;
                    (acc.0 + v.0 * a.cos() - v.1 * a.sin(), acc.1 + v.0 * a.sin() + v.1 * a.cos())
                })
            })
            .collect()
    }

    #[test]
    fn fft960_matches_naive_dft_and_roundtrips_stereo() {
        let fft = Fft960::new();
        let mut rng = 7u64;
        let mut buf = [(0.0f32, 0.0f32); N];
        for v in buf.iter_mut() {
            *v = (uniform(&mut rng), uniform(&mut rng));
        }
        let input = buf;
        let reference = naive_dft(&input.iter().map(|v| (v.0 as f64, v.1 as f64)).collect::<Vec<_>>());
        fft.fft_complex(&mut buf);
        let err = buf
            .iter()
            .zip(&reference)
            .map(|(a, b)| (a.0 as f64 - b.0).abs().max((a.1 as f64 - b.1).abs()))
            .fold(0.0, f64::max);
        assert!(err < 1e-4, "fft960 vs naive DFT max abs err {err}");
        fft.ifft_complex(&mut buf);
        let err = buf.iter().zip(&input).map(|(a, b)| (a.0 - b.0).abs().max((a.1 - b.1).abs())).fold(0.0, f32::max);
        assert!(err < 1e-5, "ifft(fft(x)) round trip err {err}");

        // Stereo two-real packing: bins match each channel's own DFT, and the inverse restores
        // signals that carry no Nyquist energy (the dropped bin 480).
        let mut left = [0.0f32; N];
        let mut right = [0.0f32; N];
        for n in 0..N {
            left[n] = uniform(&mut rng);
            right[n] = uniform(&mut rng);
        }
        for x in [&mut left, &mut right] {
            let nyq: f32 = x.iter().enumerate().map(|(n, v)| if n % 2 == 0 { *v } else { -*v }).sum::<f32>() / N as f32;
            for (n, v) in x.iter_mut().enumerate() {
                *v -= if n % 2 == 0 { nyq } else { -nyq };
            }
        }
        let mut spec = [0.0f32; STEP_FLOATS];
        fft.rfft_stereo_480(&left, &right, &mut spec);
        for (ch, x) in [&left, &right].into_iter().enumerate() {
            let reference = naive_dft(&x.iter().map(|v| (*v as f64, 0.0)).collect::<Vec<_>>());
            for k in 0..MRT3_STFT_BINS {
                let (re, im) = (spec[k * 4 + 2 * ch] as f64, spec[k * 4 + 2 * ch + 1] as f64);
                let e = (re - reference[k].0).abs().max((im - reference[k].1).abs());
                assert!(e < 1e-4, "stereo unpack ch {ch} bin {k} err {e}");
            }
        }
        let (mut l2, mut r2) = ([0.0f32; N], [0.0f32; N]);
        fft.irfft_stereo_480(&spec, &mut l2, &mut r2);
        let err = (0..N).map(|n| (l2[n] - left[n]).abs().max((r2[n] - right[n]).abs())).fold(0.0, f32::max);
        assert!(err < 1e-5, "stereo irfft(rfft(x)) round trip err {err}");
    }

    #[test]
    fn streaming_stft_istft_perfect_reconstruction_with_griffin_lim() {
        let (w, w_inv) = (periodic_hann(), griffin_lim_inverse_window());
        for n in 0..MRT3_STFT_HOP {
            let sum = w_inv[n] * w[n] + w_inv[n + MRT3_STFT_HOP] * w[n + MRT3_STFT_HOP];
            assert!((sum - 1.0).abs() < 1e-6, "Griffin-Lim window invariant at {n}: {sum}");
        }
        // Band-limited stereo input (< 0.45 fs, no Nyquist energy): chirp + dual tone left,
        // random-phase multi-sine noise right.
        const FRAMES: usize = 8;
        let total = FRAMES * MRT3_FRAME_SAMPLES;
        let fs = 48_000.0f64;
        let mut rng = 11u64;
        let tones: Vec<(f64, f64)> = (0..24)
            .map(|_| (50.0 + (uniform(&mut rng) as f64 * 0.5 + 0.5) * 0.4 * fs, uniform(&mut rng) as f64 * 3.0))
            .collect();
        let mut x = vec![0.0f32; total * 2];
        for n in 0..total {
            let t = n as f64 / fs;
            let dur = total as f64 / fs;
            let chirp = (2.0 * std::f64::consts::PI * (200.0 * t + 0.5 * (15_000.0 / dur) * t * t)).sin();
            let duo = (2.0 * std::f64::consts::PI * 440.0 * t).sin() + 0.5 * (2.0 * std::f64::consts::PI * 9_000.0 * t).cos();
            let noise: f64 = tones.iter().map(|(f, ph)| (2.0 * std::f64::consts::PI * f * t + ph).sin()).sum::<f64>() / 8.0;
            x[2 * n] = (0.4 * chirp + 0.3 * duo) as f32;
            x[2 * n + 1] = noise as f32;
        }
        let mut stft = StreamingStft::new();
        let mut istft = StreamingIstft::new();
        let mut spec = vec![0.0f32; FRAME_SPEC_FLOATS];
        let mut frames_spec = Vec::new();
        for m in 0..FRAMES {
            let emitted = stft.push_frame(&x[m * 3840..(m + 1) * 3840], &mut spec);
            assert_eq!(emitted, m > 0, "frame {m}: priming delay of one codec frame");
            if emitted {
                frames_spec.push(spec.clone());
            }
        }
        assert!(stft.flush_frame(&mut spec), "flush emits the final buffered frame");
        frames_spec.push(spec.clone());
        assert!(!stft.flush_frame(&mut spec), "a second flush has nothing to emit");

        // Offline reverse_causal (0, 959) STFT over the whole clip.
        let fft = Fft960::new();
        let mut padded = x.clone();
        padded.extend(std::iter::repeat(0.0).take(2 * (N - 1)));
        let (mut left, mut right) = ([0.0f32; N], [0.0f32; N]);
        let mut offline = [0.0f32; STEP_FLOATS];
        for k in 0..FRAMES * HOPS {
            for n in 0..N {
                left[n] = padded[2 * (k * MRT3_STFT_HOP + n)] * w[n];
                right[n] = padded[2 * (k * MRT3_STFT_HOP + n) + 1] * w[n];
            }
            fft.rfft_stereo_480(&left, &right, &mut offline);
            let streamed = &frames_spec[k / HOPS][(k % HOPS) * STEP_FLOATS..(k % HOPS + 1) * STEP_FLOATS];
            let err = streamed.iter().zip(offline.iter()).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(err < 1e-5, "streaming STFT step {k} vs offline reverse_causal err {err}");
        }

        let mut y = vec![0.0f32; total * 2];
        for (m, s) in frames_spec.iter().enumerate() {
            istft.push_frame(s, &mut y[m * 3840..(m + 1) * 3840]);
        }
        // Interior: the first hop has no overlap partner yet, and the last hop's window is cut by
        // the zero padding at EOF (a jump where w = 1), which is not band-limited.
        let err = (2 * MRT3_STFT_HOP..(total - MRT3_STFT_HOP) * 2).map(|i| (y[i] - x[i]).abs()).fold(0.0, f32::max);
        assert!(err < 1e-4, "interior STFT -> iSTFT reconstruction err {err} (zero sample shift)");
        istft.reset();
        let mut again = vec![0.0f32; 3840];
        istft.push_frame(&frames_spec[0], &mut again);
        assert_eq!(&again[..], &y[..3840], "reset restores the initial overlap-add state");
    }
}
