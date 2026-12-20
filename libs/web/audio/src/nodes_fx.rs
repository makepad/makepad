//! Effects, routing, and analysis audio nodes:
//! - `GainNode` (`GainNodeState`)
//! - `DynamicsCompressorNode` (`DynamicsCompressorState`)
//! - `WaveShaperNode` (`WaveShaperState`, `OverSampleType` with 31-tap half-band FIR 2x/4x)
//! - `ChannelSplitterNode` (`ChannelSplitterState`)
//! - `ChannelMergerNode` (`ChannelMergerState`)
//! - `AnalyserNode` (`AnalyserNodeState` audio-thread tap + `AnalyserState` JS-thread FFT)

use crate::detmath::DetMath;
use crate::buffer::{sanitize_sample, AudioBus};
use crate::fft::{apply_blackman_window, FftPlan};
use crate::param::{AudioParamState, AutomationRate, CurveSink};
use crate::spsc::AudioSampleRing;
use crate::{AudioError, MAX_CHANNELS, RENDER_QUANTUM_FRAMES};
use std::f64::consts::PI;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

/// W3C `GainNode` DSP state.
#[derive(Clone, Debug)]
pub struct GainNodeState {
    pub gain: AudioParamState,
}

impl GainNodeState {
    pub fn new(max_events: usize) -> Self {
        Self {
            gain: AudioParamState::full_range(1.0, max_events),
        }
    }

    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        input: &AudioBus,
        gain_mod: Option<&[f32]>,
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) {
        let n = out.frames();
        let mut g_buf = [1.0f32; RENDER_QUANTUM_FRAMES];
        let is_const = self
            .gain
            .compute_quantum(start_frame, sample_rate, gain_mod, &mut g_buf[..n], retire_curve);
        let ch = input.channels().min(out.max_channels());
        out.set_active_channels(ch);

        if is_const {
            let g = g_buf[0];
            if g == 0.0 {
                out.silence(ch);
                return;
            }
            for c in 0..ch {
                let src = input.channel(c);
                let dst = out.channel_mut(c);
                for i in 0..dst.len() {
                    dst[i] = src[i] * g;
                }
            }
        } else {
            for c in 0..ch {
                let src = input.channel(c);
                let dst = out.channel_mut(c);
                for i in 0..dst.len() {
                    dst[i] = src[i] * g_buf[i];
                }
            }
        }
    }
}

/// W3C `DynamicsCompressorNode` DSP state.
#[derive(Clone, Debug)]
pub struct DynamicsCompressorState {
    pub threshold: AudioParamState,
    pub knee: AudioParamState,
    pub ratio: AudioParamState,
    pub attack: AudioParamState,
    pub release: AudioParamState,
    reduction_bits: Arc<AtomicU32>,
    delay_l: Box<[f32]>,
    delay_r: Box<[f32]>,
    delay_pos: usize,
    envelope: CompressorEnvelope,
    stereo_tail: usize,
    curve: Option<([f32; 3], CompressionCurve)>,
}

/// The static compression curve of a `DynamicsCompressorNode`: input level to output level.
///
/// Below `threshold` the signal passes unchanged. From there up to `threshold + knee` the
/// output follows `lt + (1 - exp(-k (x - lt))) / k` in linear amplitude, with `k` chosen so the
/// curve meets, without a corner, the straight line of slope `1 / ratio` (in dB per dB) that
/// carries on above the knee.
#[derive(Clone, Copy, Debug)]
struct CompressionCurve {
    /// Threshold as linear amplitude.
    lt: f64,
    /// Top of the knee as linear amplitude.
    kt: f64,
    knee_top_db: f64,
    knee_top_out_db: f64,
    k: f64,
    slope: f64,
    /// Gain the automatic makeup restores: the curve's gain at full scale to the power -0.6.
    makeup: f64,
}

const MAKEUP_EXPONENT: f64 = 0.6;
/// Look-ahead that lets the gain settle before the signal that caused it plays.
const PRE_DELAY_SECS: f64 = 0.006;

/// The detector follows new peaks immediately. The gain stage samples it once per
/// control interval, so zero crossings don't restart the attack on every cycle.
#[derive(Clone, Debug)]
struct CompressorEnvelope {
    detector: f64,
    gain: f64,
    target: f64,
    attack_depth_db: f64,
    step: EnvelopeStep,
    remaining: usize,
    detector_frames: f64,
    meter_db: f64,
    meter_rate: f64,
}

