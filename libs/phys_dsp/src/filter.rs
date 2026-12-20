//! Strictly passive frequency-dependent loss filters, exact 0-degree constant-peak RBJ bandpass
//! filters, Butterworth filters, Linkwitz-Riley crossovers, DC blockers, and 1-pole filters.

use std::f64::consts::{PI, TAU};

use crate::{clamp_sample_rate, flush_denormal};

/// Strictly passive 1st-order high-frequency cut shelf (bilinear RC lag network).
///
/// Satisfies `|H(e^{jw})| <= g_dc <= 1.0` unconditionally for all `w in [0, pi]`, with DC gain
/// `g_dc` and Nyquist gain `g_nyq <= g_dc`.
#[derive(Clone, Debug)]
pub struct PassiveShelf1 {
    b0: f64,
    b1: f64,
    a1: f64,
    s0: f64,
    g_dc: f64,
    g_nyq: f64,
}

impl PassiveShelf1 {
    /// Construct from DC gain `g_dc in (0, 1]`, Nyquist gain `g_nyq in (0, g_dc]`, and transition
    /// frequency `fc` in Hz.
    pub fn new(sample_rate: f64, g_dc: f64, g_nyq: f64, fc: f64) -> Self {
        let mut s = Self {
            b0: 1.0,
            b1: 0.0,
            a1: 0.0,
            s0: 0.0,
            g_dc: 1.0,
            g_nyq: 1.0,
        };
        s.set_params(sample_rate, g_dc, g_nyq, fc);
        s
    }

    /// Construct directly from prewarped `k = tan(pi * fc / fs) > 0`, DC gain `g_dc in (0, 1]`,
    /// and shelf ratio `g_m = g_nyq / g_dc in (0, 1]`.
    pub fn from_k(g_dc: f64, g_m: f64, k: f64) -> Self {
        let mut s = Self {
            b0: 1.0,
            b1: 0.0,
            a1: 0.0,
            s0: 0.0,
            g_dc: 1.0,
            g_nyq: 1.0,
        };
        s.set_from_k(g_dc, g_m, k);
        s
    }

    /// Construct for an FDN or waveguide delay line of length `delay_sec` with low-frequency decay
    /// time `t60_low` and high-frequency decay time `t60_high <= t60_low` transitioning near `fc`.
    pub fn from_t60(
        sample_rate: f64,
        delay_sec: f64,
        t60_low: f64,
        t60_high: f64,
        fc: f64,
    ) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let delay = delay_sec.max(1.0 / fs);
        let t_lo = t60_low.max(1e-3);
        let t_hi = t60_high.clamp(1e-4, t_lo);
        // 10^(-3 * tau / T60) = exp(-ln(1000) * tau / T60)
        const LN_1000: f64 = 6.907_755_278_982_137;
        let g_dc = (-LN_1000 * delay / t_lo).exp().clamp(1e-6, 1.0 - 1e-9);
        let g_nyq = (-LN_1000 * delay / t_hi).exp().clamp(1e-6, g_dc);
        Self::new(fs, g_dc, g_nyq, fc)
    }

    /// Update shelf parameters without clearing filter state.
    pub fn set_params(&mut self, sample_rate: f64, g_dc: f64, g_nyq: f64, fc: f64) {
        let fs = clamp_sample_rate(sample_rate);
        let g_dc = if g_dc.is_finite() {
            g_dc.clamp(1e-9, 1.0)
        } else {
            0.99
        };
        let g_nyq = if g_nyq.is_finite() {
            g_nyq.clamp(1e-9, g_dc)
        } else {
            g_dc
        };
        let fc = if fc.is_finite() {
            fc.clamp(1.0, 0.49 * fs)
        } else {
            0.1 * fs
        };
        let k = (PI * fc / fs).tan().max(1e-6);
        self.set_from_k(g_dc, g_nyq / g_dc, k);
    }

    /// Update shelf parameters from prewarped `k = tan(pi * fc / fs)` without clearing state.
    pub fn set_from_k(&mut self, g_dc: f64, g_m: f64, k: f64) {
        let g_dc = if g_dc.is_finite() {
            g_dc.clamp(1e-9, 1.0)
        } else {
            0.99
        };
        let g_m = if g_m.is_finite() {
            g_m.clamp(1e-9, 1.0)
        } else {
            1.0
        };
        let k = if k.is_finite() {
            k.clamp(1e-6, 1e4)
        } else {
            1.0
        };
        let inv = 1.0 / (k + 1.0);
        self.b0 = g_dc * (k + g_m) * inv;
        self.b1 = g_dc * (k - g_m) * inv;
        self.a1 = (k - 1.0) * inv;
        self.g_dc = g_dc;
        self.g_nyq = g_dc * g_m;
    }

    /// Configured DC gain `<= 1.0`.
    #[inline]
    pub fn g_dc(&self) -> f64 {
        self.g_dc
    }

    /// Configured Nyquist gain `<= g_dc`.
    #[inline]
    pub fn g_nyq(&self) -> f64 {
        self.g_nyq
    }

    /// Process one sample in `f64` Direct Form II Transposed.
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.s0;
        self.s0 = self.b1 * x - self.a1 * y;
        y
    }

    /// Complex frequency response `(re, im)` at angular frequency `omega` (`rad/sample`).
    pub fn response(&self, omega: f64) -> (f64, f64) {
        let cw = omega.cos();
        let sw = -omega.sin();
        let num_re = self.b0 + self.b1 * cw;
        let num_im = self.b1 * sw;
        let den_re = 1.0 + self.a1 * cw;
        let den_im = self.a1 * sw;
        let mag2 = den_re * den_re + den_im * den_im;
        if mag2 <= 1e-30 {
            return (self.g_dc, 0.0);
        }
        (
            (num_re * den_re + num_im * den_im) / mag2,
            (num_im * den_re - num_re * den_im) / mag2,
        )
    }

    /// Magnitude `|H(e^{jw})|` at angular frequency `omega`.
    #[inline]
    pub fn magnitude(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        re.hypot(im)
    }

    /// Phase lag `-arg H(e^{jw})` in radians.
    #[inline]
    pub fn phase_lag(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        -im.atan2(re)
    }

    /// Phase delay in samples (`phase_lag(omega) / omega`).
    #[inline]
    pub fn phase_delay(&self, omega: f64) -> f64 {
        if omega.abs() < 1e-9 {
            // Exact DC phase delay of (b0 + b1 z^-1) / (1 + a1 z^-1)
            let b_sum = self.b0 + self.b1;
            let a_sum = 1.0 + self.a1;
            if b_sum.abs() > 1e-15 && a_sum.abs() > 1e-15 {
                self.b1 / b_sum - self.a1 / a_sum
            } else {
                0.0
            }
        } else {
            self.phase_lag(omega) / omega
        }
    }

    /// Reset filter state to zero.
    #[inline]
    pub fn clear(&mut self) {
        self.s0 = 0.0;
    }

    /// Flush subnormal state to zero.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.s0 = flush_denormal(self.s0);
    }
}

