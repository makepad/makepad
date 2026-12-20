//! Full-band passive orthotropic spruce soundboard, duplex aliquot bank,
//! mechanical action noise, physical ORTF/A-B stereo mic stage, and stereo Room FDN.
//!
//! # Architecture
//! - **8 curved bridge spatial taps** from A0 (`x_b = 0.12`) to C8 (`x_b = 0.89`).
//! - **96 orthotropic ribbed spruce plate modes** (`f_{1,1} ~= 78 Hz` up to `~1 kHz`,
//!   overlapping `Q ~ 10..15`, low-mid body warmth around `280 Hz`) driven by analytical mode shapes `sin(m*pi*x_b)*sin(n*pi*y_b)`
//!   with zero duplicated modal banks.
//! - **16-line passive spruce Body FDN** above the phase-coherent `1 kHz` Linkwitz–Riley
//!   crossover (`1.6–8.8 ms` prime delays, Fast-Hadamard mixing, wood T60 shelves).
//! - **82 Hz 2nd-order Butterworth dipole radiation HPF** modeling front-to-back acoustic
//!   cancellation below the soundboard's lowest bending resonance.
//! - **24-mode treble duplex / aliquot scale bank** (`k >= 60`).
//! - **Physical keybed thump** (lagged by key-bottom time) and **damper felt hush**.
//! - **Physical ORTF/spaced-pair stereo microphone stage** (`Player` or `Audience` mode)
//!   with exact fractional propagation-delay ITD (`<= 0.45 ms`) and cardioid ILD,
//!   followed by the stereo-preserving 16-line modulated [`RoomFdn`].

use std::f64::consts::{PI, SQRT_2};

use makepad_phys_dsp::{
    clamp_sample_rate, flush_denormal, one_pole_coeff, sanitize, Biquad, BodyResonator, DcBlocker, LinkwitzRiley2,
    MicArrayPreset, ModalBank, ModalSpec, NoiseGen, OnePoleHp, OnePoleLp, RoomFdn, RoomFdnConfig,
    StereoMicArray,
};

use super::scale::{key_detune_jitter, salted, PianoConfig, PianoPreset, StereoPerspective, PIANO_MIN_NOTE};

/// Number of spatial bridge tap regions along the curved grand piano bridge.
pub const NUM_BRIDGE_TAPS: usize = 8;

/// Number of orthotropic ribbed spruce soundboard modes below the 1 kHz crossover.
pub const NUM_BOARD_MODES: usize = 96;

/// Number of treble duplex / aliquot resonance modes (`k >= 60`).
pub const NUM_DUPLEX_MODES: usize = 24;

/// Maximum pending scheduled keybed thump impulses (zero-allocation fixed ring).
const MAX_THUMP_EVENTS: usize = 24;

/// Per-sample bridge force accumulators over the [`NUM_BRIDGE_TAPS`] bridge regions.
///
/// `dry` splits each key linearly between its two neighbouring taps (coherent mean force: drives
/// the sympathetic strings and the direct radiation path). `body` splits it with equal power for
/// the plate modes, whose weakly correlated tap responses add in power rather than amplitude, so
/// keys halfway between taps are not quieter than keys on a tap.
#[derive(Clone, Copy, Debug, Default)]
pub struct BridgeBus {
    pub dry: [f64; NUM_BRIDGE_TAPS],
    pub body: [f64; NUM_BRIDGE_TAPS],
}

/// Fixed routing of one key onto its two neighbouring bridge taps.
#[derive(Clone, Copy, Debug)]
pub struct TapRoute {
    pub tap0: usize,
    pub tap1: usize,
    /// Linear position `frac in [0, 1)` between `tap0` and `tap1`.
    pub frac: f64,
    body_w0: f64,
    body_w1: f64,
}