#[derive(Clone, Debug)]
enum EnvelopeStep {
    Attack(f64),
    Release(f64),
}

impl CompressorEnvelope {
    fn new(rate: f64) -> Self {
        Self {
            detector: 0.0,
            gain: 1.0,
            target: 1.0,
            attack_depth_db: 0.0,
            step: EnvelopeStep::Attack(0.0),
            remaining: 0,
            detector_frames: rate * 0.0025,
            meter_db: 0.0,
            meter_rate: 1.0 - (-1.0 / (rate * 0.325)).det_exp(),
        }
    }

    fn update_rate(&mut self, attack_frames: f64, release_frames: f64) {
        self.remaining = 32;
        // Evolve the envelope in angle space for a smooth approach to unity.
        self.target = self.detector.det_asin() * std::f64::consts::FRAC_2_PI;
        let gap = linear_to_db(self.gain / self.target);
        self.step = if gap < 0.0 {
            self.attack_depth_db = 0.0;
            // Cubic interpolation of release time fractions at 12, 8, 4 and 0 dB
            // below target (9%, 16%, 42% and 98%). Deeper dips recover faster.
            let x = (3.0 + gap * 0.25).max(0.0);
            let fraction = 0.09 + x * (0.07 + (x - 1.0) * (0.095 + (x - 2.0) * (0.11 / 6.0)));
            EnvelopeStep::Release(db_to_linear(5.0 / (release_frames * fraction).max(1.0)))
        } else {
            self.attack_depth_db = self.attack_depth_db.max(gap);
            // Keep the steepest attack until the next release. At one attack time
            // the remaining error is a quarter dB relative to that excursion.
            let residual = 0.25 / self.attack_depth_db.max(0.5);
            EnvelopeStep::Attack(1.0 - residual.det_powf(1.0 / attack_frames))
        };
    }

    fn advance(&mut self, attenuation_db: f64, attack_frames: f64, release_frames: f64) -> f64 {
        let attenuation = db_to_linear(attenuation_db);
        if self.remaining == 0 {
            // Prime the first interval with the actual input, so silence and
            // below-threshold signals start at unity without a spurious attack.
            if self.detector == 0.0 {
                self.detector = attenuation;
            }
            self.update_rate(attack_frames, release_frames);
        }
        if attenuation <= self.detector {
            self.detector = attenuation;
        } else {
            // Retain a finite release rate even below threshold (zero reduction).
            let rate = db_to_linear((-attenuation_db).max(2.0) / self.detector_frames) - 1.0;
            self.detector += (attenuation - self.detector) * rate.min(1.0);
        }
        self.remaining -= 1;
        self.gain = match self.step {
            EnvelopeStep::Attack(rate) => self.gain + (self.target - self.gain) * rate,
            EnvelopeStep::Release(factor) => (self.gain * factor).min(self.target),
        };
        let gain = (self.gain * std::f64::consts::FRAC_PI_2).det_sin().min(1.0);
        let db = linear_to_db(gain);
        if db < self.meter_db {
            self.meter_db = db;
        } else {
            self.meter_db += (db - self.meter_db) * self.meter_rate;
        }
        gain
    }
}

fn db_to_linear(db: f64) -> f64 {
    10.0f64.det_powf(db / 20.0)
}

fn linear_to_db(x: f64) -> f64 {
    20.0 * x.det_log10()
}

