//! Coupled dual-polarization piano waveguide strings, strictly passive 2x2 WDF
//! bridge junction, progressive frequency-selective damper, alias-free longitudinal
//! phantom partials, and strictly passive feedforward 88-key sympathetic bank.
//!
//! # Passivity Guarantees
//! - Every string loop cascades unit-magnitude [`FracDelay`] (Thiran allpass) +
//!   unit-magnitude [`DispersionCascade`] (`rho <= 0.955`) + strictly sub-unity
//!   [`PassiveLoss`] (`|H| <= g_dc < 1`) + strictly sub-unity [`DamperFilter`]
//!   (`|H_damp| <= 1`).
//! - The 2x2 bridge junction uses [`CoupledBridge2x2`] (SPD resistance matrix +
//!   bilinear WDF vertical inertance) with `||S(e^{jw})||_2 < 1` at all frequencies.
//! - The 88-key [`SympatheticBank`] is strictly feedforward from the main bridge
//!   force bus to the soundboard (zero inter-key feedback loop -> unconditionally
//!   stable even with all 88 keys undamped and played fortissimo).

use std::f64::consts::{PI, TAU};

use makepad_phys_dsp::{
    clamp_sample_rate, flush_denormal, one_pole_coeff, sanitize, tau_alpha, BandlimitedSquarer,
    Biquad, CoupledBridge2x2, DispersionCascade, FracDelay, NoiseGen, PassiveLoss, ThiranOrder,
};

use super::board::{BridgeBus, TapRoute, NUM_BRIDGE_TAPS};
use super::hammer::PianoHammer;
use super::scale::{KeyScaleSpec, FIRST_DUPLEX_NOTE, LAST_PHANTOM_NOTE, PIANO_NUM_KEYS};

const LN_1000: f64 = 6.907_755_278_982_137;

/// Relative strike-to-strike spread of the hammer weights over the unison strings.
const STRIKE_WEIGHT_SPREAD: f64 = 0.10;

/// Relative strike-to-strike spread of the horizontal-polarization excitation per unison.
const HORZ_WEIGHT_SPREAD: f64 = 0.15;

/// Grid rate (Hz) of the felt-roughness noise: values are drawn on this fixed time grid and
/// interpolated, so every sample rate sees the same random function of time.
const ROUGHNESS_GRID_HZ: f64 = 12_000.0;

/// Scale turning the interpolated grid differences into a roughly unit-RMS signal.
const ROUGHNESS_GAIN: f64 = 1.0;

/// Felt-roughness modulation depth of the string-driving contact force at `2.2 m/s`.
const FELT_ROUGHNESS: f64 = 0.30;

/// Spread of the damper seating speed (relative) and depth (fraction of full engagement lost).
const SEAT_RATE_SPREAD: f64 = 0.30;
const SEAT_DEPTH_SPREAD: f64 = 0.10;

/// Strictly passive frequency-selective damper felt filter at engagement `d`:
/// `H_damp(z) = (1 - sqrt(d)) + d D(z) + (sqrt(d) - d) E(z)`, where
/// `D(z) = g_hf + (g_lf - g_hf) L(z)` is the fully seated felt and
/// `E(z) = g_hf + (1 - g_hf) L_e(z)` the lightly touching felt, which only grips the partials
/// above the early corner of `L_e` (`L = (1 - c) / (1 - c z^-1)` for both corners).
///
/// A convex combination of unity, `D` and `E` (each `|.| <= 1`), so it unconditionally satisfies
/// `|H_damp(e^{jw})| <= 1` for all `d in [0, 1]` and all `w`, equals `D` at `d = 1` and reduces to
/// exact unity bypass (zero phase shift) at `d == 0`.
#[derive(Clone, Copy, Debug)]
pub struct DamperFilter {
    g_hf: f64,
    g_lf: f64,
    c_d: f64,
    c_e: f64,
    lp_state: f64,
    lp_e_state: f64,
}

/// Early corner of the lightly touching felt, in multiples of the fundamental: the fundamental
/// and second partial keep singing under half pedal while the upper partials are gripped.
const DAMPER_EARLY_SPLIT: f64 = 4.0;

impl DamperFilter {
    /// Construct a sample-rate-invariant progressive damper filter for a string of
    /// fundamental `f1_hz` and compass position `u in [0, 1]`.
    pub fn new(sample_rate: f64, f1_hz: f64, u: f64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let f1 = f1_hz.max(20.0);
        let u = u.clamp(0.0, 1.0);

        // Physical high-frequency damper T60 (150 ms in bass -> 60 ms in treble)
        let t60_hf = 0.060 + 0.090 * (1.0 - u);
        // Physical low-frequency damper T60 (bass fundamentals bloom briefly under felt)
        let t60_lf = 0.130 + 0.550 * (1.0 - u) * (1.0 - u);

        let g_hf = (-LN_1000 / (f1 * t60_hf)).exp().clamp(0.05, 0.985);
        let g_lf = (-LN_1000 / (f1 * t60_lf)).exp().clamp(g_hf + 1e-4, 0.995);

        let f_d = (2.2 * f1).clamp(140.0, 2200.0).min(0.42 * fs);
        let c_d = (-TAU * f_d / fs).exp().clamp(0.0, 0.9995);
        let f_e = (DAMPER_EARLY_SPLIT * f1).max(f_d).min(0.42 * fs);
        let c_e = (-TAU * f_e / fs).exp().clamp(0.0, 0.9995);

        Self {
            g_hf,
            g_lf,
            c_d,
            c_e,
            lp_state: 0.0,
            lp_e_state: 0.0,
        }
    }

    /// Process one sample with continuous damper engagement `d in [0, 1]`.
    ///
    /// At partial engagement the felt touches the string mainly at the upper partials' loops, so
    /// the partials above the early corner see an engagement `sqrt(d)` while the fundamental
    /// region sees `d`: half-pedalling damps the highs first and lets the fundamental ring on.
    #[inline]
    pub fn process(&mut self, x: f64, d: f64) -> f64 {
        // Both low-passes stay warm while the felt is off, so damper landing is click-free.
        let lp = (1.0 - self.c_d) * x + self.c_d * self.lp_state;
        self.lp_state = lp;
        let lp_e = (1.0 - self.c_e) * x + self.c_e * self.lp_e_state;
        self.lp_e_state = lp_e;
        if d <= 1e-9 {
            return x;
        }
        let seated = (1.0 - self.g_hf) * (x - lp) + (1.0 - self.g_lf) * lp;
        let touching = (1.0 - self.g_hf) * (x - lp_e);
        x - d * seated - (d.sqrt() - d) * touching
    }

