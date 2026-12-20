//! Strictly passive hybrid acoustic body resonator (`BodyResonator`):
//! - Low-frequency regime (`< f_xover`): `f64` damped complex modal rotators (`ModalBank`)
//! - Phase-coherent `LinkwitzRiley2` crossover
//! - Mid/high-frequency regime (`>= f_xover`): strictly passive 8- or 16-line orthogonal
//!   Householder / Fast-Hadamard Body FDN (`BodyFdn`) with per-line absorptive shelves

use std::f64::consts::{PI, TAU};

use crate::filter::{Biquad, LinkwitzRiley2, PassiveShelf1};
use crate::{clamp_sample_rate, flush_denormal, next_prime_at_least, sanitize};

/// Specification of a single damped structural/cavity acoustic mode.
#[derive(Clone, Copy, Debug)]
pub struct ModalSpec {
    /// Mode frequency `f_k` in Hz.
    pub freq_hz: f64,
    /// Exponential decay rate `sigma_k` in `s^-1` (`T60 = 6.9078 / sigma_k`, `Q = pi*f_k / sigma_k`).
    pub sigma: f64,
    /// Left-channel radiation gain weight.
    pub gain_l: f64,
    /// Right-channel radiation gain weight.
    pub gain_r: f64,
}

impl ModalSpec {
    /// Construct from frequency, exponential decay rate `sigma`, and stereo gains.
    #[inline]
    pub const fn new(freq_hz: f64, sigma: f64, gain_l: f64, gain_r: f64) -> Self {
        Self {
            freq_hz,
            sigma,
            gain_l,
            gain_r,
        }
    }

    /// Construct from frequency, quality factor `q`, and stereo gains.
    #[inline]
    pub fn from_q(freq_hz: f64, q: f64, gain_l: f64, gain_r: f64) -> Self {
        let sigma = PI * freq_hz.max(1.0) / q.max(0.5);
        Self {
            freq_hz,
            sigma,
            gain_l,
            gain_r,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ModalMode {
    re: f64,
    im: f64,
    rot_re: f64,
    rot_im: f64,
    g_in: f64,
    gain_l: f64,
    gain_r: f64,
}

/// Bank of strictly damped `f64` 2nd-order complex modal rotators:
/// `z_k[n] = r_k * e^{j * w_k * dt} * z_k[n - 1] + g_in,k * u[n]`, `r_k = exp(-sigma_k * dt) < 1`.
///
/// Supports both single-point mono driving and multi-tap spatial driving (e.g., 8 piano bridge
/// taps) without duplicating modal states.
#[derive(Clone, Debug)]
pub struct ModalBank {
    modes: Vec<ModalMode>,
    num_taps: usize,
    /// Flattened row-major spatial weights `tap_weights[tap * modes.len() + mode]`.
    tap_weights: Vec<f64>,
}

impl ModalBank {
    /// Construct a mono-driven modal bank at `sample_rate`.
    ///
    /// Modes above `0.48 * sample_rate` or non-positive frequencies are omitted cleanly.
    pub fn new(sample_rate: f64, specs: &[ModalSpec]) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let dt = 1.0 / fs;
        let mut modes = Vec::with_capacity(specs.len());
        for &s in specs {
            if !s.freq_hz.is_finite() || s.freq_hz <= 1.0 || s.freq_hz >= 0.48 * fs {
                continue;
            }
            let sigma = if s.sigma.is_finite() {
                s.sigma.max(0.05)
            } else {
                10.0
            };
            let r = (-sigma * dt).exp().min(1.0 - 1e-9);
            let wdt = TAU * s.freq_hz * dt;
            // Drive gain `1 - r` keeps resonant peak response invariant to sample rate!
            let g_in = 1.0 - r;
            modes.push(ModalMode {
                re: 0.0,
                im: 0.0,
                rot_re: r * wdt.cos(),
                rot_im: r * wdt.sin(),
                g_in,
                gain_l: if s.gain_l.is_finite() { s.gain_l } else { 0.0 },
                gain_r: if s.gain_r.is_finite() { s.gain_r } else { 0.0 },
            });
        }
        Self {
            modes,
            num_taps: 1,
            tap_weights: Vec::new(),
        }
    }

    /// Construct a multi-tap spatially weighted modal bank where `tap_weights_per_spec` has length
    /// `num_taps * specs.len()` (`tap * specs.len() + spec_idx`).
    pub fn with_tap_weights(
        sample_rate: f64,
        specs: &[ModalSpec],
        num_taps: usize,
        tap_weights_per_spec: &[f64],
    ) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let dt = 1.0 / fs;
        let num_taps = num_taps.max(1);
        let mut kept_indices = Vec::with_capacity(specs.len());
        let mut modes = Vec::with_capacity(specs.len());
        for (idx, &s) in specs.iter().enumerate() {
            if !s.freq_hz.is_finite() || s.freq_hz <= 1.0 || s.freq_hz >= 0.48 * fs {
                continue;
            }
            let sigma = if s.sigma.is_finite() {
                s.sigma.max(0.05)
            } else {
                10.0
            };
            let r = (-sigma * dt).exp().min(1.0 - 1e-9);
            let wdt = TAU * s.freq_hz * dt;
            modes.push(ModalMode {
                re: 0.0,
                im: 0.0,
                rot_re: r * wdt.cos(),
                rot_im: r * wdt.sin(),
                g_in: 1.0 - r,
                gain_l: if s.gain_l.is_finite() { s.gain_l } else { 0.0 },
                gain_r: if s.gain_r.is_finite() { s.gain_r } else { 0.0 },
            });
            kept_indices.push(idx);
        }

        let n_modes = modes.len();
        let mut tap_weights = vec![0.0; num_taps * n_modes];
        for t in 0..num_taps {
            for (m_idx, &orig_idx) in kept_indices.iter().enumerate() {
                let src = t * specs.len() + orig_idx;
                let w = tap_weights_per_spec.get(src).copied().unwrap_or(1.0);
                tap_weights[t * n_modes + m_idx] = if w.is_finite() { w } else { 0.0 };
            }
        }

        Self {
            modes,
            num_taps,
            tap_weights,
        }
    }

    /// Number of active modes below Nyquist.
    #[inline]
    pub fn len(&self) -> usize {
        self.modes.len()
    }

    /// Returns `true` if no modes are active.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.modes.is_empty()
    }

