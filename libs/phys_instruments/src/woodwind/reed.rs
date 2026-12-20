//! Physical-modeling single- and double-reed woodwinds: Clarinet, Saxophone,
//! Oboe, and Bassoon.
//!
//! # Credit & Attribution
//! Part of the physical-modeling acoustic instrument collection inspired by
//! **Jyrki Alakuijala**'s `pajupilli` simulated-instrument work, implemented in
//! clean-room Rust (`MIT OR Apache-2.0`) from standard woodwind acoustics:
//! Scavone, Fletcher & Rossing, Chaigne & Kergomard, Välimäki & Karjalainen,
//! and Julius O. Smith III.
//!
//! # Physics Summary
//! - **Lip-Damped Dynamic 2nd-Order Reed (`2x` oversampled at 44.1/48 kHz):**
//!   Unconditionally stable trapezoidal integration of the inward-striking reed
//!   damped by the player's lower lip (`Q_r ~ 0.9`) with smooth quadratic
//!   mouthpiece-lay collision (`+k_lay * max(0, -y)^2`) and softplus aperture.
//! - **Exact Zero-Delay Bernoulli Flow Coupling:** Uses
//!   `makepad_phys_dsp::solve_bernoulli_flow` coupled directly to either a
//!   cylindrical waveguide (Clarinet — odd-harmonic chalumeau bore) or a
//!   strictly passive maximally flat 2nd-order Butterworth conical spherical-wave
//!   highpass (`Biquad::highpass_butterworth` — full even+odd harmonic series
//!   for Saxophone, Oboe, and Bassoon with phase-inverting DC venting and
//!   unconditional sub-`f0` suppression).
//! - **Exact Phase Compensation:** Accounts analytically for reed compliance
//!   plus 1-step discrete coupling phase, conical flare phase lead, viscothermal
//!   wall loss, and bell reflection phase so every note across the compass plays
//!   within ±2 cents and stays invariant across 44.1 / 48 / 96 kHz.
//! - **Double-Reed Formants:** Oboe (`1100 Hz Q=3.5`, `2750 Hz Q=4.5`) and
//!   Bassoon (`480 Hz Q=3.0`, `1150 Hz Q=3.5`) shape radiated tone via passive
//!   nasal-formant biquad resonators.

use std::f64::consts::{FRAC_1_SQRT_2, PI, TAU};

use makepad_phys_dsp::{
    clamp_sample_rate, flush_denormal, one_pole_coeff, oversample_factor, sanitize, sanitize_f32,
    soft_clip_c1, solve_bernoulli_flow, Biquad, DcBlocker, FracDelay, HalfBandDecimator2x,
    HalfBandDecimator4x, MicArrayPreset, NoiseGen, OnePoleLp, PassiveLoss, PassiveShelf1,
    RbjBandpass, RoomFdn, RoomFdnConfig, SlowDrift, StereoMicSource, ThiranOrder,
};

use crate::woodwind::{
    cdiv, cmul, select_voice_slot, solve_limit_cycle_phase, ToneShaper, QuadLfo,
};
use crate::{midi_to_hz, velocity_norm, PhysControl, PhysInstrument};

const NUM_VOICES: usize = 4;

/// A radiation peak `(centre Hz, Q, gain dB)` that moves with register: `lo`
/// below `mid_note`, `hi` above it, blended over about `width` semitones.
#[derive(Clone, Copy, Debug)]
struct RegisterPeak {
    lo: (f64, f64, f64),
    hi: (f64, f64, f64),
    mid_note: f64,
    width: f64,
}