impl CompressionCurve {
    fn new(threshold_db: f64, knee_db: f64, ratio: f64) -> Self {
        let slope = 1.0 / ratio.max(1.0);
        let lt = db_to_linear(threshold_db);
        let knee_top_db = threshold_db + knee_db;
        let kt = db_to_linear(knee_top_db);
        let mut curve = Self {
            lt,
            kt,
            knee_top_db,
            knee_top_out_db: knee_top_db,
            k: 0.0,
            slope,
            makeup: 1.0,
        };
        let span = kt - lt;
        if span > 0.0 && slope < 1.0 {
            // `u = k * span` makes the slope condition `exp(-u) * kt / y(u) = slope` free of
            // units; its left side falls from 1 to 0, so bisect on a log scale.
            let out_at = |u: f64| lt + span * (1.0 - (-u).det_exp()) / u;
            let (mut lo, mut hi) = (1e-9f64, 1e9f64);
            for _ in 0..100 {
                let mid = (lo * hi).sqrt();
                if (-mid).det_exp() * kt / out_at(mid) > slope {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let u = (lo * hi).sqrt();
            curve.k = u / span;
            curve.knee_top_out_db = linear_to_db(out_at(u));
        } else if slope < 1.0 {
            curve.knee_top_out_db = knee_top_db;
        }
        let full_scale_gain = curve.output(1.0);
        curve.makeup = (1.0 / full_scale_gain).det_powf(MAKEUP_EXPONENT);
        curve
    }

    /// Output amplitude for input amplitude `x > 0`.
    fn output(&self, x: f64) -> f64 {
        if self.slope >= 1.0 || x <= self.lt {
            x
        } else if x < self.kt {
            self.lt + (1.0 - (-self.k * (x - self.lt)).det_exp()) / self.k
        } else {
            db_to_linear(self.knee_top_out_db + self.slope * (linear_to_db(x) - self.knee_top_db))
        }
    }

    /// Gain in dB (never positive) the curve applies to input amplitude `x`.
    fn gain_db(&self, x: f64) -> f64 {
        if self.slope >= 1.0 || x <= self.lt {
            0.0
        } else if x < self.kt {
            linear_to_db(self.output(x) / x).min(0.0)
        } else {
            (self.knee_top_out_db + self.slope * (linear_to_db(x) - self.knee_top_db) - linear_to_db(x))
                .min(0.0)
        }
    }
}

impl DynamicsCompressorState {
    pub fn new(sample_rate: f32, max_events: usize) -> Self {
        let p = |def: f32, min_v: f32, max_v: f32| {
            AudioParamState::new(def, min_v, max_v, AutomationRate::KRate, true, max_events)
        };
        let predelay = ((PRE_DELAY_SECS * sample_rate as f64) as usize).max(1);
        Self {
            threshold: p(-24.0, -100.0, 0.0),
            knee: p(30.0, 0.0, 40.0),
            ratio: p(12.0, 1.0, 20.0),
            attack: p(0.003, 0.0, 1.0),
            release: p(0.25, 0.0, 1.0),
            reduction_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            delay_l: vec![0.0f32; predelay].into_boxed_slice(),
            delay_r: vec![0.0f32; predelay].into_boxed_slice(),
            delay_pos: 0,
            envelope: CompressorEnvelope::new(sample_rate as f64),
            stereo_tail: 0,
            curve: None,
        }
    }

    /// Atomic handle allowing the JS thread to read `.reduction` (dB <= 0.0) synchronously.
    pub fn reduction_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.reduction_bits)
    }

    pub fn reduction_db(&self) -> f32 {
        f32::from_bits(self.reduction_bits.load(Ordering::Acquire))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        input: &AudioBus,
        mods: [Option<&[f32]>; 5],
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) {
        let mut t_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut k_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut r_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut a_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut rel_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let n = out.frames();
        self.threshold.compute_quantum(start_frame, sample_rate, mods[0], &mut t_buf[..n], retire_curve);
        self.knee.compute_quantum(start_frame, sample_rate, mods[1], &mut k_buf[..n], retire_curve);
        self.ratio.compute_quantum(start_frame, sample_rate, mods[2], &mut r_buf[..n], retire_curve);
        self.attack.compute_quantum(start_frame, sample_rate, mods[3], &mut a_buf[..n], retire_curve);
        self.release.compute_quantum(start_frame, sample_rate, mods[4], &mut rel_buf[..n], retire_curve);

        let params = [t_buf[0], k_buf[0], r_buf[0]];
        let curve = match self.curve {
            Some((key, curve)) if key == params => curve,
            _ => {
                let curve = CompressionCurve::new(params[0] as f64, params[1] as f64, params[2] as f64);
                self.curve = Some((params, curve));
                curve
            }
        };
        // The look-ahead leaves room for a short attack even at the zero setting.
        let sr = sample_rate as f64;
        let attack_frames = (a_buf[0] as f64).max(0.001) * sr;
        let release_frames = rel_buf[0] as f64 * sr;

        let dlen = self.delay_l.len();
        let in_ch = input.channels().min(2);
        let ch = if in_ch >= 2 {
            self.stereo_tail = dlen;
            2
        } else if self.stereo_tail > 0 {
            self.stereo_tail = self.stereo_tail.saturating_sub(n);
            2
        } else {
            1
        };
        out.set_active_channels(ch);

        for i in 0..out.frames() {
            let in_l = input.channel(0)[i];
            let in_r = if in_ch >= 2 {
                input.channel(1)[i]
            } else if ch >= 2 {
                0.0
            } else {
                in_l
            };
            let level = in_l.abs().max(in_r.abs()) as f64;
            let attenuation_db = if level < 0.0001 { 0.0 } else { curve.gain_db(level) };
            let gain = self.envelope.advance(attenuation_db, attack_frames, release_frames);
            let gain_lin = (gain * curve.makeup) as f32;
            let delayed_l = self.delay_l[self.delay_pos];
            let delayed_r = self.delay_r[self.delay_pos];
            self.delay_l[self.delay_pos] = in_l;
            self.delay_r[self.delay_pos] = in_r;
            self.delay_pos = (self.delay_pos + 1) % dlen;

            out.channel_mut(0)[i] = delayed_l * gain_lin;
            if ch >= 2 {
                out.channel_mut(1)[i] = delayed_r * gain_lin;
            }
        }

        let red = self.envelope.meter_db as f32;
        self.reduction_bits.store(red.to_bits(), Ordering::Release);
    }

