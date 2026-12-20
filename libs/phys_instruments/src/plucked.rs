//! Physical-modeling plucked acoustic strings: Classical Nylon Guitar,
//! Steel-String Acoustic Guitar, Concert Harp, and Finnish Kantele.
//!
//! # Attribution & Clean-Room Provenance
//! Inspired by **Jyrki Alakuijala**'s `pajupilli` simulated-instrument family,
//! implemented as original clean-room `MIT OR Apache-2.0` Rust from first-principles
//! acoustic physics (Smith digital waveguides, Fletcher & Rossing coupled guitar
//! $A_0/T_1$ cavity-plate dynamics, Karjalainen & Välimäki dual-polarization
//! string and kantele termination modeling, and strictly passive WDF bridges).
//!
//! # Physics Summary
//! - Zero-DC finite-width raised-cosine velocity-wave pluck profile with exact
//!   $\sin(\pi n \beta)/n$ pluck-position comb and velocity-dependent finger/plectrum
//!   rounding (no white-noise Karplus–Strong bursts).
//! - Smooth finger-touch damping on re-pluck of a ringing string.
//! - Dual-polarization (`f64`) string waveguides (`FracDelay` Thiran-3,
//!   `PassiveLoss`, optional bounded-pole `DispersionCascade`, and strictly
//!   passive `CoupledBridge2x2` with WDF vertical inertance).
//! - Instrument-specific hybrid `BodyResonator` (Helmholtz $A_0$ + top $T_1$ +
//!   wood modes + 8-line passive FDN + Skudrzyk plate continuum), feedforward
//!   open-string sympathetic halo (Harp & Kantele), and alias-free
//!   `BandlimitedSquarer` knot-bar tension-modulation shimmer (Kantele).

use std::f64::consts::TAU;

use makepad_phys_dsp::{
    clamp_sample_rate, flush_denormal, one_pole_coeff, sanitize, sanitize_f32, soft_clip_c1,
    tau_alpha, BandlimitedSquarer, Biquad, BodyResonator, CoupledBridge2x2, DispersionCascade,
    FracDelay, MicArrayPreset, ModalSpec, NoiseGen, OnePoleLp, PassiveLoss, RoomFdn,
    RoomFdnConfig, StereoMicSource, ThiranOrder,
};

use crate::{midi_to_hz, velocity_norm, PhysControl, PhysInstrument};

const GUITAR_VOICES: usize = 16;
const HARP_VOICES: usize = 24;
const KANTELE_VOICES: usize = 16;
const MAX_SYM_STRINGS: usize = 12;

/// How strongly a hand or pick that is already plucking spares the next string
/// (`1 / (1 + STRUM_SHARE * recent_force)`): one hand delivers a limited impulse per gesture.
const STRUM_SHARE: f64 = 0.50;
/// Time constant (s) over which earlier plucks of the same gesture stop counting.
const STRUM_GESTURE_S: f64 = 0.050;

/// Plucked acoustic string instrument variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PluckedKind {
    /// Classical nylon-string acoustic guitar (warm $A_0/T_1$ body, soft finger pluck).
    NylonGuitar,
    /// Steel-string acoustic guitar (stiff-wire dispersion, bright plectrum pluck).
    SteelGuitar,
    /// Concert pedal harp (C1–G7 compass, large soundbox, open-string sympathetic halo).
    ConcertHarp,
    /// Finnish kantele (asymmetric knot-bar polarization beating, tension shimmer, open drone).
    Kantele,
}

impl PluckedKind {
    /// Short canonical identifier.
    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NylonGuitar => "nylon_guitar",
            Self::SteelGuitar => "steel_guitar",
            Self::ConcertHarp => "concert_harp",
            Self::Kantele => "kantele",
        }
    }

    /// Playable MIDI note range `(low_midi, high_midi)`.
    #[inline]
    pub const fn compass(self) -> (u8, u8) {
        match self {
            Self::NylonGuitar => (40, 83),
            Self::SteelGuitar => (40, 84),
            Self::ConcertHarp => (24, 103),
            Self::Kantele => (50, 86),
        }
    }

    const fn voice_count(self) -> usize {
        match self {
            Self::NylonGuitar | Self::SteelGuitar => GUITAR_VOICES,
            Self::ConcertHarp => HARP_VOICES,
            Self::Kantele => KANTELE_VOICES,
        }
    }

    /// Lowest frequency supported by pre-allocated delay lines (includes pitch-bend headroom).
    const fn min_buffer_hz(self) -> f64 {
        match self {
            Self::ConcertHarp => 24.0,
            Self::NylonGuitar | Self::SteelGuitar => 36.0,
            Self::Kantele => 45.0,
        }
    }

    const fn has_sympathetic_bed(self) -> bool {
        matches!(self, Self::ConcertHarp | Self::Kantele)
    }
}

/// Fit a strictly passive 2-stage loop loss filter whose fundamental magnitude `|H_loss(w1)|`
/// matches `exp(-(b1 + b2*f1 + b3*f1^2) / f1)` identically across all sample rates (`44.1/48/96 kHz`).
fn fit_exact_fundamental_loss(fs: f64, f1: f64, b1: f64, b2: f64, b3: f64) -> PassiveLoss {
    let w1 = TAU * f1 / fs;
    let loss0 = PassiveLoss::fit(fs, f1, b1, b2, b3);
    let target_ln = -(b1 + b2 * f1 + b3 * f1 * f1) / f1;
    let actual_ln = loss0.magnitude(w1).max(1e-12).ln();
    let b1_corr = (b1 + f1 * (actual_ln - target_ln)).max(0.02);
    PassiveLoss::fit(fs, f1, b1_corr, b2, b3)
}

/// Smooth unit-step profile rising from `0.0` at `t <= 0` to `1.0` at `t >= tau_p`
/// with C2 continuity (`s(u) = u - sin(2*pi*u)/(2*pi)`).
#[inline]
fn smooth_step(t: f64, tau_p: f64) -> f64 {
    if t <= 0.0 {
        0.0
    } else if t >= tau_p {
        1.0
    } else {
        let u = t / tau_p;
        u - (TAU * u).sin() / TAU
    }
}

/// Decaying band-limited noise burst for the contact transients of a pluck (pick scrape,
/// nail click, bridge thump, wire sheen). A high `q` makes the burst ring like struck metal.
#[derive(Clone, Debug)]
struct ContactNoise {
    env: f64,
    decay: f64,
    amp: f64,
    bp: Biquad,
}

impl ContactNoise {
    fn new(fs: f64, fc: f64, q: f64) -> Self {
        Self {
            env: 0.0,
            decay: tau_alpha(1.0 / fs, 0.002),
            amp: 0.0,
            bp: Biquad::bandpass_peak0(fs, fc, q),
        }
    }

    /// Configure the burst; `amp == 0` disables it.
    fn set(&mut self, fs: f64, amp: f64, decay_s: f64, fc: f64, q: f64) {
        self.amp = amp;
        self.decay = tau_alpha(1.0 / fs, decay_s);
        self.bp.set_bandpass_peak0(fs, fc.clamp(60.0, 0.42 * fs), q);
    }

    #[inline]
    fn arm(&mut self) {
        self.env = if self.amp > 0.0 { 1.0 } else { 0.0 };
    }

    #[inline]
    fn process(&mut self, rng: &mut NoiseGen) -> f64 {
        if self.env <= 1e-5 {
            return 0.0;
        }
        let out = self.bp.process(rng.next_f64()) * self.amp * self.env;
        self.env *= self.decay;
        out
    }

    fn clear(&mut self) {
        self.env = 0.0;
        self.bp.clear();
    }
}

/// The random draws that make one pluck differ from the last: `contact` and `wander` in
/// `[-1, 1]`, the others in `[0, 1]`.
#[derive(Clone, Copy, Debug)]
struct PluckDraw {
    /// Hardness of the contact (flesh to nail, soft to hard pick).
    contact: f64,
    /// Pluck-point wander and arrival jitter.
    wander: f64,
    /// Strength of the nail/pick release transient.
    nail: f64,
    /// Plane of the pluck (vertical/horizontal polarization mix).
    angle: f64,
    /// Polarization split of this string.
    beat: f64,
    /// Strength of the finger/hand knock on the soundboard.
    knock: f64,
}

