//! Physical-modeling banded-waveguide mallet percussion: Rosewood Marimba,
//! Vibraphone (with damper pedal & motorized butterfly fan tremolo), Celesta,
//! Glockenspiel, and Tubular Chimes (with virtual strike pitch).
//!
//! # Attribution & Clean-Room Provenance
//! Inspired by **Jyrki Alakuijala**'s `pajupilli` simulated-instrument family,
//! implemented as original clean-room `MIT OR Apache-2.0` Rust from textbook
//! idiophone acoustics: Essl & Cook (1999) banded waveguides, Fletcher & Rossing
//! Euler–Bernoulli free-free beam and arch-undercut bar modal theory, Stulov
//! implicit nonlinear mallet contact, and exact `0`-degree constant-peak RBJ
//! mode filters.
//!
//! # Physics Summary
//! - 2× oversampled implicit nonlinear mallet contact (`StulovHammer`) modeling
//!   soft yarn (Marimba), medium cord (Vibraphone), piano-style felt (Celesta),
//!   hard acrylic/brass (Glockenspiel), and rawhide/brass chime hammers so contact
//!   duration shortens naturally with velocity (strictly increasing brightness).
//! - 4–7 parallel strictly passive banded-waveguide loops per voice (`FracDelay`
//!   Thiran-1 + exact `0`-degree `RbjBandpass` + group-delay-compensated decay
//!   gain `g_m < 1.0`).
//! - Quarter-wave ($\lambda/4$) acoustic tube resonators at $f_1$ for Marimba
//!   and Vibraphone, motorized butterfly fan tremolo (`Control::Modulation`,
//!   `0..7.5 Hz`, `~5 dB` envelope depth) and damper bar (`Control::Sustain`) on
//!   Vibraphone, and cylindrical-tube virtual strike pitch (`f_tube = 2*f/8.933`)
//!   with asymmetric $\pm 0.8\text{ Hz}$ bell-shimmer doublet on Tubular Chimes.

use std::f64::consts::{PI, TAU};

use makepad_phys_dsp::{
    clamp_sample_rate, flush_denormal, one_pole_coeff, oversample_factor, sanitize, sanitize_f32,
    soft_clip_c1, BodyResonator, FracDelay, ModalSpec, NoiseGen, OnePoleLp, RbjBandpass, RoomFdn,
    RoomFdnConfig, SlowDrift, StulovHammer, StulovHammerParams, ThiranOrder,
};

use crate::{midi_to_hz, velocity_norm, PhysControl, PhysInstrument};

const MALLET_VOICES: usize = 16;
const MAX_MODES: usize = 10;
const LN_1000: f64 = 6.907_755_278_982_137;
const MARIMBA_TOK: f64 = 1.3;
/// Fan wander is updated every `FAN_TICK` samples.
const FAN_TICK: u64 = 32;
const FAN_RATE_WANDER: f64 = 0.04;
const FAN_DEPTH_WANDER: f64 = 0.22;
const CELESTA_THUMP: f64 = 0.28;
const SPLIT_PARTNER: f64 = 0.25;
const VIBE_TICK: f64 = 0.37;
const FRAME_OUT: [f64; 2] = [0.50, 0.40];
const FRAME_SHIMMER_DRIVE: f64 = 250.0;
const VIBE_SHIMMER_DRIVE: f64 = 400.0;
const VIBE_METAL_IN: f64 = 0.9;
const VIBE_METAL_OUT: [f64; 4] = [0.14, 0.60, 1.20, 0.90];

/// Banded-waveguide mallet / percussion instrument variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MalletKind {
    /// Arch-undercut rosewood Marimba with $\lambda/4$ tube resonator (C2–C7).
    Marimba,
    /// Undercut aluminum Vibraphone with damper pedal & butterfly fan tremolo (F3–F6).
    Vibraphone,
    /// Uniform steel-bar Celesta with soft piano-style felt hammer & wooden box (C4–C8).
    Celesta,
    /// Uniform steel-bar Glockenspiel with hard brass/acrylic mallet (G5–C8).
    Glockenspiel,
    /// Cylindrical bronze Tubular Chimes with virtual strike pitch & bell shimmer (C4–F5).
    TubularChimes,
}

impl MalletKind {
    /// Short canonical identifier.
    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Marimba => "marimba",
            Self::Vibraphone => "vibraphone",
            Self::Celesta => "celesta",
            Self::Glockenspiel => "glockenspiel",
            Self::TubularChimes => "tubular_chimes",
        }
    }

    /// Standard playable MIDI note range `(low_midi, high_midi)`.
    #[inline]
    pub const fn compass(self) -> (u8, u8) {
        match self {
            Self::Marimba => (36, 96),        // C2 .. C7
            Self::Vibraphone => (53, 89),     // F3 .. F6
            Self::Celesta => (60, 108),       // C4 .. C8
            Self::Glockenspiel => (79, 108),  // G5 .. C8
            Self::TubularChimes => (60, 77),  // C4 .. F5
        }
    }

    /// Minimum fundamental/mode frequency supported per mode slot for buffer pre-allocation.
    fn min_mode_hz(self) -> [f64; MAX_MODES] {
        match self {
            Self::Marimba => [45.0, 180.0, 450.0, 820.0, 1200.0, 1500.0, 1500.0, 1500.0, 1500.0, 1500.0],
            Self::Vibraphone => [110.0, 440.0, 1080.0, 1900.0, 2400.0, 3400.0, 1000.0, 2000.0, 3000.0, 4000.0],
            Self::Celesta => [160.0, 440.0, 860.0, 1420.0, 2100.0, 2200.0, 440.0, 860.0, 2200.0, 2200.0],
            Self::Glockenspiel => [260.0, 710.0, 1400.0, 2300.0, 2400.0, 2400.0, 710.0, 1400.0, 2400.0, 2400.0],
            // Chimes tube fundamental f_tube = 2*f_target / 8.933 (~58.6 Hz at C4; headroom down to 28 Hz).
            // Slots 6..9: strike-mode doublets and the bright clang modes above the strike triad.
            Self::TubularChimes => [28.0, 77.0, 150.0, 250.0, 370.0, 520.0, 250.0, 400.0, 700.0, 900.0],
        }
    }

    /// Target Euler–Bernoulli / arch-undercut modal frequency ratios (relative to fundamental
    /// bar/tube mode 1; for `TubularChimes`, modes 1..6 follow free-free cylindrical ratios
    /// `[1.000, 2.756, 5.404, 8.933, 13.344, 18.640]` where mode 4 sits at `2.0 * f_target`).
    pub const fn modal_ratios(self) -> &'static [f64] {
        match self {
            Self::Marimba => &[1.000, 4.000, 10.00, 18.20, 27.50],
            Self::Vibraphone => &[1.000, 4.000, 9.85, 17.50, 26.40, 36.20],
            Self::Celesta => &[1.000, 2.756, 5.404, 8.933, 13.344, 18.640],
            Self::Glockenspiel => &[1.000, 2.756, 5.404, 8.933],
            Self::TubularChimes => &[1.000, 2.756, 5.404, 8.933, 13.344, 18.640],
        }
    }

    const fn has_damper_bar(self) -> bool {
        matches!(self, Self::Vibraphone | Self::TubularChimes)
    }
}