    pub fn has_pending_tail(&self) -> bool {
        self.stereo_tail > 0
            || self.envelope.meter_db < -1e-6
            || self.delay_l.iter().any(|&v| v != 0.0)
            || self.delay_r.iter().any(|&v| v != 0.0)
    }
}

/// W3C `OverSampleType` for `WaveShaperNode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OverSampleType {
    #[default]
    None,
    TwoX,
    FourX,
}

impl OverSampleType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::TwoX => "2x",
            Self::FourX => "4x",
        }
    }
}

const FIR_TAPS: usize = 31;

/// 31-tap Blackman-windowed half-band lowpass FIR (normalized to DC gain = 1.0).
fn halfband_fir() -> &'static [f32; FIR_TAPS] {
    static TAPS: OnceLock<[f32; FIR_TAPS]> = OnceLock::new();
    TAPS.get_or_init(|| {
        let mut h = [0.0f64; FIR_TAPS];
        let mid = (FIR_TAPS - 1) as f64 * 0.5;
        let mut sum = 0.0;
        for (i, slot) in h.iter_mut().enumerate() {
            let n = (i as f64) - mid;
            let sinc = if n.abs() < 1e-12 {
                0.5
            } else {
                (0.5 * PI * n).det_sin() / (PI * n)
            };
            let w = 0.42
                - 0.5 * (2.0 * PI * i as f64 / (FIR_TAPS - 1) as f64).det_cos()
                + 0.08 * (4.0 * PI * i as f64 / (FIR_TAPS - 1) as f64).det_cos();
            *slot = sinc * w;
            sum += *slot;
        }
        let mut out = [0.0f32; FIR_TAPS];
        for i in 0..FIR_TAPS {
            out[i] = (h[i] / sum) as f32;
        }
        out
    })
}

#[derive(Clone, Debug)]
struct FirHistory {
    buf: [f32; FIR_TAPS],
    pos: usize,
}

impl FirHistory {
    fn new() -> Self {
        Self {
            buf: [0.0; FIR_TAPS],
            pos: 0,
        }
    }

    #[inline]
    fn step(&mut self, x: f32, taps: &[f32; FIR_TAPS]) -> f32 {
        self.buf[self.pos] = x;
        let mut acc = 0.0f32;
        let mut idx = self.pos;
        for &t in taps.iter() {
            acc += self.buf[idx] * t;
            idx = if idx == 0 { FIR_TAPS - 1 } else { idx - 1 };
        }
        self.pos += 1;
        if self.pos == FIR_TAPS {
            self.pos = 0;
        }
        acc
    }
}

/// W3C `WaveShaperNode` DSP state.
#[derive(Clone, Debug)]
pub struct WaveShaperState {
    curve: Option<Arc<[f32]>>,
    pub oversample: OverSampleType,
    up1: Box<[FirHistory; MAX_CHANNELS]>,
    up2: Box<[FirHistory; MAX_CHANNELS]>,
    dn1: Box<[FirHistory; MAX_CHANNELS]>,
    dn2: Box<[FirHistory; MAX_CHANNELS]>,
}