    /// Process a single mono excitation sample, returning stereo `(left, right)`.
    #[inline]
    pub fn process_mono(&mut self, u: f64) -> (f64, f64) {
        let mut out_l = 0.0;
        let mut out_r = 0.0;
        for m in &mut self.modes {
            let nr = m.rot_re * m.re - m.rot_im * m.im + m.g_in * u;
            let ni = m.rot_re * m.im + m.rot_im * m.re;
            m.re = nr;
            m.im = ni;
            out_l += m.gain_l * nr;
            out_r += m.gain_r * nr;
        }
        (out_l, out_r)
    }

    /// Process spatial multi-tap inputs `taps`, returning stereo `(left, right)`.
    #[inline]
    pub fn process_taps(&mut self, taps: &[f64]) -> (f64, f64) {
        if self.tap_weights.is_empty() {
            let mut sum = 0.0;
            for &x in taps {
                sum += x;
            }
            return self.process_mono(sum);
        }
        let n_modes = self.modes.len();
        let n_taps = taps.len().min(self.num_taps);
        let mut out_l = 0.0;
        let mut out_r = 0.0;
        for (m_idx, m) in self.modes.iter_mut().enumerate() {
            let mut drive = 0.0;
            for (t, &x) in taps.iter().enumerate().take(n_taps) {
                if x != 0.0 {
                    drive += self.tap_weights[t * n_modes + m_idx] * x;
                }
            }
            let nr = m.rot_re * m.re - m.rot_im * m.im + m.g_in * drive;
            let ni = m.rot_re * m.im + m.rot_im * m.re;
            m.re = nr;
            m.im = ni;
            out_l += m.gain_l * nr;
            out_r += m.gain_r * nr;
        }
        (out_l, out_r)
    }

    /// Total modal Lyapunov state energy `sum(|z_k|^2)`.
    pub fn energy(&self) -> f64 {
        let mut e = 0.0;
        for m in &self.modes {
            e += m.re * m.re + m.im * m.im;
        }
        e
    }

