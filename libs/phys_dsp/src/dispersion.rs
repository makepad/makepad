//! Bounded-pole stiff-string dispersion allpass cascade (`DispersionCascade`).
//!
//! Uses Abel-Smith phase partitioning for initialization followed by damped Levenberg-Marquardt
//! refinement with a hard pole-radius clamp `rho <= 0.955` to prevent transient ringing while
//! tracking stiff-string partial frequencies `f_n = f_1 * n * sqrt((1 + B*n^2) / (1 + B))`.

use std::f64::consts::{PI, TAU};

use crate::{clamp_sample_rate, flush_denormal};

/// Maximum number of 2nd-order allpass sections in a `DispersionCascade`.
pub const MAX_DISPERSION_SECTIONS: usize = 12;

/// Hard upper bound on allpass pole radius `rho_k`, bounding internal state gain to `~22x` and
/// eliminating high-Q strike chirp artifacts.
pub const MAX_DISPERSION_RHO: f64 = 0.955;

/// Exact stiff-string partial frequency normalized so partial `n = 1` equals `f1` identically:
/// `f_n = f1 * n * sqrt((1 + B * n^2) / (1 + B))`.
#[inline]
pub fn stiff_partial_freq(f1: f64, b_inharm: f64, n: usize) -> f64 {
    let nf = n as f64;
    let b = b_inharm.max(0.0);
    f1 * nf * ((1.0 + b * nf * nf) / (1.0 + b)).sqrt()
}

/// Strictly unit-magnitude (`|A(e^{jw})| == 1`) 2nd-order allpass biquad in `f64` Direct Form II
/// Transposed:
/// `A(z) = (rho^2 - 2*rho*cos(theta)*z^-1 + z^-2) / (1 - 2*rho*cos(theta)*z^-1 + rho^2*z^-2)`.
#[derive(Clone, Copy, Debug)]
pub struct AllpassBiquad {
    rho: f64,
    theta: f64,
    c1: f64,
    c2: f64,
    s0: f64,
    s1: f64,
}

impl AllpassBiquad {
    /// Unity bypass biquad (`rho = 0`).
    #[inline]
    pub const fn bypass() -> Self {
        Self {
            rho: 0.0,
            theta: 0.0,
            c1: 0.0,
            c2: 0.0,
            s0: 0.0,
            s1: 0.0,
        }
    }

    /// Construct from polar pole location `(rho, theta)` with hard clamp `rho <= 0.955`.
    #[inline]
    pub fn new(rho: f64, theta: f64) -> Self {
        let rho = if rho.is_finite() {
            rho.clamp(0.0, MAX_DISPERSION_RHO)
        } else {
            0.0
        };
        let theta = if theta.is_finite() {
            theta.clamp(0.0, PI)
        } else {
            0.0
        };
        let c1 = -2.0 * rho * theta.cos();
        let c2 = rho * rho;
        Self {
            rho,
            theta,
            c1,
            c2,
            s0: 0.0,
            s1: 0.0,
        }
    }

    /// Pole radius `rho in [0.0, 0.955]`.
    #[inline]
    pub fn rho(&self) -> f64 {
        self.rho
    }

    /// Pole angle `theta in [0.0, pi]` in radians per sample.
    #[inline]
    pub fn theta(&self) -> f64 {
        self.theta
    }

    /// Process one sample in `f64` Direct Form II Transposed (3 multiplications).
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let y = self.c2 * x + self.s0;
        self.s0 = self.c1 * (x - y) + self.s1;
        self.s1 = x - self.c2 * y;
        y
    }

    /// Exact unwrapped positive phase lag `-arg A(e^{jw})` in `[0, 2*pi]` radians.
    #[inline]
    pub fn phase_lag(&self, omega: f64) -> f64 {
        biquad_phase_lag(self.rho, self.theta, omega)
    }

    /// Exact group delay `d(phase_lag)/d(omega)` in samples.
    #[inline]
    pub fn group_delay(&self, omega: f64) -> f64 {
        biquad_group_delay(self.rho, self.theta, omega)
    }

    /// Complex frequency response `(re, im)` at angular frequency `omega` (`rad/sample`).
    pub fn response(&self, omega: f64) -> (f64, f64) {
        let c1w = omega.cos();
        let s1w = -omega.sin();
        let c2w = (2.0 * omega).cos();
        let s2w = -(2.0 * omega).sin();
        let nr = self.c2 + self.c1 * c1w + c2w;
        let ni = self.c1 * s1w + s2w;
        let dr = 1.0 + self.c1 * c1w + self.c2 * c2w;
        let di = self.c1 * s1w + self.c2 * s2w;
        let mag2 = dr * dr + di * di;
        if mag2 <= 1e-30 {
            return (1.0, 0.0);
        }
        ((nr * dr + ni * di) / mag2, (ni * dr - nr * di) / mag2)
    }

    /// Magnitude `|A(e^{jw})|` (analytically identically `1.0`).
    #[inline]
    pub fn magnitude(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        re.hypot(im)
    }

    /// Reset internal state to zero.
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