/// Strictly passive 2-stage frequency-dependent waveguide loop loss filter:
/// `H_loss(z) = g_dc * H_shelf(z; g_m, w_m) * H_lp1(z; a_h)`.
///
/// Unconditionally satisfies `|H_loss(e^{jw})| <= g_dc < 1.0` at every frequency and sample rate.
#[derive(Clone, Debug)]
pub struct PassiveLoss {
    g_dc: f64,
    shelf: PassiveShelf1,
    a_h: f64,
    lp_state: f64,
}

impl PassiveLoss {
    /// Construct directly from explicit passive parameters (`0 < g_dc < 1`, `g_m in (0, 1]`,
    /// `fc_shelf` in Hz, `a_h in [0, 0.85]`).
    pub fn from_params(
        sample_rate: f64,
        g_dc: f64,
        g_m: f64,
        fc_shelf: f64,
        a_h: f64,
    ) -> Self {
        let g_dc = if g_dc.is_finite() {
            g_dc.clamp(1e-6, 1.0 - 1e-12)
        } else {
            0.995
        };
        let g_m = if g_m.is_finite() {
            g_m.clamp(1e-4, 1.0)
        } else {
            1.0
        };
        let a_h = if a_h.is_finite() {
            a_h.clamp(0.0, 0.85)
        } else {
            0.0
        };
        Self {
            g_dc,
            shelf: PassiveShelf1::new(sample_rate, g_dc, g_dc * g_m, fc_shelf),
            a_h,
            lp_state: 0.0,
        }
    }

