//! Physical-modeling lip-reed brass family: Trumpet, French Horn, Trombone,
//! and Tuba.
//!
//! # Credit & Attribution
//! Part of the physical-modeling acoustic instrument suite inspired by
//! **Jyrki Alakuijala**'s `pajupilli` simulated-instrument work, implemented in
//! clean-room Rust (`MIT OR Apache-2.0`) from standard brass acoustics:
//! Adachi & Sato (1995–1996), Fletcher (1993), Fletcher & Rossing,
//! Chaigne & Kergomard, and Julius O. Smith III.
//!
//! # Physics Summary
//! - **Adachi–Sato Outward-Striking Lip Oscillator (`2x` oversampled at
//!   44.1/48 kHz):** Unconditionally stable trapezoidal integration of the
//!   outward-striking lip valve tuned in its peak negative-resistance window
//!   with smooth quadratic lip-closure collision (`+kappa_coll * wl^2 * max(0,-x)^2`)
//!   and softplus flow aperture.
//! - **Exact Zero-Delay Bernoulli + Flared-Horn Coupling:** Couples
//!   `makepad_phys_dsp::solve_bernoulli_flow` to a strictly lossless
//!   spherical-wave horn flare allpass (`HornFlareAllpass`) so bore impedance
//!   peaks align into a rich full harmonic series (`1, 2, 3, 4, ...`) with
//!   exact DC venting and full standing-wave efficiency.
//! - **Flared Bell Reflection/Radiation Crossover (`Butterworth2`):**
//!   Reflects standing-wave energy below the bell flare cutoff while radiating
//!   bright upper harmonics above `f_bell` (Trumpet 1400 Hz, French Horn 650 Hz
//!   + hand-in-bell LPF, Trombone 600 Hz, Tuba 240 Hz).
//! - **Forte Nonlinear Wave Steepening (*Cuivré*):** Lossless amplitude-modulated
//!   1st-order allpass inside the oversampled domain (decimated by
//!   `HalfBandDecimator2x` for alias-free brass brilliance at *ff*).

use std::f64::consts::{FRAC_1_SQRT_2, TAU};

use makepad_phys_dsp::{
    clamp_sample_rate, flush_denormal, one_pole_coeff, oversample_factor, sanitize, sanitize_f32,
    soft_clip_c1, solve_bernoulli_flow, Biquad, Butterworth2, DcBlocker, FracDelay,
    HalfBandDecimator2x, HalfBandDecimator4x, MicArrayPreset, NoiseGen, OnePoleLp, PassiveLoss,
    PassiveShelf1, RbjBandpass, RoomFdn, RoomFdnConfig, SlowDrift, StereoMicSource, ThiranOrder,
};

use crate::woodwind::{
    cmul, select_voice_slot, solve_limit_cycle_phase, HornFlareAllpass, QuadLfo,
};
use crate::{midi_to_hz, velocity_norm, PhysControl, PhysInstrument};

const NUM_VOICES: usize = 4;

/// Rate (Hz) at which the slow player drifts step, the same at every sample rate so a note
/// drifts the same way whatever the rate.
const DRIFT_TICK_HZ: f64 = 750.0;
/// A unit-variance drift of the player's blowing pressure moves the pressure by this fraction,
/// the bloom by `BLOOM_DRIFT`, and the lip aperture (from `drift_lip`) by `LIP_DRIFT`.
const BREATH_DRIFT: f64 = 0.0025;
const BLOOM_DRIFT: f64 = 0.12;
const LIP_DRIFT: f64 = 0.005;
const TILT_DRIFT: f64 = 0.04;
/// Level of the breath hiss relative to a note's loudness at `air_level` 1.
const AIR_REFERENCE: f64 = 0.25;

/// Breath levels at which each brass's lip pitch pull was measured.
const PULL_KNOTS: [f64; 7] = [0.10, 0.25, 0.40, 0.55, 0.70, 0.85, 1.00];

/// Brass instrument family variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BrassKind {
    /// Bb / C Concert Trumpet (`E3..=C6`, bright flared bell `f_bell ~ 1400 Hz`).
    Trumpet,
    /// Concert French Horn (`F2..=F5`, warm bell `f_bell ~ 650 Hz` + hand-in-bell LPF).
    FrenchHorn,
    /// Tenor Trombone (`E2..=Bb4`, bold bell `f_bell ~ 600 Hz`, continuous slide pitch bend).
    Trombone,
    /// Concert Bass Tuba (`D1..=F4`, deep broad bell `f_bell ~ 240 Hz`).
    Tuba,
}