impl Default for WaveShaperState {
    fn default() -> Self {
        Self::new()
    }
}

impl WaveShaperState {
    pub fn new() -> Self {
        // Computed once per process, here rather than on the audio thread.
        halfband_fir();
        let mk = || Box::new(std::array::from_fn(|_| FirHistory::new()));
        Self {
            curve: None,
            oversample: OverSampleType::None,
            up1: mk(),
            up2: mk(),
            dn1: mk(),
            dn2: mk(),
        }
    }

    /// Replace the curve and answer the one before, for off-thread drop. One whose length is not in
    /// `2..=max_curve_len` comes back.
    pub fn set_curve(
        &mut self,
        curve: Option<Arc<[f32]>>,
        max_curve_len: usize,
    ) -> Result<Option<Arc<[f32]>>, Arc<[f32]>> {
        match curve {
            Some(c) if !(2..=max_curve_len).contains(&c.len()) => Err(c),
            curve => Ok(std::mem::replace(&mut self.curve, curve)),
        }
    }

    pub fn has_dc_output(&self) -> bool {
        self.curve.as_ref().is_some_and(|c| shape_sample(c, 0.0) != 0.0)
    }

    pub fn tail_frames(&self) -> u64 {
        if self.oversample == OverSampleType::None {
            0
        } else {
            RENDER_QUANTUM_FRAMES as u64
        }
    }

    pub fn process(&mut self, input: &AudioBus, out: &mut AudioBus) {
        let ch = input.channels().min(out.max_channels());
        out.set_active_channels(ch);
        let Some(ref curve) = self.curve else {
            out.copy_from(input);
            return;
        };
        let curve_slice = &curve[..];
        let taps = halfband_fir();

        match self.oversample {
            OverSampleType::None => {
                for c in 0..ch {
                    let src = input.channel(c);
                    let dst = out.channel_mut(c);
                    for i in 0..dst.len() {
                        dst[i] = shape_sample(curve_slice, src[i]);
                    }
                }
            }
            OverSampleType::TwoX => {
                let mut buf2x = [0.0f32; RENDER_QUANTUM_FRAMES * 2];
                for c in 0..ch {
                    let src = input.channel(c);
                    let dst = out.channel_mut(c);
                    for i in 0..dst.len() {
                        let y0 = 2.0 * self.up1[c].step(src[i], taps);
                        let y1 = 2.0 * self.up1[c].step(0.0, taps);
                        buf2x[2 * i] = shape_sample(curve_slice, y0);
                        buf2x[2 * i + 1] = shape_sample(curve_slice, y1);
                    }
                    for i in 0..dst.len() {
                        let d0 = self.dn1[c].step(buf2x[2 * i], taps);
                        let _d1 = self.dn1[c].step(buf2x[2 * i + 1], taps);
                        dst[i] = d0;
                    }
                }
            }
            OverSampleType::FourX => {
                let mut buf4x = [0.0f32; RENDER_QUANTUM_FRAMES * 4];
                for c in 0..ch {
                    let src = input.channel(c);
                    let dst = out.channel_mut(c);
                    for i in 0..dst.len() {
                        let u0 = 2.0 * self.up1[c].step(src[i], taps);
                        let u1 = 2.0 * self.up1[c].step(0.0, taps);
                        let q0 = 2.0 * self.up2[c].step(u0, taps);
                        let q1 = 2.0 * self.up2[c].step(0.0, taps);
                        let q2 = 2.0 * self.up2[c].step(u1, taps);
                        let q3 = 2.0 * self.up2[c].step(0.0, taps);
                        buf4x[4 * i] = shape_sample(curve_slice, q0);
                        buf4x[4 * i + 1] = shape_sample(curve_slice, q1);
                        buf4x[4 * i + 2] = shape_sample(curve_slice, q2);
                        buf4x[4 * i + 3] = shape_sample(curve_slice, q3);
                    }
                    for i in 0..dst.len() {
                        let m0 = self.dn2[c].step(buf4x[4 * i], taps);
                        let _ = self.dn2[c].step(buf4x[4 * i + 1], taps);
                        let m1 = self.dn2[c].step(buf4x[4 * i + 2], taps);
                        let _ = self.dn2[c].step(buf4x[4 * i + 3], taps);
                        let d0 = self.dn1[c].step(m0, taps);
                        let _ = self.dn1[c].step(m1, taps);
                        dst[i] = d0;
                    }
                }
            }
        }
    }
}