    /// Fit a strictly passive 2-stage loop loss filter to the physical decay law
    /// `sigma(f) = b1 + b2 * f + b3 * f^2` (`|H_target(f)| = exp(-sigma(f) / f1)`)
    /// via closed-form 2-point shelf match + bounded 3-point least-squares refinement.
    pub fn fit(sample_rate: f64, f1: f64, b1: f64, b2: f64, b3: f64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let f1 = if f1.is_finite() {
            f1.clamp(1.0, 0.45 * fs)
        } else {
            440.0
        };
        let b1 = if b1.is_finite() { b1.max(0.0) } else { 0.0 };
        let b2 = if b2.is_finite() { b2.max(0.0) } else { 0.0 };
        let b3 = if b3.is_finite() { b3.max(0.0) } else { 0.0 };

        let g_dc = (-b1 / f1).exp().clamp(1e-6, 1.0 - 1e-12);
        if b2 <= 1e-15 && b3 <= 1e-18 {
            return Self {
                g_dc,
                shelf: PassiveShelf1::from_k(g_dc, 1.0, 1.0),
                a_h: 0.0,
                lp_state: 0.0,
            };
        }

        // Three anchor frequencies per spec: f1, min(0.12*fs, 12*f1), min(0.35*fs, 40*f1)
        let f_lo = f1.min(0.30 * fs);
        let mut f_mid = (12.0 * f_lo).min(0.12 * fs);
        let mut f_hi = (40.0 * f_lo).min(0.35 * fs);
        if f_hi <= f_lo * 1.25 {
            f_hi = (f_lo * 1.4).min(0.44 * fs);
        }
        if f_mid <= f_lo * 1.05 || f_mid >= f_hi * 0.95 {
            f_mid = (f_lo * f_hi).sqrt();
        }

        let freqs = [f_lo, f_mid, f_hi];
        let omegas = [TAU * freqs[0] / fs, TAU * freqs[1] / fs, TAU * freqs[2] / fs];
        let tan2 = [
            (0.5 * omegas[0]).tan().powi(2),
            (0.5 * omegas[1]).tan().powi(2),
            (0.5 * omegas[2]).tan().powi(2),
        ];
        let sin2 = [
            (0.5 * omegas[0]).sin().powi(2),
            (0.5 * omegas[1]).sin().powi(2),
            (0.5 * omegas[2]).sin().powi(2),
        ];
        let target_ln = [
            -(b2 * freqs[0] + b3 * freqs[0] * freqs[0]) / f1,
            -(b2 * freqs[1] + b3 * freqs[1] * freqs[1]) / f1,
            -(b2 * freqs[2] + b3 * freqs[2] * freqs[2]) / f1,
        ];
        // Weight anchors evenly (slight emphasis on mid/hi shape while preserving fundamental).
        let weights = [1.5, 1.0, 1.0];

        let eval_cost = |g_m: f64, k: f64, a_h: f64| -> f64 {
            let k2 = k * k;
            let gm2 = g_m * g_m;
            let one_m_a = 1.0 - a_h;
            let one_m_a2 = one_m_a * one_m_a;
            let mut err = 0.0;
            for i in 0..3 {
                let shelf_mag2 = (k2 + gm2 * tan2[i]) / (k2 + tan2[i]);
                let lp_mag2 = one_m_a2 / (one_m_a2 + 4.0 * a_h * sin2[i]);
                let pred_ln = 0.5 * (shelf_mag2 * lp_mag2).max(1e-30).ln();
                let diff = pred_ln - target_ln[i];
                err += weights[i] * diff * diff;
            }
            err
        };

        const GM_MIN: f64 = 0.2;
        const GM_MAX: f64 = 1.0;
        const K_MIN: f64 = 1e-4;
        const K_MAX: f64 = 50.0;
        const AH_MAX: f64 = 0.85;

        let mut best_gm = 1.0;
        let mut best_k = 1.0;
        let mut best_ah = 0.0;
        let mut best_cost = eval_cost(best_gm, best_k, best_ah);

        // Stage 1: coarse sweep over a_h with closed-form 2-point (g_m, K) shelf match.
        let n_ah = 36usize;
        for step in 0..=n_ah {
            let frac = step as f64 / n_ah as f64;
            let a_h = AH_MAX * frac * frac; // denser near small a_h
            let one_m_a = 1.0 - a_h;
            let one_m_a2 = one_m_a * one_m_a;

            // Check pure LP1 (no shelf)
            let c0 = eval_cost(1.0, 1.0, a_h);
            if c0 < best_cost {
                best_cost = c0;
                best_gm = 1.0;
                best_k = 1.0;
                best_ah = a_h;
            }

            // Closed-form 2-point shelf match on pairs (1, 2) and (0, 2)
            for &(i1, i2) in &[(1usize, 2usize), (0usize, 2usize)] {
                let lp1 = one_m_a2 / (one_m_a2 + 4.0 * a_h * sin2[i1]);
                let lp2 = one_m_a2 / (one_m_a2 + 4.0 * a_h * sin2[i2]);
                let y1 = ((2.0 * target_ln[i1]).exp() / lp1).clamp(1e-6, 1.0);
                let y2 = ((2.0 * target_ln[i2]).exp() / lp2).clamp(1e-6, 1.0);
                if y1 < 1.0 - 1e-9 && y2 < y1 {
                    let u1 = tan2[i1];
                    let u2 = tan2[i2];
                    let alpha = u2 * (1.0 - y1);
                    let beta = u1 * (1.0 - y2);
                    let denom = alpha - beta;
                    if denom.abs() > 1e-15 {
                        let gm2 = (alpha * y2 - beta * y1) / denom;
                        let g_m = gm2.max(0.0).sqrt().clamp(GM_MIN, GM_MAX);
                        let gm2_c = g_m * g_m;
                        let k2 = if y1 > gm2_c + 1e-12 {
                            u1 * (y1 - gm2_c) / (1.0 - y1)
                        } else {
                            u2 * (y2 - gm2_c).max(1e-12) / (1.0 - y2).max(1e-12)
                        };
                        let k = k2.max(0.0).sqrt().clamp(K_MIN, K_MAX);
                        let c = eval_cost(g_m, k, a_h);
                        if c < best_cost {
                            best_cost = c;
                            best_gm = g_m;
                            best_k = k;
                            best_ah = a_h;
                        }
                    }
                }
            }
        }

        // Stage 2: bounded coordinate pattern search in (g_m, ln(K), a_h).
        let mut ln_k = best_k.ln();
        let ln_k_min = K_MIN.ln();
        let ln_k_max = K_MAX.ln();
        let mut step_gm = 0.15;
        let mut step_lnk = 0.8;
        let mut step_ah = 0.12;

        for _ in 0..28 {
            let mut improved = false;
            for &dir in &[-1.0, 1.0] {
                let cand_gm = (best_gm + dir * step_gm).clamp(GM_MIN, GM_MAX);
                let c = eval_cost(cand_gm, ln_k.exp(), best_ah);
                if c < best_cost {
                    best_cost = c;
                    best_gm = cand_gm;
                    improved = true;
                }
            }
            for &dir in &[-1.0, 1.0] {
                let cand_lnk = (ln_k + dir * step_lnk).clamp(ln_k_min, ln_k_max);
                let c = eval_cost(best_gm, cand_lnk.exp(), best_ah);
                if c < best_cost {
                    best_cost = c;
                    ln_k = cand_lnk;
                    improved = true;
                }
            }
            for &dir in &[-1.0, 1.0] {
                let cand_ah = (best_ah + dir * step_ah).clamp(0.0, AH_MAX);
                let c = eval_cost(best_gm, ln_k.exp(), cand_ah);
                if c < best_cost {
                    best_cost = c;
                    best_ah = cand_ah;
                    improved = true;
                }
            }
            if !improved {
                step_gm *= 0.5;
                step_lnk *= 0.5;
                step_ah *= 0.5;
                if step_gm < 1e-7 && step_lnk < 1e-7 && step_ah < 1e-7 {
                    break;
                }
            }
        }

        Self {
            g_dc,
            shelf: PassiveShelf1::from_k(g_dc, best_gm, ln_k.exp()),
            a_h: best_ah,
            lp_state: 0.0,
        }
    }

    /// Maximum passivity envelope `g_dc < 1.0`.
    #[inline]
    pub fn g_dc(&self) -> f64 {
        self.g_dc
    }

    /// 1-pole low-pass feedback coefficient `a_h in [0, 0.85]`.
    #[inline]
    pub fn a_h(&self) -> f64 {
        self.a_h
    }

    /// Process one sample through the passive DC + shelf + LP1 cascade.
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let s = self.shelf.process(x);
        let y = (1.0 - self.a_h) * s + self.a_h * self.lp_state;
        self.lp_state = y;
        y
    }

    /// Complex frequency response `(re, im)` at angular frequency `omega` (`rad/sample`).
    pub fn response(&self, omega: f64) -> (f64, f64) {
        let (sr, si) = self.shelf.response(omega);
        let cw = omega.cos();
        let sw = -omega.sin();
        let dr = 1.0 - self.a_h * cw;
        let di = -self.a_h * sw;
        let mag2 = dr * dr + di * di;
        let num = 1.0 - self.a_h;
        let lr = num * dr / mag2;
        let li = -num * di / mag2;
        (sr * lr - si * li, sr * li + si * lr)
    }

    /// Magnitude `|H_loss(e^{jw})|` at angular frequency `omega`.
    #[inline]
    pub fn magnitude(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        re.hypot(im)
    }

    /// Phase lag `-arg H_loss(e^{jw})` in radians.
    #[inline]
    pub fn phase_lag(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        -im.atan2(re)
    }

    /// Phase delay in samples (`phase_lag(omega) / omega`).
    #[inline]
    pub fn phase_delay(&self, omega: f64) -> f64 {
        if omega.abs() < 1e-9 {
            self.shelf.phase_delay(0.0) + self.a_h / (1.0 - self.a_h)
        } else {
            self.phase_lag(omega) / omega
        }
    }

    /// Reset internal filter state to zero.
    #[inline]
    pub fn clear(&mut self) {
        self.shelf.clear();
        self.lp_state = 0.0;
    }

    /// Flush subnormal filter state values to zero.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.shelf.flush_denormals();
        self.lp_state = flush_denormal(self.lp_state);
    }
}