impl TapRoute {
    /// Route for MIDI key `midi` along the curved bridge.
    pub fn for_key(midi: u8) -> Self {
        let (tap0, tap1, frac) = SoundboardStage::key_to_tap(midi);
        let (body_w1, body_w0) = (0.5 * PI * frac).sin_cos();
        Self {
            tap0,
            tap1,
            frac,
            body_w0,
            body_w1,
        }
    }

    /// Add bridge force `f` onto both buses.
    #[inline]
    pub fn inject(&self, bus: &mut BridgeBus, f: f64) {
        bus.dry[self.tap0] += (1.0 - self.frac) * f;
        bus.dry[self.tap1] += self.frac * f;
        bus.body[self.tap0] += self.body_w0 * f;
        bus.body[self.tap1] += self.body_w1 * f;
    }
}

/// Bridge spatial coordinates `(x_b, y_b)` normalized to `[0, 1] x [0, 1]` on the spruce plate.
fn bridge_tap_coords() -> [(f64, f64); NUM_BRIDGE_TAPS] {
    std::array::from_fn(|t| {
        let s = (t as f64) / ((NUM_BRIDGE_TAPS - 1) as f64);
        let x_b = 0.12 + 0.77 * s;
        let y_b = 0.22 + 0.56 * s - 0.14 * (PI * s).sin();
        (x_b, y_b)
    })
}

/// Generate the lowest 96 orthotropic ribbed Sitka spruce plate bending modes
/// and their analytical spatial bridge tap weights `sin(m*pi*x_b) * sin(n*pi*y_b)`.
fn build_spruce_plate_modes(variation: u64) -> (Vec<ModalSpec>, Vec<f64>) {
    // Concert grand ribbed spruce soundboard proportions and orthotropic stiffness ratios
    // (ribs across the grain raise cross-grain bending stiffness D_y / D_x ~= 0.36).
    let width = 1.44_f64;
    let length = 1.92_f64;
    let alpha_y = 0.30_f64;
    let alpha_xy = 0.38_f64;

    let raw_freq = |m: usize, n: usize| -> f64 {
        let mx = (m as f64) / width;
        let ny = (n as f64) / length;
        let mx2 = mx * mx;
        let ny2 = ny * ny;
        (mx2 * mx2 + 2.0 * alpha_xy * mx2 * ny2 + alpha_y * ny2 * ny2).sqrt()
    };

    let mut raw_modes: Vec<(f64, usize, usize)> = Vec::with_capacity(169);
    for m in 1..=13 {
        for n in 1..=13 {
            raw_modes.push((raw_freq(m, n), m, n));
        }
    }
    raw_modes.sort_by(|a, b| a.0.total_cmp(&b.0));
    raw_modes.truncate(NUM_BOARD_MODES);

    // Crowned/rim-stiffened orthotropic grand soundboard dispersion law
    // `f_{m,n} = sqrt(f_crown^2 + c_plate^2 * raw(m, n)^2)` anchored so `f_{1,1} = 78 Hz`
    // and all 96 modes populate `78..1050 Hz` (~10 Hz average spacing, denser than Giordano's
    // concert grand soundboard modal density below the 1 kHz crossover).
    let r0 = raw_modes[0].0;
    let r55 = raw_modes[NUM_BOARD_MODES - 1].0;
    let c2 = (1050.0_f64 * 1050.0 - 78.0 * 78.0) / (r55 * r55 - r0 * r0);
    let f_crown2 = (78.0 * 78.0 - c2 * r0 * r0).max(0.0);

    let taps = bridge_tap_coords();
    let mut specs = Vec::with_capacity(NUM_BOARD_MODES);
    let mut tap_weights = vec![0.0_f64; NUM_BRIDGE_TAPS * NUM_BOARD_MODES];

    for (mode_idx, &(r_raw, m, n)) in raw_modes.iter().enumerate() {
        // An individual board: each mode sits a little off the nominal grid (wood, ribbing, glue).
        let vary = if variation == 0 { 0.0 } else { 1.0 };
        let freq_hz = (f_crown2 + c2 * r_raw * r_raw).sqrt()
            * (1.0 + 0.015 * vary * key_detune_jitter(mode_idx, salted(0x2545_f491, variation)));
        // Giordano bridge-loaded Sitka spruce soundboard damping (`Q ~= 10..13`),
        // ensuring natural modal overlap without isolated resonant spikes.
        let sigma = (26.0 + 0.24 * freq_hz)
            * (1.0 + 0.10 * vary * key_detune_jitter(mode_idx, salted(0x7f4a_7c15, variation)));
        // Subtle stereo radiation asymmetry derived from mode indices (odd/even plate parity).
        let parity_x = if (m & 1) == 0 { 1.0 } else { -1.0 };
        let parity_y = if (n & 1) == 0 { 1.0 } else { -1.0 };
        let asym = 0.22 * parity_x * parity_y;
        // Wooden low-mid body warmth: the bridge-loaded plate radiates most efficiently around
        // 200-400 Hz, so modes there carry up to twice the radiation weight.
        let warmth = 1.0 + (-0.5 * ((freq_hz / 280.0).ln() / 0.55).powi(2)).exp();
        let norm = warmth / (NUM_BOARD_MODES as f64).sqrt();
        let gain_l = norm * (1.0 + asym);
        let gain_r = norm * (1.0 - asym);
        specs.push(ModalSpec::new(freq_hz, sigma, gain_l, gain_r));

        // Physical Skudrzyk driving-point modal residue `phi_{m,n}(x_b, y_b)^2 >= 0`
        // (exact Green's-function self-admittance numerator on the bridge, avoiding
        // non-physical phase-cancellation holes against the plate continuum).
        for (t, &(xb, yb)) in taps.iter().enumerate() {
            let phi = (m as f64 * PI * xb).sin() * (n as f64 * PI * yb).sin();
            tap_weights[t * NUM_BOARD_MODES + mode_idx] = phi * phi;
        }
    }

    // Normalize per-tap L2 modal coupling energy so every bridge region excites the plate evenly
    // without accidental nodal-line dead spots across adjacent keys.
    for t in 0..NUM_BRIDGE_TAPS {
        let row = &mut tap_weights[t * NUM_BOARD_MODES..(t + 1) * NUM_BOARD_MODES];
        let mut sum_sq = 0.0;
        for &w in row.iter() {
            sum_sq += w * w;
        }
        let rms = (sum_sq / (NUM_BOARD_MODES as f64)).sqrt().max(1e-6);
        let scale_w = 0.5 / rms;
        for w in row.iter_mut() {
            *w *= scale_w;
        }
    }

    (specs, tap_weights)
}

