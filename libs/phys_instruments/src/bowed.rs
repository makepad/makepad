//! Physical-modeling bowed acoustic strings: Violin, Viola, Cello, and Contrabass.
//!
//! # Attribution & Clean-Room Provenance
//! Inspired by **Jyrki Alakuijala**'s `pajupilli` simulated-instrument family,
//! implemented as original clean-room `MIT OR Apache-2.0` Rust from textbook
//! bowed-string physics: McIntyre–Schumacher–Woodhouse (1983) hysteretic
//! stick-slip friction, Schelleng (1973) bow-force playability bounds,
//! Woodhouse torsional-admittance stabilization, Fletcher & Rossing / Jansson
//! corpus formants ($A_0, B_1^-, B_1^+$, and Bridge Hill), and Smith digital
//! waveguides.
//!
//! # Physics Summary
//! - 2× oversampled internal bow loop (`~88.2–96 kHz` across 44.1 / 48 / 96 kHz
//!   hosts via `HalfBandDecimator2x`) for clean Helmholtz corner resolution and
//!   tight sample-rate invariance.
//! - Exact closed-form hysteretic `MswBowSolver` with passive series torsional
//!   admittance shunt stabilizing Helmholtz capture across 100% of every
//!   instrument's playable compass.
//! - Schelleng geometric sweet-spot bow-force controller with velocity-mapped
//!   bow speed, subtle *sul ponticello*/*sul tasto* $\beta$ tracking, and
//!   Lagrange-4 continuous vibrato & pitch bend.
//! - Instrument-scaled hybrid wooden corpus (`BodyResonator`: $A_0, B_1^-, B_1^+$
//!   + 21 plate modes + 8-line passive maple/spruce FDN + Bridge Hill formant +
//!   dipole radiation HPF) and orchestral ORTF stereo projection.

use std::f64::consts::TAU;

use makepad_phys_dsp::{
    clamp_sample_rate, flush_denormal, one_pole_coeff, oversample_factor, sanitize, sanitize_f32,
    soft_clip_c1, Biquad, BodyResonator, DcBlocker, FracDelay, HalfBandDecimator2x,
    MicArrayPreset, ModalSpec, MswBowSolver, MswParams, NoiseGen, OnePoleLp, RoomFdn,
    RoomFdnConfig, SlowDrift, StereoMicSource, ThiranOrder,
};

use crate::{midi_to_hz, velocity_norm, PhysControl, PhysInstrument};

const BOWED_VOICES: usize = 8;

/// Bowed acoustic string instrument variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BowedKind {
    /// Solo / orchestral Violin (G3–E7, $A_0 = 278\text{ Hz}$, Bridge Hill $2550\text{ Hz}$).
    Violin,
    /// Viola (C3–E6, $A_0 = 225\text{ Hz}$, Bridge Hill $2000\text{ Hz}$).
    Viola,
    /// Violoncello (C2–A5, $A_0 = 98\text{ Hz}$, Bridge Hill $1250\text{ Hz}$).
    Cello,
    /// Double Bass / Contrabass (E1–G4, $A_0 = 62\text{ Hz}$, Bridge Hill $750\text{ Hz}$).
    Contrabass,
}

impl BowedKind {
    /// Short canonical identifier.
    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Violin => "violin",
            Self::Viola => "viola",
            Self::Cello => "cello",
            Self::Contrabass => "contrabass",
        }
    }

    /// Standard playable MIDI note range `(low_midi, high_midi)`.
    #[inline]
    pub const fn compass(self) -> (u8, u8) {
        match self {
            Self::Violin => (55, 100),     // G3 .. E7
            Self::Viola => (48, 88),       // C3 .. E6
            Self::Cello => (36, 81),       // C2 .. A5
            Self::Contrabass => (28, 67),  // E1 .. G4
        }
    }

    /// Lowest frequency allocated in delay lines (includes pitch-bend headroom).
    const fn min_buffer_hz(self) -> f64 {
        match self {
            Self::Violin => 95.0,
            Self::Viola => 62.0,
            Self::Cello => 32.0,
            Self::Contrabass => 20.0,
        }
    }

    const fn vibrato_rate_hz(self) -> f64 {
        match self {
            Self::Violin => 5.6,
            Self::Viola => 5.3,
            Self::Cello => 5.0,
            Self::Contrabass => 4.5,
        }
    }

    const fn bridge_hill_params(self) -> (f64, f64, f64) {
        // (fc_hz, Q, gain_db) of the radiated bridge-hill peak; the body modes carry the rest
        // of the hill so this is only a gentle common shelf, not a static treble boost.
        match self {
            Self::Violin => (2900.0, 1.7, 2.5),
            Self::Viola => (2250.0, 1.5, 1.2),
            Self::Cello => (1350.0, 1.5, 2.0),
            Self::Contrabass => (800.0, 1.4, 1.5),
        }
    }

    /// Bow-hair noise: `(loop_steady, loop_scratch, hiss, scratch, colour_hz)`. The first two
    /// jitter the slip timing inside the string loop (fractions of bow speed); `hiss` and
    /// `scratch` are the steady and attack-decaying rosin noise radiated with the bridge force
    /// (fractions of the bow speed scale); `colour_hz` is the noise colour corner.
    const fn bow_noise(self) -> (f64, f64, f64, f64, f64) {
        match self {
            Self::Violin => (0.020, 0.016, 0.010, 1.80, 4200.0),
            Self::Viola => (0.0175, 0.016, 0.009, 3.20, 3500.0),
            Self::Cello => (0.020, 0.016, 0.010, 4.00, 2700.0),
            Self::Contrabass => (0.025, 0.016, 0.012, 1.80, 1700.0),
        }
    }

    /// Strength of the extra bow pressure at the start of a stroke (bass strings need more
    /// bite to capture cleanly; the light treble strings capture best with little).
    const fn bite_scale(self) -> f64 {
        match self {
            Self::Violin => 1.0,
            Self::Viola => 1.6,
            Self::Cello => 2.5,
            Self::Contrabass => 2.5,
        }
    }

    /// Whether a bow change has to take the ringing string anew. The light strings keep their
    /// Helmholtz motion through the change and re-bite softly; the heavy, slow bass string swings
    /// on against the reversed bow and must be stopped and caught like a fresh stroke.
    const fn retakes_string_at_bow_change(self) -> bool {
        matches!(self, Self::Contrabass)
    }

    /// Corner-rounding width scale: the string corner stays sharp enough for stick-slip grain.
    const fn corner_width(self) -> f64 {
        match self {
            Self::Violin => 0.0040,
            Self::Viola => 0.0048,
            Self::Cello => 0.0040,
            Self::Contrabass => 0.0042,
        }
    }

    /// Free-string T60 (s) after the bow leaves, at the bottom and top of the compass.
    const fn free_t60(self) -> (f64, f64) {
        match self {
            Self::Violin => (0.95, 0.38),
            Self::Viola => (0.95, 0.42),
            Self::Cello => (1.10, 0.50),
            Self::Contrabass => (1.20, 0.65),
        }
    }

    const fn radiation_hpf_hz(self) -> f64 {
        match self {
            Self::Violin => 175.0,
            Self::Viola => 122.0,
            Self::Cello => 60.0,
            Self::Contrabass => 35.0,
        }
    }

    const fn stage_position(self) -> [f64; 3] {
        match self {
            Self::Violin => [-0.48, 1.80, 0.0],
            Self::Viola => [-0.14, 1.80, 0.0],
            Self::Cello => [0.30, 1.80, 0.0],
            Self::Contrabass => [0.62, 1.95, 0.0],
        }
    }
}

const MAX_CORNER_HALF: usize = 6;
const MAX_CORNER_TAPS: usize = 2 * MAX_CORNER_HALF + 1;

/// Strictly passive, exact linear-phase symmetric Gaussian corner-rounding FIR
/// (McIntyre–Schumacher–Woodhouse 1983 reflection kernel):
/// - All taps `w[j] > 0`, `sum(w) == 1.0`, `w[j] == w[len - 1 - j]`.
/// - Exact `half.0000`-sample phase AND group delay at EVERY frequency `w in [0, pi]`
///   (zero dispersion between fundamental and Helmholtz corner).
/// - Continuous Gaussian width `sigma` in samples ensures smooth sample-rate-invariant
///   damping of secondary bridge-segment ripples (`f_ripple ~ f0 / beta`).
#[derive(Clone, Copy, Debug)]
struct GaussianCornerFir {
    weights: [f64; MAX_CORNER_TAPS],
    hist: [f64; MAX_CORNER_TAPS],
    pos: usize,
    half: usize,
    len: usize,
    g_dc: f64,
    sigma: f64,
}

impl GaussianCornerFir {
    fn new(g_dc: f64, sigma_samples: f64, max_half: usize) -> Self {
        let mut f = Self {
            weights: [0.0; MAX_CORNER_TAPS],
            hist: [0.0; MAX_CORNER_TAPS],
            pos: 0,
            half: 1,
            len: 3,
            g_dc: 0.994,
            sigma: 0.6,
        };
        f.set_params(g_dc, sigma_samples, max_half);
        f
    }

