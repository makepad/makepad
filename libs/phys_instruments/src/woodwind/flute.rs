//! Physical-modeling air-jet woodwinds: Nordic Willow Flute (*Pajupilli* /
//! overtone flute) and Concert Flute.
//!
//! # Credit & Attribution
//! The inclusion of a first-class physical Nordic Willow Flute (*Pajupilli*)
//! alongside the Concert Flute is directly inspired by **Jyrki Alakuijala**'s
//! `pajupilli` simulated-instrument work. All DSP and equations here are
//! clean-room original Rust (`MIT OR Apache-2.0`) derived from textbook
//! flue/flute acoustics: Verge–Fabre–Hirschberg (1994–1997), Coltman (1968),
//! Fletcher & Rossing, and Julius O. Smith III (*Physical Audio Signal
//! Processing*).
//!
//! # Physics Summary
//! - **Jet Hydrodynamics (`2x` oversampled at 44.1/48 kHz for strict SR
//!   invariance & alias suppression):** Breath pressure `p_m(t)` accelerates an
//!   air jet across the flue-to-labium window (`tau_j = W / (0.40 * U_j)`),
//!   modeled with a 4-point cubic Lagrange delay line, a 0-degree phase
//!   Strouhal shear-layer receptivity bandpass (`RbjBandpass`), and an
//!   overflow-safe antiderivative-antialiased labium dipole saturator
//!   (`Adaa1Tanh`) with controlled offset asymmetry `y_0`.
//! - **Bore Waveguide:** Split bidirectional cylindrical `f64` waveguide with
//!   strictly passive 2-stage viscothermal wall loss (`PassiveLoss`), exact
//!   open-end Levine–Schwinger radiation reflection (`-LPF` reflected,
//!   complementary `HPF` radiated), and continuous distal end-stop (`Stopped`)
//!   for the *Pajupilli* (interpolating from open full-harmonic series to
//!   stopped odd-harmonic series an octave lower!).
//! - **Overblowing (*Pajupilli* Mode):** Because a willow flute has a fixed
//!   fipple window `W`, sweeping `PhysControl::Breath` shrinks convective jet
//!   delay `tau_j`, naturally locking the limit cycle onto harmonics 1..6 (open)
//!   or odd harmonics 1, 3, 5, 7 (stopped).

use std::f64::consts::{PI, TAU};

use makepad_phys_dsp::{
    clamp_sample_rate, flush_denormal, one_pole_coeff, oversample_factor, sanitize, sanitize_f32,
    soft_clip_c1, Adaa1Tanh, DcBlocker, FracDelay, HalfBandDecimator2x, HalfBandDecimator4x,
    MicArrayPreset, NoiseGen, OnePoleLp, PassiveLoss, RbjBandpass, RoomFdn, RoomFdnConfig, SlowDrift,
    StereoMicSource, ThiranOrder,
};

use crate::woodwind::{select_voice_slot, QuadLfo};
use crate::{midi_to_hz, velocity_norm, PhysControl, PhysInstrument};

const NUM_VOICES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FluteKind {
    Willow,
    Concert,
}

#[derive(Clone, Copy, Debug)]
struct FluteParams {
    kind: FluteKind,
    min_hz: f64,
    mouth_refl: f64,
    end_open_gain: f64,
    end_closed_gain: f64,
    rad_cutoff_hz: f64,
    closed_cutoff_hz: f64,
    wall_b1: f64,
    wall_b2: f64,
    wall_b3: f64,
    jet_q: f64,
    labium_offset_base: f64,
    noise_gain: f64,
    chiff_gain: f64,
    noise_bp_hz: f64,
    noise_bp_q: f64,
    output_gain: f64,
    /// Radiated-level governor reference (0 disables it).
    level_ref: f64,
    /// Turbulence growth with jet speed (`1 + air_gain * air`).
    air_gain: f64,
    /// Fraction of the embouchure drive removed on the top notes.
    top_soften: f64,
    /// Embouchure turbulence radiated straight to the room (hiss that does not
    /// pass the bore), relative to the jet's breath.
    air_rad_gain: f64,
    /// Jet speed (Hz) where the top-register rolloff starts, the span to its
    /// full effect, and its cutoff there: high notes carry fewer strong upper
    /// harmonics and more air.
    top_lo_hz: f64,
    top_span_hz: f64,
    top_cut_hz: f64,
    /// Slow breath-pressure drift (fraction of the breath) and embouchure drift.
    drift_depth: f64,
    lip_drift: f64,
    /// Extra radiated hiss at full top-register rolloff (the air that stays).
    top_air_gain: f64,
    /// The player adds a delayed, irregular vibrato of their own.
    player_vibrato: bool,
    mic_pos: [f64; 3],
}

/// One flute's own small physical differences (`variation != 0`): its wall
/// loss, radiation, jet and breath noise, never its tuning.
fn individual_params(mut p: FluteParams, variation: u64) -> FluteParams {
    if variation == 0 {
        return p;
    }
    let mut rng = NoiseGen::new(variation ^ 0x464c_5554_4549_4e44);
    let mut r = move || 2.0 * rng.next_f64() - 1.0;
    p.rad_cutoff_hz *= 1.0 + 0.02 * r();
    p.end_open_gain = (p.end_open_gain + 0.001 * r()).clamp(0.9, 0.995);
    p.noise_gain *= 10f64.powf(1.0 * r() / 20.0);
    p.air_rad_gain *= 10f64.powf(1.0 * r() / 20.0);
    p.output_gain *= 10f64.powf(0.5 * r() / 20.0);
    p
}