#[inline]
fn biquad_phase_lag(rho: f64, theta: f64, omega: f64) -> f64 {
    let up = omega - theta;
    let um = omega + theta;
    2.0 * omega
        + 2.0 * (rho * up.sin()).atan2(1.0 - rho * up.cos())
        + 2.0 * (rho * um.sin()).atan2(1.0 - rho * um.cos())
}

#[inline]
fn biquad_phase_lag_derivs(rho: f64, theta: f64, omega: f64) -> (f64, f64, f64) {
    let up = omega - theta;
    let um = omega + theta;
    let cp = up.cos();
    let sp = up.sin();
    let cm = um.cos();
    let sm = um.sin();
    let r2 = rho * rho;
    let dp = (1.0 - 2.0 * rho * cp + r2).max(1e-15);
    let dm = (1.0 - 2.0 * rho * cm + r2).max(1e-15);
    let phi = 2.0 * omega
        + 2.0 * (rho * sp).atan2(1.0 - rho * cp)
        + 2.0 * (rho * sm).atan2(1.0 - rho * cm);
    let d_rho = 2.0 * sp / dp + 2.0 * sm / dm;
    let d_theta = -2.0 * (rho * cp - r2) / dp + 2.0 * (rho * cm - r2) / dm;
    (phi, d_rho, d_theta)
}

#[inline]
fn biquad_group_delay(rho: f64, theta: f64, omega: f64) -> f64 {
    let up = omega - theta;
    let um = omega + theta;
    let r2 = rho * rho;
    let num = 1.0 - r2;
    let dp = (1.0 - 2.0 * rho * up.cos() + r2).max(1e-15);
    let dm = (1.0 - 2.0 * rho * um.cos() + r2).max(1e-15);
    num / dp + num / dm
}

/// Cascade of up to 12 bounded-pole `f64` 2nd-order allpass biquads (`rho_k <= 0.955`) designed
/// via Abel-Smith phase partitioning + damped Levenberg-Marquardt refinement.
///
/// Stored inline without heap allocations.
#[derive(Clone, Debug)]
pub struct DispersionCascade {
    sections: [AllpassBiquad; MAX_DISPERSION_SECTIONS],
    len: usize,
    pure_delay: f64,
}

impl DispersionCascade {
    /// Empty bypass cascade (`0` sections).
    pub fn empty(pure_delay: f64) -> Self {
        Self {
            sections: [AllpassBiquad::bypass(); MAX_DISPERSION_SECTIONS],
            len: 0,
            pure_delay: pure_delay.max(0.0),
        }
    }