    /// Reset all modal states to zero.
    pub fn clear(&mut self) {
        for m in &mut self.modes {
            m.re = 0.0;
            m.im = 0.0;
        }
    }

    /// Flush subnormal modal states to zero.
    pub fn flush_denormals(&mut self) {
        for m in &mut self.modes {
            m.re = flush_denormal(m.re);
            m.im = flush_denormal(m.im);
        }
    }
}

/// Lossless orthogonal feedback mixing matrix (`Q^T * Q = I`) for FDN resonators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackMatrix {
    /// Householder reflection `Q = I - (2/N) * 1 * 1^T` (`O(N)`).
    Householder,
    /// Normalized Fast Walsh-Hadamard transform `H_N / sqrt(N)` (`O(N log N)`, power-of-2 `N`).
    Hadamard,
}

/// Apply an orthogonal Householder or Fast-Hadamard transform in-place (`||Q x||_2 == ||x||_2`).
#[inline]
pub fn apply_orthogonal_matrix<const N: usize>(matrix: FeedbackMatrix, buf: &mut [f64; N]) {
    match matrix {
        FeedbackMatrix::Householder => {
            let mut sum = 0.0;
            for &x in buf.iter() {
                sum += x;
            }
            let sub = sum * (2.0 / (N as f64));
            for x in buf.iter_mut() {
                *x -= sub;
            }
        }
        FeedbackMatrix::Hadamard => {
            debug_assert!(N.is_power_of_two());
            let mut h = 1usize;
            while h < N {
                let mut i = 0usize;
                while i < N {
                    for j in i..(i + h) {
                        let u = buf[j];
                        let v = buf[j + h];
                        buf[j] = u + v;
                        buf[j + h] = u - v;
                    }
                    i += h * 2;
                }
                h *= 2;
            }
            let scale = 1.0 / (N as f64).sqrt();
            for x in buf.iter_mut() {
                *x *= scale;
            }
        }
    }
}

#[derive(Clone, Debug)]
struct FixedDelay {
    buf: Vec<f64>,
    mask: usize,
    write_pos: usize,
    len: usize,
}

impl FixedDelay {
    fn new(len: usize) -> Self {
        let len = len.max(2);
        let cap = (len + 2).next_power_of_two().max(8);
        Self {
            buf: vec![0.0; cap],
            mask: cap - 1,
            write_pos: 0,
            len,
        }
    }

    #[inline]
    fn read(&self) -> f64 {
        let idx = self.write_pos.wrapping_sub(self.len) & self.mask;
        self.buf[idx]
    }

    #[inline]
    fn push(&mut self, x: f64) {
        self.buf[self.write_pos] = x;
        self.write_pos = (self.write_pos + 1) & self.mask;
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.write_pos = 0;
    }

    fn flush_denormals(&mut self) {
        for x in &mut self.buf {
            *x = flush_denormal(*x);
        }
    }

    fn energy(&self) -> f64 {
        let mut sum = 0.0;
        for d in 1..=self.len {
            let v = self.buf[self.write_pos.wrapping_sub(d) & self.mask];
            sum += v * v;
        }
        sum
    }
}

/// Strictly passive `N`-line orthogonal Feedback Delay Network (FDN) for dense mid/high-frequency
/// wooden body resonances (`N = 8` or `N = 16`).
///
/// Guarantees unconditional passivity: orthogonal matrix `Q` (`Q^T Q = I`) + per-line passive
/// 1-pole absorptive shelves `|H_{d,i}(e^{jw})| <= g_{0,i} < 1`.
#[derive(Clone, Debug)]
pub struct BodyFdn<const N: usize> {
    lines: [FixedDelay; N],
    shelves: [PassiveShelf1; N],
    matrix: FeedbackMatrix,
    in_gains: [f64; N],
    out_l: [f64; N],
    out_r: [f64; N],
    tick: u32,
}

/// 8-line passive acoustic body FDN (guitar, harp, kantele, violin/cello corpus).
pub type BodyFdn8 = BodyFdn<8>;

/// 16-line passive acoustic body FDN (concert grand piano spruce soundboard).
pub type BodyFdn16 = BodyFdn<16>;

