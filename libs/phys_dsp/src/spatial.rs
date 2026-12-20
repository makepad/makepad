//! Physical stereo microphone stage projection (ORTF / spaced A-B with true acoustic fractional
//! ITD and cardioid ILD) and stereo-preserving 16-line modulated Room FDN with independent stereo
//! early reflections and 4 stereo input diffusers.

use std::f64::consts::{PI, TAU};

use crate::body::{apply_orthogonal_matrix, FeedbackMatrix};
use crate::delay::{FracDelay, ThiranOrder};
use crate::filter::PassiveShelf1;
use crate::{clamp_sample_rate, flush_denormal, next_prime_at_least, sanitize};

/// Speed of sound in dry air at 20 C (m/s).
pub const SPEED_OF_SOUND: f64 = 343.0;

/// Physical stereo microphone array geometry.
#[derive(Clone, Copy, Debug)]
pub enum MicArrayPreset {
    /// Standard ORTF pair: `0.17 m` spacing, cardioid capsules (`alpha = 0.5`) angled outward
    /// `+/- 55 deg` around `+y`.
    Ortf,
    /// Spaced A-B pair (e.g., `0.45 m` above a piano soundboard) pointing forward along `+y`.
    SpacedAb {
        /// Capsule spacing in meters along the `x` axis.
        spacing_m: f64,
        /// Polar pattern coefficient (`0.0` omni, `0.5` cardioid, `1.0` figure-8).
        cardioid: f64,
    },
    /// Explicit 3D capsule positions, unit aim vectors, and polar pattern coefficient.
    Custom {
        pos_l: [f64; 3],
        aim_l: [f64; 3],
        pos_r: [f64; 3],
        aim_r: [f64; 3],
        cardioid: f64,
    },
}

impl MicArrayPreset {
    fn resolve(self, mirror_lr: bool) -> ([f64; 3], [f64; 3], [f64; 3], [f64; 3], f64) {
        let (mut pl, mut al, mut pr, mut ar, card) = match self {
            Self::Ortf => {
                let ang = 55.0_f64.to_radians();
                (
                    [-0.085, 0.0, 0.0],
                    [-ang.sin(), ang.cos(), 0.0],
                    [0.085, 0.0, 0.0],
                    [ang.sin(), ang.cos(), 0.0],
                    0.5,
                )
            }
            Self::SpacedAb {
                spacing_m,
                cardioid,
            } => {
                let half = 0.5 * spacing_m.clamp(0.05, 4.0);
                (
                    [-half, 0.0, 0.0],
                    [0.0, 1.0, 0.0],
                    [half, 0.0, 0.0],
                    [0.0, 1.0, 0.0],
                    cardioid.clamp(0.0, 1.0),
                )
            }
            Self::Custom {
                pos_l,
                aim_l,
                pos_r,
                aim_r,
                cardioid,
            } => (
                pos_l,
                normalize3(aim_l),
                pos_r,
                normalize3(aim_r),
                cardioid.clamp(0.0, 1.0),
            ),
        };
        if mirror_lr {
            std::mem::swap(&mut pl, &mut pr);
            std::mem::swap(&mut al, &mut ar);
        }
        (pl, al, pr, ar, card)
    }
}

#[inline]
fn normalize3(v: [f64; 3]) -> [f64; 3] {
    let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if n > 1e-12 {
        [v[0] / n, v[1] / n, v[2] / n]
    } else {
        [0.0, 1.0, 0.0]
    }
}