    fn set_params(&mut self, g_dc: f64, sigma_samples: f64, max_half: usize) {
        self.g_dc = g_dc.clamp(0.0, 0.999);
        let max_h = max_half.clamp(1, MAX_CORNER_HALF);
        let sigma = sigma_samples.clamp(0.45, (max_h as f64) * 0.55);
        let half = (2.2 * sigma).ceil().clamp(1.0, max_h as f64) as usize;
        let len = 2 * half + 1;
        let mut sum = 0.0;
        let inv_2sig2 = 0.5 / (sigma * sigma);
        for k in 0..len {
            let d = (k as f64) - (half as f64);
            let w = (-d * d * inv_2sig2).exp();
            self.weights[k] = w;
            sum += w;
        }
        let inv = if sum > 0.0 { 1.0 / sum } else { 1.0 };
        for w in self.weights.iter_mut().take(len) {
            *w *= inv;
        }
        self.half = half;
        self.len = len;
        self.sigma = sigma;
    }

    #[inline]
    fn delay_samples(&self) -> f64 {
        self.half as f64
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        self.hist[self.pos] = x;
        let mut acc = 0.0;
        let mut idx = self.pos;
        for k in 0..self.len {
            acc += self.weights[k] * self.hist[idx];
            idx = if idx == 0 {
                MAX_CORNER_TAPS - 1
            } else {
                idx - 1
            };
        }
        self.pos += 1;
        if self.pos >= MAX_CORNER_TAPS {
            self.pos = 0;
        }
        self.g_dc * acc
    }

    #[inline]
    fn clear(&mut self) {
        self.hist = [0.0; MAX_CORNER_TAPS];
        self.pos = 0;
    }

    #[inline]
    fn flush_denormals(&mut self) {
        for h in &mut self.hist {
            *h = flush_denormal(*h);
        }
    }
}

/// Cents-accurate intonation loop, the player's ear: every time the bow recaptures the string
/// (once per Helmholtz period) the interval since the previous capture is compared with the
/// commanded period and a small fraction of the error is integrated into a log-frequency trim.
/// Bow force, speed and position pull the free-running pitch by several cents; this loop follows
/// those pulls within a few periods and ignores implausible intervals.
#[derive(Clone, Copy, Debug)]
struct PitchTuner {
    clock: f64,
    last_capture: f64,
    has_last: bool,
    gain: f64,
    trim_semi: f64,
}

/// Largest correction the intonation loop may apply (semitones).
const TUNE_LIMIT_SEMI: f64 = 0.6;
/// Largest relative period error one capture may contribute (about 17 cents).
const TUNE_MAX_STEP_REL: f64 = 0.01;
/// Capture intervals outside this band around the commanded period are not single Helmholtz
/// cycles: the slips of a string that has not (yet) locked land a tenth of a period or more off.
const TUNE_PERIOD_BAND: (f64, f64) = (0.95, 1.05);
/// Loop bandwidth (Hz) the per-capture gain aims for.
const TUNE_BANDWIDTH_HZ: f64 = 8.0;

impl PitchTuner {
    fn new() -> Self {
        Self { clock: 0.0, last_capture: 0.0, has_last: false, gain: 0.1, trim_semi: 0.0 }
    }

    /// Forget the previous capture but keep the current trim.
    fn restart_detector(&mut self) {
        self.has_last = false;
    }

    fn clear(&mut self) {
        self.restart_detector();
        self.trim_semi = 0.0;
    }

    /// Per-capture gain: fast enough for a few hertz of bandwidth at the bottom of the compass,
    /// slow enough at the top that capture-time jitter averages out.
    fn set_pitch(&mut self, base_hz: f64) {
        self.gain = (TAU * TUNE_BANDWIDTH_HZ / base_hz).clamp(0.05, 0.5);
    }

    /// Advance one internal sample.
    #[inline]
    fn tick(&mut self) {
        self.clock += 1.0;
    }

    /// The bow recaptured the string `late` samples (0..1) before the current sample.
    fn capture(&mut self, late: f64, commanded_period: f64, correct: bool) {
        let at = self.clock - late;
        let prev = self.last_capture;
        let had = self.has_last;
        self.last_capture = at;
        self.has_last = true;
        if !(correct && had) {
            return;
        }
        let period = at - prev;
        if period < TUNE_PERIOD_BAND.0 * commanded_period {
            // Chatter within one cycle: keep timing from the earlier capture.
            self.last_capture = prev;
            return;
        }
        if period > TUNE_PERIOD_BAND.1 * commanded_period {
            return;
        }
        let rel = (commanded_period / period - 1.0).clamp(-TUNE_MAX_STEP_REL, TUNE_MAX_STEP_REL);
        let step = -self.gain * rel * (12.0 / std::f64::consts::LN_2);
        self.trim_semi = (self.trim_semi + step).clamp(-TUNE_LIMIT_SEMI, TUNE_LIMIT_SEMI);
    }
}

/// Number of slow organic-variation processes per voice (bow force, bow speed, bow position,
/// vibrato rate, vibrato depth).
const DRIFTS: usize = 5;
/// Frequency band `(lo_hz, hi_hz)` of each process: a player's force and speed move over a
/// stroke at fractions of a hertz to a few hertz; the contact point and the vibrato wander slower.
const DRIFT_BANDS: [(f64, f64); DRIFTS] =
    [(0.20, 2.5), (0.20, 2.5), (0.10, 1.5), (0.20, 1.0), (0.20, 1.0)];
/// Relative standard deviation of the bow force and speed drifts, and of the bow position
/// (fraction of the string length).
const FORCE_DRIFT: f64 = 0.10;
const SPEED_DRIFT: f64 = 0.06;
const POSITION_DRIFT: f64 = 0.006;
/// Seconds a new stroke takes to let its force, speed and position wander in fully.
const DRIFT_ONSET_S: f64 = 0.35;
/// Internal samples between slow-process updates (`2^4`).
const DRIFT_STRIDE_MASK: u32 = 15;
/// Time (s) after the bow leaves the string before it starts to decelerate for the next stroke.
const BOW_LIFT_S: f64 = 0.025;
/// Time (s) in which the bow decelerates to a stop between two strokes.
const BOW_STOP_TAU_S: f64 = 0.016;
/// Duration (s) of the finger-stop length change when a note slurs into the next.
const FINGER_STOP_S: f64 = 0.003;
/// Time constant (s) in which the attack bite of a fresh stroke eases off.
const BITE_TAU_S: f64 = 0.030;
/// A bow change on a sounding string re-attacks as softly as a fresh stroke this far (s) in.
const SLUR_ATTACK_AGE_S: f64 = 0.05;
/// Bite of a bow change that takes the string anew, relative to a fresh stroke: the hair presses
/// at the top of the playable window until it has stopped the swing left over from the last stroke.
const RETAKE_BITE: f64 = 2.5;
/// String periods in which that bite eases off.
const RETAKE_BITE_PERIODS: f64 = 8.0;

/// How a note engages the voice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engage {
    /// Silent string: clear everything and capture from rest.
    Fresh,
    /// Same pitch bowed again while it still rings: keep the string, re-attack the bow.
    Rebow,
    /// Slur from a just-released note: keep string and bowing state, glide to the new pitch.
    Slur,
}

#[inline]
fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Clamp where the upper bound wins if the bounds invert; never panics.
#[inline]
fn clamp_hi_wins(x: f64, lo: f64, hi: f64) -> f64 {
    x.max(lo).min(hi)
}

/// One pre-allocated MSW stick-slip bowed-string waveguide voice.
#[derive(Clone, Debug)]
struct BowedVoice {
    active: bool,
    gate: bool,
    sustained: bool,
    sostenuto_held: bool,
    note: u8,
    age: u64,
    base_hz: f64,
    u_register: f64,

    // Dual-segment waveguide split at bow point beta (running at oversampled fs_int)
    dl_bridge: FracDelay,
    dl_nut: FracDelay,
    bridge_fir: GaussianCornerFir,
    nut_fir: GaussianCornerFir,
    bow: MswBowSolver,
    hair_lp: OnePoleLp,
    decimator: HalfBandDecimator2x,
    dc_out: DcBlocker,
    vel_tone_lp: OnePoleLp,

    // Acoustic string & bow parameters
    z0: f64,
    z_eff: f64,
    beta_base: f64,
    v_bow_target: f64,
    v_bow_cur: f64,
    f_norm_cur: f64,
    vel_norm: f64,
    atk_slew_v: f64,
    atk_slew_f: f64,
    rel_slew_f: f64,
    rel_g_half: f64,
    note_time_s: f64,

    // Bow capture: hardness of the attack, time since the bow engaged / left the string
    hardness: f64,
    attack_s: f64,
    /// Attack bite still pressing (1 at a fresh stroke) and its per-sample decay.
    bite: f64,
    bite_decay: f64,
    release_s: f64,
    scratch_tau: f64,
    hair_steady: f64,
    hair_scratch: f64,
    hair_norm: f64,
    rad_hiss: f64,
    rad_scratch: f64,
    rad_lp: OnePoleLp,
    white_prev: f64,

    // Sub-sample MSW transition interpolation state (breaks integer-period locking)
    prev_v_h: f64,
    prev_f_bow: f64,
    prev_sticking: bool,

    // Per-voice natural variation: deterministic noise, slow organic processes, vibrato character
    noise: NoiseGen,
    drifts: [SlowDrift; DRIFTS],
    drift_now: [f64; DRIFTS],
    drift_tick: u32,
    bow_dir: f64,
    stroke_force: f64,
    stroke_speed: f64,
    vib_phase: f64,
    vib_delay_s: f64,
    vib_rate_mul: f64,
    vib_depth_mul: f64,
    detune_semi: f64,
    glide_semi: f64,
    glide_step: f64,
    bow_stop_decay: f64,