impl FluteParams {
    const fn willow() -> Self {
        Self {
            kind: FluteKind::Willow,
            min_hz: 110.0, // Supports down to D3 stopped + pitch-bend headroom
            mouth_refl: 0.78,
            end_open_gain: 0.966,
            end_closed_gain: 0.976,
            rad_cutoff_hz: 5200.0,
            closed_cutoff_hz: 9500.0,
            wall_b1: 1.4,
            wall_b2: 2.0e-3,
            wall_b3: 2.2e-7,
            jet_q: 3.10,
            labium_offset_base: 0.13,
            noise_gain: 0.018,
            chiff_gain: 0.055,
            noise_bp_hz: 2800.0,
            noise_bp_q: 1.25,
            output_gain: 0.43,
            level_ref: 0.25,
            air_gain: 1.2,
            top_soften: 0.0,
            air_rad_gain: 0.023,
            top_lo_hz: 520.0,
            top_span_hz: 420.0,
            top_cut_hz: 3600.0,
            drift_depth: 0.07,
            lip_drift: 0.10,
            top_air_gain: 2.5,
            player_vibrato: false,
            mic_pos: [-0.28, 1.45, 0.12],
        }
    }

    const fn concert() -> Self {
        Self {
            kind: FluteKind::Concert,
            min_hz: 160.0, // Supports C4 down through -12st pitch bend
            mouth_refl: 0.79,
            end_open_gain: 0.968,
            end_closed_gain: 0.976,
            rad_cutoff_hz: 6200.0,
            closed_cutoff_hz: 9500.0,
            wall_b1: 1.1,
            wall_b2: 1.6e-3,
            wall_b3: 1.6e-7,
            jet_q: 3.15,
            labium_offset_base: 0.11,
            noise_gain: 0.015,
            chiff_gain: 0.045,
            noise_bp_hz: 3400.0,
            noise_bp_q: 1.20,
            output_gain: 0.253,
            level_ref: 0.0,
            air_gain: 1.7,
            top_soften: 0.22,
            air_rad_gain: 0.044,
            top_lo_hz: 800.0,
            top_span_hz: 500.0,
            top_cut_hz: 3000.0,
            drift_depth: 0.06,
            lip_drift: 0.12,
            top_air_gain: 1.0,
            player_vibrato: true,
            mic_pos: [-0.35, 1.55, 0.10],
        }
    }
}

/// Exact phase lead (in radians) of `DcBlocker` (`H(z) = g*(1 - z^-1)/(1 - r z^-1)`).
#[inline]
fn dc_blocker_phase_lead(sample_rate: f64, fc: f64, omega: f64) -> f64 {
    let r = (-TAU * fc.clamp(0.5, 0.25 * sample_rate) / sample_rate)
        .exp()
        .clamp(0.0, 0.99999);
    let cw = omega.cos();
    let sw = -omega.sin();
    let nr = 1.0 - cw;
    let ni = -sw;
    let dr = 1.0 - r * cw;
    let di = -r * sw;
    let re = nr * dr + ni * di;
    let im = ni * dr - nr * di;
    im.atan2(re)
}

/// Finger-covered distal end: a lossless first-order allpass reflection that is
/// an open end (`-1`) below its corner and a closed end (`+1`) above it, like
/// the inertance of a partly covered hole. Sliding the corner down moves the
/// end continuously from open to closed with no reflection null in between.
#[derive(Clone, Copy, Debug)]
struct EndAllpass {
    c: f64,
    z: f64,
}

impl EndAllpass {
    const C_MAX: f64 = 0.999_999;

    /// Corner as `k = tan(pi * fc / fs)`: `H(z) = (c - z^-1) / (1 - c z^-1)`.
    fn set_corner(&mut self, k: f64) {
        self.c = ((1.0 - k) / (1.0 + k)).clamp(-Self::C_MAX, Self::C_MAX);
    }

    /// Effective `k` of the (clamped) coefficient.
    fn corner(&self) -> f64 {
        (1.0 - self.c) / (1.0 + self.c)
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.c * x + self.z;
        self.z = -x + self.c * y;
        y
    }
}

#[derive(Clone, Debug)]
struct FluteVoice {
    sample_rate: f64,
    os: usize,
    fs_int: f64,
    params: FluteParams,
    bore_fwd: FracDelay,
    bore_bwd: FracDelay,
    jet_delay: FracDelay,
    wall_loss: PassiveLoss,
    end_open_lp: OnePoleLp,
    end_closed_lp: OnePoleLp,
    end_ap: EndAllpass,
    mouth_dc: DcBlocker,
    src_dc: DcBlocker,
    jet_bp: RbjBandpass,
    jet_sat: Adaa1Tanh,
    noise_bp: RbjBandpass,
    mouth_rad_hp: OnePoleLp,
    out_dc: DcBlocker,
    dec2: HalfBandDecimator2x,
    dec4: HalfBandDecimator4x,
    rng: NoiseGen,

    // Voice musical state
    active: bool,
    held: bool,
    releasing: bool,
    note: u8,
    age: u64,
    base_hz: f64,
    vel_norm: f64,

    // Envelopes & smoothers (updated per sample for chunk invariance)
    breath_env: f64,
    breath_jet_smooth: f64,
    chiff_env: f64,
    attack_boost: f64,
    stopped_smooth: f64,
    delay_fwd: f64,
    delay_bwd: f64,
    jet_delay_samples: f64,
    /// Where the jet delay glides to (a re-tongued note moves the jet's mode).
    jet_delay_target: f64,
    last_tuned_hz: f64,
    last_jet_hz: f64,
    last_stopped: f64,
    env_rms: f64,
    /// Raw (pre-gain) output power envelope and the governor gain on it.
    level_pow: f64,
    /// Fast power estimate that catches an attack burst before the slow one.
    level_fast: f64,
    level_gain: f64,
    wall_hz: f64,
    /// Jet-speed airiness `0..=1` (turbulence grows with jet speed).
    air: f64,
    top: f64,
    /// Top-register rolloff engagement `0..=1`.
    cut: f64,
    /// Lagged vibrato phase for the amplitude vibrato (airflow lags the lip).
    vib_lag: f64,
    tick: u32,