/// Build the 24 treble duplex / aliquot scale resonators (non-speaking bridge-to-hitch-pin
/// wire segments tuned to 3rd–7th harmonic ratios of upper-register fundamentals).
fn build_duplex_bank(sample_rate: f64, a4_hz: f64) -> ModalBank {
    let mut specs = Vec::with_capacity(NUM_DUPLEX_MODES);
    for i in 0..NUM_DUPLEX_MODES {
        // Span treble anchor notes from C4 (60) to G7 (103)
        let frac = (i as f64) / ((NUM_DUPLEX_MODES - 1) as f64);
        let midi = 60.0 + 43.0 * frac;
        let f_base = a4_hz * 2.0_f64.powf((midi - 69.0) / 12.0);
        // Harmonic aliquot ratios 3..=7, smoothly lower in extreme treble to remain in-band
        let ratio = match i % 5 {
            0 => 3.0,
            1 => 4.0,
            2 => 5.0,
            3 => 6.0,
            _ => 7.0,
        };
        // Deterministic +/- 2% geometric bridge-pin placement detune
        let detune = 1.0 + 0.02 * (((i * 7 + 3) as f64).sin());
        let mut freq_hz = f_base * ratio * detune;
        // Fold down by octaves if above 11.5 kHz to keep aliquot shimmer inside audible brilliance
        while freq_hz > 11_500.0 {
            freq_hz *= 0.5;
        }
        let pan = 0.35 + 0.55 * frac; // treble-side localization
        let g = 1.0 / (NUM_DUPLEX_MODES as f64).sqrt();
        specs.push(ModalSpec::new(freq_hz, 5.0, g * (1.0 - pan), g * pan));
    }
    ModalBank::new(sample_rate, &specs)
}