impl PluckDraw {
    fn draw(rng: &mut NoiseGen) -> Self {
        let contact = rng.next_f64();
        let wander = rng.next_f64();
        let mut u = || 0.5 * (rng.next_f64() + 1.0);
        Self { contact, wander, nail: u(), angle: u(), beat: u(), knock: u() }
    }
}

/// The finger or hand knocking the soundboard as a string is released: one smooth pulse
/// (`a(t) = amp * (t/tau) * e^(1 - t/tau)`), short against the body periods so it excites every
/// low body mode at once. Deterministic, hence identical in shape at every sample rate.
#[derive(Clone, Copy, Debug, Default)]
struct KnockPulse {
    t: f64,
    tau: f64,
    amp: f64,
}

impl KnockPulse {
    fn arm(&mut self) {
        self.t = 0.0;
    }

    #[inline]
    fn process(&mut self, dt: f64) -> f64 {
        if self.amp == 0.0 || self.t > 12.0 * self.tau {
            return 0.0;
        }
        let x = self.t / self.tau;
        self.t += dt;
        self.amp * x * (1.0 - x).exp()
    }

    fn clear(&mut self) {
        self.t = f64::INFINITY;
    }
}

/// One pre-allocated dual-polarization plucked string waveguide voice.
#[derive(Clone, Debug)]
struct PluckedVoice {
    active: bool,
    gate: bool,
    sustained: bool,
    sostenuto_held: bool,
    note: u8,
    age: u64,
    base_hz: f64,
    current_hz: f64,
    z0: f64,
    pol_detune_ratio: f64,
    bridge_mass_v: f64,
    bridge_r_v: f64,
    bridge_r_h: f64,

    // Dual-polarization waveguides
    dl_v: FracDelay,
    dl_h: FracDelay,
    loss_v: PassiveLoss,
    loss_h: PassiveLoss,
    disp_v: DispersionCascade,
    disp_h: DispersionCascade,
    bridge: CoupledBridge2x2,

    // Continuous-time zero-DC pluck pulse generator
    pluck_active: bool,
    pluck_t: f64,
    pluck_period: f64,
    pluck_beta: f64,
    pluck_tau: f64,
    pluck_delay: f64,
    pluck_amp_v: f64,
    pluck_amp_h: f64,
    pluck_lpf_v: OnePoleLp,
    pluck_lpf_h: OnePoleLp,

    // Re-pluck finger touch damping before releasing new pluck
    touch_remaining_s: f64,
    pending_pluck: bool,

    // Contact transients: scrape/thump (pick, nail, finger) and high-Q string sheen
    scrape: ContactNoise,
    sheen: ContactNoise,
    // The string leaving the nail/flesh, a few ms after the pluck starts
    release: ContactNoise,
    release_at: f64,
    // Finger/hand knock that sets the soundboard ringing
    knock: KnockPulse,
    // Weight of the horizontal polarization in the force that reaches the soundboard, low-passed
    // because the sideways motion couples to the bridge mainly through the lowest partials
    h_out: f64,
    h_lp: OnePoleLp,

    // Release / finger-mute damping state (per round-trip multipliers)
    damp_amount: f64,
    damp_target: f64,
    release_g_roundtrip: f64,
    touch_g_roundtrip: f64,

    // Envelope tracker for voice stealing and idle detection
    env_sq: f64,
    pan_l: f64,
    pan_r: f64,
}

impl PluckedVoice {
    fn new(fs: f64, min_hz: f64) -> Self {
        let max_delay = ((fs / min_hz).ceil() as usize) + 32;
        Self {
            active: false,
            gate: false,
            sustained: false,
            sostenuto_held: false,
            note: 60,
            age: 0,
            base_hz: 261.625565,
            current_hz: 261.625565,
            z0: 1.0,
            pol_detune_ratio: 1.0,
            bridge_mass_v: 0.0,
            bridge_r_v: 120.0,
            bridge_r_h: 1800.0,
            dl_v: FracDelay::new(max_delay, ThiranOrder::Order3),
            dl_h: FracDelay::new(max_delay, ThiranOrder::Order3),
            loss_v: PassiveLoss::fit(fs, 261.63, 0.25, 0.0002, 2e-8),
            loss_h: PassiveLoss::fit(fs, 261.63, 0.22, 0.00018, 1.8e-8),
            disp_v: DispersionCascade::empty(fs / 261.63),
            disp_h: DispersionCascade::empty(fs / 261.63),
            bridge: CoupledBridge2x2::new(fs, 120.0, 1800.0, 40.0, 0.0, 1.0, 1.0),
            pluck_active: false,
            pluck_t: 0.0,
            pluck_period: 1.0 / 261.625565,
            pluck_beta: 0.20,
            pluck_tau: 0.0015,
            pluck_delay: 0.0,
            pluck_amp_v: 0.0,
            pluck_amp_h: 0.0,
            pluck_lpf_v: OnePoleLp::new(fs, 4000.0),
            pluck_lpf_h: OnePoleLp::new(fs, 3200.0),
            touch_remaining_s: 0.0,
            pending_pluck: false,
            scrape: ContactNoise::new(fs, 4200.0, 1.4),
            sheen: ContactNoise::new(fs, 5500.0, 6.0),
            release: ContactNoise::new(fs, 4000.0, 1.0),
            release_at: f64::INFINITY,
            knock: KnockPulse::default(),
            h_out: 0.35,
            h_lp: OnePoleLp::new(fs, 400.0),
            damp_amount: 0.0,
            damp_target: 0.0,
            release_g_roundtrip: 0.85,
            touch_g_roundtrip: 0.30,
            env_sq: 0.0,
            pan_l: 0.707,
            pan_r: 0.707,
        }
    }

    fn clear(&mut self) {
        self.active = false;
        self.gate = false;
        self.sustained = false;
        self.sostenuto_held = false;
        self.dl_v.clear();
        self.dl_h.clear();
        self.loss_v.clear();
        self.loss_h.clear();
        self.disp_v.clear();
        self.disp_h.clear();
        self.bridge.clear();
        self.pluck_active = false;
        self.pending_pluck = false;
        self.touch_remaining_s = 0.0;
        self.pluck_lpf_v.clear();
        self.pluck_lpf_h.clear();
        self.scrape.clear();
        self.sheen.clear();
        self.release.clear();
        self.knock.clear();
        self.h_lp.clear();
        self.release_at = f64::INFINITY;
        self.damp_amount = 0.0;
        self.damp_target = 0.0;
        self.env_sq = 0.0;
    }