impl RegisterPeak {
    fn at(&self, note: f64) -> (f64, f64, f64) {
        let t = 0.5 + 0.5 * ((note - self.mid_note) / self.width).tanh();
        (
            self.lo.0 + (self.hi.0 - self.lo.0) * t,
            self.lo.1 + (self.hi.1 - self.lo.1) * t,
            self.lo.2 + (self.hi.2 - self.lo.2) * t,
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct ReedParams {
    min_hz: f64,
    conical: bool,
    /// Conical horn flare cutoff ratio `f_h / f_0` (`0.0` for cylindrical Clarinet).
    flare_ratio: f64,
    reed_freq_hz: f64,
    reed_q: f64,
    lay_stiffness: f64,
    /// Weight blending threshold limit-cycle reed phase with small-signal reed phase
    /// for exact harmonic-balance pitch lock across the entire compass.
    phase_lin_blend: f64,
    zeta_lo: f64,
    zeta_hi: f64,
    gamma_lo: f64,
    gamma_hi: f64,
    bell_gain: f64,
    bell_cutoff_hz: f64,
    wall_b1: f64,
    wall_b2: f64,
    wall_b3: f64,
    formant1: Option<(f64, f64, f64)>,
    formant2: Option<(f64, f64, f64)>,
    rad_shelf_fc_hz: f64,
    rad_shelf_pp_gain: f64,
    noise_gain: f64,
    output_gain: f64,
    mic_pos: [f64; 3],
    /// Register-dependent radiation peak (chalumeau/clarion, upper-mid projection).
    register: RegisterPeak,
    /// Radiation waveshaper drive at the softest and at full breath, and its asymmetry.
    shape_lo: f64,
    shape_hi: f64,
    shape_bias: f64,
    /// Reed buzz at a tongued attack: extra shaper drive, reed-noise multiple and settle time.
    attack_drive: f64,
    attack_noise: f64,
    attack_tau: f64,
    /// Breath-pressure overshoot at a tongued attack (faster oscillation build-up).
    attack_boost: f64,
    /// Reed-noise growth with breath pressure.
    noise_dyn: f64,
    /// Brightness change per semitone of embouchure pitch bend.
    bend_bright: f64,
    /// Strength of the tongue's pressure kick and the periods it lasts at least
    /// (slow low registers need a longer kick to start speaking).
    tongue_gain: f64,
    kick_periods: f64,
    release_tau: f64,
    /// The player: slow blowing-pressure drift and lip-tension drift (relative spreads; the lip
    /// moves the brightness, not the reed), the pitch they carry along (cents per unit spread),
    /// reed-channel turbulence on the flow aperture, and extra drift at high pitch.
    breath_sigma: f64,
    lip_sigma: f64,
    breath_cents: f64,
    lip_cents: f64,
    grain: f64,
    high_life: f64,
    /// Player vibrato that starts after a delay: depth (cents), rate (Hz), delay (s).
    vib_cents: f64,
    vib_hz: f64,
    vib_delay: f64,
    /// Longest random delay between the tongue and the air starting (ms).
    onset_ms: f64,
    /// Unsettled reed at the attack: pressure ripple (relative) and pitch flutter (cents),
    /// both dying away over `attack_tau`.
    settle: f64,
    settle_cents: f64,
    /// Relative movement of the upper formant with breath pressure and lip drift.
    nasal_move: f64,
    /// Extra reed and breath noise on low notes (multiple of the noise at `f0 = 120 Hz`).
    low_texture: f64,
    /// Radiated-treble roll-off corner as a multiple of `f0` (`0.0`: none) and its floor (Hz).
    treble_k: f64,
    treble_min_hz: f64,
    /// How much the lower formant grows with breath (`0.0` fixed): the throat opens as it is blown harder.
    body_dyn: f64,
}

impl ReedParams {
    const fn clarinet() -> Self {
        Self {
            min_hz: 110.0, // Supports down to D3 (146.8 Hz) + pitch bend
            conical: false,
            flare_ratio: 0.0,
            reed_freq_hz: 3200.0,
            reed_q: 0.90,
            lay_stiffness: 14.0,
            phase_lin_blend: 0.390,
            zeta_lo: 0.44,
            zeta_hi: 0.56,
            gamma_lo: 0.42,
            gamma_hi: 0.80,
            bell_gain: 0.964,
            bell_cutoff_hz: 1750.0,
            wall_b1: 1.3,
            wall_b2: 2.2e-3,
            wall_b3: 2.0e-7,
            formant1: None,
            formant2: None,
            rad_shelf_fc_hz: 1200.0,
            rad_shelf_pp_gain: 0.40,
            noise_gain: 0.004,
            output_gain: 1.20,
            mic_pos: [0.22, 1.65, 0.08],
            register: RegisterPeak { lo: (520.0, 1.2, 3.0), hi: (2300.0, 1.5, 5.0), mid_note: 68.0, width: 2.5 },
            shape_lo: 1.0,
            shape_hi: 2.5,
            shape_bias: 0.0,
            attack_drive: 0.8,
            attack_noise: 3.0,
            attack_tau: 0.030,
            attack_boost: 0.10,
            noise_dyn: 3.0,
            bend_bright: 0.05,
            tongue_gain: 1.0,
            kick_periods: 0.0,
            release_tau: 0.060,
            breath_sigma: 0.018, lip_sigma: 0.08, breath_cents: 0.2, lip_cents: 0.15, grain: 0.008, high_life: 0.4,
            vib_cents: 0.0, vib_hz: 5.0, vib_delay: 0.5, onset_ms: 6.0, settle: 0.03, settle_cents: 1.5,
            nasal_move: 0.0, low_texture: 0.8,
            treble_k: 0.0, treble_min_hz: 0.0, body_dyn: 0.0,
        }
    }

    const fn saxophone() -> Self {
        Self {
            min_hz: 100.0, // Supports down to C3 (130.8 Hz) + pitch bend
            conical: true,
            flare_ratio: 0.43,
            reed_freq_hz: 2900.0,
            reed_q: 0.90,
            lay_stiffness: 12.0,
            phase_lin_blend: 0.292,
            zeta_lo: 0.50,
            zeta_hi: 0.58,
            gamma_lo: 0.62,
            gamma_hi: 0.76,
            bell_gain: 0.976,
            bell_cutoff_hz: 2100.0,
            wall_b1: 0.55,
            wall_b2: 1.5e-3,
            wall_b3: 2.0e-7,
            formant1: Some((950.0, 1.0, 5.5)),
            formant2: Some((1350.0, 1.4, 5.0)),
            rad_shelf_fc_hz: 420.0,
            rad_shelf_pp_gain: 0.35,
            noise_gain: 0.0018,
            output_gain: 0.58,
            mic_pos: [0.42, 1.75, 0.05],
            register: RegisterPeak { lo: (1500.0, 0.9, 9.0), hi: (2100.0, 0.9, 9.0), mid_note: 66.0, width: 8.0 },
            shape_lo: 3.5,
            shape_hi: 6.5,
            shape_bias: 0.42,
            attack_drive: 0.8,
            attack_noise: 4.0,
            attack_tau: 0.040,
            attack_boost: 0.12,
            noise_dyn: 4.0,
            bend_bright: 0.22,
            tongue_gain: 1.0,
            kick_periods: 0.0,
            release_tau: 0.065,
            breath_sigma: 0.03, lip_sigma: 0.12, breath_cents: 0.6, lip_cents: 0.4, grain: 0.03, high_life: 0.0,
            vib_cents: 4.0, vib_hz: 5.0, vib_delay: 0.5, onset_ms: 8.0, settle: 0.05, settle_cents: 4.0,
            nasal_move: 0.05, low_texture: 0.5,
            treble_k: 0.0, treble_min_hz: 0.0, body_dyn: 1.0,
        }
    }

    const fn oboe() -> Self {
        Self {
            min_hz: 180.0, // Supports down to Bb3 (233.1 Hz) + pitch bend
            conical: true,
            flare_ratio: 0.43,
            reed_freq_hz: 3800.0,
            reed_q: 0.94,
            lay_stiffness: 14.0,
            phase_lin_blend: 0.306,
            zeta_lo: 0.50,
            zeta_hi: 0.58,
            gamma_lo: 0.62,
            gamma_hi: 0.76,
            bell_gain: 0.976,
            bell_cutoff_hz: 2450.0,
            wall_b1: 0.65,
            wall_b2: 1.6e-3,
            wall_b3: 2.0e-7,
            formant1: Some((1100.0, 3.5, 5.5)),
            formant2: Some((2600.0, 2.5, 7.0)),
            rad_shelf_fc_hz: 380.0,
            rad_shelf_pp_gain: 0.35,
            noise_gain: 0.0010,
            output_gain: 0.396,
            mic_pos: [-0.18, 1.70, 0.10],
            register: RegisterPeak { lo: (1800.0, 0.8, 8.0), hi: (2800.0, 0.8, 8.0), mid_note: 76.0, width: 6.0 },
            shape_lo: 4.0,
            shape_hi: 9.0,
            shape_bias: 0.6,
            attack_drive: 2.2,
            attack_noise: 10.0,
            attack_tau: 0.050,
            attack_boost: 0.15,
            noise_dyn: 3.0,
            bend_bright: 0.08,
            tongue_gain: 1.0,
            kick_periods: 0.0,
            release_tau: 0.070,
            breath_sigma: 0.025, lip_sigma: 0.12, breath_cents: 0.2, lip_cents: 0.15, grain: 0.035, high_life: 0.0,
            vib_cents: 5.0, vib_hz: 5.6, vib_delay: 0.45, onset_ms: 8.0, settle: 0.09, settle_cents: 7.0,
            nasal_move: 0.10, low_texture: 0.0,
            treble_k: 4.5, treble_min_hz: 4000.0, body_dyn: 0.0,
        }
    }

    const fn bassoon() -> Self {
        Self {
            min_hz: 44.0, // Supports down to Bb1 (58.27 Hz) + pitch bend
            conical: true,
            flare_ratio: 0.43,
            reed_freq_hz: 2200.0,
            reed_q: 0.92,
            lay_stiffness: 12.0,
            phase_lin_blend: 0.335,
            zeta_lo: 0.50,
            zeta_hi: 0.58,
            gamma_lo: 0.64,
            gamma_hi: 0.76,
            bell_gain: 0.978,
            bell_cutoff_hz: 1150.0,
            wall_b1: 0.40,
            wall_b2: 1.4e-3,
            wall_b3: 2.2e-7,
            formant1: Some((480.0, 3.0, 5.5)),
            formant2: Some((1150.0, 3.5, 4.5)),
            rad_shelf_fc_hz: 80.0,
            rad_shelf_pp_gain: 0.20,
            noise_gain: 0.0006,
            output_gain: 1.67,
            mic_pos: [0.32, 1.95, 0.0],
            register: RegisterPeak { lo: (650.0, 1.2, 8.0), hi: (1000.0, 1.2, 8.0), mid_note: 50.0, width: 10.0 },
            shape_lo: 2.0,
            shape_hi: 5.0,
            shape_bias: 0.2,
            attack_drive: 0.5,
            attack_noise: 2.0,
            attack_tau: 0.050,
            attack_boost: 0.35,
            noise_dyn: 2.0,
            bend_bright: 0.05,
            tongue_gain: 1.8,
            kick_periods: 1.8,
            release_tau: 0.085,
            breath_sigma: 0.025, lip_sigma: 0.12, breath_cents: 0.1, lip_cents: 0.1, grain: 0.02, high_life: 0.0,
            vib_cents: 2.5, vib_hz: 4.8, vib_delay: 0.6, onset_ms: 5.0, settle: 0.0, settle_cents: 0.5,
            nasal_move: 0.06, low_texture: 0.0,
            treble_k: 0.0, treble_min_hz: 0.0, body_dyn: 0.0,
        }
    }
}

#[derive(Clone, Debug)]
struct ReedVoice {
    sample_rate: f64,
    os: usize,
    fs_int: f64,
    params: ReedParams,

    // Internal oversampled bore & reed state
    bore_fwd: FracDelay,
    bore_bwd: FracDelay,
    cone_hp: Biquad,
    wall_loss: PassiveLoss,
    bell_lp: OnePoleLp,
    noise_bp: RbjBandpass,
    rad_shelf: PassiveShelf1,
    formant1: Option<Biquad>,
    formant2: Option<Biquad>,
    formant3: Biquad,
    treble: Biquad,
    shaper: ToneShaper,
    out_dc: DcBlocker,
    dec2: HalfBandDecimator2x,
    dec4: HalfBandDecimator4x,
    rng: NoiseGen,

    // Dynamic 2nd-order reed state (dimensionless opening y, velocity v, accel a)
    reed_y: f64,
    reed_v: f64,
    reed_a: f64,
    omega_r: f64,
    damp_r: f64,

    // Musical voice state
    active: bool,
    held: bool,
    releasing: bool,
    note: u8,
    age: u64,
    base_hz: f64,
    vel_norm: f64,

    // Envelopes & smoothers
    breath_env: f64,
    tongue_impulse: f64,
    attack_env: f64,
    jitter: f64,
    legato: bool,
    delay_fwd: f64,
    delay_bwd: f64,
    last_tuned_hz: f64,
    last_tuned_gamma: f64,
    last_shelf_nyq: f64,
    env_rms: f64,
    tick: u32,

    // The player: drifts, vibrato, attack character (all per-voice, reseeded per tongued note)
    breath_drift: SlowDrift,
    lip_drift: SlowDrift,
    attack_drift: SlowDrift,
    vib_drift: SlowDrift,
    breath_mod: f64,
    lip_mod: f64,
    pitch_drift: f64,
    settle_wobble: f64,
    settle_env: f64,
    vib_phase: f64,
    since_onset: u64,
    onset_left: u32,
    kick_pending: f64,
    attack_pending: f64,
    noise_mul: f64,
    grain_state: f64,
    grain_coeff: f64,
    grain_norm: f64,
    grain_amt: f64,
    ctl_count: u32,
    control_stride: u32,
}

/// Player-control update rate (drifts, vibrato, formant movement), the same at every sample rate.
const CONTROL_HZ: f64 = 1500.0;

impl ReedVoice {
    fn new(sample_rate: f64, params: ReedParams, seed: u64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let os = oversample_factor(fs, 96_000.0);
        let fs_int = fs * (os as f64);

        let round_trip_mult = if params.conical { 1.15 } else { 0.62 };
        let max_half = ((fs_int / params.min_hz) * 0.5 * round_trip_mult).ceil() as usize + 16;

        let omega_r = TAU * params.reed_freq_hz;
        let damp_r = omega_r / params.reed_q;

        let formant1 = params
            .formant1
            .map(|(fc, q, db)| Biquad::peaking(fs, fc, q, db));
        let formant2 = params
            .formant2
            .map(|(fc, q, db)| Biquad::peaking(fs, fc, q, db));

        // Reed-channel turbulence: noise limited to a few hundred hertz.
        let grain_coeff = 1.0 - (-TAU * 650.0 / fs_int).exp();
        let control_stride = ((fs / CONTROL_HZ).round() as u32).max(1);

        let mut v = Self {
            sample_rate: fs,
            os,
            fs_int,
            params,
            bore_fwd: FracDelay::new(max_half, ThiranOrder::Order1),
            bore_bwd: FracDelay::new(max_half, ThiranOrder::Order1),
            cone_hp: Biquad::highpass_butterworth(fs_int, 80.0),
            wall_loss: PassiveLoss::fit(fs_int, 220.0, params.wall_b1, params.wall_b2, params.wall_b3),
            bell_lp: OnePoleLp::new(fs_int, params.bell_cutoff_hz),
            noise_bp: RbjBandpass::new(fs_int, 2600.0, 1.2),
            rad_shelf: PassiveShelf1::new(fs, 1.0, 0.7, params.rad_shelf_fc_hz),
            formant1,
            formant2,
            formant3: Biquad::bypass(),
            treble: Biquad::bypass(),
            shaper: ToneShaper::new(fs_int, 0.06),
            out_dc: DcBlocker::new(fs, 20.0),
            dec2: HalfBandDecimator2x::new(),
            dec4: HalfBandDecimator4x::new(),
            rng: NoiseGen::new(seed),
            reed_y: 1.0,
            reed_v: 0.0,
            reed_a: 0.0,
            omega_r,
            damp_r,
            active: false,
            held: false,
            releasing: false,
            note: 60,
            age: 0,
            base_hz: 261.625_565,
            vel_norm: 0.7,
            breath_env: 0.0,
            tongue_impulse: 0.0,
            attack_env: 0.0,
            jitter: 0.0,
            legato: false,
            delay_fwd: 60.0,
            delay_bwd: 60.0,
            last_tuned_hz: 0.0,
            last_tuned_gamma: 0.0,
            last_shelf_nyq: 0.7,
            env_rms: 0.0,
            tick: 0,
            breath_drift: SlowDrift::new(seed ^ 0xb7ea_7001, fs / control_stride as f64, 0.2, 6.0),
            lip_drift: SlowDrift::new(seed ^ 0x11b0_7002, fs / control_stride as f64, 0.3, 4.0),
            attack_drift: SlowDrift::new(seed ^ 0xa77a_7003, fs / control_stride as f64, 6.0, 60.0),
            vib_drift: SlowDrift::new(seed ^ 0x71b0_7004, fs / control_stride as f64, 0.1, 1.5),
            breath_mod: 1.0,
            lip_mod: 1.0,
            pitch_drift: 1.0,
            settle_wobble: 0.0,
            settle_env: 0.0,
            vib_phase: 0.0,
            since_onset: 0,
            onset_left: 0,
            kick_pending: 0.0,
            attack_pending: 0.0,
            noise_mul: 1.0,
            grain_state: 0.0,
            grain_coeff: grain_coeff,
            grain_norm: ((2.0 - grain_coeff) / grain_coeff * 3.0).sqrt(),
            grain_amt: 0.0,
            ctl_count: 0,
            control_stride,
        };
        v.update_tuning(261.625_565, 0.62);
        v
    }

    fn note_on(&mut self, note: u8, velocity: u8, age: u64, pitch_mult: f64, legato: bool) {
        let was_active = self.active && self.note == note && !self.releasing;
        self.active = true;
        self.held = true;
        self.releasing = false;
        self.note = note;
        self.age = age;
        self.base_hz = midi_to_hz(note).clamp(self.params.min_hz, 0.25 * self.sample_rate);
        self.vel_norm = velocity_norm(velocity).clamp(0.05, 1.0);

        if !was_active {
            self.clear_state();
            self.breath_env = 0.0;
        }
        // A fresh breath-and-tongue attack gets the full pressure kick and reed
        // buzz; a slurred note joins the airstream with only a trace of either.
        // Every attack is its own: tongue strength, reed buzz, and the moment the
        // air arrives after the tongue leaves all vary from note to note.
        self.jitter = self.rng.next_f64();
        self.legato = legato;
        let tongued = if legato { 0.2 } else { 1.0 };
        let kick = if self.params.conical {
            0.12 + 0.08 * self.vel_norm
        } else {
            0.20 + 0.12 * self.vel_norm
        };
        let (tongue_var, buzz_var, delay_var) =
            (self.rng.next_f64(), self.rng.next_f64(), 0.5 + 0.5 * self.rng.next_f64());
        self.kick_pending = kick
            * self.params.tongue_gain
            * tongued
            * (1.0 + 0.12 * self.jitter)
            * (1.0 + 0.12 * tongue_var);
        self.attack_pending = tongued * (0.7 + 0.3 * self.vel_norm);
        self.noise_mul = 1.0 + 0.4 * buzz_var;
        self.onset_left = if legato {
            0
        } else {
            (self.params.onset_ms * 1e-3 * delay_var * self.sample_rate) as u32
        };
        self.tongue_impulse = 0.0;
        self.attack_env = 0.0;
        if self.onset_left == 0 {
            self.tongue_impulse = self.kick_pending;
            self.attack_env = self.attack_pending;
            self.settle_env = tongued;
        } else {
            self.settle_env = 0.0;
        }
        if !legato {
            let seed = self.rng.next_u64();
            self.breath_drift.reseed(seed);
            self.lip_drift.reseed(seed.rotate_left(17) ^ 0x9e37_79b9);
            self.attack_drift.reseed(seed.rotate_left(31) ^ 0x7f4a_7c15);
            self.vib_drift.reseed(seed.rotate_left(47) ^ 0x1234_5678_9abc);
            self.vib_phase = std::f64::consts::TAU * (0.5 + 0.5 * self.rng.next_f64());
            self.since_onset = 0;
        }
        if !was_active {
            let (fc, q, db) = self.params.register.at(f64::from(note));
            self.formant3.set_peaking(self.sample_rate, fc, q, db);
            if self.params.treble_k > 0.0 {
                let corner = (self.params.treble_k * self.base_hz).max(self.params.treble_min_hz);
                self.treble.set_lowpass(self.sample_rate, corner, FRAC_1_SQRT_2);
            }
        }
        self.reed_v = -0.03 * self.omega_r;
        self.env_rms = self.env_rms.max(1e-3);

        let f0 = (self.base_hz * pitch_mult).clamp(self.params.min_hz, 0.28 * self.sample_rate);
        self.wall_loss = PassiveLoss::fit(
            self.fs_int,
            f0,
            self.params.wall_b1,
            self.params.wall_b2,
            self.params.wall_b3,
        );
        self.last_tuned_hz = 0.0;
        let gamma_nom = self.params.gamma_lo + (self.params.gamma_hi - self.params.gamma_lo) * self.vel_norm;
        self.update_tuning(f0, gamma_nom);
    }

    fn release(&mut self) {
        self.held = false;
        self.releasing = true;
    }

    fn clear_state(&mut self) {
        self.bore_fwd.clear();
        self.bore_bwd.clear();
        self.cone_hp.clear();
        self.wall_loss.clear();
        self.bell_lp.clear();
        self.noise_bp.clear();
        self.rad_shelf.clear();
        if let Some(f) = &mut self.formant1 {
            f.clear();
        }
        if let Some(f) = &mut self.formant2 {
            f.clear();
        }
        self.formant3.clear();
        self.treble.clear();
        self.shaper.clear();
        self.out_dc.clear();
        self.dec2.clear();
        self.dec4.clear();
        self.reed_y = 1.0;
        self.reed_v = 0.0;
        self.reed_a = 0.0;
    }

    fn update_tuning(&mut self, f0: f64, gamma_nom: f64) {
        let f0 = f0.clamp(self.params.min_hz, 0.28 * self.sample_rate);
        let omega0 = TAU * f0 / self.fs_int;

        let fr = self.params.reed_freq_hz.max(3.4 * f0).min(0.24 * self.fs_int);
        self.omega_r = TAU * fr;
        self.damp_r = self.omega_r / self.params.reed_q;

        let mut cone_hp_mag = 1.0;
        let mut cone_hp_lead = 0.0;
        if self.params.conical {
            let fc = (f0 * self.params.flare_ratio).clamp(5.0, 0.20 * self.fs_int);
            self.cone_hp.set_highpass(self.fs_int, fc, FRAC_1_SQRT_2);
            let (cr, ci) = self.cone_hp.response(omega0);
            cone_hp_mag = cr.hypot(ci);
            cone_hp_lead = ci.atan2(cr);
        }

        let m_loss = self.wall_loss.magnitude(omega0);
        let m_bell = self.params.bell_gain * self.bell_lp.magnitude(omega0);
        let m_round = (m_loss * m_bell * cone_hp_mag).clamp(0.25, 0.995);
        let phi_bell = self.wall_loss.phase_lag(omega0) + self.bell_lp.phase_delay(omega0) * omega0;

        // Exact discrete trapezoidal reed transfer function H_r(e^{jw0}) including the 1-sample
        // explicit reed-state coupling delay e^{-j*omega0}.
        let w_warp = 2.0 * self.fs_int * (0.5 * omega0).tan();
        let wr2 = self.omega_r * self.omega_r;
        let dr = wr2 - w_warp * w_warp;
        let di = self.damp_r * w_warp;
        let mag2 = (dr * dr + di * di).max(1e-18);
        let hr_raw = (wr2 * dr / mag2, -wr2 * di / mag2);
        let hr = cmul(hr_raw, (omega0.cos(), -omega0.sin()));

        let g_nom = gamma_nom.clamp(0.40, 0.88);
        let zeta_nom = 0.5 * (self.params.zeta_lo + self.params.zeta_hi);
        let g0 = zeta_nom * (1.0 - g_nom).max(0.04) / (2.0 * g_nom.sqrt());
        let phi_lc = solve_limit_cycle_phase(g0, -hr.0, -hr.1, m_round);
        let alpha_y = zeta_nom * g_nom.sqrt();
        let yr_ss = (g0 - alpha_y * hr.0, -alpha_y * hr.1);
        let r_ss = cdiv((1.0 - yr_ss.0, -yr_ss.1), (1.0 + yr_ss.0, yr_ss.1));
        let phi_lin = r_ss.1.atan2(r_ss.0);
        // Taper small-signal reed phase blend gently at the top of the compass as bell loss deepens.
        let w_lin = if self.params.conical {
            self.params.phase_lin_blend * (m_round / 0.93).min(1.0).powi(3).clamp(0.78, 1.0)
        } else {
            self.params.phase_lin_blend * (m_round / 0.86).clamp(0.78, 1.0)
        };
        let phi_exc = (1.0 - w_lin) * phi_lc + w_lin * phi_lin;

        let total_delay = if self.params.conical {
            // Benade regime-of-oscillation phase: on low notes where harmonics 2..N travel
            // cleanly below bell_cutoff, pulse timing weights harmonics (smaller HPF lead) with f0.
            let h2_wt = self.bell_lp.magnitude(2.0 * omega0).powi(2);
            let phi_cone_eff = (1.0 - 0.314 * h2_wt) * cone_hp_lead;
            (TAU + phi_cone_eff + phi_exc - phi_bell) / omega0
        } else {
            (PI + phi_exc - phi_bell) / omega0
        };
        let max_half = (self.bore_fwd.max_delay().saturating_sub(4)) as f64;
        let half = (0.5 * total_delay).clamp(2.0, max_half);
        self.delay_fwd = half;
        self.delay_bwd = half;
        self.last_tuned_hz = f0;
        self.last_tuned_gamma = gamma_nom;
    }

    #[inline]
    fn step_internal(
        &mut self,
        gamma: f64,
        zeta: f64,
        pm_scale: f64,
        noise_scale: f64,
        drive: f64,
    ) -> f64 {
        let dt = 1.0 / self.fs_int;
        let half_dt = 0.5 * dt;

        // 1. Read incoming bore waves (read-before-write => exact delay).
        let p_end_in = self.bore_fwd.read_lagrange_before_push(self.delay_fwd);
        let p_in_raw = self.bore_bwd.read_lagrange_before_push(self.delay_bwd);
        let p_in = self.wall_loss.process(p_in_raw);

        // 2. Bell reflection & Levine-Schwinger complementary open-bell radiation.
        let lp_end = self.params.bell_gain * self.bell_lp.process(p_end_in);
        let p_end_refl = if self.params.conical {
            // Maximally flat 2nd-order Butterworth conical highpass: |H(f0)| = 0.983 (eliminates
            // low-register 2*f0 overblowing), |H(f_sub)| = 0.48 (unconditionally blocks sub-f0
            // modes), phase = pi at DC, and +1 across the full even+odd harmonic series!
            self.cone_hp.process(lp_end)
        } else {
            // Cylindrical open-end inverting reflection: odd harmonics (2n-1)*f0!
            -lp_end
        };
        let y_bell_rad = p_end_in - lp_end;

        // 3. Softplus reed aperture y_plus >= 0 and exact zero-delay quadratic Bernoulli solve.
        const EPS_Y: f64 = 0.015;
        let y_plus = 0.5 * (self.reed_y + (self.reed_y * self.reed_y + EPS_Y * EPS_Y).sqrt());
        self.grain_state += self.grain_coeff * (self.rng.next_f64() - self.grain_state);
        let beta = (zeta * y_plus * (1.0 + self.grain_amt * self.grain_norm * self.grain_state)).max(0.0);

        let raw_n = self.rng.next_f64() * noise_scale;
        let reed_noise = self.params.noise_gain * gamma * self.noise_bp.process(raw_n);
        let p_mouth_eff = (gamma + reed_noise).max(0.0);

        let sol = solve_bernoulli_flow(p_in, p_mouth_eff, beta);

        // 4. Advance dynamic 2nd-order reed via unconditionally stable trapezoidal step
        //    with smooth quadratic mouthpiece-lay restoring force (+k_lay * max(0, -y)^2).
        let wr2 = self.omega_r * self.omega_r;
        let y_pred = self.reed_y + dt * self.reed_v;
        let (k_eff, lay_const) = if y_pred < 0.0 {
            let pen = -y_pred;
            let kl = self.params.lay_stiffness;
            (wr2 * (1.0 + 2.0 * kl * pen), -wr2 * kl * pen * pen)
        } else {
            (wr2, 0.0)
        };

        let drive_p = sol.pressure - p_mouth_eff + self.tongue_impulse;
        let rhs_force = wr2 * (1.0 + drive_p) + lay_const;

        let y_star = self.reed_y + half_dt * self.reed_v;
        let v_star = self.reed_v + half_dt * self.reed_a;
        let denom = 1.0 + half_dt * self.damp_r + (half_dt * half_dt) * k_eff;
        let v_new = (v_star + half_dt * (rhs_force - k_eff * y_star)) / denom;
        let y_new = (y_star + half_dt * v_new).clamp(-0.6, 2.5);
        let pen_new = (-y_new).max(0.0);
        let lay_force = self.params.lay_stiffness * pen_new * pen_new;
        let a_new = -self.damp_r * v_new - wr2 * (y_new - 1.0) + wr2 * (drive_p + lay_force);

        self.reed_y = y_new;
        self.reed_v = v_new;
        self.reed_a = a_new;

        // 5. Push outgoing waves into bore waveguide.
        self.bore_fwd.push(sol.p_out);
        self.bore_bwd.push(p_end_refl);

        let radiated = pm_scale * (y_bell_rad + 0.045 * sol.flow);
        self.shaper.process(radiated, drive, self.params.shape_bias)
    }

    #[inline]
    fn step(
        &mut self,
        pitch_mult: f64,
        mod_val: f64,
        mod_depth: f64,
        brightness: f64,
        breath_override: Option<f64>,
        soft: f64,
    ) -> f64 {
        if !self.active {
            return 0.0;
        }

        let dt = 1.0 / self.sample_rate;
        self.ctl_count += 1;
        if self.ctl_count >= self.control_stride {
            self.ctl_count = 0;
            self.player_tick();
        }
        let vib_pitch = 2.0_f64.powf((mod_val * mod_depth * 0.16) / 12.0) * self.pitch_drift;
        let f0 = (self.base_hz * pitch_mult * vib_pitch)
            .clamp(self.params.min_hz, 0.28 * self.sample_rate);

        let dyn_target = if self.releasing || self.onset_left > 0 {
            0.0
        } else if let Some(b) = breath_override {
            b.clamp(0.0, 1.0)
        } else {
            self.vel_norm * (1.0 - 0.14 * soft)
        };

        let atk_tau = if self.params.conical {
            0.018 - 0.003 * self.vel_norm
        } else {
            0.026 - 0.004 * self.vel_norm
        } * (1.0 + 0.12 * self.jitter)
            * if self.legato { 1.5 } else { 1.0 }
            * if self.params.conical { 0.55 + 0.45 * (f0 / 180.0).min(1.0) } else { 1.0 };
        let rel_tau = self.params.release_tau;
        let env_c = if dyn_target > self.breath_env {
            one_pole_coeff(dt, atk_tau)
        } else {
            one_pole_coeff(dt, rel_tau)
        };
        self.breath_env += env_c * (dyn_target - self.breath_env);
        if self.onset_left > 0 {
            self.onset_left -= 1;
            if self.onset_left == 0 {
                self.tongue_impulse = self.kick_pending;
                self.attack_env = self.attack_pending;
                self.settle_env = if self.legato { 0.2 } else { 1.0 };
            }
        } else {
            let base_tau: f64 = if self.params.conical { 0.004 } else { 0.007 };
            let imp_tau = base_tau.max(self.params.kick_periods / f0);
            self.tongue_impulse *= (-dt / imp_tau).exp();
            self.attack_env *= (-dt / self.params.attack_tau).exp();
            self.settle_env *= (-dt / self.params.attack_tau).exp();
        }
        self.since_onset += 1;

        let vib_breath = 1.0 + 0.06 * mod_depth * mod_val;
        let dyn_lvl = (self.breath_env * vib_breath * self.breath_mod).clamp(0.0, 1.15);

        let gate = (dyn_lvl / 0.04).clamp(0.0, 1.0);
        let gamma = if gate > 0.0 {
            gate * (self.params.gamma_lo
                + (self.params.gamma_hi - self.params.gamma_lo) * dyn_lvl.min(1.0))
                * (1.0 + self.params.attack_boost * self.attack_env)
                * (1.0 + self.settle_wobble * self.settle_env)
        } else {
            0.0
        };
        let bright = brightness.clamp(0.0, 1.0);
        let zeta = (self.params.zeta_lo
            + (self.params.zeta_hi - self.params.zeta_lo) * (0.65 * dyn_lvl.min(1.0) + 0.35 * bright))
            .clamp(0.25, 0.85);
        let pm_scale = (0.30 + 0.96 * dyn_lvl.powf(1.20)) * gate;

        let gamma_target = if self.releasing {
            self.last_tuned_gamma
        } else {
            // The tuning follows the blown pressure, so breath drift moves the tone, not the pitch.
            self.params.gamma_lo
                + (self.params.gamma_hi - self.params.gamma_lo) * (dyn_target * self.breath_mod).min(1.0)
        };
        if (f0 - self.last_tuned_hz).abs() > 1e-4 * f0
            || (gamma_target - self.last_tuned_gamma).abs() > 0.004
        {
            self.update_tuning(f0, gamma_target.max(self.params.gamma_lo));
        }

        let tilt = (0.85 * dyn_lvl.min(1.0) + 0.15 * bright).clamp(0.0, 1.0);
        let pp = self.params.rad_shelf_pp_gain.clamp(0.03, 0.95);
        let shelf_nyq = (pp * (1.0 / pp).powf(tilt)).clamp(0.03, 1.0);
        if (shelf_nyq - self.last_shelf_nyq).abs() > 2e-3 {
            self.rad_shelf
                .set_params(self.sample_rate, 1.0, shelf_nyq, self.params.rad_shelf_fc_hz);
            self.last_shelf_nyq = shelf_nyq;
        }

        let dyn_clamped = dyn_lvl.min(1.0);
        let sr_noise_scale = (self.fs_int / 48_000.0).sqrt()
            * (1.0 + self.params.noise_dyn * dyn_clamped * dyn_clamped
                + self.params.attack_noise * self.noise_mul * self.attack_env)
            * (1.0 + self.params.low_texture * (120.0 / f0 - 0.3).clamp(0.0, 1.0));
        self.grain_amt = self.params.grain * dyn_clamped * dyn_clamped;
        let drive = (self.params.shape_lo
            + (self.params.shape_hi - self.params.shape_lo) * dyn_clamped
            + self.params.attack_drive * self.attack_env)
            * (0.6 + 0.8 * bright)
            * self.lip_mod;
        let decimated = match self.os {
            1 => self.step_internal(gamma, zeta, pm_scale, sr_noise_scale, drive),
            2 => {
                let s0 = self.step_internal(gamma, zeta, pm_scale, sr_noise_scale, drive);
                let s1 = self.step_internal(gamma, zeta, pm_scale, sr_noise_scale, drive);
                self.dec2.decimate(s0, s1)
            }
            _ => {
                let s0 = self.step_internal(gamma, zeta, pm_scale, sr_noise_scale, drive);
                let s1 = self.step_internal(gamma, zeta, pm_scale, sr_noise_scale, drive);
                let s2 = self.step_internal(gamma, zeta, pm_scale, sr_noise_scale, drive);
                let s3 = self.step_internal(gamma, zeta, pm_scale, sr_noise_scale, drive);
                self.dec4.decimate([s0, s1, s2, s3])
            }
        };

        let mut y = self.rad_shelf.process(decimated);
        if let Some(f1) = &mut self.formant1 {
            y = f1.process(y);
        }
        if let Some(f2) = &mut self.formant2 {
            y = f2.process(y);
        }
        y = self.formant3.process(y);
        y = self.treble.process(y);
        y = self.out_dc.process(y) * self.params.output_gain;
        y = sanitize(y);

        let env_alpha = one_pole_coeff(dt, 0.030);
        self.env_rms += env_alpha * (y * y - self.env_rms);

        self.tick = self.tick.wrapping_add(1);
        if self.tick & 63 == 0 {
            self.flush_denormals();
            if self.releasing && self.breath_env < 1e-4 && self.env_rms < 1e-11 {
                self.active = false;
                self.releasing = false;
                self.clear_state();
            }
        }

        y
    }

    /// Advance the player: pressure and lip drift, the delayed vibrato, the unsettled-reed
    /// flutter of an attack, and the upper formant that follows breath and lip.
    fn player_tick(&mut self) {
        let p = self.params;
        let stride_s = f64::from(self.control_stride) / self.sample_rate;
        let high = 1.0 + p.high_life * (self.base_hz / 500.0).min(2.0);
        let (d_breath, d_lip) = (self.breath_drift.tick(), self.lip_drift.tick());
        let d_settle = self.attack_drift.tick();
        let d_vib = self.vib_drift.tick();
        // The player makes the note speak first, and only then lets breath and lip wander.
        let age = self.since_onset as f64 / self.sample_rate;
        let settled = (age / 0.12).min(1.0);
        self.breath_mod = (1.0 + settled * p.breath_sigma * high * d_breath).clamp(0.75, 1.25);
        self.lip_mod = (1.0 + settled * p.lip_sigma * high * d_lip).clamp(0.8, 1.2);
        self.settle_wobble = p.settle * d_settle;

        let ramp = ((age - p.vib_delay) / 0.7).clamp(0.0, 1.0);
        self.vib_phase += TAU * p.vib_hz * (1.0 + 0.12 * d_vib) * stride_s;
        if self.vib_phase > TAU {
            self.vib_phase -= TAU;
        }
        let vib = p.vib_cents * (1.0 + 0.3 * d_vib) * ramp * ramp * (3.0 - 2.0 * ramp) * self.vib_phase.sin();
        let cents = p.breath_cents * high * d_breath
            + p.lip_cents * high * d_lip
            + vib
            + p.settle_cents * self.settle_env * d_settle;
        self.pitch_drift = (cents / 1200.0).exp2();

        if let (Some(f1), Some((fc, q, db))) = (&mut self.formant1, p.formant1) {
            let open = 1.0 - 0.7 * p.body_dyn + 1.1 * p.body_dyn * self.breath_env.min(1.0);
            f1.set_peaking(self.sample_rate, fc, q, db * open);
        }
        if let (Some(f2), Some((fc, q, db))) = (&mut self.formant2, p.formant2) {
            let shift = p.nasal_move * (self.breath_env - 0.6) + 0.5 * p.nasal_move * d_lip;
            f2.set_peaking(self.sample_rate, fc * (1.0 + shift), q, db);
        }
    }

    fn flush_denormals(&mut self) {
        self.bore_fwd.flush_denormals();
        self.bore_bwd.flush_denormals();
        self.cone_hp.flush_denormals();
        self.wall_loss.flush_denormals();
        self.bell_lp.flush_denormals();
        self.noise_bp.flush_denormals();
        self.rad_shelf.flush_denormals();
        if let Some(f) = &mut self.formant1 {
            f.flush_denormals();
        }
        if let Some(f) = &mut self.formant2 {
            f.flush_denormals();
        }
        self.formant3.flush_denormals();
        self.treble.flush_denormals();
        self.shaper.flush_denormals();
        self.out_dc.flush_denormals();
        self.dec2.flush_denormals();
        self.dec4.flush_denormals();
        self.reed_v = flush_denormal(self.reed_v);
        self.reed_a = flush_denormal(self.reed_a);
        self.breath_env = flush_denormal(self.breath_env);
        self.tongue_impulse = flush_denormal(self.tongue_impulse);
        self.attack_env = flush_denormal(self.attack_env);
        self.env_rms = flush_denormal(self.env_rms);
    }
}

#[derive(Clone, Debug)]
struct ReedEngine {
    sample_rate: f64,
    bend_bright: f64,
    voices: [ReedVoice; NUM_VOICES],
    mic: StereoMicSource,
    room: RoomFdn,
    vib_lfo: QuadLfo,
    voice_counter: u64,

    volume_target: f64,
    volume_smooth: f64,
    mod_depth: f64,
    pitch_bend_target: f64,
    pitch_bend_smooth: f64,
    brightness_target: f64,
    brightness_smooth: f64,
    breath_override: Option<f64>,
    sustain_pedal: bool,
    soft_target: f64,
    out_energy: f64,
    tick: u32,
}

impl ReedEngine {
    /// `variation` `0` is the reference instrument; any other value gives this one its own
    /// radiation formants, output trim and player randomness (tuning is unchanged).
    fn new(sample_rate: f32, params: ReedParams, seed_base: u64, variation: u64) -> Self {
        let fs = clamp_sample_rate(f64::from(sample_rate));
        let mut params = params;
        let mut seed_base = seed_base;
        if variation != 0 {
            let mut rng = NoiseGen::new(variation ^ seed_base);
            let mut vary = |span: f64| 1.0 + span * rng.next_f64();
            let mut formant = |f: Option<(f64, f64, f64)>| {
                f.map(|(fc, q, db)| (fc * vary(0.015), q * vary(0.08), db + 0.7 * (vary(1.0) - 1.0)))
            };
            params.formant1 = formant(params.formant1);
            params.formant2 = formant(params.formant2);
            params.register.lo.0 *= vary(0.02);
            params.register.hi.0 *= vary(0.02);
            params.output_gain *= vary(0.09);
            seed_base ^= variation.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        let voices = std::array::from_fn(|i| {
            ReedVoice::new(fs, params, seed_base.wrapping_add((i as u64 + 1) * 0x517c_c1b7))
        });
        let mic = StereoMicSource::new(fs, MicArrayPreset::Ortf, false, params.mic_pos, 3.0);
        let room = RoomFdn::new(
            fs,
            RoomFdnConfig {
                room_size: 0.65,
                rt60_low: 0.55,
                rt60_high: 0.22,
                damp_fc: 3400.0,
                mod_depth_ms: 0.25,
                er_mix: 0.36,
                wet_mix: 0.08,
            },
        );
        Self {
            sample_rate: fs,
            bend_bright: params.bend_bright,
            voices,
            mic,
            room,
            vib_lfo: QuadLfo::new(fs, 5.1, 0.0),
            voice_counter: 0,
            volume_target: 1.0,
            volume_smooth: 1.0,
            mod_depth: 0.0,
            pitch_bend_target: 0.0,
            pitch_bend_smooth: 0.0,
            brightness_target: 0.5,
            brightness_smooth: 0.5,
            breath_override: None,
            sustain_pedal: false,
            soft_target: 0.0,
            out_energy: 0.0,
            tick: 0,
        }
    }

    fn set_room_mix(&mut self, wet_mix: f64) {
        self.room.set_mix(wet_mix);
    }

    fn note_on(&mut self, note: u8, velocity: u8) {
        if velocity == 0 {
            self.note_off(note);
            return;
        }
        let mut active = [false; NUM_VOICES];
        let mut releasing = [false; NUM_VOICES];
        let mut notes = [0u8; NUM_VOICES];
        let mut ages = [0u64; NUM_VOICES];
        for i in 0..NUM_VOICES {
            active[i] = self.voices[i].active;
            releasing[i] = self.voices[i].releasing;
            notes[i] = self.voices[i].note;
            ages[i] = self.voices[i].age;
        }
        let legato = self.voices.iter().any(|v| v.active && v.held && !v.releasing);
        let idx = select_voice_slot(&active, &releasing, &notes, &ages, note);
        self.voice_counter = self.voice_counter.wrapping_add(1);
        let pitch_mult = 2.0_f64.powf(self.pitch_bend_smooth / 12.0);
        self.voices[idx].note_on(note, velocity, self.voice_counter, pitch_mult, legato);
        self.out_energy = self.out_energy.max(1e-3);
    }

    fn note_off(&mut self, note: u8) {
        for v in &mut self.voices {
            if v.active && v.note == note {
                v.held = false;
                if !self.sustain_pedal {
                    v.release();
                }
            }
        }
    }

    fn control(&mut self, control: PhysControl, value: f32) {
        if !value.is_finite() {
            return;
        }
        let val = f64::from(value);
        match control {
            PhysControl::Volume => self.volume_target = val.clamp(0.0, 1.0),
            PhysControl::Modulation => self.mod_depth = val.clamp(0.0, 1.0),
            PhysControl::PitchBend => self.pitch_bend_target = val.clamp(-12.0, 12.0),
            PhysControl::Brightness => self.brightness_target = val.clamp(0.0, 1.0),
            PhysControl::Breath => self.breath_override = Some(val.clamp(0.0, 1.0)),
            PhysControl::Soft => self.soft_target = val.clamp(0.0, 1.0),
            PhysControl::Sustain => {
                let down = val >= 0.5;
                if self.sustain_pedal && !down {
                    for v in &mut self.voices {
                        if v.active && !v.held {
                            v.release();
                        }
                    }
                }
                self.sustain_pedal = down;
            }
            PhysControl::Stopped | PhysControl::Sostenuto => {}
        }
    }

    fn all_notes_off(&mut self) {
        self.sustain_pedal = false;
        self.breath_override = None;
        for v in &mut self.voices {
            if v.active {
                v.release();
            }
        }
    }

    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let n = out_l.len().min(out_r.len());
        let dt = 1.0 / self.sample_rate;
        let ctrl_c = one_pole_coeff(dt, 0.008);
        let energy_c = one_pole_coeff(dt, 0.040);

        for i in 0..n {
            self.volume_smooth += ctrl_c * (self.volume_target - self.volume_smooth);
            self.pitch_bend_smooth += ctrl_c * (self.pitch_bend_target - self.pitch_bend_smooth);
            self.brightness_smooth += ctrl_c * (self.brightness_target - self.brightness_smooth);

            let pitch_mult = 2.0_f64.powf(self.pitch_bend_smooth / 12.0);
            let vib = self.vib_lfo.next();
            // A lip that relaxes into a bend darkens the tone, one that tightens brightens it.
            let bright = (self.brightness_smooth + self.bend_bright * self.pitch_bend_smooth).clamp(0.0, 1.0);

            let mut mono = 0.0;
            for v in &mut self.voices {
                if v.active {
                    mono += v.step(
                        pitch_mult,
                        vib,
                        self.mod_depth,
                        bright,
                        self.breath_override,
                        self.soft_target,
                    );
                }
            }

            let (ml, mr) = self.mic.process(mono);
            let (rl, rr) = self.room.process(ml, mr);
            let l = soft_clip_c1(rl * self.volume_smooth, 0.891);
            let r = soft_clip_c1(rr * self.volume_smooth, 0.891);

            let pwr = 0.5 * (l * l + r * r);
            self.out_energy += energy_c * (pwr - self.out_energy);

            self.tick = self.tick.wrapping_add(1);
            if self.tick & 63 == 0 {
                self.out_energy = flush_denormal(self.out_energy);
            }

            out_l[i] = sanitize_f32(l as f32);
            out_r[i] = sanitize_f32(r as f32);
        }
    }

    fn is_active(&self) -> bool {
        self.voices.iter().any(|v| v.active) || self.out_energy > 1e-11
    }
}

/// Physical-modeling cylindrical-bore Clarinet (`D3..=G6`, odd-harmonic chalumeau resonance).
#[derive(Clone, Debug)]
pub struct Clarinet {
    engine: ReedEngine,
}

impl Clarinet {
    /// Construct a physical Clarinet at `sample_rate` Hz.
    pub fn new(sample_rate: f32) -> Self {
        Self::with_variation(sample_rate, 0)
    }

    /// An individual Clarinet: a non-zero `variation` gives it its own radiation colour, level
    /// trim and player randomness; tuning is unchanged and `0` is the reference instrument.
    pub fn with_variation(sample_rate: f32, variation: u64) -> Self {
        Self {
            engine: ReedEngine::new(sample_rate, ReedParams::clarinet(), 0x434c_4152_0001, variation),
        }
    }

    /// Adjust the shared stereo chamber room wet mix (`0.0..=1.0`).
    pub fn set_room_mix(&mut self, wet_mix: f64) {
        self.engine.set_room_mix(wet_mix);
    }
}

impl PhysInstrument for Clarinet {
    fn name(&self) -> &str {
        "clarinet"
    }

    fn sample_rate(&self) -> f32 {
        self.engine.sample_rate as f32
    }

    fn note_on(&mut self, note: u8, velocity: u8) {
        self.engine.note_on(note, velocity);
    }

    fn note_off(&mut self, note: u8) {
        self.engine.note_off(note);
    }

    fn control(&mut self, control: PhysControl, value: f32) {
        self.engine.control(control, value);
    }

    fn all_notes_off(&mut self) {
        self.engine.all_notes_off();
    }

    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        self.engine.render(out_l, out_r);
    }

    fn is_active(&self) -> bool {
        self.engine.is_active()
    }
}

/// Physical-modeling conical-bore Saxophone (`C3..=A5`, full harmonic series).
#[derive(Clone, Debug)]
pub struct Saxophone {
    engine: ReedEngine,
}

impl Saxophone {
    /// Construct a physical Saxophone at `sample_rate` Hz.
    pub fn new(sample_rate: f32) -> Self {
        Self::with_variation(sample_rate, 0)
    }

    /// An individual Saxophone: a non-zero `variation` gives it its own radiation colour, level
    /// trim and player randomness; tuning is unchanged and `0` is the reference instrument.
    pub fn with_variation(sample_rate: f32, variation: u64) -> Self {
        Self {
            engine: ReedEngine::new(sample_rate, ReedParams::saxophone(), 0x5341_584f_0002, variation),
        }
    }

    /// Adjust the shared stereo chamber room wet mix (`0.0..=1.0`).
    pub fn set_room_mix(&mut self, wet_mix: f64) {
        self.engine.set_room_mix(wet_mix);
    }
}

impl PhysInstrument for Saxophone {
    fn name(&self) -> &str {
        "saxophone"
    }

    fn sample_rate(&self) -> f32 {
        self.engine.sample_rate as f32
    }

    fn note_on(&mut self, note: u8, velocity: u8) {
        self.engine.note_on(note, velocity);
    }

    fn note_off(&mut self, note: u8) {
        self.engine.note_off(note);
    }

    fn control(&mut self, control: PhysControl, value: f32) {
        self.engine.control(control, value);
    }

    fn all_notes_off(&mut self) {
        self.engine.all_notes_off();
    }

    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        self.engine.render(out_l, out_r);
    }

    fn is_active(&self) -> bool {
        self.engine.is_active()
    }
}

/// Physical-modeling double-reed conical Oboe (`Bb3..=G6`, dual nasal formants at 1100 & 2750 Hz).
#[derive(Clone, Debug)]
pub struct Oboe {
    engine: ReedEngine,
}

impl Oboe {
    /// Construct a physical Oboe at `sample_rate` Hz.
    pub fn new(sample_rate: f32) -> Self {
        Self::with_variation(sample_rate, 0)
    }