impl<const N: usize> BodyFdn<N> {
    /// Construct a passive `N`-line body FDN from target delay lengths in milliseconds (converted
    /// to strictly distinct mutually prime sample counts), orthogonal mixing matrix, low/high
    /// frequency `T60` decay times in seconds, and shelf transition frequency `damp_fc` in Hz.
    pub fn new(
        sample_rate: f64,
        matrix: FeedbackMatrix,
        delay_ms: [f64; N],
        t60_low: f64,
        t60_high: f64,
        damp_fc: f64,
    ) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let t_lo = t60_low.max(0.005);
        let t_hi = t60_high.clamp(0.002, t_lo);
        let fc = damp_fc.clamp(100.0, 0.45 * fs);

        // Assign strictly distinct prime delay lengths in samples.
        let mut lengths = [0usize; N];
        for i in 0..N {
            let base = ((delay_ms[i].max(0.4) * 1e-3 * fs).round() as usize).max(7);
            let mut p = next_prime_at_least(base);
            while lengths[..i].contains(&p) {
                p = next_prime_at_least(p + 2);
            }
            lengths[i] = p;
        }

        let lines = std::array::from_fn(|i| FixedDelay::new(lengths[i]));
        let shelves = std::array::from_fn(|i| {
            let delay_sec = (lengths[i] as f64) / fs;
            let mut sh = PassiveShelf1::from_t60(fs, delay_sec, t_lo, t_hi, fc);
            // Enforce strict sub-unity passivity margin even for extreme T60 settings.
            if sh.g_dc() > 0.998 {
                sh.set_params(fs, 0.998, sh.g_nyq().min(0.995), fc);
            }
            sh
        });

        let inv_sqrt_n = 1.0 / (N as f64).sqrt();
        let mut in_gains = [0.0; N];
        let mut out_l = [0.0; N];
        let mut out_r = [0.0; N];
        for i in 0..N {
            let sign_in = if i % 2 == 0 { 1.0 } else { -1.0 };
            let sign_l = if (i / 2) % 2 == 0 { 1.0 } else { -1.0 };
            let sign_r = if ((i + 1) / 2) % 2 == 0 { 1.0 } else { -1.0 };
            // Gentle stereo decorrelation: even lines lean left, odd lines lean right.
            let pan_l = if i % 2 == 0 { 0.85 } else { 0.52 };
            let pan_r = if i % 2 == 1 { 0.85 } else { 0.52 };
            in_gains[i] = sign_in * inv_sqrt_n;
            out_l[i] = sign_l * pan_l * inv_sqrt_n;
            out_r[i] = sign_r * pan_r * inv_sqrt_n;
        }

        Self {
            lines,
            shelves,
            matrix,
            in_gains,
            out_l,
            out_r,
            tick: 0,
        }
    }

    /// Process per-line input drives `inputs`, returning stereo `(left, right)`.
    #[inline]
    pub fn process_lines(&mut self, inputs: &[f64; N]) -> (f64, f64) {
        let mut damped = [0.0; N];
        let mut out_l = 0.0;
        let mut out_r = 0.0;
        for i in 0..N {
            let delayed = self.lines[i].read();
            let d = self.shelves[i].process(delayed);
            damped[i] = d;
            out_l += self.out_l[i] * d;
            out_r += self.out_r[i] * d;
        }

        apply_orthogonal_matrix(self.matrix, &mut damped);

        for i in 0..N {
            self.lines[i].push(damped[i] + inputs[i]);
        }

        self.tick = self.tick.wrapping_add(1);
        if self.tick & 63 == 0 {
            self.flush_shelf_denormals();
        }
        (sanitize(out_l), sanitize(out_r))
    }

    /// Process one mono excitation sample, returning stereo `(left, right)`.
    #[inline]
    pub fn process_mono(&mut self, u: f64) -> (f64, f64) {
        let mut inputs = [0.0; N];
        for i in 0..N {
            inputs[i] = self.in_gains[i] * u;
        }
        self.process_lines(&inputs)
    }

    /// Process stereo excitation `(u_l, u_r)` (even lines driven by left, odd lines by right).
    #[inline]
    pub fn process_stereo(&mut self, u_l: f64, u_r: f64) -> (f64, f64) {
        let scale = (2.0 / (N as f64)).sqrt();
        let mut inputs = [0.0; N];
        for i in 0..N {
            let sign = if (i / 2) % 2 == 0 { 1.0 } else { -1.0 };
            inputs[i] = sign * scale * if i % 2 == 0 { u_l } else { u_r };
        }
        self.process_lines(&inputs)
    }

    /// Total energy stored in all FDN delay lines (for passivity/decay verification).
    pub fn energy(&self) -> f64 {
        let mut e = 0.0;
        for l in &self.lines {
            e += l.energy();
        }
        e
    }

    /// Reset all delay lines and shelves to zero.
    pub fn clear(&mut self) {
        for i in 0..N {
            self.lines[i].clear();
            self.shelves[i].clear();
        }
        self.tick = 0;
    }

    /// Flush subnormal values in shelves and delay buffers.
    pub fn flush_denormals(&mut self) {
        for i in 0..N {
            self.shelves[i].flush_denormals();
            self.lines[i].flush_denormals();
        }
    }

    #[inline]
    fn flush_shelf_denormals(&mut self) {
        for s in &mut self.shelves {
            s.flush_denormals();
        }
    }
}