/// Exact `0`-degree phase, constant-`0 dB`-peak RBJ bandpass filter for banded waveguides.
///
/// Transfer function:
/// `H(z) = (alpha * (1 - z^-2)) / ((1 + alpha) - 2*cos(w0)*z^-1 + (1 - alpha)*z^-2)`
/// with `alpha = sin(w0) / (2 * Q)`.
/// At `z = e^{jw0}`, `H(e^{jw0}) == 1 + 0j` identically, and `|H(e^{jw})| <= 1` everywhere.
#[derive(Clone, Debug)]
pub struct RbjBandpass {
    b0: f64,
    a1: f64,
    a2: f64,
    s0: f64,
    s1: f64,
}

impl RbjBandpass {
    /// Construct a constant-`0 dB`-peak bandpass centered at `fc` Hz with quality factor `q`.
    pub fn new(sample_rate: f64, fc: f64, q: f64) -> Self {
        let mut f = Self {
            b0: 0.0,
            a1: 0.0,
            a2: 0.0,
            s0: 0.0,
            s1: 0.0,
        };
        f.set_params(sample_rate, fc, q);
        f
    }

    /// Update center frequency and quality factor without clearing state.
    pub fn set_params(&mut self, sample_rate: f64, fc: f64, q: f64) {
        let fs = clamp_sample_rate(sample_rate);
        let fc = if fc.is_finite() {
            fc.clamp(1.0, 0.49 * fs)
        } else {
            440.0
        };
        let q = if q.is_finite() { q.max(0.1) } else { 1.0 };
        let w0 = TAU * fc / fs;
        let alpha = w0.sin() / (2.0 * q);
        let inv_a0 = 1.0 / (1.0 + alpha);
        self.b0 = alpha * inv_a0;
        self.a1 = (-2.0 * w0.cos()) * inv_a0;
        self.a2 = (1.0 - alpha) * inv_a0;
    }

    /// Process one sample in `f64` Direct Form II Transposed (`b1 = 0`, `b2 = -b0`).
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let bx = self.b0 * x;
        let y = bx + self.s0;
        self.s0 = -self.a1 * y + self.s1;
        self.s1 = -bx - self.a2 * y;
        y
    }

    /// Complex frequency response `(re, im)` at angular frequency `omega` (`rad/sample`).
    pub fn response(&self, omega: f64) -> (f64, f64) {
        let c1 = omega.cos();
        let s1 = -omega.sin();
        let c2 = (2.0 * omega).cos();
        let s2 = -(2.0 * omega).sin();
        let num_re = self.b0 * (1.0 - c2);
        let num_im = self.b0 * (-s2);
        let den_re = 1.0 + self.a1 * c1 + self.a2 * c2;
        let den_im = self.a1 * s1 + self.a2 * s2;
        let mag2 = den_re * den_re + den_im * den_im;
        if mag2 <= 1e-30 {
            return (0.0, 0.0);
        }
        (
            (num_re * den_re + num_im * den_im) / mag2,
            (num_im * den_re - num_re * den_im) / mag2,
        )
    }

    /// Magnitude `|H(e^{jw})|` at angular frequency `omega`.
    #[inline]
    pub fn magnitude(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        re.hypot(im)
    }

    /// Phase `arg H(e^{jw})` in radians.
    #[inline]
    pub fn phase(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        im.atan2(re)
    }

    /// Reset state to zero.
    #[inline]
    pub fn clear(&mut self) {
        self.s0 = 0.0;
        self.s1 = 0.0;
    }

    /// Flush subnormal state to zero.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.s0 = flush_denormal(self.s0);
        self.s1 = flush_denormal(self.s1);
    }
}

/// General `f64` Direct Form II Transposed biquad filter.
#[derive(Clone, Debug)]
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    s0: f64,
    s1: f64,
}

