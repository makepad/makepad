//! Oversampled Stulov hereditary nonlinear felt hammer with raised-cosine
//! finite crown width.
//!
//! Uses [`makepad_phys_dsp::StulovHammer`] and [`makepad_phys_dsp::CrownKernel`]
//! so hammer-string contact runs at ~176–192 kHz (`4x` at `44.1/48 kHz`, `2x` at
//! `96 kHz`, `1x` at `192 kHz`), preserving exact DC momentum conservation,
//! sample-rate-invariant spatial crown rolloff, minimal feedback latency (`< 8 us`
//! so `44.1 / 48 / 96 kHz` agraffe reflections align identically), and alias-free
//! $C^2$-smooth Stulov contact pulses.

use makepad_phys_dsp::{
    flush_denormal, one_pole_coeff, oversample_factor, CrownKernel, StulovHammer,
    StulovHammerParams,
};

use super::scale::{velocity_to_hammer_speed, KeyScaleSpec};

/// Reference mezzo-forte striking velocity (m/s) used to size instantaneous felt stiffness `F_0`.
const V_MF_REF: f64 = 2.2;

/// Number of 1x audio samples to keep flushing the crown FIR after hammer separation.
const FLUSH_AUDIO_SAMPLES: u16 = 12;

/// Bite filter time constants to keep running after separation so its zero-impulse tail completes.
const BITE_TAIL_TAUS: f64 = 6.0;

/// Strike speed (m/s) at which felt hardening and impact bite reach their reference strength.
const V_FF_REF: f64 = 4.5;

/// Peak impact-bite gain at `V_FF_REF`: the broadband share of the contact force above the
/// corner is raised by `1 + BITE_FF` (zero-impulse high-shelf, so momentum is unchanged).
const BITE_FF: f64 = 0.6;

/// Treble loudness compensation of the shelf: at full treble the whole force is scaled by
/// `1 / (1 + BITE_NORM * gain_ff)`, `gain_ff` being the shelf gain of a reference fortissimo
/// strike, so the shelf trades overall level for edge instead of adding to the force peak
/// (short treble pulses sit almost entirely above the corner). The scale is the same at every
/// velocity, which keeps the dynamic span.
const BITE_NORM: f64 = 0.3;

/// Upper edge (Hz) of the impact-bite shelf.
const BITE_CAP_HZ: f64 = 6000.0;

/// Per-key oversampled Stulov felt hammer coupled to the key's unison string course.
#[derive(Clone, Debug)]
pub struct PianoHammer {
    base_params: StulovHammerParams,
    hammer: StulovHammer,
    os_factor: usize,
    dt_sub: f64,
    crown: CrownKernel,
    /// Fixed 32-slot oversampled force history for temporal crown convolution (zero alloc).
    crown_ring: [f64; 32],
    crown_pos: usize,
    flush_remaining: u16,
    last_strike_speed: f64,
    /// Zero-impulse high-shelf boost of the contact force (impact bite) for the current strike.
    bite_gain: f64,
    bite_alpha: f64,
    bite_taper: f64,
    /// Velocity curve of the shelf gain: `floor + (1 - floor) * (v / V_FF_REF)^exponent`.
    bite_curve: (f64, f64),
    bite_lp: f64,
    /// Upper edge of the shelf (a fixed 6 kHz low-pass on the boost): the metallic edge stays
    /// inside the band every sample rate models alike.
    bite_cap_alpha: f64,
    bite_cap_lp: f64,
    /// Force scale compensating the shelf's added peak (treble keys only).
    bite_norm: f64,
    flush_len: u16,
}

impl PianoHammer {
    /// Construct an idle hammer sized analytically from `spec` and global preset felt trim.
    pub fn new(sample_rate: f64, spec: &KeyScaleSpec, preset_stiffness_scale: f64) -> Self {
        let mut params = StulovHammerParams::from_contact_time(
            spec.hammer_mass_kg,
            spec.hammer_p,
            spec.hammer_eps,
            spec.hammer_tau0_s,
            V_MF_REF,
            spec.hammer_tau_c_s,
        );
        params.stiffness *= preset_stiffness_scale.clamp(0.25, 4.0);

        let os_factor = oversample_factor(sample_rate, 192_000.0);
        let os_rate = sample_rate * (os_factor as f64);
        let dt_sub = 1.0 / os_rate;

        // Space-time wave duality: spatial raised-cosine crown width w_crown on a string with
        // wave speed c corresponds to temporal duration tau_crown = w_crown / c.
        let crown_os_samples = (spec.crown_width_m / spec.wave_speed) * os_rate;
        let crown = CrownKernel::new(crown_os_samples);

        // Bite corner above the low partials so only the broadband impact edge is emphasised.
        // Short treble strings have few partials under the pulse: lower the corner onto the second
        // partial so the metallic edge reaches them, with a stronger shelf.
        let treble = ((spec.u - 0.45) / 0.25).clamp(0.0, 1.0);
        let treble = treble * treble * (3.0 - 2.0 * treble);
        let bite_fc = ((3.5 - 2.0 * treble) * spec.f1_hz)
            .clamp(1800.0 - 700.0 * treble, 5000.0)
            .min(0.2 * sample_rate);
        let bite_alpha = one_pole_coeff(1.0 / sample_rate, 1.0 / (std::f64::consts::TAU * bite_fc));

        let bite_taper = (1.0 - 0.35 * spec.u * spec.u) * (1.0 + 1.9 * treble);

        Self {
            base_params: params,
            hammer: StulovHammer::new(params),
            os_factor,
            dt_sub,
            crown,
            crown_ring: [0.0; 32],
            crown_pos: 0,
            flush_remaining: 0,
            last_strike_speed: 0.0,
            bite_gain: 0.0,
            bite_alpha,
            // Treble strings already radiate their upper partials directly; taper the shelf.
            bite_taper,
            bite_curve: (0.1 + 0.4 * treble, 3.0 - 2.4 * treble),
            bite_lp: 0.0,
            bite_cap_alpha: one_pole_coeff(1.0 / sample_rate, 1.0 / (std::f64::consts::TAU * BITE_CAP_HZ)),
            bite_cap_lp: 0.0,
            bite_norm: 1.0 / (1.0 + BITE_NORM * treble * BITE_FF * bite_taper),
            flush_len: FLUSH_AUDIO_SAMPLES + (BITE_TAIL_TAUS / bite_alpha).ceil().min(4000.0) as u16,
        }
    }

