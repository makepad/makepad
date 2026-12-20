//! Continuous SI concert-grand piano scaling, U-shaped inharmonicity `B(k)`,
//! and analytic Railsback stretch tuning.
//!
//! All 88 keys (`MIDI 21..=108`, A0 to C8) derive every mechanical and acoustic
//! parameter smoothly from continuous physical material and geometry laws with
//! zero empirical per-note lookup tables.
//!
//! # References
//! - Fletcher & Rossing, *The Physics of Musical Instruments* (piano scaling,
//!   inharmonicity, and stretch tuning).
//! - Conklin (1996), *Design and tone in the mechanoacoustic piano*.
//! - Askenfelt & Jansson (1990–1993), *From touch to string vibrations*.

use std::f64::consts::PI;

/// Lowest piano MIDI note (A0).
pub const PIANO_MIN_NOTE: u8 = 21;

/// Highest piano MIDI note (C8).
pub const PIANO_MAX_NOTE: u8 = 108;

/// Total number of standard grand piano keys (`21..=108`).
pub const PIANO_NUM_KEYS: usize = 88;

/// First undamped treble MIDI note (`F#6`, `k >= 90` has no damper felt).
pub const FIRST_UNDAMPED_NOTE: u8 = 90;

/// Highest MIDI note carrying longitudinal phantom partial resonators (`G#2`).
pub const LAST_PHANTOM_NOTE: u8 = 44;

/// Lowest MIDI note driving the treble duplex / aliquot resonance bank (`C4`).
pub const FIRST_DUPLEX_NOTE: u8 = 60;

/// Young's modulus of music-wire spring steel (Pa).
pub const STEEL_YOUNG_MODULUS: f64 = 2.0e11;

/// Mass density of music-wire spring steel (kg/m^3).
pub const STEEL_DENSITY: f64 = 7850.0;

/// Longitudinal wave speed in plain steel wire (`sqrt(E / rho)`, m/s).
pub const STEEL_LONGITUDINAL_SPEED: f64 = 5100.0;

/// Continuous physical preset variations derived from geometry and felt laws
/// (zero empirical per-note lookup tables).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PianoPreset {
    /// 9-foot (2.74 m) concert grand piano with long bass scale and broad dynamic range.
    #[default]
    ConcertGrand,
    /// 7-foot (2.11 m) studio grand with slightly higher bass inharmonicity and focused body.
    StudioGrand,
    /// Warmer, slightly softer-felt salon grand voicing.
    WarmSalon,
}

/// Stereo microphone listening perspective above the soundboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StereoPerspective {
    /// Pianist perspective: bass left, treble right.
    #[default]
    Player,
    /// Audience perspective: treble left, bass right.
    Audience,
}

/// Continuous configuration for [`super::GrandPiano`].
#[derive(Clone, Copy, Debug)]
pub struct PianoConfig {
    /// Physical instrument scale and voicing preset.
    pub preset: PianoPreset,
    /// Virtual stereo microphone perspective (`Player` or `Audience`).
    pub perspective: StereoPerspective,
    /// Concert pitch reference for A4 in Hz (default `440.0`).
    pub a4_hz: f64,
    /// Room FDN wet mix in `[0.0, 1.0]` (default `0.22`).
    pub room_mix: f64,
    /// Master output trim in linear gain (default `1.0`).
    pub master_gain: f64,
}

impl Default for PianoConfig {
    fn default() -> Self {
        Self {
            preset: PianoPreset::ConcertGrand,
            perspective: StereoPerspective::Player,
            a4_hz: 440.0,
            room_mix: 0.22,
            master_gain: 1.0,
        }
    }
}

impl PianoPreset {
    /// Effective rim-limited bass length ceiling in meters.
    #[inline]
    pub(crate) fn rim_length_m(self) -> f64 {
        match self {
            Self::ConcertGrand => 2.13,
            Self::StudioGrand => 1.76,
            Self::WarmSalon => 1.92,
        }
    }

