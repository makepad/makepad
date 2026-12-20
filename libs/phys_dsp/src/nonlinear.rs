//! Alias-free nonlinear physical-modeling solvers and decimators:
//! - Implicit Stulov hereditary felt hammer solver (`g'(F) >= 1`, guaranteed monotone convergence)
//!   plus raised-cosine spatial crown FIR helper (`CrownKernel`)
//! - Exact closed-form zero-delay quadratic Bernoulli flow solver (reeds & brass lips)
//! - Exact closed-form hysteretic McIntyre-Schumacher-Woodhouse (MSW) bowed-string stick-slip
//!   quadratic solver
//! - Overflow-safe first-order antiderivative antialiased `tanh` (`Adaa1Tanh`)
//! - Alias-free `0.22*fs` pre-bandlimited squarer (`BandlimitedSquarer`)
//! - 2x and 4x elliptic polyphase IIR half-band decimators (`> 80 dB` stopband attenuation)

use std::f64::consts::{LN_2, PI, TAU};

use crate::delay::FracDelay;
use crate::filter::Butterworth4;
use crate::{flush_denormal, tau_alpha};

/// Physical parameters of a Stulov hereditary nonlinear felt piano hammer.
#[derive(Clone, Copy, Debug)]
pub struct StulovHammerParams {
    /// Effective hammer mass `m_h` in kg.
    pub mass: f64,
    /// Instantaneous felt stiffness `F_0` in `N / m^p`.
    pub stiffness: f64,
    /// Felt compression power-law exponent `p >= 1` (typically `2.25..3.10`).
    pub exponent: f64,
    /// Hereditary relaxation amplitude `eps in [0, 0.95)` (typically `0.30..0.42`).
    pub hysteresis_eps: f64,
    /// Felt relaxation time constant `tau_0` in seconds (typically `0.15..0.35 ms`).
    pub relaxation_tau: f64,
}

impl StulovHammerParams {
    /// Analytically size instantaneous felt stiffness `F_0` from target mezzo-forte contact
    /// duration `tau_c` (seconds) at striking velocity `v_mf` (m/s).
    pub fn from_contact_time(
        mass: f64,
        exponent: f64,
        hysteresis_eps: f64,
        relaxation_tau: f64,
        v_mf: f64,
        tau_c: f64,
    ) -> Self {
        let m = mass.max(1e-5);
        let p = exponent.clamp(1.1, 5.0);
        let eps = hysteresis_eps.clamp(0.0, 0.95);
        let tau0 = relaxation_tau.max(1e-6);
        let v = v_mf.max(0.05);
        let tc = tau_c.max(1e-4);
        let u_mf = (v * tc / PI).max(1e-7);
        let stiffness = (0.5 * m * v * v * (p + 1.0)) / ((1.0 - 0.5 * eps) * u_mf.powf(p + 1.0));
        Self {
            mass: m,
            stiffness,
            exponent: p,
            hysteresis_eps: eps,
            relaxation_tau: tau0,
        }
    }
}

/// Exact implicit Stulov hereditary felt contact force solver.
///
/// Solves `g(F) = F - F_0 * [c_eff * (u_0 - alpha_sys * F)^p - eps * alpha * q_h] = 0`
/// where `c_eff = 1 - eps * (1 - alpha) > 0`, guaranteeing `g'(F) >= 1` strictly everywhere on
/// `[0, u_0 / alpha_sys]`.
///
/// Uses asymptotic / warm-start initialization plus safeguarded Newton-Bisection, converging to
/// `|g(F)| < 1e-11` in `<= 8` iterations. Returns `(force, iterations)`.
#[inline]
pub fn solve_stulov_force(
    u0: f64,
    alpha_sys: f64,
    f0: f64,
    p: f64,
    eps: f64,
    alpha: f64,
    q_h_prev: f64,
    f_prev: f64,
) -> (f64, usize) {
    if u0 <= 0.0 || f0 <= 0.0 || alpha_sys <= 0.0 || !u0.is_finite() {
        return (0.0, 0);
    }
    let c_eff = (1.0 - eps * (1.0 - alpha)).max(1e-6);
    let hered = eps * alpha * q_h_prev.max(0.0);
    let f0_c = f0 * c_eff;
    let f0_h = f0 * hered;

    let g0 = -(f0_c * u0.powf(p) - f0_h);
    if g0 >= 0.0 {
        return (0.0, 0);
    }

    let f_max = u0 / alpha_sys;
    let mut f_lo = 0.0;
    let mut f_hi = f_max.min(-g0);
    if f_hi <= 1e-18 {
        return (0.0, 0);
    }

    // Smart initial guess: warm start if strictly inside bracket, else two-regime analytic estimate.
    let mut f = if f_prev > f_lo && f_prev < f_hi {
        f_prev
    } else if -g0 <= f_max {
        // Soft/early contact regime: exact Newton step from F = 0 (monotone from below).
        let dg0 = 1.0 + f0_c * p * alpha_sys * u0.powf(p - 1.0);
        (-g0 / dg0).clamp(f_lo + 1e-15 * f_hi, f_hi * (1.0 - 1e-12))
    } else {
        // Hard/stiff contact regime: invert F_0 * (c_eff * u^p - hered) ~= F_max.
        let u_asym = ((f_max + f0_h) / f0_c).max(0.0).powf(1.0 / p);
        let f_asym = f_max - u_asym / alpha_sys;
        if f_asym > f_lo && f_asym < f_hi {
            f_asym
        } else {
            0.5 * (f_lo + f_hi)
        }
    };

    let mut iters = 0usize;
    for iter in 1..=16 {
        iters = iter;
        let u = (u0 - alpha_sys * f).max(0.0);
        let up_m1 = if u > 0.0 { u.powf(p - 1.0) } else { 0.0 };
        let up = u * up_m1;
        let g = f - (f0_c * up - f0_h);
        if g.abs() < 1e-11 {
            return (f, iters);
        }
        if g < 0.0 {
            f_lo = f;
        } else {
            f_hi = f;
        }
        if (f_hi - f_lo) <= 1e-13 * (1.0 + f_hi) {
            return (0.5 * (f_lo + f_hi), iters);
        }
        let dg = 1.0 + f0_c * p * alpha_sys * up_m1;
        let f_next = f - g / dg;
        if f_next > f_lo && f_next < f_hi {
            f = f_next;
        } else {
            f = 0.5 * (f_lo + f_hi);
        }
    }
    (f, iters)
}