#[inline]
fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn norm3(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

#[inline]
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Projects a single mono acoustic source at 3D coordinates `(x, y, z)` meters onto a virtual
/// stereo microphone pair via exact propagation-delay fractional ITD and cardioid polar ILD.
#[derive(Clone, Debug)]
pub struct StereoMicSource {
    sample_rate: f64,
    pos_l: [f64; 3],
    aim_l: [f64; 3],
    pos_r: [f64; 3],
    aim_r: [f64; 3],
    cardioid: f64,
    delay_l: FracDelay,
    delay_r: FracDelay,
    d_samples_l: f64,
    d_samples_r: f64,
    gain_l: f64,
    gain_r: f64,
    ref_dist: f64,
}

impl StereoMicSource {
    /// Construct a projector for a source up to `max_span_m` path difference from the mic array.
    pub fn new(
        sample_rate: f64,
        preset: MicArrayPreset,
        mirror_lr: bool,
        source_pos: [f64; 3],
        max_span_m: f64,
    ) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let (pos_l, aim_l, pos_r, aim_r, cardioid) = preset.resolve(mirror_lr);
        let max_delay = ((max_span_m.max(1.0) / SPEED_OF_SOUND) * fs).ceil() as usize + 8;
        let mut s = Self {
            sample_rate: fs,
            pos_l,
            aim_l,
            pos_r,
            aim_r,
            cardioid,
            delay_l: FracDelay::new(max_delay, ThiranOrder::Order3),
            delay_r: FracDelay::new(max_delay, ThiranOrder::Order3),
            d_samples_l: 1.0,
            d_samples_r: 1.0,
            gain_l: 1.0,
            gain_r: 1.0,
            ref_dist: 1.0,
        };
        let dl = norm3(sub3(source_pos, pos_l));
        let dr = norm3(sub3(source_pos, pos_r));
        s.ref_dist = dl.min(dr).max(0.05);
        s.set_position(source_pos, s.ref_dist);
        s
    }

    /// Update the source position relative to a reference propagation distance `ref_dist_m`
    /// (subtracting common latency while preserving exact acoustic ITD).
    pub fn set_position(&mut self, source_pos: [f64; 3], ref_dist_m: f64) {
        let vl = sub3(source_pos, self.pos_l);
        let vr = sub3(source_pos, self.pos_r);
        let rl = norm3(vl).max(0.05);
        let rr = norm3(vr).max(0.05);
        let ref_d = ref_dist_m.max(0.05).min(rl.min(rr));
        self.ref_dist = ref_d;

        // Add 1.0 sample baseline so 4-point Lagrange operates in its optimal d in [1, 2) window.
        let max_d = (self.delay_l.max_delay().saturating_sub(4)) as f64;
        self.d_samples_l = (1.0 + ((rl - ref_d) / SPEED_OF_SOUND) * self.sample_rate).clamp(1.0, max_d);
        self.d_samples_r = (1.0 + ((rr - ref_d) / SPEED_OF_SOUND) * self.sample_rate).clamp(1.0, max_d);

        let cos_l = dot3(vl, self.aim_l) / rl;
        let cos_r = dot3(vr, self.aim_r) / rr;
        let pat_l = ((1.0 - self.cardioid) + self.cardioid * cos_l).clamp(0.05, 1.0);
        let pat_r = ((1.0 - self.cardioid) + self.cardioid * cos_r).clamp(0.05, 1.0);
        self.gain_l = pat_l * (ref_d / rl);
        self.gain_r = pat_r * (ref_d / rr);
    }

    /// Interaural time difference `tau_R - tau_L` in seconds (positive means source is left of
    /// center so it arrives earlier at the left mic).
    #[inline]
    pub fn itd_seconds(&self) -> f64 {
        (self.d_samples_r - self.d_samples_l) / self.sample_rate
    }

    /// Computed cardioid + distance-attenuated channel gains `(gain_l, gain_r)`.
    #[inline]
    pub fn channel_gains(&self) -> (f64, f64) {
        (self.gain_l, self.gain_r)
    }

    /// Project one mono sample to stereo `(left, right)` using fractional-delay ITD and cardioid
    /// ILD. Zero heap allocations.
    #[inline]
    pub fn process(&mut self, mono: f64) -> (f64, f64) {
        let l = self.gain_l * self.delay_l.process_lagrange(mono, self.d_samples_l);
        let r = self.gain_r * self.delay_r.process_lagrange(mono, self.d_samples_r);
        (l, r)
    }

    /// Reset delay buffers.
    pub fn clear(&mut self) {
        self.delay_l.clear();
        self.delay_r.clear();
    }
}

/// Multi-source physical stereo microphone array sharing a common acoustic arrival reference
/// distance across all sources.
#[derive(Clone, Debug)]
pub struct StereoMicArray {
    sources: Vec<StereoMicSource>,
}