    /// Global hammer felt stiffness multiplier.
    #[inline]
    pub(crate) fn felt_stiffness_scale(self) -> f64 {
        match self {
            Self::ConcertGrand => 1.0,
            Self::StudioGrand => 1.08,
            Self::WarmSalon => 0.78,
        }
    }

    /// Soundboard FDN decay multiplier.
    #[inline]
    pub(crate) fn board_t60_scale(self) -> f64 {
        match self {
            Self::ConcertGrand => 1.0,
            Self::StudioGrand => 0.90,
            Self::WarmSalon => 1.05,
        }
    }

    /// Default room reverberation time scale.
    #[inline]
    pub(crate) fn room_rt60_low(self) -> f64 {
        match self {
            Self::ConcertGrand => 1.55,
            Self::StudioGrand => 1.10,
            Self::WarmSalon => 1.35,
        }
    }
}

/// Complete physical specification of a single piano key derived from continuous SI laws.
#[derive(Clone, Copy, Debug)]
pub struct KeyScaleSpec {
    /// MIDI note number (`21..=108`).
    pub midi: u8,
    /// Key index (`0..88`).
    pub key_idx: usize,
    /// Normalized compass position `u = (midi - 21) / 87 in [0, 1]`.
    pub u: f64,
    /// Number of unison strings (`1` monochord, `2` bichord, `3` trichord).
    pub num_strings: usize,
    /// Analytic Railsback stretch-tuned fundamental frequency `f_1(k)` in Hz.
    pub f1_hz: f64,
    /// 12-TET reference frequency in Hz.
    pub f_et_hz: f64,
    /// Speaking length `L(k)` in meters.
    pub length_m: f64,
    /// Steel core diameter `d_c(k)` in meters.
    pub core_diam_m: f64,
    /// Per-string tension `T(k)` in Newtons.
    pub tension_n: f64,
    /// Total linear mass density `mu(k)` in kg/m (including copper winding for bass strings).
    pub linear_density: f64,
    /// Steel core linear mass density `mu_core(k)` in kg/m.
    pub core_density: f64,
    /// Per-string characteristic transverse wave impedance `Z_0 = sqrt(T * mu)` in kg/s.
    pub z0: f64,
    /// Transverse wave speed `c = 2 * L * f_1` in m/s.
    pub wave_speed: f64,
    /// Longitudinal wave speed `c_L = 5100 * sqrt(mu_core / mu)` in m/s.
    pub longitudinal_speed: f64,
    /// Dimensionless stiff-string inharmonicity coefficient `B(k)`.
    pub b_inharm: f64,
    /// Relative hammer strike point `beta(k) = x_0 / L(k)`.
    pub strike_beta: f64,
    /// Physical hammer crown width `w_crown(k)` in meters.
    pub crown_width_m: f64,
    /// Effective hammer striking mass `m_h(k)` in kg.
    pub hammer_mass_kg: f64,
    /// Stulov felt nonlinearity exponent `p(k) in [2.25, 3.10]`.
    pub hammer_p: f64,
    /// Stulov felt hereditary relaxation amplitude `eps(k) in [0.30, 0.42]`.
    pub hammer_eps: f64,
    /// Stulov felt relaxation time constant `tau_0(k)` in seconds.
    pub hammer_tau0_s: f64,
    /// Target mezzo-forte hammer contact duration `tau_c(k)` in seconds.
    pub hammer_tau_c_s: f64,
    /// Intrinsic string damping coefficients `sigma_int(f) = b1 + b2*f + b3*f^2`.
    pub loss_b1: f64,
    pub loss_b2: f64,
    pub loss_b3: f64,
    /// Vertical bridge mechanical resistance `R_v(k)` in kg/s.
    pub bridge_r_v: f64,
    /// Horizontal bridge mechanical resistance `R_h(k)` in kg/s.
    pub bridge_r_h: f64,
    /// Symmetric cross-polarization bridge resistance `R_vh(k)` in kg/s.
    pub bridge_r_vh: f64,
    /// Vertical bridge WDF inertance (effective mass `M_b(k)`) in kg.
    pub bridge_mass_v: f64,
    /// Unison detuning offsets in cents for strings `0..num_strings`.
    pub unison_cents: [f64; 3],
    /// Horizontal polarization offset in cents relative to vertical polarization.
    pub pol_cents: f64,
    /// Nominal vertical hammer strike weights across strings `0..num_strings` (sum to `1.0`).
    pub strike_weights: [f64; 3],
    /// Una corda (soft pedal) hammer strike weights across strings `0..num_strings` (sum to `1.0`).
    pub una_corda_weights: [f64; 3],
    /// Horizontal hammer obliqueness weights across strings `0..num_strings` (sum to `1.0`).
    /// Asymmetric across the curved hammer crown so trichord horizontal aftersound sings smoothly
    /// without exact-zero destructive cancellation holes.
    pub horz_weights: [f64; 3],
    /// Whether this key has a felt damper (`midi < 90`).
    pub has_damper: bool,
    /// Damper slew time constant `tau_damp(k)` in seconds.
    pub damper_tau_s: f64,
}