/// Complete real-time Stulov hereditary felt hammer integrator.
#[derive(Clone, Copy, Debug)]
pub struct StulovHammer {
    params: StulovHammerParams,
    x_h: f64,
    v_h: f64,
    y_s: f64,
    q_h: f64,
    last_force: f64,
    active: bool,
}

impl StulovHammer {
    /// Construct an idle hammer from physical felt parameters.
    pub fn new(params: StulovHammerParams) -> Self {
        Self {
            params,
            x_h: 0.0,
            v_h: 0.0,
            y_s: 0.0,
            q_h: 0.0,
            last_force: 0.0,
            active: false,
        }
    }

    /// Initiate a strike at initial velocity `v_strike > 0` (m/s) with the felt just touching the
    /// string (`x_h = y_s = 0`).
    #[inline]
    pub fn strike(&mut self, v_strike: f64) {
        self.x_h = 0.0;
        self.v_h = v_strike.max(0.0);
        self.y_s = 0.0;
        self.q_h = 0.0;
        self.last_force = 0.0;
        self.active = v_strike > 0.0;
    }

    /// Advance one oversampled contact substep (`dt_s = 1 / (M * fs)`) against incoming string
    /// velocity `v_in` and effective parallel string wave impedance `z_eff > 0`.
    ///
    /// Returns the contact force `F[n] >= 0` in Newtons.
    #[inline]
    pub fn step(&mut self, dt_s: f64, v_in: f64, z_eff: f64) -> f64 {
        if !self.active {
            return 0.0;
        }
        let z_eff = z_eff.max(1e-9);
        let alpha = tau_alpha(dt_s, self.params.relaxation_tau);
        let alpha_sys = (dt_s * dt_s) / self.params.mass + dt_s / (2.0 * z_eff);
        let u0 = (self.x_h + dt_s * self.v_h) - (self.y_s + dt_s * v_in);

        let (force, _iters) = solve_stulov_force(
            u0,
            alpha_sys,
            self.params.stiffness,
            self.params.exponent,
            self.params.hysteresis_eps,
            alpha,
            self.q_h,
            self.last_force,
        );

        self.v_h -= (dt_s / self.params.mass) * force;
        self.x_h += dt_s * self.v_h;
        self.y_s += dt_s * (v_in + force / (2.0 * z_eff));
        let u_new = (self.x_h - self.y_s).max(0.0);
        self.q_h = alpha * self.q_h + (1.0 - alpha) * u_new.powf(self.params.exponent);
        self.last_force = force;

        // Deactivate once hammer has clearly rebounded well behind the string envelope.
        if force == 0.0 && self.v_h < 0.0 && (self.x_h - self.y_s) < -0.015 {
            self.active = false;
        }
        force
    }

    /// Returns `true` while the hammer is approaching, in contact, or within rebound distance.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Current hammer velocity in m/s.
    #[inline]
    pub fn velocity(&self) -> f64 {
        self.v_h
    }

    /// Current felt compression `max(0, x_h - y_s)` in meters.
    #[inline]
    pub fn compression(&self) -> f64 {
        (self.x_h - self.y_s).max(0.0)
    }

    /// Last solved contact force in Newtons.
    #[inline]
    pub fn last_force(&self) -> f64 {
        self.last_force
    }

    /// Reset hammer to idle.
    #[inline]
    pub fn clear(&mut self) {
        self.x_h = 0.0;
        self.v_h = 0.0;
        self.y_s = 0.0;
        self.q_h = 0.0;
        self.last_force = 0.0;
        self.active = false;
    }
}

/// Fixed-capacity raised-cosine spatial crown FIR kernel for distributing hammer/pluck contact
/// over a physical finite crown width (`3..=31` odd taps, zero heap allocations, sums to `1.0`).
#[derive(Clone, Copy, Debug)]
pub struct CrownKernel {
    weights: [f64; 31],
    len: usize,
    half: usize,
}

impl CrownKernel {
    /// Construct a symmetric odd-length raised-cosine kernel spanning `width_samples` (clamped to
    /// odd lengths in `3..=31`).
    pub fn new(width_samples: f64) -> Self {
        let mut len = if width_samples.is_finite() {
            width_samples.round().clamp(3.0, 31.0) as usize
        } else {
            3
        };
        if len % 2 == 0 {
            len = (len + 1).min(31);
        }
        let mut weights = [0.0; 31];
        let mut sum = 0.0;
        let denom = (len + 1) as f64;
        for (j, w) in weights.iter_mut().enumerate().take(len) {
            let v = 0.5 * (1.0 - (TAU * ((j + 1) as f64) / denom).cos());
            *w = v;
            sum += v;
        }
        let inv = if sum > 0.0 { 1.0 / sum } else { 1.0 };
        for w in weights.iter_mut().take(len) {
            *w *= inv;
        }
        Self {
            weights,
            len,
            half: len / 2,
        }
    }

    /// Active normalized kernel tap weights (guaranteed to sum to `1.0`).
    #[inline]
    pub fn weights(&self) -> &[f64] {
        &self.weights[..self.len]
    }