    // Intonation feedback: the interval between bow recaptures is compared with the commanded
    // period and trims the string length until the sounding frequency matches (bow force and
    // speed pull the slip timing, as a player's ear corrects the finger).
    tune: PitchTuner,

    // Output RMS envelope tracker
    env_sq: f64,
    reg_gain: f64,
}

impl BowedVoice {
    fn new(fs: f64, fs_int: f64, min_hz: f64) -> Self {
        let max_nut = ((fs_int / min_hz).ceil() as usize) + 32;
        let max_bridge = ((0.28 * fs_int / min_hz).ceil() as usize) + 32;
        let dt_int = 1.0 / fs_int;
        Self {
            active: false,
            gate: false,
            sustained: false,
            sostenuto_held: false,
            note: 69,
            age: 0,
            base_hz: 440.0,
            u_register: 0.5,
            dl_bridge: FracDelay::new(max_bridge, ThiranOrder::Order1),
            dl_nut: FracDelay::new(max_nut, ThiranOrder::Order1),
            bridge_fir: GaussianCornerFir::new(0.994, 0.8, 3),
            nut_fir: GaussianCornerFir::new(0.996, 0.7, 3),
            bow: MswBowSolver::new(MswParams {
                mu_s: 1.0,
                mu_d: 0.35,
                v0: 0.10,
            }),
            hair_lp: OnePoleLp::new(fs_int, 3200.0),
            decimator: HalfBandDecimator2x::new(),
            dc_out: DcBlocker::new(fs, 16.0),
            vel_tone_lp: OnePoleLp::new(fs, 6000.0),
            z0: 1.0,
            z_eff: 0.80,
            beta_base: 0.12,
            v_bow_target: 0.25,
            v_bow_cur: 0.0,
            f_norm_cur: 0.0,
            vel_norm: 0.5,
            atk_slew_v: one_pole_coeff(dt_int, 0.022),
            atk_slew_f: one_pole_coeff(dt_int, 0.012),
            rel_slew_f: one_pole_coeff(dt_int, 0.010),
            rel_g_half: 0.85,
            note_time_s: 0.0,
            hardness: 0.5,
            attack_s: 0.0,
            bite: 0.0,
            bite_decay: (-dt_int / BITE_TAU_S).exp(),
            release_s: 0.0,
            scratch_tau: 0.03,
            hair_steady: 0.02,
            hair_scratch: 0.08,
            hair_norm: 1.0,
            rad_hiss: 0.01,
            rad_scratch: 0.2,
            rad_lp: OnePoleLp::new(fs_int, 5000.0),
            white_prev: 0.0,
            prev_v_h: 0.0,
            prev_f_bow: 0.0,
            prev_sticking: false,
            noise: NoiseGen::new(1),
            drifts: std::array::from_fn(|k| {
                SlowDrift::new(k as u64 + 1, fs_int / 16.0, DRIFT_BANDS[k].0, DRIFT_BANDS[k].1)
            }),
            drift_now: [0.0; DRIFTS],
            drift_tick: 0,
            bow_dir: 1.0,
            stroke_force: 1.0,
            stroke_speed: 1.0,
            vib_phase: 0.0,
            vib_delay_s: 0.25,
            vib_rate_mul: 1.0,
            vib_depth_mul: 1.0,
            detune_semi: 0.0,
            glide_semi: 0.0,
            glide_step: 0.0,
            bow_stop_decay: (-dt_int / BOW_STOP_TAU_S).exp(),
            tune: PitchTuner::new(),
            env_sq: 0.0,
            reg_gain: 1.0,
        }
    }

    fn clear(&mut self) {
        self.active = false;
        self.gate = false;
        self.sustained = false;
        self.sostenuto_held = false;
        self.dl_bridge.clear();
        self.dl_nut.clear();
        self.bridge_fir.clear();
        self.nut_fir.clear();
        self.bow.clear();
        self.hair_lp.clear();
        self.rad_lp.clear();
        self.white_prev = 0.0;
        self.decimator.clear();
        self.dc_out.clear();
        self.vel_tone_lp.clear();
        self.v_bow_cur = 0.0;
        self.f_norm_cur = 0.0;
        self.note_time_s = 0.0;
        self.attack_s = 0.0;
        self.release_s = 0.0;
        self.glide_semi = 0.0;
        self.prev_v_h = 0.0;
        self.prev_f_bow = 0.0;
        self.prev_sticking = false;
        self.tune.clear();
        self.env_sq = 0.0;
    }

    #[inline]
    fn drift_val(&self, k: usize) -> f64 {
        self.drift_now[k]
    }

    /// Whether a note could slur out of this voice: the bow just left and the string still rings.
    fn can_slur(&self, note: u8) -> bool {
        self.active
            && !self.gate
            && !self.sustained
            && !self.sostenuto_held
            && self.note != note
            && self.release_s < 0.085
    }