impl BrassKind {
    /// Short snake_case instrument identifier.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Trumpet => "trumpet",
            Self::FrenchHorn => "french_horn",
            Self::Trombone => "trombone",
            Self::Tuba => "tuba",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct BrassParams {
    min_hz: f64,
    flare_ratio: f64,
    lip_q: f64,
    lip_u_target: f64,
    lip_x0: f64,
    lip_drive: f64,
    lip_coll: f64,
    /// Beating-lip coupled frequency calibration factor (`f_tune = f0 / lip_pitch_pull`)
    /// accounting for the outward-striking lip's nonlinear closure hardening shift.
    lip_pitch_pull: f64,
    /// Pitch the beating lip pulls the note to (cents) at brightness 0, at the
    /// breath knots [`PULL_KNOTS`]; the bore is tuned against it so the pitch
    /// holds across a crescendo.
    pull_cents: [f64; 7],
    /// Pitch the bore wave steepening pulls the note by (cents) at the breath knots; the bore
    /// is tuned against it. `(knee note, slope)`: above the knee the effect fades by `slope` per
    /// semitone (a shorter tube steepens the wave less).
    steep_pull: [f64; 7],
    steep_pull_note: (f64, f64),
    /// Extra pull per unit brightness (embouchure tension): `b * (c0 + c1 * breath)`.
    pull_bright: [f64; 2],
    /// Harmonic-balance limit-cycle reactive phase weight for the beating lip.
    lip_lc_scale: f64,
    zeta_lo: f64,
    zeta_hi: f64,
    pm_lo: f64,
    pm_hi: f64,
    bell_gain: f64,
    bell_refl_hz: f64,
    bell_rad_hz: f64,
    hand_lp_hz: Option<f64>,
    rad_shelf_fc_hz: f64,
    cuivre_gain: f64,
    /// Time constant (s) over which the brassy bloom follows breath pressure.
    bloom_tau: f64,
    /// Scale on the breath attack and release times (a longer air column speaks slower).
    time_scale: f64,
    /// How far the radiation tilt opens with the bloom (1 is the full range).
    tilt_scale: f64,
    /// Hand/slide-coupled radiation low-pass `(reference Hz, exponent)`: its cutoff
    /// follows `(f0 / reference)^exponent`, so a longer tube radiates darker.
    lp_track: (f64, f64),
    wall_b1: f64,
    wall_b2: f64,
    wall_b3: f64,
    noise_gain: f64,
    output_gain: f64,
    mic_pos: [f64; 3],
    /// Pre-speech breath: peak level (relative to the note's steady loudness), decay time (s)
    /// and centre frequency (Hz) of the air rush before the lip locks onto the bore.
    air_level: f64,
    air_tau: f64,
    air_hz: f64,
    /// Player's breath-pressure vibrato depth (fraction of pressure), 0 where none is played.
    vib_depth: f64,
    /// Bore wave steepening at full bloom: fractional change of the bore transit time per
    /// unit wave pressure (crests travel faster than troughs).
    steepen: f64,
    /// Notes below this pitch (Hz) steepen in proportion to their frequency: a lower note's
    /// gentler pressure gradient forms its shock front further down the bore. At `min_hz`
    /// every note steepens fully.
    steep_full_hz: f64,
    /// The bell's radiation band `(centre Hz, Q, gain dB at rest, gain dB at full bloom)`.
    bell_band: (f64, f64, f64, f64),
    /// Scale on the slow drifts of the steepening and the radiation tilt.
    tone_drift: f64,
    /// Scale on how much each attack differs from the last (pressure, tongue).
    attack_var: f64,
    /// Scale on the drift of blowing pressure and lip aperture, which pull the pitch.
    pitch_drift: f64,
}

impl BrassParams {
    /// The lip's pitch pull in cents at breath `0..=1` and brightness `0..=1`
    /// (linear between the measured knots, extended below the first).
    fn lip_pull_cents(&self, breath: f64, bright: f64) -> f64 {
        let t = &self.pull_cents;
        let seg = PULL_KNOTS[1..6].iter().position(|&k| breath < k).unwrap_or(5);
        let (x0, x1) = (PULL_KNOTS[seg], PULL_KNOTS[seg + 1]);
        let base = t[seg] + (t[seg + 1] - t[seg]) * (breath - x0) / (x1 - x0);
        base + bright * (self.pull_bright[0] + self.pull_bright[1] * breath)
    }

    /// One individual instrument's small physical differences (bell and shell resonances, output
    /// trim within about a decibel); `0` is the reference instrument.
    fn varied(mut self, variation: u64) -> Self {
        if variation == 0 {
            return self;
        }
        let mut rng = NoiseGen::new(variation ^ 0x6272_6173_735f_7633);
        self.bell_refl_hz *= 1.0 + 0.01 * rng.next_f64();
        self.bell_rad_hz *= 1.0 + 0.02 * rng.next_f64();
        self.rad_shelf_fc_hz *= 1.0 + 0.03 * rng.next_f64();
        self.wall_b1 *= 1.0 + 0.015 * rng.next_f64();
        self.cuivre_gain *= 1.0 + 0.08 * rng.next_f64();
        self.bloom_tau *= 1.0 + 0.12 * rng.next_f64();
        self.output_gain *= 10.0_f64.powf(0.8 * rng.next_f64() / 20.0);
        self
    }

    /// How fully a note at `f0` Hz steepens (see `steep_full_hz`).
    fn steep_scale(&self, f0: f64) -> f64 {
        (f0 / self.steep_full_hz).min(1.0)
    }

    /// The pitch pull of the bore wave steepening at breath `0..=1` for a note at `f0` Hz.
    fn steep_pull_cents(&self, breath: f64, f0: f64) -> f64 {
        let t = &self.steep_pull;
        let seg = PULL_KNOTS[1..6].iter().position(|&k| breath < k).unwrap_or(5);
        let (x0, x1) = (PULL_KNOTS[seg], PULL_KNOTS[seg + 1]);
        let base = t[seg] + (t[seg + 1] - t[seg]) * (breath - x0) / (x1 - x0);
        let note = 69.0 + 12.0 * (f0 / 440.0).log2();
        let (knee, slope) = self.steep_pull_note;
        base * (1.0 - slope * (note - knee).max(0.0)).max(-1.0) * self.steep_scale(f0)
    }