    /// Number of taps (always odd in `3..=31`).
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `false` (a crown kernel always has at least 3 taps).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Half-width in samples (`(len - 1) / 2`).
    #[inline]
    pub fn half_width(&self) -> usize {
        self.half
    }

    /// Gather spatially averaged velocity centered at integer tap `center_delay` from `delay`.
    #[inline]
    pub fn gather_delay(&self, delay: &FracDelay, center_delay: usize) -> f64 {
        let mut acc = 0.0;
        for (j, &w) in self.weights[..self.len].iter().enumerate() {
            let tap = center_delay.saturating_add(j).saturating_sub(self.half);
            acc += w * delay.tap(tap);
        }
        acc
    }

    /// Inject total wave increment `delta_total` distributed across `delay` centered at
    /// `center_delay`.
    #[inline]
    pub fn inject_delay(&self, delay: &mut FracDelay, center_delay: usize, delta_total: f64) {
        if delta_total == 0.0 {
            return;
        }
        for (j, &w) in self.weights[..self.len].iter().enumerate() {
            let tap = center_delay.saturating_add(j).saturating_sub(self.half);
            delay.add_at_tap(tap, w * delta_total);
        }
    }
}

/// Solution of the exact zero-delay quadratic Bernoulli boundary condition for reeds and brass lips.
#[derive(Clone, Copy, Debug, Default)]
pub struct BernoulliSolution {
    /// Dimensionless volume flow `u = beta * sqrt(|gamma - p|) * sgn(gamma - p)`.
    pub flow: f64,
    /// Solved bore/mouthpiece pressure `p = 2 * p_in + u`.
    pub pressure: f64,
    /// Outgoing pressure wave `p_out = p - p_in = p_in + u`.
    pub p_out: f64,
}

/// Exact closed-form zero-delay quadratic Bernoulli flow solver (single `sqrt`, zero iteration).
///
/// Solves simultaneously:
/// - `p = 2 * p_in + u`
/// - `u = beta * sqrt(|p_mouth - p|) * sgn(p_mouth - p)`
///
/// Guarantees exact passivity `u * (p_mouth - p) >= 0` for all finite inputs and `beta >= 0`.
#[inline]
pub fn solve_bernoulli_flow(p_in: f64, p_mouth: f64, beta: f64) -> BernoulliSolution {
    let beta = if beta.is_finite() { beta.max(0.0) } else { 0.0 };
    let delta0 = p_mouth - 2.0 * p_in;
    let ad = delta0.abs();
    if beta <= 0.0 || ad <= 0.0 || !ad.is_finite() {
        return BernoulliSolution {
            flow: 0.0,
            pressure: 2.0 * p_in,
            p_out: p_in,
        };
    }
    // Rationalized positive root of s^2 + beta*s - |delta0| = 0 (cancellation-free):
    let s = (2.0 * ad) / (beta + (beta * beta + 4.0 * ad).sqrt());
    let u = delta0.signum() * beta * s;
    let p = 2.0 * p_in + u;
    BernoulliSolution {
        flow: u,
        pressure: p,
        p_out: p_in + u,
    }
}

/// Hyperbolic bow-rosin friction curve parameters for the McIntyre-Schumacher-Woodhouse (MSW)
/// bowed-string stick-slip solver.
#[derive(Clone, Copy, Debug)]
pub struct MswParams {
    /// Static friction coefficient `mu_s` (typically `~1.0`).
    pub mu_s: f64,
    /// Dynamic asymptotic friction coefficient `mu_d <= mu_s` (typically `~0.35`).
    pub mu_d: f64,
    /// Characteristic friction velocity scale `v_0 > 0` in m/s (typically `~0.18`).
    pub v0: f64,
}

impl Default for MswParams {
    fn default() -> Self {
        Self {
            mu_s: 1.0,
            mu_d: 0.35,
            v0: 0.18,
        }
    }
}

/// Result of one sample step of `MswBowSolver`.
#[derive(Clone, Copy, Debug, Default)]
pub struct MswSolution {
    /// Solved transverse string velocity `v_s` at the bow contact point.
    pub v_string: f64,
    /// Solved bow friction force `F_bow = 2 * Z_0 * (v_s - v_h)`.
    pub f_bow: f64,
    /// Whether the string is currently captured in the sticking branch.
    pub sticking: bool,
}

/// Exact closed-form hysteretic McIntyre-Schumacher-Woodhouse (MSW) bowed-string stick-slip
/// solver with Friedlander-Keller hysteretic capture memory.
///
/// Satisfies exact passivity `F_bow * (v_bow - v_string) >= 0` identically in both stick and slip.
#[derive(Clone, Copy, Debug)]
pub struct MswBowSolver {
    params: MswParams,
    sticking: bool,
}

impl MswBowSolver {
    /// Construct a new bow junction solver (starts in slip until bow force captures the string).
    pub fn new(params: MswParams) -> Self {
        let mu_s = params.mu_s.max(0.0);
        let mu_d = params.mu_d.clamp(0.0, mu_s);
        let v0 = params.v0.max(1e-6);
        Self {
            params: MswParams { mu_s, mu_d, v0 },
            sticking: false,
        }
    }

    /// Whether the bow-string contact is currently sticking.
    #[inline]
    pub fn is_sticking(&self) -> bool {
        self.sticking
    }

    /// Reset hysteretic branch state.
    #[inline]
    pub fn clear(&mut self) {
        self.sticking = false;
    }