    #[inline]
    pub fn clear(&mut self) {
        self.lp_state = 0.0;
        self.lp_e_state = 0.0;
    }

    #[inline]
    pub fn flush_denormals(&mut self) {
        self.lp_state = flush_denormal(self.lp_state);
        self.lp_e_state = flush_denormal(self.lp_e_state);
    }
}

/// Exact positive phase lag (radians) of the passive vertical bridge termination
/// `-R_bridge(e^{jw}) = ((R_v - N*Z_0) + j*X_M) / ((R_v + N*Z_0) + j*X_M)`.
///
/// Since a positive bridge mass `M_b` creates a slight phase lead at high frequencies,
/// this returns a small non-positive lag so `DispersionCascade` and `FracDelay` compensate
/// it to `< 0.01 cents`.
#[inline]
fn bridge_phase_lag_v(omega: f64, r_v: f64, r_m: f64, nz0: f64) -> f64 {
    if r_m <= 0.0 || omega <= 0.0 || omega >= PI - 1e-5 {
        return 0.0;
    }
    let xm = r_m * (0.5 * omega).tan();
    let phi_den = xm.atan2((r_v + nz0).max(1e-9));
    let phi_num = xm.atan2((r_v - nz0).max(1e-9));
    phi_den - phi_num
}

/// Single-polarization stiff waveguide string loop (`f64` internal state).
#[derive(Clone, Debug)]
struct StringLoop {
    delay: FracDelay,
    disp: DispersionCascade,
    loss: PassiveLoss,
    damper: DamperFilter,
    /// Exact integer left-going hammer tap `p_L`.
    tap_l: usize,
    /// Right-going hammer tap integer floor `i_R` and fractional part `f_R in [0, 1)`.
    tap_r_int: usize,
    tap_r_frac: f64,
    /// Previous sample's right-going injection `dv` for exact 1-sample fractional self-bleed cancellation.
    prev_dv_r: f64,
}

impl StringLoop {
    fn new(
        sample_rate: f64,
        target_f1_hz: f64,
        disp: DispersionCascade,
        loss: PassiveLoss,
        damper: DamperFilter,
        thiran_order: ThiranOrder,
        r_v: f64,
        r_m: f64,
        nz0: f64,
        strike_beta: f64,
    ) -> Self {
        let omega = TAU * target_f1_hz / sample_rate;
        let phi_extra =
            disp.phase_lag(omega) + loss.phase_lag(omega) + bridge_phase_lag_v(omega, r_v, r_m, nz0);
        let min_d = (thiran_order.k() as f64) - 0.5;
        let d_req = ((TAU - phi_extra) / omega).max(min_d + 1.0);
        let max_d = (d_req.ceil() as usize) + 6;
        let mut delay = FracDelay::new(max_d, thiran_order);
        delay.set_delay_exact(d_req, omega);

        let d_int = delay.int_delay().max(2);
        let d_tot = sample_rate / target_f1_hz;
        let max_span = (d_int.saturating_sub(2)) as f64;
        let span = (strike_beta * d_tot).clamp(0.35, max_span.max(0.35));

        // Center [p_L, p_R] strictly inside live taps [0, d_int - 1] with exact integer tap_l.
        let half_avail = ((d_int as f64) - 1.0 - span).max(0.0);
        let tap_l = (0.5 * half_avail).floor() as usize;
        let p_r = ((tap_l as f64) + span).min((d_int.saturating_sub(2)) as f64);
        let tap_r_int = (p_r.floor() as usize).min(d_int.saturating_sub(2));
        let tap_r_frac = (p_r - (tap_r_int as f64)).clamp(0.0, 1.0);

        Self {
            delay,
            disp,
            loss,
            damper,
            tap_l,
            tap_r_int,
            tap_r_frac,
            prev_dv_r: 0.0,
        }
    }

    /// Advance the loop delay + dispersion + loss + damper + agraffe inversion (`-1`),
    /// returning the incoming velocity wave arriving at the bridge.
    #[inline]
    fn read_to_bridge(&mut self, damper_d: f64) -> f64 {
        let d0 = self.delay.read_thiran_before_push();
        let d1 = self.disp.process(d0);
        let d2 = self.loss.process(d1);
        let d3 = self.damper.process(d2, damper_d);
        -d3
    }

    /// Push the scattered outgoing wave leaving the bridge into the delay line.
    #[inline]
    fn push_from_bridge(&mut self, v_out: f64) {
        self.delay.push(v_out);
    }

    /// Gather the bidirectional incoming string velocity `v^- + v^+` at the strike point
    /// immediately after `push_from_bridge`, cancelling fractional injection self-bleed exactly.
    #[inline]
    fn read_at_hammer(&self) -> f64 {
        let v_minus = self.delay.tap(self.tap_l);
        let r0 = self.delay.tap(self.tap_r_int);
        let r1 = self.delay.tap(self.tap_r_int + 1);
        let f = self.tap_r_frac;
        let self_bleed = -f * (1.0 - f) * self.prev_dv_r;
        let raw_r = (1.0 - f) * r0 + f * r1 - self_bleed;
        let v_plus = -raw_r;
        v_minus + v_plus
    }

    /// Inject bidirectional hammer velocity wave increment `dv` at the strike point.
    #[inline]
    fn inject_at_hammer(&mut self, dv: f64) {
        self.prev_dv_r = dv;
        if dv == 0.0 {
            return;
        }
        self.delay.add_at_tap(self.tap_l, dv);
        let f = self.tap_r_frac;
        self.delay.add_at_tap(self.tap_r_int, -(1.0 - f) * dv);
        if f > 0.0 {
            self.delay.add_at_tap(self.tap_r_int + 1, -f * dv);
        }
    }

    fn clear(&mut self) {
        self.delay.clear();
        self.disp.clear();
        self.loss.clear();
        self.damper.clear();
        self.prev_dv_r = 0.0;
    }