/// Register voicing: per-bar level trim in dB at anchor notes, linearly interpolated, that
/// evens out the loudness of the compass (high bars are light and quiet, low bars are heavy).
fn register_trim_db(kind: MalletKind, note: u8) -> f64 {
    let anchors: &[(f64, f64)] = match kind {
        MalletKind::Marimba => &[
            (36.0, -4.6),
            (46.0, -3.1),
            (56.0, -0.5),
            (66.0, 2.1),
            (76.0, 5.9),
            (86.0, 9.7),
            (96.0, 14.0),
        ],
        MalletKind::Vibraphone => &[
            (53.0, -2.75),
            (59.0, -1.7),
            (65.0, -0.6),
            (71.0, 1.5),
            (77.0, 3.3),
            (83.0, 5.6),
            (89.0, 7.8),
        ],
        MalletKind::Celesta => &[
            (60.0, -8.3),
            (68.0, -3.0),
            (76.0, -1.0),
            (84.0, 0.5),
            (92.0, 2.2),
            (100.0, 4.8),
            (108.0, 7.0),
        ],
        MalletKind::Glockenspiel => &[
            (79.0, -4.4),
            (83.0, -2.7),
            (87.0, -0.8),
            (91.0, 0.0),
            (95.0, 1.2),
            (99.0, 2.4),
            (103.0, 2.9),
            (107.0, 4.0),
        ],
        MalletKind::TubularChimes => &[
            (60.0, -4.0),
            (64.0, -0.7),
            (68.0, 0.5),
            (72.0, 2.5),
            (76.0, 3.3),
        ],
    };
    let n = f64::from(note);
    let first = anchors[0];
    let last = anchors[anchors.len() - 1];
    if n <= first.0 {
        return first.1;
    }
    for w in anchors.windows(2) {
        if n <= w[1].0 {
            let t = (n - w[0].0) / (w[1].0 - w[0].0);
            return w[0].1 + t * (w[1].1 - w[0].1);
        }
    }
    last.1
}

/// One strictly passive banded-waveguide mode loop (`FracDelay(Thiran1)` + `RbjBandpass`).
#[derive(Clone, Debug)]
struct BandedMode {
    active: bool,
    base_freq_hz: f64,
    current_freq_hz: f64,
    q_open: f64,
    q_cur: f64,
    g_open: f64,
    g_damped: f64,
    phi_in: f64,
    phi_out: f64,
    inj_scale: f64,
    dl: FracDelay,
    bp: RbjBandpass,
    last_out: f64,
}

impl BandedMode {
    fn new(fs: f64, min_hz: f64) -> Self {
        let max_d = ((fs / min_hz.max(20.0)).ceil() as usize) + 16;
        Self {
            active: false,
            base_freq_hz: 440.0,
            current_freq_hz: 440.0,
            q_open: 20.0,
            q_cur: 20.0,
            g_open: 0.99,
            g_damped: 0.75,
            phi_in: 1.0,
            phi_out: 1.0,
            inj_scale: 1.0,
            dl: FracDelay::new(max_d, ThiranOrder::Order1),
            bp: RbjBandpass::new(fs, 440.0, 20.0),
            last_out: 0.0,
        }
    }

    fn clear(&mut self) {
        self.active = false;
        self.dl.clear();
        self.bp.clear();
        self.last_out = 0.0;
    }

    #[allow(clippy::too_many_arguments)]
    fn configure(
        &mut self,
        fs: f64,
        freq_hz: f64,
        t60_open: f64,
        t60_damped: f64,
        q_nom: f64,
        phi_in: f64,
        phi_out: f64,
        mass: f64,
        pitch_bend_ratio: f64,
    ) {
        self.clear();
        let f_bent = freq_hz * pitch_bend_ratio;
        if !f_bent.is_finite() || f_bent < 20.0 || f_bent >= 0.44 * fs {
            return;
        }
        let max_d = (self.dl.max_delay().saturating_sub(3)) as f64;
        if fs / f_bent > max_d {
            return;
        }

        let sigma_open = LN_1000 / t60_open.max(0.015);
        // Keep bandpass bandwidth >= 2.5x wider than modal decay bandwidth so the
        // exact group-delay-compensated gain g_m = (1 - Q*sigma/(pi*f)) * exp(-sigma/f)
        // produces exact target T60 with zero sample-rate drift.
        let q_max_stable = (0.38 * PI * f_bent / sigma_open).clamp(3.0, 40.0);
        let q_open = q_nom.clamp(6.0, 38.0).min(q_max_stable);

        let g_open = ((1.0 - (q_open * sigma_open) / (PI * f_bent)) * (-sigma_open / f_bent).exp())
            .clamp(0.05, 1.0 - 1e-7);

        let sigma_damp = LN_1000 / t60_damped.max(0.04);
        let q_damp = q_open.min(2.6);
        let g_damped = ((1.0 - (q_damp * sigma_damp) / (PI * f_bent)).max(0.02)
            * (-sigma_damp / f_bent).exp())
        .clamp(0.02, g_open);

        self.active = true;
        self.base_freq_hz = freq_hz;
        self.current_freq_hz = f_bent;
        self.q_open = q_open;
        self.q_cur = q_open;
        self.g_open = g_open;
        self.g_damped = g_damped;
        self.phi_in = phi_in;
        self.phi_out = phi_out;

        // Sample-rate-invariant residue normalization:
        // loop effective period is (fs / f_m) * (1 + Q_m / pi), so scaling force injection by
        // (1 + Q_m / pi) / (f_m * 2 * mass) makes modal amplitude depend strictly on the
        // continuous-time mallet impulse spectrum |F_hat(f_m)| independent of fs and Q_m!
        self.inj_scale = (phi_in * (1.0 + q_open / PI)) / (f_bent * (2.0 * mass).max(1e-4));

        let w = TAU * f_bent / fs;
        self.dl.set_delay_exact((fs / f_bent).clamp(1.6, max_d), w);
        self.bp.set_params(fs, f_bent, q_open);
    }

    fn update_tuning_and_q(&mut self, fs: f64, pitch_bend_ratio: f64, damp_amount: f64) {
        if !self.active {
            return;
        }
        let max_d = (self.dl.max_delay().saturating_sub(3)) as f64;
        let f_new = (self.base_freq_hz * pitch_bend_ratio).clamp(20.0, 0.44 * fs);
        let q_damp = self.q_open.min(2.6);
        let q_new = self.q_open + (q_damp - self.q_open) * damp_amount;

        let freq_changed = (f_new - self.current_freq_hz).abs() > 1e-4 * self.current_freq_hz;
        let q_changed = (q_new - self.q_cur).abs() > 1e-3;
        if freq_changed {
            self.current_freq_hz = f_new;
            let w = TAU * f_new / fs;
            self.dl.set_delay_exact((fs / f_new).clamp(1.6, max_d), w);
        }
        if freq_changed || q_changed {
            self.q_cur = q_new;
            self.bp.set_params(fs, self.current_freq_hz, q_new);
        }
    }

    #[inline]
    fn step(&mut self, mallet_force: f64, damp_amount: f64) -> f64 {
        if !self.active {
            return 0.0;
        }
        let delayed = self.dl.read_thiran_before_push();
        let filtered = self.bp.process(delayed);
        let g = self.g_open + (self.g_damped - self.g_open) * damp_amount;
        let fb = g * filtered;
        let inj = mallet_force * self.inj_scale;
        let next = fb + inj;
        if !next.is_finite() {
            self.clear();
            return 0.0;
        }
        self.dl.push(next);
        self.last_out = fb;
        fb * self.phi_out
    }

    fn flush_denormals(&mut self) {
        self.dl.flush_denormals();
        self.bp.flush_denormals();
        self.last_out = flush_denormal(self.last_out);
    }
}

/// Deterministic scatter in `[-1, 1)` for feature `slot`: `age == 0` gives a per-bar constant,
/// the instrument's running note counter gives per-stroke variation.
fn scatter(age: u64, note: u8, slot: u64) -> f64 {
    let seed = ((age << 8) ^ u64::from(note))
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ slot.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mut g = NoiseGen::new(seed);
    g.next_u64();
    g.next_u64();
    g.next_f64()
}