/// Normalized compass coordinate `u = (midi - 21) / 87 in [0, 1]`.
#[inline]
pub fn compass_u(midi: u8) -> f64 {
    (f64::from(midi.clamp(PIANO_MIN_NOTE, PIANO_MAX_NOTE)) - f64::from(PIANO_MIN_NOTE)) / 87.0
}

/// Number of unison strings for MIDI key `midi in 21..=108`:
/// - `1` (monochord copper-wound): A0–E1 (`21..=28`)
/// - `2` (bichord copper-wound): F1–E2 (`29..=40`)
/// - `3` (trichord plain steel): F2–C8 (`41..=108`)
#[inline]
pub const fn string_count(midi: u8) -> usize {
    if midi <= 28 {
        1
    } else if midi <= 40 {
        2
    } else {
        3
    }
}

/// Equal-temperament reference frequency anchored at `a4_hz`.
#[inline]
pub fn et_freq_hz(midi: u8, a4_hz: f64) -> f64 {
    a4_hz * 2.0_f64.powf((f64::from(midi) - 69.0) / 12.0)
}

/// Smooth rim-saturated speaking length `L(k)` in meters.
///
/// Follows constant-stress concert-grand scaling (`~2^(1/13.35)` per semitone)
/// smoothly saturated by the curved grand piano rim length in the bass:
/// `A0 ~= 2.05 m`, `C2 ~= 1.63 m`, `C4 ~= 0.62 m`, `C8 ~= 0.052 m`.
#[inline]
pub fn speaking_length_m(midi: u8, preset: PianoPreset) -> f64 {
    let k = f64::from(midi.clamp(PIANO_MIN_NOTE, PIANO_MAX_NOTE));
    let l_c8 = 0.0525;
    let l_ideal = l_c8 * 2.0_f64.powf((108.0 - k) / 13.38);
    let l_rim = preset.rim_length_m();
    let q = 2.75;
    (l_ideal.powf(-q) + l_rim.powf(-q)).powf(-1.0 / q)
}

/// Smooth steel core wire diameter `d_c(k)` in meters.
///
/// Copper-wound bass strings use a thicker steel core at A0 tapering smoothly into
/// the wound/plain break near E2–G2, then plain music wire tapering down to C8.
#[inline]
pub fn core_diameter_m(midi: u8) -> f64 {
    let k = f64::from(midi.clamp(PIANO_MIN_NOTE, PIANO_MAX_NOTE));
    let u = compass_u(midi);
    // Smooth plain-wire baseline tapering from ~1.07 mm near E2 to 0.74 mm at C8
    let d_plain_mm = 1.095 - 0.355 * u.powf(1.15);
    // Extra wound bass steel-core thickness smoothly decaying toward E2 (k = 40)
    let bass_t = ((40.0 - k) / 19.0).clamp(0.0, 1.0);
    let d_bass_extra_mm = 0.62 * bass_t * bass_t * (3.0 - 2.0 * bass_t);
    (d_plain_mm + d_bass_extra_mm) * 1.0e-3
}

