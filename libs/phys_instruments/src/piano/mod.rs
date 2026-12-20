//! Convergent waveguide-hybrid Grand Piano (`GrandPiano`).
//!
//! # Acoustic Architecture
//! Built strictly from first-principles passive acoustics on [`makepad_phys_dsp`]
//! with zero empirical per-note lookup tables:
//! - **Continuous SI scaling (`scale.rs`):** 88 keys (`MIDI 21..=108`, A0–C8),
//!   monochord / bichord / trichord string counts, smooth rim-saturated speaking
//!   lengths, U-shaped stiffness inharmonicity `B(k)`, and analytic Railsback
//!   stretch tuning with exact fundamental pitch normalization (`f_1` exact).
//! - **Oversampled Stulov hereditary felt hammer (`hammer.rs`):** Implicit
//!   monotone scalar Newton–Bisection solver (`g'(F) >= 1`) running at ~176–192 kHz
//!   (`4x` at `44.1/48 kHz`, `2x` at `96 kHz`, `1x` at `192 kHz`) with physical
//!   raised-cosine crown width and elliptic polyphase half-band decimation.
//! - **Coupled dual-polarization waveguides & 2x2 WDF bridge (`string.rs`):**
//!   `f64` Thiran fractional delays, bounded-pole dispersion allpass cascades
//!   (`rho <= 0.955`), 2-stage strictly passive loop loss, progressive
//!   frequency-selective passive dampers with cubic half-pedalling / sostenuto /
//!   una corda, passive 2x2 SPD bridge impedance + WDF vertical inertance (generating
//!   authentic Weinreich prompt/aftersound and living unison beating), alias-free
//!   bandlimited longitudinal phantoms (`k <= 44`), and a strictly passive
//!   88-key feedforward sympathetic waveguide bank.
//! - **Full-band passive spruce soundboard & ORTF stereo stage (`board.rs`):**
//!   8 curved bridge spatial taps, 56 orthotropic ribbed Sitka spruce plate modes
//!   below the `1 kHz` Linkwitz–Riley crossover, 16-line passive spruce Body FDN
//!   above `1 kHz`, `82 Hz` dipole radiation HPF, 24-mode treble duplex scale,
//!   physical keybed thump & damper felt hush, physical ORTF stereo mic projection,
//!   stereo-preserving 16-line modulated Room FDN, and transparent `-1 dBFS` C1
//!   soft-clip safety ceiling.
//!
//! # Credit & Attribution
//! Inspired by **Jyrki Alakuijala**'s `pajupilli` simulated-instrument work,
//! alongside foundational piano acoustics theory by Weinreich (1977), Stulov (1995),
//! Bank / Välimäki / Abel, Giordano (1998), Askenfelt & Jansson, and Julius O. Smith III.
//! Implemented as 100% original clean-room Rust (`MIT OR Apache-2.0`).

pub mod board;
pub mod hammer;
pub mod scale;
pub mod string;

use makepad_phys_dsp::{
    clamp_sample_rate, one_pole_coeff, sanitize_f32, soft_clip_c1,
};

use crate::{PhysControl, PhysInstrument};

pub use scale::{
    compute_railsback_table, inharmonicity_b, railsback_freq_hz, KeyScaleSpec, PianoConfig,
    PianoPreset, StereoPerspective, PIANO_MAX_NOTE, PIANO_MIN_NOTE, PIANO_NUM_KEYS,
};

use board::{BridgeBus, SoundboardStage};
use scale::build_scale_table;
use string::{PianoKey, SympatheticBank};

/// Convergent waveguide-hybrid Concert Grand Piano implementing [`PhysInstrument`].
///
/// Pre-allocates all 88 permanent keys, sympathetic waveguides, soundboard, stereo
/// mic stage, and room FDN once at construction (`new` / `with_config`). Every
/// real-time method (`note_on`, `note_off`, `control`, `all_notes_off`, `render`)
/// runs in bounded time with zero heap allocations, zero locks, zero panics, and
/// bit-identical output across arbitrary host buffer chunkings.
#[derive(Clone, Debug)]
pub struct GrandPiano {
    sample_rate: f64,
    config: PianoConfig,
    keys: Vec<PianoKey>,
    sympathetic: SympatheticBank,
    board: SoundboardStage,
    sustain_target: f64,
    sustain_cur: f64,
    soft_target: f64,
    soft_cur: f64,
    sostenuto_down: bool,
    volume_target: f64,
    volume_cur: f64,
    brightness: f64,
    ctrl_alpha: f64,
    rms_alpha: f64,
    sample_index: u64,
    ringing_rms_est: f64,
    tail_countdown: u32,
}

impl GrandPiano {
    /// Construct the default 9-foot Concert Grand Piano (`Player` ORTF perspective,
    /// `A4 = 440 Hz`, `room_mix = 0.22`) at `sample_rate` Hz.
    pub fn new(sample_rate: f32) -> Self {
        Self::with_config(sample_rate, PianoConfig::default())
    }