/// Short broadband contact transient (mallet knock, felt thud or metallic tick) that decays
/// exponentially; its colour runs from a low-passed thump to bright raw noise. An optional
/// resonant band adds a separate, faster-decaying knock (wood "tok", key thump, metal tick).
#[derive(Clone, Debug)]
struct ContactNoise {
    rng: NoiseGen,
    lp: OnePoleLp,
    env: f64,
    decay: f64,
    bright: f64,
    band: RbjBandpass,
    band_env: f64,
    band_decay: f64,
}

impl ContactNoise {
    fn new(fs: f64) -> Self {
        Self {
            rng: NoiseGen::new(1),
            lp: OnePoleLp::new(fs, 3000.0),
            env: 0.0,
            decay: 0.0,
            bright: 0.0,
            band: RbjBandpass::new(fs, 2000.0, 1.0),
            band_env: 0.0,
            band_decay: 0.0,
        }
    }

    fn clear(&mut self) {
        self.env = 0.0;
        self.band_env = 0.0;
        self.lp.clear();
        self.band.clear();
    }

    /// Arm a burst of peak level `amp` (rescaled so the spectral density is sample-rate
    /// independent), time constant `tau_s`, tone cutoff `cutoff_hz` and raw-noise mix `bright`.
    fn strike(&mut self, fs: f64, seed: u64, amp: f64, tau_s: f64, cutoff_hz: f64, bright: f64) {
        self.rng = NoiseGen::new(seed);
        self.lp.clear();
        self.lp.set_cutoff(fs, cutoff_hz);
        self.env = amp * (48_000.0 / fs).sqrt();
        self.decay = (-1.0 / (tau_s.max(1e-4) * fs)).exp();
        self.bright = bright;
        self.band_env = 0.0;
    }

    /// Add the resonant knock band (centre `hz`, quality `q`, peak level `amp`, time constant `tau_s`).
    fn arm_band(&mut self, fs: f64, hz: f64, q: f64, amp: f64, tau_s: f64) {
        self.band.clear();
        self.band.set_params(fs, hz.clamp(80.0, 0.44 * fs), q);
        self.band_env = amp * (48_000.0 / fs).sqrt();
        self.band_decay = (-1.0 / (tau_s.max(1e-4) * fs)).exp();
    }

    #[inline]
    fn step(&mut self) -> f64 {
        let main_on = self.env >= 1e-6;
        let band_on = self.band_env >= 1e-6;
        if !main_on && !band_on {
            return 0.0;
        }
        let white = self.rng.next_f64();
        let mut out = 0.0;
        if main_on {
            self.env *= self.decay;
            let toned = self.lp.process(white);
            out = self.env * (toned + self.bright * (white - toned));
        }
        if band_on {
            self.band_env *= self.band_decay;
            out += self.band.process(self.band_env * white);
        }
        out
    }
}

/// Per-mode loop parameters of one bar or tube strike.
struct ModeBank<'a> {
    ratios: &'a [f64],
    t60: &'a [f64],
    t60_damped: &'a [f64],
    q: &'a [f64],
    phi_in: &'a [f64],
    phi_out: &'a [f64],
}

/// One pre-allocated multi-mode banded-waveguide mallet voice.
#[derive(Clone, Debug)]
struct MalletVoice {
    active: bool,
    gate: bool,
    sustained: bool,
    sostenuto_held: bool,
    note: u8,
    age: u64,
    salt: u64,
    fan_scale: f64,
    shimmer_from: usize,
    shimmer_drive: f64,
    base_hz: f64,
    modes: [BandedMode; MAX_MODES],
    hammer: StulovHammer,
    z_bar: f64,
    tube: RbjBandpass,
    has_tube: bool,
    tube_gain: f64,
    direct_fund_gain: f64,
    vibe_tilt_lp: OnePoleLp,
    contact: ContactNoise,
    tube_q: f64,
    recent: f64,
    damp_amount: f64,
    damp_target: f64,
    pan_l: f64,
    pan_r: f64,
    env_sq: f64,
    reg_gain: f64,
}

impl MalletVoice {
    fn new(kind: MalletKind, fs: f64) -> Self {
        let mins = kind.min_mode_hz();
        let modes = std::array::from_fn(|m| BandedMode::new(fs, mins[m]));
        let default_hammer = StulovHammerParams::from_contact_time(0.022, 2.4, 0.30, 0.0004, 2.2, 0.0025);
        Self {
            active: false,
            gate: false,
            sustained: false,
            sostenuto_held: false,
            note: 60,
            age: 0,
            salt: 0,
            fan_scale: 1.0,
            shimmer_from: MAX_MODES,
            shimmer_drive: 0.0,
            base_hz: 261.625565,
            modes,
            hammer: StulovHammer::new(default_hammer),
            z_bar: 20.0,
            tube: RbjBandpass::new(fs, 261.625565, 20.0),
            has_tube: false,
            tube_gain: 0.0,
            direct_fund_gain: 1.0,
            vibe_tilt_lp: OnePoleLp::new(fs, 3200.0),
            contact: ContactNoise::new(fs),
            tube_q: 20.0,
            recent: 0.0,
            damp_amount: 0.0,
            damp_target: 0.0,
            pan_l: 0.707,
            pan_r: 0.707,
            env_sq: 0.0,
            reg_gain: 1.0,
        }
    }

    fn clear(&mut self) {
        self.active = false;
        self.gate = false;
        self.sustained = false;
        self.sostenuto_held = false;
        for m in &mut self.modes {
            m.clear();
        }
        self.hammer.clear();
        self.tube.clear();
        self.vibe_tilt_lp.clear();
        self.contact.clear();
        self.recent = 0.0;
        self.damp_amount = 0.0;
        self.damp_target = 0.0;
        self.env_sq = 0.0;
    }

    /// Configure the mode loops of one strike. `bright` tilts upper-mode strike energy with
    /// velocity, `irregular` scatters the per-bar decay times (fixed per note) and
    /// `contact_scatter` varies the per-stroke contact position (fixed per stroke).
    #[allow(clippy::too_many_arguments)]
    fn set_modes(
        &mut self,
        fs: f64,
        base_hz: f64,
        bend_ratio: f64,
        mass: f64,
        bank: &ModeBank,
        bright: f64,
        irregular: f64,
        contact_scatter: f64,
    ) {
        for m in 0..bank.ratios.len() {
            let bar = scatter(self.salt, self.note, 16 + m as u64);
            let stroke = scatter(self.age.wrapping_add(self.salt), self.note, 1 + m as u64);
            let tilt = bright.powf(0.5 * m.min(2) as f64);
            let position = 1.0 + contact_scatter * stroke * if m == 0 { 0.3 } else { 1.0 };
            // Individual instruments differ a little in their upper bar modes, never the pitch mode.
            let detune = if self.salt != 0 && m > 0 {
                1.0 + 0.005 * scatter(self.salt, self.note, 80 + m as u64)
            } else {
                1.0
            };
            self.modes[m].configure(
                fs,
                base_hz * bank.ratios[m] * detune,
                bank.t60[m] * (1.0 + irregular * bar),
                bank.t60_damped[m],
                bank.q[m],
                bank.phi_in[m] * tilt * position,
                bank.phi_out[m],
                mass,
                bend_ratio,
            );
        }
    }

    /// Fractional detune of a split bar-mode partner: fixed per bar and instrument, 0.02..0.07 %.
    fn split_partner(&self, slot: u64) -> f64 {
        0.0002 + 0.0005 * scatter(self.salt, self.note, slot).abs()
    }