    const fn for_kind(kind: BrassKind) -> Self {
        match kind {
            BrassKind::Trumpet => Self {
                min_hz: 110.0, // E3 (164.8 Hz) + pitch-bend headroom
                flare_ratio: 0.12,
                lip_q: 4.8,
                lip_u_target: 1.15,
                lip_x0: 0.11,
                lip_drive: 0.66,
                lip_coll: 1.2,
                lip_pitch_pull: 1.0518,
                pull_cents: [-27.78, -21.69, -16.43, -11.18, -4.76, 4.51, 8.83],
                steep_pull: [0.63, 0.92, 1.04, 1.33, 2.31, 1.79, 1.15],
                steep_pull_note: (76.0, 0.1),
                pull_bright: [5.52, 3.9],
                lip_lc_scale: 1.15,
                zeta_lo: 0.62,
                zeta_hi: 0.84,
                pm_lo: 0.56,
                pm_hi: 1.26,
                bell_gain: 0.968,
                bell_refl_hz: 1850.0,
                bell_rad_hz: 1400.0,
                hand_lp_hz: None,
                rad_shelf_fc_hz: 420.0,
                cuivre_gain: 0.28,
                bloom_tau: 0.05,
                time_scale: 1.0,
                tilt_scale: 1.0,
                lp_track: (262.0, 0.0),
                wall_b1: 0.90,
                wall_b2: 1.5e-3,
                wall_b3: 1.3e-7,
                noise_gain: 0.003,
                output_gain: 2.58,
                mic_pos: [0.45, 2.35, 0.10],
                air_level: 0.6,
                air_tau: 0.014,
                air_hz: 2300.0,
                vib_depth: 0.03,
                steepen: 0.04,
                steep_full_hz: 110.0,
                bell_band: (2900.0, 1.1, 0.0, 3.0),
                tone_drift: 1.0,
                attack_var: 1.0,
                pitch_drift: 1.0,
            },
            BrassKind::FrenchHorn => Self {
                min_hz: 62.0, // F2 (87.3 Hz) + pitch-bend headroom
                flare_ratio: 0.12,
                lip_q: 5.6,
                lip_u_target: 1.18,
                lip_x0: 0.12,
                lip_drive: 0.64,
                lip_coll: 1.0,
                lip_pitch_pull: 1.0530,
                pull_cents: [-24.67, -19.95, -15.72, -11.2, -4.68, 4.67, 10.48],
                steep_pull: [-0.06, 0.06, 0.75, 0.81, 1.96, 0.98, -0.92],
                steep_pull_note: (70.0, 0.1),
                pull_bright: [5.06, 3.98],
                lip_lc_scale: 1.12,
                zeta_lo: 0.60,
                zeta_hi: 0.80,
                pm_lo: 0.58,
                pm_hi: 1.24,
                bell_gain: 0.972,
                bell_refl_hz: 1200.0,
                bell_rad_hz: 650.0,
                hand_lp_hz: Some(2400.0),
                rad_shelf_fc_hz: 200.0,
                cuivre_gain: 0.24,
                bloom_tau: 0.25,
                time_scale: 1.3,
                tilt_scale: 1.0,
                lp_track: (262.0, -0.35),
                wall_b1: 0.80,
                wall_b2: 1.4e-3,
                wall_b3: 1.4e-7,
                noise_gain: 0.002,
                output_gain: 2.12,
                mic_pos: [-0.55, 2.45, 0.05],
                air_level: 0.9,
                air_tau: 0.024,
                air_hz: 900.0,
                vib_depth: 0.0,
                steepen: 0.04,
                steep_full_hz: 62.0,
                bell_band: (520.0, 0.7, 2.5, 2.5),
                tone_drift: 2.5,
                attack_var: 2.0,
                pitch_drift: 0.4,
            },
            BrassKind::Trombone => Self {
                min_hz: 52.0, // E2 (82.4 Hz) + slide pitch-bend headroom
                flare_ratio: 0.12,
                lip_q: 5.0,
                lip_u_target: 1.16,
                lip_x0: 0.11,
                lip_drive: 0.66,
                lip_coll: 1.1,
                lip_pitch_pull: 1.0507,
                pull_cents: [-25.68, -20.1, -15.07, -10.17, -4.79, 5.0, 9.86],
                steep_pull: [0.35, 0.23, 0.52, 0.81, 1.61, 0.63, -0.17],
                steep_pull_note: (62.0, 0.07),
                pull_bright: [5.29, 3.61],
                lip_lc_scale: 1.17,
                zeta_lo: 0.62,
                zeta_hi: 0.82,
                pm_lo: 0.56,
                pm_hi: 1.24,
                bell_gain: 0.972,
                bell_refl_hz: 860.0,
                bell_rad_hz: 600.0,
                hand_lp_hz: Some(6500.0),
                rad_shelf_fc_hz: 190.0,
                cuivre_gain: 0.26,
                bloom_tau: 0.12,
                time_scale: 1.0,
                tilt_scale: 1.0,
                lp_track: (233.0, 0.5),
                wall_b1: 0.75,
                wall_b2: 1.3e-3,
                wall_b3: 1.3e-7,
                noise_gain: 0.003,
                output_gain: 2.58,
                mic_pos: [0.62, 2.55, 0.02],
                air_level: 1.8,
                air_tau: 0.034,
                air_hz: 1100.0,
                vib_depth: 0.036,
                steepen: 0.045,
                steep_full_hz: 52.0,
                bell_band: (1900.0, 0.9, 0.0, 5.0),
                tone_drift: 1.2,
                attack_var: 1.0,
                pitch_drift: 1.0,
            },
            BrassKind::Tuba => Self {
                min_hz: 26.0, // D1 (36.71 Hz) + pitch-bend headroom
                flare_ratio: 0.12,
                lip_q: 5.2,
                lip_u_target: 1.15,
                lip_x0: 0.12,
                lip_drive: 0.70,
                lip_coll: 1.0,
                lip_pitch_pull: 1.0590,
                pull_cents: [-32.17, -26.3, -20.89, -15.47, -4.06, 2.84, 5.05],
                steep_pull: [0.29, 0.75, 0.87, 1.44, 1.73, 0.63, -0.58],
                steep_pull_note: (58.0, 0.25),
                pull_bright: [5.32, 4.42],
                lip_lc_scale: 1.06,
                zeta_lo: 0.64,
                zeta_hi: 0.84,
                pm_lo: 0.58,
                pm_hi: 1.24,
                bell_gain: 0.976,
                bell_refl_hz: 660.0,
                bell_rad_hz: 240.0,
                hand_lp_hz: Some(2600.0),
                rad_shelf_fc_hz: 95.0,
                cuivre_gain: 0.20,
                bloom_tau: 0.16,
                time_scale: 1.2,
                tilt_scale: 1.12,
                lp_track: (65.0, 0.2),
                wall_b1: 0.60,
                wall_b2: 1.1e-3,
                wall_b3: 1.4e-7,
                noise_gain: 0.0012,
                output_gain: 1.36,
                mic_pos: [0.35, 2.75, -0.05],
                air_level: 3.0,
                air_tau: 0.06,
                air_hz: 380.0,
                vib_depth: 0.0,
                steepen: 0.065,
                steep_full_hz: 87.31, // F2: the pedal register below it steepens gently
                bell_band: (190.0, 0.7, 3.0, 5.0),
                tone_drift: 1.0,
                attack_var: 1.0,
                pitch_drift: 1.0,
            },
        }
    }
}

#[derive(Clone, Debug)]
struct BrassVoice {
    sample_rate: f64,
    os: usize,
    fs_int: f64,
    params: BrassParams,

