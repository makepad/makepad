//! Effects, routing, and analysis audio nodes:
//! - `GainNode` (`GainNodeState`)
//! - `DynamicsCompressorNode` (`DynamicsCompressorState`)
//! - `WaveShaperNode` (`WaveShaperState`, `OverSampleType` with 31-tap half-band FIR 2x/4x)
//! - `ChannelSplitterNode` (`ChannelSplitterState`)
//! - `ChannelMergerNode` (`ChannelMergerState`)
//! - `AnalyserNode` (`AnalyserNodeState` audio-thread tap + `AnalyserState` JS-thread FFT)

use crate::buffer::{sanitize_sample, AudioBus};
use crate::fft::{apply_blackman_window, FftPlan};
use crate::param::{AudioParamState, AutomationRate};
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
            gain: AudioParamState::new(
                1.0,
                -f32::MAX,
                f32::MAX,
                AutomationRate::ARate,
                false,
                max_events,
            ),
        }
    }

    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        input: &AudioBus,
        gain_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        out: &mut AudioBus,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) {
        let mut g_buf = [1.0f32; RENDER_QUANTUM_FRAMES];
        let is_const = self
            .gain
            .compute_quantum(start_frame, sample_rate, gain_mod, &mut g_buf, retire_curve);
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
                for i in 0..RENDER_QUANTUM_FRAMES {
                    dst[i] = src[i] * g;
                }
            }
        } else {
            for c in 0..ch {
                let src = input.channel(c);
                let dst = out.channel_mut(c);
                for i in 0..RENDER_QUANTUM_FRAMES {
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
    env_gr_db: f64,
    stereo_tail: usize,
}

impl DynamicsCompressorState {
    pub fn new(sample_rate: f32, max_events: usize) -> Self {
        let p = |def: f32, min_v: f32, max_v: f32| {
            AudioParamState::new(def, min_v, max_v, AutomationRate::KRate, true, max_events)
        };
        let predelay = ((0.006 * sample_rate as f64).round() as usize).max(1);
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
            env_gr_db: 0.0,
            stereo_tail: 0,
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
        mods: [Option<&[f32; RENDER_QUANTUM_FRAMES]>; 5],
        out: &mut AudioBus,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) {
        let mut t_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut k_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut r_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut a_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut rel_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        self.threshold.compute_quantum(start_frame, sample_rate, mods[0], &mut t_buf, retire_curve);
        self.knee.compute_quantum(start_frame, sample_rate, mods[1], &mut k_buf, retire_curve);
        self.ratio.compute_quantum(start_frame, sample_rate, mods[2], &mut r_buf, retire_curve);
        self.attack.compute_quantum(start_frame, sample_rate, mods[3], &mut a_buf, retire_curve);
        self.release.compute_quantum(start_frame, sample_rate, mods[4], &mut rel_buf, retire_curve);

        let thresh = t_buf[0] as f64;
        let knee = k_buf[0] as f64;
        let ratio = (r_buf[0] as f64).max(1.0);
        let attack = a_buf[0] as f64;
        let release = rel_buf[0] as f64;
        let sr = sample_rate as f64;

        let attack_coeff = if attack > 1e-6 {
            (-1.0 / (attack * sr)).exp()
        } else {
            0.0
        };
        let release_coeff = if release > 1e-6 {
            (-1.0 / (release * sr)).exp()
        } else {
            0.0
        };

        let dlen = self.delay_l.len();
        let in_ch = input.channels().min(2);
        let ch = if in_ch >= 2 {
            self.stereo_tail = dlen;
            2
        } else if self.stereo_tail > 0 {
            self.stereo_tail = self.stereo_tail.saturating_sub(RENDER_QUANTUM_FRAMES);
            2
        } else {
            1
        };
        out.set_active_channels(ch);

        for i in 0..RENDER_QUANTUM_FRAMES {
            let in_l = input.channel(0)[i];
            let in_r = if in_ch >= 2 {
                input.channel(1)[i]
            } else if ch >= 2 {
                0.0
            } else {
                in_l
            };
            let peak = (in_l.abs().max(in_r.abs()) as f64).max(1e-12);
            let x_db = 20.0 * peak.log10();

            let out_db = if knee <= 0.0 {
                if x_db <= thresh {
                    x_db
                } else {
                    thresh + (x_db - thresh) / ratio
                }
            } else {
                let half_k = 0.5 * knee;
                if x_db <= thresh - half_k {
                    x_db
                } else if x_db >= thresh + half_k {
                    thresh + (x_db - thresh) / ratio
                } else {
                    let d = x_db - thresh + half_k;
                    x_db + (1.0 / ratio - 1.0) * (d * d) / (2.0 * knee)
                }
            };

            let target_gr_db = (out_db - x_db).min(0.0);
            if target_gr_db < self.env_gr_db {
                self.env_gr_db =
                    attack_coeff * self.env_gr_db + (1.0 - attack_coeff) * target_gr_db;
            } else {
                self.env_gr_db =
                    release_coeff * self.env_gr_db + (1.0 - release_coeff) * target_gr_db;
            }

            let gain_lin = 10.0f64.powf(self.env_gr_db / 20.0) as f32;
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

        let red = (self.env_gr_db as f32).min(0.0);
        self.reduction_bits.store(red.to_bits(), Ordering::Release);
    }

    pub fn has_pending_tail(&self) -> bool {
        self.stereo_tail > 0
            || self.env_gr_db < -1e-6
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
                (0.5 * PI * n).sin() / (PI * n)
            };
            let w = 0.42
                - 0.5 * (2.0 * PI * i as f64 / (FIR_TAPS - 1) as f64).cos()
                + 0.08 * (4.0 * PI * i as f64 / (FIR_TAPS - 1) as f64).cos();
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

    /// Replace curve, validating `len >= 2` and `<= max_curve_len`. Returns previous curve for off-thread drop.
    pub fn set_curve(
        &mut self,
        curve: Option<Arc<[f32]>>,
        max_curve_len: usize,
    ) -> Result<Option<Arc<[f32]>>, AudioError> {
        if let Some(ref c) = curve {
            if c.len() < 2 {
                return Err(AudioError::InvalidState(
                    "WaveShaper curve length must be >= 2".into(),
                ));
            }
            if c.len() > max_curve_len {
                return Err(AudioError::QuotaExceeded(format!(
                    "WaveShaper curve length {} exceeds limit {max_curve_len}",
                    c.len()
                )));
            }
        }
        Ok(std::mem::replace(&mut self.curve, curve))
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
                    for i in 0..RENDER_QUANTUM_FRAMES {
                        dst[i] = shape_sample(curve_slice, src[i]);
                    }
                }
            }
            OverSampleType::TwoX => {
                let mut buf2x = [0.0f32; RENDER_QUANTUM_FRAMES * 2];
                for c in 0..ch {
                    let src = input.channel(c);
                    let dst = out.channel_mut(c);
                    for i in 0..RENDER_QUANTUM_FRAMES {
                        let y0 = 2.0 * self.up1[c].step(src[i], taps);
                        let y1 = 2.0 * self.up1[c].step(0.0, taps);
                        buf2x[2 * i] = shape_sample(curve_slice, y0);
                        buf2x[2 * i + 1] = shape_sample(curve_slice, y1);
                    }
                    for i in 0..RENDER_QUANTUM_FRAMES {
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
                    for i in 0..RENDER_QUANTUM_FRAMES {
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
                    for i in 0..RENDER_QUANTUM_FRAMES {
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
        input.mix_to_mono(&mut mono);
        self.tap_ring.push_mono_overwrite(&mono);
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
                20.0 * m.log10()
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
                let db = 20.0 * (m as f64).log10();
                let scaled = (db - self.min_decibels) * inv_range;
                out[i] = scaled.clamp(0.0, 255.0) as u8;
            }
        }
    }
}