/// Compute per-string tension `T(k)` (N), total linear density `mu(k)` (kg/m),
/// and steel core density `mu_core(k)` (kg/m) self-consistently in SI units.
fn string_mechanics(midi: u8, preset: PianoPreset, a4_hz: f64) -> (f64, f64, f64, f64) {
    let l = speaking_length_m(midi, preset);
    let d_c = core_diameter_m(midi);
    let mu_core = 0.25 * PI * STEEL_DENSITY * d_c * d_c;
    let f_et = et_freq_hz(midi, a4_hz);
    let u = compass_u(midi);

    // Smooth per-string tension law for wound bass: monochord carries higher per-string
    // tension (~1220..1340 N) than bichord (~620..780 N per string) so total course
    // impedance N*Z_0 transitions smoothly across both string-count breaks (28->29 and 40->41).
    let t_plain_exact = 4.0 * l * l * f_et * f_et * mu_core;
    let (tension, mu_total) = if midi <= 28 {
        let frac = ((f64::from(midi) - 21.0) / 7.0).clamp(0.0, 1.0);
        let t = (1340.0 - 120.0 * frac).max(t_plain_exact * 1.05);
        let mu = t / (4.0 * l * l * f_et * f_et);
        (t, mu.max(mu_core))
    } else if midi <= 40 {
        let frac = ((f64::from(midi) - 29.0) / 11.0).clamp(0.0, 1.0);
        let t = (620.0 + 160.0 * frac).max(t_plain_exact * 1.05);
        let mu = t / (4.0 * l * l * f_et * f_et);
        (t, mu.max(mu_core))
    } else {
        // Plain steel trichords: tension follows T = 4 * L^2 * f^2 * mu_core self-consistently.
        let _ = u;
        (t_plain_exact, mu_core)
    };
    (l, d_c, tension, mu_total)
}

/// Physical stiff-string inharmonicity coefficient `B(k) = pi^3 * E * d_c^4 / (64 * T * L^2)`.
///
/// Naturally yields the U-shaped concert-grand curve:
/// `B(A0) ~= 1.7e-4`, dipping to `~7e-5` near E2–G2, rising to `~3.3e-4` at C4,
/// `~1.8e-3` at C6, and `~1.2e-2` at C8.
pub fn inharmonicity_b(midi: u8, preset: PianoPreset, a4_hz: f64) -> f64 {
    let (l, d_c, tension, _mu) = string_mechanics(midi, preset, a4_hz);
    let d4 = d_c * d_c * d_c * d_c;
    (PI * PI * PI * STEEL_YOUNG_MODULUS * d4) / (64.0 * tension * l * l)
}

/// Exact octave stretch ratio aligning partial `2*m` of `k_lo` with partial `m` of `k_hi`:
/// `R(k_lo, k_hi; m) = 2 * sqrt(((1 + 4*m^2*B_lo) / (1 + B_lo)) * ((1 + B_hi) / (1 + m^2*B_hi)))`.
#[inline]
fn octave_stretch_ratio(b_lo: f64, b_hi: f64, m: f64) -> f64 {
    let m2 = m * m;
    let num = (1.0 + 4.0 * m2 * b_lo) * (1.0 + b_hi);
    let den = (1.0 + b_lo) * (1.0 + m2 * b_hi);
    2.0 * (num / den).sqrt()
}