impl StereoMicArray {
    /// Pre-allocate a microphone array for `source_positions` (in meters).
    pub fn new(
        sample_rate: f64,
        preset: MicArrayPreset,
        mirror_lr: bool,
        source_positions: &[[f64; 3]],
    ) -> Self {
        let (pos_l, _, pos_r, _, _) = preset.resolve(mirror_lr);
        let mut min_dist = f64::INFINITY;
        let mut max_dist = 0.0_f64;
        for &p in source_positions {
            let dl = norm3(sub3(p, pos_l));
            let dr = norm3(sub3(p, pos_r));
            min_dist = min_dist.min(dl.min(dr));
            max_dist = max_dist.max(dl.max(dr));
        }
        if !min_dist.is_finite() {
            min_dist = 1.0;
        }
        let span = (max_dist - min_dist).max(1.0) + 0.5;
        let sources = source_positions
            .iter()
            .map(|&p| {
                let mut src = StereoMicSource::new(sample_rate, preset, mirror_lr, p, span);
                src.set_position(p, min_dist);
                src
            })
            .collect();
        Self { sources }
    }

    /// Number of configured spatial sources.
    #[inline]
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// Returns `true` if no sources were configured.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// Access an individual source projector.
    #[inline]
    pub fn source(&self, idx: usize) -> Option<&StereoMicSource> {
        self.sources.get(idx)
    }

    /// Mix `inputs` (one sample per spatial source) into physical stereo `(left, right)`.
    #[inline]
    pub fn process_sources(&mut self, inputs: &[f64]) -> (f64, f64) {
        let n = inputs.len().min(self.sources.len());
        let mut out_l = 0.0;
        let mut out_r = 0.0;
        for i in 0..n {
            let (l, r) = self.sources[i].process(inputs[i]);
            out_l += l;
            out_r += r;
        }
        (out_l, out_r)
    }

    /// Reset all source delay lines.
    pub fn clear(&mut self) {
        for s in &mut self.sources {
            s.clear();
        }
    }
}

/// Strictly passive Schroeder delay allpass diffuser `H(z) = (-g + z^-D) / (1 - g*z^-D)`.
#[derive(Clone, Debug)]
struct DiffuserAllpass {
    buf: Vec<f64>,
    mask: usize,
    write_pos: usize,
    delay: usize,
    gain: f64,
}

impl DiffuserAllpass {
    fn new(delay_samples: usize, gain: f64) -> Self {
        let delay = delay_samples.max(2);
        let cap = (delay + 2).next_power_of_two().max(8);
        Self {
            buf: vec![0.0; cap],
            mask: cap - 1,
            write_pos: 0,
            delay,
            gain: gain.clamp(-0.85, 0.85),
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let delayed = self.buf[self.write_pos.wrapping_sub(self.delay) & self.mask];
        let v = x + self.gain * delayed;
        self.buf[self.write_pos] = v;
        self.write_pos = (self.write_pos + 1) & self.mask;
        delayed - self.gain * v
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.write_pos = 0;
    }

    fn flush_denormals(&mut self) {
        for x in &mut self.buf {
            *x = flush_denormal(*x);
        }
    }
}

/// Independent single-channel multi-tap early reflections delay line.
#[derive(Clone, Debug)]
struct EarlyReflectionsChannel {
    buf: Vec<f64>,
    mask: usize,
    write_pos: usize,
    taps: [usize; 6],
    gains: [f64; 6],
}

impl EarlyReflectionsChannel {
    fn new(sample_rate: f64, tap_ms: [f64; 6], gains: [f64; 6]) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let mut taps = [0usize; 6];
        let mut max_tap = 8usize;
        for i in 0..6 {
            let d = ((tap_ms[i].max(0.5) * 1e-3 * fs).round() as usize).max(4);
            let p = next_prime_at_least(d);
            taps[i] = p;
            max_tap = max_tap.max(p);
        }
        let cap = (max_tap + 4).next_power_of_two().max(16);
        Self {
            buf: vec![0.0; cap],
            mask: cap - 1,
            write_pos: 0,
            taps,
            gains,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        self.buf[self.write_pos] = x;
        let wp = self.write_pos;
        self.write_pos = (self.write_pos + 1) & self.mask;
        let mut acc = 0.0;
        for i in 0..6 {
            acc += self.gains[i] * self.buf[wp.wrapping_sub(self.taps[i]) & self.mask];
        }
        acc
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.write_pos = 0;
    }