impl Biquad {
    /// Construct from normalized transfer coefficients (`a0 = 1`).
    pub fn from_coeffs(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            s0: 0.0,
            s1: 0.0,
        }
    }

    /// Unity bypass biquad.
    pub fn bypass() -> Self {
        Self::from_coeffs(1.0, 0.0, 0.0, 0.0, 0.0)
    }

    /// 2nd-order low-pass filter with cutoff `fc` Hz and quality factor `q`.
    pub fn lowpass(sample_rate: f64, fc: f64, q: f64) -> Self {
        let mut b = Self::bypass();
        b.set_lowpass(sample_rate, fc, q);
        b
    }

    /// 2nd-order high-pass filter with cutoff `fc` Hz and quality factor `q`.
    pub fn highpass(sample_rate: f64, fc: f64, q: f64) -> Self {
        let mut b = Self::bypass();
        b.set_highpass(sample_rate, fc, q);
        b
    }

    /// 2nd-order Butterworth low-pass (`Q = 1 / sqrt(2)`).
    pub fn lowpass_butterworth(sample_rate: f64, fc: f64) -> Self {
        Self::lowpass(sample_rate, fc, std::f64::consts::FRAC_1_SQRT_2)
    }

    /// 2nd-order Butterworth high-pass (`Q = 1 / sqrt(2)`).
    pub fn highpass_butterworth(sample_rate: f64, fc: f64) -> Self {
        Self::highpass(sample_rate, fc, std::f64::consts::FRAC_1_SQRT_2)
    }

    /// Constant-`0 dB`-peak RBJ bandpass filter.
    pub fn bandpass_peak0(sample_rate: f64, fc: f64, q: f64) -> Self {
        let mut b = Self::bypass();
        b.set_bandpass_peak0(sample_rate, fc, q);
        b
    }

    /// Peaking EQ biquad (for formants such as violin bridge hill or oboe/bassoon formants).
    pub fn peaking(sample_rate: f64, fc: f64, q: f64, gain_db: f64) -> Self {
        let mut b = Self::bypass();
        b.set_peaking(sample_rate, fc, q, gain_db);
        b
    }

    /// Update as 2nd-order low-pass without clearing state.
    pub fn set_lowpass(&mut self, sample_rate: f64, fc: f64, q: f64) {
        let fs = clamp_sample_rate(sample_rate);
        let fc = fc.clamp(1.0, 0.49 * fs);
        let q = q.max(0.1);
        let w0 = TAU * fc / fs;
        let cw = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let inv_a0 = 1.0 / (1.0 + alpha);
        self.b0 = 0.5 * (1.0 - cw) * inv_a0;
        self.b1 = (1.0 - cw) * inv_a0;
        self.b2 = self.b0;
        self.a1 = (-2.0 * cw) * inv_a0;
        self.a2 = (1.0 - alpha) * inv_a0;
    }

    /// Update as 2nd-order high-pass without clearing state.
    pub fn set_highpass(&mut self, sample_rate: f64, fc: f64, q: f64) {
        let fs = clamp_sample_rate(sample_rate);
        let fc = fc.clamp(1.0, 0.49 * fs);
        let q = q.max(0.1);
        let w0 = TAU * fc / fs;
        let cw = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let inv_a0 = 1.0 / (1.0 + alpha);
        self.b0 = 0.5 * (1.0 + cw) * inv_a0;
        self.b1 = -(1.0 + cw) * inv_a0;
        self.b2 = self.b0;
        self.a1 = (-2.0 * cw) * inv_a0;
        self.a2 = (1.0 - alpha) * inv_a0;
    }

    /// Update as constant-`0 dB`-peak RBJ bandpass without clearing state.
    pub fn set_bandpass_peak0(&mut self, sample_rate: f64, fc: f64, q: f64) {
        let fs = clamp_sample_rate(sample_rate);
        let fc = fc.clamp(1.0, 0.49 * fs);
        let q = q.max(0.1);
        let w0 = TAU * fc / fs;
        let alpha = w0.sin() / (2.0 * q);
        let inv_a0 = 1.0 / (1.0 + alpha);
        self.b0 = alpha * inv_a0;
        self.b1 = 0.0;
        self.b2 = -self.b0;
        self.a1 = (-2.0 * w0.cos()) * inv_a0;
        self.a2 = (1.0 - alpha) * inv_a0;
    }

    /// Update as peaking EQ without clearing state.
    pub fn set_peaking(&mut self, sample_rate: f64, fc: f64, q: f64, gain_db: f64) {
        let fs = clamp_sample_rate(sample_rate);
        let fc = fc.clamp(1.0, 0.49 * fs);
        let q = q.max(0.1);
        let a_lin = 10.0_f64.powf(gain_db / 40.0);
        let w0 = TAU * fc / fs;
        let cw = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let inv_a0 = 1.0 / (1.0 + alpha / a_lin);
        self.b0 = (1.0 + alpha * a_lin) * inv_a0;
        self.b1 = (-2.0 * cw) * inv_a0;
        self.b2 = (1.0 - alpha * a_lin) * inv_a0;
        self.a1 = (-2.0 * cw) * inv_a0;
        self.a2 = (1.0 - alpha / a_lin) * inv_a0;
    }

    /// Process one sample in `f64` Direct Form II Transposed.
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.s0;
        self.s0 = self.b1 * x - self.a1 * y + self.s1;
        self.s1 = self.b2 * x - self.a2 * y;
        y
    }

    /// Complex frequency response `(re, im)` at angular frequency `omega` (`rad/sample`).
    pub fn response(&self, omega: f64) -> (f64, f64) {
        let c1 = omega.cos();
        let s1 = -omega.sin();
        let c2 = (2.0 * omega).cos();
        let s2 = -(2.0 * omega).sin();
        let num_re = self.b0 + self.b1 * c1 + self.b2 * c2;
        let num_im = self.b1 * s1 + self.b2 * s2;
        let den_re = 1.0 + self.a1 * c1 + self.a2 * c2;
        let den_im = self.a1 * s1 + self.a2 * s2;
        let mag2 = den_re * den_re + den_im * den_im;
        if mag2 <= 1e-30 {
            return (0.0, 0.0);
        }
        (
            (num_re * den_re + num_im * den_im) / mag2,
            (num_im * den_re - num_re * den_im) / mag2,
        )
    }

    /// Magnitude `|H(e^{jw})|` at angular frequency `omega`.
    #[inline]
    pub fn magnitude(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        re.hypot(im)
    }

    /// Reset filter state to zero.
    #[inline]
    pub fn clear(&mut self) {
        self.s0 = 0.0;
        self.s1 = 0.0;
    }

    /// Flush subnormal filter state to zero.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.s0 = flush_denormal(self.s0);
        self.s1 = flush_denormal(self.s1);
    }
}

/// 2nd-order power-complementary Butterworth crossover (`|H_lp|^2 + |H_hp|^2 == 1`).
#[derive(Clone, Debug)]
pub struct Butterworth2 {
    lp: Biquad,
    hp: Biquad,
}

impl Butterworth2 {
    /// Construct a 2nd-order Butterworth crossover at `fc` Hz.
    pub fn new(sample_rate: f64, fc: f64) -> Self {
        Self {
            lp: Biquad::lowpass_butterworth(sample_rate, fc),
            hp: Biquad::highpass_butterworth(sample_rate, fc),
        }
    }

    /// Update crossover frequency without clearing state.
    pub fn set_cutoff(&mut self, sample_rate: f64, fc: f64) {
        self.lp.set_lowpass(sample_rate, fc, std::f64::consts::FRAC_1_SQRT_2);
        self.hp.set_highpass(sample_rate, fc, std::f64::consts::FRAC_1_SQRT_2);
    }