    // Oversampled bore, bell, and cuivré steepening state
    bore_fwd: FracDelay,
    bore_bwd: FracDelay,
    horn_flare: HornFlareAllpass,
    wall_loss: PassiveLoss,
    bell_refl_lp: Biquad,
    bell_rad_xover: Butterworth2,
    cuivre_env_lp: OnePoleLp,
    cuivre_ap_s: f64,
    steep_fwd: f64,
    steep_bwd: f64,
    noise_bp: RbjBandpass,
    rad_shelf: PassiveShelf1,
    hand_lp: Option<Biquad>,
    out_dc: DcBlocker,
    dec2: HalfBandDecimator2x,
    dec4: HalfBandDecimator4x,
    rng: NoiseGen,

    // Outward-striking lip state (displacement x, velocity v, acceleration a)
    lip_x: f64,
    lip_v: f64,
    lip_a: f64,
    omega_l_target: f64,
    omega_l_curr: f64,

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
    note_force: f64,
    attack_boost: f64,
    bloom: f64,
    jitter: f64,
    last_hand_fc: f64,
    bell_peak: Biquad,
    last_peak_db: f64,
    buzz_seed: f64,
    delay_fwd: f64,
    delay_bwd: f64,
    last_tuned_hz: f64,
    last_tuned_pm: f64,
    last_tuned_bright: f64,
    last_shelf_nyq: f64,
    env_rms: f64,
    tick: u32,

    // Player: breath and embouchure drift, vibrato, attack and pre-speech air
    breath_drift: SlowDrift,
    lip_drift: SlowDrift,
    drift_breath: f64,
    drift_lip: f64,
    drift_breath_target: f64,
    drift_lip_target: f64,
    drift_coeff: f64,
    drift_phase: f64,
    vib_phase: f64,
    vib_rate: f64,
    vib_delay: f64,
    vib_age: f64,
    onset_wait: u32,
    air_env: f64,
    air_amp: f64,
    air_bp: RbjBandpass,
}

impl BrassVoice {
    fn new(sample_rate: f64, params: BrassParams, seed: u64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let os = oversample_factor(fs, 96_000.0);
        let fs_int = fs * (os as f64);

        let max_half = ((fs_int / params.min_hz) * 0.62).ceil() as usize + 16;
        let hand_lp = params
            .hand_lp_hz
            .map(|fc| Biquad::lowpass_butterworth(fs, fc));

        let mut v = Self {
            sample_rate: fs,
            os,
            fs_int,
            params,
            bore_fwd: FracDelay::new(max_half, ThiranOrder::Order1),
            bore_bwd: FracDelay::new(max_half, ThiranOrder::Order1),
            horn_flare: HornFlareAllpass::new(fs_int, 40.0),
            wall_loss: PassiveLoss::fit(fs_int, 220.0, params.wall_b1, params.wall_b2, params.wall_b3),
            bell_refl_lp: Biquad::lowpass_butterworth(fs_int, params.bell_refl_hz),
            bell_rad_xover: Butterworth2::new(fs_int, params.bell_rad_hz),
            cuivre_env_lp: OnePoleLp::new(fs_int, 4800.0),
            cuivre_ap_s: 0.0,
            steep_fwd: 0.0,
            steep_bwd: 0.0,
            noise_bp: RbjBandpass::new(fs_int, 1800.0, 1.1),
            rad_shelf: PassiveShelf1::new(fs, 1.0, 0.7, params.rad_shelf_fc_hz),
            hand_lp,
            out_dc: DcBlocker::new(fs, 18.0),
            dec2: HalfBandDecimator2x::new(),
            dec4: HalfBandDecimator4x::new(),
            rng: NoiseGen::new(seed),
            lip_x: params.lip_x0,
            lip_v: 0.0,
            lip_a: 0.0,
            omega_l_target: TAU * 220.0,
            omega_l_curr: TAU * 220.0,
            active: false,
            held: false,
            releasing: false,
            note: 60,
            age: 0,
            base_hz: 261.625_565,
            vel_norm: 0.7,
            breath_env: 0.0,
            note_force: 1.0,
            attack_boost: 0.0,
            bloom: 0.0,
            jitter: 0.0,
            last_hand_fc: 0.0,
            bell_peak: Biquad::bypass(),
            last_peak_db: 0.0,
            buzz_seed: 0.0,
            delay_fwd: 100.0,
            delay_bwd: 100.0,
            last_tuned_hz: 0.0,
            last_tuned_pm: 0.0,
            last_tuned_bright: 0.5,
            last_shelf_nyq: 0.7,
            env_rms: 0.0,
            tick: 0,
            breath_drift: SlowDrift::new(seed ^ 0x11, DRIFT_TICK_HZ, 0.2, 6.0),
            lip_drift: SlowDrift::new(seed ^ 0x22, DRIFT_TICK_HZ, 0.3, 4.0),
            drift_phase: 0.0,
            drift_breath: 0.0,
            drift_lip: 0.0,
            drift_breath_target: 0.0,
            drift_lip_target: 0.0,
            drift_coeff: one_pole_coeff(1.0 / fs, 0.004),
            vib_phase: 0.0,
            vib_rate: 5.2,
            vib_delay: 0.8,
            vib_age: 0.0,
            onset_wait: 0,
            air_env: 0.0,
            air_amp: 0.0,
            air_bp: RbjBandpass::new(fs, params.air_hz, 0.7),
        };
        v.update_tuning(261.625_565, 0.90, 0.5);
        v
    }