    // The player: slow breath and lip drift, the delayed vibrato, per-note draws.
    air_bp: RbjBandpass,
    top_lp: [OnePoleLp; 2],
    breath_drift: SlowDrift,
    lip_drift: SlowDrift,
    vib_rate_drift: SlowDrift,
    vib_depth_drift: SlowDrift,
    breath_wobble: f64,
    lip_wobble: f64,
    wobble_target: [f64; 4],
    vib_phase: f64,
    note_time: f64,
    vib_onset: f64,
    note_rng: NoiseGen,
}

impl FluteVoice {
    fn new(sample_rate: f64, params: FluteParams, seed: u64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let os = oversample_factor(fs, 96_000.0);
        let fs_int = fs * (os as f64);

        let max_half_bore = ((fs_int / params.min_hz) * 0.65).ceil() as usize + 16;
        let max_jet = ((fs_int / params.min_hz) * 0.85).ceil() as usize + 16;

        let mut v = Self {
            sample_rate: fs,
            os,
            fs_int,
            params,
            bore_fwd: FracDelay::new(max_half_bore, ThiranOrder::Order1),
            bore_bwd: FracDelay::new(max_half_bore, ThiranOrder::Order1),
            jet_delay: FracDelay::new(max_jet, ThiranOrder::Order1),
            wall_loss: PassiveLoss::fit(fs_int, 440.0, params.wall_b1, params.wall_b2, params.wall_b3),
            end_open_lp: OnePoleLp::new(fs_int, params.rad_cutoff_hz),
            end_closed_lp: OnePoleLp::new(fs_int, params.closed_cutoff_hz),
            end_ap: EndAllpass { c: -EndAllpass::C_MAX, z: 0.0 },
            mouth_dc: DcBlocker::new(fs_int, 16.0),
            src_dc: DcBlocker::new(fs_int, 16.0),
            jet_bp: RbjBandpass::new(fs_int, 440.0, params.jet_q),
            jet_sat: Adaa1Tanh::new(),
            noise_bp: RbjBandpass::new(fs_int, params.noise_bp_hz, params.noise_bp_q),
            mouth_rad_hp: OnePoleLp::new(fs_int, 1400.0),
            out_dc: DcBlocker::new(fs, 20.0),
            dec2: HalfBandDecimator2x::new(),
            dec4: HalfBandDecimator4x::new(),
            rng: NoiseGen::new(seed),
            active: false,
            held: false,
            releasing: false,
            note: 69,
            age: 0,
            base_hz: 440.0,
            vel_norm: 0.7,
            breath_env: 0.0,
            breath_jet_smooth: 0.12,
            chiff_env: 0.0,
            attack_boost: 0.0,
            stopped_smooth: 0.0,
            delay_fwd: 80.0,
            delay_bwd: 80.0,
            jet_delay_samples: 40.0,
            jet_delay_target: 40.0,
            last_tuned_hz: 0.0,
            last_jet_hz: 0.0,
            last_stopped: -1.0,
            env_rms: 0.0,
            level_pow: 0.0,
            level_fast: 0.0,
            level_gain: 1.0,
            wall_hz: 440.0,
            air: 0.0,
            top: 0.0,
            cut: 0.0,
            vib_lag: 0.0,
            tick: 0,
            air_bp: RbjBandpass::new(fs, 3500.0, 0.7),
            top_lp: [OnePoleLp::new(fs, Self::TOP_OPEN_HZ), OnePoleLp::new(fs, Self::TOP_OPEN_HZ)],
            breath_drift: SlowDrift::new(seed ^ 0xb7e1, fs / 32.0, 0.2, 6.0),
            lip_drift: SlowDrift::new(seed ^ 0x1f83, fs / 32.0, 0.15, 2.5),
            vib_rate_drift: SlowDrift::new(seed ^ 0x6a09, fs / 32.0, 0.1, 1.2),
            vib_depth_drift: SlowDrift::new(seed ^ 0xbb67, fs / 32.0, 0.1, 1.2),
            breath_wobble: 0.0,
            lip_wobble: 0.0,
            wobble_target: [0.0; 4],
            vib_phase: 0.0,
            note_time: 0.0,
            vib_onset: 0.28,
            note_rng: NoiseGen::new(seed ^ 0x3c6e),
        };
        v.update_bore_tuning(440.0, 0.0);
        v.update_jet_tuning(440.0);
        v.jet_delay_samples = v.jet_delay_target;
        v
    }