    /// An individual Oboe: a non-zero `variation` gives it its own radiation colour, level
    /// trim and player randomness; tuning is unchanged and `0` is the reference instrument.
    pub fn with_variation(sample_rate: f32, variation: u64) -> Self {
        Self {
            engine: ReedEngine::new(sample_rate, ReedParams::oboe(), 0x4f42_4f45_0003, variation),
        }
    }

    /// Adjust the shared stereo chamber room wet mix (`0.0..=1.0`).
    pub fn set_room_mix(&mut self, wet_mix: f64) {
        self.engine.set_room_mix(wet_mix);
    }
}

impl PhysInstrument for Oboe {
    fn name(&self) -> &str {
        "oboe"
    }

    fn sample_rate(&self) -> f32 {
        self.engine.sample_rate as f32
    }

    fn note_on(&mut self, note: u8, velocity: u8) {
        self.engine.note_on(note, velocity);
    }

    fn note_off(&mut self, note: u8) {
        self.engine.note_off(note);
    }

    fn control(&mut self, control: PhysControl, value: f32) {
        self.engine.control(control, value);
    }

    fn all_notes_off(&mut self) {
        self.engine.all_notes_off();
    }

    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        self.engine.render(out_l, out_r);
    }

    fn is_active(&self) -> bool {
        self.engine.is_active()
    }
}