    fn note_on(&mut self, note: u8, velocity: u8, age: u64, pitch_mult: f64, brightness: f64) {
        let was_active = self.active && self.note == note && !self.releasing;
        self.active = true;
        self.held = true;
        self.releasing = false;
        self.note = note;
        self.age = age;
        self.base_hz = midi_to_hz(note).clamp(self.params.min_hz, 0.22 * self.sample_rate);
        self.vel_norm = velocity_norm(velocity).clamp(0.05, 1.0);

        if !was_active {
            self.clear_state();
            self.breath_env = 0.0;
            self.bloom = 0.0;
        }
        if !was_active || self.bloom < 0.85 * self.vel_norm {
            // The bloom opens from a level set by how hard the note is struck.
            self.bloom = 0.85 * self.vel_norm;
        }
        // Each entry settles a little differently, so a section never speaks in lockstep:
        // tongue strength, how fast the pressure rises, a few ms of delay before the air
        // arrives, and how much breath rushes ahead of the lip.
        self.jitter = self.rng.next_f64();
        let lip_var = self.rng.next_f64();
        let tongue = self.rng.next_f64();
        let hesitation = 0.5 + 0.5 * self.rng.next_f64();
        let breath_in = 0.5 + 0.5 * self.rng.next_f64();
        self.attack_boost = 0.45 * (1.0 + 0.6 * self.params.attack_var * tongue + 0.2 * lip_var);
        self.note_force = 1.0 + 0.015 * self.params.attack_var * self.rng.next_f64();
        self.buzz_seed = (0.35 + 0.25 * self.vel_norm) * (1.0 + 0.2 * self.jitter + 0.3 * lip_var);
        if !was_active {
            self.onset_wait = (hesitation * 0.006 * self.params.time_scale * self.sample_rate) as u32;
            self.air_env = 1.0;
            self.air_amp = self.params.air_level * (0.6 + 0.8 * breath_in);
            self.air_bp.clear();
            self.breath_drift.reseed(self.rng.next_u64());
            self.lip_drift.reseed(self.rng.next_u64());
            self.drift_breath = self.breath_drift.value();
            self.drift_lip = self.lip_drift.value();
            self.vib_phase = TAU * self.rng.next_f64();
            self.vib_rate = 4.8 + 0.6 * (self.rng.next_f64() + 1.0);
            self.vib_delay = 0.55 + 0.35 * (self.rng.next_f64() + 1.0);
            self.vib_age = 0.0;
            self.drift_phase = 0.0;
        }
        self.env_rms = self.env_rms.max(1e-3);

        let f0 = (self.base_hz * pitch_mult).clamp(self.params.min_hz, 0.24 * self.sample_rate);
        self.wall_loss = PassiveLoss::fit(
            self.fs_int,
            f0,
            self.params.wall_b1,
            self.params.wall_b2,
            self.params.wall_b3,
        );
        self.last_tuned_hz = 0.0;
        let pm_nom = self.params.pm_lo + (self.params.pm_hi - self.params.pm_lo) * self.vel_norm;
        self.update_tuning(f0, pm_nom, brightness);
        self.omega_l_curr = self.omega_l_target;
        self.lip_v = 0.28 * (1.0 + 0.4 * lip_var) * self.omega_l_target;
    }

    fn release(&mut self) {
        self.held = false;
        self.releasing = true;
    }

    fn clear_state(&mut self) {
        self.bore_fwd.clear();
        self.bore_bwd.clear();
        self.horn_flare.clear();
        self.wall_loss.clear();
        self.bell_refl_lp.clear();
        self.bell_rad_xover.clear();
        self.cuivre_env_lp.clear();
        self.cuivre_ap_s = 0.0;
        self.steep_fwd = 0.0;
        self.steep_bwd = 0.0;
        self.noise_bp.clear();
        self.rad_shelf.clear();
        if let Some(f) = &mut self.hand_lp {
            f.clear();
        }
        self.bell_peak.clear();
        self.out_dc.clear();
        self.dec2.clear();
        self.dec4.clear();
        self.lip_x = self.params.lip_x0;
        self.lip_v = 0.0;
        self.lip_a = 0.0;
    }

    fn update_tuning(&mut self, f0: f64, pm_nom: f64, bright: f64) {
        let f0 = f0.clamp(self.params.min_hz, 0.24 * self.sample_rate);
        // Tune both the lip natural frequency and the bore acoustic length together
        // to compensate the outward-striking lip's beating-closure frequency pull!
        let breath = ((pm_nom - self.params.pm_lo) / (self.params.pm_hi - self.params.pm_lo)).clamp(0.0, 1.0);
        let pull_cents = self.params.lip_pull_cents(breath, bright) + self.params.steep_pull_cents(breath, f0);
        let f_tune = f0 * (-pull_cents / 1200.0).exp2() / self.params.lip_pitch_pull;
        let omega0 = TAU * f_tune / self.fs_int;

        let a = self.params.lip_u_target / self.params.lip_q;
        let r = 0.5 * (a + (a * a + 4.0).sqrt());
        let f_l = f_tune / r;
        self.omega_l_target = TAU * f_l;
        self.omega_l_curr = self.omega_l_target;

        self.horn_flare
            .set_cutoff(self.fs_int, f_tune * self.params.flare_ratio);

        let (br, bi) = self.bell_refl_lp.response(omega0);
        let bell_mag = self.params.bell_gain * br.hypot(bi);
        let bell_phase_lag = -bi.atan2(br);
        let loss_mag = self.wall_loss.magnitude(omega0);
        let loss_phase_lag = self.wall_loss.phase_lag(omega0);

        let m_round = (loss_mag * bell_mag).clamp(0.25, 0.995);
        let phi_bell = loss_phase_lag + bell_phase_lag;

        let w_warp = 2.0 * self.fs_int * (0.5 * omega0).tan();
        let wl = self.omega_l_target;
        let wl2 = wl * wl;
        let dl = wl / self.params.lip_q;
        let dr = wl2 - w_warp * w_warp;
        let di = dl * w_warp;
        let mag2 = (dr * dr + di * di).max(1e-18);
        let hl_raw = (wl2 * dr / mag2, -wl2 * di / mag2);
        let hl = cmul(hl_raw, (omega0.cos(), -omega0.sin()));

        let pm = pm_nom.clamp(0.35, 1.50);
        let zeta_nom = 0.5 * (self.params.zeta_lo + self.params.zeta_hi);
        let x_eq = (self.params.lip_x0 + self.params.lip_drive * pm).max(0.05);
        let g0 = zeta_nom * x_eq / (2.0 * pm.sqrt());

        let phi_lc = solve_limit_cycle_phase(g0, hl.0, hl.1, m_round);
        let phi_exc = self.params.lip_lc_scale * phi_lc;

        let phi_flare = self.horn_flare.phase_lead(omega0);
        let total_delay = (TAU + phi_flare + phi_exc - phi_bell) / omega0;
        let max_half = (self.bore_fwd.max_delay().saturating_sub(4)) as f64;
        let half = (0.5 * total_delay).clamp(2.0, max_half);
        self.delay_fwd = half;
        self.delay_bwd = half;
        self.last_tuned_hz = f0;
        self.last_tuned_pm = pm;
        self.last_tuned_bright = bright;
    }