/// W3C §1.30 `WaveShaperNode` curve lookup with linear interpolation.
#[inline]
fn shape_sample(curve: &[f32], x: f32) -> f32 {
    let x = if x.is_nan() { 0.0 } else { x };
    let n = curve.len();
    let v = ((n - 1) as f32) * 0.5 * (x + 1.0);
    if v <= 0.0 {
        sanitize_sample(curve[0])
    } else if v >= (n - 1) as f32 {
        sanitize_sample(curve[n - 1])
    } else {
        let i = v.floor() as usize;
        let f = v - i as f32;
        sanitize_sample(curve[i] + f * (curve[i + 1] - curve[i]))
    }
}

/// W3C `ChannelSplitterNode` DSP state.
#[derive(Clone, Copy, Debug)]
pub struct ChannelSplitterState {
    pub num_outputs: usize,
}

impl ChannelSplitterState {
    pub fn new(num_outputs: usize) -> Result<Self, AudioError> {
        if !(1..=MAX_CHANNELS).contains(&num_outputs) {
            return Err(AudioError::IndexSize(format!(
                "ChannelSplitter numberOfOutputs {num_outputs} must be in 1..={MAX_CHANNELS}"
            )));
        }
        Ok(Self { num_outputs })
    }

    pub fn process(&self, input: &AudioBus, outputs: &mut [AudioBus]) {
        let in_ch = input.channels();
        for (k, out) in outputs.iter_mut().take(self.num_outputs).enumerate() {
            out.set_active_channels(1);
            if k < in_ch {
                out.channel_mut(0).copy_from_slice(input.channel(k));
            } else {
                out.channel_mut(0).fill(0.0);
            }
        }
    }
}

/// W3C `ChannelMergerNode` DSP state.
#[derive(Clone, Copy, Debug)]
pub struct ChannelMergerState {
    pub num_inputs: usize,
}

impl ChannelMergerState {
    pub fn new(num_inputs: usize) -> Result<Self, AudioError> {
        if !(1..=MAX_CHANNELS).contains(&num_inputs) {
            return Err(AudioError::IndexSize(format!(
                "ChannelMerger numberOfInputs {num_inputs} must be in 1..={MAX_CHANNELS}"
            )));
        }
        Ok(Self { num_inputs })
    }

    pub fn process(&self, inputs: &[AudioBus], out: &mut AudioBus) {
        let ch = self.num_inputs.min(out.max_channels());
        out.set_active_channels(ch);
        for k in 0..ch {
            if let Some(in_bus) = inputs.get(k) {
                out.channel_mut(k).copy_from_slice(in_bus.channel(0));
            } else {
                out.channel_mut(k).fill(0.0);
            }
        }
    }
}

/// Audio-thread half of `AnalyserNode`: passes input unmodified and pushes mono downmix
/// into a wait-free overwrite [`AudioSampleRing`].
pub struct AnalyserNodeState {
    tap_ring: Arc<AudioSampleRing>,
}

impl AnalyserNodeState {
    pub fn new(tap_ring: Arc<AudioSampleRing>) -> Self {
        Self { tap_ring }
    }

    pub fn tap_ring(&self) -> &Arc<AudioSampleRing> {
        &self.tap_ring
    }

    pub fn process(&self, input: &AudioBus, out: &mut AudioBus) {
        out.copy_from(input);
        let mut mono = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mono = &mut mono[..input.frames()];
        input.mix_to_mono(mono);
        self.tap_ring.push_mono_overwrite(mono);
    }
}

/// JS-thread half of `AnalyserNode` owning FFT plan, Blackman window, and smoothing state.
pub struct AnalyserState {
    tap_ring: Arc<AudioSampleRing>,
    fft_size: usize,
    min_decibels: f64,
    max_decibels: f64,
    smoothing_time_constant: f64,
    plan: FftPlan,
    time_buf: Vec<f32>,
    fft_re: Vec<f32>,
    fft_im: Vec<f32>,
    smoothed_mag: Vec<f32>,
    last_frame: u64,
    has_analysed: bool,
}