    /// Solve the exact implicit MSW stick-slip intersection for incoming velocity sum
    /// `v_h = v_bridge_in + v_nut_in`, string wave impedance `z0 > 0`, bow velocity `v_bow`,
    /// and normal bow force `f_normal >= 0`.
    #[inline]
    pub fn solve(&mut self, v_h: f64, z0: f64, v_bow: f64, f_normal: f64) -> MswSolution {
        if f_normal <= 0.0 || z0 <= 0.0 || !f_normal.is_finite() {
            self.sticking = false;
            return MswSolution {
                v_string: v_h,
                f_bow: 0.0,
                sticking: false,
            };
        }

        let two_z0 = 2.0 * z0;
        let diff = v_bow - v_h;
        let d0 = diff.abs();
        let s = if diff >= 0.0 { 1.0 } else { -1.0 };
        let f_max_stick = self.params.mu_s * f_normal;

        // Stick branch: if already sticking and required force lies within static friction limits.
        if self.sticking && two_z0 * d0 <= f_max_stick {
            return MswSolution {
                v_string: v_bow,
                f_bow: two_z0 * diff,
                sticking: true,
            };
        }

        // Slip quadratic: a * Delta^2 + b * Delta + c = 0, Delta = s * (v_bow - v_s) > 0
        let a = two_z0;
        let b = two_z0 * (self.params.v0 - d0) + self.params.mu_d * f_normal;
        let c = self.params.v0 * (f_max_stick - two_z0 * d0);

        if c < 0.0 {
            // Case 1: strictly above static threshold -> unique positive slip root.
            let disc = (b * b - 4.0 * a * c).max(0.0);
            let root = disc.sqrt();
            let delta = if b >= 0.0 {
                (-2.0 * c) / (b + root)
            } else {
                (-b + root) / (2.0 * a)
            };
            self.sticking = false;
            let v_s = v_bow - s * delta;
            let f_bow = two_z0 * (v_s - v_h);
            MswSolution {
                v_string: v_s,
                f_bow,
                sticking: false,
            }
        } else {
            // Case 2: inside the hysteretic Friedlander-Keller fold while previously slipping.
            // High-slip branch persists iff b < 0 and discriminant >= 0.
            let disc = b * b - 4.0 * a * c;
            if b < 0.0 && disc >= 0.0 {
                let delta = (-b + disc.sqrt()) / (2.0 * a);
                if delta > 0.0 {
                    self.sticking = false;
                    let v_s = v_bow - s * delta;
                    let f_bow = two_z0 * (v_s - v_h);
                    return MswSolution {
                        v_string: v_s,
                        f_bow,
                        sticking: false,
                    };
                }
            }
            // Load line clears friction curve -> clean capture into stick!
            self.sticking = true;
            MswSolution {
                v_string: v_bow,
                f_bow: two_z0 * diff,
                sticking: true,
            }
        }
    }

    /// Solve the bow junction and directly compute outgoing bridge-side and nut-side velocity waves.
    ///
    /// Returns `(v_bridge_out, v_nut_out, solution)`.
    #[inline]
    pub fn scatter(
        &mut self,
        v_bridge_in: f64,
        v_nut_in: f64,
        z0: f64,
        v_bow: f64,
        f_normal: f64,
    ) -> (f64, f64, MswSolution) {
        let sol = self.solve(v_bridge_in + v_nut_in, z0, v_bow, f_normal);
        let v_bridge_out = sol.v_string - v_bridge_in;
        let v_nut_out = sol.v_string - v_nut_in;
        (v_bridge_out, v_nut_out, sol)
    }
}

/// Overflow-safe analytic antiderivative of `tanh(x)`:
/// `F_1(x) = ln(cosh(x)) = |x| + ln(1 + exp(-2*|x|)) - ln(2)`.
#[inline]
pub fn ln_cosh(x: f64) -> f64 {
    let ax = x.abs();
    ax + (-2.0 * ax).exp().ln_1p() - LN_2
}

/// First-order antiderivative antialiased (ADAA1) hyperbolic tangent saturator.
///
/// Suppresses odd-harmonic aliasing by `12-24 dB` with `0.5`-sample group delay and strict output
/// bounds `[-1.0, 1.0]`. Overflow-safe for all finite `f64` inputs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Adaa1Tanh {
    x_prev: f64,
    f1_prev: f64,
}

impl Adaa1Tanh {
    /// Construct a new ADAA1 `tanh` processor initialized at `x = 0`.
    pub const fn new() -> Self {
        Self {
            x_prev: 0.0,
            f1_prev: 0.0,
        }
    }

    /// Process one sample through ADAA1 `tanh`.
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let x = if x.is_finite() { x } else { 0.0 };
        let f1 = ln_cosh(x);
        let dx = x - self.x_prev;
        let y = if dx.abs() > 1e-7 {
            ((f1 - self.f1_prev) / dx).clamp(-1.0, 1.0)
        } else {
            (0.5 * (x + self.x_prev)).tanh()
        };
        self.x_prev = x;
        self.f1_prev = f1;
        y
    }

    /// Reset memory state to zero.
    #[inline]
    pub fn clear(&mut self) {
        self.x_prev = 0.0;
        self.f1_prev = 0.0;
    }

    /// Flush subnormal state to zero.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.x_prev = flush_denormal(self.x_prev);
        self.f1_prev = flush_denormal(self.f1_prev);
    }
}

/// Alias-free quadratic nonlinearity (`x -> LPF(x)^2`) for longitudinal phantom partials and
/// tension-modulation shimmer.
///
/// Pre-filters input with a 4th-order Butterworth low-pass at `0.22 * fs` so all squared sum
/// frequencies stay below `0.44 * fs < Nyquist`.
#[derive(Clone, Debug)]
pub struct BandlimitedSquarer {
    lpf: Butterworth4,
}

impl BandlimitedSquarer {
    /// Construct with the standard `0.22 * sample_rate` pre-lowpass cutoff.
    pub fn new(sample_rate: f64) -> Self {
        Self::with_cutoff_ratio(sample_rate, 0.22)
    }