impl BodyFdn8 {
    /// Standard 8-line passive wooden instrument corpus FDN (`1.7..8.5 ms` plate-wave reflections).
    pub fn wood_body(sample_rate: f64, t60_low: f64, t60_high: f64, damp_fc: f64) -> Self {
        let delays_ms = [1.73, 2.31, 3.07, 3.89, 4.79, 5.87, 7.09, 8.53];
        Self::new(
            sample_rate,
            FeedbackMatrix::Householder,
            delays_ms,
            t60_low,
            t60_high,
            damp_fc,
        )
    }
}

impl BodyFdn16 {
    /// Standard 16-line passive spruce grand-piano soundboard FDN (`1.6..8.8 ms` plate-wave
    /// reflections, normalized Fast-Hadamard mixing).
    pub fn spruce_soundboard(sample_rate: f64, t60_low: f64, t60_high: f64, damp_fc: f64) -> Self {
        let delays_ms = [
            1.61, 1.97, 2.39, 2.83, 3.29, 3.73, 4.21, 4.67, 5.19, 5.69, 6.23, 6.77, 7.31, 7.83,
            8.33, 8.81,
        ];
        Self::new(
            sample_rate,
            FeedbackMatrix::Hadamard,
            delays_ms,
            t60_low,
            t60_high,
            damp_fc,
        )
    }
}

#[derive(Clone, Debug)]
enum BodyFdnKind {
    Lines8(BodyFdn8),
    Lines16(BodyFdn16),
}

/// Strictly passive full-band hybrid wooden body resonator combining:
/// - `LinkwitzRiley2` phase-coherent crossover at `f_xover`
/// - `ModalBank` (`f64` damped complex rotators) for `< f_xover`
/// - 8- or 16-line orthogonal `BodyFdn` for `>= f_xover`
/// - Optional 2nd-order Butterworth dipole radiation HPF
#[derive(Clone, Debug)]
pub struct BodyResonator {
    crossovers: Vec<LinkwitzRiley2>,
    modals: ModalBank,
    fdn: BodyFdnKind,
    /// Per-tap spatial injection gains across up to 16 FDN lines.
    tap_fdn_gains: Vec<[f64; 16]>,
    rad_hpf_l: Option<Biquad>,
    rad_hpf_r: Option<Biquad>,
    modal_gain: f64,
    fdn_gain: f64,
    tick: u32,
}