    fn note_on(
        &mut self,
        note: u8,
        velocity: u8,
        age: u64,
        stopped: f64,
        pitch_mult: f64,
        breath: Option<f64>,
    ) {
        // A voice that still sounds (held or releasing) is re-articulated in
        // place: its bore energy, end position and filters carry on, so a
        // quick re-tongue neither cuts the tail nor ticks.
        let sounding = self.active;
        self.active = true;
        self.held = true;
        self.releasing = false;
        self.note = note;
        self.age = age;
        self.base_hz = midi_to_hz(note).clamp(self.params.min_hz, 0.28 * self.sample_rate);
        self.vel_norm = velocity_norm(velocity).clamp(0.05, 1.0);

        // Each note is its own breath: its puff, its vibrato onset and phase.
        let draws = [self.note_rng.next_f64(), self.note_rng.next_f64(), self.note_rng.next_f64()];
        self.note_time = 0.0;
        self.vib_onset = 0.28 + 0.07 * draws[1];
        self.vib_phase = std::f64::consts::PI * (1.0 + draws[2]);
        if !sounding {
            let seed = self.note_rng.next_u64();
            self.breath_drift.reseed(seed);
            self.lip_drift.reseed(seed ^ 0x9e37_79b9);
            self.stopped_smooth = stopped.clamp(0.0, 1.0);
            self.clear_waveguide();
            self.breath_env = 0.0;
            self.level_pow = 0.0;
            self.level_fast = 0.0;
            self.level_gain = 0.4;
        }
        // The jet starts at the commanded breath so the note speaks its own
        // partial from the first sample instead of gliding through lower ones.
        if let Some(b) = breath {
            self.breath_jet_smooth = b.clamp(0.0, 1.0);
        } else if !sounding {
            self.breath_jet_smooth = 0.10;
        }
        let f_tube = (self.base_hz * pitch_mult).clamp(self.params.min_hz, 0.30 * self.sample_rate);
        // Longer low-register air columns need a fuller initial breath puff so
        // D4/C4 speak briskly (< 95 ms) while high notes stay comfortably >= 18 ms.
        let low_boost = (580.0 / f_tube).clamp(0.50, 3.0);
        // A re-tongued note on a sounding bore needs no extra puff to start it.
        let retongue = (if sounding { Self::RETONGUE_BOOST } else { 1.0 }) * (1.0 + 0.15 * draws[0]);
        self.chiff_env = (0.54 + 0.54 * self.vel_norm) * low_boost * retongue;
        self.attack_boost = 0.56 * low_boost * retongue;
        self.env_rms = self.env_rms.max(1e-3);
        if !sounding || (f_tube - self.wall_hz).abs() > 1e-9 {
            self.wall_loss = PassiveLoss::fit(
                self.fs_int,
                f_tube,
                self.params.wall_b1,
                self.params.wall_b2,
                self.params.wall_b3,
            );
            self.wall_hz = f_tube;
        }
        self.last_tuned_hz = 0.0;
        self.last_jet_hz = 0.0;
        self.last_stopped = -1.0;
        self.update_bore_tuning(f_tube, self.stopped_smooth);
        let f_jet = if self.params.kind == FluteKind::Willow {
            self.willow_jet_hz(f_tube, self.stopped_smooth, breath.map(|_| self.breath_jet_smooth))
        } else {
            f_tube
        };
        self.update_jet_tuning(f_jet);
        if !sounding {
            self.jet_delay_samples = self.jet_delay_target;
        }
    }

    /// Willow jet frequency. With a breath control the jet speed `U_j(b)` sets
    /// it, independent of the finger: 0.72x to 6.1x the open fundamental.
    /// Covering the end sinks every mode of the bore (the jet's mode `m` by
    /// `atan(m tan(pi s / 2)) / pi` of a fundamental, half a fundamental when
    /// stopped), so the jet keeps its mode through the closure and the same
    /// breath speaks the partial half a fundamental lower. Without a breath
    /// control the jet sits on the sounding fundamental.
    fn willow_jet_hz(&self, f_tube: f64, stopped: f64, breath: Option<f64>) -> f64 {
        let Some(bj) = breath else {
            return f_tube * (1.0 - 0.5 * stopped);
        };
        let mode = 0.72 + 5.38 * bj.powf(1.18);
        let sink = (mode * (0.5 * PI * stopped).tan()).atan() / PI;
        f_tube * (mode - sink)
    }

    fn release(&mut self) {
        self.held = false;
        self.releasing = true;
    }

    fn clear_waveguide(&mut self) {
        self.bore_fwd.clear();
        self.bore_bwd.clear();
        self.jet_delay.clear();
        self.wall_loss.clear();
        self.end_open_lp.clear();
        self.end_closed_lp.clear();
        self.end_ap.z = 0.0;
        self.mouth_dc.clear();
        self.src_dc.clear();
        self.jet_bp.clear();
        self.jet_sat.clear();
        self.noise_bp.clear();
        self.air_bp.clear();
        self.top_lp[0].clear();
        self.top_lp[1].clear();
        self.mouth_rad_hp.clear();
        self.out_dc.clear();
        self.dec2.clear();
        self.dec4.clear();
    }

    const LEVEL_RATIO: f64 = 0.9;

    /// Rolloff cutoff of the top-register filter when it is not engaged.
    const TOP_OPEN_HZ: f64 = 20_000.0;

    /// Player vibrato: pitch swing (semitones), breath swing (fraction), mean
    /// rate (Hz) and the time its depth takes to grow in.
    const VIBRATO_PITCH_ST: f64 = 0.02;
    const VIBRATO_BREATH: f64 = 0.07;
    const VIBRATO_HZ: f64 = 5.2;
    const VIBRATO_GROW: f64 = 0.4;

    /// Share of the attack puff a re-tongued, still sounding bore gets.
    const RETONGUE_BOOST: f64 = 0.4;

    /// Time constant of a finger covering or uncovering the end.
    const FINGER_TAU: f64 = 0.012;

    /// Time constant of the jet's flight time following a new jet speed.
    const JET_SLEW_TAU: f64 = 0.006;

    /// Dynamics at which the governor target is `level_ref`, and how fast it
    /// grows with them.
    const LEVEL_DYN_REF: f64 = 0.7;
    const LEVEL_DYN_EXP: f64 = 1.3;

    /// Radiated level, relative to the governor target, above which the fast
    /// path pulls the gain down at once (an attack burst on a loud partial).
    const LEVEL_CEIL: f64 = 1.1;

    /// Fraction of the target power at which the level governor starts.
    const LEVEL_ARM: f64 = 0.01;

    /// Finger coverage below which the end is the plain open end.
    const END_OPEN_EPS: f64 = 1e-5;