#[derive(Clone, Copy, Debug, Default)]
struct PendingThump {
    samples_left: u32,
    amp: f64,
    tap_idx: usize,
    active: bool,
}

/// Physical keybed thump (lagged by key-bottom time) and damper felt hush noise generator.
#[derive(Clone, Debug)]
struct ActionMechanics {
    sample_rate: f64,
    thumps: [PendingThump; MAX_THUMP_EVENTS],
    thump_lp: Biquad,
    thump_hp: Biquad,
    hush_bp: Biquad,
    hush_env: f64,
    hush_decay: f64,
    noise: NoiseGen,
    last_pedal: f64,
}

impl ActionMechanics {
    fn new(sample_rate: f64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        Self {
            sample_rate: fs,
            thumps: [PendingThump::default(); MAX_THUMP_EVENTS],
            thump_lp: Biquad::lowpass_butterworth(fs, 200.0),
            thump_hp: Biquad::highpass_butterworth(fs, 60.0),
            hush_bp: Biquad::bandpass_peak0(fs, 850.0, 0.9),
            hush_env: 0.0,
            hush_decay: (-1.0 / (0.028 * fs)).exp(),
            noise: NoiseGen::new(0x5069_616e_6f41_6374),
            last_pedal: 0.0,
        }
    }

    /// Schedule a physical keybed bottom-out thump delayed by `clamp(0.0065 / v_h, 0.001, 0.012)` s.
    #[inline]
    fn trigger_keybed(&mut self, hammer_speed_mps: f64, tap_idx: usize) {
        let vh = hammer_speed_mps.max(0.05);
        let lag_s = (0.0065 / vh).clamp(0.001, 0.012);
        let samples_left = (lag_s * self.sample_rate).round().max(1.0) as u32;
        let amp = vh.powf(0.5) * 133.0;

        // Place in first idle slot, or overwrite the oldest (smallest remaining delay) slot.
        let mut slot = 0usize;
        let mut min_rem = u32::MAX;
        for (i, ev) in self.thumps.iter().enumerate() {
            if !ev.active {
                slot = i;
                break;
            }
            if ev.samples_left < min_rem {
                min_rem = ev.samples_left;
                slot = i;
            }
        }
        self.thumps[slot] = PendingThump {
            samples_left,
            amp,
            tap_idx: tap_idx.min(NUM_BRIDGE_TAPS - 1),
            active: true,
        };
    }

    /// Trigger a subtle damper-lift or damper-drop felt hush proportional to pedal/damper motion.
    #[inline]
    fn trigger_damper_hush(&mut self, intensity: f64) {
        let add = intensity.clamp(0.0, 1.0) * 0.0045;
        self.hush_env = (self.hush_env + add).min(0.012);
    }

    /// Track continuous sustain pedal motion for damper-lift/drop felt hush.
    #[inline]
    fn update_pedal(&mut self, pedal: f64, ringing_rms: f64) {
        let delta = (pedal - self.last_pedal).abs();
        self.last_pedal = pedal;
        if delta > 0.01 {
            self.trigger_damper_hush(delta * (0.25 + 1.5 * ringing_rms.min(1.0)));
        }
    }