    /// Relative detune of a fixed-pitch frame resonance, per instrument (zero for the reference).
    fn frame_detune(&self, slot: u64) -> f64 {
        if self.salt == 0 {
            0.0
        } else {
            0.03 * scatter(self.salt, 0, slot)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn trigger(
        &mut self,
        kind: MalletKind,
        fs: f64,
        note: u8,
        velocity: u8,
        brightness: f64,
        soft_pedal: f64,
        pitch_bend_semi: f64,
        age: u64,
        salt: u64,
    ) {
        let vel_raw = velocity_norm(velocity).max(1.0 / 127.0);
        let vel = (vel_raw * (1.0 - 0.30 * soft_pedal)).clamp(0.01, 1.0);

        let (lo_midi, hi_midi) = kind.compass();
        let span = (hi_midi.saturating_sub(lo_midi)).max(1) as f64;
        let u = ((f64::from(note) - f64::from(lo_midi)) / span).clamp(0.0, 1.0);

        let raw_hz = midi_to_hz(note);
        let f_min = match kind {
            MalletKind::Marimba => 50.0,
            MalletKind::Vibraphone => 125.0,
            MalletKind::Celesta => 180.0,
            MalletKind::Glockenspiel => 300.0,
            MalletKind::TubularChimes => 150.0,
        };
        let base_hz = raw_hz.clamp(f_min, (0.36 * fs).min(4600.0));
        let bend_ratio = 2.0_f64.powf(pitch_bend_semi / 12.0);

        self.clear();
        self.active = true;
        self.gate = true;
        self.sustained = false;
        self.sostenuto_held = false;
        self.note = note;
        self.age = age;
        self.salt = salt;
        self.fan_scale = 1.0;
        self.shimmer_from = MAX_MODES;
        self.shimmer_drive = 0.0;
        self.base_hz = base_hz;
        self.damp_amount = 0.0;
        self.damp_target = 0.0;

        // Physical stereo bar-rack pan (bass left -> treble right)
        let pan = (u - 0.5) * 0.62;
        let ang = (pan + 0.5) * std::f64::consts::FRAC_PI_2;
        self.pan_l = ang.cos();
        self.pan_r = ang.sin();

        // Every stroke lands a little differently: mallet hardness, speed, and the strength and
        // length of the contact transient (`stroke` seeds the per-stroke scatter streams).
        let stroke = age.wrapping_add(salt);
        let s_hard = scatter(stroke, note, 41);
        let s_amp = scatter(stroke, note, 42);
        let s_tau = scatter(stroke, note, 43);
        // Brightness adjusts mallet hardness (shorter contact time -> brighter overtones)
        let hard_scale = (1.30 - 0.58 * brightness).clamp(0.65, 1.45) * (1.0 + 0.12 * s_hard);
        // Smooth physical strike velocity (m/s) yielding ~32 dB dynamic range & monotonic centroid;
        // each stroke lands with a slightly different force.
        let drive = 0.16 + 4.4 * vel.powf(1.65);
        // Long-ringing vibraphone bars stack up in pedalled chords, so the loudest blows grow
        // more slowly past mezzo-forte (a player's wrists ease off) and stay clear of the clipper.
        let drive = match kind {
            MalletKind::Vibraphone if drive > 2.2 => 2.2 + 0.25 * (drive - 2.2),
            _ => drive,
        };
        let v_strike = drive * (1.0 + 0.07 * scatter(stroke, note, 0));
        // Contact transient level follows the strike speed (1.0 at about velocity 110).
        let knock = (v_strike / 3.6).powf(1.3);
        let seed = stroke.wrapping_mul(0x2545_f491_4f6c_dd1d) ^ u64::from(note);
        let amp_var = 1.0 + 0.25 * s_amp;
        let tau_var = 1.0 + 0.25 * s_tau;

        match kind {
            MalletKind::Marimba => {
                // Arch-undercut rosewood bar: 1 : 4 : 10 : 18.2 : 27.5
                // Yarn-wrapped rubber mallet: soft yarn at pp (tau_c ~ 3.4 ms) compresses into
                // firm rubber core at ff (tau_c ~ 0.6 ms), naturally revealing the 1:4:10 knock.
                // Two mallets alternate: the left and right hand differ a little in hardness.
                let hard_scale = hard_scale * if age % 2 == 0 { 0.88 } else { 1.12 };
                let touch = (1.42 - 0.85 * vel).clamp(0.55, 1.45);
                let mass = 0.022;
                let tau_c = (0.00155 * (261.63 / base_hz).powf(0.5).clamp(0.30, 1.5) * hard_scale * touch)
                    .clamp(0.0003, 0.0034);
                let hparams = StulovHammerParams::from_contact_time(mass, 2.6, 0.34, 0.00035, 2.2, tau_c);
                self.hammer = StulovHammer::new(hparams);
                self.z_bar = 14.0;
                self.hammer.strike(v_strike);

                let t1 = (2.3 * (261.63 / base_hz).powf(0.28)).clamp(0.85, 3.0);
                let t2 = (0.26 * (261.63 / base_hz).powf(0.22)).clamp(0.10, 0.42);
                let t3 = (0.088 * (261.63 / base_hz).powf(0.15)).clamp(0.045, 0.14);
                let bank = ModeBank {
                    ratios: kind.modal_ratios(),
                    t60: &[t1, t2, t3, 0.045, 0.026],
                    t60_damped: &[0.20, 0.11, 0.07, 0.05, 0.04],
                    q: &[20.0, 20.0, 18.0, 16.0, 14.0],
                    phi_in: &[1.00, 0.80, 0.62, 0.40, 0.26],
                    phi_out: &[1.00, 0.80, 0.62, 0.40, 0.26],
                };
                self.set_modes(fs, base_hz, bend_ratio, mass, &bank, 0.6 + 0.8 * vel, 0.06, 0.45);

                // Wooden knock of rubber on rosewood: a dull thud plus the dry "tok" of the wood
                // itself, both heard before the tube has built up the tone.
                self.contact.strike(fs, seed, 0.34 * knock * amp_var, 0.0042 * tau_var, 2600.0 / hard_scale, 0.15);
                self.contact.arm_band(
                    fs,
                    (2000.0 + 900.0 * u) / hard_scale.sqrt(),
                    0.9,
                    MARIMBA_TOK * knock * amp_var * (1.0 - 0.5 * u),
                    0.0030 * tau_var,
                );

                // Quarter-wave tube resonator tuned to f1: long, strong tubes under the low bars
                // carry the fundamental, short tubes under the high bars leave the bar in front.
                self.has_tube = true;
                self.tube_q = 26.0 - 12.0 * u;
                self.tube.set_params(fs, (base_hz * bend_ratio).clamp(40.0, 0.44 * fs), self.tube_q);
                self.direct_fund_gain = 0.15 + 0.45 * u;
                self.tube_gain = 1.25 - 0.65 * u;
                self.reg_gain = (261.63 / base_hz).powf(0.10).clamp(0.75, 1.25);
            }
            MalletKind::Vibraphone => {
                // Undercut aluminum bar: 1 : 4 : 9.85 : 17.5 : 26.4 : 36.2
                let touch = (1.30 - 0.60 * vel).clamp(0.6, 1.35);
                let mass = 0.026;
                let tau_c = (0.0019 * (440.0 / base_hz).powf(0.5).clamp(0.45, 1.4) * hard_scale * touch)
                    .clamp(0.0004, 0.0038);
                let hparams = StulovHammerParams::from_contact_time(mass, 2.2, 0.24, 0.00030, 2.2, tau_c);
                self.hammer = StulovHammer::new(hparams);
                self.z_bar = 26.0;
                self.hammer.strike(v_strike);

                let t1 = (6.4 * (440.0 / base_hz).powf(0.20)).clamp(3.6, 8.8);
                let t2 = (2.5 * (440.0 / base_hz).powf(0.20)).clamp(1.2, 3.8);
                let t3 = (1.0 * (440.0 / base_hz).powf(0.15)).clamp(0.45, 1.5);
                // Slots 6..9: the bar's torsional and higher inharmonic modes, a metallic shimmer
                // that rings out within a fraction of a second.
                let mut ratios = [0.0; 10];
                ratios[..6].copy_from_slice(kind.modal_ratios());
                ratios[6..].copy_from_slice(&[6.43, 12.9, 21.7, 31.0]);
                let bank = ModeBank {
                    ratios: &ratios,
                    t60: &[t1, t2, t3, 0.50, 0.22, 0.13, 0.55, 0.30, 0.16, 0.09],
                    t60_damped: &[0.34, 0.22, 0.14, 0.09, 0.07, 0.05, 0.08, 0.06, 0.05, 0.04],
                    q: &[24.0, 24.0, 22.0, 20.0, 18.0, 16.0, 20.0, 18.0, 16.0, 14.0],
                    phi_in: &[1.00, 0.68, 0.50, 0.30, 0.18, 0.11, VIBE_METAL_IN, VIBE_METAL_IN, VIBE_METAL_IN, VIBE_METAL_IN],
                    phi_out: &[1.00, 0.68, 0.50, 0.30, 0.18, 0.11, VIBE_METAL_OUT[0], VIBE_METAL_OUT[1], VIBE_METAL_OUT[2], VIBE_METAL_OUT[3]],
                };
                self.set_modes(fs, base_hz, bend_ratio, mass, &bank, 0.7 + 0.6 * vel, 0.08, 0.45);

                // Cord on aluminium: a soft tick plus the bright metallic click of the contact.
                self.contact.strike(fs, seed, 0.22 * knock * amp_var, 0.0030 * tau_var, 5500.0 / hard_scale, 0.50);
                self.contact.arm_band(fs, 4800.0 / hard_scale.sqrt(), 1.2, VIBE_TICK * knock * knock.sqrt() * amp_var, 0.0018 * tau_var);

                // Quarter-wave aluminum resonator tube with motorized butterfly fan tremolo;
                // the bar's own radiation stays well in front of the tube.
                self.has_tube = true;
                self.tube_q = 21.0;
                self.tube.set_params(fs, (base_hz * bend_ratio).clamp(80.0, 0.44 * fs), self.tube_q);
                self.direct_fund_gain = 0.52;
                self.tube_gain = 0.55;
                self.vibe_tilt_lp.set_cutoff(fs, (base_hz * 2.6).clamp(700.0, 0.40 * fs));
                // Each tube has its own fan disc opening: the tremolo is deeper under the low bars.
                self.fan_scale = 1.15 - 0.34 * u;
                // The metal modes ring from the contact's own burst, not the smooth bar force.
                self.shimmer_from = 6;
                self.shimmer_drive = VIBE_SHIMMER_DRIVE * (v_strike / 2.3);
                self.reg_gain = (440.0 / base_hz).powf(0.08).clamp(0.80, 1.20);
            }
            MalletKind::Celesta => {
                // Free-free uniform steel bar: 1 : 2.756 : 5.404 : 8.933 : 13.344 : 18.64
                // Small piano-treble felt hammer: silky warm at pp (tau_c ~ 1.7 ms), crisp glassy
                // bell sparkle at ff (tau_c ~ 0.3 ms).
                let touch = (1.55 - 0.95 * vel).clamp(0.55, 1.55);
                let mass = 0.0055;
                let tau_c = (0.00068 * (523.25 / base_hz).powf(0.7).clamp(0.25, 1.4) * hard_scale * touch)
                    .clamp(0.00015, 0.0016);
                let hparams = StulovHammerParams::from_contact_time(mass, 2.7, 0.32, 0.00020, 2.2, tau_c);
                self.hammer = StulovHammer::new(hparams);
                self.z_bar = 32.0;
                self.hammer.strike(v_strike);

                let t1 = (3.6 * (523.25 / base_hz).powf(0.24)).clamp(1.4, 4.8);
                let t2 = (0.88 * (523.25 / base_hz).powf(0.20)).clamp(0.35, 1.30);
                let t3 = (0.34 * (523.25 / base_hz).powf(0.15)).clamp(0.14, 0.52);
                // Slots 6, 7: split partners of bar modes 2 and 3 (a bar is never perfectly
                // symmetric); their slow beating moves the spectrum of the decay without
                // rippling the overall level.
                let mut ratios = [0.0; 8];
                ratios[..6].copy_from_slice(kind.modal_ratios());
                ratios[6] = ratios[1] * (1.0 + self.split_partner(70));
                ratios[7] = ratios[2] * (1.0 + self.split_partner(71));
                let bank = ModeBank {
                    ratios: &ratios,
                    t60: &[t1, t2, t3, 0.26, 0.15, 0.08, 0.90 * t2, 0.90 * t3],
                    t60_damped: &[0.20, 0.12, 0.08, 0.06, 0.05, 0.04, 0.12, 0.08],
                    q: &[24.0, 24.0, 22.0, 20.0, 18.0, 16.0, 24.0, 22.0],
                    phi_in: &[1.00, 0.55, 0.48, 0.52, 0.36, 0.24, SPLIT_PARTNER, 0.9 * SPLIT_PARTNER],
                    phi_out: &[1.00, -0.82, -0.66, 0.52, 0.36, 0.24, -0.82, -0.66],
                };
                self.set_modes(fs, base_hz, bend_ratio, mass, &bank, 0.6 + 0.8 * vel, 0.12, 0.40);

                // Felt hammer meeting the bar: a soft thud with a little tick on top, and the
                // action's own key and hammer thump that every key plays a little differently.
                self.contact.strike(fs, seed, 0.30 * knock * amp_var, 0.0055 * tau_var, 1700.0 / hard_scale, 0.18);
                self.contact.arm_band(fs, 480.0 * (1.0 + 0.15 * s_hard), 1.3, CELESTA_THUMP * knock.sqrt() * (1.0 + 0.5 * s_amp), 0.0090 * tau_var);

                // Wooden box under the bar: strong and broad for low bars, faint for high ones.
                self.has_tube = true;
                self.tube_q = 14.0 - 6.0 * u;
                self.tube.set_params(fs, (base_hz * bend_ratio).clamp(120.0, 0.44 * fs), self.tube_q);
                self.direct_fund_gain = 0.62;
                self.tube_gain = 0.60 - 0.30 * u;
                self.reg_gain = (523.25 / base_hz).powf(0.08).clamp(0.75, 1.20);
            }
            MalletKind::Glockenspiel => {
                // Free-free uniform steel bar: 1 : 2.756 : 5.404 : 8.933
                let touch = (1.25 - 0.50 * vel).clamp(0.7, 1.3);
                let mass = 0.012;
                let tau_c = (0.00025 * (1046.5 / base_hz).powf(0.6).clamp(0.4, 1.3) * hard_scale * touch)
                    .clamp(0.00008, 0.0006);
                let hparams = StulovHammerParams::from_contact_time(mass, 1.5, 0.10, 0.00010, 2.2, tau_c);
                self.hammer = StulovHammer::new(hparams);
                self.z_bar = 42.0;
                self.hammer.strike(v_strike);

                let t1 = (4.4 * (1046.5 / base_hz).powf(0.22)).clamp(1.8, 5.8);
                let t2 = (1.35 * (1046.5 / base_hz).powf(0.20)).clamp(0.55, 2.0);
                let t3 = (0.55 * (1046.5 / base_hz).powf(0.18)).clamp(0.22, 0.85);
                // Slots 4, 5: the next two bar modes; 6, 7: split partners of the two lowest
                // modes; 8, 9: the frame the bars rest on, ringing at fixed pitches that keep
                // the highest bars from sounding like pure sines.
                let frame_hz = [3150.0, 6000.0].map(|hz| hz * (1.0 + self.frame_detune(hz as u64)));
                let mut ratios = [0.0; 10];
                ratios[..4].copy_from_slice(kind.modal_ratios());
                ratios[4] = 13.344;
                ratios[5] = 18.640;
                ratios[6] = ratios[1] * (1.0 + self.split_partner(70));
                ratios[7] = ratios[2] * (1.0 + self.split_partner(71));
                ratios[8] = frame_hz[0] / base_hz;
                ratios[9] = frame_hz[1] / base_hz;
                let bank = ModeBank {
                    ratios: &ratios,
                    t60: &[t1, t2, t3, 0.30, 0.16, 0.09, 0.90 * t2, 0.90 * t3, 0.30, 0.16],
                    t60_damped: &[0.55, 0.28, 0.15, 0.09, 0.06, 0.05, 0.28, 0.15, 0.09, 0.06],
                    q: &[26.0, 26.0, 24.0, 22.0, 20.0, 18.0, 26.0, 24.0, 12.0, 12.0],
                    phi_in: &[1.00, 0.64, 0.52, 0.52, 0.28, 0.18, SPLIT_PARTNER, 0.9 * SPLIT_PARTNER, 0.90, 0.90],
                    phi_out: &[1.00, -0.90, 0.72, 0.52, 0.28, 0.18, -0.90, 0.72, FRAME_OUT[0], FRAME_OUT[1]],
                };
                self.set_modes(fs, base_hz, bend_ratio, mass, &bank, 0.7 + 0.6 * vel, 0.10, 0.40);

                // Hard-mallet metallic ping: bright broadband tick.
                self.contact.strike(fs, seed, 0.30 * knock * amp_var, 0.0022 * tau_var, 9000.0 / hard_scale, 0.75);

                // The frame rings from the contact's own burst, like the vibraphone's metal modes.
                self.shimmer_from = 8;
                self.shimmer_drive = FRAME_SHIMMER_DRIVE * (1.0 + 1.5 * u) * (v_strike / 2.6).sqrt();

                self.has_tube = false;
                self.direct_fund_gain = 1.0;
                self.tube_gain = 0.0;
                self.reg_gain = (1046.5 / base_hz).powf(0.06).clamp(0.72, 1.15);
            }
            MalletKind::TubularChimes => {
                // Free-free cylindrical tube modes: modes 4, 5, 6 (ratios 8.933, 13.344, 18.640)
                // sit near 2:3:4 -> perceived virtual strike pitch at f_strike = f_4 / 2!
                // Setting f_tube = 2 * base_hz / 8.933 places mode 4 exactly on 2 * base_hz.
                let touch = (1.20 - 0.40 * vel).clamp(0.8, 1.25);
                let mass = 0.045;
                let tau_c = (0.00024 * (1.0 - 0.20 * u) * hard_scale * touch).clamp(0.00008, 0.0007);
                let hparams = StulovHammerParams::from_contact_time(mass, 1.8, 0.14, 0.00014, 2.2, tau_c);
                self.hammer = StulovHammer::new(hparams);
                self.z_bar = 55.0;
                self.hammer.strike(v_strike);

                let f_tube = (2.0 * base_hz) / 8.933;
                // Modes 1..3 = hum modes below the strike pitch; modes 4..6 = the 2:3:4 strike
                // triad that sets the virtual pitch; modes 7..8 = beating partners of modes 4 and
                // 5; modes 9..10 = free-free modes 7 and 8, the short-lived metallic clang.
                let ratios = [1.000, 2.756, 5.404, 8.933, 13.344, 18.640, 8.933, 13.344, 24.820, 31.870];
                let t60 = [3.6, 4.4, 5.0, 5.8, 5.2, 3.4, 6.4, 5.6, 0.55, 0.38];
                let damped = [0.70, 0.55, 0.45, 0.40, 0.35, 0.30, 0.40, 0.35, 0.15, 0.12];
                let q = [14.0, 18.0, 22.0, 26.0, 26.0, 24.0, 26.0, 26.0, 24.0, 22.0];
                let phi_in = [0.40, 0.50, 0.52, 0.90, 1.30, 1.60, 0.45, 0.50, 0.55, 0.60];
                // Pickup signs follow each tube mode's shape at the listening point; they spread
                // the mode phases so the 2:3:4 triad does not stack into one sharp pulse.
                let phi_out = [0.34, -0.44, 0.46, -0.90, 1.15, -1.40, 0.32, -0.38, 0.80, -0.80];
                // Asymmetric doublet partners at +0.8 Hz / +1.3 Hz give the slow bell beating while
                // the dominant spectral peaks stay on the strike triad.
                let offsets = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.8, 1.3, 0.0, 0.0];
                // Every tube splits its doublets a little differently, and no two blows excite
                // the strike modes quite alike.
                // A harder blow excites the upper tube modes and the clang more than the hum.
                let bright = 0.35 + vel;
                for m in 0..ratios.len() {
                    let stroke = scatter(age.wrapping_add(salt), note, 1 + m as u64);
                    let bar = scatter(salt, note, 70 + m as u64);
                    let tilt = bright.powf([0, 0, 0, 1, 1, 1, 1, 1, 2, 2][m] as f64);
                    let doublet = if m == 6 || m == 7 { 1.0 + 0.25 * bar } else { 1.0 };
                    let detune = if salt != 0 && matches!(m, 0 | 1 | 2 | 8 | 9) {
                        1.0 + 0.005 * scatter(salt, note, 80 + m as u64)
                    } else {
                        1.0
                    };
                    self.modes[m].configure(
                        fs,
                        f_tube * ratios[m] * detune + offsets[m] * (1.0 + 0.35 * bar),
                        t60[m] * (1.0 + 0.08 * bar),
                        damped[m],
                        q[m],
                        phi_in[m] * tilt * (1.0 + 0.35 * stroke) * doublet,
                        phi_out[m],
                        mass,
                        bend_ratio,
                    );
                }

                // Hard clang of the hammer on the tube's cap.
                self.contact.strike(fs, seed, 0.24 * knock * amp_var, 0.0060 * tau_var, 6500.0 / hard_scale, 0.50);

                self.has_tube = false;
                self.direct_fund_gain = 1.0;
                self.tube_gain = 0.0;
                self.reg_gain = (349.23 / base_hz).powf(0.08).clamp(0.80, 1.22);
            }
        }

        self.reg_gain *= 10.0_f64.powf(register_trim_db(kind, note) / 20.0);
        self.recent = 1.0;
        self.env_sq = (v_strike * v_strike) * 0.05;
    }

    fn update_control_grid(&mut self, fs: f64, pitch_bend_ratio: f64) {
        if !self.active {
            return;
        }
        for m in &mut self.modes {
            m.update_tuning_and_q(fs, pitch_bend_ratio, self.damp_amount);
        }
        if self.has_tube {
            let f_tube = (self.base_hz * pitch_bend_ratio).clamp(40.0, 0.44 * fs);
            let q_eff = self.tube_q + (2.5 - self.tube_q) * self.damp_amount;
            self.tube.set_params(fs, f_tube, q_eff);
        }
    }

    #[inline]
    fn step(
        &mut self,
        kind: MalletKind,
        os: usize,
        dt_s: f64,
        damp_slew: f64,
        vibe_lfo: f64,
        vibe_depth: f64,
    ) -> f64 {
        if !self.active {
            return 0.0;
        }
        let vibe_depth = vibe_depth * self.fan_scale;

        // Smooth damper bar engagement
        self.damp_amount += damp_slew * (self.damp_target - self.damp_amount);

        // Oversampled Stulov implicit nonlinear mallet contact
        let mut force_avg = 0.0;
        if self.hammer.is_active() {
            // Driving-point bar velocity reaction from currently active modes
            let mut v_bar = 0.0;
            for m in &self.modes {
                if m.active {
                    v_bar += 0.12 * m.phi_in * m.last_out;
                }
            }
            if os == 2 {
                let f0 = self.hammer.step(dt_s, v_bar, self.z_bar);
                let f1 = self.hammer.step(dt_s, v_bar, self.z_bar);
                force_avg = 0.5 * (f0 + f1);
            } else {
                force_avg = self.hammer.step(dt_s, v_bar, self.z_bar);
            }
        }

        let tick = self.contact.step();

        // Step all banded waveguide modes
        let mut mode0 = 0.0;
        let mut upper_sum = 0.0;
        for (idx, m) in self.modes.iter_mut().enumerate() {
            if !m.active {
                continue;
            }
            let force = if idx >= self.shimmer_from { self.shimmer_drive * tick } else { force_avg };
            let y = m.step(force, self.damp_amount);
            if idx == 0 {
                mode0 = y;
            } else {
                upper_sum += y;
            }
        }

        // Resonator tube + Vibraphone motorized butterfly fan tremolo
        let out = if self.has_tube {
            let tube_out = self.tube.process(mode0);
            if matches!(kind, MalletKind::Vibraphone) && vibe_depth > 1e-4 {
                // Butterfly disc modulates resonator tube opening (4.8..5.2 dB envelope depth)
                // plus subtle low-pass reflection tilt when disc closes.
                let disc_gain = 1.0 + 0.44 * vibe_depth * vibe_lfo;
                let fund = self.direct_fund_gain * mode0 + self.tube_gain * tube_out * disc_gain;
                let raw = fund + upper_sum;
                let dark = self.vibe_tilt_lp.process(raw);
                let tilt_mix = (0.34 * vibe_depth * (0.5 - 0.5 * vibe_lfo)).clamp(0.0, 0.5);
                raw * (1.0 - tilt_mix) + dark * tilt_mix
            } else {
                self.direct_fund_gain * mode0 + self.tube_gain * tube_out + upper_sum
            }
        } else {
            mode0 + upper_sum
        };

        let scaled = (out + tick) * self.reg_gain;
        self.env_sq = 0.9985 * self.env_sq + 0.0015 * (scaled * scaled);

        if !self.hammer.is_active() && !self.gate && self.env_sq < 1e-13 {
            self.clear();
            return 0.0;
        }
        scaled
    }

    fn flush_denormals(&mut self) {
        for m in &mut self.modes {
            if m.active {
                m.flush_denormals();
            }
        }
        self.tube.flush_denormals();
        self.vibe_tilt_lp.flush_denormals();
        self.env_sq = flush_denormal(self.env_sq);
    }
}

/// Optional shared wooden cabinet resonance for Celesta / Marimba frame coloration.
fn build_mallet_cabinet(kind: MalletKind, fs: f64) -> Option<BodyResonator> {
    match kind {
        MalletKind::Celesta => {
            let modes = [
                ModalSpec::from_q(260.0, 12.0, 0.72, 0.64),
                ModalSpec::from_q(415.0, 14.0, -0.58, -0.66),
                ModalSpec::from_q(610.0, 15.0, 0.52, 0.46),
                ModalSpec::from_q(850.0, 16.0, -0.44, -0.50),
                ModalSpec::from_q(1140.0, 17.0, 0.38, 0.34),
                ModalSpec::from_q(1480.0, 18.0, 0.32, 0.38),
            ];
            let mut body =
                BodyResonator::new_8line(fs, 1200.0, &modes, 0.055, 0.020, 4600.0, Some(130.0));
            body.set_band_gains(0.65, 0.75);
            Some(body)
        }
        _ => None,
    }
}

/// Real-time physical-modeling banded-waveguide mallet instrument (`PhysInstrument`).
#[derive(Clone, Debug)]
pub struct MalletInstrument {
    kind: MalletKind,
    sample_rate: f64,
    dt: f64,
    os: usize,
    dt_s: f64,
    voices: Vec<MalletVoice>,
    cabinet: Option<BodyResonator>,
    room: RoomFdn,