    fn flush_denormals(&mut self) {
        for x in &mut self.buf {
            *x = flush_denormal(*x);
        }
    }
}

/// Configuration for the stereo-preserving 16-line modulated `RoomFdn`.
#[derive(Clone, Copy, Debug)]
pub struct RoomFdnConfig {
    /// Room size scale factor (`0.5..2.0`, default `1.0`).
    pub room_size: f64,
    /// Low-frequency reverberation time `RT60` in seconds (default `1.6 s`).
    pub rt60_low: f64,
    /// High-frequency reverberation time `RT60` in seconds (default `0.7 s`).
    pub rt60_high: f64,
    /// Air/wall absorption shelf transition frequency in Hz (default `4200 Hz`).
    pub damp_fc: f64,
    /// Sinusoidal delay modulation depth in milliseconds (`0.0..0.8 ms`, default `0.30 ms`).
    pub mod_depth_ms: f64,
    /// Early-reflection balance inside the wet signal (`0.0..1.0`, default `0.35`).
    pub er_mix: f64,
    /// Overall wet/dry mix (`0.0..1.0`, default `0.22`).
    pub wet_mix: f64,
}

impl Default for RoomFdnConfig {
    fn default() -> Self {
        Self {
            room_size: 1.0,
            rt60_low: 1.6,
            rt60_high: 0.7,
            damp_fc: 4200.0,
            mod_depth_ms: 0.30,
            er_mix: 0.35,
            wet_mix: 0.22,
        }
    }
}

/// Quadrature sinusoidal oscillator (zero trig calls per sample) for delay line modulation.
#[derive(Clone, Copy, Debug)]
struct QuadLfo {
    cos_p: f64,
    sin_p: f64,
    step_c: f64,
    step_s: f64,
}

impl QuadLfo {
    fn new(sample_rate: f64, rate_hz: f64, phase_rad: f64) -> Self {
        let w = TAU * rate_hz / clamp_sample_rate(sample_rate);
        Self {
            cos_p: phase_rad.cos(),
            sin_p: phase_rad.sin(),
            step_c: w.cos(),
            step_s: w.sin(),
        }
    }

    #[inline]
    fn next(&mut self) -> f64 {
        let nc = self.cos_p * self.step_c - self.sin_p * self.step_s;
        let ns = self.sin_p * self.step_c + self.cos_p * self.step_s;
        self.cos_p = nc;
        self.sin_p = ns;
        ns
    }

    #[inline]
    fn renorm(&mut self) {
        let inv = 1.0 / self.cos_p.hypot(self.sin_p).max(1e-12);
        self.cos_p *= inv;
        self.sin_p *= inv;
    }
}

/// Strictly passive, stereo-preserving 16-line modulated Hadamard Room FDN.
///
/// Features:
/// - Independent left/right stereo early reflections (never mono-summed!)
/// - 4 stereo cascaded Schroeder input diffuser allpasses (4 L + 4 R)
/// - 16 mutually prime modulated delay lines (`+/- 0.3 ms` at `0.2-0.6 Hz`, 4-point Lagrange FIR)
/// - Exact orthogonal Fast-Hadamard feedback matrix (`H_16 / 4`)
/// - Per-line passive wall/air absorptive RT60 shelves guaranteed `<= 0.99` at `0.35*fs`
#[derive(Clone, Debug)]
pub struct RoomFdn {
    er_l: EarlyReflectionsChannel,
    er_r: EarlyReflectionsChannel,
    diff_l: [DiffuserAllpass; 4],
    diff_r: [DiffuserAllpass; 4],
    lines: [FracDelay; 16],
    base_delays: [f64; 16],
    mod_depth_samples: f64,
    lfos: [QuadLfo; 16],
    shelves: [PassiveShelf1; 16],
    er_mix: f64,
    wet_mix: f64,
    tick: u32,
}

impl RoomFdn {
    /// Construct a stereo-preserving 16-line modulated Room FDN at `sample_rate`.
    pub fn new(sample_rate: f64, config: RoomFdnConfig) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let size = config.room_size.clamp(0.4, 2.5);
        let rt_lo = config.rt60_low.clamp(0.1, 12.0);
        let rt_hi = config.rt60_high.clamp(0.05, rt_lo);
        let damp_fc = config.damp_fc.clamp(300.0, 0.45 * fs);
        let mod_depth_samples = (config.mod_depth_ms.clamp(0.0, 1.0) * 1e-3 * fs).min(64.0);