    /// Initiate a new hammer strike with MIDI velocity `1..=127`, una corda position `soft in [0, 1]`,
    /// and brightness voicing trim `brightness in [0, 1]` (`0.5` = neutral).
    ///
    /// Returns the physical hammer striking velocity in m/s (for keybed thump timing).
    #[inline]
    pub fn strike(&mut self, velocity: u8, soft: f64, brightness: f64, _current_v_in: f64) -> f64 {
        let v_strike = velocity_to_hammer_speed(velocity);
        // Una corda shifts the hammer onto the softer, less compacted outer felt; brightness trims
        // stiffness smoothly.
        let soft = soft.clamp(0.0, 1.0);
        let una_scale = 1.0 - 0.50 * soft;
        let bright_scale = 0.65 + 0.80 * brightness.clamp(0.0, 1.0);
        // Felt compacts under fast strikes (hard, short contact) and stays supple under slow ones.
        let harden = (v_strike / V_MF_REF).powf(0.55);
        let mut params = self.base_params;
        params.stiffness *= una_scale * bright_scale * harden;
        // Fast strikes also drive the felt against the wire core: sharper broadband impact edge.
        // The softer felt region of una corda removes most of it.
        let (floor, exponent) = self.bite_curve;
        let hardness =
            (floor + (1.0 - floor) * (v_strike / V_FF_REF).powf(exponent).min(1.6)) * self.bite_taper;
        self.bite_gain = BITE_FF * hardness * (1.0 - 0.85 * soft) * (0.5 + brightness.clamp(0.0, 1.0));
        self.bite_lp = 0.0;
        self.bite_cap_lp = 0.0;
        self.hammer = StulovHammer::new(params);
        self.hammer.strike(v_strike);
        self.flush_remaining = self.flush_len;
        self.last_strike_speed = v_strike;
        v_strike
    }

    /// True while the hammer is in contact, rebounding, or flushing its crown FIR tail.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.hammer.is_active() || self.flush_remaining > 0
    }

    /// Last physical strike velocity in m/s.
    #[inline]
    pub fn last_strike_speed(&self) -> f64 {
        self.last_strike_speed
    }

    /// Advance one 1x audio sample (`os_factor` internal Stulov substeps), returning the
    /// momentum-conserving, crown-convolved contact force `F_1x[n]` in Newtons.
    #[inline]
    pub fn step_audio_sample(&mut self, v_in_curr: f64, z_eff: f64) -> f64 {
        if !self.is_active() {
            return 0.0;
        }

        let m = self.os_factor;
        let inv_m = 1.0 / (m as f64);
        let mut f_sum = 0.0;

        for _s in 0..m {
            let f_raw = if self.hammer.is_active() {
                self.hammer.step(self.dt_sub, v_in_curr, z_eff)
            } else {
                0.0
            };
            f_sum += self.convolve_crown(f_raw);
        }

        if self.hammer.is_active() {
            self.flush_remaining = self.flush_len;
        } else if self.flush_remaining > 0 {
            self.flush_remaining -= 1;
            if self.flush_remaining == 0 {
                self.crown_ring.fill(0.0);
            }
        }

        let f = f_sum * inv_m;
        self.bite_lp += self.bite_alpha * (f - self.bite_lp);
        self.bite_cap_lp += self.bite_cap_alpha * ((f - self.bite_lp) - self.bite_cap_lp);
        (f + self.bite_gain * self.bite_cap_lp) * self.bite_norm
    }

    #[inline]
    fn convolve_crown(&mut self, f_raw: f64) -> f64 {
        self.crown_ring[self.crown_pos] = f_raw;
        let weights = self.crown.weights();
        let mut acc = 0.0;
        for (j, &w) in weights.iter().enumerate() {
            let idx = self.crown_pos.wrapping_sub(j) & 31;
            acc += w * self.crown_ring[idx];
        }
        self.crown_pos = (self.crown_pos + 1) & 31;
        acc
    }

    /// Reset all hammer state to idle.
    pub fn clear(&mut self) {
        self.hammer.clear();
        self.crown_ring.fill(0.0);
        self.crown_pos = 0;
        self.flush_remaining = 0;
        self.bite_lp = 0.0;
        self.bite_cap_lp = 0.0;
    }

    /// Flush subnormal filter states.
    #[inline]
    pub fn flush_denormals(&mut self) {
        for x in &mut self.crown_ring {
            *x = flush_denormal(*x);
        }
        self.bite_lp = flush_denormal(self.bite_lp);
        self.bite_cap_lp = flush_denormal(self.bite_cap_lp);
    }
}