    // Continuous physical controls
    sustain: f64,
    soft: f64,
    sostenuto: f64,
    volume: f64,
    volume_smooth: f64,
    modulation: f64,
    modulation_smooth: f64,
    brightness: f64,
    pitch_bend_semi: f64,
    pitch_bend_smooth: f64,

    // Motorized vibraphone butterfly fan LFO phase (deterministic per-sample advance), its
    // slow rate / depth wander and this instrument's own motor speed offset.
    fan_phase: f64,
    fan_rate_drift: SlowDrift,
    fan_depth_drift: SlowDrift,
    fan_rate_mod: f64,
    fan_depth_mod: f64,
    fan_rate_scale: f64,
    salt: u64,

    // Sample-rate-invariant counters (chunk-size deterministic)
    sample_index: u64,
    note_counter: u64,
    tail_samples: u64,
    chord_gain: f64,
    chord_decay: f64,
    chord_attack: f64,
    chord_release: f64,
    damp_slew: f64,
    ctrl_slew: f64,
    output_gain: f64,
}

impl MalletInstrument {
    /// Construct any mallet / percussion family instrument at `sample_rate` Hz.
    pub fn new(kind: MalletKind, sample_rate: f32) -> Self {
        Self::with_variation(kind, sample_rate, 0)
    }