    /// Process one sample into `(lowpass, highpass)` bands.
    #[inline]
    pub fn split(&mut self, x: f64) -> (f64, f64) {
        (self.lp.process(x), self.hp.process(x))
    }

    /// Low-pass response `(re, im)` at angular frequency `omega`.
    #[inline]
    pub fn lp_response(&self, omega: f64) -> (f64, f64) {
        self.lp.response(omega)
    }

    /// High-pass response `(re, im)` at angular frequency `omega`.
    #[inline]
    pub fn hp_response(&self, omega: f64) -> (f64, f64) {
        self.hp.response(omega)
    }

    /// Reset filter states.
    #[inline]
    pub fn clear(&mut self) {
        self.lp.clear();
        self.hp.clear();
    }

    /// Flush subnormal states.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.lp.flush_denormals();
        self.hp.flush_denormals();
    }
}

/// 4th-order Butterworth low-pass or high-pass filter (two cascaded biquads with exact Butterworth
/// pole Q factors `0.5411961` and `1.3065630`).
#[derive(Clone, Debug)]
pub struct Butterworth4 {
    s1: Biquad,
    s2: Biquad,
}

impl Butterworth4 {
    // Q_1 = 1 / (2 cos(3*pi/8)), Q_2 = 1 / (2 cos(pi/8))
    const Q1: f64 = 0.541_196_100_146_197;
    const Q2: f64 = 1.306_562_964_876_376_6;

    /// Construct a 4th-order Butterworth low-pass filter at `fc` Hz.
    pub fn lowpass(sample_rate: f64, fc: f64) -> Self {
        Self {
            s1: Biquad::lowpass(sample_rate, fc, Self::Q1),
            s2: Biquad::lowpass(sample_rate, fc, Self::Q2),
        }
    }

    /// Construct a 4th-order Butterworth high-pass filter at `fc` Hz.
    pub fn highpass(sample_rate: f64, fc: f64) -> Self {
        Self {
            s1: Biquad::highpass(sample_rate, fc, Self::Q1),
            s2: Biquad::highpass(sample_rate, fc, Self::Q2),
        }
    }

    /// Process one sample.
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        self.s2.process(self.s1.process(x))
    }

    /// Magnitude `|H(e^{jw})|` at angular frequency `omega`.
    #[inline]
    pub fn magnitude(&self, omega: f64) -> f64 {
        self.s1.magnitude(omega) * self.s2.magnitude(omega)
    }

    /// Reset internal filter state.
    #[inline]
    pub fn clear(&mut self) {
        self.s1.clear();
        self.s2.clear();
    }

    /// Flush subnormal filter state.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.s1.flush_denormals();
        self.s2.flush_denormals();
    }
}

/// 2nd-order Linkwitz-Riley phase-coherent crossover (`Q = 0.5`).
///
/// The high-pass branch is phase-inverted inside `split()` so that `low + high` forms an exact
/// 1st-order allpass with flat `0 dB` (`1.0000`) magnitude across all frequencies.
#[derive(Clone, Debug)]
pub struct LinkwitzRiley2 {
    lp: Biquad,
    hp: Biquad,
}

impl LinkwitzRiley2 {
    /// Construct a 2nd-order Linkwitz-Riley crossover at `fc` Hz.
    pub fn new(sample_rate: f64, fc: f64) -> Self {
        Self {
            lp: Biquad::lowpass(sample_rate, fc, 0.5),
            hp: Biquad::highpass(sample_rate, fc, 0.5),
        }
    }

    /// Update crossover frequency without clearing state.
    pub fn set_cutoff(&mut self, sample_rate: f64, fc: f64) {
        self.lp.set_lowpass(sample_rate, fc, 0.5);
        self.hp.set_highpass(sample_rate, fc, 0.5);
    }

    /// Split input into `(low, high)` such that `low + high` is an exact unity-magnitude allpass.
    #[inline]
    pub fn split(&mut self, x: f64) -> (f64, f64) {
        (self.lp.process(x), -self.hp.process(x))
    }

    /// Combined complex response `(re, im)` of `low + high` at angular frequency `omega`.
    pub fn sum_response(&self, omega: f64) -> (f64, f64) {
        let (lr, li) = self.lp.response(omega);
        let (hr, hi) = self.hp.response(omega);
        (lr - hr, li - hi)
    }

    /// Reset internal filter state.
    #[inline]
    pub fn clear(&mut self) {
        self.lp.clear();
        self.hp.clear();
    }

    /// Flush subnormal filter state.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.lp.flush_denormals();
        self.hp.flush_denormals();
    }
}

/// 4th-order Linkwitz-Riley phase-coherent crossover (cascaded Butterworth2 pairs).
///
/// `low + high` forms an exact 2nd-order allpass with flat `0 dB` (`1.0000`) magnitude across
/// all frequencies without requiring branch inversion.
#[derive(Clone, Debug)]
pub struct LinkwitzRiley4 {
    lp1: Biquad,
    lp2: Biquad,
    hp1: Biquad,
    hp2: Biquad,
}

impl LinkwitzRiley4 {
    /// Construct a 4th-order Linkwitz-Riley crossover at `fc` Hz.
    pub fn new(sample_rate: f64, fc: f64) -> Self {
        Self {
            lp1: Biquad::lowpass_butterworth(sample_rate, fc),
            lp2: Biquad::lowpass_butterworth(sample_rate, fc),
            hp1: Biquad::highpass_butterworth(sample_rate, fc),
            hp2: Biquad::highpass_butterworth(sample_rate, fc),
        }
    }

    /// Split input into `(low, high)` whose sum `low + high` has exact unit magnitude everywhere.
    #[inline]
    pub fn split(&mut self, x: f64) -> (f64, f64) {
        let lo = self.lp2.process(self.lp1.process(x));
        let hi = self.hp2.process(self.hp1.process(x));
        (lo, hi)
    }