    fn update_bore_tuning(&mut self, f_tube: f64, stopped: f64) {
        let f_tube = f_tube.clamp(self.params.min_hz, 0.30 * self.sample_rate);
        let s = stopped.clamp(0.0, 1.0);
        let f_ref = f_tube * (1.0 - 0.5 * s);
        let omega = TAU * f_ref / self.fs_int;

        let tau_loss = self.wall_loss.phase_delay(omega);
        let tau_open = self.end_open_lp.phase_delay(omega);
        let tau_closed = self.end_closed_lp.phase_delay(omega);
        let tau_end = (1.0 - s) * tau_open + s * tau_closed;

        // The covered end's corner puts a phase `theta` of 0 (open) to pi
        // (closed) on the reflection at the sounding pitch; the bore delay
        // makes up the rest of the period so the pitch glides f -> f/2 with s.
        let theta = if s > Self::END_OPEN_EPS {
            let half_w = (0.5 * omega).tan();
            self.end_ap.set_corner(half_w / (0.5 * PI * s).tan().max(1e-12));
            2.0 * (half_w / self.end_ap.corner()).atan()
        } else {
            0.0
        };

        let total_delay = (self.fs_int / f_ref) * (1.0 - theta / TAU) - tau_loss - tau_end;
        let max_half = (self.bore_fwd.max_delay().saturating_sub(4)) as f64;
        let half = (0.5 * total_delay).clamp(2.0, max_half);
        self.delay_fwd = half;
        self.delay_bwd = half;
        self.last_tuned_hz = f_tube;
        self.last_stopped = s;
    }

    fn update_jet_tuning(&mut self, f_jet: f64) {
        let f_jet = f_jet.clamp(0.5 * self.params.min_hz, 0.30 * self.fs_int);
        let omega = TAU * f_jet / self.fs_int;
        let lead_m = dc_blocker_phase_lead(self.fs_int, 16.0, omega);
        let lead_s = dc_blocker_phase_lead(self.fs_int, 16.0, omega);
        // Account for exact ADAA1 0.5-sample group delay and dual DC-blocker phase leads.
        let d_jet = (PI + lead_m + lead_s) / omega - 0.5;
        let max_jet = (self.jet_delay.max_delay().saturating_sub(4)) as f64;
        self.jet_delay_target = d_jet.clamp(1.2, max_jet);
        self.jet_bp.set_params(self.fs_int, f_jet, self.params.jet_q);
        // Shear-layer turbulence is centred on the jet's edge-tone harmonics, so
        // it brightens and grows with jet speed.
        let noise_hz = self.params.noise_bp_hz.max(2.4 * f_jet).min(8000.0);
        self.noise_bp.set_params(self.fs_int, noise_hz, self.params.noise_bp_q);
        // Radiated hiss spans the jet's edge-tone region, broader than the bore noise.
        self.air_bp.set_params(self.sample_rate, (2.2 * f_jet).clamp(2500.0, 6000.0), 0.7);
        self.air = ((f_jet - 500.0) / 2000.0).clamp(0.0, 1.0);
        self.top = ((f_jet - 900.0) / 500.0).clamp(0.0, 1.0);
        self.cut = ((f_jet - self.params.top_lo_hz) / self.params.top_span_hz).clamp(0.0, 1.0);
        let fc = Self::TOP_OPEN_HZ * (self.params.top_cut_hz / Self::TOP_OPEN_HZ).powf(self.cut);
        for lp in &mut self.top_lp {
            lp.set_cutoff(self.sample_rate, fc);
        }
        self.last_jet_hz = f_jet;
    }

    #[inline]
    fn step_internal(
        &mut self,
        drive: f64,
        p_scale: f64,
        y0: f64,
        noise_lvl: f64,
        sr_noise_scale: f64,
    ) -> f64 {
        let raw_noise = self.rng.next_f64() * sr_noise_scale;
        let turb_noise = self.noise_bp.process(raw_noise);

        let p_end_in = self.bore_fwd.read_lagrange_before_push(self.delay_fwd);
        let p_mouth_in_raw = self.bore_bwd.read_lagrange_before_push(self.delay_bwd);
        let p_mouth_in = self.wall_loss.process(p_mouth_in_raw);

        let open_lp = self.end_open_lp.process(p_end_in);
        let closed_lp = self.end_closed_lp.process(p_end_in);
        let p_end_open_refl = -self.params.end_open_gain * open_lp;
        let s = self.stopped_smooth;
        let p_end_refl = if s > Self::END_OPEN_EPS {
            let gain = (1.0 - s) * self.params.end_open_gain + s * self.params.end_closed_gain;
            gain * self.end_ap.process((1.0 - s) * open_lp + s * closed_lp)
        } else {
            self.end_ap.z = 0.0;
            p_end_open_refl
        };

        let y_end_rad = (1.0 - s) * (p_end_in + p_end_open_refl);

        let v_mouth = self.mouth_dc.process(p_mouth_in);
        let jet_rec = self.jet_bp.process(v_mouth);
        let eta = self.jet_delay.process_lagrange(jet_rec, self.jet_delay_samples);

        let sat_val = self.jet_sat.process(drive * eta - y0) - (-y0).tanh();
        let dp_src = self.src_dc.process(p_scale * sat_val);
        let p_noise = noise_lvl * turb_noise;

        let p_mouth_out = (-self.params.mouth_refl * p_mouth_in) + dp_src + p_noise;
        self.bore_fwd.push(p_mouth_out);
        self.bore_bwd.push(p_end_refl);

        // Embouchure hole radiates as an acoustic volume-velocity monopole (p+ - p-),
        // NOT pressure (p+ + p- is a pressure node at the open mouth!).
        let mouth_flow = p_mouth_out - p_mouth_in;
        let mouth_rad = mouth_flow - self.mouth_rad_hp.process(mouth_flow);
        let mouth_weight = 0.34 + 0.56 * s;
        y_end_rad + mouth_weight * mouth_rad
    }