/// Compute the full 88-key analytic Railsback stretch-tuned fundamental table `f_1(k)` in Hz,
/// anchored at `A4 (MIDI 69) = a4_hz`.
pub fn compute_railsback_table(preset: PianoPreset, a4_hz: f64) -> [f64; PIANO_NUM_KEYS] {
    let a4 = if a4_hz.is_finite() {
        a4_hz.clamp(380.0, 520.0)
    } else {
        440.0
    };

    let mut b_vals = [0.0_f64; PIANO_NUM_KEYS];
    for idx in 0..PIANO_NUM_KEYS {
        b_vals[idx] = inharmonicity_b(PIANO_MIN_NOTE + idx as u8, preset, a4);
    }

    let mut freqs = [0.0_f64; PIANO_NUM_KEYS];
    let idx_a3 = (57 - PIANO_MIN_NOTE) as usize;
    let idx_a4 = (69 - PIANO_MIN_NOTE) as usize;

    // 1. Temperament octave A3..=A4: distribute the 4:2 octave stretch equally across 12 semitones.
    let r_temp = octave_stretch_ratio(b_vals[idx_a3], b_vals[idx_a4], 2.0);
    for idx in idx_a3..=idx_a4 {
        let semi_from_a4 = (idx as f64) - (idx_a4 as f64);
        freqs[idx] = a4 * r_temp.powf(semi_from_a4 / 12.0);
    }

    // 2. Above A4 (MIDI 70..=108): blend smoothly from 4:2 (m=2) to 2:1 (m=1) over MIDI 69..=88.
    for idx in (idx_a4 + 1)..PIANO_NUM_KEYS {
        let midi = f64::from(PIANO_MIN_NOTE + idx as u8);
        let t = ((midi - 69.0) / 19.0).clamp(0.0, 1.0);
        let s = t * t * (3.0 - 2.0 * t);
        let m = 2.0 - s;
        let r = octave_stretch_ratio(b_vals[idx - 12], b_vals[idx], m);
        freqs[idx] = freqs[idx - 12] * r;
    }

    // 3. Below A3 (MIDI 56 down to 21): smoothly raise matching partial m from 2 (tenor)
    //    to 3 (upper bass) and 5 (lowest octave).
    for idx in (0..idx_a3).rev() {
        let midi = f64::from(PIANO_MIN_NOTE + idx as u8);
        let t = ((57.0 - midi) / 36.0).clamp(0.0, 1.0);
        let m = 2.0 + 1.4 * t + 1.6 * t * t;
        let r = octave_stretch_ratio(b_vals[idx], b_vals[idx + 12], m);
        freqs[idx] = freqs[idx + 12] / r;
    }

    freqs
}

/// Analytic Railsback stretch-tuned fundamental frequency `f_1(midi)` in Hz for the default
/// concert grand anchored at `a4_hz`.
pub fn railsback_freq_hz(midi: u8, preset: PianoPreset, a4_hz: f64) -> f64 {
    let clamped = midi.clamp(PIANO_MIN_NOTE, PIANO_MAX_NOTE);
    let table = compute_railsback_table(preset, a4_hz);
    table[(clamped - PIANO_MIN_NOTE) as usize]
}