    #[inline]
    fn step_internal(
        &mut self,
        p_mouth: f64,
        zeta: f64,
        cuivre_amt: f64,
        out_dyn_scale: f64,
        noise_scale: f64,
        steepen: f64,
    ) -> f64 {
        let dt = 1.0 / self.fs_int;
        let half_dt = 0.5 * dt;

        // 1. Read incoming bore waves (read-before-write => exact delay).
        //    Each wave's transit time shortens with its own pressure: crests overtake troughs,
        //    so the wave steepens as it travels and its upper partials grow with level.
        let line_max = self.bore_fwd.max_delay().saturating_sub(2) as f64;
        let steep_fwd = (self.delay_fwd * (1.0 + steepen * self.steep_fwd)).clamp(2.0, line_max);
        let steep_bwd = (self.delay_bwd * (1.0 + steepen * self.steep_bwd)).clamp(2.0, line_max);
        let p_end_in = self.bore_fwd.read_lagrange_before_push(steep_fwd);
        let p_in_raw = self.bore_bwd.read_lagrange_before_push(steep_bwd);
        self.steep_fwd = p_end_in;
        self.steep_bwd = p_in_raw;
        let p_in = self.wall_loss.process(p_in_raw);

        // 2. Flared bell reflection (lossless horn flare allpass * Butterworth2 LP) &
        //    bell radiation (Butterworth2 HP).
        let lp_end = self.params.bell_gain * self.bell_refl_lp.process(p_end_in);
        let p_end_refl = self.horn_flare.process(lp_end);
        let (_rad_lo, rad_hi) = self.bell_rad_xover.split(p_end_in);

        // 3. Softplus lip aperture h >= 0 and exact zero-delay Bernoulli solve.
        const EPS_X: f64 = 0.012;
        let h_lip = 0.5 * (self.lip_x + (self.lip_x * self.lip_x + EPS_X * EPS_X).sqrt());
        let beta = (zeta * h_lip).max(0.0);

        let raw_n = self.rng.next_f64() * noise_scale;
        let lip_noise = self.params.noise_gain * p_mouth * self.noise_bp.process(raw_n);
        let pm_eff = (p_mouth + lip_noise).max(0.0);

        let sol = solve_bernoulli_flow(p_in, pm_eff, beta);

        // 4. Advance outward-striking lip via unconditionally stable trapezoidal step
        //    with smooth quadratic lip-closure collision (+kappa_coll * wl^2 * max(0, -x)^2).
        let wl = self.omega_l_curr;
        let wl2 = wl * wl;
        let dl = wl / self.params.lip_q;
        let x_pred = self.lip_x + dt * self.lip_v;
        let (k_eff, coll_const) = if x_pred < 0.0 {
            let pen = -x_pred;
            let kc = self.params.lip_coll;
            (wl2 * (1.0 + 2.0 * kc * pen), -wl2 * kc * pen * pen)
        } else {
            (wl2, 0.0)
        };

        let delta_p = pm_eff - sol.pressure + self.buzz_seed;
        let rhs_force = wl2 * (self.params.lip_x0 + self.params.lip_drive * delta_p) + coll_const;

        let x_star = self.lip_x + half_dt * self.lip_v;
        let v_star = self.lip_v + half_dt * self.lip_a;
        let denom = 1.0 + half_dt * dl + (half_dt * half_dt) * k_eff;
        let v_new = (v_star + half_dt * (rhs_force - k_eff * x_star)) / denom;
        let x_new = (x_star + half_dt * v_new).clamp(-0.6, 2.5);
        let pen_new = (-x_new).max(0.0);
        let coll_force = self.params.lip_coll * wl2 * pen_new * pen_new;
        let a_new = -dl * v_new - wl2 * (x_new - self.params.lip_x0)
            + wl2 * self.params.lip_drive * delta_p
            + coll_force;

        self.lip_x = x_new;
        self.lip_v = v_new;
        self.lip_a = a_new;

        // 5. Push outgoing waves into bore waveguide.
        self.bore_fwd.push(sol.p_out);
        self.bore_bwd.push(p_end_refl);

        // 6. Forte nonlinear wave steepening (cuivré) outside the feedback loop via
        //    strictly lossless amplitude-modulated 1st-order allpass (sample-rate-scaled).
        let bell_press_lp = self.cuivre_env_lp.process(p_end_in);
        let sr_steep_scale = self.fs_int / 96_000.0;
        let eta = (cuivre_amt * sr_steep_scale * bell_press_lp).clamp(-0.38, 0.38);
        let y_steep = eta * rad_hi + self.cuivre_ap_s;
        self.cuivre_ap_s = rad_hi - eta * y_steep;

        out_dyn_scale * (y_steep + 0.14 * p_end_in)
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
        let vib_pitch = 2.0_f64.powf((mod_val * mod_depth * 0.14) / 12.0);
        let f0 = (self.base_hz * pitch_mult * vib_pitch)
            .clamp(self.params.min_hz, 0.24 * self.sample_rate);

        self.drift_phase += DRIFT_TICK_HZ * dt;
        if self.drift_phase >= 1.0 {
            self.drift_phase -= 1.0;
            self.drift_breath_target = self.breath_drift.tick();
            self.drift_lip_target = self.lip_drift.tick();
        }
        self.drift_breath += self.drift_coeff * (self.drift_breath_target - self.drift_breath);
        self.drift_lip += self.drift_coeff * (self.drift_lip_target - self.drift_lip);

        // Delayed, irregular breath vibrato for the players who use it, lyrical playing only.
        self.vib_age += dt;
        let vib_in = ((self.vib_age - self.vib_delay) / 0.9).clamp(0.0, 1.0);
        let auto_vib = if self.params.vib_depth > 0.0 && vib_in > 0.0 && !self.releasing {
            self.vib_phase += TAU * self.vib_rate * (1.0 + 0.07 * self.drift_lip) * dt;
            if self.vib_phase > TAU {
                self.vib_phase -= TAU;
            }
            let lyrical = ((0.95 - self.vel_norm) / 0.45).clamp(0.0, 1.0);
            self.params.vib_depth
                * vib_in
                * vib_in
                * lyrical
                * (1.0 + 0.3 * self.drift_breath)
                * self.vib_phase.sin()
        } else {
            0.0
        };

        let dyn_target = if self.releasing || self.onset_wait > 0 {
            0.0
        } else if let Some(b) = breath_override {
            b.clamp(0.0, 1.0)
        } else {
            self.vel_norm * self.note_force * (1.0 - 0.15 * soft)
        };

        self.onset_wait = self.onset_wait.saturating_sub(1);
        let atk_tau = (0.025 - 0.004 * self.vel_norm) * self.params.time_scale * (1.0 + 0.25 * self.jitter);
        let rel_tau = 0.056 * self.params.time_scale;
        let env_c = if dyn_target > self.breath_env {
            one_pole_coeff(dt, atk_tau)
        } else {
            one_pole_coeff(dt, rel_tau)
        };
        self.breath_env += env_c * (dyn_target - self.breath_env);
        self.attack_boost *= (-dt / 0.018).exp();
        self.buzz_seed *= (-dt / 0.009).exp();

        let bloom_c = one_pole_coeff(dt, self.params.bloom_tau);
        let bloom_target = self.breath_env.min(1.0);
        self.bloom += bloom_c * (bloom_target - self.bloom);

        let vib_breath = 1.0 + 0.05 * mod_depth * mod_val + auto_vib + self.params.pitch_drift * BREATH_DRIFT * self.drift_breath;
        let dyn_lvl = (self.breath_env * vib_breath).clamp(0.0, 1.15);
        let gate = (dyn_lvl / 0.04).clamp(0.0, 1.0);

        let pm_steady =
            self.params.pm_lo + (self.params.pm_hi - self.params.pm_lo) * dyn_lvl.min(1.0);
        let p_mouth = if gate > 0.0 {
            gate * pm_steady * (1.0 + self.attack_boost)
        } else {
            0.0
        };
        let bright = brightness.clamp(0.0, 1.0);
        let zeta = ((self.params.zeta_lo
            + (self.params.zeta_hi - self.params.zeta_lo) * (0.70 * dyn_lvl.min(1.0) + 0.30 * bright))
            * (1.0 + self.params.pitch_drift * LIP_DRIFT * self.drift_lip))
            .clamp(0.35, 0.98);

        let pm_target = self.params.pm_lo + (self.params.pm_hi - self.params.pm_lo) * self.breath_env.min(1.0);
        if (f0 - self.last_tuned_hz).abs() > 1e-4 * f0
            || (pm_target - self.last_tuned_pm).abs() > 0.005
            || (bright - self.last_tuned_bright).abs() > 0.01
        {
            self.update_tuning(f0, pm_target, bright);
        }

        let bloom_tilt = self.bloom * (1.0 + self.params.tone_drift * TILT_DRIFT * self.drift_breath);
        let tilt = ((0.82 * bloom_tilt + 0.18 * bright) * self.params.tilt_scale).clamp(0.0, 1.0);
        let shelf_nyq = (0.08_f64 * (1.0 / 0.08_f64).powf(tilt)).clamp(0.08, 1.0);
        if (shelf_nyq - self.last_shelf_nyq).abs() > 2e-3 {
            self.rad_shelf
                .set_params(self.sample_rate, 1.0, shelf_nyq, self.params.rad_shelf_fc_hz);
            self.last_shelf_nyq = shelf_nyq;
        }

        // The player's pressure drift moves how hard the wave steepens, not the radiation tilt.
        let bloom_live = (self.bloom * (1.0 + self.params.tone_drift * BLOOM_DRIFT * self.drift_breath + 0.3 * LIP_DRIFT * self.drift_lip))
            .clamp(0.0, 1.2);
        let cuivre_amt = self.params.cuivre_gain
            * bloom_live.powf(1.4)
            * (0.65 + 0.70 * bright)
            * gate;
        let out_dyn_scale = (0.28 + 0.96 * dyn_lvl.powf(1.20)) * gate;
        self.air_env *= (-dt / self.params.air_tau).exp();
        let air_now = self.air_env * self.air_amp * (self.breath_env / 0.2).min(1.0);
        let steepen = self.params.steepen * self.params.steep_scale(f0) * bloom_live.powf(1.5) * gate;
        let sr_noise_scale = (self.fs_int / 48_000.0).sqrt() * (1.0 + 4.0 * air_now);

        let decimated = match self.os {
            1 => self.step_internal(p_mouth, zeta, cuivre_amt, out_dyn_scale, sr_noise_scale, steepen),
            2 => {
                let s0 = self.step_internal(p_mouth, zeta, cuivre_amt, out_dyn_scale, sr_noise_scale, steepen);
                let s1 = self.step_internal(p_mouth, zeta, cuivre_amt, out_dyn_scale, sr_noise_scale, steepen);
                self.dec2.decimate(s0, s1)
            }
            _ => {
                let s0 = self.step_internal(p_mouth, zeta, cuivre_amt, out_dyn_scale, sr_noise_scale, steepen);
                let s1 = self.step_internal(p_mouth, zeta, cuivre_amt, out_dyn_scale, sr_noise_scale, steepen);
                let s2 = self.step_internal(p_mouth, zeta, cuivre_amt, out_dyn_scale, sr_noise_scale, steepen);
                let s3 = self.step_internal(p_mouth, zeta, cuivre_amt, out_dyn_scale, sr_noise_scale, steepen);
                self.dec4.decimate([s0, s1, s2, s3])
            }
        };

        let hiss = self.air_bp.process(self.rng.next_f64()) * air_now * AIR_REFERENCE * out_dyn_scale.max(0.28);
        let mut y = self.rad_shelf.process(decimated + hiss);
        if let (Some(lp), Some(base_fc)) = (&mut self.hand_lp, self.params.hand_lp_hz) {
            let (f_ref, exponent) = self.params.lp_track;
            let fc = (base_fc * (f0 / f_ref).powf(exponent)).clamp(600.0, 0.45 * self.sample_rate);
            if (fc - self.last_hand_fc).abs() > 0.02 * fc {
                lp.set_lowpass(self.sample_rate, fc, FRAC_1_SQRT_2);
                self.last_hand_fc = fc;
            }
            y = lp.process(y);
        }
        // The bell's own radiation band opens as the wave steepens and the lip blows harder.
        let (_, _, db_lo, db_hi) = self.params.bell_band;
        let peak_db = db_lo + (db_hi - db_lo) * bloom_live.min(1.0).powf(1.5);
        if (peak_db - self.last_peak_db).abs() > 0.1 {
            let (hz, q, _, _) = self.params.bell_band;
            self.bell_peak.set_peaking(self.sample_rate, hz, q, peak_db);
            self.last_peak_db = peak_db;
        }
        y = self.bell_peak.process(y);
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

    fn flush_denormals(&mut self) {
        self.bore_fwd.flush_denormals();
        self.bore_bwd.flush_denormals();
        self.horn_flare.flush_denormals();
        self.wall_loss.flush_denormals();
        self.bell_refl_lp.flush_denormals();
        self.bell_rad_xover.flush_denormals();
        self.cuivre_env_lp.flush_denormals();
        self.cuivre_ap_s = flush_denormal(self.cuivre_ap_s);
        self.noise_bp.flush_denormals();
        self.rad_shelf.flush_denormals();
        if let Some(lp) = &mut self.hand_lp {
            lp.flush_denormals();
        }
        self.bell_peak.flush_denormals();
        self.out_dc.flush_denormals();
        self.dec2.flush_denormals();
        self.dec4.flush_denormals();
        self.lip_v = flush_denormal(self.lip_v);
        self.lip_a = flush_denormal(self.lip_a);
        self.breath_env = flush_denormal(self.breath_env);
        self.attack_boost = flush_denormal(self.attack_boost);
        self.bloom = flush_denormal(self.bloom);
        self.buzz_seed = flush_denormal(self.buzz_seed);
        self.air_env = flush_denormal(self.air_env);
        self.air_bp.flush_denormals();
        self.drift_breath = flush_denormal(self.drift_breath);
        self.drift_lip = flush_denormal(self.drift_lip);
        self.env_rms = flush_denormal(self.env_rms);
    }
}

/// Physical-modeling lip-reed brass instrument supporting Trumpet, French Horn,
/// Trombone, and Tuba (`4`-voice polyphony, `f64` internal DSP, zero RT allocs).
#[derive(Clone, Debug)]
pub struct BrassInstrument {
    kind: BrassKind,
    sample_rate: f64,
    voices: [BrassVoice; NUM_VOICES],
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

impl BrassInstrument {
    /// Construct a physical brass instrument of the requested `kind` at `sample_rate` Hz.
    pub fn new(kind: BrassKind, sample_rate: f32) -> Self {
        Self::with_variation(kind, sample_rate, 0)
    }