    #[inline]
    fn step(
        &mut self,
        pitch_mult: f64,
        mod_val: f64,
        mod_depth: f64,
        brightness: f64,
        breath_override: Option<f64>,
        stopped_target: f64,
        soft: f64,
    ) -> f64 {
        if !self.active {
            return 0.0;
        }

        let dt = 1.0 / self.sample_rate;

        self.note_time += dt;
        if self.tick & 31 == 0 {
            self.wobble_target = [
                self.breath_drift.tick(),
                self.lip_drift.tick(),
                self.vib_rate_drift.tick(),
                self.vib_depth_drift.tick(),
            ];
        }
        let wobble_c = one_pole_coeff(dt, 0.012);
        self.breath_wobble += wobble_c * (self.wobble_target[0] - self.breath_wobble);
        self.lip_wobble += wobble_c * (self.wobble_target[1] - self.lip_wobble);
        let (vib_st, vib_air) = if self.params.player_vibrato {
            let grow = ((self.note_time - self.vib_onset) / Self::VIBRATO_GROW).clamp(0.0, 1.0);
            let depth = grow * grow * (3.0 - 2.0 * grow) * (1.0 + 0.25 * self.wobble_target[3]).clamp(0.3, 1.6)
                * (1.0 - 0.6 * mod_depth);
            self.vib_phase += TAU * Self::VIBRATO_HZ * (1.0 + 0.06 * self.wobble_target[2]) * dt;
            if self.vib_phase > TAU {
                self.vib_phase -= TAU;
            }
            (
                Self::VIBRATO_PITCH_ST * depth * self.vib_phase.sin(),
                Self::VIBRATO_BREATH * depth * (self.vib_phase - 0.7).sin(),
            )
        } else {
            (0.0, 0.0)
        };

        let stop_coeff = one_pole_coeff(dt, Self::FINGER_TAU);
        let stop_tgt = if self.params.kind == FluteKind::Willow {
            stopped_target.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.stopped_smooth += stop_coeff * (stop_tgt - self.stopped_smooth);

        let vib_pitch = 2.0_f64.powf((mod_val * mod_depth * 0.18 + vib_st) / 12.0);
        let f_tube = (self.base_hz * pitch_mult * vib_pitch)
            .clamp(self.params.min_hz, 0.30 * self.sample_rate);

        if (f_tube - self.last_tuned_hz).abs() > 1e-4 * f_tube
            || (self.stopped_smooth - self.last_stopped).abs() > 1e-4
        {
            self.update_bore_tuning(f_tube, self.stopped_smooth);
        }

        let target_breath = if self.releasing {
            0.0
        } else if let Some(b) = breath_override {
            b.clamp(0.0, 1.0)
        } else {
            let v = self.vel_norm;
            (0.18 + 0.82 * v) * (1.0 - 0.15 * soft)
        };

        // Smooth 17-20 ms breath attack (fast across full compass yet never < 15 ms!) and 40 ms release.
        let atk_tau = 0.020 - 0.003 * self.vel_norm;
        let rel_tau = 0.065;
        let env_coeff = if target_breath > self.breath_env {
            one_pole_coeff(dt, atk_tau)
        } else {
            one_pole_coeff(dt, rel_tau)
        };
        self.breath_env += env_coeff * (target_breath - self.breath_env);

        self.chiff_env *= (-dt / 0.015).exp();
        self.attack_boost *= (-dt / 0.032).exp();

        self.vib_lag += one_pole_coeff(dt, 0.030) * (mod_val - self.vib_lag);
        let vib_breath = 1.0 + 0.10 * mod_depth * self.vib_lag + vib_air;
        let drift = 1.0 + self.params.drift_depth * self.breath_wobble;
        let breath_eff = (self.breath_env * vib_breath * drift).clamp(0.0, 1.25);
        let lip = 1.0 + self.params.lip_drift * self.lip_wobble;

        let f_fund = if self.params.kind == FluteKind::Willow {
            f_tube * (1.0 - 0.5 * self.stopped_smooth)
        } else {
            f_tube
        };
        let f_jet = if self.params.kind == FluteKind::Willow {
            let bj = breath_override.map(|b_ctrl| {
                if !self.releasing {
                    let jet_c = one_pole_coeff(dt, 0.010);
                    self.breath_jet_smooth += jet_c * (b_ctrl.clamp(0.0, 1.0) - self.breath_jet_smooth);
                }
                self.breath_jet_smooth
            });
            self.willow_jet_hz(f_tube, self.stopped_smooth, bj)
        } else {
            f_fund
        };

        if (f_jet - self.last_jet_hz).abs() > 2e-4 * f_jet {
            self.update_jet_tuning(f_jet);
        }
        self.jet_delay_samples +=
            one_pole_coeff(dt, Self::JET_SLEW_TAU) * (self.jet_delay_target - self.jet_delay_samples);

        let gate = (breath_eff / 0.04).clamp(0.0, 1.0);
        let bright_trim = 0.72 + 0.56 * brightness.clamp(0.0, 1.0);

        let (drive, p_scale, y0) = if self.params.kind == FluteKind::Willow && breath_override.is_some() {
            let b_lvl = (0.35 + 0.65 * breath_eff).clamp(0.0, 1.25);
            let boost = 1.0 + self.attack_boost;
            let k_drive = (0.72 + 0.40 * b_lvl) * boost * gate;
            let p_sc = (0.38 + 0.44 * b_lvl) * gate;
            let drv = (k_drive / p_sc.max(0.1)).clamp(0.5, 4.2);
            let offset = self.params.labium_offset_base * (0.85 + 0.45 * b_lvl) * bright_trim * lip;
            (drv, p_sc, offset.clamp(0.03, 0.40))
        } else {
            let dyn_lvl = breath_eff.clamp(0.0, 1.15);
            let boost = 1.0 + self.attack_boost * (1.20 - 0.45 * self.vel_norm);
            let p_sc = (0.14 + 0.72 * dyn_lvl.powf(1.25))
                * (1.0 + 0.45 * self.attack_boost)
                * (1.0 - self.params.top_soften * self.top)
                * gate;
            let k_target = (0.56 + 0.62 * dyn_lvl.powf(1.15) * (0.85 + 0.25 * brightness)) * boost * gate;
            let drv = (k_target / p_sc.max(0.08)).clamp(0.4, 7.2);
            let offset = (self.params.labium_offset_base * (0.45 + 1.15 * dyn_lvl) * bright_trim * lip)
                .clamp(0.02, 0.42);
            (drv, p_sc, offset)
        };

        let noise_lvl = self.params.noise_gain
            * breath_eff.powf(1.5)
            * bright_trim
            * (1.0 + self.params.air_gain * self.air)
            + self.params.chiff_gain * self.chiff_env * gate;
        let air_lvl = self.params.air_rad_gain
            * breath_eff.powf(0.9)
            * bright_trim
            * (1.0 + self.params.air_gain * self.air + self.params.top_air_gain * self.cut)
            * gate;
        let sr_noise_scale = (self.fs_int / 48_000.0).sqrt();

        let decimated = match self.os {
            1 => self.step_internal(drive, p_scale, y0, noise_lvl, sr_noise_scale),
            2 => {
                let s0 = self.step_internal(drive, p_scale, y0, noise_lvl, sr_noise_scale);
                let s1 = self.step_internal(drive, p_scale, y0, noise_lvl, sr_noise_scale);
                self.dec2.decimate(s0, s1)
            }
            _ => {
                let s0 = self.step_internal(drive, p_scale, y0, noise_lvl, sr_noise_scale);
                let s1 = self.step_internal(drive, p_scale, y0, noise_lvl, sr_noise_scale);
                let s2 = self.step_internal(drive, p_scale, y0, noise_lvl, sr_noise_scale);
                let s3 = self.step_internal(drive, p_scale, y0, noise_lvl, sr_noise_scale);
                self.dec4.decimate([s0, s1, s2, s3])
            }
        };

        let top_stage = self.top_lp[0].process(decimated);
        // Radiated hiss joins after the rolloff: high notes lose harmonics, not air.
        let hiss = air_lvl * self.air_bp.process(self.rng.next_f64() * (self.sample_rate / 48_000.0).sqrt());
        let top_cut = self.top_lp[1].process(top_stage) + hiss;
        let raw = self.out_dc.process(top_cut);
        let dynamics = (0.18 + 0.82 * self.vel_norm) * (1.0 - 0.15 * soft);
        let y = sanitize(raw * self.level_governor(raw, breath_eff, dynamics, dt) * self.params.output_gain);

        let env_alpha = one_pole_coeff(dt, 0.030);
        self.env_rms += env_alpha * (y * y - self.env_rms);

        self.tick = self.tick.wrapping_add(1);
        if self.tick & 63 == 0 {
            self.flush_denormals();
            if self.releasing && self.breath_env < 1e-4 && self.env_rms < 1e-11 {
                self.active = false;
                self.releasing = false;
                self.clear_waveguide();
            }
        }

        y
    }

    /// Slow output-level governor: a partial's radiated level swings with how
    /// well the jet sits on its mode, so the gain follows a breath-dependent
    /// target by `LEVEL_RATIO` of the dB error (fast down, slow up, frozen on
    /// release); the bore itself is untouched.
    #[inline]
    fn level_governor(&mut self, raw: f64, breath_eff: f64, dynamics: f64, dt: f64) -> f64 {
        if self.params.level_ref <= 0.0 {
            return 1.0;
        }
        self.level_pow += one_pole_coeff(dt, 0.018) * (raw * raw - self.level_pow);
        self.level_fast += one_pole_coeff(dt, 0.0025) * (raw * raw - self.level_fast);
        // The target follows the breath a little and the player's dynamics
        // (key velocity, soft pedal) fully, so a louder note is louder.
        let want = self.params.level_ref
            * (0.6 + 0.4 * breath_eff.min(1.0)).powf(0.8)
            * (dynamics / Self::LEVEL_DYN_REF).powf(Self::LEVEL_DYN_EXP);
        // The gain waits for the note to speak: it would otherwise climb
        // against silence and overshoot the attack once the tone arrives.
        if !self.releasing && self.tick & 7 == 0 && self.level_pow > Self::LEVEL_ARM * want * want {
            let ideal = (want / self.level_pow.sqrt().max(1e-6)).clamp(0.12, 4.0);
            let g_t = ideal.powf(Self::LEVEL_RATIO);
            let tau = if g_t < self.level_gain { 0.025 } else { 0.080 };
            self.level_gain += one_pole_coeff(8.0 * dt, tau) * (g_t - self.level_gain);
        }
        // An attack burst reaches the output before the slow estimate sees it:
        // the fast path holds it near the target until the slow path settles.
        let fast = self.level_fast.sqrt();
        if !self.releasing && self.level_gain * fast > Self::LEVEL_CEIL * want {
            let g_c = Self::LEVEL_CEIL * want / fast;
            self.level_gain += one_pole_coeff(dt, 0.003) * (g_c - self.level_gain);
        }
        self.level_gain
    }

    fn flush_denormals(&mut self) {
        self.bore_fwd.flush_denormals();
        self.bore_bwd.flush_denormals();
        self.jet_delay.flush_denormals();
        self.wall_loss.flush_denormals();
        self.end_open_lp.flush_denormals();
        self.end_closed_lp.flush_denormals();
        self.mouth_dc.flush_denormals();
        self.src_dc.flush_denormals();
        self.jet_bp.flush_denormals();
        self.jet_sat.flush_denormals();
        self.noise_bp.flush_denormals();
        self.air_bp.flush_denormals();
        self.top_lp[0].flush_denormals();
        self.top_lp[1].flush_denormals();
        self.mouth_rad_hp.flush_denormals();
        self.out_dc.flush_denormals();
        self.dec2.flush_denormals();
        self.dec4.flush_denormals();
        self.breath_env = flush_denormal(self.breath_env);
        self.chiff_env = flush_denormal(self.chiff_env);
        self.attack_boost = flush_denormal(self.attack_boost);
        self.env_rms = flush_denormal(self.env_rms);
        self.level_pow = flush_denormal(self.level_pow);
        self.level_fast = flush_denormal(self.level_fast);
        self.end_ap.z = flush_denormal(self.end_ap.z);
    }
}

#[derive(Clone, Debug)]
struct FluteEngine {
    sample_rate: f64,
    voices: [FluteVoice; NUM_VOICES],
    mic: StereoMicSource,
    room: RoomFdn,
    vib_lfo: QuadLfo,
    voice_counter: u64,