    fn flush_denormals(&mut self) {
        self.delay.flush_denormals();
        self.disp.flush_denormals();
        self.loss.flush_denormals();
        self.damper.flush_denormals();
        self.prev_dv_r = flush_denormal(self.prev_dv_r);
    }
}

/// Alias-free longitudinal phantom partial generator for bass/low-tenor strings (`MIDI <= 44`).
///
/// Passes vertical bridge velocity through [`BandlimitedSquarer`] (`0.22 * fs` 4th-order
/// Butterworth LPF -> square -> strictly alias-free by Nyquist theorem), removes DC / low
/// difference tones with a 2nd-order HPF at `4 * f1`, and drives 3 damped longitudinal
/// wire resonators (`f_{L,m} = m * c_L / (2*L)`, `Q_L = 15`).
#[derive(Clone, Debug)]
struct LongitudinalPhantom {
    squarer: BandlimitedSquarer,
    hpf: Biquad,
    modes_re: [f64; 3],
    modes_im: [f64; 3],
    rot_re: [f64; 3],
    rot_im: [f64; 3],
    g_in: [f64; 3],
    mode_gain: [f64; 3],
    active_modes: usize,
    scale: f64,
}

impl LongitudinalPhantom {
    fn new(sample_rate: f64, spec: &KeyScaleSpec) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let dt = 1.0 / fs;
        let f_l1 = spec.longitudinal_speed / (2.0 * spec.length_m);
        let hpf_fc = (4.0 * spec.f1_hz).clamp(90.0, 0.30 * fs);

        let mut rot_re = [0.0; 3];
        let mut rot_im = [0.0; 3];
        let mut g_in = [0.0; 3];
        let mut mode_gain = [0.0; 3];
        let mut active_modes = 0usize;

        for m in 1..=3 {
            let fm = (m as f64) * f_l1;
            if fm >= 0.43 * fs {
                break;
            }
            // Q_L = 15 => sigma = pi * fm / 15
            let sigma = (PI * fm) / 15.0;
            let r = (-sigma * dt).exp().min(1.0 - 1e-9);
            let wdt = TAU * fm * dt;
            rot_re[active_modes] = r * wdt.cos();
            rot_im[active_modes] = r * wdt.sin();
            g_in[active_modes] = 1.0 - r;
            mode_gain[active_modes] = 1.0 / (m as f64);
            active_modes += 1;
        }

        // Physical quadratic tension-modulation scaling (audible on forte bass strikes,
        // vanishing quadratically at pianissimo).
        let bass_fade = ((f64::from(LAST_PHANTOM_NOTE) + 1.0 - f64::from(spec.midi)) / 24.0)
            .clamp(0.15, 1.0);
        let scale = 6.5 * spec.z0 * bass_fade;

        Self {
            squarer: BandlimitedSquarer::new(fs),
            hpf: Biquad::highpass_butterworth(fs, hpf_fc),
            modes_re: [0.0; 3],
            modes_im: [0.0; 3],
            rot_re,
            rot_im,
            g_in,
            mode_gain,
            active_modes,
            scale,
        }
    }

    #[inline]
    fn process(&mut self, v_bridge_v: f64) -> f64 {
        if self.active_modes == 0 {
            return 0.0;
        }
        let sq = self.squarer.process(v_bridge_v);
        let drive = self.hpf.process(sq);
        let mut out = 0.0;
        for m in 0..self.active_modes {
            let nr =
                self.rot_re[m] * self.modes_re[m] - self.rot_im[m] * self.modes_im[m] + self.g_in[m] * drive;
            let ni = self.rot_re[m] * self.modes_im[m] + self.rot_im[m] * self.modes_re[m];
            self.modes_re[m] = nr;
            self.modes_im[m] = ni;
            out += self.mode_gain[m] * nr;
        }
        out * self.scale
    }

    fn clear(&mut self) {
        self.squarer.clear();
        self.hpf.clear();
        self.modes_re = [0.0; 3];
        self.modes_im = [0.0; 3];
    }

    fn flush_denormals(&mut self) {
        self.squarer.flush_denormals();
        self.hpf.flush_denormals();
        for m in 0..3 {
            self.modes_re[m] = flush_denormal(self.modes_re[m]);
            self.modes_im[m] = flush_denormal(self.modes_im[m]);
        }
    }
}