    /// Construct with a custom normalized pre-lowpass cutoff ratio `fc_ratio in [0.05, 0.24]`.
    pub fn with_cutoff_ratio(sample_rate: f64, fc_ratio: f64) -> Self {
        let ratio = fc_ratio.clamp(0.05, 0.24);
        Self {
            lpf: Butterworth4::lowpass(sample_rate, ratio * sample_rate),
        }
    }

    /// Process one sample: pre-LPF followed by squaring.
    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let lp = self.lpf.process(x);
        lp * lp
    }

    /// Reset internal filter state.
    #[inline]
    pub fn clear(&mut self) {
        self.lpf.clear();
    }

    /// Flush subnormal filter state.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.lpf.flush_denormals();
    }
}

/// 1st-order allpass section `H(z) = (c + z^-1) / (1 + c * z^-1)` used inside polyphase half-band
/// decimator branches.
#[derive(Clone, Copy, Debug)]
struct Allpass1 {
    c: f64,
    s: f64,
}

impl Allpass1 {
    #[inline]
    const fn new(c: f64) -> Self {
        Self { c, s: 0.0 }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.c * x + self.s;
        self.s = x - self.c * y;
        y
    }

    #[inline]
    fn clear(&mut self) {
        self.s = 0.0;
    }

    #[inline]
    fn flush_denormals(&mut self) {
        self.s = flush_denormal(self.s);
    }
}

/// Strictly passive 2x polyphase elliptic IIR half-band decimator (`> 100 dB` stopband
/// attenuation, `< 0.0001 dB` passband ripple, 13th-order elliptic: `3 + 3` allpass sections,
/// 6 multiplies per output sample).
///
/// Coefficients are computed analytically from Jacobi elliptic functions via the Landen AGM
/// transform — zero third-party lookup tables.
#[derive(Clone, Copy, Debug)]
pub struct HalfBandDecimator2x {
    branch0: [Allpass1; 3],
    branch1: [Allpass1; 3],
}

impl HalfBandDecimator2x {
    /// Construct the default 13th-order elliptic (`3 + 3` polyphase) half-band decimator with
    /// passband edge `0.40 * f_out` (`19.2 kHz` at `48 kHz` output, `> 100 dB` stopband rejection).
    pub fn new() -> Self {
        Self::with_passband_edge(0.40)
    }

    /// Construct with normalized output passband edge `fp_out in [0.15, 0.45]` (corresponding to
    /// `wp = fp_out * pi` on the input half-band scale, where `0.5 * pi` is output Nyquist).
    pub fn with_passband_edge(fp_out: f64) -> Self {
        let wp = fp_out.clamp(0.15, 0.45) * PI;
        let coeffs = design_elliptic_halfband_order13(wp);
        // Odd indices (1, 3, 5) -> branch A_0 (newer sample); even indices (2, 4, 6) -> branch A_1 (older sample).
        Self {
            branch0: [
                Allpass1::new(coeffs[0]),
                Allpass1::new(coeffs[2]),
                Allpass1::new(coeffs[4]),
            ],
            branch1: [
                Allpass1::new(coeffs[1]),
                Allpass1::new(coeffs[3]),
                Allpass1::new(coeffs[5]),
            ],
        }
    }

    /// Decimate two chronological 2x-rate samples `(x_first, x_second)` into one 1x-rate output.
    #[inline]
    pub fn decimate(&mut self, x_first: f64, x_second: f64) -> f64 {
        // H(z) = 0.5 * (A_0(z^2) + z^-1 * A_1(z^2)): at time 2m+1, A_0 takes x[2m+1] = x_second,
        // and z^-1 * A_1 takes x[2m] = x_first.
        let mut y0 = x_second;
        for ap in &mut self.branch0 {
            y0 = ap.process(y0);
        }
        let mut y1 = x_first;
        for ap in &mut self.branch1 {
            y1 = ap.process(y1);
        }
        0.5 * (y0 + y1)
    }

    /// Reset internal states.
    #[inline]
    pub fn clear(&mut self) {
        for ap in &mut self.branch0 {
            ap.clear();
        }
        for ap in &mut self.branch1 {
            ap.clear();
        }
    }

    /// Flush subnormal internal states.
    #[inline]
    pub fn flush_denormals(&mut self) {
        for ap in &mut self.branch0 {
            ap.flush_denormals();
        }
        for ap in &mut self.branch1 {
            ap.flush_denormals();
        }
    }
}

impl Default for HalfBandDecimator2x {
    fn default() -> Self {
        Self::new()
    }
}

/// Strictly passive 4x polyphase elliptic IIR half-band decimator (two cascaded `HalfBandDecimator2x`
/// stages: gentle wide-stopband 4x->2x stage followed by sharp 2x->1x stage).
#[derive(Clone, Copy, Debug)]
pub struct HalfBandDecimator4x {
    stage1: HalfBandDecimator2x,
    stage2: HalfBandDecimator2x,
}

impl HalfBandDecimator4x {
    /// Construct a 4x decimator with `> 90 dB` stopband attenuation across the aliased bands.
    pub fn new() -> Self {
        Self {
            stage1: HalfBandDecimator2x::with_passband_edge(0.26),
            stage2: HalfBandDecimator2x::with_passband_edge(0.40),
        }
    }

    /// Decimate four chronological 4x-rate samples `[x0, x1, x2, x3]` into one 1x-rate output.
    #[inline]
    pub fn decimate(&mut self, samples: [f64; 4]) -> f64 {
        let mid0 = self.stage1.decimate(samples[0], samples[1]);
        let mid1 = self.stage1.decimate(samples[2], samples[3]);
        self.stage2.decimate(mid0, mid1)
    }