    // Controls
    volume_target: f64,
    volume_smooth: f64,
    mod_depth: f64,
    pitch_bend_target: f64,
    pitch_bend_smooth: f64,
    brightness_target: f64,
    brightness_smooth: f64,
    breath_override: Option<f64>,
    stopped_target: f64,
    sustain_pedal: bool,
    soft_target: f64,
    out_energy: f64,
    tick: u32,
}

impl FluteEngine {
    fn new(sample_rate: f32, params: FluteParams, seed_base: u64, variation: u64) -> Self {
        let fs = clamp_sample_rate(f64::from(sample_rate));
        let params = individual_params(params, variation);
        let seed_base = seed_base ^ variation.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let voices = std::array::from_fn(|i| {
            FluteVoice::new(fs, params, seed_base.wrapping_add((i as u64 + 1) * 0x9e37_79b9))
        });
        let mic = StereoMicSource::new(fs, MicArrayPreset::Ortf, false, params.mic_pos, 2.5);
        let room = RoomFdn::new(
            fs,
            RoomFdnConfig {
                room_size: 0.65,
                rt60_low: 0.55,
                rt60_high: 0.22,
                damp_fc: 3400.0,
                mod_depth_ms: 0.25,
                er_mix: 0.38,
                wet_mix: 0.08,
            },
        );
        Self {
            sample_rate: fs,
            voices,
            mic,
            room,
            vib_lfo: QuadLfo::new(fs, 5.2, 0.0),
            voice_counter: 0,
            volume_target: 1.0,
            volume_smooth: 1.0,
            mod_depth: 0.0,
            pitch_bend_target: 0.0,
            pitch_bend_smooth: 0.0,
            brightness_target: 0.5,
            brightness_smooth: 0.5,
            breath_override: None,
            stopped_target: 0.0,
            sustain_pedal: false,
            soft_target: 0.0,
            out_energy: 0.0,
            tick: 0,
        }
    }