        // Independent L/R early reflection taps (distinct coprime times, never mono-summed).
        let er_l = EarlyReflectionsChannel::new(
            fs,
            [
                4.3 * size,
                8.9 * size,
                13.7 * size,
                19.1 * size,
                25.3 * size,
                31.7 * size,
            ],
            [0.42, -0.34, 0.28, -0.22, 0.17, -0.13],
        );
        let er_r = EarlyReflectionsChannel::new(
            fs,
            [
                5.1 * size,
                9.7 * size,
                15.1 * size,
                20.9 * size,
                26.9 * size,
                33.1 * size,
            ],
            [0.40, -0.33, 0.27, -0.23, 0.16, -0.14],
        );

        // 4 stereo input diffuser allpasses (4 on L, 4 on R, mutually prime delays).
        let diff_ms_l = [1.83, 3.17, 4.91, 6.83];
        let diff_ms_r = [2.11, 3.53, 5.23, 7.27];
        let diff_gains = [0.60, 0.58, 0.56, 0.54];
        let diff_l = std::array::from_fn(|i| {
            let d = next_prime_at_least(((diff_ms_l[i] * 1e-3 * fs).round() as usize).max(5));
            DiffuserAllpass::new(d, diff_gains[i])
        });
        let diff_r = std::array::from_fn(|i| {
            let d = next_prime_at_least(((diff_ms_r[i] * 1e-3 * fs).round() as usize).max(5));
            DiffuserAllpass::new(d, diff_gains[i])
        });

        // 16 mutually prime room FDN delay lines (19..67 ms scaled by room_size).
        let base_ms: [f64; 16] = [
            19.1, 21.3, 23.9, 26.7, 29.5, 32.6, 35.8, 39.1, 42.7, 46.3, 50.1, 53.9, 57.7, 61.3,
            64.7, 67.9,
        ];
        let mut prime_lens = [0usize; 16];
        let min_delay_samples = (mod_depth_samples.ceil() as usize) + 6;
        for i in 0..16 {
            let raw = ((base_ms[i] * size * 1e-3 * fs).round() as usize).max(min_delay_samples);
            let mut p = next_prime_at_least(raw);
            while prime_lens[..i].contains(&p) {
                p = next_prime_at_least(p + 2);
            }
            prime_lens[i] = p;
        }

        let base_delays = std::array::from_fn(|i| prime_lens[i] as f64);
        let lines = std::array::from_fn(|i| {
            let max_d = prime_lens[i] + (mod_depth_samples.ceil() as usize) + 8;
            FracDelay::new(max_d, ThiranOrder::Order1)
        });

        // Incommensurate slow LFO rates in [0.20, 0.60] Hz with staggered initial phases.
        let lfo_rates: [f64; 16] = [
            0.21, 0.24, 0.27, 0.30, 0.33, 0.36, 0.39, 0.41, 0.44, 0.47, 0.49, 0.52, 0.54, 0.56,
            0.58, 0.60,
        ];
        let lfos = std::array::from_fn(|i| {
            QuadLfo::new(fs, lfo_rates[i], (i as f64) * (TAU / 16.0))
        });

        // Per-line passive RT60 shelves with strict passivity margin <= 0.99 at 0.35*fs to cover
        // cubic Lagrange's < 0.002 passband ripple.
        let w_check = 0.35 * TAU;
        let shelves = std::array::from_fn(|i| {
            let delay_sec = base_delays[i] / fs;
            let mut sh = PassiveShelf1::from_t60(fs, delay_sec, rt_lo, rt_hi, damp_fc);
            let g_dc = sh.g_dc().min(0.995);
            let mut g_nyq = sh.g_nyq().min(g_dc);
            sh.set_params(fs, g_dc, g_nyq, damp_fc);
            if sh.magnitude(w_check) > 0.988 {
                g_nyq = g_nyq.min(0.980);
                sh.set_params(fs, g_dc.min(0.988), g_nyq, damp_fc);
            }
            sh
        });