    /// Combined complex response `(re, im)` of `low + high` at angular frequency `omega`.
    pub fn sum_response(&self, omega: f64) -> (f64, f64) {
        let (lr1, li1) = self.lp1.response(omega);
        let (lr2, li2) = self.lp2.response(omega);
        let lr = lr1 * lr2 - li1 * li2;
        let li = lr1 * li2 + li1 * lr2;

        let (hr1, hi1) = self.hp1.response(omega);
        let (hr2, hi2) = self.hp2.response(omega);
        let hr = hr1 * hr2 - hi1 * hi2;
        let hi = hr1 * hi2 + hi1 * hr2;
        (lr + hr, li + hi)
    }

    /// Reset internal filter state.
    #[inline]
    pub fn clear(&mut self) {
        self.lp1.clear();
        self.lp2.clear();
        self.hp1.clear();
        self.hp2.clear();
    }

    /// Flush subnormal filter state.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.lp1.flush_denormals();
        self.lp2.flush_denormals();
        self.hp1.flush_denormals();
        self.hp2.flush_denormals();
    }
}

/// Strictly passive 1st-order DC blocker: `H(z) = ((1 + r) / 2) * (1 - z^-1) / (1 - r z^-1)`.
///
/// Exact zero at DC, exact `1.0` gain at Nyquist, and `|H(e^{jw})| <= 1.0` everywhere.
#[derive(Clone, Debug)]
pub struct DcBlocker {
    r: f64,
    gain: f64,
    x_prev: f64,
    y_prev: f64,
}

impl DcBlocker {
    /// Construct a DC blocker with `-3 dB` cutoff `fc` Hz (typically `10..20 Hz`).
    pub fn new(sample_rate: f64, fc: f64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let fc = if fc.is_finite() {
            fc.clamp(0.5, 0.25 * fs)
        } else {
            15.0
        };
        let r = (-TAU * fc / fs).exp().clamp(0.0, 0.99999);
        Self {
            r,
            gain: 0.5 * (1.0 + r),
            x_prev: 0.0,
            y_prev: 0.0,
        }
    }

    /// Process one sample.
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let y = self.gain * (x - self.x_prev) + self.r * self.y_prev;
        self.x_prev = x;
        self.y_prev = y;
        y
    }

    /// Magnitude `|H(e^{jw})|` at angular frequency `omega`.
    pub fn magnitude(&self, omega: f64) -> f64 {
        let cw = omega.cos();
        let sw = -omega.sin();
        let nr = self.gain * (1.0 - cw);
        let ni = -self.gain * sw;
        let dr = 1.0 - self.r * cw;
        let di = -self.r * sw;
        nr.hypot(ni) / dr.hypot(di)
    }

    /// Reset filter state.
    #[inline]
    pub fn clear(&mut self) {
        self.x_prev = 0.0;
        self.y_prev = 0.0;
    }

    /// Flush subnormal filter state.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.x_prev = flush_denormal(self.x_prev);
        self.y_prev = flush_denormal(self.y_prev);
    }
}

/// Strictly passive 1-pole low-pass filter `y[n] = (1 - a) * x[n] + a * y[n - 1]`.
#[derive(Clone, Debug)]
pub struct OnePoleLp {
    a: f64,
    y: f64,
}

impl OnePoleLp {
    /// Construct from `-3 dB` cutoff `fc` Hz at `sample_rate`.
    pub fn new(sample_rate: f64, fc: f64) -> Self {
        let mut f = Self { a: 0.0, y: 0.0 };
        f.set_cutoff(sample_rate, fc);
        f
    }

    /// Construct directly from pole coefficient `a in [0, 1)`.
    pub fn from_coeff(a: f64) -> Self {
        let a = if a.is_finite() {
            a.clamp(0.0, 1.0 - 1e-12)
        } else {
            0.0
        };
        Self { a, y: 0.0 }
    }

    /// Update cutoff frequency without clearing state.
    pub fn set_cutoff(&mut self, sample_rate: f64, fc: f64) {
        let fs = clamp_sample_rate(sample_rate);
        let fc = if fc.is_finite() {
            fc.clamp(0.5, 0.49 * fs)
        } else {
            1000.0
        };
        self.a = (-TAU * fc / fs).exp().clamp(0.0, 1.0 - 1e-12);
    }

    /// Current pole coefficient `a`.
    #[inline]
    pub fn coeff(&self) -> f64 {
        self.a
    }

    /// Process one sample.
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        self.y = (1.0 - self.a) * x + self.a * self.y;
        self.y
    }

    /// Magnitude `|H(e^{jw})|` at angular frequency `omega`.
    #[inline]
    pub fn magnitude(&self, omega: f64) -> f64 {
        let one_m_a = 1.0 - self.a;
        let s = (0.5 * omega).sin();
        one_m_a / (one_m_a * one_m_a + 4.0 * self.a * s * s).sqrt()
    }

    /// Phase delay in samples at angular frequency `omega`.
    #[inline]
    pub fn phase_delay(&self, omega: f64) -> f64 {
        if omega.abs() < 1e-9 {
            self.a / (1.0 - self.a)
        } else {
            let im = self.a * omega.sin();
            let re = 1.0 - self.a * omega.cos();
            im.atan2(re) / omega
        }
    }

    /// Reset filter state.
    #[inline]
    pub fn clear(&mut self) {
        self.y = 0.0;
    }

    /// Flush subnormal state.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.y = flush_denormal(self.y);
    }
}

/// Strictly passive 1st-order bilinear high-pass filter (`0` at DC, `1` at Nyquist, `|H| <= 1`).
#[derive(Clone, Debug)]
pub struct OnePoleHp {
    b0: f64,
    a1: f64,
    s0: f64,
}

impl OnePoleHp {
    /// Construct from `-3 dB` cutoff `fc` Hz at `sample_rate`.
    pub fn new(sample_rate: f64, fc: f64) -> Self {
        let mut f = Self {
            b0: 1.0,
            a1: 0.0,
            s0: 0.0,
        };
        f.set_cutoff(sample_rate, fc);
        f
    }