    fn set_room_mix(&mut self, mix: f64) {
        self.room.set_mix(mix);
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
        self.voices[idx].note_on(
            note,
            velocity,
            self.voice_counter,
            self.stopped_target,
            pitch_mult,
            self.breath_override,
        );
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
            PhysControl::Stopped => self.stopped_target = val.clamp(0.0, 1.0),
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
            PhysControl::Sostenuto => {}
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
                        self.stopped_target,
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

/// Physical-modeling Nordic Willow Flute (*Pajupilli* / overtone flute).
///
/// Inspired by **Jyrki Alakuijala**'s `pajupilli` simulated-instrument work.
/// Supports both chromatic MIDI playing across `D4..=D7` and authentic
/// fixed-tube harmonic overblowing via `PhysControl::Breath` plus continuous
/// open/stopped distal end-stop via `PhysControl::Stopped` (dropping pitch by
/// one octave into odd harmonics when stopped).
#[derive(Clone, Debug)]
pub struct WillowFlute {
    engine: FluteEngine,
}

impl WillowFlute {
    /// Construct a physical Willow Flute (*Pajupilli*) at `sample_rate` Hz.
    pub fn new(sample_rate: f32) -> Self {
        Self::with_variation(sample_rate, 0)
    }

    /// One individual flute: `variation` seeds its own breath randomness and
    /// small differences of bore loss, radiation and jet (`0` is the
    /// reference instrument). Tuning is exact for every variation.
    pub fn with_variation(sample_rate: f32, variation: u64) -> Self {
        Self {
            engine: FluteEngine::new(sample_rate, FluteParams::willow(), 0x5749_4c4c_4f57_0001, variation),
        }
    }

    /// Adjust the shared stereo chamber room wet mix (`0.0..=1.0`).
    pub fn set_room_mix(&mut self, wet_mix: f64) {
        self.engine.set_room_mix(wet_mix);
    }
}

impl PhysInstrument for WillowFlute {
    fn name(&self) -> &str {
        "willow_flute"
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

/// Physical-modeling transverse Concert Flute (`C4..=C7`).
#[derive(Clone, Debug)]
pub struct ConcertFlute {
    engine: FluteEngine,
}

impl ConcertFlute {
    /// Construct a physical Concert Flute at `sample_rate` Hz.
    pub fn new(sample_rate: f32) -> Self {
        Self::with_variation(sample_rate, 0)
    }

    /// One individual flute and player: `variation` seeds the breath, vibrato
    /// and per-note randomness and small differences of bore loss, radiation
    /// and jet (`0` is the reference instrument). Tuning is exact.
    pub fn with_variation(sample_rate: f32, variation: u64) -> Self {
        Self {
            engine: FluteEngine::new(sample_rate, FluteParams::concert(), 0x434f_4e43_4552_0002, variation),
        }
    }

    /// Adjust the shared stereo chamber room wet mix (`0.0..=1.0`).
    pub fn set_room_mix(&mut self, wet_mix: f64) {
        self.engine.set_room_mix(wet_mix);
    }
}

impl PhysInstrument for ConcertFlute {
    fn name(&self) -> &str {
        "concert_flute"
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
