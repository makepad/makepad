//! Filter & delay audio nodes:
//! - `BiquadFilterNode` (all 8 W3C §1.10 filter types + `getFrequencyResponse`)
//! - `IIRFilterNode` (`f64` Transposed Direct Form II, order `1..=20` + `getFrequencyResponse`)
//! - `DelayNode` (fractional linear interpolation, cycle-safe `>= 128` sample clamp)

use crate::buffer::AudioBus;
use crate::param::{AudioParamState, AutomationRate};
use crate::{AudioError, MAX_CHANNELS, RENDER_QUANTUM_FRAMES};
use std::f64::consts::{PI, SQRT_2};
use std::sync::Arc;

/// All 8 W3C `BiquadFilterType` variants (§1.10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BiquadFilterType {
    #[default]
    Lowpass,
    Highpass,
    Bandpass,
    Lowshelf,
    Highshelf,
    Peaking,
    Notch,
    Allpass,
}

impl BiquadFilterType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lowpass => "lowpass",
            Self::Highpass => "highpass",
            Self::Bandpass => "bandpass",
            Self::Lowshelf => "lowshelf",
            Self::Highshelf => "highshelf",
            Self::Peaking => "peaking",
            Self::Notch => "notch",
            Self::Allpass => "allpass",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl BiquadCoeffs {
    const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    const ZERO: Self = Self {
        b0: 0.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    #[inline]
    fn from_raw(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        if !a0.is_finite() || a0.abs() < 1e-30 {
            return Self::ZERO;
        }
        let inv = 1.0 / a0;
        Self {
            b0: b0 * inv,
            b1: b1 * inv,
            b2: b2 * inv,
            a1: a1 * inv,
            a2: a2 * inv,
        }
    }

    /// Exact W3C §1.10.2 bilinear-transform biquad coefficients.
    fn compute(
        filter_type: BiquadFilterType,
        frequency: f64,
        detune: f64,
        q: f64,
        gain_db: f64,
        sample_rate: f64,
    ) -> Self {
        let nyq = 0.5 * sample_rate;
        let f_eff = if detune == 0.0 {
            frequency
        } else {
            frequency * 2.0f64.powf(detune / 1200.0)
        };
        let f_norm = (f_eff / nyq).clamp(0.0, 1.0);
        let w0 = PI * f_norm;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();

        match filter_type {
            BiquadFilterType::Lowpass => {
                if f_norm >= 1.0 {
                    return Self::IDENTITY;
                }
                if f_norm <= 0.0 {
                    return Self::ZERO;
                }
                // W3C §1.10.2: Q for lowpass/highpass is in dB (`10^(Q/20)`).
                let q_lin = 10.0f64.powf(q.clamp(-200.0, 200.0) / 20.0);
                let alpha = sin_w0 / (2.0 * q_lin);
                let b1 = 1.0 - cos_w0;
                let b0 = 0.5 * b1;
                Self::from_raw(b0, b1, b0, 1.0 + alpha, -2.0 * cos_w0, 1.0 - alpha)
            }
            BiquadFilterType::Highpass => {
                if f_norm >= 1.0 {
                    return Self::ZERO;
                }
                if f_norm <= 0.0 {
                    return Self::IDENTITY;
                }
                let q_lin = 10.0f64.powf(q.clamp(-200.0, 200.0) / 20.0);
                let alpha = sin_w0 / (2.0 * q_lin);
                let b0 = 0.5 * (1.0 + cos_w0);
                let b1 = -(1.0 + cos_w0);
                Self::from_raw(b0, b1, b0, 1.0 + alpha, -2.0 * cos_w0, 1.0 - alpha)
            }
            BiquadFilterType::Bandpass => {
                if f_norm <= 0.0 || f_norm >= 1.0 {
                    return Self::ZERO;
                }
                if q <= 0.0 {
                    return Self::IDENTITY;
                }
                let alpha = sin_w0 / (2.0 * q);
                Self::from_raw(alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cos_w0, 1.0 - alpha)
            }
            BiquadFilterType::Lowshelf => {
                let a = 10.0f64.powf(gain_db.clamp(-200.0, 200.0) / 40.0);
                if f_norm >= 1.0 {
                    return Self::from_raw(a * a, 0.0, 0.0, 1.0, 0.0, 0.0);
                }
                if f_norm <= 0.0 {
                    return Self::IDENTITY;
                }
                let alpha_s = 0.5 * sin_w0 * SQRT_2;
                let s_a = 2.0 * a.sqrt() * alpha_s;
                let ap1 = a + 1.0;
                let am1 = a - 1.0;
                Self::from_raw(
                    a * (ap1 - am1 * cos_w0 + s_a),
                    2.0 * a * (am1 - ap1 * cos_w0),
                    a * (ap1 - am1 * cos_w0 - s_a),
                    ap1 + am1 * cos_w0 + s_a,
                    -2.0 * (am1 + ap1 * cos_w0),
                    ap1 + am1 * cos_w0 - s_a,
                )
            }
            BiquadFilterType::Highshelf => {
                let a = 10.0f64.powf(gain_db.clamp(-200.0, 200.0) / 40.0);
                if f_norm >= 1.0 {
                    return Self::IDENTITY;
                }
                if f_norm <= 0.0 {
                    return Self::from_raw(a * a, 0.0, 0.0, 1.0, 0.0, 0.0);
                }
                let alpha_s = 0.5 * sin_w0 * SQRT_2;
                let s_a = 2.0 * a.sqrt() * alpha_s;
                let ap1 = a + 1.0;
                let am1 = a - 1.0;
                Self::from_raw(
                    a * (ap1 + am1 * cos_w0 + s_a),
                    -2.0 * a * (am1 + ap1 * cos_w0),
                    a * (ap1 + am1 * cos_w0 - s_a),
                    ap1 - am1 * cos_w0 + s_a,
                    2.0 * (am1 - ap1 * cos_w0),
                    ap1 - am1 * cos_w0 - s_a,
                )
            }
            BiquadFilterType::Peaking => {
                let a = 10.0f64.powf(gain_db.clamp(-200.0, 200.0) / 40.0);
                if f_norm <= 0.0 || f_norm >= 1.0 {
                    return Self::IDENTITY;
                }
                if q <= 0.0 {
                    return Self::from_raw(a * a, 0.0, 0.0, 1.0, 0.0, 0.0);
                }
                let alpha = sin_w0 / (2.0 * q);
                Self::from_raw(
                    1.0 + alpha * a,
                    -2.0 * cos_w0,
                    1.0 - alpha * a,
                    1.0 + alpha / a,
                    -2.0 * cos_w0,
                    1.0 - alpha / a,
                )
            }
            BiquadFilterType::Notch => {
                if f_norm <= 0.0 || f_norm >= 1.0 {
                    return Self::IDENTITY;
                }
                if q <= 0.0 {
                    return Self::ZERO;
                }
                let alpha = sin_w0 / (2.0 * q);
                Self::from_raw(
                    1.0,
                    -2.0 * cos_w0,
                    1.0,
                    1.0 + alpha,
                    -2.0 * cos_w0,
                    1.0 - alpha,
                )
            }
            BiquadFilterType::Allpass => {
                if f_norm <= 0.0 || f_norm >= 1.0 {
                    return Self::IDENTITY;
                }
                if q <= 0.0 {
                    return Self::from_raw(-1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
                }
                let alpha = sin_w0 / (2.0 * q);
                Self::from_raw(
                    1.0 - alpha,
                    -2.0 * cos_w0,
                    1.0 + alpha,
                    1.0 + alpha,
                    -2.0 * cos_w0,
                    1.0 - alpha,
                )
            }
        }
    }

    /// Evaluate complex transfer function `H(e^{j*omega}) = (b0 + b1*z^-1 + b2*z^-2) / (1 + a1*z^-1 + a2*z^-2)`.
    fn eval_response(&self, omega: f64) -> (f32, f32) {
        let c1 = (-omega).cos();
        let s1 = (-omega).sin();
        let c2 = (-2.0 * omega).cos();
        let s2 = (-2.0 * omega).sin();
        let num_re = self.b0 + self.b1 * c1 + self.b2 * c2;
        let num_im = self.b1 * s1 + self.b2 * s2;
        let den_re = 1.0 + self.a1 * c1 + self.a2 * c2;
        let den_im = self.a1 * s1 + self.a2 * s2;
        let den_mag2 = den_re * den_re + den_im * den_im;
        if den_mag2 < 1e-30 {
            return (0.0, 0.0);
        }
        let h_re = (num_re * den_re + num_im * den_im) / den_mag2;
        let h_im = (num_im * den_re - num_re * den_im) / den_mag2;
        ((h_re * h_re + h_im * h_im).sqrt() as f32, h_im.atan2(h_re) as f32)
    }
}

/// W3C `BiquadFilterNode` DSP state.
#[derive(Clone, Debug)]
pub struct BiquadFilterState {
    pub filter_type: BiquadFilterType,
    pub frequency: AudioParamState,
    pub detune: AudioParamState,
    pub q: AudioParamState,
    pub gain: AudioParamState,
    sample_rate: f32,
    z1: [f64; MAX_CHANNELS],
    z2: [f64; MAX_CHANNELS],
}

impl BiquadFilterState {
    pub fn new(sample_rate: f32, max_events: usize) -> Self {
        let nyq = sample_rate * 0.5;
        Self {
            filter_type: BiquadFilterType::Lowpass,
            frequency: AudioParamState::new(350.0, 0.0, nyq, AutomationRate::ARate, false, max_events),
            detune: AudioParamState::new(
                0.0,
                -153_600.0,
                153_600.0,
                AutomationRate::ARate,
                false,
                max_events,
            ),
            q: AudioParamState::new(1.0, -f32::MAX, f32::MAX, AutomationRate::ARate, false, max_events),
            gain: AudioParamState::new(0.0, -f32::MAX, f32::MAX, AutomationRate::ARate, false, max_events),
            sample_rate,
            z1: [0.0; MAX_CHANNELS],
            z2: [0.0; MAX_CHANNELS],
        }
    }

    /// W3C `BiquadFilterNode.getFrequencyResponse(frequencyHz, magResponse, phaseResponse)`.
    pub fn get_frequency_response(
        &self,
        freqs_hz: &[f32],
        mag_out: &mut [f32],
        phase_out: &mut [f32],
    ) -> Result<(), AudioError> {
        if freqs_hz.len() != mag_out.len() || freqs_hz.len() != phase_out.len() {
            return Err(AudioError::InvalidAccess(
                "getFrequencyResponse arrays must have equal length".into(),
            ));
        }
        Self::frequency_response_for(
            self.filter_type,
            self.frequency.value() as f64,
            self.detune.value() as f64,
            self.q.value() as f64,
            self.gain.value() as f64,
            self.sample_rate as f64,
            freqs_hz,
            mag_out,
            phase_out,
        );
        Ok(())
    }

    /// Static helper so JS thread can compute exact response from mirrored parameter values.
    #[allow(clippy::too_many_arguments)]
    pub fn frequency_response_for(
        filter_type: BiquadFilterType,
        frequency: f64,
        detune: f64,
        q: f64,
        gain_db: f64,
        sample_rate: f64,
        freqs_hz: &[f32],
        mag_out: &mut [f32],
        phase_out: &mut [f32],
    ) {
        let coeffs = BiquadCoeffs::compute(filter_type, frequency, detune, q, gain_db, sample_rate);
        let nyq = 0.5 * sample_rate;
        let n = freqs_hz.len().min(mag_out.len()).min(phase_out.len());
        for i in 0..n {
            let f = freqs_hz[i] as f64;
            if !f.is_finite() || f < 0.0 || f > nyq {
                mag_out[i] = f32::NAN;
                phase_out[i] = f32::NAN;
            } else {
                let omega = 2.0 * PI * f / sample_rate;
                let (m, p) = coeffs.eval_response(omega);
                mag_out[i] = m;
                phase_out[i] = p;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        input: &AudioBus,
        freq_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        detune_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        q_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        gain_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        out: &mut AudioBus,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) {
        let mut f_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut d_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut q_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut g_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let cf = self
            .frequency
            .compute_quantum(start_frame, sample_rate, freq_mod, &mut f_buf, retire_curve);
        let cd = self
            .detune
            .compute_quantum(start_frame, sample_rate, detune_mod, &mut d_buf, retire_curve);
        let cq = self
            .q
            .compute_quantum(start_frame, sample_rate, q_mod, &mut q_buf, retire_curve);
        let cg = self
            .gain
            .compute_quantum(start_frame, sample_rate, gain_mod, &mut g_buf, retire_curve);

        let ch = input.channels().min(out.max_channels());
        out.set_active_channels(ch);
        let sr = sample_rate as f64;

        if cf && cd && cq && cg {
            let c = BiquadCoeffs::compute(
                self.filter_type,
                f_buf[0] as f64,
                d_buf[0] as f64,
                q_buf[0] as f64,
                g_buf[0] as f64,
                sr,
            );
            for ch_idx in 0..ch {
                let mut z1 = self.z1[ch_idx];
                let mut z2 = self.z2[ch_idx];
                let src = input.channel(ch_idx);
                let dst = out.channel_mut(ch_idx);
                for i in 0..RENDER_QUANTUM_FRAMES {
                    let x = src[i] as f64;
                    let y = c.b0 * x + z1;
                    z1 = c.b1 * x - c.a1 * y + z2;
                    z2 = c.b2 * x - c.a2 * y;
                    dst[i] = y as f32;
                }
                self.z1[ch_idx] = if z1.is_finite() { z1 } else { 0.0 };
                self.z2[ch_idx] = if z2.is_finite() { z2 } else { 0.0 };
            }
        } else {
            let mut per_sample = [BiquadCoeffs::IDENTITY; RENDER_QUANTUM_FRAMES];
            for i in 0..RENDER_QUANTUM_FRAMES {
                per_sample[i] = BiquadCoeffs::compute(
                    self.filter_type,
                    f_buf[i] as f64,
                    d_buf[i] as f64,
                    q_buf[i] as f64,
                    g_buf[i] as f64,
                    sr,
                );
            }
            for ch_idx in 0..ch {
                let mut z1 = self.z1[ch_idx];
                let mut z2 = self.z2[ch_idx];
                let src = input.channel(ch_idx);
                let dst = out.channel_mut(ch_idx);
                for i in 0..RENDER_QUANTUM_FRAMES {
                    let c = per_sample[i];
                    let x = src[i] as f64;
                    let y = c.b0 * x + z1;
                    z1 = c.b1 * x - c.a1 * y + z2;
                    z2 = c.b2 * x - c.a2 * y;
                    dst[i] = y as f32;
                }
                self.z1[ch_idx] = if z1.is_finite() { z1 } else { 0.0 };
                self.z2[ch_idx] = if z2.is_finite() { z2 } else { 0.0 };
            }
        }
    }
}

/// W3C `IIRFilterNode` DSP state (order `1..=20`, `f64` TDF-II delay lines).
#[derive(Clone, Debug)]
pub struct IirFilterState {
    b: [f64; 20],
    a: [f64; 20],
    nb: usize,
    na: usize,
    order: usize,
    sample_rate: f32,
    state: Box<[[f64; 20]; MAX_CHANNELS]>,
}

impl IirFilterState {
    pub fn new(
        feedforward: &[f64],
        feedback: &[f64],
        sample_rate: f32,
    ) -> Result<Self, AudioError> {
        if feedforward.is_empty() || feedforward.len() > 20 {
            return Err(AudioError::NotSupported(format!(
                "IIRFilter feedforward length {} must be in 1..=20",
                feedforward.len()
            )));
        }
        if feedback.is_empty() || feedback.len() > 20 {
            return Err(AudioError::NotSupported(format!(
                "IIRFilter feedback length {} must be in 1..=20",
                feedback.len()
            )));
        }
        if feedforward.iter().any(|v| !v.is_finite()) || feedback.iter().any(|v| !v.is_finite()) {
            return Err(AudioError::Range(
                "IIRFilter coefficients must be finite".into(),
            ));
        }
        if feedback[0] == 0.0 {
            return Err(AudioError::InvalidState(
                "IIRFilter feedback[0] must be non-zero".into(),
            ));
        }
        if !feedforward.iter().any(|&v| v != 0.0) {
            return Err(AudioError::InvalidState(
                "IIRFilter feedforward must contain at least one non-zero coefficient".into(),
            ));
        }

        let inv_a0 = 1.0 / feedback[0];
        let mut b = [0.0f64; 20];
        let mut a = [0.0f64; 20];
        for (i, &v) in feedforward.iter().enumerate() {
            b[i] = v * inv_a0;
        }
        for (i, &v) in feedback.iter().enumerate() {
            a[i] = v * inv_a0;
        }
        let order = feedforward.len().max(feedback.len()) - 1;
        Ok(Self {
            b,
            a,
            nb: feedforward.len(),
            na: feedback.len(),
            order,
            sample_rate,
            state: Box::new([[0.0f64; 20]; MAX_CHANNELS]),
        })
    }

    pub fn get_frequency_response(
        &self,
        freqs_hz: &[f32],
        mag_out: &mut [f32],
        phase_out: &mut [f32],
    ) -> Result<(), AudioError> {
        if freqs_hz.len() != mag_out.len() || freqs_hz.len() != phase_out.len() {
            return Err(AudioError::InvalidAccess(
                "getFrequencyResponse arrays must have equal length".into(),
            ));
        }
        let sr = self.sample_rate as f64;
        let nyq = 0.5 * sr;
        for i in 0..freqs_hz.len() {
            let f = freqs_hz[i] as f64;
            if !f.is_finite() || f < 0.0 || f > nyq {
                mag_out[i] = f32::NAN;
                phase_out[i] = f32::NAN;
                continue;
            }
            let omega = 2.0 * PI * f / sr;
            let (mut num_re, mut num_im) = (0.0f64, 0.0f64);
            for k in 0..self.nb {
                let ang = -omega * (k as f64);
                num_re += self.b[k] * ang.cos();
                num_im += self.b[k] * ang.sin();
            }
            let (mut den_re, mut den_im) = (0.0f64, 0.0f64);
            for k in 0..self.na {
                let ang = -omega * (k as f64);
                den_re += self.a[k] * ang.cos();
                den_im += self.a[k] * ang.sin();
            }
            let den_mag2 = den_re * den_re + den_im * den_im;
            if den_mag2 < 1e-30 {
                mag_out[i] = 0.0;
                phase_out[i] = 0.0;
            } else {
                let h_re = (num_re * den_re + num_im * den_im) / den_mag2;
                let h_im = (num_im * den_re - num_re * den_im) / den_mag2;
                mag_out[i] = (h_re * h_re + h_im * h_im).sqrt() as f32;
                phase_out[i] = h_im.atan2(h_re) as f32;
            }
        }
        Ok(())
    }

    pub fn process(&mut self, input: &AudioBus, out: &mut AudioBus) {
        let ch = input.channels().min(out.max_channels());
        out.set_active_channels(ch);
        let m = self.order;
        let b0 = self.b[0];

        for c in 0..ch {
            let src = input.channel(c);
            let dst = out.channel_mut(c);
            let z = &mut self.state[c];
            for i in 0..RENDER_QUANTUM_FRAMES {
                let x = src[i] as f64;
                let y = b0 * x + if m > 0 { z[0] } else { 0.0 };
                for k in 0..m {
                    let next_z = if k + 1 < m { z[k + 1] } else { 0.0 };
                    z[k] = self.b[k + 1] * x - self.a[k + 1] * y + next_z;
                }
                dst[i] = y as f32;
            }
            for k in 0..m {
                if !z[k].is_finite() {
                    z[k] = 0.0;
                }
            }
        }
    }
}

/// W3C `DelayNode` DSP state with fractional linear interpolation and cycle-safe split read/write.
#[derive(Clone, Debug)]
pub struct DelayNodeState {
    pub delay_time: AudioParamState,
    max_delay_time: f64,
    ring_len: usize,
    max_channels: usize,
    ring: Box<[f32]>,
    write_pos: usize,
    last_active_channels: usize,
}

impl DelayNodeState {
    pub fn new(
        max_delay_time: f64,
        max_allowed_delay_secs: f64,
        sample_rate: f32,
        max_events: usize,
    ) -> Result<Self, AudioError> {
        if !max_delay_time.is_finite()
            || max_delay_time <= 0.0
            || max_delay_time > max_allowed_delay_secs
        {
            return Err(AudioError::NotSupported(format!(
                "maxDelayTime {max_delay_time} must be in (0, {max_allowed_delay_secs}]"
            )));
        }
        let ring_len = ((max_delay_time * (sample_rate as f64)).ceil() as usize)
            + RENDER_QUANTUM_FRAMES
            + 4;
        // Cap per-node ring memory to ~8 MiB while keeping >= 2 channels (up to 32 for short delays).
        let max_ch = (8 * 1024 * 1024 / (ring_len * 4)).clamp(2, MAX_CHANNELS);
        let ring = vec![0.0f32; max_ch * ring_len].into_boxed_slice();
        Ok(Self {
            delay_time: AudioParamState::new(
                0.0,
                0.0,
                max_delay_time as f32,
                AutomationRate::ARate,
                false,
                max_events,
            ),
            max_delay_time,
            ring_len,
            max_channels: max_ch,
            ring,
            write_pos: 0,
            last_active_channels: 1,
        })
    }

    pub fn max_delay_time(&self) -> f64 {
        self.max_delay_time
    }

    /// Normal (non-cycle) processing: writes input and reads delayed samples in one pass.
    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        input: &AudioBus,
        delay_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        out: &mut AudioBus,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) {
        let mut d_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        self.delay_time
            .compute_quantum(start_frame, sample_rate, delay_mod, &mut d_buf, retire_curve);

        let ch = input.channels().min(self.max_channels).min(out.max_channels());
        out.set_active_channels(ch);
        self.last_active_channels = ch;
        let sr = sample_rate as f64;
        let max_delay_samples = self.max_delay_time * sr;
        let rlen = self.ring_len;

        for i in 0..RENDER_QUANTUM_FRAMES {
            let wp = (self.write_pos + i) % rlen;
            let delay_s = ((d_buf[i] as f64) * sr).clamp(0.0, max_delay_samples);
            let d_floor = delay_s.floor() as usize;
            let frac = (delay_s - d_floor as f64) as f32;
            let idx0 = (wp + rlen - (d_floor % rlen)) % rlen;
            let idx1 = (idx0 + rlen - 1) % rlen;

            for c in 0..ch {
                let base = c * rlen;
                let x = input.channel(c)[i];
                self.ring[base + wp] = x;
                let s0 = self.ring[base + idx0];
                let s1 = self.ring[base + idx1];
                out.channel_mut(c)[i] = s0 + (s1 - s0) * frac;
            }
        }
        self.write_pos = (self.write_pos + RENDER_QUANTUM_FRAMES) % rlen;
    }

    /// Cycle-breaking Phase 1: emit 128 delayed samples strictly from prior quanta
    /// (`delayTime` clamped to `>= 128 / sample_rate`).
    pub fn read_cycle_output(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        delay_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        out_channels: usize,
        out: &mut AudioBus,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) {
        let mut d_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        self.delay_time
            .compute_quantum(start_frame, sample_rate, delay_mod, &mut d_buf, retire_curve);

        let ch = out_channels
            .max(self.last_active_channels)
            .min(self.max_channels)
            .min(out.max_channels());
        out.set_active_channels(ch);
        let sr = sample_rate as f64;
        let min_cycle_samples = RENDER_QUANTUM_FRAMES as f64;
        let max_delay_samples = (self.max_delay_time * sr).max(min_cycle_samples);
        let rlen = self.ring_len;

        for i in 0..RENDER_QUANTUM_FRAMES {
            let wp = (self.write_pos + i) % rlen;
            let delay_s = ((d_buf[i] as f64) * sr).clamp(min_cycle_samples, max_delay_samples);
            let d_floor = delay_s.floor() as usize;
            let frac = (delay_s - d_floor as f64) as f32;
            let idx0 = (wp + rlen - (d_floor % rlen)) % rlen;
            let idx1 = (idx0 + rlen - 1) % rlen;
            for c in 0..ch {
                let base = c * rlen;
                let s0 = self.ring[base + idx0];
                let s1 = self.ring[base + idx1];
                out.channel_mut(c)[i] = s0 + (s1 - s0) * frac;
            }
        }
    }

    /// Cycle-breaking Phase 2: write this quantum's input into the delay ring and advance `write_pos`.
    pub fn write_cycle_input(&mut self, input: &AudioBus) {
        let ch = input.channels().min(self.max_channels);
        self.last_active_channels = ch;
        let rlen = self.ring_len;
        for c in 0..ch {
            let base = c * rlen;
            let src = input.channel(c);
            for i in 0..RENDER_QUANTUM_FRAMES {
                let wp = (self.write_pos + i) % rlen;
                self.ring[base + wp] = src[i];
            }
        }
        // Zero any channels that were previously active but dropped out.
        for c in ch..self.max_channels.min(self.last_active_channels) {
            let base = c * rlen;
            for i in 0..RENDER_QUANTUM_FRAMES {
                let wp = (self.write_pos + i) % rlen;
                self.ring[base + wp] = 0.0;
            }
        }
        self.write_pos = (self.write_pos + RENDER_QUANTUM_FRAMES) % rlen;
    }
}