    /// Construct an individual instrument: `variation == 0` is the reference instrument; any other
    /// value decorrelates its strokes and fan and gives it slightly different upper bar modes,
    /// tube damping, motor speed and level (never the pitch or loudness calibration).
    pub fn with_variation(kind: MalletKind, sample_rate: f32, variation: u64) -> Self {
        let salt = variation.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let vary = |slot: u64, amount: f64| {
            if salt == 0 {
                0.0
            } else {
                amount * scatter(salt, 0, slot)
            }
        };
        let fs = clamp_sample_rate(f64::from(sample_rate));
        let dt = 1.0 / fs;
        let os = oversample_factor(fs, 88_200.0).min(2);
        let dt_s = 1.0 / (fs * (os as f64));

        let mut voices = Vec::with_capacity(MALLET_VOICES);
        for _ in 0..MALLET_VOICES {
            voices.push(MalletVoice::new(kind, fs));
        }

        let cabinet = build_mallet_cabinet(kind, fs);
        let room = RoomFdn::new(
            fs,
            RoomFdnConfig {
                room_size: 0.92,
                rt60_low: 0.80,
                rt60_high: 0.35,
                damp_fc: 4200.0,
                mod_depth_ms: 0.25,
                er_mix: 0.32,
                wet_mix: 0.09,
            },
        );

        // Vibraphone defaults to classic jazz motorized fan speed (~4.1 Hz, 0.55 * 7.5 Hz);
        // setting PhysControl::Modulation to 0.0 stops the motor cleanly.
        let default_mod = if matches!(kind, MalletKind::Vibraphone) {
            0.55
        } else {
            0.0
        };

        let output_gain = 10.0_f64.powf(vary(1, 0.5) / 20.0) * match kind {
            MalletKind::Marimba => 0.323,
            MalletKind::Vibraphone => 0.187,
            MalletKind::Celesta => 0.283,
            MalletKind::Glockenspiel => 0.278,
            MalletKind::TubularChimes => 0.190,
        };

        Self {
            kind,
            sample_rate: fs,
            dt,
            os,
            dt_s,
            voices,
            cabinet,
            room,
            sustain: 0.0,
            soft: 0.0,
            sostenuto: 0.0,
            volume: 1.0,
            volume_smooth: 1.0,
            modulation: default_mod,
            modulation_smooth: default_mod,
            brightness: 0.5,
            pitch_bend_semi: 0.0,
            pitch_bend_smooth: 0.0,
            fan_phase: if salt == 0 { 0.0 } else { TAU * (0.5 + 0.5 * scatter(salt, 0, 2)) },
            fan_rate_drift: SlowDrift::new(salt ^ 0x51ed_270b, fs / FAN_TICK as f64, 0.05, 0.8),
            fan_depth_drift: SlowDrift::new(salt ^ 0x2f0e_1d63, fs / FAN_TICK as f64, 0.08, 0.5),
            fan_rate_mod: 1.0,
            fan_depth_mod: 1.0,
            fan_rate_scale: 1.0 + vary(3, 0.02),
            salt,
            sample_index: 0,
            note_counter: 0,
            tail_samples: 0,
            chord_gain: 1.0,
            chord_decay: (-dt / 0.20).exp(),
            chord_attack: one_pole_coeff(dt, 0.0006),
            chord_release: one_pole_coeff(dt, 0.25),
            damp_slew: one_pole_coeff(dt, 0.012),
            ctrl_slew: one_pole_coeff(dt, 0.010),
            output_gain,
        }
    }