    #[allow(clippy::too_many_arguments)]
    fn trigger(
        &mut self,
        kind: BowedKind,
        fs: f64,
        fs_int: f64,
        note: u8,
        velocity: u8,
        soft_pedal: f64,
        age: u64,
        seed: u64,
        engage: Engage,
        bow_dir: f64,
    ) {
        let dt_int = 1.0 / fs_int;
        let vel_raw = velocity_norm(velocity).max(1.0 / 127.0);
        let vel = (vel_raw * (1.0 - 0.28 * soft_pedal)).clamp(0.02, 1.0);

        let raw_hz = midi_to_hz(note);
        let min_hz = kind.min_buffer_hz() * 1.15;
        let max_hz = (0.042 * fs_int).min(3600.0);
        let base_hz = clamp_hi_wins(raw_hz, min_hz, max_hz);

        let (lo_midi, hi_midi) = kind.compass();
        let span = (hi_midi.saturating_sub(lo_midi)).max(1) as f64;
        let u = ((f64::from(note) - f64::from(lo_midi)) / span).clamp(0.0, 1.0);

        let old_hz = self.base_hz;
        self.tune.set_pitch(base_hz);
        if engage == Engage::Fresh {
            self.clear();
        }
        self.active = true;
        self.gate = true;
        self.sustained = false;
        self.sostenuto_held = false;
        self.release_s = 0.0;
        self.note = note;
        self.age = age;
        self.base_hz = base_hz;
        self.u_register = u;
        self.vel_norm = vel;

        // Per-note natural variation: every bowing differs a little, deterministically.
        self.noise = NoiseGen::new(mix64(seed ^ (u64::from(note) << 8) ^ u64::from(velocity)));
        let mut r01 = || 0.5 + 0.5 * self.noise.next_f64();
        let (r_phase, r_delay, r_rate, r_depth, r_tune, r_hard, r_force, r_speed) =
            (r01(), r01(), r01(), r01(), r01(), r01(), r01(), r01());
        self.bow_dir = bow_dir;
        // Each stroke presses and moves a little differently.
        self.stroke_force = 0.93 + 0.14 * r_force;
        self.stroke_speed = 0.96 + 0.08 * r_speed;
        self.vib_phase = r_phase * TAU;
        self.vib_delay_s = 0.20 + 0.18 * r_delay;
        self.vib_rate_mul = 0.94 + 0.12 * r_rate;
        self.vib_depth_mul = 0.85 + 0.30 * r_depth;
        self.detune_semi = (r_tune - 0.5) * 0.010;
        // The player's drifts start afresh with a new bowing and run on through slurs and re-bows.
        if engage == Engage::Fresh {
            for k in 0..DRIFTS {
                self.drifts[k].reseed(mix64(seed ^ ((k as u64 + 1) << 52)));
                self.drift_now[k] = self.drifts[k].value();
            }
            self.drift_tick = 0;
        }
        self.hardness = (vel.powf(1.15) * (0.88 + 0.24 * r_hard)).clamp(0.0, 1.0);

        // Transverse impedance Z0 = 1.0, series torsional shunt Z_tors = 4.0 * Z0 -> Z_eff = 0.80
        self.z0 = 1.0;
        self.z_eff = 0.80;

        // Bow position beta: slightly further from bridge on low bass strings for fast clean
        // Helmholtz capture; stays squarely in the stable single-slip Helmholtz band across velocity.
        let beta_soft = match kind {
            BowedKind::Violin => 0.132 - 0.010 * u,
            BowedKind::Viola => 0.136 - 0.010 * u,
            BowedKind::Cello => 0.144 - 0.012 * u,
            BowedKind::Contrabass => 0.152 - 0.012 * u,
        };
        self.beta_base = (beta_soft - 0.012 * vel).clamp(0.105, 0.155);

        // Bow velocity mapping (Askenfelt / Schelleng physical range 0.09 .. 0.56 m/s)
        self.v_bow_target = 0.090 + 0.47 * vel.powf(1.42);

        // Gaussian corner rounding (MSW 1983) kept narrow so the fine slip-pulse grain of the
        // string survives; it is wide enough to span >= 2 samples for sub-sample interpolation.
        let d_nom = fs_int / base_hz;
        let fs_scale = fs_int / 96_000.0;
        let max_b_half = ((0.42 * self.beta_base * d_nom).floor() as usize).clamp(1, MAX_CORNER_HALF);
        let cw = kind.corner_width();
        let sigma_b = clamp_hi_wins(cw * d_nom, 0.55 * fs_scale, 2.10 * fs_scale);
        let sigma_n = clamp_hi_wins(0.86 * cw * d_nom, 0.50 * fs_scale, 1.85 * fs_scale);
        self.bridge_fir.set_params(0.9945, sigma_b, max_b_half);
        self.nut_fir.set_params(0.9965, sigma_n, MAX_CORNER_HALF);

        // *sul tasto* (pp) -> *sul ponticello* (ff) brilliance tracking outside the feedback loop,
        // opening wide enough at ff that the stick-slip grain reaches the body unsmoothed.
        let (bh_fc, _, _) = kind.bridge_hill_params();
        let fc_lo = clamp_hi_wins(base_hz * 1.0 + 0.10 * bh_fc, 180.0, 0.30 * fs);
        let fc_hi = clamp_hi_wins(base_hz * 8.0 + 4.0 * bh_fc, fc_lo * 2.5, 0.43 * fs);
        let fc_tone = fc_lo * (fc_hi / fc_lo).powf(vel.powf(1.10));
        self.vel_tone_lp.set_cutoff(fs, fc_tone);

        // Free string after the bow leaves: T60 by register (round-trip loss per reflection pair).
        // The loop already loses ~0.9% per round trip; the rest comes from `rel_g_half`.
        let (t60_lo, t60_hi) = kind.free_t60();
        let t60_free = t60_lo + (t60_hi - t60_lo) * u;
        const LN_1000: f64 = 6.907_755_278_982_137;
        let g_trip = (-LN_1000 / (t60_free * base_hz)).exp();
        self.rel_g_half = (g_trip / (0.9945 * 0.9965)).sqrt().clamp(0.32, 0.9995);

        // Pitch-adaptive bow velocity ramp + fast force-ratio tracking (tau_f = 2 ms) so
        // F_N(t)/F_max(v_bow(t)) stays locked inside the Schelleng window from millisecond 2!
        let period_s = 1.0 / base_hz;
        let tau_v = (0.025 - 0.72 * period_s).clamp(0.008, 0.026);
        self.atk_slew_v = one_pole_coeff(dt_int, tau_v);
        self.atk_slew_f = one_pole_coeff(dt_int, 0.0022);
        self.rel_slew_f = one_pole_coeff(dt_int, 0.010);

        // Bow-hair noise: steady grain plus a rosin scratch that decays as Helmholtz motion settles
        let (steady, scratch, hiss, rad_scratch, colour_hz) = kind.bow_noise();
        self.hair_lp.set_cutoff(fs_int, colour_hz);
        self.rad_lp.set_cutoff(fs_int, 1.5 * colour_hz);
        self.rad_hiss = hiss;
        self.rad_scratch = rad_scratch * (0.25 + 0.75 * self.hardness);
        let a = self.hair_lp.coeff();
        // Unit-variance after the one-pole colour (uniform white has variance 1/3).
        self.hair_norm = (3.0 * (1.0 + a) / (1.0 - a)).sqrt();
        self.hair_steady = steady * (0.35 + 0.65 * vel);
        self.hair_scratch = scratch * (0.4 + 0.6 * self.hardness);
        self.scratch_tau = 0.016 + 0.030 * self.hardness;

        // Gentle register normalization so bass and treble speak with natural balanced presence
        self.reg_gain = (260.0 / base_hz).powf(0.10).clamp(0.76, 1.25);

        self.attack_s = 0.0;
        self.bite = 1.0;
        self.bite_decay = (-dt_int / BITE_TAU_S).exp();
        match engage {
            Engage::Fresh => {
                // Tiny deterministic initial string perturbation (bow hair catching the string).
                self.dl_bridge.push(1.5e-3 * self.v_bow_target);
                self.env_sq = 1e-4;
            }
            Engage::Rebow => {
                self.tune.restart_detector();
                self.note_time_s = 0.0;
                self.env_sq = self.env_sq.max(1e-4);
            }
            Engage::Slur => {
                // A bow change on a ringing string: the finger stops the new length at once (a
                // few ms of length ramp keeps the read pointers click-free), the bow has
                // stopped and now sets off the other way.
                if kind.retakes_string_at_bow_change() {
                    // Caught like a fresh stroke but biting harder for a few string periods; a
                    // lighter or shorter bite leaves the slow string slipping several times per
                    // period in a raucous growl. The sounding string masks the radiated scratch.
                    self.bite = RETAKE_BITE;
                    self.bite_decay = (-dt_int / (RETAKE_BITE_PERIODS / base_hz).max(BITE_TAU_S)).exp();
                    self.rad_scratch *= (-SLUR_ATTACK_AGE_S / self.scratch_tau).exp();
                } else {
                    self.attack_s = SLUR_ATTACK_AGE_S;
                    self.bite = (-SLUR_ATTACK_AGE_S / BITE_TAU_S).exp();
                }
                self.atk_slew_v = one_pole_coeff(dt_int, 0.35 * tau_v);
                self.tune.clear();
                let ramp = (FINGER_STOP_S * fs_int).max(1.0);
                self.glide_semi = 12.0 * (old_hz / base_hz).log2();
                self.glide_step = self.glide_semi.abs() / ramp;
            }
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn step_internal(
        &mut self,
        kind: BowedKind,
        fs_int: f64,
        dt_int: f64,
        brightness: f64,
        breath: f64,
        mod_depth: f64,
        pitch_bend_semi: f64,
    ) -> f64 {
        let is_bowing = self.gate || self.sustained || self.sostenuto_held;

        // Slow organic processes: bow force, bow speed, contact point, vibrato rate and depth.
        self.drift_tick = self.drift_tick.wrapping_add(1);
        let stride = self.drift_tick & DRIFT_STRIDE_MASK == 0;
        if stride {
            for k in 0..DRIFTS {
                self.drift_now[k] = self.drifts[k].tick();
            }
        }

        let hard = self.hardness;
        // A stroke starts controlled and loosens into its natural unsteadiness.
        let settle = {
            let x = ((self.note_time_s - 0.05) / DRIFT_ONSET_S).clamp(0.0, 1.0);
            x * x * (3.0 - 2.0 * x)
        };
        let att_fast = self.bite;
        let att_scratch = (-self.attack_s / self.scratch_tau).exp();

        // Vibrato: delayed onset, irregular rate and depth; it also swings bow speed a little.
        let mut vib_cents = 0.0;
        let mut vib_swing = 0.0;
        if mod_depth > 1e-4 {
            let t = ((self.note_time_s - self.vib_delay_s) / 0.45).clamp(0.0, 1.0);
            let fade = t * t * (3.0 - 2.0 * t);
            let rate = kind.vibrato_rate_hz() * self.vib_rate_mul * (1.0 + 0.07 * self.drift_val(3));
            self.vib_phase += TAU * rate * dt_int;
            if self.vib_phase > TAU {
                self.vib_phase -= TAU;
            }
            let depth = 50.0 * mod_depth * self.vib_depth_mul * (1.0 + 0.18 * self.drift_val(4)) * fade;
            let wave = self.vib_phase.sin() + 0.08 * (2.0 * self.vib_phase + 0.7).sin();
            vib_cents = depth * wave;
            vib_swing = 0.0012 * depth * (self.vib_phase + 0.6).sin();
        }

        // Bow speed: hard attacks start with a small jerk; organic speed variation + vibrato swing
        let overshoot = 1.0 + 0.10 * hard * (-self.attack_s / 0.07).exp();
        if is_bowing {
            let v_target = self.v_bow_target
                * breath.clamp(0.15, 1.25)
                * overshoot
                * (1.0 + settle * (self.stroke_speed - 1.0))
                * (1.0 + settle * SPEED_DRIFT * self.drift_val(1))
                * (1.0 + vib_swing)
                * self.bow_dir;
            self.v_bow_cur += self.atk_slew_v * (v_target - self.v_bow_cur);
            self.release_s = 0.0;
        } else {
            // Once the force has fallen away the bow slows to a stop for its change of direction.
            if self.release_s > BOW_LIFT_S {
                self.v_bow_cur *= self.bow_stop_decay;
            }
            self.release_s += dt_int;
        }

        // Brightness shifts bow position subtly toward bridge & adjusts bow force within Schelleng
        // bounds; hard attacks start farther from the bridge and the contact point wanders.
        let bright_off = brightness - 0.5;
        let beta = (self.beta_base - 0.024 * bright_off + settle * POSITION_DRIFT * self.drift_val(2))
            .clamp(0.080, 0.175);

        // Schelleng playability window with finite-v0 dynamic friction drop; the nominal force
        // sits at 0.36 * F_max (locks into Helmholtz motion pp..ff across the compass). Hard
        // attacks press harder for a few tens of ms (bite), driving the string through the
        // aperiodic scratch regime before it settles.
        const MU_DIFF: f64 = 0.65; // mu_s (1.0) - mu_d (0.35)
        const C_MIN: f64 = 0.022;
        let v_abs = self.v_bow_cur.abs();
        let f_target = if is_bowing && v_abs > 1e-5 {
            let v_slip_est = v_abs / beta;
            let mu_eff_diff = (MU_DIFF * v_slip_est / (0.10 + v_slip_est)).max(0.28);
            let f_min = C_MIN * self.z_eff * v_abs / (beta * beta * mu_eff_diff);
            let f_max = 2.0 * self.z_eff * v_abs / (beta * mu_eff_diff);
            let bite = 1.0 + kind.bite_scale() * (0.12 + 0.10 * hard) * (1.0 - 0.5 * self.u_register) * att_fast;
            let pressure_mod = 0.16 * (self.vel_norm - 0.5) + 0.35 * bright_off;
            let f_nom = 0.36
                * f_max
                * bite
                * 10.0_f64.powf(0.10 * pressure_mod)
                * (1.0 + settle * (self.stroke_force - 1.0))
                * (1.0 + settle * FORCE_DRIFT * self.drift_val(0));
            let f_cap = 0.65 * f_max;
            f_nom.clamp(2.0 * f_min, f_cap)
        } else {
            0.0
        };

        let slew_f = if is_bowing {
            self.atk_slew_f
        } else {
            self.rel_slew_f
        };
        self.f_norm_cur += slew_f * (f_target - self.f_norm_cur);

        self.note_time_s += dt_int;
        self.attack_s += dt_int;
        self.bite *= self.bite_decay;
        if self.glide_semi != 0.0 {
            let step = self.glide_step.min(self.glide_semi.abs());
            self.glide_semi -= step.copysign(self.glide_semi);
        }

        let total_semi =
            pitch_bend_semi + vib_cents / 100.0 + self.detune_semi + self.glide_semi;
        let f_ref_hz = clamp_hi_wins(
            self.base_hz * 2.0_f64.powf(total_semi / 12.0),
            kind.min_buffer_hz(),
            0.046 * fs_int,
        );
        let f_target_hz = clamp_hi_wins(
            f_ref_hz * 2.0_f64.powf(self.tune.trim_semi / 12.0),
            kind.min_buffer_hz(),
            0.046 * fs_int,
        );

        // Exact period compensation:
        // - Bridge & nut GaussianCornerFirs each contribute exact linear-phase `delay_samples()`
        // - Sub-sample stick-slip averaging introduces exact 0.50-sample transition delay
        // - Analytic Woodhouse flattening offset (~0.27 * sigma_eff)
        let d_period = fs_int / f_target_hz;
        let tau_b = self.bridge_fir.delay_samples();
        let tau_n = self.nut_fir.delay_samples();
        let sigma_eff = self.bridge_fir.sigma.hypot(self.nut_fir.sigma);
        let flat_comp = 0.50 + 0.27 * sigma_eff;
        let d_string = (d_period - tau_b - tau_n - flat_comp).max(5.5);

        let max_b = (self.dl_bridge.max_delay().saturating_sub(3)) as f64;
        let max_n = (self.dl_nut.max_delay().saturating_sub(3)) as f64;
        let d_bridge = clamp_hi_wins(beta * d_period - tau_b, 2.05, max_b.min(d_string - 3.0));
        let d_nut = clamp_hi_wins(d_string - d_bridge, 3.0, max_n);

        // Read incoming bridge & nut waves BEFORE pushing (4-point cubic Lagrange)
        let v_b_raw = self.dl_bridge.read_lagrange_before_push(d_bridge);
        let v_n_raw = self.dl_nut.read_lagrange_before_push(d_nut);

        self.tune.tick();

        let rel_mult = if is_bowing { 1.0 } else { self.rel_g_half };

        // Exact linear-phase symmetric corner-rounding reflections (-1 rigid polarity inversion)
        let v_bridge_in = -rel_mult * self.bridge_fir.process(v_b_raw);
        let v_nut_in = -rel_mult * self.nut_fir.process(v_n_raw);

        // Bow-hair noise rides on the bow speed: steady grain plus the decaying rosin scratch
        let hair_amp = self.hair_steady + self.hair_scratch * att_scratch;
        let v_ref = v_abs.max(0.5 * self.v_bow_target);
        let white = self.noise.next_f64();
        let hair = self.hair_lp.process(white * self.hair_norm) * hair_amp * v_ref;
        let v_bow_eff = self.v_bow_cur + hair;

        // Exact closed-form hysteretic MSW stick-slip solve with series torsional admittance
        // plus sub-sample transition averaging to eliminate discrete integer-period locking.
        let v_h = v_bridge_in + v_nut_in;
        let was_sticking = self.prev_sticking;
        let f_n = self.f_norm_cur;
        let sol = self.bow.solve(v_h, self.z_eff, v_bow_eff, f_n);
        let mut f_bow = sol.f_bow;
        if f_n > 1e-9 {
            let two_z = 2.0 * self.z_eff;
            if was_sticking && !sol.sticking {
                // Stick -> Slip crossing inside (t - dt_int, t]: exact linear crossing fraction
                let f_thresh = f_n; // mu_s == 1.0
                let f_prev_req = two_z * (v_bow_eff - self.prev_v_h).abs();
                let f_curr_req = two_z * (v_bow_eff - v_h).abs();
                let denom = f_curr_req - f_prev_req;
                if denom > 1e-9 && f_curr_req > f_thresh && f_prev_req <= f_thresh {
                    let alpha_slip = ((f_curr_req - f_thresh) / denom).clamp(0.0, 1.0);
                    let f_stick_edge = (v_bow_eff - v_h).signum() * f_thresh;
                    f_bow = (1.0 - alpha_slip) * f_stick_edge + alpha_slip * sol.f_bow;
                }
            } else if !was_sticking && sol.sticking {
                // Slip -> Stick capture inside (t - dt_int, t]: exact fold-boundary crossing fraction
                let d_prev = (v_bow_eff - self.prev_v_h).abs();
                let d_curr = (v_bow_eff - v_h).abs();
                let fold_val = |d: f64| -> f64 {
                    let b = two_z * (0.10 - d) + 0.35 * f_n;
                    let c = 0.10 * (f_n - two_z * d);
                    if b >= 0.0 {
                        -c
                    } else {
                        b * b - 4.0 * two_z * c
                    }
                };
                let g_prev = fold_val(d_prev);
                let g_curr = fold_val(d_curr);
                let denom = g_prev - g_curr;
                let mut late = 0.0;
                if denom > 1e-12 && g_prev >= 0.0 && g_curr < 0.0 {
                    let alpha_stick = ((-g_curr) / denom).clamp(0.0, 1.0);
                    f_bow = (1.0 - alpha_stick) * self.prev_f_bow + alpha_stick * sol.f_bow;
                    late = alpha_stick;
                }
                // The ear corrects the finger once the stroke or bow change has caught the string.
                let correct = is_bowing && self.attack_s > (8.0 / f_ref_hz).max(0.03);
                self.tune.capture(late, fs_int / f_ref_hz, correct);
            }
        }
        self.prev_v_h = v_h;
        self.prev_f_bow = sol.f_bow;
        self.prev_sticking = sol.sticking;

        // Transverse string velocity (torsional shunt absorbs strictly passive power F^2 / R_tors)
        let v_trans = v_h + f_bow / (2.0 * self.z0);
        let v_bridge_out = v_trans - v_bridge_in;
        let v_nut_out = v_trans - v_nut_in;

        if !v_bridge_out.is_finite() || !v_nut_out.is_finite() {
            self.clear();
            return 0.0;
        }

        self.dl_bridge.push(v_bridge_out);
        self.dl_nut.push(v_nut_out);

        // Transverse bridge force transmitted to corpus: proportional to incoming bridge wave
        // (sawtooth Helmholtz wave with natural ~1/n harmonic spectrum before body formants!)
        // Rosin noise radiated with the bridge force: a bright (differentiated) coloured noise,
        // steady hiss plus a scratch that fades as Helmholtz motion settles.
        let breathe = (0.35 * settle * (0.6 * self.drift_val(0) + 0.4 * self.drift_val(1))).exp();
        let rad_amp = self.rad_hiss * breathe + self.rad_scratch * att_scratch;
        let rad_noise = self.rad_lp.process((white - self.white_prev) * self.hair_norm)
            * rad_amp
            * 4.0
            * v_ref;
        self.white_prev = white;
        2.0 * self.z0 * (v_b_raw + rad_noise) * self.reg_gain
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn step_audio(
        &mut self,
        kind: BowedKind,
        os: usize,
        fs_int: f64,
        dt_int: f64,
        brightness: f64,
        breath: f64,
        mod_depth: f64,
        pitch_bend_semi: f64,
    ) -> f64 {
        if !self.active {
            return 0.0;
        }
        let raw_force = if os == 2 {
            let s0 = self.step_internal(
                kind,
                fs_int,
                dt_int,
                brightness,
                breath,
                mod_depth,
                pitch_bend_semi,
            );
            let s1 = self.step_internal(
                kind,
                fs_int,
                dt_int,
                brightness,
                breath,
                mod_depth,
                pitch_bend_semi,
            );
            self.decimator.decimate(s0, s1)
        } else {
            self.step_internal(
                kind,
                fs_int,
                dt_int,
                brightness,
                breath,
                mod_depth,
                pitch_bend_semi,
            )
        };

        // Remove static bow-drag DC offset & apply velocity brilliance shaping OUTSIDE the loop
        let f_ac = self.vel_tone_lp.process(self.dc_out.process(raw_force));
        self.env_sq = 0.998 * self.env_sq + 0.002 * (f_ac * f_ac);

        let is_bowing = self.gate || self.sustained || self.sostenuto_held;
        if !is_bowing && self.f_norm_cur < 1e-6 && self.env_sq < 1e-12 {
            self.clear();
            return 0.0;
        }
        f_ac
    }

    fn flush_denormals(&mut self) {
        self.dl_bridge.flush_denormals();
        self.dl_nut.flush_denormals();
        self.bridge_fir.flush_denormals();
        self.nut_fir.flush_denormals();
        self.hair_lp.flush_denormals();
        self.rad_lp.flush_denormals();
        self.decimator.flush_denormals();
        self.dc_out.flush_denormals();
        self.vel_tone_lp.flush_denormals();
        self.v_bow_cur = flush_denormal(self.v_bow_cur);
        self.f_norm_cur = flush_denormal(self.f_norm_cur);
        self.prev_v_h = flush_denormal(self.prev_v_h);
        self.prev_f_bow = flush_denormal(self.prev_f_bow);
        self.env_sq = flush_denormal(self.env_sq);
        self.glide_semi = flush_denormal(self.glide_semi);
    }
}

/// Modal design of one instrument's wooden body: the air cavity `A0`, the main wood modes
/// `B1-`/`B1+`, a few named low modes, and a dense irregular mid-band of plate/rib modes whose
/// level follows a spectral tilt plus the bridge hill.
struct BodyDesign {
    /// `(freq_hz, q, gain)` of the Helmholtz air mode (radiates out of phase with the wood).
    a0: (f64, f64, f64),
    b1m: (f64, f64, f64),
    b1p: (f64, f64, f64),
    low_extra: &'static [(f64, f64, f64)],
    mid_lo_hz: f64,
    mid_hi_hz: f64,
    /// Mean relative spacing `df / f` between neighbouring mid-band modes.
    spacing: f64,
    q_range: (f64, f64),
    /// Envelope slope (dB/octave) of the mid-band mode level above 1 kHz.
    tilt_db_oct: f64,
    /// Bridge hill `(fc_hz, width_octaves, gain_db)` and a broader nasal body bump.
    hill: (f64, f64, f64),
    nasal: (f64, f64, f64),
    xover_hz: f64,
    t60_lo: f64,
    t60_hi: f64,
    damp_fc: f64,
    modal_gain: f64,
    fdn_gain: f64,
}

impl BodyDesign {
    const fn of(kind: BowedKind) -> Self {
        match kind {
            BowedKind::Violin => Self {
                a0: (276.0, 11.0, -0.95),
                b1m: (470.0, 20.0, 1.00),
                b1p: (548.0, 22.0, 0.90),
                low_extra: &[(395.0, 18.0, 0.45)],
                mid_lo_hz: 640.0,
                mid_hi_hz: 4900.0,
                spacing: 0.060,
                q_range: (18.0, 55.0),
                tilt_db_oct: -1.2,
                hill: (2900.0, 0.55, 5.5),
                nasal: (1500.0, 0.6, 1.5),
                xover_hz: 6200.0,
                t60_lo: 0.030,
                t60_hi: 0.012,
                damp_fc: 4800.0,
                modal_gain: 0.90,
                fdn_gain: 0.55,
            },
            BowedKind::Viola => Self {
                a0: (228.0, 10.0, -0.95),
                b1m: (382.0, 18.0, 1.00),
                b1p: (452.0, 20.0, 0.85),
                low_extra: &[(320.0, 16.0, 0.50)],
                mid_lo_hz: 520.0,
                mid_hi_hz: 3900.0,
                spacing: 0.066,
                q_range: (15.0, 45.0),
                tilt_db_oct: -3.0,
                hill: (2250.0, 0.70, 2.5),
                nasal: (1150.0, 0.5, 3.0),
                xover_hz: 5000.0,
                t60_lo: 0.034,
                t60_hi: 0.014,
                damp_fc: 3800.0,
                modal_gain: 0.90,
                fdn_gain: 0.50,
            },
            BowedKind::Cello => Self {
                a0: (98.0, 9.0, -0.95),
                b1m: (176.0, 16.0, 1.00),
                b1p: (216.0, 18.0, 0.90),
                low_extra: &[(132.0, 14.0, 0.50), (258.0, 16.0, 0.40)],
                mid_lo_hz: 300.0,
                mid_hi_hz: 2500.0,
                spacing: 0.075,
                q_range: (14.0, 40.0),
                tilt_db_oct: -2.4,
                hill: (1250.0, 0.70, 4.0),
                nasal: (720.0, 0.5, 2.5),
                xover_hz: 3200.0,
                t60_lo: 0.045,
                t60_hi: 0.018,
                damp_fc: 2800.0,
                modal_gain: 0.90,
                fdn_gain: 0.55,
            },
            BowedKind::Contrabass => Self {
                a0: (62.0, 8.0, -0.95),
                b1m: (106.0, 13.0, 1.00),
                b1p: (138.0, 15.0, 0.90),
                low_extra: &[(84.0, 12.0, 0.50)],
                mid_lo_hz: 170.0,
                mid_hi_hz: 1500.0,
                spacing: 0.085,
                q_range: (12.0, 34.0),
                tilt_db_oct: -3.5,
                hill: (780.0, 0.80, 3.0),
                nasal: (330.0, 0.6, 2.0),
                xover_hz: 2000.0,
                t60_lo: 0.050,
                t60_hi: 0.020,
                damp_fc: 1800.0,
                modal_gain: 0.90,
                fdn_gain: 0.50,
            },
        }
    }
}

/// The mid-band plate modes are sharper than a smooth hill would have them, so a vibrato sweep
/// moves each harmonic across a resonance edge; their gain follows `sqrt` of it to keep the
/// band power, and so the hill, where it was.
const MID_MODE_Q_SCALE: f64 = 2.0;

/// Smooth log-frequency bump of peak `db` and width `w_oct` around `fc`.
#[inline]
fn log_bump_db(f: f64, (fc, w_oct, db): (f64, f64, f64)) -> f64 {
    let x = (f / fc).log2() / w_oct;
    db * (-0.5 * x * x).exp()
}

/// Build the instrument-specific bowed-string wooden corpus: named low modes, a dense irregular
/// mid-band (kind-specific layout, optionally jittered per instance by `variation`) and a
/// diffuse passive FDN above the modal range.
fn build_bowed_body(kind: BowedKind, fs: f64, variation: u64) -> BodyResonator {
    let d = BodyDesign::of(kind);
    let mut layout = NoiseGen::new(mix64(0x626f_6479_u64 ^ ((kind as u64) << 40)));
    let mut jitter = NoiseGen::new(mix64(variation ^ 0x6a69_7474_6572));
    let varied = variation != 0;
    let mut jit = |amount: f64| {
        if varied {
            amount * jitter.next_f64()
        } else {
            0.0
        }
    };

    let mut modes: Vec<ModalSpec> = Vec::with_capacity(96);
    // Air cavity and main wood modes; the air mode is out of phase with the top plate.
    for &(f, q, g) in [d.a0, d.b1m, d.b1p].iter().chain(d.low_extra.iter()) {
        let f = f * (1.0 + jit(0.02));
        let pan = 1.0 + 0.10 * layout.next_f64();
        modes.push(ModalSpec::from_q(f, q, g * pan, g * (2.0 - pan)));
    }

    // Dense irregular mid-band: random spacing, level, sign and Q give peaks and notches that a
    // vibrato or bow-speed change sweeps the harmonics across.
    let mut f = d.mid_lo_hz;
    while f < d.mid_hi_hz {
        f *= 1.0 + d.spacing * (0.45 + 1.1 * (0.5 + 0.5 * layout.next_f64()));
        if f >= d.mid_hi_hz {
            break;
        }
        let env_db = d.tilt_db_oct * (f / 1000.0).log2()
            + log_bump_db(f, d.hill)
            + log_bump_db(f, d.nasal);
        let level = 0.5 * 10.0_f64.powf((env_db + jit(1.5)) / 20.0);
        let g = level * MID_MODE_Q_SCALE.sqrt() * (0.55 + 0.9 * (0.5 + 0.5 * layout.next_f64()));
        let sign = if layout.next_f64() < 0.0 { -1.0 } else { 1.0 };
        let q = MID_MODE_Q_SCALE * (d.q_range.0 + (d.q_range.1 - d.q_range.0) * (0.5 + 0.5 * layout.next_f64()));
        let side = 0.22 * layout.next_f64();
        modes.push(ModalSpec::from_q(
            f * (1.0 + jit(0.012)),
            q,
            sign * g * (1.0 + side),
            sign * g * (1.0 - side),
        ));
    }

    let mut body = BodyResonator::new_8line(
        fs,
        d.xover_hz,
        &modes,
        d.t60_lo,
        d.t60_hi,
        d.damp_fc,
        Some(kind.radiation_hpf_hz()),
    );
    body.set_band_gains(d.modal_gain, d.fdn_gain);
    body
}

/// Real-time physical-modeling bowed string instrument (`PhysInstrument`).
#[derive(Clone, Debug)]
pub struct BowedInstrument {
    kind: BowedKind,
    sample_rate: f64,
    os: usize,
    fs_int: f64,
    dt_int: f64,
    voices: Vec<BowedVoice>,
    body: BodyResonator,
    bridge_hill_l: Biquad,
    bridge_hill_r: Biquad,
    continuum_lpf: OnePoleLp,
    continuum_hpf: Biquad,
    mic: StereoMicSource,
    room: RoomFdn,
    variation: u64,
    /// Direction of the current bow stroke (`+1` down-bow, `-1` up-bow).
    stroke_dir: f64,

    // Continuous physical controls
    sustain: f64,
    soft: f64,
    sostenuto: f64,
    volume: f64,
    volume_smooth: f64,
    modulation: f64,
    modulation_smooth: f64,
    brightness: f64,
    brightness_smooth: f64,
    breath: f64,
    breath_smooth: f64,
    pitch_bend_semi: f64,
    pitch_bend_smooth: f64,

    // Sample-rate-invariant counters (chunk-size deterministic)
    sample_index: u64,
    note_counter: u64,
    tail_samples: u64,
    ctrl_slew: f64,
    output_gain: f64,
}

impl BowedInstrument {
    /// Construct any bowed string family instrument at `sample_rate` Hz.
    pub fn new(kind: BowedKind, sample_rate: f32) -> Self {
        Self::with_variation(kind, sample_rate, 0)
    }

    /// Construct an individual instrument: a non-zero `variation` seed gives this body slightly
    /// different mode frequencies and levels and its own bowing randomness, so two violins in
    /// one quartet are two instruments rather than clones. `0` is the reference instrument.
    pub fn with_variation(kind: BowedKind, sample_rate: f32, variation: u64) -> Self {
        let fs = clamp_sample_rate(f64::from(sample_rate));
        let os = oversample_factor(fs, 88_200.0).min(2);
        let fs_int = fs * (os as f64);
        let dt_int = 1.0 / fs_int;
        let dt = 1.0 / fs;

        let min_hz = kind.min_buffer_hz();
        let mut voices = Vec::with_capacity(BOWED_VOICES);
        for _ in 0..BOWED_VOICES {
            voices.push(BowedVoice::new(fs, fs_int, min_hz));
        }

        let body = build_bowed_body(kind, fs, variation);
        let (bh_fc, bh_q, bh_db) = kind.bridge_hill_params();
        let rad_hpf = kind.radiation_hpf_hz();

        let cont_lpf_hz = match kind {
            BowedKind::Violin => 7600.0,
            BowedKind::Viola => 6200.0,
            BowedKind::Cello => 4600.0,
            BowedKind::Contrabass => 3200.0,
        };
        let output_gain = match kind {
            BowedKind::Violin => 0.345,
            BowedKind::Viola => 0.483,
            BowedKind::Cello => 0.445,
            BowedKind::Contrabass => 0.238,
        };

        let room = RoomFdn::new(
            fs,
            RoomFdnConfig {
                room_size: 0.95,
                rt60_low: 0.78,
                rt60_high: 0.34,
                damp_fc: 3600.0,
                mod_depth_ms: 0.25,
                er_mix: 0.28,
                wet_mix: 0.08,
            },
        );

        Self {
            kind,
            sample_rate: fs,
            os,
            fs_int,
            dt_int,
            voices,
            body,
            bridge_hill_l: Biquad::peaking(fs, bh_fc, bh_q, bh_db),
            bridge_hill_r: Biquad::peaking(fs, bh_fc, bh_q, bh_db),
            continuum_lpf: OnePoleLp::new(fs, cont_lpf_hz),
            continuum_hpf: Biquad::highpass_butterworth(fs, rad_hpf),
            mic: StereoMicSource::new(fs, MicArrayPreset::Ortf, false, kind.stage_position(), 2.5),
            room,
            variation,
            stroke_dir: if mix64(variation ^ 0x6277_6469) & 1 == 0 { 1.0 } else { -1.0 },
            sustain: 0.0,
            soft: 0.0,
            sostenuto: 0.0,
            volume: 1.0,
            volume_smooth: 1.0,
            modulation: 0.0,
            modulation_smooth: 0.0,
            brightness: 0.5,
            brightness_smooth: 0.5,
            breath: 1.0,
            breath_smooth: 1.0,
            pitch_bend_semi: 0.0,
            pitch_bend_smooth: 0.0,
            sample_index: 0,
            note_counter: 0,
            tail_samples: 0,
            ctrl_slew: one_pole_coeff(dt, 0.010),
            output_gain,
        }
    }

    /// Construct a Violin (G3–E7).
    pub fn violin(sample_rate: f32) -> Self {
        Self::new(BowedKind::Violin, sample_rate)
    }

    /// Construct a Viola (C3–E6).
    pub fn viola(sample_rate: f32) -> Self {
        Self::new(BowedKind::Viola, sample_rate)
    }

    /// Construct a Cello (C2–A5).
    pub fn cello(sample_rate: f32) -> Self {
        Self::new(BowedKind::Cello, sample_rate)
    }

    /// Construct a Contrabass / Double Bass (E1–G4).
    pub fn contrabass(sample_rate: f32) -> Self {
        Self::new(BowedKind::Contrabass, sample_rate)
    }

    /// Bowed instrument variant.
    #[inline]
    pub fn kind(&self) -> BowedKind {
        self.kind
    }

    /// Pick the voice for `note` and how it engages: a ringing voice of the same pitch is bowed
    /// again, a just-released other voice is slurred into, otherwise a free or the quietest voice.
    fn allocate_voice(&self, note: u8) -> (usize, Engage) {
        for (idx, v) in self.voices.iter().enumerate() {
            if v.active && v.note == note {
                let engage = if v.gate { Engage::Fresh } else { Engage::Rebow };
                return (idx, engage);
            }
        }
        let mut slur: Option<(usize, f64)> = None;
        for (idx, v) in self.voices.iter().enumerate() {
            if v.can_slur(note) && slur.map_or(true, |(_, t)| v.release_s < t) {
                slur = Some((idx, v.release_s));
            }
        }
        if let Some((idx, _)) = slur {
            return (idx, Engage::Slur);
        }
        for (idx, v) in self.voices.iter().enumerate() {
            if !v.active {
                return (idx, Engage::Fresh);
            }
        }
        let mut best_idx = 0usize;
        let mut best_score = f64::INFINITY;
        for (idx, v) in self.voices.iter().enumerate() {
            let penalty = if v.gate { 100.0 } else { 1.0 };
            let score = v.env_sq * penalty + (v.age as f64) * 1e-12;
            if score < best_score {
                best_score = score;
                best_idx = idx;
            }
        }
        (best_idx, Engage::Fresh)
    }

    /// Bridge force to radiated pressure: wooden corpus modes and FDN, a small direct
    /// top-plate continuum, and a gentle bridge-hill shelf.
    #[inline]
    fn radiate(&mut self, bridge_force: f64) -> (f64, f64) {
        let (body_l, body_r) = self.body.process_mono(bridge_force);
        let cont = self
            .continuum_hpf
            .process(self.continuum_lpf.process(bridge_force));
        (
            self.bridge_hill_l.process(0.75 * body_l + 0.10 * cont),
            self.bridge_hill_r.process(0.75 * body_r + 0.10 * cont),
        )
    }

    fn release_sustained_voices(&mut self) {
        if self.sustain >= 0.5 {
            return;
        }
        for v in &mut self.voices {
            if v.active && !v.gate && v.sustained && !v.sostenuto_held {
                v.sustained = false;
            }
        }
    }

    fn release_sostenuto_voices(&mut self) {
        for v in &mut self.voices {
            if v.active && v.sostenuto_held {
                v.sostenuto_held = false;
            }
        }
    }
}

impl PhysInstrument for BowedInstrument {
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
        self.note_counter = self.note_counter.wrapping_add(1);
        // A note that starts while no string is being bowed is a new stroke: the bow turns round.
        if !self.voices.iter().any(|v| v.active && v.gate) {
            self.stroke_dir = -self.stroke_dir;
        }
        let (idx, engage) = self.allocate_voice(note);
        let seed = mix64(
            self.variation
                ^ self.note_counter.rotate_left(17)
                ^ self.sample_index.rotate_left(41),
        );
        self.voices[idx].trigger(
            self.kind,
            self.sample_rate,
            self.fs_int,
            note,
            velocity,
            self.soft,
            self.note_counter,
            seed,
            engage,
            self.stroke_dir,
        );
        self.tail_samples = (1.4 * self.sample_rate) as u64;
    }

    fn note_off(&mut self, note: u8) {
        for v in &mut self.voices {
            if v.active && v.note == note && v.gate {
                v.gate = false;
                if self.sustain >= 0.5 {
                    v.sustained = true;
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
            PhysControl::Sustain => {
                let prev = self.sustain;
                self.sustain = val.clamp(0.0, 1.0);
                if prev >= 0.5 && self.sustain < 0.5 {
                    self.release_sustained_voices();
                }
            }
            PhysControl::Soft => {
                self.soft = val.clamp(0.0, 1.0);
            }
            PhysControl::Sostenuto => {
                let prev = self.sostenuto;
                self.sostenuto = val.clamp(0.0, 1.0);
                if prev < 0.5 && self.sostenuto >= 0.5 {
                    for v in &mut self.voices {
                        if v.active && v.gate {
                            v.sostenuto_held = true;
                        }
                    }
                } else if prev >= 0.5 && self.sostenuto < 0.5 {
                    self.release_sostenuto_voices();
                }
            }
            PhysControl::Volume => {
                self.volume = val.clamp(0.0, 1.0);
            }
            PhysControl::Modulation => {
                self.modulation = val.clamp(0.0, 1.0);
            }
            PhysControl::Brightness => {
                self.brightness = val.clamp(0.0, 1.0);
            }
            PhysControl::Breath => {
                self.breath = val.clamp(0.0, 1.0);
            }
            PhysControl::PitchBend => {
                self.pitch_bend_semi = val.clamp(-12.0, 12.0);
            }
            PhysControl::Stopped => {}
        }
    }

    fn all_notes_off(&mut self) {
        self.sustain = 0.0;
        self.soft = 0.0;
        self.sostenuto = 0.0;
        for v in &mut self.voices {
            if v.active {
                v.gate = false;
                v.sustained = false;
                v.sostenuto_held = false;
            }
        }
    }

    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = out_l.len().min(out_r.len());
        if frames == 0 {
            return;
        }

        for frame in 0..frames {
            self.volume_smooth += self.ctrl_slew * (self.volume - self.volume_smooth);
            self.modulation_smooth += self.ctrl_slew * (self.modulation - self.modulation_smooth);
            self.brightness_smooth += self.ctrl_slew * (self.brightness - self.brightness_smooth);
            self.breath_smooth += self.ctrl_slew * (self.breath - self.breath_smooth);
            self.pitch_bend_smooth +=
                self.ctrl_slew * (self.pitch_bend_semi - self.pitch_bend_smooth);

            let mut bridge_sum = 0.0;
            let mut any_active = false;
            for v in &mut self.voices {
                if !v.active {
                    continue;
                }
                any_active = true;
                bridge_sum += v.step_audio(
                    self.kind,
                    self.os,
                    self.fs_int,
                    self.dt_int,
                    self.brightness_smooth,
                    self.breath_smooth,
                    self.modulation_smooth,
                    self.pitch_bend_smooth,
                );
            }

            let (formed_l, formed_r) = self.radiate(bridge_sum);

            // Physical orchestral ORTF stereo stage placement
            let (mic_l, mic_r) = self.mic.process(0.5 * (formed_l + formed_r));
            let dry_l = 0.45 * formed_l + 0.55 * mic_l;
            let dry_r = 0.45 * formed_r + 0.55 * mic_r;

            let (wet_l, wet_r) = self.room.process(dry_l, dry_r);
            let gain = self.output_gain * self.volume_smooth;
            let final_l = soft_clip_c1(wet_l * gain, 0.891);
            let final_r = soft_clip_c1(wet_r * gain, 0.891);

            out_l[frame] = sanitize_f32(final_l as f32);
            out_r[frame] = sanitize_f32(final_r as f32);

            if any_active || (final_l * final_l + final_r * final_r) > 1e-12 {
                self.tail_samples = (1.1 * self.sample_rate) as u64;
            } else if self.tail_samples > 0 {
                self.tail_samples -= 1;
            }

            self.sample_index = self.sample_index.wrapping_add(1);
            if (self.sample_index & 63) == 0 {
                for v in &mut self.voices {
                    if v.active {
                        v.flush_denormals();
                    }
                }
                self.bridge_hill_l.flush_denormals();
                self.bridge_hill_r.flush_denormals();
                self.continuum_lpf.flush_denormals();
                self.continuum_hpf.flush_denormals();
                self.volume_smooth = flush_denormal(self.volume_smooth);
                self.modulation_smooth = flush_denormal(self.modulation_smooth);
                self.brightness_smooth = flush_denormal(self.brightness_smooth);
                self.breath_smooth = flush_denormal(self.breath_smooth);
                self.pitch_bend_smooth = sanitize(self.pitch_bend_smooth);
            }
        }
    }

    fn is_active(&self) -> bool {
        self.tail_samples > 0 || self.voices.iter().any(|v| v.active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fft(re: &mut [f64], im: &mut [f64]) {
        let n = re.len();
        let mut j = 0usize;
        for i in 1..n {
            let mut bit = n >> 1;
            while j & bit != 0 {
                j ^= bit;
                bit >>= 1;
            }
            j ^= bit;
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2usize;
        while len <= n {
            let ang = -TAU / len as f64;
            let (wr, wi) = (ang.cos(), ang.sin());
            for i in (0..n).step_by(len) {
                let (mut cr, mut ci) = (1.0, 0.0);
                for k in 0..len / 2 {
                    let a = i + k;
                    let b = a + len / 2;
                    let vr = re[b] * cr - im[b] * ci;
                    let vi = re[b] * ci + im[b] * cr;
                    re[b] = re[a] - vr;
                    im[b] = im[a] - vi;
                    re[a] += vr;
                    im[a] += vi;
                    let nr = cr * wr - ci * wi;
                    ci = cr * wi + ci * wr;
                    cr = nr;
                }
            }
            len <<= 1;
        }
    }

    /// Radiated transfer function (left channel) of one instrument as third-octave band
    /// levels in dB from 100 Hz to 8 kHz, plus its fine-structure peak-to-valley spread (dB).
    fn body_response(kind: BowedKind, fs: f64) -> (Vec<f64>, f64) {
        let mut inst = BowedInstrument::new(kind, fs as f32);
        let n = 65_536usize;
        let mut re = vec![0.0; n];
        let mut im = vec![0.0; n];
        for (i, slot) in re.iter_mut().enumerate() {
            let x = if i == 0 { 1.0 } else { 0.0 };
            *slot = inst.radiate(x).0;
        }
        fft(&mut re, &mut im);
        let df = fs / n as f64;
        let mut bands = Vec::new();
        let mut fc = 100.0;
        let half = 2.0_f64.powf(1.0 / 6.0);
        while fc <= 8000.0 {
            let (k0, k1) = ((fc / half / df) as usize, (fc * half / df) as usize);
            let p: f64 = (k0..=k1).map(|k| re[k] * re[k] + im[k] * im[k]).sum::<f64>()
                / (k1 - k0 + 1) as f64;
            bands.push(10.0 * p.max(1e-24).log10());
            fc *= 2.0_f64.powf(1.0 / 3.0);
        }
        // Fine structure: 1/12-octave smoothed response between 500 Hz and 4 kHz.
        let mut fine = Vec::new();
        let mut f = 500.0;
        while f < 4000.0 {
            let (k0, k1) = ((f / df) as usize, (f * 1.03 / df) as usize);
            let p: f64 = (k0..=k1).map(|k| re[k] * re[k] + im[k] * im[k]).sum::<f64>()
                / (k1 - k0 + 1) as f64;
            fine.push(10.0 * p.max(1e-24).log10());
            f *= 1.03;
        }
        let hi = fine.iter().cloned().fold(f64::MIN, f64::max);
        let lo = fine.iter().cloned().fold(f64::MAX, f64::min);
        (bands, hi - lo)
    }

    /// Band index of the largest level and its centre frequency (Hz); bands start at 100 Hz.
    fn peak_band(bands: &[f64]) -> (usize, f64) {
        let k = (0..bands.len()).fold(0, |b, i| if bands[i] > bands[b] { i } else { b });
        (k, 100.0 * 2.0_f64.powf(k as f64 / 3.0))
    }

    #[test]
    fn four_bodies_have_distinct_wooden_transfer_functions() {
        let kinds = [BowedKind::Violin, BowedKind::Viola, BowedKind::Cello, BowedKind::Contrabass];
        let profiles: Vec<(Vec<f64>, f64)> = kinds
            .iter()
            .map(|&k| {
                let (b, spread) = body_response(k, 48_000.0);
                let top = b.iter().cloned().fold(f64::MIN, f64::max);
                (b.iter().map(|v| v - top).collect(), spread)
            })
            .collect();
        for (i, (_, spread)) in profiles.iter().enumerate() {
            assert!(*spread > 12.0, "{}: body response is flat ({spread:.1} dB)", kinds[i].name());
        }
        for i in 0..4 {
            for j in i + 1..4 {
                let d = (profiles[i].0.iter().zip(&profiles[j].0))
                    .map(|(a, b)| (a - b) * (a - b))
                    .sum::<f64>()
                    / profiles[i].0.len() as f64;
                assert!(
                    d.sqrt() > 3.0,
                    "{} and {} share a body ({:.1} dB rms apart)",
                    kinds[i].name(),
                    kinds[j].name(),
                    d.sqrt()
                );
            }
        }
        // Third-octave bands from 100 Hz: index 13..=15 span 2.0..3.2 kHz.
        let hill = |p: &[f64]| p[13..=15].iter().sum::<f64>() / 3.0;
        let (violin, viola, cello, bass) = (&profiles[0].0, &profiles[1].0, &profiles[2].0, &profiles[3].0);
        let (_, violin_peak) = peak_band(violin);
        assert!((2000.0..=3600.0).contains(&violin_peak), "violin bridge hill at {violin_peak:.0} Hz");
        assert!(hill(violin) > -4.0, "violin bridge hill is weak ({:.1} dB)", hill(violin));
        assert!(hill(viola) < hill(violin) - 4.0, "viola is not darker than the violin");
        assert!(peak_band(cello).1 < 1000.0, "cello body should peak low");
        assert!(peak_band(bass).1 < 500.0, "contrabass body should peak lowest");
        assert!(bass[18] < cello[18] - 4.0 && cello[18] < violin[18] - 2.0, "treble roll-off should deepen down the family");
    }

    #[test]
    fn clamp_with_inverted_bounds_never_panics_and_upper_bound_wins() {
        assert_eq!(clamp_hi_wins(5.0, 10.0, 3.0), 3.0);
        assert_eq!(clamp_hi_wins(-5.0, 10.0, 30.0), 10.0);
        assert_eq!(clamp_hi_wins(f64::NAN.max(7.0), 1.0, 9.0), 7.0);
    }
}