    #[allow(clippy::too_many_arguments)]
    fn trigger(
        &mut self,
        kind: PluckedKind,
        fs: f64,
        note: u8,
        velocity: u8,
        brightness: f64,
        soft_pedal: f64,
        pitch_bend_semi: f64,
        age: u64,
        draw: PluckDraw,
        share: f64,
    ) {
        // Wound bass strings (steel guitar below ~G3) fade into plain treble strings by ~B3
        let wound = if matches!(kind, PluckedKind::SteelGuitar) {
            ((57.0 - f64::from(note)) / 6.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let retrigger_same = self.active && self.note == note && self.env_sq > 1e-8;
        let vel_raw = velocity_norm(velocity).max(1.0 / 127.0);
        // Soft pedal gently attenuates effective attack velocity
        let vel = (vel_raw * (1.0 - 0.30 * soft_pedal)).clamp(0.01, 1.0);
        let raw_hz = midi_to_hz(note);
        let min_hz = kind.min_buffer_hz() * 1.15;
        let max_hz = (0.28 * fs).min(4200.0);
        let base_hz = raw_hz.clamp(min_hz, max_hz);

        let (lo_midi, hi_midi) = kind.compass();
        let span = (hi_midi.saturating_sub(lo_midi)).max(1) as f64;
        let u = ((f64::from(note) - f64::from(lo_midi)) / span).clamp(0.0, 1.0);

        self.active = true;
        self.gate = true;
        self.sustained = false;
        self.sostenuto_held = false;
        self.note = note;
        self.age = age;
        self.base_hz = base_hz;
        self.damp_target = 0.0;
        self.damp_amount = 0.0;

        // Subtle register-based stereo pan across the soundboard/string plane
        let pan = (u - 0.5) * match kind {
            PluckedKind::ConcertHarp => 0.55,
            PluckedKind::Kantele => 0.45,
            PluckedKind::NylonGuitar | PluckedKind::SteelGuitar => 0.28,
        };
        let ang = (pan + 0.5) * std::f64::consts::FRAC_PI_2;
        self.pan_l = ang.cos();
        self.pan_r = ang.sin();

        // Physical string parameters per instrument family
        let (b1, b2, b3, b_inharm, max_disp, pol_hz_200, beta_nom, tau_pp, tau_ff, fc_lo, fc_hi, sigma_bridge_v, r_h_mult, chi, mass_fc, horz_ratio, t60_rel) =
            match kind {
                PluckedKind::NylonGuitar => (
                    0.26 + 0.00055 * base_hz,
                    0.00030,
                    5.2e-8,
                    1.0e-5,
                    0usize,
                    0.30,
                    0.22 - 0.08 * (brightness - 0.5),
                    0.0022,
                    0.00047,
                    700.0,
                    5600.0,
                    0.48 + 0.0012 * base_hz,
                    12.0,
                    0.10,
                    2400.0,
                    0.18,
                    0.14,
                ),
                PluckedKind::SteelGuitar => (
                    0.17 + 0.00034 * base_hz,
                    0.00014 * (1.0 + 1.1 * wound),
                    1.7e-8 * (1.0 + 1.1 * wound),
                    (4.5e-5 + 1.35e-4 * u) * (1.0 - 0.55 * wound),
                    2usize,
                    0.38,
                    0.16 - 0.06 * (brightness - 0.5),
                    0.0019,
                    0.00028,
                    1300.0,
                    9200.0 * (1.0 - 0.28 * wound),
                    0.34 + 0.0008 * base_hz,
                    14.0,
                    0.12,
                    3200.0,
                    0.22,
                    0.15,
                ),
                PluckedKind::ConcertHarp => (
                    0.15 + 0.00042 * base_hz,
                    0.00018,
                    2.5e-8,
                    1.4e-5,
                    0usize,
                    0.25,
                    0.28 - 0.08 * (brightness - 0.5),
                    0.0032,
                    0.00068,
                    850.0,
                    6000.0,
                    0.28 + 0.0007 * base_hz,
                    14.0,
                    0.10,
                    2800.0,
                    0.20,
                    0.28,
                ),
                PluckedKind::Kantele => (
                    0.12 + 0.00022 * base_hz,
                    0.000095,
                    1.25e-8,
                    1.45e-4,
                    2usize,
                    0.30, // Signature Finnish Kantele asymmetric knot-bar polarization beating
                    0.21 - 0.07 * (brightness - 0.5),
                    0.0018,
                    0.00038,
                    1200.0,
                    8400.0,
                    0.34 + 0.00075 * base_hz,
                    10.0,
                    0.16,
                    3600.0,
                    0.36, // Stronger horizontal excitation at the angled kantele knot bar
                    0.26,
                ),
            };

        self.z0 = 1.0;

        // Bridge resistance sized from vertical prompt decay rate:
        // sigma_bridge_v ~= 2 * Z0 * f1 / (R_v + Z0) => R_v = Z0 * (2*f1/sigma - 1)
        let r_v = (self.z0 * ((2.0 * base_hz / sigma_bridge_v).max(32.0) - 1.0)).clamp(35.0, 2400.0);
        let r_h = (r_v * r_h_mult).clamp(350.0, 28_000.0);
        let r_vh = chi * (r_v * r_h).sqrt();
        // Small vertical WDF bridge inertance: corner frequency ~ mass_fc Hz
        let mass_v = (r_v / (TAU * mass_fc)).max(0.0);
        self.bridge_r_v = r_v;
        self.bridge_r_h = r_h;
        self.bridge_mass_v = mass_v;

        let target_hz = (base_hz * 2.0_f64.powf(pitch_bend_semi / 12.0))
            .clamp(kind.min_buffer_hz(), (0.30 * fs).min(4600.0));
        self.current_hz = target_hz;
        // The two polarizations of a real string differ by a fraction of a hertz that varies from
        // string to string: that slow beating is the shimmer of a ringing chord.
        let pol_hz = pol_hz_200 * (target_hz / 200.0).sqrt().clamp(0.6, 2.0) * (0.5 + draw.beat);
        self.pol_detune_ratio = 1.0 + pol_hz / target_hz;
        self.h_lp.set_cutoff(fs, if matches!(kind, PluckedKind::SteelGuitar) { 0.9 } else { 1.3 } * target_hz);
        self.h_out = match kind {
            PluckedKind::NylonGuitar => 0.40,
            PluckedKind::SteelGuitar => 0.85,
            PluckedKind::ConcertHarp => 0.45,
            PluckedKind::Kantele => 0.35,
        };

        // Build strictly passive 2-stage loop loss (exact fundamental T60 lock across fs) & dispersion
        self.loss_v = fit_exact_fundamental_loss(fs, target_hz, b1, b2, b3);
        self.loss_h = fit_exact_fundamental_loss(
            fs,
            target_hz * self.pol_detune_ratio,
            b1 * 0.88,
            b2 * 0.90,
            b3 * 0.90,
        );

        if max_disp > 0 && target_hz < 0.16 * fs {
            let loss_v_ref = &self.loss_v;
            self.disp_v = DispersionCascade::design_with_phase(
                fs,
                target_hz,
                b_inharm,
                max_disp,
                (0.36 * fs).min(12_000.0),
                |w| loss_v_ref.phase_lag(w),
            );
            // Share dispersion allpass across dual polarizations (spec §3.4) so high-partial
            // beating phase remains strictly consistent across 44.1 / 48 / 96 kHz!
            self.disp_h = self.disp_v.clone();
            self.disp_h.clear();
        } else {
            self.disp_v = DispersionCascade::empty(fs / target_hz);
            self.disp_h = DispersionCascade::empty(fs / (target_hz * self.pol_detune_ratio));
        }

        self.bridge = CoupledBridge2x2::new(fs, r_v, r_h, r_vh, mass_v, self.z0, self.z0);
        self.tune_delays(fs, target_hz);

        // Configure continuous-time zero-DC raised-cosine pluck wave
        // Per-pluck contact variation: a harder nail contact is shorter and brighter; the
        // pluck point wanders by a few percent.
        let (contact, wander) = (draw.contact, draw.wander);
        let beta = (beta_nom * (1.0 + 0.04 * wander)).clamp(0.10, 0.44);
        // Contact duration: the finger/nail/pick character, soft-limited to ~0.28 periods so the
        // raised-cosine spectral nulls (2/tau) stay above the first partials at every register.
        let tau_char = (tau_pp + (tau_ff - tau_pp) * vel.powf(0.85)) / (1.0 + 0.30 * contact);
        // A fingertip on a short, board-damped harp string is a longer, softer contact
        let soft_top = if matches!(kind, PluckedKind::ConcertHarp) { 0.14 * ((u - 0.5) * 2.0).clamp(0.0, 1.0) } else { 0.0 };
        let tau_reg = (0.28 + soft_top) / target_hz;
        let tau_p = (tau_char.powi(-3) + tau_reg.powi(-3)).powf(-1.0 / 3.0).max(2.5 / fs);
        let bright_scale = (0.72 + 0.56 * brightness) * (1.0 + 0.18 * contact);
        // The contact low-pass never swallows the fundamental of a high string
        // Short harp strings are plucked with the soft pad of the finger and damped by the board.
        let (fc_floor, fc_soften) = if matches!(kind, PluckedKind::ConcertHarp) {
            (2.2, 1.0 - 0.60 * ((u - 0.5) * 2.0).clamp(0.0, 1.0))
        } else {
            (3.0, 1.0)
        };
        let fc_pluck = ((fc_lo + (fc_hi - fc_lo) * vel.powf(1.55)) * bright_scale * fc_soften)
            .max(fc_floor * target_hz)
            .clamp(350.0, 0.42 * fs);

        // Smooth velocity loudness law (~34 dB span across MIDI 20..120)
        let amp = 0.045 + 0.82 * vel.powf(1.65);
        // Gentle register energy balance so bass and treble speak evenly
        // (the long-ringing harp bass already carries the most sustained energy)
        let reg_max = if matches!(kind, PluckedKind::Kantele) { 1.28 } else { 1.0 };
        let reg_norm = (220.0 / target_hz).powf(0.10).clamp(0.84, reg_max);
        // Upper registers get a gentle lift: short strings couple less of their energy into the
        // soundbox, so equal velocity would otherwise sound progressively softer.
        let treble_lift = (target_hz / 500.0).max(1.0).powf(0.45);
        // The player's force never repeats exactly (about +-0.7 dB)
        let total_amp = amp * reg_norm * treble_lift * share * (1.0 + 0.12 * (draw.knock - 0.5));

        self.pluck_period = 1.0 / target_hz;
        self.pluck_beta = beta;
        self.pluck_tau = tau_p;
        // Finger/pick arrival jitter of 0-4 ms so simultaneous plucks do not stack their onsets
        self.pluck_delay = 0.002 * (1.0 + wander);
        self.pluck_amp_v = total_amp;
        // Pluck plane: the vertical/horizontal mix changes from pluck to pluck (less on the kantele,
        // whose knot bar fixes the plane)
        let plane = if matches!(kind, PluckedKind::Kantele) { 0.85 + 0.3 * draw.angle } else { 0.55 + 1.1 * draw.angle };
        self.pluck_amp_h = total_amp * horz_ratio * plane;
        self.pluck_lpf_v.set_cutoff(fs, fc_pluck);
        self.pluck_lpf_h.set_cutoff(fs, (fc_pluck * 0.82).clamp(300.0, 0.42 * fs));

        // Contact transients (-dB relative to the pluck force); noise level scales with fs so the
        // band level is sample-rate invariant. Every pluck draws its own hardness, release and knock.
        let fsn = (fs / 48_000.0).sqrt();
        let vel_gain = 0.55 + 0.90 * vel;
        let nail = draw.nail;
        // Thicker low strings hit the board harder than thin treble ones
        let knock_reg = (220.0 / target_hz).powf(0.35).clamp(0.5, 1.4);
        self.knock.tau = (0.0012 + 0.0006 * draw.contact) * (220.0 / target_hz).powf(0.15).clamp(0.7, 1.3);
        match kind {
            PluckedKind::NylonGuitar => {
                // Fingertip thump through the bridge, a faint nail click on release, and the
                // finger's knock on the top plate that sets the A0/T1 body ringing
                self.scrape.set(fs, total_amp * 0.060 * vel_gain * fsn, 0.0035, 900.0 + 600.0 * vel, 0.8);
                self.sheen
                    .set(fs, total_amp * 0.020 * vel.powf(1.5) * (1.0 + 0.5 * contact) * fsn, 0.0012, 2800.0, 1.5);
                let nail_gain = nail * nail * (0.4 + 0.6 * vel);
                self.release
                    .set(fs, total_amp * 0.10 * nail_gain * fsn, 0.0011 + 0.0008 * nail, 2600.0 + 3200.0 * nail, 1.0);
                self.knock.amp = total_amp * 1.3 * knock_reg * (0.5 + draw.knock) * vel_gain;
            }
            PluckedKind::SteelGuitar => {
                // Plectrum scrape plus ringing 3-8 kHz wire sheen (strong on plain strings); the
                // slap changes colour and strength with the pick angle and attack
                let slap = 0.55 + 0.9 * nail;
                self.scrape
                    .set(fs, total_amp * 0.042 * slap * vel_gain * fsn, 0.0010 + 0.0008 * nail, (3400.0 + 2400.0 * vel) * (0.75 + 0.5 * contact.abs()), 1.3);
                self.sheen.set(
                    fs,
                    total_amp * 0.8 * (0.35 + vel) * (1.0 - 0.7 * wound) * (0.7 + 0.6 * draw.angle) * fsn,
                    0.0030,
                    4600.0 + 1800.0 * vel,
                    4.0,
                );
                self.release
                    .set(fs, total_amp * 0.05 * nail * vel_gain * fsn, 0.0012, 5200.0 + 2400.0 * (1.0 - nail), 1.2);
                self.knock.amp = total_amp * 1.0 * knock_reg * (0.5 + draw.knock) * vel_gain;
            }
            PluckedKind::ConcertHarp => {
                // Soft fingertip pad on the string, a glint that fades toward the short treble
                // strings (the board damps them), and the knock of the hand on the soundboard
                let hi = ((u - 0.5) * 2.0).clamp(0.0, 1.0);
                self.scrape.set(fs, total_amp * 0.05 * (0.3 + 1.4 * nail) * vel_gain * (1.0 - 0.6 * hi) * fsn, 0.0030, 1500.0 + 900.0 * nail, 0.8);
                self.sheen.set(
                    fs,
                    total_amp * 0.05 * (0.15 + 0.85 * u) * (1.0 - 0.7 * hi) * (0.4 + vel) * fsn,
                    0.0018,
                    3000.0 + 1400.0 * u,
                    2.5,
                );
                self.release
                    .set(fs, total_amp * 0.05 * nail * vel_gain * (1.0 - 0.8 * hi) * fsn, 0.0012, 2200.0 + 1800.0 * nail, 1.0);
                self.knock.amp = total_amp * 1.4 * knock_reg * (0.5 + draw.knock) * vel_gain;
            }
            PluckedKind::Kantele => {
                // A wire pluck is a sharp, bright contact; its colour changes with every pluck
                self.scrape
                    .set(fs, total_amp * 0.10 * (0.3 + 1.4 * nail) * vel_gain * fsn, 0.0009, 4200.0 + 2600.0 * contact.abs(), 1.2);
                self.sheen.set(fs, total_amp * 0.05 * (0.4 + vel) * fsn, 0.0042, 5200.0, 5.0);
                self.release.set(fs, total_amp * 0.04 * nail * vel_gain * fsn, 0.0010, 3200.0 + 3000.0 * nail, 1.0);
                self.knock.amp = 0.0;
            }
        }
        // Release & finger-touch damping rates (per waveguide round trip -> exact sample-rate-invariant T60!)
        const LN_1000: f64 = 6.907_755_278_982_137;
        self.release_g_roundtrip = (-LN_1000 / (t60_rel * target_hz)).exp().clamp(0.15, 0.998);
        // Strummed steel strings are damped harder before the new pick so a repeated strum
        // excites the ringing strings cleanly instead of piling onto their old energy.
        let (touch_s, touch_t60) = if matches!(kind, PluckedKind::SteelGuitar) {
            (0.0055, 0.0045)
        } else {
            (0.0035, 0.010)
        };
        self.touch_g_roundtrip = (-LN_1000 / (touch_t60 * target_hz)).exp().clamp(0.18, 0.85);

        if retrigger_same {
            // Brief finger-touch damping before releasing the new pluck
            self.touch_remaining_s = touch_s;
            self.pending_pluck = true;
            self.pluck_active = false;
            self.scrape.env = 0.0;
            self.sheen.env = 0.0;
            self.release.env = 0.0;
            self.knock.clear();
        } else {
            self.dl_v.clear();
            self.dl_h.clear();
            self.loss_v.clear();
            self.loss_h.clear();
            self.disp_v.clear();
            self.disp_h.clear();
            self.bridge.clear();
            self.pluck_lpf_v.clear();
            self.pluck_lpf_h.clear();
            self.scrape.clear();
            self.sheen.clear();
            self.release.clear();
            self.knock.clear();
            self.touch_remaining_s = 0.0;
            self.pending_pluck = false;
            self.pluck_active = true;
            self.pluck_t = -self.pluck_delay;
            self.scrape.arm();
            self.sheen.arm();
            self.knock.arm();
        }
        self.env_sq = self.env_sq.max(total_amp * total_amp * 0.25);
    }

    /// Exact phase-compensated waveguide delay tuning at `target_hz` (error `< 0.05` cents).
    fn tune_delays(&mut self, fs: f64, target_hz: f64) {
        let f_v = target_hz.clamp(20.0, 0.35 * fs);
        let f_h = (target_hz * self.pol_detune_ratio).clamp(20.0, 0.35 * fs);
        let w_v = TAU * f_v / fs;
        let w_h = TAU * f_h / fs;

        // Exact phase delay of WDF vertical bridge mass reflection:
        // -R_bridge(w) = ((R_v - Z0) + j*X) / ((R_v + Z0) + j*X), X = 2*M*fs*tan(w/2)
        let x_m = 2.0 * self.bridge_mass_v * fs * (0.5 * w_v).tan();
        let phi_bridge_v = x_m.atan2(self.bridge_r_v + self.z0)
            - x_m.atan2((self.bridge_r_v - self.z0).max(1e-6));
        let tau_bridge_v = if w_v > 1e-9 { phi_bridge_v / w_v } else { 0.0 };

        let d_v = (fs / f_v)
            - self.loss_v.phase_delay(w_v)
            - self.disp_v.phase_delay(w_v)
            - tau_bridge_v;
        let d_h = (fs / f_h) - self.loss_h.phase_delay(w_h) - self.disp_h.phase_delay(w_h);

        let max_d = (self.dl_v.max_delay().saturating_sub(4)) as f64;
        self.dl_v.set_delay_exact(d_v.clamp(3.0, max_d), w_v);
        self.dl_h.set_delay_exact(d_h.clamp(3.0, max_d), w_h);
    }

    fn update_pitch_bend(&mut self, fs: f64, kind: PluckedKind, pitch_bend_semi: f64) {
        if !self.active {
            return;
        }
        let target_hz = (self.base_hz * 2.0_f64.powf(pitch_bend_semi / 12.0))
            .clamp(kind.min_buffer_hz(), (0.30 * fs).min(4600.0));
        if (target_hz - self.current_hz).abs() > 1e-4 * self.current_hz {
            self.current_hz = target_hz;
            self.tune_delays(fs, target_hz);
        }
    }

    #[inline]
    fn step(&mut self, dt: f64, rng: &mut NoiseGen, damp_slew: f64) -> (f64, f64) {
        if !self.active {
            return (0.0, 0.0);
        }

        // Advance re-pluck finger touch phase
        let mut loop_extra_gain = 1.0;
        if self.touch_remaining_s > 0.0 {
            self.touch_remaining_s -= dt;
            loop_extra_gain *= self.touch_g_roundtrip;
            if self.touch_remaining_s <= 0.0 && self.pending_pluck {
                self.pending_pluck = false;
                self.pluck_active = true;
                self.pluck_t = -self.pluck_delay;
                self.pluck_lpf_v.clear();
                self.pluck_lpf_h.clear();
                self.scrape.arm();
                self.sheen.arm();
                self.knock.arm();
            }
        }

        // Smooth release damping engagement
        self.damp_amount += damp_slew * (self.damp_target - self.damp_amount);
        if self.damp_amount > 1e-5 {
            // Convex combination in [release_g_roundtrip, 1.0] -> strictly passive <= 1.0
            let g_rel = 1.0 - self.damp_amount * (1.0 - self.release_g_roundtrip);
            loop_extra_gain *= g_rel;
        }

        // Continuous-time zero-DC raised-cosine velocity-wave pluck profile:
        // v_pluck(t) = A * [(1 - beta)*s(t) - s(t - beta*T) + beta*s(t - T)]
        let mut exc_v = 0.0;
        let mut exc_h = 0.0;
        if self.pluck_active {
            let t = self.pluck_t;
            let period = self.pluck_period;
            let beta = self.pluck_beta;
            let tau = self.pluck_tau;
            let raw = (1.0 - beta) * smooth_step(t, tau)
                - smooth_step(t - beta * period, tau)
                + beta * smooth_step(t - period, tau);
            // Divide by loop round-trip integration window so harmonic amplitudes equal
            // exact (A / (pi*n)) * |sin(pi*n*beta)| * |W(f_n * tau)| independent of fs!
            exc_v = self.pluck_lpf_v.process(self.pluck_amp_v * raw);
            exc_h = self.pluck_lpf_h.process(self.pluck_amp_h * raw);
            self.pluck_t += dt;
            if self.pluck_t >= self.release_at {
                self.release.arm();
                self.release_at = f64::INFINITY;
            }
            if self.pluck_t > period + tau + 0.004 {
                self.pluck_active = false;
            }
        }

        // Localized contact transients radiated through the bridge
        let pick_click = self.scrape.process(rng)
            + self.sheen.process(rng)
            + self.release.process(rng)
            + self.knock.process(dt);

        // Read dual-polarization waveguides BEFORE pushing (exact phase delay)
        let v_in_v = self.dl_v.read_thiran_before_push();
        let v_in_h = self.dl_h.read_thiran_before_push();

        // Strictly passive 2x2 coupled bridge scattering (velocity wave inverts at rigid bridge)
        let bo = self
            .bridge
            .step_summed(self.z0 * v_in_v, self.z0 * v_in_h, 0.0, 0.0);

        // Rigid nut/fret reflection (-1) restores net +1 round-trip polarity
        let mut v_back_v = -(bo.v_v - v_in_v);
        let mut v_back_h = -(bo.v_h - v_in_h);

        // Strictly passive frequency-dependent loss + bounded-pole dispersion
        v_back_v = self.disp_v.process(self.loss_v.process(v_back_v)) * loop_extra_gain;
        v_back_h = self.disp_h.process(self.loss_h.process(v_back_h)) * loop_extra_gain;

        // Guard against any non-finite numerical pathology
        if !v_back_v.is_finite() || !v_back_h.is_finite() {
            self.clear();
            return (0.0, 0.0);
        }

        self.dl_v.push(v_back_v + exc_v);
        self.dl_h.push(v_back_h + exc_h);

        // Bridge excitation force transmitted into the wooden body resonator
        let f_body = bo.f_board_v + self.h_out * self.h_lp.process(bo.f_board_h) + pick_click;
        let inst_sq = f_body * f_body;
        self.env_sq = 0.9985 * self.env_sq + 0.0015 * inst_sq;

        // Auto-retire voice once excitation finished and energy decayed below -115 dB
        if !self.pluck_active && !self.pending_pluck && !self.gate && self.env_sq < 1e-12 {
            self.clear();
            return (0.0, 0.0);
        }

        (f_body, bo.f_board_v)
    }

    fn flush_denormals(&mut self) {
        self.dl_v.flush_denormals();
        self.dl_h.flush_denormals();
        self.loss_v.flush_denormals();
        self.loss_h.flush_denormals();
        self.disp_v.flush_denormals();
        self.disp_h.flush_denormals();
        self.bridge.flush_denormals();
        self.pluck_lpf_v.flush_denormals();
        self.pluck_lpf_h.flush_denormals();
        self.scrape.bp.flush_denormals();
        self.sheen.bp.flush_denormals();
        self.release.bp.flush_denormals();
        self.h_lp.flush_denormals();
        self.env_sq = flush_denormal(self.env_sq);
    }
}

/// One lightweight strictly-feedforward open sympathetic string resonator (Harp & Kantele halo).
#[derive(Clone, Debug)]
struct SympatheticString {
    dl: FracDelay,
    loss: PassiveLoss,
    damp_g: f64,
    mix_weight: f64,
}

impl SympatheticString {
    fn new(fs: f64, freq_hz: f64, b1: f64, b2: f64, b3: f64, mix_weight: f64) -> Self {
        let f = freq_hz.clamp(40.0, 0.35 * fs);
        let max_d = ((fs / f).ceil() as usize) + 12;
        let loss = fit_exact_fundamental_loss(fs, f, b1, b2, b3);
        let w = TAU * f / fs;
        let d = ((fs / f) - loss.phase_delay(w)).clamp(2.0, (max_d - 2) as f64);
        let mut dl = FracDelay::new(max_d, ThiranOrder::Order1);
        dl.set_delay_exact(d, w);
        const LN_1000: f64 = 6.907_755_278_982_137;
        let damp_g = (-LN_1000 / (0.24 * f)).exp().clamp(0.15, 0.998);
        Self {
            dl,
            loss,
            damp_g,
            mix_weight,
        }
    }

    #[inline]
    fn process(&mut self, drive: f64, damped: bool) -> f64 {
        let delayed = self.dl.read_thiran_before_push();
        let mut fb = self.loss.process(delayed);
        if damped {
            fb *= self.damp_g;
        }
        self.dl.push(fb + drive);
        fb
    }

    fn flush_denormals(&mut self) {
        self.dl.flush_denormals();
        self.loss.flush_denormals();
    }
}

/// Build the instrument-specific passive hybrid body resonator (`ModalBank` + `BodyFdn8`).
fn build_plucked_body(kind: PluckedKind, fs: f64, body_freq_scale: f64, body_q_scale: f64) -> BodyResonator {
    let from_q = |f: f64, q: f64, gl: f64, gr: f64| ModalSpec::from_q(f * body_freq_scale, q * body_q_scale, gl, gr);
    match kind {
        PluckedKind::NylonGuitar => {
            // Coupled Helmholtz A0 (98 Hz, inverted radiation phase -> dipole cancellation below A0)
            // + Top plate T1 (195 Hz) + 12 spruce/rosewood body modes.
            let modes = [
                from_q(98.0, 12.0, 0.84, 0.78),
                from_q(128.0, 14.0, 0.52, 0.58),
                from_q(156.0, 15.0, 0.46, 0.40),
                from_q(195.0, 15.0, 0.96, 1.02),
                from_q(238.0, 16.0, 0.60, 0.54),
                from_q(282.0, 15.0, 0.74, 0.62),
                from_q(322.0, 16.0, 0.50, 0.56),
                from_q(362.0, 16.0, 0.58, 0.68),
                from_q(396.0, 17.0, 0.46, 0.40),
                from_q(428.0, 18.0, 0.62, 0.52),
                from_q(462.0, 18.0, 0.42, 0.46),
                from_q(496.0, 17.0, 0.44, 0.52),
                from_q(568.0, 19.0, 0.46, 0.38),
                from_q(648.0, 18.0, 0.40, 0.48),
                from_q(734.0, 20.0, 0.36, 0.30),
                from_q(824.0, 19.0, 0.34, 0.40),
                from_q(918.0, 21.0, 0.32, 0.28),
                from_q(1025.0, 20.0, 0.28, 0.34),
                from_q(1148.0, 22.0, 0.26, 0.22),
                from_q(1285.0, 22.0, 0.24, 0.28),
            ];
            let mut body =
                BodyResonator::new_8line(fs, 1280.0, &modes, 0.040, 0.014, 3600.0, Some(72.0));
            body.set_band_gains(0.78, 0.85);
            body
        }
        PluckedKind::SteelGuitar => {
            // Dreadnought / OM steel-string body: A0 (~104 Hz) + T1 (~208 Hz) + 12 body modes.
            let modes = [
                from_q(104.0, 13.0, 0.66, 0.62),
                from_q(208.0, 15.0, 0.62, 0.66),
                from_q(305.0, 13.0, 0.40, 0.32),
                from_q(388.0, 14.0, 0.32, 0.38),
                from_q(462.0, 15.0, 0.34, 0.28),
                from_q(540.0, 16.0, 0.30, 0.36),
                from_q(626.0, 17.0, 0.32, 0.28),
                from_q(715.0, 18.0, 0.34, 0.38),
                from_q(812.0, 20.0, 0.36, 0.30),
                from_q(922.0, 20.0, 0.36, 0.42),
                from_q(1040.0, 22.0, 0.34, 0.30),
                from_q(1170.0, 21.0, 0.30, 0.36),
                from_q(1310.0, 23.0, 0.28, 0.24),
                from_q(1460.0, 23.0, 0.26, 0.30),
            ];
            let mut body =
                BodyResonator::new_8line(fs, 1380.0, &modes, 0.048, 0.018, 4800.0, Some(76.0));
            body.set_band_gains(0.76, 0.92);
            body
        }
        PluckedKind::ConcertHarp => {
            // Large tapered spruce harp soundbox: 20 modes starting at 85, 145, 220 Hz.
            let modes = [
                from_q(85.0, 9.0, 0.56, 0.52),
                from_q(145.0, 11.0, 0.56, 0.58),
                from_q(220.0, 15.0, 0.52, 0.46),
                from_q(286.0, 16.0, 0.58, 0.66),
                from_q(348.0, 17.0, 0.55, 0.48),
                from_q(412.0, 18.0, 0.50, 0.58),
                from_q(476.0, 18.0, 0.46, 0.40),
                from_q(542.0, 19.0, 0.44, 0.50),
                from_q(610.0, 19.0, 0.42, 0.36),
                from_q(682.0, 20.0, 0.38, 0.44),
                from_q(756.0, 20.0, 0.36, 0.32),
                from_q(834.0, 21.0, 0.34, 0.38),
                from_q(914.0, 21.0, 0.32, 0.28),
                from_q(998.0, 22.0, 0.30, 0.34),
                from_q(1086.0, 22.0, 0.28, 0.24),
                from_q(1178.0, 22.0, 0.26, 0.30),
                from_q(1274.0, 23.0, 0.25, 0.22),
                from_q(1372.0, 23.0, 0.24, 0.27),
                from_q(1476.0, 24.0, 0.22, 0.20),
                from_q(1584.0, 24.0, 0.21, 0.24),
            ];
            let mut body =
                BodyResonator::new_8line(fs, 1580.0, &modes, 0.036, 0.015, 4200.0, Some(42.0));
            body.set_band_gains(0.75, 0.88);
            body
        }
        PluckedKind::Kantele => {
            // Bright carved alder/spruce Finnish Kantele soundbox: 16 modes from 220 Hz.
            let modes = [
                from_q(220.0, 12.0, 0.66, 0.62),
                from_q(312.0, 17.0, 0.78, 0.88),
                from_q(398.0, 18.0, 0.72, 0.64),
                from_q(484.0, 18.0, 0.62, 0.70),
                from_q(572.0, 19.0, 0.56, 0.48),
                from_q(664.0, 19.0, 0.50, 0.56),
                from_q(760.0, 20.0, 0.46, 0.40),
                from_q(862.0, 20.0, 0.42, 0.48),
                from_q(968.0, 21.0, 0.38, 0.34),
                from_q(1080.0, 21.0, 0.36, 0.40),
                from_q(1198.0, 22.0, 0.34, 0.30),
                from_q(1322.0, 22.0, 0.30, 0.35),
                from_q(1454.0, 23.0, 0.28, 0.25),
                from_q(1592.0, 23.0, 0.26, 0.30),
                from_q(1736.0, 24.0, 0.24, 0.22),
                from_q(1888.0, 24.0, 0.22, 0.26),
                from_q(2046.0, 25.0, 0.20, 0.18),
                from_q(2210.0, 25.0, 0.18, 0.22),
                from_q(2388.0, 26.0, 0.17, 0.15),
                from_q(2574.0, 26.0, 0.16, 0.19),
                from_q(2770.0, 27.0, 0.14, 0.12),
                from_q(2976.0, 27.0, 0.13, 0.16),
            ];
            let mut body =
                BodyResonator::new_8line(fs, 3200.0, &modes, 0.028, 0.012, 5200.0, Some(110.0));
            body.set_band_gains(0.76, 0.90);
            body
        }
    }
}

fn build_sympathetic_bed(kind: PluckedKind, fs: f64) -> Vec<SympatheticString> {
    if !kind.has_sympathetic_bed() {
        return Vec::new();
    }
    let notes: &[u8] = match kind {
        // Concert harp open-string sympathetic bed across C2..G5
        PluckedKind::ConcertHarp => &[36, 43, 48, 52, 55, 59, 62, 65, 69, 72, 76, 79],
        // Traditional Finnish Kantele open-string D-major drone bed
        PluckedKind::Kantele => &[50, 52, 54, 55, 57, 59, 61, 62, 64, 69],
        _ => &[],
    };
    let mut bed = Vec::with_capacity(notes.len().min(MAX_SYM_STRINGS));
    for &m in notes.iter().take(MAX_SYM_STRINGS) {
        let f = midi_to_hz(m);
        // Harp bass strings ring less into the halo so fast passages stay unmasked
        let mix_weight = if matches!(kind, PluckedKind::ConcertHarp) {
            0.45 + 0.55 * ((f64::from(m) - 36.0) / 24.0).clamp(0.0, 1.0)
        } else {
            1.0
        };
        bed.push(SympatheticString::new(fs, f, 0.65, 0.00025, 3.0e-8, mix_weight));
    }
    bed
}

/// Real-time physical-modeling plucked string instrument (`PhysInstrument`).
#[derive(Clone, Debug)]
pub struct PluckedInstrument {
    kind: PluckedKind,
    sample_rate: f64,
    dt: f64,
    voices: Vec<PluckedVoice>,
    sympathetic: Vec<SympatheticString>,
    body: BodyResonator,
    continuum_lpf_l: OnePoleLp,
    continuum_lpf_r: OnePoleLp,
    continuum_hpf_l: Biquad,
    continuum_hpf_r: Biquad,
    // Direct high-frequency radiation that keeps treble fundamentals clear of body-FDN notches
    air_hpf_l: Biquad,
    air_hpf_r: Biquad,
    air_mix: f64,
    // Kantele alias-free quadratic knot-bar shimmer path
    shimmer_sq: BandlimitedSquarer,
    shimmer_bp: Biquad,
    mic_l: StereoMicSource,
    room: RoomFdn,
    rng: NoiseGen,
    variation_rng: NoiseGen,

    // Continuous physical controls
    sustain: f64,
    soft: f64,
    sostenuto: f64,
    volume: f64,
    volume_smooth: f64,
    brightness: f64,
    pitch_bend_semi: f64,
    pitch_bend_smooth: f64,

    // Sample-rate-invariant counters (chunk-size deterministic)
    sample_index: u64,
    note_counter: u64,
    tail_samples: u64,
    damp_slew: f64,
    ctrl_slew: f64,
    output_gain: f64,

    // Plucking-gesture force already spent by recent notes (decays with `STRUM_GESTURE_S`)
    gesture_force: f64,
    gesture_decay: f64,
}

impl PluckedInstrument {
    /// Construct any plucked string family instrument at `sample_rate` Hz.
    pub fn new(kind: PluckedKind, sample_rate: f32) -> Self {
        Self::with_variation(kind, sample_rate, 0)
    }

    /// Construct one individual instrument: `variation == 0` is the reference instrument; any
    /// other value gives its own player randomness and small body differences.
    pub fn with_variation(kind: PluckedKind, sample_rate: f32, variation: u64) -> Self {
        let fs = clamp_sample_rate(f64::from(sample_rate));
        let dt = 1.0 / fs;

        let n_voices = kind.voice_count();
        let min_hz = kind.min_buffer_hz();
        let mut voices = Vec::with_capacity(n_voices);
        for _ in 0..n_voices {
            voices.push(PluckedVoice::new(fs, min_hz));
        }

        let sympathetic = build_sympathetic_bed(kind, fs);
        // A non-zero variation is another instrument: slightly different body modes, damping and
        // loudness, and its own player randomness. Tuning of the strings never moves.
        let mut inst_rng = NoiseGen::new(0x62_6f64_7976_6172 ^ variation.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let (body_freq_scale, body_q_scale, gain_trim) = if variation == 0 {
            (1.0, 1.0, 1.0)
        } else {
            let (f, q, g) = (inst_rng.next_f64(), inst_rng.next_f64(), inst_rng.next_f64());
            (1.0 + 0.015 * f, 1.0 + 0.10 * q, 10.0_f64.powf(0.8 * g / 20.0))
        };
        let seed_mix = variation.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let body = build_plucked_body(kind, fs, body_freq_scale, body_q_scale);

        let (rad_hpf, cont_lpf, source_pos, output_gain) = match kind {
            PluckedKind::NylonGuitar => (72.0, 5600.0, [-0.15, 1.35, 0.0], 2.42),
            PluckedKind::SteelGuitar => (76.0, 8800.0, [0.15, 1.35, 0.0], 2.50),
            PluckedKind::ConcertHarp => (42.0, 6800.0, [-0.25, 1.55, 0.0], 1.80),
            PluckedKind::Kantele => (110.0, 8200.0, [0.10, 1.30, 0.0], 1.95),
        };

        let room = RoomFdn::new(
            fs,
            RoomFdnConfig {
                room_size: 0.92,
                rt60_low: 0.80,
                rt60_high: 0.35,
                damp_fc: 3800.0,
                mod_depth_ms: 0.25,
                er_mix: 0.32,
                wet_mix: 0.09,
            },
        );

        Self {
            kind,
            sample_rate: fs,
            dt,
            voices,
            sympathetic,
            body,
            continuum_lpf_l: OnePoleLp::new(fs, cont_lpf),
            continuum_lpf_r: OnePoleLp::new(fs, cont_lpf),
            continuum_hpf_l: Biquad::highpass_butterworth(fs, rad_hpf),
            continuum_hpf_r: Biquad::highpass_butterworth(fs, rad_hpf),
            air_hpf_l: Biquad::highpass_butterworth(fs, 900.0),
            air_hpf_r: Biquad::highpass_butterworth(fs, 900.0),
            air_mix: match kind {
                PluckedKind::ConcertHarp => 0.34,
                PluckedKind::SteelGuitar => 0.20,
                PluckedKind::NylonGuitar => 0.26,
                PluckedKind::Kantele => 0.16,
            },
            shimmer_sq: BandlimitedSquarer::new(fs),
            shimmer_bp: Biquad::bandpass_peak0(fs, 1650.0, 1.25),
            mic_l: StereoMicSource::new(fs, MicArrayPreset::Ortf, false, source_pos, 2.0),
            room,
            rng: NoiseGen::new(0x706c_7563_6b65_6401 ^ (kind as u64) ^ seed_mix),
            variation_rng: NoiseGen::new(0x7661_7269_6174_6501 ^ (kind as u64) ^ seed_mix.rotate_left(17)),
            sustain: 0.0,
            soft: 0.0,
            sostenuto: 0.0,
            volume: 1.0,
            volume_smooth: 1.0,
            brightness: 0.5,
            pitch_bend_semi: 0.0,
            pitch_bend_smooth: 0.0,
            sample_index: 0,
            note_counter: 0,
            tail_samples: 0,
            damp_slew: one_pole_coeff(dt, 0.012),
            ctrl_slew: one_pole_coeff(dt, 0.010),
            output_gain: output_gain * gain_trim,
            gesture_force: 0.0,
            gesture_decay: tau_alpha(dt, STRUM_GESTURE_S),
        }
    }

    /// Construct a Classical Nylon Acoustic Guitar.
    pub fn nylon_guitar(sample_rate: f32) -> Self {
        Self::new(PluckedKind::NylonGuitar, sample_rate)
    }

    /// Construct a Steel-String Acoustic Guitar.
    pub fn steel_guitar(sample_rate: f32) -> Self {
        Self::new(PluckedKind::SteelGuitar, sample_rate)
    }

    /// Construct a Concert Pedal Harp with open-string sympathetic halo.
    pub fn concert_harp(sample_rate: f32) -> Self {
        Self::new(PluckedKind::ConcertHarp, sample_rate)
    }

    /// Construct a Finnish Kantele with asymmetric knot-bar shimmer and open drone.
    pub fn kantele(sample_rate: f32) -> Self {
        Self::new(PluckedKind::Kantele, sample_rate)
    }

    /// Plucked instrument variant.
    #[inline]
    pub fn kind(&self) -> PluckedKind {
        self.kind
    }

    fn allocate_voice(&self, note: u8) -> usize {
        // 1. Reuse existing active voice on the same MIDI note (authentic finger touch re-pluck)
        for (idx, v) in self.voices.iter().enumerate() {
            if v.active && v.note == note {
                return idx;
            }
        }
        // 2. First idle voice
        for (idx, v) in self.voices.iter().enumerate() {
            if !v.active {
                return idx;
            }
        }
        // 3. Steal quietest released voice, otherwise oldest quietest voice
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

    fn release_sustained_voices(&mut self) {
        if self.sustain >= 0.5 {
            return;
        }
        for v in &mut self.voices {
            if v.active && !v.gate && v.sustained && !v.sostenuto_held {
                v.sustained = false;
                v.damp_target = 1.0;
            }
        }
    }

    fn release_sostenuto_voices(&mut self) {
        for v in &mut self.voices {
            if v.active && v.sostenuto_held {
                v.sostenuto_held = false;
                if !v.gate && self.sustain < 0.5 {
                    v.damp_target = 1.0;
                }
            }
        }
    }
}

impl PhysInstrument for PluckedInstrument {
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
        let draw = PluckDraw::draw(&mut self.variation_rng);
        let share = 1.0 / (1.0 + STRUM_SHARE * self.gesture_force);
        self.gesture_force += velocity_norm(velocity).powf(1.65);
        self.voices[idx].trigger(
            self.kind,
            self.sample_rate,
            note,
            velocity,
            self.brightness,
            self.soft,
            self.pitch_bend_smooth,
            self.note_counter,
            draw,
            share,
        );
        self.tail_samples = (1.5 * self.sample_rate) as u64;
    }

    fn note_off(&mut self, note: u8) {
        for v in &mut self.voices {
            if v.active && v.note == note && v.gate {
                v.gate = false;
                if self.sustain >= 0.5 {
                    v.sustained = true;
                } else if !v.sostenuto_held {
                    v.damp_target = 1.0;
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
            PhysControl::Brightness => {
                self.brightness = val.clamp(0.0, 1.0);
            }
            PhysControl::PitchBend => {
                self.pitch_bend_semi = val.clamp(-12.0, 12.0);
            }
            PhysControl::Modulation | PhysControl::Breath | PhysControl::Stopped => {}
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

        let is_kantele = matches!(self.kind, PluckedKind::Kantele);
        let has_sym = !self.sympathetic.is_empty();
        let sym_drive_gain = match self.kind {
            PluckedKind::ConcertHarp => 0.0018,
            PluckedKind::Kantele => 0.0024,
            _ => 0.0,
        };
        let sym_mix_gain = match self.kind {
            PluckedKind::ConcertHarp => 0.14,
            PluckedKind::Kantele => 0.088,
            _ => 0.0,
        };

        for frame in 0..frames {
            self.volume_smooth += self.ctrl_slew * (self.volume - self.volume_smooth);
            self.pitch_bend_smooth += self.ctrl_slew * (self.pitch_bend_semi - self.pitch_bend_smooth);

            // Update pitch-bent waveguide delays on a deterministic 64-sample grid
            if (self.sample_index & 63) == 0 && (self.pitch_bend_smooth - self.pitch_bend_semi).abs() < 12.0 {
                let bend = self.pitch_bend_smooth;
                let fs = self.sample_rate;
                let kind = self.kind;
                for v in &mut self.voices {
                    if v.active {
                        v.update_pitch_bend(fs, kind, bend);
                    }
                }
            }

            let mut bridge_mono = 0.0;
            let mut bridge_vert = 0.0;
            let mut cont_l = 0.0;
            let mut cont_r = 0.0;
            let mut any_held = false;
            let mut any_active = false;

            for v in &mut self.voices {
                if !v.active {
                    continue;
                }
                any_active = true;
                if v.gate || v.sustained || v.sostenuto_held {
                    any_held = true;
                }
                let (f_body, f_vert) = v.step(self.dt, &mut self.rng, self.damp_slew);
                bridge_mono += f_body;
                bridge_vert += f_vert;
                cont_l += f_body * v.pan_l;
                cont_r += f_body * v.pan_r;
            }

            // Strictly passive one-way feedforward open-string sympathetic bed (Harp & Kantele)
            let mut sym_sum = 0.0;
            if has_sym {
                let sym_damped = !any_held && self.sustain < 0.5;
                let drive = bridge_mono * sym_drive_gain;
                for s in &mut self.sympathetic {
                    sym_sum += s.mix_weight * s.process(drive, sym_damped);
                }
                sym_sum *= sym_mix_gain;
            }

            // Kantele knot-bar alias-free quadratic tension-modulation shimmer (-22 dB at forte)
            let mut shimmer = 0.0;
            if is_kantele {
                let sq = self.shimmer_sq.process(bridge_vert);
                shimmer = self.shimmer_bp.process(sq) * 0.095;
            }

            let body_drive = bridge_mono + sym_sum + shimmer;
            let (body_l, body_r) = self.body.process_mono(body_drive);

            // Smooth Skudrzyk wood-plate continuum radiation alongside discrete body modes
            let c_l = self
                .continuum_hpf_l
                .process(self.continuum_lpf_l.process(cont_l + 0.5 * sym_sum + 0.5 * shimmer));
            let c_r = self
                .continuum_hpf_r
                .process(self.continuum_lpf_r.process(cont_r + 0.5 * sym_sum + 0.5 * shimmer));

            // ORTF subtle spatial mic projection of mono body + stereo continuum blend
            let (mic_l, mic_r) = self.mic_l.process(0.5 * (body_l + body_r));
            let air_l = self.air_hpf_l.process(c_l);
            let air_r = self.air_hpf_r.process(c_r);
            let dry_l = 0.58 * body_l + 0.22 * mic_l + 0.20 * c_l + self.air_mix * air_l;
            let dry_r = 0.58 * body_r + 0.22 * mic_r + 0.20 * c_r + self.air_mix * air_r;

            let (wet_l, wet_r) = self.room.process(dry_l, dry_r);
            let gain = self.output_gain * self.volume_smooth;
            let (out_l_pre, out_r_pre) = (wet_l * gain, wet_r * gain);
            let final_l = soft_clip_c1(out_l_pre, 0.891);
            let final_r = soft_clip_c1(out_r_pre, 0.891);

            out_l[frame] = sanitize_f32(final_l as f32);
            out_r[frame] = sanitize_f32(final_r as f32);

            if any_active || (final_l * final_l + final_r * final_r) > 1e-12 {
                self.tail_samples = (1.1 * self.sample_rate) as u64;
            } else if self.tail_samples > 0 {
                self.tail_samples -= 1;
            }

            self.gesture_force *= self.gesture_decay;
            self.sample_index = self.sample_index.wrapping_add(1);
            if (self.sample_index & 63) == 0 {
                for v in &mut self.voices {
                    if v.active {
                        v.flush_denormals();
                    }
                }
                for s in &mut self.sympathetic {
                    s.flush_denormals();
                }
                self.continuum_lpf_l.flush_denormals();
                self.continuum_lpf_r.flush_denormals();
                self.continuum_hpf_l.flush_denormals();
                self.continuum_hpf_r.flush_denormals();
                self.air_hpf_l.flush_denormals();
                self.air_hpf_r.flush_denormals();
                self.shimmer_sq.flush_denormals();
                self.shimmer_bp.flush_denormals();
                self.volume_smooth = flush_denormal(self.volume_smooth);
                self.gesture_force = flush_denormal(self.gesture_force);
                self.pitch_bend_smooth = sanitize(self.pitch_bend_smooth);
            }
        }
    }

    fn is_active(&self) -> bool {
        self.tail_samples > 0 || self.voices.iter().any(|v| v.active)
    }
}