    /// Construct a `GrandPiano` with explicit continuous physical configuration
    /// (scale preset, stereo perspective, concert pitch, room mix, and gain).
    pub fn with_config(sample_rate: f32, config: PianoConfig) -> Self {
        Self::with_config_and_variation(sample_rate, config, 0)
    }

    /// Construct an individual default grand: `variation == 0` is the reference instrument
    /// (identical to [`GrandPiano::new`]); another seed gives a different tuner's unison
    /// pattern, voicer's felt, soundboard resonance detail and strike/release randomness,
    /// without moving any fundamental by more than a fraction of a cent.
    pub fn with_variation(sample_rate: f32, variation: u64) -> Self {
        Self::with_config_and_variation(sample_rate, PianoConfig::default(), variation)
    }

    /// [`GrandPiano::with_config`] for the individual instrument `variation`.
    pub fn with_config_and_variation(sample_rate: f32, config: PianoConfig, variation: u64) -> Self {
        let fs = clamp_sample_rate(f64::from(sample_rate));
        let dt = 1.0 / fs;
        let specs = build_scale_table(config, variation);
        let felt_scale = config.preset.felt_stiffness_scale();

        let keys: Vec<PianoKey> = specs
            .iter()
            .map(|&spec| PianoKey::new(fs, spec, felt_scale, variation))
            .collect();
        let sympathetic = SympatheticBank::new(fs, &specs);
        let board = SoundboardStage::new(fs, config, variation);

        Self {
            sample_rate: fs,
            config,
            keys,
            sympathetic,
            board,
            sustain_target: 0.0,
            sustain_cur: 0.0,
            soft_target: 0.0,
            soft_cur: 0.0,
            sostenuto_down: false,
            volume_target: 1.0,
            volume_cur: 1.0,
            brightness: 0.5,
            ctrl_alpha: one_pole_coeff(dt, 0.008),
            rms_alpha: one_pole_coeff(dt, 0.010),
            sample_index: 0,
            ringing_rms_est: 0.0,
            tail_countdown: 0,
        }
    }

    /// Construct a preset variant (`ConcertGrand`, `StudioGrand`, or `WarmSalon`) with default
    /// player perspective and concert pitch.
    pub fn with_preset(sample_rate: f32, preset: PianoPreset) -> Self {
        Self::with_config(
            sample_rate,
            PianoConfig {
                preset,
                ..PianoConfig::default()
            },
        )
    }

    /// Active continuous configuration.
    #[inline]
    pub fn config(&self) -> PianoConfig {
        self.config
    }

    /// Inspect the physical specification of MIDI key `midi` (`21..=108`), or `None` if out of range.
    #[inline]
    pub fn key_spec(&self, midi: u8) -> Option<&KeyScaleSpec> {
        if !(PIANO_MIN_NOTE..=PIANO_MAX_NOTE).contains(&midi) {
            return None;
        }
        Some(self.keys[(midi - PIANO_MIN_NOTE) as usize].spec())
    }

    /// Update room FDN wet mix `[0.0, 1.0]` without allocating.
    #[inline]
    pub fn set_room_mix(&mut self, mix: f64) {
        self.config.room_mix = mix.clamp(0.0, 1.0);
        self.board.set_room_mix(self.config.room_mix);
    }

    /// Hard-reset all string waveguides, sympathetic bank, soundboard, and room buffers to silence.
    pub fn reset(&mut self) {
        for key in &mut self.keys {
            key.clear();
        }
        self.sympathetic.clear();
        self.board.clear();
        self.sustain_target = 0.0;
        self.sustain_cur = 0.0;
        self.soft_target = 0.0;
        self.soft_cur = 0.0;
        self.sostenuto_down = false;
        self.ringing_rms_est = 0.0;
        self.tail_countdown = 0;
    }

    #[inline]
    fn key_index(note: u8) -> Option<usize> {
        if (PIANO_MIN_NOTE..=PIANO_MAX_NOTE).contains(&note) {
            Some((note - PIANO_MIN_NOTE) as usize)
        } else {
            None
        }
    }
}

impl PhysInstrument for GrandPiano {
    fn name(&self) -> &str {
        match self.config.preset {
            PianoPreset::ConcertGrand => "grand_piano",
            PianoPreset::StudioGrand => "studio_grand_piano",
            PianoPreset::WarmSalon => "warm_salon_piano",
        }
    }

    #[inline]
    fn sample_rate(&self) -> f32 {
        self.sample_rate as f32
    }

    fn note_on(&mut self, note: u8, velocity: u8) {
        if velocity == 0 {
            self.note_off(note);
            return;
        }
        let Some(idx) = Self::key_index(note) else {
            return;
        };
        let vh = self.keys[idx].note_on(velocity, self.soft_cur, self.brightness);
        self.board.trigger_keybed(note, vh);
        self.tail_countdown = (self.sample_rate * 4.0) as u32;
    }