    /// Construct a Rosewood Marimba with $\lambda/4$ tube resonator.
    pub fn marimba(sample_rate: f32) -> Self {
        Self::new(MalletKind::Marimba, sample_rate)
    }

    /// Construct an Aluminum Vibraphone with damper pedal & butterfly fan tremolo.
    pub fn vibraphone(sample_rate: f32) -> Self {
        Self::new(MalletKind::Vibraphone, sample_rate)
    }

    /// Construct a Celesta with uniform steel bars and soft piano-style felt hammers.
    pub fn celesta(sample_rate: f32) -> Self {
        Self::new(MalletKind::Celesta, sample_rate)
    }

    /// Construct a Glockenspiel with uniform steel bars and hard acrylic/brass mallets.
    pub fn glockenspiel(sample_rate: f32) -> Self {
        Self::new(MalletKind::Glockenspiel, sample_rate)
    }

    /// Construct Orchestral Tubular Chimes with virtual strike pitch and bell shimmer.
    pub fn tubular_chimes(sample_rate: f32) -> Self {
        Self::new(MalletKind::TubularChimes, sample_rate)
    }

    /// Mallet instrument variant.
    #[inline]
    pub fn kind(&self) -> MalletKind {
        self.kind
    }

    /// Configured Vibraphone butterfly fan rate in Hz (`0.0..=7.5 Hz`, `0.0` on other mallets).
    #[inline]
    pub fn vibraphone_fan_hz(&self) -> f64 {
        if matches!(self.kind, MalletKind::Vibraphone) {
            7.5 * self.modulation
        } else {
            0.0
        }
    }