/// Deterministic micro-variation in `[-1.0, 1.0]` from key index (for authentic subtle per-key
/// unison and polarization detuning without random runtime drift).
#[inline]
pub(crate) fn key_detune_jitter(key_idx: usize, salt: u64) -> f64 {
    let mut x = (key_idx as u64).wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ salt;
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let u = ((x >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
    2.0 * u - 1.0
}

/// Mix a non-zero instrument `variation` seed into a per-key jitter salt (variation `0` keeps it).
#[inline]
pub(crate) fn salted(salt: u64, variation: u64) -> u64 {
    if variation == 0 {
        return salt;
    }
    let mut x = salt ^ variation.wrapping_mul(0xd6e8_feb8_6659_fd93);
    x ^= x >> 32;
    x.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Build the 88-key physical specification table for one individual instrument:
/// `variation == 0` is the reference piano; any other seed re-draws the per-key unison,
/// polarization and felt-voicing deviations (a different tuner's and voicer's hand) without
/// moving any fundamental by more than a fraction of a cent.
pub fn build_scale_table(config: PianoConfig, variation: u64) -> [KeyScaleSpec; PIANO_NUM_KEYS] {
    let a4 = if config.a4_hz.is_finite() {
        config.a4_hz.clamp(380.0, 520.0)
    } else {
        440.0
    };
    let railsback = compute_railsback_table(config.preset, a4);
    let vary = if variation == 0 { 0.0 } else { 1.0 };

    std::array::from_fn(|key_idx| {
        let midi = PIANO_MIN_NOTE + key_idx as u8;
        let u = compass_u(midi);
        let num_strings = string_count(midi);
        let f1_hz = railsback[key_idx];
        let f_et_hz = et_freq_hz(midi, a4);

        let (length_m, core_diam_m, tension_n, linear_density) =
            string_mechanics(midi, config.preset, a4);
        let core_density = 0.25 * PI * STEEL_DENSITY * core_diam_m * core_diam_m;
        let z0 = (tension_n * linear_density).sqrt();
        let wave_speed = 2.0 * length_m * f1_hz;
        let longitudinal_speed =
            STEEL_LONGITUDINAL_SPEED * (core_density / linear_density).clamp(0.05, 1.0).sqrt();

        let d4 = core_diam_m * core_diam_m * core_diam_m * core_diam_m;
        let b_inharm =
            (PI * PI * PI * STEEL_YOUNG_MODULUS * d4) / (64.0 * tension_n * length_m * length_m);

        // Strike geometry & Stulov felt parameters (Spec §2.3).
        // Concert-grand strike ratio tapers gently from 1/8 (0.125) in bass to ~1/9.5 (0.105)
        // at C8 (5.5 mm from the capo d'astro bar on a 52.5 mm wire, clearing the 4.5 mm crown).
        let strike_beta = 0.125 - 0.020 * u;
        let crown_width_m = (11.5 - 7.0 * u) * 1.0e-3;
        let hammer_mass_kg = 0.0020 + 0.0085 * (1.0 - u).powf(1.6);
        let hammer_p = 2.25 + 0.85 * u;
        let hammer_eps = 0.42 - 0.12 * u;
        let hammer_tau0_s = 0.35e-3 * (1.0 - 0.55 * u);
        // Smooth physical exponential mezzo-forte contact duration (Chaigne-Askenfelt):
        // 3.40 ms (A0) -> 0.78 ms (C4) -> 0.31 ms (C6) -> 0.125 ms (C8, < 0.55*T1 for crisp rebound)
        let hammer_tau_c_s = 3.40e-3
            * (0.125_f64 / 3.40).powf(u)
            * (1.0 + 0.05 * vary * key_detune_jitter(key_idx, salted(0x3c6e_f372, variation)));

        // Smooth intrinsic string attenuation law sigma_int(f) = b1 + b2*f + b3*f^2
        let loss_b1 = 0.24 + 0.22 * u + 0.35 * u * u * u;
        // Upper partials of bass/tenor strings shed energy faster, so the bright prompt sound
        // fades into a darker, longer aftersound; treble strings keep their upper partials.
        let hf_loss = 1.0 + 0.4 * (1.0 - u);
        let loss_b2 = (3.6e-4 + 3.0e-4 * u) * hf_loss;
        // Viscoelastic wire loss grows with f^2: partials near 5 kHz die within about a second and
        // those near 10 kHz within a few tenths, so a struck note starts bright and darkens. The
        // top octaves keep their v2 law: their fundamentals already sit at several kHz.
        let loss_b3 = (1.6e-8 + 1.0e-7 * u) * hf_loss * (1.0 + 2.0 * (1.0 - u).powf(1.5));

        // Vertical prompt bridge decay rate -> strictly passive SPD bridge impedance matrix R_b
        let sigma_prompt_bridge = 0.40 + 1.2 * u.powf(1.1) + 7.5 * u.powf(3.5);
        let nz0 = (num_strings as f64) * z0;
        let exp_decay = (-sigma_prompt_bridge / f1_hz).exp().clamp(0.5, 0.9999);
        let bridge_r_v = (nz0 * (1.0 + exp_decay) / (1.0 - exp_decay)).max(28.0 * nz0);
        let bridge_r_h = 24.0 * bridge_r_v;
        let chi = 0.16;
        let bridge_r_vh = chi * (bridge_r_v * bridge_r_h).sqrt();
        // Passive WDF bridge inertance raises bridge impedance smoothly above f_corner
        // so upper partials sing warmly without non-passive feedback hacks.
        let f_corner = 650.0 + 2100.0 * u;
        let bridge_mass_v = bridge_r_v / (2.0 * PI * f_corner);

        // Unison mistuning (Spec §3.4: 0.7..1.2 cents, gently tapering above C6 to 0.4 cents)
        // Tuners leave the bass courses a little wider so their partials fan out into slow beats.
        let mut delta_u = 0.85 + 0.50 * u + 2.4 * (1.0 - u).powi(4);
        if midi > 84 {
            let hi_t = (f64::from(midi - 84) / 24.0).clamp(0.0, 1.0);
            let taper = hi_t * hi_t * (3.0 - 2.0 * hi_t);
            delta_u = delta_u * (1.0 - taper) + 0.42 * taper;
        }
        let jitter = 1.0 + 0.12 * key_detune_jitter(key_idx, salted(0x51a9_3f01, variation));
        let du = delta_u * jitter;
        let unison_cents = match num_strings {
            1 => [0.0, 0.0, 0.0],
            2 => [-0.55 * du, 0.55 * du, 0.0],
            _ => [-0.95 * du, 0.10 * du, 0.85 * du],
        };
        let pol_cents = 0.62 + 0.22 * key_detune_jitter(key_idx, salted(0x77b2_c419, variation));

        let (strike_weights, una_corda_weights, horz_weights) = match num_strings {
            1 => ([1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 0.0, 0.0]),
            2 => ([0.52, 0.48, 0.0], [0.76, 0.24, 0.0], [0.78, 0.22, 0.0]),
            _ => ([0.36, 0.33, 0.31], [0.52, 0.48, 0.0], [0.10, 0.80, 0.10]),
        };

        let has_damper = midi < FIRST_UNDAMPED_NOTE;
        let damper_tau_s = 0.012 + 0.038 * (1.0 - u);

        KeyScaleSpec {
            midi,
            key_idx,
            u,
            num_strings,
            f1_hz,
            f_et_hz,
            length_m,
            core_diam_m,
            tension_n,
            linear_density,
            core_density,
            z0,
            wave_speed,
            longitudinal_speed,
            b_inharm,
            strike_beta,
            crown_width_m,
            hammer_mass_kg,
            hammer_p,
            hammer_eps,
            hammer_tau0_s,
            hammer_tau_c_s,
            loss_b1,
            loss_b2,
            loss_b3,
            bridge_r_v,
            bridge_r_h,
            bridge_r_vh,
            bridge_mass_v,
            unison_cents,
            pol_cents,
            strike_weights,
            una_corda_weights,
            horz_weights,
            has_damper,
            damper_tau_s,
        }
    })
}

/// Convert MIDI velocity (`1..=127`) to physical hammer striking speed in m/s
/// following the Askenfelt–Jansson concert-grand touch curve. The constant term is the slowest
/// controlled key-release speed of the action, which keeps pianissimo audible and articulate.
#[inline]
pub fn velocity_to_hammer_speed(velocity: u8) -> f64 {
    let v = f64::from(velocity.clamp(1, 127)) / 127.0;
    0.14 + 5.13 * v.powf(2.10)
}