/// Physical-modeling double-reed conical Bassoon (`Bb1..=Eb5`, dual baritone formants at 480 & 1150 Hz).
#[derive(Clone, Debug)]
pub struct Bassoon {
    engine: ReedEngine,
}

impl Bassoon {
    /// Construct a physical Bassoon at `sample_rate` Hz.
    pub fn new(sample_rate: f32) -> Self {
        Self::with_variation(sample_rate, 0)
    }

    /// An individual Bassoon: a non-zero `variation` gives it its own radiation colour, level
    /// trim and player randomness; tuning is unchanged and `0` is the reference instrument.
    pub fn with_variation(sample_rate: f32, variation: u64) -> Self {
        Self {
            engine: ReedEngine::new(sample_rate, ReedParams::bassoon(), 0x4241_5353_0014, variation),
        }
    }

    /// Adjust the shared stereo chamber room wet mix (`0.0..=1.0`).
    pub fn set_room_mix(&mut self, wet_mix: f64) {
        self.engine.set_room_mix(wet_mix);
    }
}

impl PhysInstrument for Bassoon {
    fn name(&self) -> &str {
        "bassoon"
    }

    fn sample_rate(&self) -> f32 {
        self.engine.sample_rate as f32
    }

    fn note_on(&mut self, note: u8, velocity: u8) {
        self.engine.note_on(note, velocity);
    }

    fn note_off(&mut self, note: u8) {
        self.engine.note_off(note);
    }

    fn control(&mut self, control: PhysControl, value: f32) {
        self.engine.control(control, value);
    }

    fn all_notes_off(&mut self) {
        self.engine.all_notes_off();
    }

    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        self.engine.render(out_l, out_r);
    }

    fn is_active(&self) -> bool {
        self.engine.is_active()
    }
}