    /// One individual instrument: a non-zero `variation` gives it its own bell and shell
    /// resonances and its own player (breath, embouchure, attacks); `0` is the reference
    /// instrument [`BrassInstrument::new`] builds. Tuning stays exact either way.
    pub fn with_variation(kind: BrassKind, sample_rate: f32, variation: u64) -> Self {
        let fs = clamp_sample_rate(f64::from(sample_rate));
        let params = BrassParams::for_kind(kind).varied(variation);
        let seed_base = match kind {
            BrassKind::Trumpet => 0x5452_5054_0001_u64,
            BrassKind::FrenchHorn => 0x484f_524e_0002_u64,
            BrassKind::Trombone => 0x5442_4e45_0003_u64,
            BrassKind::Tuba => 0x5455_4241_0004_u64,
        };
        let voices = std::array::from_fn(|i| {
            let seed = seed_base.wrapping_add((i as u64 + 1) * 0x2545_f491);
            let seed = seed ^ variation.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            BrassVoice::new(fs, params, seed)
        });
        let mic = StereoMicSource::new(fs, MicArrayPreset::Ortf, false, params.mic_pos, 4.0);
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
            kind,
            sample_rate: fs,
            voices,
            mic,
            room,
            vib_lfo: QuadLfo::new(fs, 5.0, 0.0),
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

    /// Construct a physical Trumpet (`E3..=C6`).
    pub fn trumpet(sample_rate: f32) -> Self {
        Self::new(BrassKind::Trumpet, sample_rate)
    }

    /// Construct a physical French Horn (`F2..=F5`).
    pub fn french_horn(sample_rate: f32) -> Self {
        Self::new(BrassKind::FrenchHorn, sample_rate)
    }

    /// Construct a physical Trombone (`E2..=Bb4`).
    pub fn trombone(sample_rate: f32) -> Self {
        Self::new(BrassKind::Trombone, sample_rate)
    }

    /// Construct a physical Tuba (`D1..=F4`).
    pub fn tuba(sample_rate: f32) -> Self {
        Self::new(BrassKind::Tuba, sample_rate)
    }

    /// Which brass instrument kind this instance models.
    #[inline]
    pub fn kind(&self) -> BrassKind {
        self.kind
    }

    /// Adjust the shared stereo chamber room wet mix (`0.0..=1.0`).
    pub fn set_room_mix(&mut self, wet_mix: f64) {
        self.room.set_mix(wet_mix);
    }
}

/// Convenience constructor for a physical Trumpet (`E3..=C6`).
pub fn trumpet(sample_rate: f32) -> BrassInstrument {
    BrassInstrument::trumpet(sample_rate)
}

/// Convenience constructor for a physical French Horn (`F2..=F5`).
pub fn french_horn(sample_rate: f32) -> BrassInstrument {
    BrassInstrument::french_horn(sample_rate)
}

/// Convenience constructor for a physical Trombone (`E2..=Bb4`).
pub fn trombone(sample_rate: f32) -> BrassInstrument {
    BrassInstrument::trombone(sample_rate)
}

/// Convenience constructor for a physical Tuba (`D1..=F4`).
pub fn tuba(sample_rate: f32) -> BrassInstrument {
    BrassInstrument::tuba(sample_rate)
}

impl PhysInstrument for BrassInstrument {
    fn name(&self) -> &str {
        self.kind.name()
    }

    fn sample_rate(&self) -> f32 {
        self.sample_rate as f32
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
        let idx = select_voice_slot(&active, &releasing, &notes, &ages, note);
        self.voice_counter = self.voice_counter.wrapping_add(1);
        let pitch_mult = 2.0_f64.powf(self.pitch_bend_smooth / 12.0);
        self.voices[idx].note_on(note, velocity, self.voice_counter, pitch_mult, self.brightness_smooth);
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

            let mut mono = 0.0;
            for v in &mut self.voices {
                if v.active {
                    mono += v.step(
                        pitch_mult,
                        vib,
                        self.mod_depth,
                        self.brightness_smooth,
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