    /// Advance one audio sample and accumulate subtle mechanical action impulses into the bridge taps.
    #[inline]
    fn process_into_taps(&mut self, taps: &mut [f64; NUM_BRIDGE_TAPS]) {
        let mut raw_thump = 0.0;
        let mut thump_tap = 3usize;
        for ev in &mut self.thumps {
            if !ev.active {
                continue;
            }
            if ev.samples_left <= 1 {
                raw_thump += ev.amp;
                thump_tap = ev.tap_idx;
                ev.active = false;
            } else {
                ev.samples_left -= 1;
            }
        }
        let shaped_thump = self.thump_hp.process(self.thump_lp.process(raw_thump));
        if shaped_thump != 0.0 {
            taps[thump_tap] += shaped_thump;
            let neighbor = if thump_tap + 1 < NUM_BRIDGE_TAPS {
                thump_tap + 1
            } else {
                thump_tap - 1
            };
            taps[neighbor] += 0.35 * shaped_thump;
        }

        if self.hush_env > 1e-12 {
            let n = self.noise.next_f64();
            let hush = self.hush_bp.process(n) * self.hush_env;
            self.hush_env *= self.hush_decay;
            if self.hush_env < 1e-12 {
                self.hush_env = 0.0;
            }
            // Spread damper felt hush across the damped registers (taps 0..6)
            let share = hush * (1.0 / 6.0);
            for tap in taps.iter_mut().take(6) {
                *tap += share;
            }
        }
    }

    fn clear(&mut self) {
        for ev in &mut self.thumps {
            ev.active = false;
        }
        self.thump_lp.clear();
        self.thump_hp.clear();
        self.hush_bp.clear();
        self.hush_env = 0.0;
        self.last_pedal = 0.0;
    }

    fn flush_denormals(&mut self) {
        self.thump_lp.flush_denormals();
        self.thump_hp.flush_denormals();
        self.hush_bp.flush_denormals();
        self.hush_env = flush_denormal(self.hush_env);
    }
}

/// Full-band passive concert-grand soundboard, duplex bank, action noise, physical stereo mic
/// projection, and stereo Room FDN stage.
#[derive(Clone, Debug)]
pub struct SoundboardStage {
    body: BodyResonator,
    /// Skudrzyk mean driving-point plate radiation path (band-limited 82..550 Hz below modal
    /// overlap + smooth spruce coincidence radiation above 1 kHz) so single harmonics never hit
    /// prime-delay Rayleigh comb nulls across sample rates.
    continuum_xover_l: LinkwitzRiley2,
    continuum_xover_r: LinkwitzRiley2,
    coinc_lp_l: OnePoleLp,
    coinc_lp_r: OnePoleLp,
    continuum_hp_l: Biquad,
    continuum_hp_r: Biquad,
    duplex: ModalBank,
    action: ActionMechanics,
    mic_array: StereoMicArray,
    room: RoomFdn,
    room_send_hp_l: OnePoleHp,
    room_send_hp_r: OnePoleHp,
    room_mix: f64,
    dc_l: DcBlocker,
    dc_r: DcBlocker,
    out_scale: f64,
    tick: u32,
    perspective: PerspectivePan,
}

/// Energy-weighted register tracker that pans the stereo mid signal from bass (left) to
/// treble (right) while keeping a strongly correlated mono core.
#[derive(Clone, Debug)]
struct PerspectivePan {
    num: f64,
    den: f64,
    pos: f64,
    alpha: f64,
    mirror: bool,
}

/// Half-range of the pan angle in radians (`pi/4` is centre).
const PAN_RANGE: f64 = 0.30;

/// Fraction of the stereo difference (diffuse side) signal that is kept.
const PAN_SIDE_KEEP: f64 = 0.40;

impl PerspectivePan {
    fn new(sample_rate: f64, mirror: bool) -> Self {
        Self {
            num: 0.0,
            den: 0.0,
            pos: 0.5,
            alpha: one_pole_coeff(1.0 / sample_rate, 0.015),
            mirror,
        }
    }