impl AnalyserState {
    pub fn new(tap_ring: Arc<AudioSampleRing>) -> Self {
        let fft_size = 2048;
        Self {
            tap_ring,
            fft_size,
            min_decibels: -100.0,
            max_decibels: -30.0,
            smoothing_time_constant: 0.8,
            plan: FftPlan::new(fft_size).expect("2048 is valid FFT size"),
            time_buf: vec![0.0; fft_size],
            fft_re: vec![0.0; fft_size],
            fft_im: vec![0.0; fft_size],
            smoothed_mag: vec![0.0; fft_size / 2],
            last_frame: 0,
            has_analysed: false,
        }
    }

    pub fn fft_size(&self) -> usize {
        self.fft_size
    }

    pub fn frequency_bin_count(&self) -> usize {
        self.fft_size / 2
    }

    pub fn min_decibels(&self) -> f64 {
        self.min_decibels
    }

    pub fn max_decibels(&self) -> f64 {
        self.max_decibels
    }

    pub fn smoothing_time_constant(&self) -> f64 {
        self.smoothing_time_constant
    }

    pub fn set_fft_size(&mut self, size: usize) -> Result<(), AudioError> {
        if !(32..=32_768).contains(&size) || !size.is_power_of_two() {
            return Err(AudioError::IndexSize(format!(
                "fftSize {size} must be a power of two in 32..=32768"
            )));
        }
        if size != self.fft_size {
            self.fft_size = size;
            self.plan = FftPlan::new(size).expect("validated power of two");
            self.time_buf.resize(size, 0.0);
            self.fft_re.resize(size, 0.0);
            self.fft_im.resize(size, 0.0);
            self.smoothed_mag = vec![0.0; size / 2];
            self.has_analysed = false;
        }
        Ok(())
    }

    pub fn set_min_decibels(&mut self, v: f64) -> Result<(), AudioError> {
        if !v.is_finite() || v >= self.max_decibels {
            return Err(AudioError::IndexSize(
                "minDecibels must be < maxDecibels".into(),
            ));
        }
        self.min_decibels = v;
        Ok(())
    }

    pub fn set_max_decibels(&mut self, v: f64) -> Result<(), AudioError> {
        if !v.is_finite() || v <= self.min_decibels {
            return Err(AudioError::IndexSize(
                "maxDecibels must be > minDecibels".into(),
            ));
        }
        self.max_decibels = v;
        Ok(())
    }

    pub fn set_smoothing_time_constant(&mut self, v: f64) -> Result<(), AudioError> {
        if !v.is_finite() || !(0.0..=1.0).contains(&v) {
            return Err(AudioError::IndexSize(
                "smoothingTimeConstant must be in [0, 1]".into(),
            ));
        }
        self.smoothing_time_constant = v;
        Ok(())
    }

    pub fn get_float_time_domain_data(&mut self, out: &mut [f32]) {
        self.tap_ring.snapshot_latest_mono(&mut self.time_buf);
        let n = out.len().min(self.fft_size);
        out[..n].copy_from_slice(&self.time_buf[..n]);
    }

    pub fn get_byte_time_domain_data(&mut self, out: &mut [u8]) {
        self.tap_ring.snapshot_latest_mono(&mut self.time_buf);
        let n = out.len().min(self.fft_size);
        for i in 0..n {
            let scaled = (128.0 * (1.0 + self.time_buf[i])).floor();
            out[i] = scaled.clamp(0.0, 255.0) as u8;
        }
    }

    fn update_frequency_data(&mut self) {
        let frame = self.tap_ring.snapshot_latest_mono(&mut self.time_buf);
        if self.has_analysed && frame == self.last_frame {
            return;
        }
        self.last_frame = frame;
        self.has_analysed = true;

        self.fft_re.copy_from_slice(&self.time_buf);
        self.fft_im.fill(0.0);
        apply_blackman_window(&mut self.fft_re);
        self.plan.forward(&mut self.fft_re, &mut self.fft_im);

        let inv_n = 1.0 / (self.fft_size as f32);
        let alpha = self.smoothing_time_constant as f32;
        let one_minus_alpha = 1.0 - alpha;
        let bins = self.fft_size / 2;
        for k in 0..bins {
            let re = self.fft_re[k];
            let im = self.fft_im[k];
            let mag = (re * re + im * im).sqrt() * inv_n;
            let smooth = alpha * self.smoothed_mag[k] + one_minus_alpha * mag;
            self.smoothed_mag[k] = if smooth.is_finite() { smooth } else { 0.0 };
        }
    }