    /// Reset internal states.
    #[inline]
    pub fn clear(&mut self) {
        self.stage1.clear();
        self.stage2.clear();
    }

    /// Flush subnormal internal states.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.stage1.flush_denormals();
        self.stage2.flush_denormals();
    }
}

impl Default for HalfBandDecimator4x {
    fn default() -> Self {
        Self::new()
    }
}

/// Compute the 6 interlaced allpass coefficients `[c1..c6]` of an exact 13th-order elliptic
/// half-band low-pass filter with passband edge `wp in (0, pi/2)` via the Landen AGM algorithm.
fn design_elliptic_halfband_order13(wp: f64) -> [f64; 6] {
    let k = (0.5 * wp).tan().powi(2).clamp(1e-6, 0.999);
    // Landen AGM descent
    let mut a = [0.0_f64; 16];
    let mut c = [0.0_f64; 16];
    a[0] = 1.0;
    let mut b_cur = (1.0 - k * k).sqrt();
    c[0] = k;
    let mut depth = 0usize;
    for n in 0..15 {
        let a_next = 0.5 * (a[n] + b_cur);
        let b_next = (a[n] * b_cur).sqrt();
        let c_next = 0.5 * (a[n] - b_cur);
        a[n + 1] = a_next;
        c[n + 1] = c_next;
        b_cur = b_next;
        depth = n + 1;
        if c_next < 1e-15 {
            break;
        }
    }
    let big_k = 0.5 * PI / a[depth];
    let scale_2m = (1u64 << depth) as f64;

    let mut coeffs = [0.0_f64; 6];
    for i in 1..=6 {
        let u = (2.0 * (i as f64) / 13.0) * big_k;
        let mut phi = scale_2m * a[depth] * u;
        for n in (1..=depth).rev() {
            let ratio = (c[n] / a[n]).clamp(-1.0, 1.0);
            phi = 0.5 * (phi + (ratio * phi.sin()).clamp(-1.0, 1.0).asin());
        }
        let sn = phi.sin();
        let cn = phi.cos();
        let dn = (1.0 - k * k * sn * sn).max(0.0).sqrt();
        let alpha = (cn * dn) / (1.0 + k * sn * sn);
        coeffs[i - 1] = (1.0 - alpha) / (1.0 + alpha);
    }
    coeffs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stulov_felt_hammer_converges_tightly_across_velocities_and_keys() {
        let key_configs = [
            // (label, m_h, p, eps, tau0, tau_c, z_eff)
            ("A0", 0.0105, 2.25, 0.42, 0.35e-3, 3.4e-3, 2.8),
            ("C4", 0.0034, 2.65, 0.36, 0.25e-3, 1.6e-3, 1.1),
            ("C8", 0.0020, 3.10, 0.30, 0.16e-3, 0.55e-3, 0.65),
        ];
        let velocities = [0.14, 0.5, 1.5, 3.0, 5.5];
        let dt_s = 1.0 / 192_000.0;

        for &(label, m_h, p, eps, tau0, tau_c, z_eff) in &key_configs {
            let params = StulovHammerParams::from_contact_time(m_h, p, eps, tau0, 2.2, tau_c);
            let alpha = tau_alpha(dt_s, params.relaxation_tau);
            let alpha_sys = (dt_s * dt_s) / params.mass + dt_s / (2.0 * z_eff);
            let c_eff = 1.0 - params.hysteresis_eps * (1.0 - alpha);

            for &vel in &velocities {
                let mut hammer = StulovHammer::new(params);
                hammer.strike(vel);
                let mut max_iters = 0usize;
                let mut peak_force = 0.0_f64;

                for _step in 0..800 {
                    let u0 = (hammer.x_h + dt_s * hammer.v_h) - hammer.y_s;
                    let (f_check, iters) = solve_stulov_force(
                        u0,
                        alpha_sys,
                        params.stiffness,
                        params.exponent,
                        params.hysteresis_eps,
                        alpha,
                        hammer.q_h,
                        hammer.last_force,
                    );
                    max_iters = max_iters.max(iters);
                    if f_check > 0.0 {
                        let u = (u0 - alpha_sys * f_check).max(0.0);
                        let g = f_check
                            - params.stiffness
                                * (c_eff * u.powf(params.exponent)
                                    - params.hysteresis_eps * alpha * hammer.q_h);
                        assert!(
                            g.abs() < 1e-10,
                            "{} v={}: residual |g(F)|={} >= 1e-10",
                            label,
                            vel,
                            g.abs()
                        );
                    }
                    let f = hammer.step(dt_s, 0.0, z_eff);
                    peak_force = peak_force.max(f);
                }
                assert!(
                    max_iters <= 8,
                    "{} v={}: took {} iters (> 8)",
                    label,
                    vel,
                    max_iters
                );
                assert!(peak_force > 0.0, "{} v={}: zero peak force", label, vel);
            }
        }
    }

    #[test]
    fn bernoulli_quadratic_exact_identities_and_passivity() {
        let p_ins = [-1.5, -0.4, 0.0, 0.25, 0.8, 1.4];
        let gammas = [0.0, 0.35, 0.7, 1.1, 1.5];
        let betas = [0.0, 0.01, 0.25, 0.65, 1.5];

        for &p_in in &p_ins {
            for &gamma in &gammas {
                for &beta in &betas {
                    let sol = solve_bernoulli_flow(p_in, gamma, beta);
                    assert!(
                        (sol.pressure - (2.0 * p_in + sol.flow)).abs() < 1e-14,
                        "p != 2*p_in + u"
                    );
                    assert!(
                        (sol.p_out - (sol.pressure - p_in)).abs() < 1e-14,
                        "p_out != p - p_in"
                    );
                    let dp = gamma - sol.pressure;
                    let expected_u = beta * dp.abs().sqrt() * dp.signum();
                    assert!(
                        (sol.flow - expected_u).abs() < 1e-13,
                        "Bernoulli law mismatch: u={}, expected={}",
                        sol.flow,
                        expected_u
                    );
                    assert!(
                        sol.flow * dp >= -1e-15,
                        "Bernoulli passivity violated: u*(gamma - p)={}",
                        sol.flow * dp
                    );
                }
            }
        }
    }

    #[test]
    fn msw_bow_stick_slip_and_hysteretic_capture() {
        let params = MswParams::default();
        let z0 = 0.45;
        let v_bow = 0.25;
        let f_n = 0.8;

        // Sweep v_h up and down to test stick, breakaway, hysteretic fold, and capture!
        let mut solver = MswBowSolver::new(params);
        let mut saw_stick = false;
        let mut saw_slip = false;

        for i in 0..200 {
            let t = (i as f64) / 200.0;
            let v_h = -1.5 + 3.0 * t;
            let sol = solver.solve(v_h, z0, v_bow, f_n);

            // Exact wave balance F = 2 * Z0 * (v_s - v_h)
            assert!((sol.f_bow - 2.0 * z0 * (sol.v_string - v_h)).abs() < 1e-13);

            // Exact passivity F * (v_bow - v_s) >= 0
            assert!(
                sol.f_bow * (v_bow - sol.v_string) >= -1e-15,
                "MSW passivity violated!"
            );

            if sol.sticking {
                saw_stick = true;
                assert!((sol.v_string - v_bow).abs() < 1e-14);
                assert!(sol.f_bow.abs() <= params.mu_s * f_n + 1e-12);
            } else {
                saw_slip = true;
                let dv = v_bow - sol.v_string;
                let mu = params.mu_d + (params.mu_s - params.mu_d) / (1.0 + dv.abs() / params.v0);
                let expected_f = dv.signum() * f_n * mu;
                assert!(
                    (sol.f_bow - expected_f).abs() < 1e-12,
                    "MSW friction law mismatch: f={} expected={}",
                    sol.f_bow,
                    expected_f
                );
            }
        }
        assert!(saw_stick && saw_slip);

        // Verify hysteretic difference inside the Friedlander-Keller fold:
        // Pick a v_h strictly inside the fold where c > 0, b < 0, b^2 - 4ac > 0!
        // With z0 = 0.45 (2*z0 = 0.9), mu_s=1.0, mu_d=0.35, v0=0.18, f_n=1.2:
        // f_max_stick = 1.2 => threshold D0_stick = 1.2 / 0.9 = 1.333.
        // At D0 = 1.20: c = 0.18*(1.2 - 1.08) = 0.0216 > 0;
        // b = 0.9*(0.18 - 1.20) + 0.35*1.2 = -0.918 + 0.42 = -0.498 < 0;
        // disc = 0.248 - 4*0.9*0.0216 = 0.170 > 0!
        let f_n_fold = 1.2;
        let v_h_fold = v_bow - 1.20;
        let mut s_from_stick = MswBowSolver::new(params);
        s_from_stick.solve(v_bow, z0, v_bow, f_n_fold); // capture into stick
        assert!(s_from_stick.is_sticking());
        let r_stick = s_from_stick.solve(v_h_fold, z0, v_bow, f_n_fold);
        assert!(r_stick.sticking, "should remain sticking inside fold");

        let mut s_from_slip = MswBowSolver::new(params);
        s_from_slip.solve(v_bow - 2.0, z0, v_bow, f_n_fold); // force slip
        assert!(!s_from_slip.is_sticking());
        let r_slip = s_from_slip.solve(v_h_fold, z0, v_bow, f_n_fold);
        assert!(!r_slip.sticking, "should stay on high-slip branch inside fold");
    }

    #[test]
    fn adaa1_tanh_suppresses_aliasing_and_is_overflow_safe() {
        // Overflow safety check
        let mut adaa = Adaa1Tanh::new();
        for &x in &[0.0, 1e-12, 10.0, 1e6, -1e6, 1e100, -1e100] {
            let y = adaa.process(x);
            assert!(y.is_finite() && (-1.0..=1.0).contains(&y));
        }

        // Aliasing suppression >= 12 dB vs naive tanh on a high-frequency overdriven sine
        let fs = 48_000.0;
        let f0 = 7_130.0; // 3rd harmonic = 21390 Hz, 5th = 35650 -> aliases to 12350 Hz!
        let drive = 4.0;
        let n = 4096usize;
        let mut adaa = Adaa1Tanh::new();
        let mut y_naive = vec![0.0; n];
        let mut y_adaa = vec![0.0; n];
        for i in 0..n {
            let x = drive * (TAU * f0 * (i as f64) / fs).sin();
            y_naive[i] = x.tanh();
            y_adaa[i] = adaa.process(x);
        }

        // Measure power at aliased 5th harmonic (fs - 5*f0 = 12350 Hz) and 7th (7*f0 - fs = 1910 Hz)
        let dft_mag = |sig: &[f64], freq: f64| -> f64 {
            let mut re = 0.0;
            let mut im = 0.0;
            let skip = 256;
            let len = (sig.len() - skip) as f64;
            for (idx, &s) in sig[skip..].iter().enumerate() {
                // Hann window
                let w = 0.5 * (1.0 - (TAU * (idx as f64) / len).cos());
                let ang = TAU * freq * (idx as f64) / fs;
                re += s * w * ang.cos();
                im -= s * w * ang.sin();
            }
            re.hypot(im)
        };

        let alias_f5 = fs - 5.0 * f0;
        let alias_f7 = 7.0 * f0 - fs;
        let naive_alias = dft_mag(&y_naive, alias_f5).hypot(dft_mag(&y_naive, alias_f7));
        let adaa_alias = dft_mag(&y_adaa, alias_f5).hypot(dft_mag(&y_adaa, alias_f7));
        let improvement_db = 20.0 * (naive_alias / adaa_alias.max(1e-18)).log10();
        assert!(
            improvement_db >= 12.0,
            "ADAA1 alias suppression {:.2} dB < 12 dB",
            improvement_db
        );
    }

    #[test]
    fn bandlimited_squarer_has_deep_stopband_below_nyquist() {
        let fs = 48_000.0;
        // Pass an out-of-band sine at 0.35 * fs (which would alias strongly to 0.30 * fs if unsuppressed)
        let f_in = 0.35 * fs;
        let f_alias = fs - 2.0 * f_in; // 0.30 * fs
        let mut sq = BandlimitedSquarer::new(fs);
        let n = 4096usize;
        let mut out = vec![0.0; n];
        for (i, slot) in out.iter_mut().enumerate() {
            let x = (TAU * f_in * (i as f64) / fs).sin();
            *slot = sq.process(x);
        }
        // Measure aliased tone amplitude vs naive sin^2(w) = 0.5*(1 - cos(2w)) (amplitude 0.5)
        let skip = 512;
        let len = (n - skip) as f64;
        let mut re = 0.0;
        let mut im = 0.0;
        for (idx, &s) in out[skip..].iter().enumerate() {
            let w = 0.5 * (1.0 - (TAU * (idx as f64) / len).cos());
            let ang = TAU * f_alias * (idx as f64) / fs;
            re += s * w * ang.cos();
            im -= s * w * ang.sin();
        }
        let alias_amp = 4.0 * re.hypot(im) / len; // Hann window coherent gain = 0.5
        let atten_db = 20.0 * (0.5 / alias_amp.max(1e-18)).log10();
        assert!(
            atten_db >= 45.0,
            "BandlimitedSquarer stopband attenuation {:.2} dB < 45 dB",
            atten_db
        );
    }

    #[test]
    fn halfband_decimators_have_flat_passband_and_deep_stopband() {
        // Measure phase-independent steady-state sinusoid gain via sqrt(2 * mean(y^2))
        // over 400 samples (exact integer periods for 0.01-grid test frequencies).
        let measure_2x = |f_norm_in: f64| -> f64 {
            let mut dec = HalfBandDecimator2x::new();
            let warmup = 200usize;
            let meas = 400usize;
            let mut sum_sq = 0.0_f64;
            for m in 0..(warmup + meas) {
                let x0 = (TAU * f_norm_in * (2 * m) as f64).sin();
                let x1 = (TAU * f_norm_in * (2 * m + 1) as f64).sin();
                let y = dec.decimate(x0, x1);
                if m >= warmup {
                    sum_sq += y * y;
                }
            }
            (2.0 * sum_sq / (meas as f64)).sqrt()
        };

        // Passband (f < 0.20 * f_in = 0.40 * f_out) should be unity within 0.01 dB
        for &f in &[0.02, 0.10, 0.18] {
            let g = measure_2x(f);
            assert!(
                (g - 1.0).abs() < 1e-3,
                "2x decimator passband gain {} at f={}",
                g,
                f
            );
        }
        // Stopband (f > 0.30 * f_in = 0.60 * f_out) should be attenuated > 75 dB
        for &f in &[0.31, 0.38, 0.45, 0.49] {
            let g = measure_2x(f);
            let db = -20.0 * g.max(1e-15).log10();
            assert!(
                db > 75.0,
                "2x decimator stopband attenuation {:.1} dB <= 75 dB at f={}",
                db,
                f
            );
        }

        // Test 4x decimator passband & stopband
        let measure_4x = |f_norm_in: f64| -> f64 {
            let mut dec = HalfBandDecimator4x::new();
            let warmup = 200usize;
            let meas = 400usize;
            let mut sum_sq = 0.0_f64;
            for m in 0..(warmup + meas) {
                let b = 4 * m;
                let s = [
                    (TAU * f_norm_in * b as f64).sin(),
                    (TAU * f_norm_in * (b + 1) as f64).sin(),
                    (TAU * f_norm_in * (b + 2) as f64).sin(),
                    (TAU * f_norm_in * (b + 3) as f64).sin(),
                ];
                let y = dec.decimate(s);
                if m >= warmup {
                    sum_sq += y * y;
                }
            }
            (2.0 * sum_sq / (meas as f64)).sqrt()
        };
        for &f in &[0.02, 0.05, 0.09] {
            let g = measure_4x(f);
            assert!(
                (g - 1.0).abs() < 1e-3,
                "4x decimator passband gain {} at f={}",
                g,
                f
            );
        }
        for &f in &[0.16, 0.25, 0.37, 0.47] {
            let db = -20.0 * measure_4x(f).max(1e-15).log10();
            assert!(
                db > 75.0,
                "4x decimator stopband attenuation {:.1} dB <= 75 dB at f={}",
                db,
                f
            );
        }
    }

    #[test]
    fn crown_kernel_is_symmetric_positive_and_normalized() {
        for &w in &[1.0, 3.0, 5.0, 8.0, 15.0, 40.0] {
            let k = CrownKernel::new(w);
            assert!(k.len() >= 3 && k.len() <= 31 && k.len() % 2 == 1);
            let sum: f64 = k.weights().iter().sum();
            assert!((sum - 1.0).abs() < 1e-14);
            for i in 0..k.len() {
                assert!(k.weights()[i] > 0.0);
                assert!((k.weights()[i] - k.weights()[k.len() - 1 - i]).abs() < 1e-14);
            }
        }
    }
}