    #[inline]
    fn process(&mut self, taps: &[f64; NUM_BRIDGE_TAPS], l: f64, r: f64) -> (f64, f64) {
        let mut num = 0.0;
        let mut den = 0.0;
        for (t, &f) in taps.iter().enumerate() {
            let e = f * f;
            num += e * (t as f64);
            den += e;
        }
        self.num += self.alpha * (num - self.num);
        self.den += self.alpha * (den - self.den);
        if self.den > 1e-24 {
            self.pos = self.num / (self.den * ((NUM_BRIDGE_TAPS - 1) as f64));
        }
        let mut x = 2.0 * self.pos.clamp(0.0, 1.0) - 1.0;
        if self.mirror {
            x = -x;
        }
        let theta = 0.25 * PI + PAN_RANGE * x;
        let (sin_t, cos_t) = theta.sin_cos();
        let mid = 0.5 * (l + r);
        let side = PAN_SIDE_KEEP * 0.5 * (l - r);
        (SQRT_2 * cos_t * mid + side, SQRT_2 * sin_t * mid - side)
    }

    fn clear(&mut self) {
        self.num = 0.0;
        self.den = 0.0;
        self.pos = 0.5;
    }

    fn flush_denormals(&mut self) {
        self.num = flush_denormal(self.num);
        self.den = flush_denormal(self.den);
    }
}

impl SoundboardStage {
    /// Construct the complete passive spruce soundboard, duplex scale, ORTF stereo stage, and room.
    pub fn new(sample_rate: f64, config: PianoConfig, variation: u64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let (specs, tap_weights) = build_spruce_plate_modes(variation);
        let t60_scale = config.preset.board_t60_scale();

        let mut body = BodyResonator::new_16line_multitap(
            fs,
            1000.0,
            &specs,
            NUM_BRIDGE_TAPS,
            &tap_weights,
            0.055 * t60_scale,
            0.018 * t60_scale,
            3500.0,
            Some(82.0),
        );
        // Balance the 56-mode orthotropic spruce plate (< 1 kHz, internal gain ~0.14) with
        // the 16-line diffuse spruce plate FDN (>= 1 kHz, internal gain ~1.0) alongside
        // smooth Skudrzyk driving-point spruce coincidence radiation.
        body.set_band_gains(2.6, 0.085);

        let a4 = if config.a4_hz.is_finite() {
            config.a4_hz.clamp(380.0, 520.0)
        } else {
            440.0
        };
        let duplex = build_duplex_bank(fs, a4);
        let action = ActionMechanics::new(fs);

        // Two acoustic soundboard radiation zones projected onto a physical ORTF cardioid mic pair
        // placed above the open grand piano lid (ITD ~= 0.18 ms <= 0.45 ms, smooth natural ILD).
        let mirror_lr = matches!(config.perspective, StereoPerspective::Audience);
        let mic_sources = [[-0.42, 0.88, 0.48], [0.42, 0.88, 0.48]];
        let mic_array = StereoMicArray::new(fs, MicArrayPreset::Ortf, mirror_lr, &mic_sources);

        let room_rt_low = match config.preset {
            PianoPreset::ConcertGrand | PianoPreset::StudioGrand | PianoPreset::WarmSalon => {
                config.preset.room_rt60_low()
            }
        };
        let room = RoomFdn::new(
            fs,
            RoomFdnConfig {
                room_size: 1.0,
                rt60_low: room_rt_low,
                rt60_high: 0.44 * room_rt_low,
                damp_fc: 4200.0,
                mod_depth_ms: 0.12,
                er_mix: 0.22,
                wet_mix: 1.0,
            },
        );

        Self {
            body,
            continuum_xover_l: LinkwitzRiley2::new(fs, 1000.0),
            continuum_xover_r: LinkwitzRiley2::new(fs, 1000.0),
            coinc_lp_l: OnePoleLp::new(fs, 7500.0),
            coinc_lp_r: OnePoleLp::new(fs, 7500.0),
            continuum_hp_l: Biquad::highpass_butterworth(fs, 82.0),
            continuum_hp_r: Biquad::highpass_butterworth(fs, 82.0),
            duplex,
            action,
            mic_array,
            room,
            room_send_hp_l: OnePoleHp::new(fs, 75.0),
            room_send_hp_r: OnePoleHp::new(fs, 75.0),
            room_mix: config.room_mix.clamp(0.0, 1.0),
            dc_l: DcBlocker::new(fs, 14.0),
            dc_r: DcBlocker::new(fs, 14.0),
            // Convert physical Newton bridge force into studio headroom (-12..-8 dBFS single forte)
            out_scale: 0.0168 * config.master_gain.clamp(0.05, 4.0),
            tick: 0,
            perspective: PerspectivePan::new(fs, mirror_lr),
        }
    }