impl BodyResonator {
    /// Construct a mono-input 8-line hybrid body resonator (guitar, harp, kantele, violin/cello).
    pub fn new_8line(
        sample_rate: f64,
        f_xover: f64,
        modes: &[ModalSpec],
        t60_low: f64,
        t60_high: f64,
        damp_fc: f64,
        radiation_hpf_hz: Option<f64>,
    ) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let (rad_hpf_l, rad_hpf_r) = match radiation_hpf_hz {
            Some(fc) if fc > 1.0 => (
                Some(Biquad::highpass_butterworth(fs, fc)),
                Some(Biquad::highpass_butterworth(fs, fc)),
            ),
            _ => (None, None),
        };
        Self {
            crossovers: vec![LinkwitzRiley2::new(fs, f_xover)],
            modals: ModalBank::new(fs, modes),
            fdn: BodyFdnKind::Lines8(BodyFdn8::wood_body(fs, t60_low, t60_high, damp_fc)),
            tap_fdn_gains: Vec::new(),
            rad_hpf_l,
            rad_hpf_r,
            modal_gain: 1.0,
            fdn_gain: 1.0,
            tick: 0,
        }
    }

    /// Construct a multi-tap 16-line hybrid body resonator (e.g., 8-tap concert grand piano
    /// spruce soundboard with analytical mode shapes and spatialized FDN injection).
    #[allow(clippy::too_many_arguments)]
    pub fn new_16line_multitap(
        sample_rate: f64,
        f_xover: f64,
        modes: &[ModalSpec],
        num_taps: usize,
        modal_tap_weights: &[f64],
        t60_low: f64,
        t60_high: f64,
        damp_fc: f64,
        radiation_hpf_hz: Option<f64>,
    ) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let num_taps = num_taps.max(1);
        let crossovers = (0..num_taps)
            .map(|_| LinkwitzRiley2::new(fs, f_xover))
            .collect();
        let modals = ModalBank::with_tap_weights(fs, modes, num_taps, modal_tap_weights);
        let fdn = BodyFdnKind::Lines16(BodyFdn16::spruce_soundboard(fs, t60_low, t60_high, damp_fc));

        // Distribute each spatial tap across the 16 lines with stereo pan progression (bass left ->
        // treble right) and alternating signs for smooth modal decorrelation.
        let mut tap_fdn_gains = vec![[0.0; 16]; num_taps];
        let norm = 1.0 / 4.0; // 1 / sqrt(16)
        for (t, row) in tap_fdn_gains.iter_mut().enumerate() {
            let u = if num_taps > 1 {
                t as f64 / (num_taps - 1) as f64
            } else {
                0.5
            };
            let w_even = (1.0 - 0.65 * u).max(0.25);
            let w_odd = (0.35 + 0.65 * u).max(0.25);
            let renorm = norm / (0.5 * (w_even * w_even + w_odd * w_odd)).sqrt();
            for (line, slot) in row.iter_mut().enumerate() {
                let sign = if ((t + line) & 1) == 0 { 1.0 } else { -1.0 };
                let side = if (line & 1) == 0 { w_even } else { w_odd };
                *slot = sign * side * renorm;
            }
        }

        let (rad_hpf_l, rad_hpf_r) = match radiation_hpf_hz {
            Some(fc) if fc > 1.0 => (
                Some(Biquad::highpass_butterworth(fs, fc)),
                Some(Biquad::highpass_butterworth(fs, fc)),
            ),
            _ => (None, None),
        };

        Self {
            crossovers,
            modals,
            fdn,
            tap_fdn_gains,
            rad_hpf_l,
            rad_hpf_r,
            modal_gain: 1.0,
            fdn_gain: 1.0,
            tick: 0,
        }
    }

    /// Set output balance gains between the low-frequency modal bank and high-frequency FDN.
    #[inline]
    pub fn set_band_gains(&mut self, modal_gain: f64, fdn_gain: f64) {
        self.modal_gain = if modal_gain.is_finite() {
            modal_gain.max(0.0)
        } else {
            1.0
        };
        self.fdn_gain = if fdn_gain.is_finite() {
            fdn_gain.max(0.0)
        } else {
            1.0
        };
    }

    /// Process one mono excitation sample, returning stereo `(left, right)`.
    #[inline]
    pub fn process_mono(&mut self, u: f64) -> (f64, f64) {
        let (lo, hi) = self.crossovers[0].split(u);
        let (ml, mr) = self.modals.process_mono(lo);
        let (fl, fr) = match &mut self.fdn {
            BodyFdnKind::Lines8(f) => f.process_mono(hi),
            BodyFdnKind::Lines16(f) => f.process_mono(hi),
        };
        self.finalize_output(
            self.modal_gain * ml + self.fdn_gain * fl,
            self.modal_gain * mr + self.fdn_gain * fr,
        )
    }

    /// Process spatial multi-tap excitations `taps` (e.g., 8 bridge regions), returning stereo
    /// `(left, right)`. Zero heap allocations.
    #[inline]
    pub fn process_taps(&mut self, taps: &[f64]) -> (f64, f64) {
        if self.crossovers.len() <= 1 {
            let mut sum = 0.0;
            for &x in taps {
                sum += x;
            }
            return self.process_mono(sum);
        }

        // Stack-allocated split buffer (supports up to 16 bridge taps with zero heap allocation).
        let n_taps = taps.len().min(self.crossovers.len()).min(16);
        let mut lo_taps = [0.0; 16];
        let mut hi_fdn = [0.0; 16];
        let mut hi_sum = 0.0;

        for i in 0..n_taps {
            let (lo, hi) = self.crossovers[i].split(taps[i]);
            lo_taps[i] = lo;
            hi_sum += hi;
            if let Some(gains) = self.tap_fdn_gains.get(i) {
                if hi != 0.0 {
                    for line in 0..16 {
                        hi_fdn[line] += gains[line] * hi;
                    }
                }
            }
        }

        let (ml, mr) = self.modals.process_taps(&lo_taps[..n_taps]);
        let (fl, fr) = match &mut self.fdn {
            BodyFdnKind::Lines8(f) => f.process_mono(hi_sum),
            BodyFdnKind::Lines16(f) => {
                if self.tap_fdn_gains.is_empty() {
                    f.process_mono(hi_sum)
                } else {
                    f.process_lines(&hi_fdn)
                }
            }
        };

        self.finalize_output(
            self.modal_gain * ml + self.fdn_gain * fl,
            self.modal_gain * mr + self.fdn_gain * fr,
        )
    }

    #[inline]
    fn finalize_output(&mut self, mut l: f64, mut r: f64) -> (f64, f64) {
        if let Some(hpf) = &mut self.rad_hpf_l {
            l = hpf.process(l);
        }
        if let Some(hpf) = &mut self.rad_hpf_r {
            r = hpf.process(r);
        }
        self.tick = self.tick.wrapping_add(1);
        if self.tick & 63 == 0 {
            self.modals.flush_denormals();
            for x in &mut self.crossovers {
                x.flush_denormals();
            }
            if let Some(hpf) = &mut self.rad_hpf_l {
                hpf.flush_denormals();
            }
            if let Some(hpf) = &mut self.rad_hpf_r {
                hpf.flush_denormals();
            }
        }
        (sanitize(l), sanitize(r))
    }

    /// Total internal stored energy across modals and FDN lines.
    pub fn energy(&self) -> f64 {
        let fdn_e = match &self.fdn {
            BodyFdnKind::Lines8(f) => f.energy(),
            BodyFdnKind::Lines16(f) => f.energy(),
        };
        self.modals.energy() + fdn_e
    }

    /// Reset all state to zero.
    pub fn clear(&mut self) {
        for x in &mut self.crossovers {
            x.clear();
        }
        self.modals.clear();
        match &mut self.fdn {
            BodyFdnKind::Lines8(f) => f.clear(),
            BodyFdnKind::Lines16(f) => f.clear(),
        }
        if let Some(hpf) = &mut self.rad_hpf_l {
            hpf.clear();
        }
        if let Some(hpf) = &mut self.rad_hpf_r {
            hpf.clear();
        }
        self.tick = 0;
    }

    /// Flush all subnormal states to zero.
    pub fn flush_denormals(&mut self) {
        for x in &mut self.crossovers {
            x.flush_denormals();
        }
        self.modals.flush_denormals();
        match &mut self.fdn {
            BodyFdnKind::Lines8(f) => f.flush_denormals(),
            BodyFdnKind::Lines16(f) => f.flush_denormals(),
        }
        if let Some(hpf) = &mut self.rad_hpf_l {
            hpf.flush_denormals();
        }
        if let Some(hpf) = &mut self.rad_hpf_r {
            hpf.flush_denormals();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orthogonal_matrices_preserve_l2_norm_exactly() {
        let v8 = [1.0, -0.5, 0.25, 0.75, -1.2, 0.3, -0.8, 0.6];
        let norm8: f64 = v8.iter().map(|x| x * x).sum();
        for &m in &[FeedbackMatrix::Householder, FeedbackMatrix::Hadamard] {
            let mut x = v8;
            apply_orthogonal_matrix(m, &mut x);
            let after: f64 = x.iter().map(|v| v * v).sum();
            assert!((after - norm8).abs() < 1e-13);
        }

        let v16 = [
            0.5, -0.3, 1.1, 0.2, -0.9, 0.4, 0.7, -0.6, 0.8, -0.2, 0.1, -1.0, 0.3, 0.9, -0.4, 0.6,
        ];
        let norm16: f64 = v16.iter().map(|x| x * x).sum();
        for &m in &[FeedbackMatrix::Householder, FeedbackMatrix::Hadamard] {
            let mut x = v16;
            apply_orthogonal_matrix(m, &mut x);
            let after: f64 = x.iter().map(|v| v * v).sum();
            assert!((after - norm16).abs() < 1e-12);
        }
    }

    #[test]
    fn body_resonator_is_strictly_passive_and_decays_monotonically() {
        let fs = 48_000.0;
        let modes = [
            ModalSpec::from_q(98.0, 12.0, 0.9, 0.8),
            ModalSpec::from_q(195.0, 18.0, -0.8, -0.9),
            ModalSpec::from_q(380.0, 20.0, 0.6, 0.7),
            ModalSpec::from_q(640.0, 22.0, 0.5, -0.5),
            ModalSpec::from_q(890.0, 24.0, -0.4, 0.5),
        ];
        let mut body = BodyResonator::new_8line(fs, 1000.0, &modes, 0.12, 0.035, 3500.0, Some(82.0));

        // Drive with unit impulse, then measure window RMS over 0.5 s
        let mut win_rms = [0.0_f64; 5];
        let win_len = 4800usize; // 100 ms per window
        for w in 0..5 {
            let mut sum_sq = 0.0;
            for i in 0..win_len {
                let x = if w == 0 && i == 0 { 1.0 } else { 0.0 };
                let (l, r) = body.process_mono(x);
                assert!(l.is_finite() && r.is_finite());
                assert!(!l.is_subnormal() && !r.is_subnormal());
                sum_sq += 0.5 * (l * l + r * r);
            }
            win_rms[w] = (sum_sq / win_len as f64).sqrt();
        }
        assert!(win_rms[0] > 1e-3, "body impulse response too quiet");
        for w in 1..5 {
            assert!(
                win_rms[w] < win_rms[w - 1],
                "body energy did not decay monotonically: {:?}",
                win_rms
            );
        }
        assert!(
            win_rms[4] < win_rms[0] * 0.01,
            "body did not decay by >= 40 dB after 0.5s: {:?}",
            win_rms
        );

        // Also test 16-line multi-tap spruce soundboard with stereo separation between left/right taps
        let mut weights = vec![0.0; 8 * modes.len()];
        for t in 0..8 {
            let x_b = 0.12 + 0.77 * (t as f64 / 7.0);
            for m in 0..modes.len() {
                weights[t * modes.len() + m] = (PI * ((m + 1) as f64) * x_b).sin();
            }
        }
        let mut board = BodyResonator::new_16line_multitap(
            fs,
            1000.0,
            &modes,
            8,
            &weights,
            0.09,
            0.025,
            3000.0,
            Some(82.0),
        );
        let mut e_left_tap = (0.0, 0.0);
        for i in 0..2048 {
            let mut taps = [0.0; 8];
            if i == 0 {
                taps[0] = 1.0; // bass (left) tap
            }
            let (l, r) = board.process_taps(&taps);
            assert!(l.is_finite() && r.is_finite());
            e_left_tap.0 += l * l;
            e_left_tap.1 += r * r;
        }
        assert!(
            e_left_tap.0 > e_left_tap.1,
            "bass tap should lean left: L={} R={}",
            e_left_tap.0,
            e_left_tap.1
        );
    }
}