    /// Update cutoff frequency without clearing state.
    pub fn set_cutoff(&mut self, sample_rate: f64, fc: f64) {
        let fs = clamp_sample_rate(sample_rate);
        let fc = if fc.is_finite() {
            fc.clamp(0.5, 0.49 * fs)
        } else {
            100.0
        };
        let k = (PI * fc / fs).tan();
        let inv = 1.0 / (1.0 + k);
        self.b0 = inv;
        self.a1 = (k - 1.0) * inv;
    }

    /// Process one sample (`H(z) = b0 * (1 - z^-1) / (1 + a1 z^-1)`).
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let bx = self.b0 * x;
        let y = bx + self.s0;
        self.s0 = -bx - self.a1 * y;
        y
    }

    /// Magnitude `|H(e^{jw})|` at angular frequency `omega`.
    pub fn magnitude(&self, omega: f64) -> f64 {
        let cw = omega.cos();
        let sw = -omega.sin();
        let nr = self.b0 * (1.0 - cw);
        let ni = -self.b0 * sw;
        let dr = 1.0 + self.a1 * cw;
        let di = self.a1 * sw;
        nr.hypot(ni) / dr.hypot(di)
    }

    /// Reset filter state.
    #[inline]
    pub fn clear(&mut self) {
        self.s0 = 0.0;
    }

    /// Flush subnormal state.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.s0 = flush_denormal(self.s0);
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passive_loss_strictly_passive_and_accurate_3point_fit() {
        let cases = [
            // (fs, f1, b1, b2, b3)
            (48_000.0, 27.5, 0.12, 1.5e-4, 3.0e-8),
            (48_000.0, 261.63, 0.25, 3.0e-4, 1.8e-7),
            (48_000.0, 2093.0, 1.8, 8.0e-4, 4.0e-7),
            (44_100.0, 110.0, 0.18, 2.2e-4, 9.0e-8),
            (96_000.0, 440.0, 0.35, 3.5e-4, 2.0e-7),
        ];

        for &(fs, f1, b1, b2, b3) in &cases {
            let loss = PassiveLoss::fit(fs, f1, b1, b2, b3);
            let g_dc = loss.g_dc();
            assert!(g_dc > 0.0 && g_dc < 1.0, "g_dc out of bounds: {}", g_dc);

            // 512-bin frequency sweep proving |H(w)| <= g_dc < 1.0 strictly
            for bin in 0..=512 {
                let w = PI * (bin as f64) / 512.0;
                let mag = loss.magnitude(w);
                assert!(
                    mag <= g_dc + 1e-12 && mag < 1.0,
                    "PassiveLoss violated passivity at bin {}: mag={} g_dc={}",
                    bin,
                    mag,
                    g_dc
                );
            }

            // Check 3-point fit accuracy at f1, f_mid, f_hi
            let f_lo = f1.min(0.30 * fs);
            let mut f_mid = (12.0 * f_lo).min(0.12 * fs);
            let f_hi = (40.0 * f_lo).min(0.35 * fs);
            if f_mid <= f_lo * 1.05 || f_mid >= f_hi * 0.95 {
                f_mid = (f_lo * f_hi).sqrt();
            }
            for &f in &[f_lo, f_mid, f_hi] {
                let target = (-(b1 + b2 * f + b3 * f * f) / f1).exp();
                let got = loss.magnitude(TAU * f / fs);
                let db_err = (20.0 * (got / target).log10()).abs();
                assert!(
                    db_err < 0.25,
                    "3-point fit error too high at fs={} f1={} f={}: target={} got={} ({} dB)",
                    fs,
                    f1,
                    f,
                    target,
                    got,
                    db_err
                );
            }
        }
    }

    #[test]
    fn rbj_bandpass_exact_zero_phase_and_unity_peak() {
        let sample_rates = [44_100.0, 48_000.0, 96_000.0];
        let freqs = [110.0, 440.0, 1760.0, 6000.0];
        let qs = [12.0, 25.0, 40.0];

        for &fs in &sample_rates {
            for &fc in &freqs {
                for &q in &qs {
                    let bp = RbjBandpass::new(fs, fc, q);
                    let w0 = TAU * fc / fs;
                    let (re, im) = bp.response(w0);
                    assert!(
                        (re - 1.0).abs() < 1e-9 && im.abs() < 1e-9,
                        "RBJ BP at fs={} fc={} q={}: H(w0)=({}, {})",
                        fs,
                        fc,
                        q,
                        re,
                        im
                    );
                    assert!(bp.phase(w0).abs() < 1e-9);

                    // |H(w)| <= 1 everywhere on [0, pi]
                    for bin in 0..=512 {
                        let w = PI * (bin as f64) / 512.0;
                        let mag = bp.magnitude(w);
                        assert!(
                            mag <= 1.0 + 1e-12,
                            "RBJ BP exceeded unity at w={}: mag={}",
                            w,
                            mag
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn linkwitz_riley_and_butterworth_crossovers_are_flat() {
        let fs = 48_000.0;
        let fc = 1000.0;
        let lr2 = LinkwitzRiley2::new(fs, fc);
        let lr4 = LinkwitzRiley4::new(fs, fc);
        let bw2 = Butterworth2::new(fs, fc);
        let dc = DcBlocker::new(fs, 15.0);
        let lp1 = OnePoleLp::new(fs, 2000.0);
        let hp1 = OnePoleHp::new(fs, 82.0);

        for bin in 0..=256 {
            let w = PI * (bin as f64) / 256.0;
            let (r2, i2) = lr2.sum_response(w);
            assert!((r2.hypot(i2) - 1.0).abs() < 1e-12);
            let (r4, i4) = lr4.sum_response(w);
            assert!((r4.hypot(i4) - 1.0).abs() < 1e-12);

            let (blr, bli) = bw2.lp_response(w);
            let (bhr, bhi) = bw2.hp_response(w);
            let pwr = blr * blr + bli * bli + bhr * bhr + bhi * bhi;
            assert!((pwr - 1.0).abs() < 1e-12);

            assert!(dc.magnitude(w) <= 1.0 + 1e-12);
            assert!(lp1.magnitude(w) <= 1.0 + 1e-12);
            assert!(hp1.magnitude(w) <= 1.0 + 1e-12);
        }
    }
}