    /// Map a MIDI key to `(tap0, tap1, frac)` along the 8 curved bridge taps.
    #[inline]
    pub fn key_to_tap(midi: u8) -> (usize, usize, f64) {
        let u = (f64::from(midi.saturating_sub(PIANO_MIN_NOTE)) / 87.0).clamp(0.0, 1.0);
        let pos = u * ((NUM_BRIDGE_TAPS - 1) as f64);
        let tap0 = (pos.floor() as usize).min(NUM_BRIDGE_TAPS - 1);
        let tap1 = (tap0 + 1).min(NUM_BRIDGE_TAPS - 1);
        let frac = pos - (tap0 as f64);
        (tap0, tap1, frac)
    }

    /// Schedule a physical keybed bottom-out thump on note-on.
    #[inline]
    pub fn trigger_keybed(&mut self, midi: u8, hammer_speed_mps: f64) {
        let (tap0, _, _) = Self::key_to_tap(midi);
        self.action.trigger_keybed(hammer_speed_mps, tap0);
    }

    /// Notify damper action of continuous pedal motion or note release.
    #[inline]
    pub fn update_pedal_hush(&mut self, pedal: f64, ringing_rms: f64) {
        self.action.update_pedal(pedal, ringing_rms);
    }

    /// Trigger a soft felt hush when an individual damper lands on a ringing key.
    #[inline]
    pub fn trigger_key_damper_hush(&mut self, ringing_rms: f64) {
        if ringing_rms > 0.01 {
            self.action.trigger_damper_hush(0.25 * ringing_rms.min(1.0));
        }
    }