    pub fn get_float_frequency_data(&mut self, out: &mut [f32]) {
        self.update_frequency_data();
        let n = out.len().min(self.smoothed_mag.len());
        for i in 0..n {
            let m = self.smoothed_mag[i];
            out[i] = if m > 0.0 {
                20.0 * m.det_log10()
            } else {
                f32::NEG_INFINITY
            };
        }
    }

    pub fn get_byte_frequency_data(&mut self, out: &mut [u8]) {
        self.update_frequency_data();
        let n = out.len().min(self.smoothed_mag.len());
        let range = self.max_decibels - self.min_decibels;
        let inv_range = if range > 0.0 { 255.0 / range } else { 0.0 };
        for i in 0..n {
            let m = self.smoothed_mag[i];
            if m <= 0.0 {
                out[i] = 0;
            } else {
                let db = 20.0 * (m as f64).det_log10();
                let scaled = (db - self.min_decibels) * inv_range;
                out[i] = scaled.clamp(0.0, 255.0) as u8;
            }
        }
    }
}

#[cfg(test)]
mod curve_tests {
    use super::*;

    #[test]
    fn compressor_links_channels_and_preserves_partial_control_intervals() {
        let render = |block: usize, ratio: f32| {
            let mut comp = DynamicsCompressorState::new(48_000.0, 8);
            comp.attack.set_value(0.0);
            comp.release.set_value(0.0);
            comp.ratio.set_value(ratio);
            let mut input = AudioBus::new(2, 2);
            let mut output = AudioBus::new(2, 2);
            let mut result = Vec::new();
            for start in (0..1024).step_by(block) {
                let frames = block.min(1024 - start);
                input.set_frames(frames);
                output.set_frames(frames);
                for i in 0..frames {
                    let right = if (64..384).contains(&(start + i)) { 1.0 } else { 0.0 };
                    input.channel_mut(0)[i] = 0.03125;
                    input.channel_mut(1)[i] = right;
                }
                comp.process(start as u64, 48_000.0, &input, [None; 5], &mut output, &mut |_| {});
                result.extend(output.channel(0).iter().copied().zip(output.channel(1).iter().copied()));
            }
            result
        };
        let linked = render(128, 12.0);
        assert_eq!(linked, render(17, 12.0));
        assert!(linked[..288].iter().all(|&pair| pair == (0.0, 0.0)));
        assert!(linked[1023].0 > linked[500].0);
        assert_eq!(linked[500].0 * 32.0, linked[500].1);
        let bypass = render(128, 1.0);
        assert_eq!(bypass[288], (0.03125, 0.0));
        assert_eq!(bypass[352], (0.03125, 1.0));
        assert_eq!(bypass[672], (0.03125, 0.0));
    }

    #[test]
    fn compression_curve_is_continuous_and_follows_the_ratio_above_the_knee() {
        let curve = CompressionCurve::new(-30.0, 20.0, 8.0);
        let below = db_to_linear(-40.0);
        assert_eq!(curve.output(below), below, "below the threshold the signal passes");
        let mut prev = 0.0;
        for i in 1..2000 {
            let x = i as f64 / 1000.0;
            let y = curve.output(x);
            assert!(y > prev, "the curve rises with the input at {x}");
            prev = y;
        }
        for edge in [curve.lt, curve.kt] {
            let (a, b) = (curve.output(edge * 0.999_999), curve.output(edge * 1.000_001));
            assert!((a - b).abs() < 1e-5 * b, "no jump at {edge}");
        }
        let (x1, x2) = (db_to_linear(-5.0), db_to_linear(-1.0));
        let slope = (linear_to_db(curve.output(x2)) - linear_to_db(curve.output(x1))) / 4.0;
        assert!((slope - 1.0 / 8.0).abs() < 1e-9, "slope above the knee is 1/ratio, got {slope}");
        let (s1, s2) = (db_to_linear(-10.5), db_to_linear(-9.5));
        let at_knee = (linear_to_db(curve.output(s2)) - linear_to_db(curve.output(s1))) / 1.0;
        assert!((at_knee - 1.0 / 8.0).abs() < 0.01, "the knee meets the line without a corner: {at_knee}");
        assert!(curve.makeup > 1.0 && curve.gain_db(1.0) < 0.0);
    }
}