        Self {
            er_l,
            er_r,
            diff_l,
            diff_r,
            lines,
            base_delays,
            mod_depth_samples,
            lfos,
            shelves,
            er_mix: config.er_mix.clamp(0.0, 1.0),
            wet_mix: config.wet_mix.clamp(0.0, 1.0),
            tick: 0,
        }
    }

    /// Update wet/dry mix ratio `[0.0, 1.0]`.
    #[inline]
    pub fn set_mix(&mut self, wet_mix: f64) {
        self.wet_mix = if wet_mix.is_finite() {
            wet_mix.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    /// Current wet/dry mix ratio.
    #[inline]
    pub fn mix(&self) -> f64 {
        self.wet_mix
    }

    /// Process one stereo frame `(in_l, in_r)` and return `(out_l, out_r)` without mono-summing.
    ///
    /// Zero heap allocations, strictly passive, NaN/Inf/subnormal safe.
    #[inline]
    pub fn process(&mut self, in_l: f64, in_r: f64) -> (f64, f64) {
        let in_l = sanitize(in_l);
        let in_r = sanitize(in_r);

        // 1. Independent stereo early reflections (85% ipsilateral + 15% contralateral cross-wall)
        let erl_raw = self.er_l.process(in_l);
        let err_raw = self.er_r.process(in_r);
        let er_out_l = 0.85 * erl_raw + 0.15 * err_raw;
        let er_out_r = 0.85 * err_raw + 0.15 * erl_raw;

        // 2. 4 stereo input diffuser allpasses (independent L and R chains)
        let mut dl = in_l;
        let mut dr = in_r;
        for i in 0..4 {
            dl = self.diff_l[i].process(dl);
            dr = self.diff_r[i].process(dr);
        }

        // 3. Read modulated delay lines & apply per-line passive RT60 shelves
        let mut damped = [0.0; 16];
        let mut late_even = 0.0;
        let mut late_odd = 0.0;
        for i in 0..16 {
            let mod_off = self.mod_depth_samples * self.lfos[i].next();
            let d = (self.base_delays[i] + mod_off).max(2.0);
            let delayed = self.lines[i].read_lagrange_before_push(d);
            let s = self.shelves[i].process(delayed);
            damped[i] = s;
            let sign = if (i / 2) % 2 == 0 { 1.0 } else { -1.0 };
            if (i & 1) == 0 {
                late_even += sign * s;
            } else {
                late_odd += sign * s;
            }
        }

        // Stereo-preserving late readout (1/sqrt(8) normalized; strong ipsilateral separation)
        let norm_late = 1.0 / 8.0_f64.sqrt();
        let late_l = norm_late * (0.88 * late_even + 0.12 * late_odd);
        let late_r = norm_late * (0.88 * late_odd + 0.12 * late_even);

        // 4. Orthogonal Fast-Hadamard feedback mixing + stereo-preserving injection
        apply_orthogonal_matrix(FeedbackMatrix::Hadamard, &mut damped);
        let inj_scale = 1.0 / 8.0_f64.sqrt();
        for (i, &fb) in damped.iter().enumerate() {
            let sign = if (i / 2) % 2 == 0 { 1.0 } else { -1.0 };
            let drive = if (i & 1) == 0 { dl } else { dr };
            self.lines[i].push(fb + sign * inj_scale * drive);
        }

        self.tick = self.tick.wrapping_add(1);
        if self.tick & 63 == 0 {
            for s in &mut self.shelves {
                s.flush_denormals();
            }
            if self.tick & 1023 == 0 {
                for lfo in &mut self.lfos {
                    lfo.renorm();
                }
            }
        }

        let wet_l = self.er_mix * er_out_l + (1.0 - 0.5 * self.er_mix) * late_l;
        let wet_r = self.er_mix * er_out_r + (1.0 - 0.5 * self.er_mix) * late_r;
        let dry = 1.0 - self.wet_mix;
        let out_l = sanitize(dry * in_l + self.wet_mix * wet_l);
        let out_r = sanitize(dry * in_r + self.wet_mix * wet_r);
        (out_l, out_r)
    }

    /// Reset all early reflections, diffusers, and FDN lines to zero.
    pub fn clear(&mut self) {
        self.er_l.clear();
        self.er_r.clear();
        for i in 0..4 {
            self.diff_l[i].clear();
            self.diff_r[i].clear();
        }
        for i in 0..16 {
            self.lines[i].clear();
            self.shelves[i].clear();
        }
        self.tick = 0;
    }

    /// Flush all subnormal states to zero.
    pub fn flush_denormals(&mut self) {
        self.er_l.flush_denormals();
        self.er_r.flush_denormals();
        for i in 0..4 {
            self.diff_l[i].flush_denormals();
            self.diff_r[i].flush_denormals();
        }
        for i in 0..16 {
            self.shelves[i].flush_denormals();
        }
    }
}

/// Helper to keep PI import cleanly used for stereo angle math if needed.
#[inline]
pub fn deg_to_rad(deg: f64) -> f64 {
    deg * (PI / 180.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ortf_mic_projector_produces_physical_itd_and_cardioid_ild() {
        let fs = 48_000.0;
        // Source 1.0 m to the left, 1.5 m in front of an ORTF pair
        let src = StereoMicSource::new(fs, MicArrayPreset::Ortf, false, [-1.0, 1.5, 0.0], 2.0);
        // Should arrive earlier at left mic (positive ITD = tau_R - tau_L > 0) and louder in L!
        let itd = src.itd_seconds();
        let (gl, gr) = src.channel_gains();
        assert!(
            itd > 1.5e-4 && itd < 5.0e-4,
            "unexpected ORTF ITD: {:.6} s",
            itd
        );
        assert!(
            gl > gr * 1.3,
            "expected left cardioid ILD boost: gl={:.3}, gr={:.3}",
            gl,
            gr
        );

        // Center source should have zero ITD and equal gains
        let center = StereoMicSource::new(fs, MicArrayPreset::Ortf, false, [0.0, 1.5, 0.0], 2.0);
        assert!(center.itd_seconds().abs() < 1e-12);
        let (cl, cr) = center.channel_gains();
        assert!((cl - cr).abs() < 1e-12);
    }

    #[test]
    fn room_fdn_is_strictly_passive_and_preserves_stereo_separation() {
        let fs = 48_000.0;
        let cfg = RoomFdnConfig {
            room_size: 1.0,
            rt60_low: 0.6,
            rt60_high: 0.25,
            damp_fc: 3500.0,
            mod_depth_ms: 0.30,
            er_mix: 0.40,
            wet_mix: 1.0, // 100% wet to inspect early + late tail directly
        };
        let mut room = RoomFdn::new(fs, cfg);

        // Drive hard-left impulse (L=1, R=0), verify stereo separation in early/initial 40 ms
        // AND strictly monotonic energy decay over 1.0 s with zero NaN/Inf/subnormals!
        let mut early_l = 0.0;
        let mut early_r = 0.0;
        let mut win_rms = [0.0_f64; 5];
        let win_len = 9600usize; // 200 ms per window = 1.0 s total

        for w in 0..5 {
            let mut sum_sq = 0.0;
            for i in 0..win_len {
                let sample_idx = w * win_len + i;
                let (in_l, in_r) = if sample_idx == 0 {
                    (1.0, 0.0)
                } else {
                    (0.0, 0.0)
                };
                let (l, r) = room.process(in_l, in_r);
                assert!(l.is_finite() && r.is_finite());
                assert!(!l.is_subnormal() && !r.is_subnormal());
                if sample_idx < 1920 {
                    early_l += l * l;
                    early_r += r * r;
                }
                sum_sq += 0.5 * (l * l + r * r);
            }
            win_rms[w] = (sum_sq / win_len as f64).sqrt();
        }

        // Stereo separation preserved: hard-left impulse produces much more left early energy!
        assert!(
            early_l > early_r * 3.0,
            "RoomFdn collapsed stereo localization: early_l={} early_r={}",
            early_l,
            early_r
        );

        // Monotonic energy decay after impulse
        assert!(win_rms[0] > 1e-4);
        for w in 1..5 {
            assert!(
                win_rms[w] < win_rms[w - 1],
                "RoomFdn energy did not decay monotonically: {:?}",
                win_rms
            );
        }
        assert!(
            win_rms[4] < win_rms[0] * 0.01,
            "RoomFdn tail did not decay by >= 40 dB over 1s: {:?}",
            win_rms
        );
    }
}