    fn note_off(&mut self, note: u8) {
        let Some(idx) = Self::key_index(note) else {
            return;
        };
        let ringing = self.keys[idx].note_off();
        if self.sustain_cur < 0.35 && self.keys[idx].spec().has_damper {
            self.board.trigger_key_damper_hush(ringing * 0.05);
        }
    }

    fn control(&mut self, control: PhysControl, value: f32) {
        let v = if value.is_finite() {
            f64::from(value).clamp(0.0, 1.0)
        } else {
            return;
        };
        match control {
            PhysControl::Sustain => {
                self.sustain_target = v;
            }
            PhysControl::Soft => {
                self.soft_target = v;
            }
            PhysControl::Sostenuto => {
                let down = v >= 0.5;
                if down && !self.sostenuto_down {
                    // Latch all currently held keys
                    for key in &mut self.keys {
                        key.set_sostenuto(key.is_held());
                    }
                } else if !down && self.sostenuto_down {
                    // Release all sostenuto latches
                    for key in &mut self.keys {
                        key.set_sostenuto(false);
                    }
                }
                self.sostenuto_down = down;
            }
            PhysControl::Volume => {
                self.volume_target = v;
            }
            PhysControl::Brightness => {
                self.brightness = v;
            }
            PhysControl::Modulation
            | PhysControl::PitchBend
            | PhysControl::Breath
            | PhysControl::Stopped => {}
        }
    }

    fn all_notes_off(&mut self) {
        self.sustain_target = 0.0;
        self.sostenuto_down = false;
        for key in &mut self.keys {
            key.note_off();
            key.set_sostenuto(false);
        }
    }

    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let n_frames = out_l.len().min(out_r.len());
        for frame in 0..n_frames {
            // 1. Sample-accurate control slews (exact chunk-size determinism!)
            self.sustain_cur += self.ctrl_alpha * (self.sustain_target - self.sustain_cur);
            self.soft_cur += self.ctrl_alpha * (self.soft_target - self.soft_cur);
            self.volume_cur += self.ctrl_alpha * (self.volume_target - self.volume_cur);

            self.board
                .update_pedal_hush(self.sustain_cur, self.ringing_rms_est);

            // 2. Step all active main keys -> accumulate spatial bridge taps + duplex bus
            let mut main_bus = BridgeBus::default();
            let mut main_forces = [0.0_f64; PIANO_NUM_KEYS];
            let mut duplex_drive = 0.0;
            let mut any_key_active = false;

            for (idx, key) in self.keys.iter_mut().enumerate() {
                if key.is_active() {
                    any_key_active = true;
                    main_forces[idx] =
                        key.step_sample(self.sustain_cur, &mut main_bus, &mut duplex_drive);
                } else {
                    // Fast damper-only update keeps idle sympathetic dampers synced with zero DSP cost
                    key.update_damper_idle(self.sustain_cur);
                }
            }

            // 3. Strictly passive feedforward 88-key sympathetic resonance bank
            let mut board_bus = main_bus;
            self.sympathetic.process(
                &self.keys,
                self.sustain_cur,
                &main_bus.dry,
                &main_forces,
                &mut board_bus,
            );

            // 4. Full-band passive spruce soundboard, duplex scale, ORTF stereo mics, and Room FDN
            let (raw_l, raw_r) = self.board.process(board_bus, duplex_drive);

            // 5. Master volume + transparent -1 dBFS (0.891) C1 soft-clip safety ceiling
            let scaled_l = soft_clip_c1(raw_l * self.volume_cur, 0.891);
            let scaled_r = soft_clip_c1(raw_r * self.volume_cur, 0.891);

            let y_l = sanitize_f32(scaled_l as f32);
            let y_r = sanitize_f32(scaled_r as f32);
            out_l[frame] = y_l;
            out_r[frame] = y_r;

            // Update lightweight ringing envelope estimate (used for damper-drop hush scaling)
            let mono_abs = 0.5 * (scaled_l.abs() + scaled_r.abs());
            self.ringing_rms_est += self.rms_alpha * (mono_abs - self.ringing_rms_est);

            if any_key_active || mono_abs > 1e-6 {
                self.tail_countdown = (self.sample_rate * 3.5) as u32;
            } else if self.tail_countdown > 0 {
                self.tail_countdown -= 1;
            }

            // 6. Absolute sample-grid periodic housekeeping (chunk-size invariant!)
            self.sample_index = self.sample_index.wrapping_add(1);
            if (self.sample_index & 63) == 0 {
                for key in &mut self.keys {
                    key.housekeeping_64();
                }
                self.sympathetic.housekeeping_64(&self.keys, self.sustain_cur);
                if self.ringing_rms_est < 1e-24 {
                    self.ringing_rms_est = 0.0;
                }
            }
        }
    }

    fn is_active(&self) -> bool {
        self.tail_countdown > 0
            || self.keys.iter().any(|k| k.is_active())
            || self.sympathetic.any_active()
            || self.board.body_energy() > 1e-18
    }
}