    /// Design a bounded-pole dispersion cascade for fundamental `f1` Hz and inharmonicity
    /// coefficient `b_inharm`, using at most `max_sections` (`<= 12`) biquads.
    pub fn design(sample_rate: f64, f1: f64, b_inharm: f64, max_sections: usize) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        Self::design_with_phase(sample_rate, f1, b_inharm, max_sections, 0.38 * fs, |_| 0.0)
    }

    /// Design a bounded-pole dispersion cascade accounting for an additional loop filter's phase
    /// lag `extra_phase_lag(omega)` (e.g., `PassiveLoss::phase_lag`) and an upper frequency limit
    /// `f_disp_max` in Hz.
    pub fn design_with_phase<F>(
        sample_rate: f64,
        f1: f64,
        b_inharm: f64,
        max_sections: usize,
        f_disp_max: f64,
        extra_phase_lag: F,
    ) -> Self
    where
        F: Fn(f64) -> f64,
    {
        let fs = clamp_sample_rate(sample_rate);
        let f1 = if f1.is_finite() {
            f1.clamp(15.0, 0.40 * fs)
        } else {
            261.63
        };
        let b = if b_inharm.is_finite() {
            b_inharm.max(0.0)
        } else {
            0.0
        };
        let w1 = TAU * f1 / fs;
        let base_delay = (TAU - extra_phase_lag(w1)) / w1;

        let max_m = max_sections.min(MAX_DISPERSION_SECTIONS);
        if max_m == 0 || b <= 1e-9 || f1 >= 0.24 * fs {
            return Self::empty(base_delay);
        }

        // Reach past the second partial, but never closer to Nyquist than 0.42 fs; a high
        // fundamental at a low sample rate gets the Nyquist bound.
        let f_limit = f_disp_max.max(2.5 * f1).min(0.42 * fs);

        // Collect all partial angular frequencies below f_limit (capped at 128 for stack speed).
        let mut omegas = [0.0_f64; 128];
        let mut extra_phis = [0.0_f64; 128];
        let mut n_avail = 0usize;
        for n in 1..=128 {
            let fn_hz = stiff_partial_freq(f1, b, n);
            if fn_hz > f_limit {
                break;
            }
            let wn = TAU * fn_hz / fs;
            omegas[n - 1] = wn;
            extra_phis[n - 1] = extra_phase_lag(wn);
            n_avail = n;
        }
        if n_avail < 2 {
            return Self::empty(base_delay);
        }

        // Determine maximum partial n_fit that max_m bounded-rho biquads can track accurately.
        // Required phase turns: T(N) = B*N^3 / (1 + 2*B*N^2).
        // Required group delay span: d_tau(N) = (fs/f1)*sqrt(1+B)*(1 - sqrt(1+B*N^2)/(1+2*B*N^2)).
        let tau0 = (fs / f1) * (1.0 + b).sqrt();
        let max_turns = 0.88 * (max_m as f64);
        let max_dtau = 38.0 * (max_m as f64);
        let min_partials = n_avail.min(16);

        let mut n_fit = min_partials;
        for n in (min_partials + 1)..=n_avail {
            let nf = n as f64;
            let bn2 = b * nf * nf;
            let turns = b * nf * nf * nf / (1.0 + 2.0 * bn2);
            let dtau = tau0 * (1.0 - (1.0 + bn2).sqrt() / (1.0 + 2.0 * bn2));
            if turns <= max_turns && dtau <= max_dtau {
                n_fit = n;
            } else {
                break;
            }
        }

        // Choose section count M suited to required turns & group-delay span while preserving
        // >= 3.5 samples of pure delay for Thiran(3) interpolation.
        let nf = n_fit as f64;
        let bn2 = b * nf * nf;
        let turns = b * nf * nf * nf / (1.0 + 2.0 * bn2);
        let dtau = tau0 * (1.0 - (1.0 + bn2).sqrt() / (1.0 + 2.0 * bn2));
        let m_by_turns = (turns / 0.72).ceil() as usize;
        let m_by_dtau = (dtau / 28.0).ceil() as usize;
        let m_delay_cap = (((base_delay - 3.5) / 2.2).floor().max(1.0)) as usize;
        let mut m = m_by_turns.max(m_by_dtau).max(1).min(max_m).min(m_delay_cap);
        if m == 1 && max_m >= 2 && m_delay_cap >= 2 && n_fit >= 5 && turns > 0.22 {
            m = 2;
        }

        // --- Stage 1: Abel-Smith phase partitioning initialization ---
        let d_base = tau0 * (1.0 + bn2).sqrt() / (1.0 + 2.0 * bn2);
        let mut exc_w = [0.0_f64; 129];
        let mut exc_p = [0.0_f64; 129];
        exc_w[0] = 0.0;
        exc_p[0] = 0.0;
        for n in 1..=n_fit {
            let wn = omegas[n - 1];
            let p = (TAU * (n as f64) - d_base * wn).max(exc_p[n - 1] + 1e-9);
            exc_w[n] = wn;
            exc_p[n] = p;
        }
        let phi_tot = exc_p[n_fit];

        let invert_exc = |target_phi: f64| -> f64 {
            if target_phi <= 0.0 {
                return 0.0;
            }
            if target_phi >= phi_tot {
                return exc_w[n_fit];
            }
            let mut lo = 0usize;
            let mut hi = n_fit;
            while lo + 1 < hi {
                let mid = (lo + hi) / 2;
                if exc_p[mid] <= target_phi {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let dp = (exc_p[hi] - exc_p[lo]).max(1e-15);
            let t = ((target_phi - exc_p[lo]) / dp).clamp(0.0, 1.0);
            exc_w[lo] + t * (exc_w[hi] - exc_w[lo])
        };

        let mut params = [0.0_f64; 2 * MAX_DISPERSION_SECTIONS];
        const BETA_AS: f64 = 0.82;
        let band_phi = phi_tot / (m as f64);
        for k in 0..m {
            let w_lo = invert_exc((k as f64) * band_phi);
            let w_mid = invert_exc((k as f64 + 0.5) * band_phi);
            let w_hi = invert_exc((k as f64 + 1.0) * band_phi);
            let theta = w_mid.clamp(0.002, PI - 0.05);
            let dw = (w_hi - w_lo).max(0.004);
            let half_bw = 0.5 * BETA_AS * dw;
            let rho = ((1.0 - half_bw) / (1.0 + half_bw)).clamp(0.05, MAX_DISPERSION_RHO);
            params[2 * k] = rho;
            params[2 * k + 1] = theta;
        }

        // Scale back initial radii if total low-frequency delay leaves < 3.5 samples for pure delay.
        for _ in 0..8 {
            let mut phi1 = 0.0;
            for k in 0..m {
                phi1 += biquad_phase_lag(params[2 * k], params[2 * k + 1], w1);
            }
            let d_pure = (TAU - phi1 - extra_phis[0]) / w1;
            if d_pure >= 3.5 {
                break;
            }
            for k in 0..m {
                params[2 * k] *= 0.8;
            }
        }

        // --- Stage 2: Damped Levenberg-Marquardt refinement with rho barrier ---
        let n_vars = 2 * m;
        let n_res_partials = n_fit - 1; // partials 2..=n_fit
        const RHO_SOFT: f64 = 0.945;
        const LAMBDA_RHO: f64 = 0.04;
        const MIN_PURE_DELAY: f64 = 3.5;

        let mut weights = [0.0_f64; 128];
        for n in 2..=n_fit {
            let w = if n <= 12 {
                1.0
            } else {
                let dn = (n - 12) as f64;
                1.0 / (1.0 + 0.025 * dn * dn)
            };
            weights[n - 1] = w.sqrt();
        }

        let eval_cost = |p: &[f64]| -> f64 {
            let mut phi1 = 0.0;
            for k in 0..m {
                phi1 += biquad_phase_lag(p[2 * k], p[2 * k + 1], w1);
            }
            let d_pure = (TAU - phi1 - extra_phis[0]) / w1;
            let mut cost = 0.0;
            for n in 2..=n_fit {
                let wn = omegas[n - 1];
                let mut phi_ap = 0.0;
                for k in 0..m {
                    phi_ap += biquad_phase_lag(p[2 * k], p[2 * k + 1], wn);
                }
                let r = weights[n - 1]
                    * (d_pure * wn + phi_ap + extra_phis[n - 1] - TAU * (n as f64))
                    / (n as f64);
                cost += r * r;
            }
            for k in 0..m {
                let over = (p[2 * k] - RHO_SOFT).max(0.0);
                cost += LAMBDA_RHO * over * over;
            }
            if d_pure < MIN_PURE_DELAY {
                let pen = MIN_PURE_DELAY - d_pure;
                cost += 20.0 * pen * pen;
            }
            cost
        };

        let mut cur_cost = eval_cost(&params);
        let mut lambda = 1e-3_f64;
        let mut jtj = [0.0_f64; 24 * 24];
        let mut jtr = [0.0_f64; 24];
        let mut row = [0.0_f64; 24];
        let mut dphi1 = [0.0_f64; 24];
        let mut cand = [0.0_f64; 2 * MAX_DISPERSION_SECTIONS];

        for _iter in 0..42 {
            // Zero normal equations
            for v in jtj.iter_mut().take(n_vars * n_vars) {
                *v = 0.0;
            }
            for v in jtr.iter_mut().take(n_vars) {
                *v = 0.0;
            }

            // Evaluate fundamental phase and derivatives
            let mut phi1 = 0.0;
            for k in 0..m {
                let (ph, dr, dt) = biquad_phase_lag_derivs(params[2 * k], params[2 * k + 1], w1);
                phi1 += ph;
                dphi1[2 * k] = dr;
                dphi1[2 * k + 1] = dt;
            }
            let d_pure = (TAU - phi1 - extra_phis[0]) / w1;

            // Accumulate partial residuals n = 2..=n_fit
            for n in 2..=n_fit {
                let wn = omegas[n - 1];
                let scale = weights[n - 1] / (n as f64);
                let ratio = wn / w1;
                let mut phi_ap = 0.0;
                for k in 0..m {
                    let (ph, dr, dt) =
                        biquad_phase_lag_derivs(params[2 * k], params[2 * k + 1], wn);
                    phi_ap += ph;
                    row[2 * k] = scale * (dr - ratio * dphi1[2 * k]);
                    row[2 * k + 1] = scale * (dt - ratio * dphi1[2 * k + 1]);
                }
                let res = scale * (d_pure * wn + phi_ap + extra_phis[n - 1] - TAU * (n as f64));
                for i in 0..n_vars {
                    let ri = row[i];
                    jtr[i] += ri * res;
                    let base_i = i * n_vars;
                    for j in i..n_vars {
                        jtj[base_i + j] += ri * row[j];
                    }
                }
            }

            // Soft pole-radius barrier
            for k in 0..m {
                let over = params[2 * k] - RHO_SOFT;
                if over > 0.0 {
                    let idx = 2 * k;
                    jtj[idx * n_vars + idx] += LAMBDA_RHO;
                    jtr[idx] += LAMBDA_RHO * over;
                }
            }

            // Pure delay floor barrier
            if d_pure < MIN_PURE_DELAY {
                let pen = MIN_PURE_DELAY - d_pure;
                let w_pen = 20.0_f64.sqrt();
                for i in 0..n_vars {
                    row[i] = w_pen * (dphi1[i] / w1);
                }
                let res = w_pen * pen;
                for i in 0..n_vars {
                    let ri = row[i];
                    jtr[i] += ri * res;
                    let base_i = i * n_vars;
                    for j in i..n_vars {
                        jtj[base_i + j] += ri * row[j];
                    }
                }
            }

            // Mirror upper triangle and apply LM diagonal damping
            for i in 0..n_vars {
                for j in 0..i {
                    jtj[i * n_vars + j] = jtj[j * n_vars + i];
                }
                let diag = jtj[i * n_vars + i];
                jtj[i * n_vars + i] = diag + lambda * (diag.max(1e-6));
            }

            let mut step = [0.0_f64; 24];
            if !solve_linear_system(n_vars, &jtj, &jtr, &mut step) {
                lambda = (lambda * 10.0).min(1e8);
                continue;
            }

            for k in 0..m {
                cand[2 * k] = (params[2 * k] - step[2 * k]).clamp(0.0, MAX_DISPERSION_RHO);
                cand[2 * k + 1] = (params[2 * k + 1] - step[2 * k + 1]).clamp(0.001, PI - 0.01);
            }

            let cand_cost = eval_cost(&cand);
            if cand_cost < cur_cost {
                let rel_improv = (cur_cost - cand_cost) / cur_cost.max(1e-18);
                params[..n_vars].copy_from_slice(&cand[..n_vars]);
                cur_cost = cand_cost;
                lambda = (lambda * 0.35).max(1e-9);
                if rel_improv < 1e-8 && n_res_partials > 0 {
                    break;
                }
            } else {
                lambda = (lambda * 5.0).min(1e8);
                if lambda >= 1e7 {
                    break;
                }
            }
        }

        // Build final biquads and compute exact fundamental-locked pure delay.
        let mut sections = [AllpassBiquad::bypass(); MAX_DISPERSION_SECTIONS];
        let mut phi1 = 0.0;
        for k in 0..m {
            sections[k] = AllpassBiquad::new(params[2 * k], params[2 * k + 1]);
            phi1 += sections[k].phase_lag(w1);
        }
        let pure_delay = ((TAU - phi1 - extra_phis[0]) / w1).max(0.0);

        Self {
            sections,
            len: m,
            pure_delay,
        }
    }

    /// Active allpass biquads in this cascade.
    #[inline]
    pub fn sections(&self) -> &[AllpassBiquad] {
        &self.sections[..self.len]
    }

    /// Number of active 2nd-order allpass sections (`0..=12`).
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if there are zero active dispersion sections.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Maximum pole radius across all active sections (guaranteed `<= 0.955`).
    pub fn max_rho(&self) -> f64 {
        let mut m = 0.0_f64;
        for s in &self.sections[..self.len] {
            m = m.max(s.rho());
        }
        m
    }

    /// Computed pure delay `D_pure` (in samples) needed alongside this cascade for exact
    /// fundamental pitch lock `Phi_loop(w1) = 2*pi`.
    #[inline]
    pub fn pure_delay(&self) -> f64 {
        self.pure_delay
    }

    /// Process one sample through all active dispersion biquads.
    #[inline]
    pub fn process(&mut self, mut x: f64) -> f64 {
        for sec in &mut self.sections[..self.len] {
            x = sec.process(x);
        }
        x
    }

    /// Total phase lag in radians at angular frequency `omega`.
    pub fn phase_lag(&self, omega: f64) -> f64 {
        let mut sum = 0.0;
        for sec in &self.sections[..self.len] {
            sum += sec.phase_lag(omega);
        }
        sum
    }

    /// Total phase delay in samples (`phase_lag(omega) / omega`).
    #[inline]
    pub fn phase_delay(&self, omega: f64) -> f64 {
        if omega.abs() < 1e-9 {
            self.group_delay(0.0)
        } else {
            self.phase_lag(omega) / omega
        }
    }

    /// Total group delay in samples at angular frequency `omega`.
    pub fn group_delay(&self, omega: f64) -> f64 {
        let mut sum = 0.0;
        for sec in &self.sections[..self.len] {
            sum += sec.group_delay(omega);
        }
        sum
    }

    /// Complex frequency response `(re, im)` of the full cascade at angular frequency `omega`.
    pub fn response(&self, omega: f64) -> (f64, f64) {
        let mut re = 1.0;
        let mut im = 0.0;
        for sec in &self.sections[..self.len] {
            let (sr, si) = sec.response(omega);
            let nr = re * sr - im * si;
            let ni = re * si + im * sr;
            re = nr;
            im = ni;
        }
        (re, im)
    }

    /// Magnitude `|H(e^{jw})|` (analytically identically `1.0`).
    #[inline]
    pub fn magnitude(&self, omega: f64) -> f64 {
        let (re, im) = self.response(omega);
        re.hypot(im)
    }

    /// Compute exact RMS partial-tracking pitch error in cents across partials `1..=num_partials`
    /// (skipping any partials above `0.42 * sample_rate`) using the designed `pure_delay`.
    pub fn rms_error_cents(
        &self,
        sample_rate: f64,
        f1: f64,
        b_inharm: f64,
        num_partials: usize,
    ) -> f64 {
        let fs = clamp_sample_rate(sample_rate);
        let mut sum_sq = 0.0;
        let mut count = 0usize;
        for n in 1..=num_partials {
            let fn_hz = stiff_partial_freq(f1, b_inharm, n);
            if fn_hz > 0.40 * fs {
                break;
            }
            let wn_target = TAU * fn_hz / fs;
            let target_phi = TAU * (n as f64);
            // Invert D_pure * w + Phi_ap(w) = 2*pi*n via Newton's method.
            let mut w = wn_target;
            for _ in 0..6 {
                let phi = self.pure_delay * w + self.phase_lag(w);
                let dphi = self.pure_delay + self.group_delay(w);
                let err = phi - target_phi;
                if err.abs() < 1e-13 || dphi <= 1e-9 {
                    break;
                }
                w = (w - err / dphi).clamp(1e-7, PI - 1e-5);
            }
            let cents = 1200.0 * (w / wn_target).log2();
            sum_sq += cents * cents;
            count += 1;
        }
        if count == 0 {
            0.0
        } else {
            (sum_sq / (count as f64)).sqrt()
        }
    }

    /// Reset all biquad state to zero.
    pub fn clear(&mut self) {
        for sec in &mut self.sections[..self.len] {
            sec.clear();
        }
    }

    /// Flush subnormal state values to zero.
    pub fn flush_denormals(&mut self) {
        for sec in &mut self.sections[..self.len] {
            sec.flush_denormals();
        }
    }
}

/// Solve `A * x = b` of size `n <= 24` via Gaussian elimination with partial pivoting (stack only).
fn solve_linear_system(n: usize, a_in: &[f64], b_in: &[f64], x_out: &mut [f64]) -> bool {
    let mut a = [0.0_f64; 24 * 24];
    let mut b = [0.0_f64; 24];
    a[..n * n].copy_from_slice(&a_in[..n * n]);
    b[..n].copy_from_slice(&b_in[..n]);

    for col in 0..n {
        let mut pivot_row = col;
        let mut pivot_abs = a[col * n + col].abs();
        for row in (col + 1)..n {
            let v = a[row * n + col].abs();
            if v > pivot_abs {
                pivot_abs = v;
                pivot_row = row;
            }
        }
        if pivot_abs < 1e-15 || !pivot_abs.is_finite() {
            return false;
        }
        if pivot_row != col {
            for k in col..n {
                a.swap(col * n + k, pivot_row * n + k);
            }
            b.swap(col, pivot_row);
        }
        let inv_piv = 1.0 / a[col * n + col];
        for row in (col + 1)..n {
            let factor = a[row * n + col] * inv_piv;
            if factor == 0.0 {
                continue;
            }
            for k in (col + 1)..n {
                a[row * n + k] -= factor * a[col * n + k];
            }
            b[row] -= factor * b[col];
        }
    }

    for i in (0..n).rev() {
        let mut sum = b[i];
        for k in (i + 1)..n {
            sum -= a[i * n + k] * x_out[k];
        }
        let diag = a[i * n + i];
        if diag.abs() < 1e-15 {
            return false;
        }
        x_out[i] = sum / diag;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispersion_cascade_bounded_rho_unit_mag_and_accurate_stiff_partials() {
        // Test A0, C4, and C7 across realistic concert-grand inharmonicity coefficients
        let cases = [
            // (label, fs, f1, B, max_sections, check_partials)
            ("A0 @ 48k", 48_000.0, 27.5, 1.8e-4, 12, 20),
            ("C4 @ 48k", 48_000.0, 261.625565, 3.3e-4, 8, 20),
            ("C7 @ 48k", 48_000.0, 2093.0045, 5.5e-3, 4, 8),
            ("A0 @ 44.1k", 44_100.0, 27.5, 1.8e-4, 12, 20),
            ("C4 @ 96k", 96_000.0, 261.625565, 3.3e-4, 10, 20),
            ("C7 @ 96k", 96_000.0, 2093.0045, 5.5e-3, 6, 12),
        ];

        for &(label, fs, f1, b, max_sec, n_partials) in &cases {
            let disp = DispersionCascade::design(fs, f1, b, max_sec);
            assert!(
                disp.max_rho() <= MAX_DISPERSION_RHO + 1e-15,
                "{}: max_rho={} exceeded {}",
                label,
                disp.max_rho(),
                MAX_DISPERSION_RHO
            );
            assert!(
                disp.pure_delay() >= 3.0,
                "{}: pure_delay={} too small",
                label,
                disp.pure_delay()
            );

            // Unit-circle magnitude |H(w)| == 1 everywhere
            for bin in 0..=256 {
                let w = PI * (bin as f64) / 256.0;
                let mag = disp.magnitude(w);
                assert!(
                    (mag - 1.0).abs() < 1e-11,
                    "{}: magnitude {} != 1 at bin {}",
                    label,
                    mag,
                    bin
                );
            }

            // RMS stiff-string partial tracking < 1.5 cents
            let rms = disp.rms_error_cents(fs, f1, b, n_partials);
            assert!(
                rms < 1.5,
                "{}: RMS partial tracking error {:.3} cents >= 1.5 cents (sections={}, max_rho={:.4})",
                label,
                rms,
                disp.len(),
                disp.max_rho()
            );
        }
    }

    #[test]
    fn high_fundamentals_at_low_sample_rates_design_a_bounded_cascade() {
        for fs in [22_050.0, 24_000.0, 48_000.0] {
            for step in 0..=40 {
                let f1 = fs * (0.15 + 0.1 * step as f64 / 40.0);
                for f_disp_max in [0.0, 0.38 * fs, fs, f64::NAN] {
                    let disp = DispersionCascade::design_with_phase(fs, f1, 5.5e-3, 4, f_disp_max, |_| 0.0);
                    assert!(disp.len() <= 4 && disp.max_rho() < 1.0 && disp.pure_delay().is_finite(), "{fs} Hz, f1 {f1}, limit {f_disp_max}");
                }
            }
        }
    }
}