    fn allocate_voice(&self, note: u8) -> usize {
        for (idx, v) in self.voices.iter().enumerate() {
            if v.active && v.note == note {
                return idx;
            }
        }
        for (idx, v) in self.voices.iter().enumerate() {
            if !v.active {
                return idx;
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
        best_idx
    }

    fn update_damper_targets(&mut self) {
        // Half-pedalling supported on Vibraphone & Chimes damper bar:
        // full sustain >= 0.95 => 0 damping; released => smooth felt contact (1 - lift)^3
        let lift = if self.kind.has_damper_bar() {
            self.sustain
        } else if self.sustain >= 0.5 {
            1.0
        } else {
            0.0
        };
        let pedal_damp = (1.0 - lift).powi(3);
        for v in &mut self.voices {
            if !v.active {
                continue;
            }
            if v.gate || v.sostenuto_held {
                v.damp_target = 0.0;
            } else {
                v.damp_target = pedal_damp;
                if pedal_damp > 0.5 {
                    v.sustained = false;
                }
            }
        }
    }
}

impl PhysInstrument for MalletInstrument {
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
        let idx = self.allocate_voice(note);
        self.voices[idx].trigger(
            self.kind,
            self.sample_rate,
            note,
            velocity,
            self.brightness,
            self.soft,
            self.pitch_bend_smooth,
            self.note_counter,
            self.salt,
        );
        self.tail_samples = (1.5 * self.sample_rate) as u64;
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
        self.update_damper_targets();
    }

    fn control(&mut self, control: PhysControl, value: f32) {
        if !value.is_finite() {
            return;
        }
        let val = f64::from(value);
        match control {
            PhysControl::Sustain => {
                self.sustain = val.clamp(0.0, 1.0);
                self.update_damper_targets();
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
                    for v in &mut self.voices {
                        v.sostenuto_held = false;
                    }
                    self.update_damper_targets();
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
            PhysControl::PitchBend => {
                self.pitch_bend_semi = val.clamp(-12.0, 12.0);
            }
            PhysControl::Breath | PhysControl::Stopped => {}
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
                v.damp_target = 1.0;
            }
        }
    }

    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = out_l.len().min(out_r.len());
        if frames == 0 {
            return;
        }

        let is_vibe = matches!(self.kind, MalletKind::Vibraphone);

        for frame in 0..frames {
            self.volume_smooth += self.ctrl_slew * (self.volume - self.volume_smooth);
            self.modulation_smooth += self.ctrl_slew * (self.modulation - self.modulation_smooth);
            self.pitch_bend_smooth +=
                self.ctrl_slew * (self.pitch_bend_semi - self.pitch_bend_smooth);

            // Vibraphone motorized butterfly fan LFO (0..7.5 Hz)
            let (vibe_lfo, vibe_depth) = if is_vibe && self.modulation_smooth > 1e-4 {
                if self.sample_index % FAN_TICK == 0 {
                    // The motor's speed wanders a few percent and each disc opens a little
                    // differently from turn to turn.
                    self.fan_rate_mod = 1.0 + FAN_RATE_WANDER * self.fan_rate_drift.tick();
                    self.fan_depth_mod = (1.0 + FAN_DEPTH_WANDER * self.fan_depth_drift.tick()).clamp(0.5, 1.5);
                }
                let fan_hz = 7.5 * self.modulation_smooth * self.fan_rate_mod * self.fan_rate_scale;
                self.fan_phase += TAU * fan_hz * self.dt;
                if self.fan_phase > TAU {
                    self.fan_phase -= TAU;
                }
                // Full tremolo depth whenever fan motor is running (smooth fade-in near 0)
                let depth = (self.modulation_smooth / 0.08).clamp(0.0, 1.0) * self.fan_depth_mod;
                (self.fan_phase.sin(), depth)
            } else {
                (0.0, 0.0)
            };

            // Update mode Q & pitch bend cleanly on a deterministic 64-sample grid
            if (self.sample_index & 63) == 0 {
                let bend_ratio = 2.0_f64.powf(self.pitch_bend_smooth / 12.0);
                let fs = self.sample_rate;
                for v in &mut self.voices {
                    if v.active {
                        v.update_control_grid(fs, bend_ratio);
                    }
                }
            }

            let mut mix_l = 0.0;
            let mut mix_r = 0.0;
            let mut any_active = false;
            let mut chord_load = 0.0;

            for v in &mut self.voices {
                if !v.active {
                    continue;
                }
                any_active = true;
                chord_load += v.recent;
                v.recent *= self.chord_decay;
                let y = v.step(
                    self.kind,
                    self.os,
                    self.dt_s,
                    self.damp_slew,
                    vibe_lfo,
                    vibe_depth,
                );
                mix_l += y * v.pan_l;
                mix_r += y * v.pan_r;
            }

            // Strokes of a chord are lighter than a single stroke: the more bars were struck in
            // the last moments, the lower each one sits in the mix (equal-power).
            let chord_target = 1.0 / chord_load.max(1.0).sqrt();
            let chord_coeff = if chord_target < self.chord_gain {
                self.chord_attack
            } else {
                self.chord_release
            };
            self.chord_gain += chord_coeff * (chord_target - self.chord_gain);
            mix_l *= self.chord_gain;
            mix_r *= self.chord_gain;

            let (dry_l, dry_r) = if let Some(cab) = &mut self.cabinet {
                let (cl, cr) = cab.process_mono(0.5 * (mix_l + mix_r));
                (0.70 * mix_l + 0.38 * cl, 0.70 * mix_r + 0.38 * cr)
            } else {
                (mix_l, mix_r)
            };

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
                self.volume_smooth = flush_denormal(self.volume_smooth);
                self.modulation_smooth = flush_denormal(self.modulation_smooth);
                self.pitch_bend_smooth = sanitize(self.pitch_bend_smooth);
            }
        }
    }

    fn is_active(&self) -> bool {
        self.tail_samples > 0 || self.voices.iter().any(|v| v.active)
    }
}