/// Fit a strictly passive, sample-rate-invariant 2-stage loop loss filter (`PassiveLoss`) to
/// `sigma(f) = b1 + b2*f + b3*f^2` by matching the **exact discrete-time magnitude**
/// `|H_shelf(e^{jw}) * H_lp1(e^{jw})|` at four fixed physical Hz anchor frequencies independent of `fs`.
///
/// Using fixed physical Hz anchors, relative decay-rate weighting, a log-spaced `a_h` sweep with
/// exact closed-form 2-point shelf solutions, and decoupled log-space coordinate refinement matches
/// the true discrete-time attenuation curve to `< 0.5%` across `44.1 / 48 / 96 / 192 kHz` while
/// guaranteeing `|H_loss(e^{jw})| <= g_dc < 1` unconditionally.
fn fit_sr_invariant_loss(sample_rate: f64, f1: f64, b1: f64, b2: f64, b3: f64) -> PassiveLoss {
    let fs = clamp_sample_rate(sample_rate);
    let f1_clamped = f1.clamp(15.0, 0.40 * fs);
    let g_dc = (-b1 / f1_clamped).exp().clamp(1e-6, 1.0 - 1e-12);

    // Four fixed physical Hz anchors (identical across 44.1 / 48 / 96 / 192 kHz).
    let f0 = f1_clamped.min(4_800.0);
    let mut f3 = (14.0 * f0).min(11_500.0);
    if f3 <= f0 * 1.4 {
        f3 = (f0 * 1.8).min(0.42 * fs);
    }
    let f1a = (2.2 * f0).min(7_500.0).min(0.90 * f3);
    let f2a = (5.5 * f0).min(9_500.0).min(0.95 * f3);

    let freqs = [f0, f1a, f2a, f3];
    let mut tan2 = [0.0_f64; 4];
    let mut sin2 = [0.0_f64; 4];
    let mut target_ln = [0.0_f64; 4];
    let mut weights = [0.0_f64; 4];
    let base_ln = b1 / f1_clamped;
    let rel_boost = [4.0, 2.0, 1.5, 1.0];
    for i in 0..4 {
        let w = TAU * freqs[i] / fs;
        tan2[i] = (0.5 * w).tan().powi(2);
        sin2[i] = (0.5 * w).sin().powi(2);
        target_ln[i] = -(b2 * freqs[i] + b3 * freqs[i] * freqs[i]) / f1_clamped;
        let denom = target_ln[i].abs() + base_ln;
        weights[i] = rel_boost[i] / (denom * denom).max(1e-18);
    }

    let eval_cost = |g_m: f64, k: f64, a_h: f64| -> f64 {
        let k2 = k * k;
        let gm2 = g_m * g_m;
        let one_m_a = 1.0 - a_h;
        let one_m_a2 = one_m_a * one_m_a;
        let mut err = 0.0;
        for i in 0..4 {
            let shelf_mag2 = (k2 + gm2 * tan2[i]) / (k2 + tan2[i]);
            let lp_mag2 = one_m_a2 / (one_m_a2 + 4.0 * a_h * sin2[i]);
            let pred_ln = 0.5 * (shelf_mag2 * lp_mag2).max(1e-30).ln();
            let diff = pred_ln - target_ln[i];
            err += weights[i] * diff * diff;
        }
        err
    };

    const GM_MIN: f64 = 0.05;
    const GM_MAX: f64 = 1.0;
    const K_MIN: f64 = 1e-4;
    const K_MAX: f64 = 50.0;
    const AH_MAX: f64 = 0.85;

    let mut best_gm = 1.0;
    let mut best_k = 1.0;
    let mut best_ah = 0.0;
    let mut best_cost = eval_cost(best_gm, best_k, best_ah);

    // Stage 1: log-spaced a_h sweep covering [0, 1e-5 .. 0.85] with closed-form 2-point shelf fits
    let pairs = [(0usize, 1usize), (0, 2), (0, 3), (1, 3), (2, 3)];
    for step in 0..=48 {
        let a_h = if step == 0 {
            0.0
        } else {
            1e-5 * (AH_MAX / 1e-5).powf(((step - 1) as f64) / 47.0)
        };
        let one_m_a = 1.0 - a_h;
        let one_m_a2 = one_m_a * one_m_a;

        let c0 = eval_cost(1.0, 1.0, a_h);
        if c0 < best_cost {
            best_cost = c0;
            best_gm = 1.0;
            best_k = 1.0;
            best_ah = a_h;
        }

        for &(i1, i2) in &pairs {
            let lp1 = one_m_a2 / (one_m_a2 + 4.0 * a_h * sin2[i1]);
            let lp2 = one_m_a2 / (one_m_a2 + 4.0 * a_h * sin2[i2]);
            let y1 = ((2.0 * target_ln[i1]).exp() / lp1).clamp(1e-6, 1.0);
            let y2 = ((2.0 * target_ln[i2]).exp() / lp2).clamp(1e-6, 1.0);
            if y1 < 1.0 - 1e-11 && y2 < y1 {
                let u1 = tan2[i1];
                let u2 = tan2[i2];
                let alpha = u2 * (1.0 - y1);
                let beta = u1 * (1.0 - y2);
                let denom = alpha - beta;
                if denom.abs() > 1e-18 {
                    let gm2 = (alpha * y2 - beta * y1) / denom;
                    let g_m = gm2.max(0.0).sqrt().clamp(GM_MIN, GM_MAX);
                    let gm2_c = g_m * g_m;
                    let k2 = if y1 > gm2_c + 1e-14 {
                        u1 * (y1 - gm2_c) / (1.0 - y1)
                    } else {
                        u2 * (y2 - gm2_c).max(1e-14) / (1.0 - y2).max(1e-14)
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

    // Stage 2: decoupled log-space coordinate search over (ln(1 - g_m), ln(k), ln(a_h))
    // so tiny shelf drops (1 - g_m ~= 1e-3) and small a_h refine with exact relative precision.
    let ln_drop_min = 1e-9_f64.ln();
    let ln_drop_max = (1.0 - GM_MIN).ln();
    let ln_k_min = K_MIN.ln();
    let ln_k_max = K_MAX.ln();
    let ln_ah_min = 1e-9_f64.ln();
    let ln_ah_max = AH_MAX.ln();

    let mut ln_drop = (1.0 - best_gm).clamp(1e-9, 1.0 - GM_MIN).ln();
    let mut ln_k = best_k.clamp(K_MIN, K_MAX).ln();
    let mut ln_ah = best_ah.clamp(1e-9, AH_MAX).ln();
    let mut s_d = 0.8;
    let mut s_k = 0.8;
    let mut s_a = 0.8;

    for _ in 0..48 {
        let mut imp = false;
        for &d in &[-1.0, 1.0] {
            let cand = (ln_drop + d * s_d).clamp(ln_drop_min, ln_drop_max);
            let c = eval_cost(1.0 - cand.exp(), ln_k.exp(), ln_ah.exp());
            if c < best_cost {
                best_cost = c;
                ln_drop = cand;
                imp = true;
            }
        }
        if !imp {
            s_d *= 0.5;
        }

        let mut imp = false;
        for &d in &[-1.0, 1.0] {
            let cand = (ln_k + d * s_k).clamp(ln_k_min, ln_k_max);
            let c = eval_cost(1.0 - ln_drop.exp(), cand.exp(), ln_ah.exp());
            if c < best_cost {
                best_cost = c;
                ln_k = cand;
                imp = true;
            }
        }
        if !imp {
            s_k *= 0.5;
        }

        let mut imp = false;
        for &d in &[-1.0, 1.0] {
            let cand = (ln_ah + d * s_a).clamp(ln_ah_min, ln_ah_max);
            let c = eval_cost(1.0 - ln_drop.exp(), ln_k.exp(), cand.exp());
            if c < best_cost {
                best_cost = c;
                ln_ah = cand;
                imp = true;
            }
        }
        if !imp {
            s_a *= 0.5;
        }

        if s_d < 1e-6 && s_k < 1e-6 && s_a < 1e-6 {
            break;
        }
    }

    let final_gm = (1.0 - ln_drop.exp()).clamp(GM_MIN, GM_MAX);
    let final_ah = {
        let a = ln_ah.exp();
        if a > 1e-8 { a.min(AH_MAX) } else { 0.0 }
    };
    let fc_shelf = (ln_k.exp().atan() * fs / PI).clamp(1.0, 0.49 * fs);
    PassiveLoss::from_params(fs, g_dc, final_gm, fc_shelf, final_ah)
}

/// Complete single grand piano key: oversampled Stulov hammer, coupled 1/2/3-string
/// dual-polarization waveguide course, passive 2x2 WDF bridge, progressive damper,
/// and optional alias-free bass longitudinal phantom resonator.
#[derive(Clone, Debug)]
pub struct PianoKey {
    spec: KeyScaleSpec,
    hammer: PianoHammer,
    vert: Vec<StringLoop>,
    horz: Vec<StringLoop>,
    bridge: CoupledBridge2x2,
    phantom: Option<LongitudinalPhantom>,
    route: TapRoute,
    damper_d: f64,
    damper_alpha: f64,
    held: bool,
    sostenuto: bool,
    active: bool,
    env_peak: f64,
    env_decay: f64,
    strike_w: [f64; 3],
    z_eff: f64,
    /// Per-key random source for felt roughness, strike geometry and damper seating.
    rng: NoiseGen,
    /// Felt-roughness noise of the current strike: a seeded, time-indexed random function (same
    /// waveform at every sample rate), its grid phase and per-sample phase step.
    rough_seed: u64,
    rough_phase: f64,
    rough_step: f64,
    /// Relative felt-roughness modulation of the force driving the strings (current strike).
    felt_rough: f64,
    /// Strike-to-strike spread of the horizontal-polarization excitation of each unison.
    horz_jit: [f64; 3],
    /// Damper seating speed and depth of the pending/last release.
    seat_rate: f64,
    seat_depth: f64,
}

impl PianoKey {
    /// Construct a single piano key from its continuous physical `KeyScaleSpec`.
    /// `variation` decorrelates the key's random processes between individual instruments.
    pub fn new(sample_rate: f64, spec: KeyScaleSpec, preset_stiffness_scale: f64, variation: u64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let dt = 1.0 / fs;

        let loss_proto = fit_sr_invariant_loss(fs, spec.f1_hz, spec.loss_b1, spec.loss_b2, spec.loss_b3);
        let nz0 = (spec.num_strings as f64) * spec.z0;
        let r_m = 2.0 * spec.bridge_mass_v * fs;

        let max_disp_sections = if spec.midi <= 35 {
            10
        } else if spec.midi <= 71 {
            8
        } else if spec.midi <= 95 {
            4
        } else {
            2
        };

        // Design one bounded-pole dispersion cascade (rho <= 0.955) for the key, compensating
        // exact PassiveLoss and WDF bridge mass phase lag so partials 1..12 track stiff theory.
        // Cap the dispersion fit band at 15 kHz so 44.1 / 48 / 96 kHz share identical tracking.
        let disp_proto = DispersionCascade::design_with_phase(
            fs,
            spec.f1_hz,
            spec.b_inharm,
            max_disp_sections,
            (0.39 * fs).min(15_000.0),
            |w| loss_proto.phase_lag(w) + bridge_phase_lag_v(w, spec.bridge_r_v, r_m, nz0),
        );

        let thiran_order = if disp_proto.pure_delay() >= 6.8 {
            ThiranOrder::Order3
        } else {
            ThiranOrder::Order1
        };

        let damper_proto = DamperFilter::new(fs, spec.f1_hz, spec.u);

        let mut vert = Vec::with_capacity(spec.num_strings);
        let mut horz = Vec::with_capacity(spec.num_strings);
        for i in 0..spec.num_strings {
            // Center the vertical/horizontal polarization split around f1_hz
            let fv = spec.f1_hz
                * 2.0_f64.powf((spec.unison_cents[i] - 0.20 * spec.pol_cents) / 1200.0);
            let fh = spec.f1_hz
                * 2.0_f64.powf((spec.unison_cents[i] + 0.80 * spec.pol_cents) / 1200.0);
            vert.push(StringLoop::new(
                fs,
                fv,
                disp_proto.clone(),
                loss_proto.clone(),
                damper_proto,
                thiran_order,
                spec.bridge_r_v,
                r_m,
                nz0,
                spec.strike_beta,
            ));
            horz.push(StringLoop::new(
                fs,
                fh,
                disp_proto.clone(),
                loss_proto.clone(),
                damper_proto,
                thiran_order,
                spec.bridge_r_h,
                0.0,
                nz0,
                spec.strike_beta,
            ));
        }

        let bridge = CoupledBridge2x2::new(
            fs,
            spec.bridge_r_v,
            spec.bridge_r_h,
            spec.bridge_r_vh,
            spec.bridge_mass_v,
            nz0,
            nz0,
        );

        let phantom = if spec.midi <= LAST_PHANTOM_NOTE {
            Some(LongitudinalPhantom::new(fs, &spec))
        } else {
            None
        };

        let route = TapRoute::for_key(spec.midi);
        let hammer = PianoHammer::new(fs, &spec, preset_stiffness_scale);
        let damper_alpha = one_pole_coeff(dt, spec.damper_tau_s);
        let strike_w = spec.strike_weights;
        let z_eff = compute_z_eff(spec.z0, &strike_w[..spec.num_strings]);

        Self {
            spec,
            hammer,
            vert,
            horz,
            bridge,
            phantom,
            route,
            damper_d: if spec.has_damper { 1.0 } else { 0.0 },
            damper_alpha,
            held: false,
            sostenuto: false,
            active: false,
            env_peak: 0.0,
            env_decay: tau_alpha(dt, 0.080),
            strike_w,
            z_eff,
            rng: NoiseGen::new(
                (variation.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ ((spec.key_idx as u64 + 1) << 32))
                    .wrapping_mul(0xbf58_476d_1ce4_e5b9)
                    | 1,
            ),
            rough_seed: 1,
            rough_phase: 0.0,
            rough_step: ROUGHNESS_GRID_HZ / fs,
            felt_rough: 0.0,
            horz_jit: [1.0; 3],
            seat_rate: 1.0,
            seat_depth: 1.0,
        }
    }

    #[inline]
    pub fn spec(&self) -> &KeyScaleSpec {
        &self.spec
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.active
    }

    #[inline]
    pub fn is_held(&self) -> bool {
        self.held
    }

    #[inline]
    pub fn is_damper_lifted(&self, sustain_pedal: f64) -> bool {
        !self.spec.has_damper || self.held || self.sostenuto || sustain_pedal > 0.05
    }

    #[inline]
    pub fn damper_engagement(&self) -> f64 {
        self.damper_d
    }

    #[inline]
    pub fn env_peak(&self) -> f64 {
        self.env_peak
    }

    #[inline]
    pub fn set_sostenuto(&mut self, latched: bool) {
        self.sostenuto = latched;
    }

    /// Trigger a hammer strike on this key (zero allocations).
    /// Returns the physical hammer velocity in m/s.
    #[inline]
    pub fn note_on(&mut self, velocity: u8, soft: f64, brightness: f64) -> f64 {
        self.held = true;
        // Lift damper immediately at note-on so the hammer strikes an undamped string cleanly.
        self.damper_d = 0.0;
        self.active = true;

        let soft = soft.clamp(0.0, 1.0);
        let n = self.spec.num_strings;
        for i in 0..n {
            self.strike_w[i] = self.spec.strike_weights[i] * (1.0 - soft)
                + self.spec.una_corda_weights[i] * soft;
        }

        // No two strikes land alike: the hammer meets the unisons with slightly different
        // weights each time, so the beating pattern and attack colour differ per strike.
        let w_sum: f64 = self.strike_w[..n].iter().sum();
        let mut jit_sum = 0.0;
        for i in 0..n {
            self.strike_w[i] *= 1.0 + STRIKE_WEIGHT_SPREAD * self.rng.next_f64();
            jit_sum += self.strike_w[i];
            self.horz_jit[i] = 1.0 + HORZ_WEIGHT_SPREAD * self.rng.next_f64();
        }
        self.rough_seed = self.rng.next_u64();
        self.rough_phase = 0.0;
        let renorm = w_sum / jit_sum.max(1e-9);
        for w in &mut self.strike_w[..n] {
            *w *= renorm;
        }
        self.z_eff = compute_z_eff(self.spec.z0, &self.strike_w[..n]);

        // Sample current incoming string velocity at strike point for authentic re-strike coupling.
        let mut v_in = 0.0;
        for i in 0..n {
            v_in += self.strike_w[i] * self.vert[i].read_at_hammer();
        }
        self.env_peak = self.env_peak.max(1.0);
        let v_hammer = self.hammer.strike(velocity, soft, brightness, v_in);

        // Felt fibres make the contact force fluctuate; harder (faster) strikes compact the
        // felt, so the roughness grows with strike speed.
        let hard = (v_hammer / 2.2).powf(1.5).min(1.6);
        let u = self.spec.u;
        self.felt_rough = FELT_ROUGHNESS * hard * (1.0 - 0.6 * soft) * ((0.7 - u) / 0.7).max(0.0);
        v_hammer
    }

    /// Next sample of the zero-integral felt-roughness noise (unit-order RMS): the first
    /// difference of a seeded white grid, linearly interpolated at the sample time, so the
    /// total impulse delivered to the string barely changes from strike to strike.
    #[inline]
    fn next_roughness(&mut self) -> f64 {
        #[inline]
        fn grid(seed: u64, i: u64) -> f64 {
            let mut x = seed ^ i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            x ^= x >> 30;
            x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^= x >> 31;
            (x >> 11) as f64 * (2.0 / (1u64 << 53) as f64) - 1.0
        }
        let cell = self.rough_phase.floor();
        let frac = self.rough_phase - cell;
        let i = cell as u64;
        let (a, b, c) = (grid(self.rough_seed, i), grid(self.rough_seed, i + 1), grid(self.rough_seed, i + 2));
        self.rough_phase += self.rough_step;
        // Differences (b - a) and (c - b) at the cell ends; each has variance 2/3.
        ROUGHNESS_GAIN * ((1.0 - frac) * (b - a) + frac * (c - b))
    }

    /// Release this key. Returns approximate ringing RMS for damper-landing hush.
    #[inline]
    pub fn note_off(&mut self) -> f64 {
        if self.held {
            // Each damper lands with its own speed and seating depth.
            self.seat_rate = 1.0 + SEAT_RATE_SPREAD * self.rng.next_f64();
            self.seat_depth = 1.0 - SEAT_DEPTH_SPREAD * 0.5 * (1.0 + self.rng.next_f64());
        }
        self.held = false;
        self.env_peak
    }

    /// Fast damper-only update for idle keys (keeps sympathetic damper engagement synced).
    #[inline]
    pub fn update_damper_idle(&mut self, sustain_pedal: f64) {
        if !self.spec.has_damper {
            self.damper_d = 0.0;
            return;
        }
        let lift = if self.held || self.sostenuto {
            1.0
        } else {
            sustain_pedal.clamp(0.0, 1.0)
        };
        let one_m_lift = 1.0 - lift;
        let d_target = one_m_lift * one_m_lift * one_m_lift * self.seat_depth;
        let diff = d_target - self.damper_d;
        if diff.abs() > 1e-9 {
            self.damper_d += self.damper_alpha * self.seat_rate * diff;
        } else {
            self.damper_d = d_target;
        }
    }

    /// Advance one audio sample for this key, returning total bridge force (Newtons)
    /// and writing into the appropriate spatial bridge taps & duplex accumulator.
    #[inline]
    pub fn step_sample(
        &mut self,
        sustain_pedal: f64,
        bus: &mut BridgeBus,
        duplex_drive: &mut f64,
    ) -> f64 {
        // Always update damper target/slew cleanly for active keys.
        let lift = if !self.spec.has_damper || self.held || self.sostenuto {
            1.0
        } else {
            sustain_pedal.clamp(0.0, 1.0)
        };
        let one_m_lift = 1.0 - lift;
        let d_target = one_m_lift * one_m_lift * one_m_lift * self.seat_depth; // cubic half-pedalling feel
        self.damper_d += self.damper_alpha * self.seat_rate * (d_target - self.damper_d);

        if !self.active {
            return 0.0;
        }

        let n = self.spec.num_strings;
        let d = self.damper_d;

        // 1. Advance all string loops to the bridge termination
        let mut v_v_in = [0.0_f64; 3];
        let mut v_h_in = [0.0_f64; 3];
        for i in 0..n {
            v_v_in[i] = self.vert[i].read_to_bridge(d);
            v_h_in[i] = self.horz[i].read_to_bridge(d);
        }

        // 2. Strictly passive 2x2 WDF coupled bridge scattering
        let mut v_v_out = [0.0_f64; 3];
        let mut v_h_out = [0.0_f64; 3];
        let bo = self.bridge.scatter(
            self.spec.z0,
            &v_v_in[..n],
            &v_h_in[..n],
            0.0,
            0.0,
            &mut v_v_out[..n],
            &mut v_h_out[..n],
        );

        for i in 0..n {
            self.vert[i].push_from_bridge(v_v_out[i]);
            self.horz[i].push_from_bridge(v_h_out[i]);
        }

        // 3. Oversampled Stulov hereditary hammer contact (runs ONLY during strike + flush)
        if self.hammer.is_active() {
            let mut v_in_hammer = 0.0;
            for i in 0..n {
                v_in_hammer += self.strike_w[i] * self.vert[i].read_at_hammer();
            }
            let f_contact = self.hammer.step_audio_sample(v_in_hammer, self.z_eff);
            let rough = self.next_roughness();
            let f_1x = f_contact * (1.0 + self.felt_rough * rough).max(0.0);
            let inv_2z0 = 0.5 / self.spec.z0;
            for i in 0..n {
                let dv_v = self.strike_w[i] * f_1x * inv_2z0;
                // Physical hammer obliqueness excites horizontal polarization asymmetrically
                // across the curved felt crown (~30% of total strike impulse) so horizontal
                // aftersound leads vertical anti-phase without deep cancellation holes.
                let dv_h = 0.75 * self.spec.horz_weights[i] * self.horz_jit[i] * f_1x * inv_2z0;
                self.vert[i].inject_at_hammer(dv_v);
                self.horz[i].inject_at_hammer(dv_h);
            }
        } else {
            for i in 0..n {
                self.vert[i].prev_dv_r = 0.0;
                self.horz[i].prev_dv_r = 0.0;
            }
        }

        // 4. Alias-free longitudinal phantom partials (bass/low-tenor k <= 44)
        let f_phantom = if let Some(ph) = &mut self.phantom {
            ph.process(bo.v_v)
        } else {
            0.0
        };

        // 5. Total bridge force coupled into the spruce soundboard
        //    Vertical force drives plate bending directly (1.0); horizontal force rocks bridge (0.64).
        let f_total = sanitize(bo.f_board_v + 0.64 * bo.f_board_h + f_phantom);

        // Track envelope peak for idle voice sleep (sample-rate invariant)
        let amp = f_total.abs();
        if amp > self.env_peak {
            self.env_peak = amp;
        } else {
            self.env_peak *= self.env_decay;
        }

        // Distribute across the two nearest bridge spatial taps
        self.route.inject(bus, f_total);

        if self.spec.midi >= FIRST_DUPLEX_NOTE {
            *duplex_drive += f_total;
        }

        f_total
    }

    /// Periodic 64-sample housekeeping: flush denormals and put silent decayed keys to sleep.
    pub fn housekeeping_64(&mut self) {
        if !self.active {
            return;
        }
        if !self.hammer.is_active() && self.env_peak < 1e-10 {
            self.clear_audio_state();
            self.active = false;
            return;
        }
        for s in &mut self.vert {
            s.flush_denormals();
        }
        for s in &mut self.horz {
            s.flush_denormals();
        }
        self.bridge.flush_denormals();
        self.hammer.flush_denormals();
        if let Some(ph) = &mut self.phantom {
            ph.flush_denormals();
        }
        self.env_peak = flush_denormal(self.env_peak);
    }

    /// Clear delay lines and filter states while keeping held/sostenuto flags intact.
    fn clear_audio_state(&mut self) {
        for s in &mut self.vert {
            s.clear();
        }
        for s in &mut self.horz {
            s.clear();
        }
        self.bridge.clear();
        self.hammer.clear();
        if let Some(ph) = &mut self.phantom {
            ph.clear();
        }
        self.env_peak = 0.0;
    }

    /// Full reset of audio state and key latches.
    pub fn clear(&mut self) {
        self.clear_audio_state();
        self.held = false;
        self.sostenuto = false;
        self.active = false;
        self.damper_d = if self.spec.has_damper { 1.0 } else { 0.0 };
    }
}

#[inline]
fn compute_z_eff(z0: f64, weights: &[f64]) -> f64 {
    let mut sum_w2 = 0.0;
    for &w in weights {
        sum_w2 += w * w;
    }
    z0 / sum_w2.max(1e-6)
}

/// Single lightweight sympathetic string waveguide (1 polarization, Thiran(1),
/// 2-section dispersion, passive loss, and progressive damper).
#[derive(Clone, Debug)]
struct SympatheticString {
    delay: FracDelay,
    disp: DispersionCascade,
    loss: PassiveLoss,
    damper: DamperFilter,
    /// Physical bridge admittance drive factor `c_in / R_v(k)`.
    in_gain: f64,
    /// Output bridge force factor `2 * Z_0(k)`.
    out_gain: f64,
    route: TapRoute,
    /// Precomputed regional proximity weights across the 8 bridge taps.
    reg_weights: [f64; NUM_BRIDGE_TAPS],
    /// Self-cancellation weight matching key's own tap projection.
    self_weight: f64,
    active: bool,
    env_peak: f64,
    env_decay: f64,
}

impl SympatheticString {
    fn new(sample_rate: f64, spec: &KeyScaleSpec) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        // Slightly faster decay than the main horizontal aftersound so sympathetic halo blooms
        // richly for 1–4 s and decays cleanly once dampers drop.
        let b1 = 0.36 + 0.35 * spec.u + 0.50 * spec.u * spec.u;
        let b2 = 3.5e-4 + 4.0e-4 * spec.u;
        let b3 = 2.5e-8 + 1.2e-7 * spec.u;
        let loss = fit_sr_invariant_loss(fs, spec.f1_hz, b1, b2, b3);
        let disp = DispersionCascade::design_with_phase(
            fs,
            spec.f1_hz,
            spec.b_inharm,
            2,
            (0.35 * fs).min(12_000.0),
            |w| loss.phase_lag(w),
        );

        let omega = TAU * spec.f1_hz / fs;
        let phi_extra = disp.phase_lag(omega) + loss.phase_lag(omega);
        let d_req = ((TAU - phi_extra) / omega).max(2.0);
        let max_d = (d_req.ceil() as usize) + 6;
        let mut delay = FracDelay::new(max_d, ThiranOrder::Order1);
        delay.set_delay_exact(d_req, omega);

        let damper = DamperFilter::new(fs, spec.f1_hz, spec.u);
        let route = TapRoute::for_key(spec.midi);
        let pos_k = spec.u * ((NUM_BRIDGE_TAPS - 1) as f64);

        let mut reg_weights = [0.0_f64; NUM_BRIDGE_TAPS];
        for (t, slot) in reg_weights.iter_mut().enumerate() {
            let dist = ((t as f64) - pos_k).abs();
            *slot = 0.25 + 0.75 * (-dist / 2.5).exp();
        }
        let self_weight =
            (1.0 - route.frac) * reg_weights[route.tap0] + route.frac * reg_weights[route.tap1];

        // Physical bridge admittance coupling (cancels 1 / (1 - g) ~ f1 / sigma automatically
        // across all 88 keys for uniform resonant sympathetic selectivity!).
        let sym_in_scale = 0.50;
        let in_gain = sym_in_scale / spec.bridge_r_v.max(1.0);
        let out_gain = 2.0 * spec.z0;

        Self {
            delay,
            disp,
            loss,
            damper,
            in_gain,
            out_gain,
            route,
            reg_weights,
            self_weight,
            active: false,
            env_peak: 0.0,
            env_decay: tau_alpha(1.0 / fs, 0.080),
        }
    }

    #[inline]
    fn step(
        &mut self,
        damper_d: f64,
        damper_open: bool,
        main_taps: &[f64; NUM_BRIDGE_TAPS],
        own_main_force: f64,
        out_bus: &mut BridgeBus,
    ) {
        if !damper_open && !self.active {
            return;
        }

        let mut drive = 0.0;
        if damper_open {
            for t in 0..NUM_BRIDGE_TAPS {
                drive += self.reg_weights[t] * main_taps[t];
            }
            // Exclude this key's own struck main bridge force so sympathetic strings respond
            // strictly to other strings' harmonic partials (genuine inter-string resonance).
            drive -= self.self_weight * own_main_force;
            if drive.abs() > 1e-12 {
                self.active = true;
            }
        }

        if !self.active {
            return;
        }

        let d0 = self.delay.read_thiran_before_push();
        let d1 = self.disp.process(d0);
        let d2 = self.loss.process(d1);
        let d3 = self.damper.process(d2, damper_d);
        let v_next = d3 + self.in_gain * drive;
        self.delay.push(v_next);

        let f_sym = sanitize(self.out_gain * d3);
        let amp = f_sym.abs();
        if amp > self.env_peak {
            self.env_peak = amp;
        } else {
            self.env_peak *= self.env_decay;
        }

        self.route.inject(out_bus, f_sym);
    }

    fn housekeeping_64(&mut self, damper_open: bool) {
        if !self.active {
            return;
        }
        if !damper_open && self.env_peak < 1e-11 {
            self.clear();
            return;
        }
        self.delay.flush_denormals();
        self.disp.flush_denormals();
        self.loss.flush_denormals();
        self.damper.flush_denormals();
        self.env_peak = flush_denormal(self.env_peak);
    }

    fn clear(&mut self) {
        self.delay.clear();
        self.disp.clear();
        self.loss.clear();
        self.damper.clear();
        self.active = false;
        self.env_peak = 0.0;
    }
}

/// Strictly passive 88-key feedforward sympathetic resonance bank.
///
/// Driven one-way by the main bridge force bus (`main_taps`) and summed directly into the
/// soundboard taps (`board_taps`) — zero inter-key feedback loop -> unconditionally stable.
#[derive(Clone, Debug)]
pub struct SympatheticBank {
    strings: Vec<SympatheticString>,
}

impl SympatheticBank {
    /// Pre-allocate all 88 sympathetic string waveguides once at instrument construction.
    pub fn new(sample_rate: f64, specs: &[KeyScaleSpec; PIANO_NUM_KEYS]) -> Self {
        let strings = specs
            .iter()
            .map(|spec| SympatheticString::new(sample_rate, spec))
            .collect();
        Self { strings }
    }

    /// Process one audio sample across all open/ringing sympathetic strings.
    #[inline]
    pub fn process(
        &mut self,
        keys: &[PianoKey],
        sustain_pedal: f64,
        main_taps: &[f64; NUM_BRIDGE_TAPS],
        main_forces: &[f64; PIANO_NUM_KEYS],
        board_bus: &mut BridgeBus,
    ) {
        // Quick skip if main bus is completely silent AND no sympathetic strings are active.
        let mut bus_nonzero = false;
        for &x in main_taps {
            if x != 0.0 {
                bus_nonzero = true;
                break;
            }
        }

        for (idx, sym) in self.strings.iter_mut().enumerate() {
            let key = &keys[idx];
            let open = key.is_damper_lifted(sustain_pedal);
            if !sym.active && (!open || !bus_nonzero) {
                continue;
            }
            sym.step(
                key.damper_engagement(),
                open,
                main_taps,
                main_forces[idx],
                board_bus,
            );
        }
    }

    /// Periodic 64-sample denormal flush & idle sleep.
    pub fn housekeeping_64(&mut self, keys: &[PianoKey], sustain_pedal: f64) {
        for (idx, sym) in self.strings.iter_mut().enumerate() {
            let open = keys[idx].is_damper_lifted(sustain_pedal);
            sym.housekeeping_64(open);
        }
    }

    /// True if any sympathetic waveguide still holds audible energy.
    pub fn any_active(&self) -> bool {
        self.strings.iter().any(|s| s.active && s.env_peak > 1e-10)
    }

    /// Clear all sympathetic string states.
    pub fn clear(&mut self) {
        for s in &mut self.strings {
            s.clear();
        }
    }
}