    /// Process one sample of 8 spatial bridge tap forces + treble duplex excitation through the
    /// passive spruce soundboard, duplex scale, physical ORTF stereo mic array, and Room FDN.
    #[inline]
    pub fn process(&mut self, mut bus: BridgeBus, duplex_drive: f64) -> (f64, f64) {
        // 1. Add subtle physical action mechanics (keybed thump & damper felt hush)
        let mut action = [0.0_f64; NUM_BRIDGE_TAPS];
        self.action.process_into_taps(&mut action);
        for t in 0..NUM_BRIDGE_TAPS {
            bus.dry[t] += action[t];
            bus.body[t] += action[t];
        }

        // 2. Treble duplex / aliquot resonance shimmer (weakly driven by treble bridge force)
        let (dup_l, dup_r) = self.duplex.process_mono(duplex_drive * 0.11);
        for taps in [&mut bus.dry, &mut bus.body] {
            taps[6] += 0.5 * dup_l;
            taps[7] += 0.5 * dup_r;
        }

        // 3. Full-band passive spruce soundboard (56 orthotropic modes + 16-line spruce FDN + 82 Hz dipole HPF)
        let (board_l, board_r) = self.body.process_taps(&bus.body);

        // 4. Skudrzyk mean driving-point plate radiation (gentle low-band modal-valley fill
        //    + smooth spruce coincidence radiation above 1 kHz alongside the diffuse 16-line FDN).
        let mut bass_left_sum = 0.0;
        let mut treble_right_sum = 0.0;
        for (t, &f) in bus.dry.iter().enumerate() {
            let u = (t as f64) / ((NUM_BRIDGE_TAPS - 1) as f64);
            bass_left_sum += (1.0 - 0.72 * u) * f;
            treble_right_sum += (0.28 + 0.72 * u) * f;
        }
        let (lo_l, hi_l) = self.continuum_xover_l.split(bass_left_sum);
        let (lo_r, hi_r) = self.continuum_xover_r.split(treble_right_sum);
        let cont_l = self
            .continuum_hp_l
            .process(0.08 * lo_l + 0.54 * self.coinc_lp_l.process(hi_l));
        let cont_r = self
            .continuum_hp_r
            .process(0.08 * lo_r + 0.54 * self.coinc_lp_r.process(hi_r));

        let zone_l = board_l + cont_l;
        let zone_r = board_r + cont_r;

        // 5. Physical ORTF stereo microphone stage (exact acoustic ITD & cardioid ILD)
        let (mic_l, mic_r) = self.mic_array.process_sources(&[zone_l, zone_r]);

        // 5b. Register-dependent perspective: pan the mono core toward the bridge region that is
        //     currently radiating (bass left, treble right) and narrow the diffuse side signal.
        let (mic_l, mic_r) = self.perspective.process(&bus.dry, mic_l, mic_r);

        // 6. Scale into calibrated headroom + 75 Hz high-passed stereo Room FDN send + DC blockers
        let dry_l = mic_l * self.out_scale;
        let dry_r = mic_r * self.out_scale;
        let (room_l, room_r) = if self.room_mix > 0.0 {
            let send_l = self.room_send_hp_l.process(dry_l);
            let send_r = self.room_send_hp_r.process(dry_r);
            let (wl, wr) = self.room.process(send_l, send_r);
            // RoomFdn builds ~2.5x steady-state gain on sustained notes; scale return to match
            // physical close-miked ORTF direct-to-reverberant concert-hall balance (~-17 dB).
            let wet_g = 0.26 * self.room_mix;
            let dry_g = 1.0 - 0.26 * self.room_mix;
            (dry_g * dry_l + wet_g * wl, dry_g * dry_r + wet_g * wr)
        } else {
            (dry_l, dry_r)
        };
        let out_l = sanitize(self.dc_l.process(room_l));
        let out_r = sanitize(self.dc_r.process(room_r));

        self.tick = self.tick.wrapping_add(1);
        if self.tick & 63 == 0 {
            self.continuum_xover_l.flush_denormals();
            self.continuum_xover_r.flush_denormals();
            self.coinc_lp_l.flush_denormals();
            self.coinc_lp_r.flush_denormals();
            self.continuum_hp_l.flush_denormals();
            self.continuum_hp_r.flush_denormals();
            self.duplex.flush_denormals();
            self.perspective.flush_denormals();
            self.action.flush_denormals();
            self.room_send_hp_l.flush_denormals();
            self.room_send_hp_r.flush_denormals();
            self.dc_l.flush_denormals();
            self.dc_r.flush_denormals();
        }

        (out_l, out_r)
    }

    /// Update room FDN wet mix `[0.0, 1.0]`.
    #[inline]
    pub fn set_room_mix(&mut self, mix: f64) {
        self.room_mix = mix.clamp(0.0, 1.0);
    }

    /// Approximate stored body energy for `is_active()` wake/sleep reporting.
    pub fn body_energy(&self) -> f64 {
        self.body.energy() + self.duplex.energy()
    }

    /// Clear all soundboard, duplex, mic, action, and room states.
    pub fn clear(&mut self) {
        self.body.clear();
        self.continuum_xover_l.clear();
        self.continuum_xover_r.clear();
        self.coinc_lp_l.clear();
        self.coinc_lp_r.clear();
        self.continuum_hp_l.clear();
        self.continuum_hp_r.clear();
        self.duplex.clear();
        self.perspective.clear();
        self.action.clear();
        self.mic_array.clear();
        self.room.clear();
        self.room_send_hp_l.clear();
        self.room_send_hp_r.clear();
        self.dc_l.clear();
        self.dc_r.clear();
        self.tick = 0;
    }
}
