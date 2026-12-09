//! Filter & delay audio nodes:
//! - `BiquadFilterNode` (all 8 W3C §1.10 filter types + `getFrequencyResponse`)
//! - `IIRFilterNode` (`f64` Transposed Direct Form II, order `1..=20` + `getFrequencyResponse`)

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
    /// Direct-form-I history per channel: `[x1, x2, y1, y2]`.
    state: [[f64; 4]; MAX_CHANNELS],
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
            state: [[0.0; 4]; MAX_CHANNELS],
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

        let in_ch = input.channels();
        let tail_ch = (0..out.max_channels())
            .rev()
            .find(|&c| self.state[c].iter().any(|&v| v != 0.0))
            .map_or(0, |c| c + 1);
        let ch = in_ch.max(tail_ch).min(out.max_channels());
        out.set_active_channels(ch);
        let sr = sample_rate as f64;
        let constant = cf && cd && cq && cg;
        let mut coeffs = [BiquadCoeffs::IDENTITY; RENDER_QUANTUM_FRAMES];
        for i in 0..if constant { 1 } else { RENDER_QUANTUM_FRAMES } {
            coeffs[i] = BiquadCoeffs::compute(
                self.filter_type,
                f_buf[i] as f64,
                d_buf[i] as f64,
                q_buf[i] as f64,
                g_buf[i] as f64,
                sr,
            );
        }
        // Direct form I, as the W3C reference filter and the reference engines run it: with
        // a-rate coefficients each sample's set applies to the past inputs and outputs, which
        // a transposed form does not reproduce.
        for (c, state) in self.state.iter_mut().enumerate().take(ch) {
            let [mut x1, mut x2, mut y1, mut y2] = *state;
            let src = (c < in_ch).then(|| input.channel(c));
            let dst = out.channel_mut(c);
            for i in 0..RENDER_QUANTUM_FRAMES {
                let k = &coeffs[if constant { 0 } else { i }];
                let x = src.map_or(0.0, |s| s[i] as f64);
                let y = k.b0 * x + k.b1 * x1 + k.b2 * x2 - k.a1 * y1 - k.a2 * y2;
                (x2, x1, y2, y1) = (x1, x, y1, y);
                dst[i] = y as f32;
            }
            // Drop a non-finite history and flush sub-f32-normal values so tails decay cleanly.
            *state = [x1, x2, y1, y2].map(|v| if v.is_finite() && v.abs() >= 1e-37 { v } else { 0.0 });
        }
    }

    pub fn has_tail_state(&self) -> bool {
        self.state.iter().any(|s| s.iter().any(|&v| v != 0.0))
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
            return Err(AudioError::Type(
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

        let a0 = feedback[0];
        let mut b = [0.0f64; 20];
        let mut a = [0.0f64; 20];
        for (i, &v) in feedforward.iter().enumerate() {
            b[i] = v / a0;
        }
        for (i, &v) in feedback.iter().enumerate() {
            a[i] = v / a0;
        }
        if b[..feedforward.len()].iter().chain(&a[..feedback.len()]).any(|v| !v.is_finite()) {
            return Err(AudioError::InvalidState(
                "IIRFilter normalized coefficients must be finite".into(),
            ));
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
        let in_ch = input.channels();
        let m = self.order;
        let tail_ch = (0..out.max_channels())
            .rev()
            .find(|&c| self.state[c][..m].iter().any(|&v| v != 0.0))
            .map_or(0, |c| c + 1);
        let ch = in_ch.max(tail_ch).min(out.max_channels());
        out.set_active_channels(ch);
        let b0 = self.b[0];

        for c in 0..ch {
            let src = (c < in_ch).then(|| input.channel(c));
            let dst = out.channel_mut(c);
            let z = &mut self.state[c];
            for i in 0..RENDER_QUANTUM_FRAMES {
                let x = src.map_or(0.0, |s| s[i] as f64);
                let y = b0 * x + if m > 0 { z[0] } else { 0.0 };
                for k in 0..m {
                    let next_z = if k + 1 < m { z[k + 1] } else { 0.0 };
                    z[k] = self.b[k + 1] * x - self.a[k + 1] * y + next_z;
                }
                dst[i] = y as f32;
            }
            for k in 0..m {
                if !z[k].is_finite() || z[k].abs() < 1e-37 {
                    z[k] = 0.0;
                }
            }
        }
    }

    pub fn has_tail_state(&self) -> bool {
        let m = self.order;
        self.state.iter().any(|s| s[..m].iter().any(|&v| v != 0.0))
    }
}

pub use crate::nodes_delay::DelayNodeState;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn biquad_automation_runs_direct_form_one_like_the_w3c_reference() {
        const Q: usize = RENDER_QUANTUM_FRAMES;
        let sr = 16_000.0f32;
        let mut f = BiquadFilterState::new(sr, 16);
        f.filter_type = BiquadFilterType::Bandpass;
        f.frequency.set_value_at_time(2_200.0, 0.0).unwrap();
        f.frequency.linear_ramp_to_value_at_time(6_600.0, (2 * Q) as f64 / sr as f64, 0.0).unwrap();
        let (mut input, mut out) = (AudioBus::new_max(1), AudioBus::new_max(1));
        let signal: Vec<f32> = (0..2 * Q).map(|k| (0.3 * k as f32).sin()).collect();
        let mut actual = Vec::new();
        for q in 0..2 {
            input.channel_mut(0).copy_from_slice(&signal[q * Q..(q + 1) * Q]);
            f.process((q * Q) as u64, sr, &input, None, None, None, None, &mut out, &mut drop);
            actual.extend_from_slice(out.channel(0));
        }
        // The WPT `timeVaryingFilter`: y[n] = b0[n]x[n] + b1[n]x[n-1] + b2[n]x[n-2] - a1[n]y[n-1] - a2[n]y[n-2].
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        for (n, &x) in signal.iter().enumerate() {
            let freq = (2_200.0 + 4_400.0 * n as f64 / (2 * Q) as f64) as f32;
            let k = BiquadCoeffs::compute(BiquadFilterType::Bandpass, freq as f64, 0.0, 1.0, 0.0, sr as f64);
            let y = k.b0 * x as f64 + k.b1 * x1 + k.b2 * x2 - k.a1 * y1 - k.a2 * y2;
            (x2, x1, y2, y1) = (x1, x as f64, y1, y);
            assert!((actual[n] as f64 - y).abs() < 1e-6, "sample {n}: {} vs {y}", actual[n]);
        }
    }

    #[test]
    fn iir_filter_validates_non_finite_as_type_error_and_handles_tiny_feedback() {
        assert!(matches!(IirFilterState::new(&[1.0], &[f64::INFINITY], 48_000.0), Err(AudioError::Type(_))));
        let tiny = IirFilterState::new(&[1e-310], &[1e-310], 48_000.0).unwrap();
        let mut mag = [0.0f32; 1];
        let mut phase = [0.0f32; 1];
        tiny.get_frequency_response(&[1000.0], &mut mag, &mut phase).unwrap();
        assert!((mag[0] - 1.0).abs() < 1e-6);
        assert!(matches!(IirFilterState::new(&[1e300], &[1e-300], 48_000.0), Err(AudioError::InvalidState(_))));
    }
}
