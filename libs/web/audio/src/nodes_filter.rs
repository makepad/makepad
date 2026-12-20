//! Filter & delay audio nodes:
//! - `BiquadFilterNode` (all 8 W3C §1.10 filter types + `getFrequencyResponse`)
//! - `IIRFilterNode` (`f64` Transposed Direct Form II, order `1..=20` + `getFrequencyResponse`)

use crate::detmath::DetMath;
use crate::buffer::AudioBus;
use crate::param::{AudioParamState, AutomationRate, CurveSink};
use crate::{AudioError, MAX_CHANNELS, RENDER_QUANTUM_FRAMES};
use std::f64::consts::{PI, SQRT_2};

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
    const IDENTITY: Self = Self { b0: 1.0, ..Self::ZERO };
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
        use BiquadFilterType::*;

        let nyq = 0.5 * sample_rate;
        let f_eff = if detune == 0.0 {
            frequency
        } else {
            frequency * 2.0f64.det_powf(detune / 1200.0)
        };
        let f_norm = (f_eff / nyq).clamp(0.0, 1.0);
        let gain = || 10.0f64.det_powf(gain_db.clamp(-200.0, 200.0) / 40.0);
        let flat_gain = || {
            let a = gain();
            Self::from_raw(a * a, 0.0, 0.0, 1.0, 0.0, 0.0)
        };

        // At DC and Nyquist the filter reduces to a constant before Q applies.
        if f_norm <= 0.0 || f_norm >= 1.0 {
            let dc = f_norm <= 0.0;
            return match filter_type {
                Lowpass => if dc { Self::ZERO } else { Self::IDENTITY },
                Highpass => if dc { Self::IDENTITY } else { Self::ZERO },
                Lowshelf => if dc { Self::IDENTITY } else { flat_gain() },
                Highshelf => if dc { flat_gain() } else { Self::IDENTITY },
                Bandpass => Self::ZERO,
                Peaking | Notch | Allpass => Self::IDENTITY,
            };
        }
        if q <= 0.0 {
            match filter_type {
                Bandpass => return Self::IDENTITY,
                Peaking => return flat_gain(),
                Notch => return Self::ZERO,
                Allpass => return Self { b0: -1.0, ..Self::ZERO },
                _ => {}
            }
        }

        let w0 = PI * f_norm;
        let cos_w0 = w0.det_cos();
        let sin_w0 = w0.det_sin();
        let middle = -2.0 * cos_w0;
        let alpha = |quality: f64| sin_w0 / (2.0 * quality);
        let standard = |b0, b1, b2, alpha| {
            Self::from_raw(b0, b1, b2, 1.0 + alpha, middle, 1.0 - alpha)
        };
        match filter_type {
            Lowpass | Highpass => {
                // W3C §1.10.2 gives lowpass and highpass Q in dB.
                let q_lin = 10.0f64.det_powf(q.clamp(-200.0, 200.0) / 20.0);
                let low = filter_type == Lowpass;
                let scale = if low { 1.0 - cos_w0 } else { 1.0 + cos_w0 };
                let b0 = 0.5 * scale;
                standard(b0, if low { scale } else { -scale }, b0, alpha(q_lin))
            }
            Bandpass => {
                let a = alpha(q);
                standard(a, 0.0, -a, a)
            }
            Lowshelf | Highshelf => {
                let a = gain();
                let alpha_s = 0.5 * sin_w0 * SQRT_2;
                let slope = 2.0 * a.sqrt() * alpha_s;
                let ap1 = a + 1.0;
                let am1 = a - 1.0;
                // The two shelves exchange the numerator and denominator bases.
                let low = ap1 - am1 * cos_w0;
                let high = ap1 + am1 * cos_w0;
                let (numerator, b1, denominator, a1) = if filter_type == Lowshelf {
                    (low, 2.0 * a * (am1 - ap1 * cos_w0), high, -2.0 * (am1 + ap1 * cos_w0))
                } else {
                    (high, -2.0 * a * (am1 + ap1 * cos_w0), low, 2.0 * (am1 - ap1 * cos_w0))
                };
                Self::from_raw(
                    a * (numerator + slope),
                    b1,
                    a * (numerator - slope),
                    denominator + slope,
                    a1,
                    denominator - slope,
                )
            }
            Peaking => {
                let a = gain();
                let alpha = alpha(q);
                Self::from_raw(
                    1.0 + alpha * a,
                    middle,
                    1.0 - alpha * a,
                    1.0 + alpha / a,
                    middle,
                    1.0 - alpha / a,
                )
            }
            Notch => standard(1.0, middle, 1.0, alpha(q)),
            Allpass => {
                let a = alpha(q);
                standard(1.0 - a, middle, 1.0 + a, a)
            }
        }
    }

    /// Evaluate complex transfer function `H(e^{j*omega}) = (b0 + b1*z^-1 + b2*z^-2) / (1 + a1*z^-1 + a2*z^-2)`.
    fn eval_response(&self, omega: f64) -> (f32, f32) {
        let c1 = (-omega).det_cos();
        let s1 = (-omega).det_sin();
        let c2 = (-2.0 * omega).det_cos();
        let s2 = (-2.0 * omega).det_sin();
        let num_re = self.b0 + self.b1 * c1 + self.b2 * c2;
        let num_im = self.b1 * s1 + self.b2 * s2;
        let den_re = 1.0 + self.a1 * c1 + self.a2 * c2;
        let den_im = self.a1 * s1 + self.a2 * s2;
        transfer_response(num_re, num_im, den_re, den_im)
    }
}

/// Magnitude and phase of the complex numerator divided by the denominator.
fn transfer_response(num_re: f64, num_im: f64, den_re: f64, den_im: f64) -> (f32, f32) {
    let den_mag2 = den_re * den_re + den_im * den_im;
    if den_mag2 < 1e-30 {
        return (0.0, 0.0);
    }
    let h_re = (num_re * den_re + num_im * den_im) / den_mag2;
    let h_im = (num_im * den_re - num_re * den_im) / den_mag2;
    ((h_re * h_re + h_im * h_im).sqrt() as f32, h_im.det_atan2(h_re) as f32)
}

fn check_response_lengths(freqs: &[f32], mag: &[f32], phase: &[f32]) -> Result<(), AudioError> {
    if freqs.len() != mag.len() || freqs.len() != phase.len() {
        return Err(AudioError::InvalidAccess(
            "getFrequencyResponse arrays must have equal length".into(),
        ));
    }
    Ok(())
}

fn frequency_response(
    sample_rate: f64,
    freqs: &[f32],
    magnitude: &mut [f32],
    phase: &mut [f32],
    evaluate: impl Fn(f64) -> (f32, f32),
) {
    let nyquist = 0.5 * sample_rate;
    for ((&hz, mag), phase) in freqs.iter().zip(magnitude).zip(phase) {
        let f = hz as f64;
        (*mag, *phase) = if !f.is_finite() || f < 0.0 || f > nyquist {
            (f32::NAN, f32::NAN)
        } else {
            evaluate(2.0 * PI * f / sample_rate)
        };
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

/// `BiquadFilterNode.gain.maxValue`: 40·log10 of the largest float.
pub const BIQUAD_GAIN_MAX: f32 = 1541.2737;

impl BiquadFilterState {
    pub fn new(sample_rate: f32, max_events: usize) -> Self {
        let nyq = sample_rate * 0.5;
        Self {
            filter_type: BiquadFilterType::Lowpass,
            frequency: AudioParamState::new(350.0, 0.0, nyq, AutomationRate::ARate, false, max_events),
            detune: AudioParamState::detune_a_rate(max_events),
            q: AudioParamState::full_range(1.0, max_events),
            gain: AudioParamState::new(0.0, -f32::MAX, BIQUAD_GAIN_MAX, AutomationRate::ARate, false, max_events),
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
        check_response_lengths(freqs_hz, mag_out, phase_out)?;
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
        frequency_response(sample_rate, freqs_hz, mag_out, phase_out, |omega| coeffs.eval_response(omega));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        input: &AudioBus,
        freq_mod: Option<&[f32]>,
        detune_mod: Option<&[f32]>,
        q_mod: Option<&[f32]>,
        gain_mod: Option<&[f32]>,
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) {
        let mut f_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut d_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut q_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut g_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let n = out.frames();
        let cf = self
            .frequency
            .compute_quantum(start_frame, sample_rate, freq_mod, &mut f_buf[..n], retire_curve);
        let cd = self
            .detune
            .compute_quantum(start_frame, sample_rate, detune_mod, &mut d_buf[..n], retire_curve);
        let cq = self
            .q
            .compute_quantum(start_frame, sample_rate, q_mod, &mut q_buf[..n], retire_curve);
        let cg = self
            .gain
            .compute_quantum(start_frame, sample_rate, gain_mod, &mut g_buf[..n], retire_curve);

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
        for i in 0..if constant { 1 } else { n } {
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
            for i in 0..dst.len() {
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
        check_response_lengths(freqs_hz, mag_out, phase_out)?;
        frequency_response(self.sample_rate as f64, freqs_hz, mag_out, phase_out, |omega| {
            let (mut num_re, mut num_im) = (0.0, 0.0);
            let (mut den_re, mut den_im) = (0.0, 0.0);
            // Both polynomials use the same complex exponential at each tap.
            for k in 0..self.nb.max(self.na) {
                let angle = -omega * k as f64;
                let (re, im) = (angle.det_cos(), angle.det_sin());
                if k < self.nb {
                    num_re += self.b[k] * re;
                    num_im += self.b[k] * im;
                }
                if k < self.na {
                    den_re += self.a[k] * re;
                    den_im += self.a[k] * im;
                }
            }
            transfer_response(num_re, num_im, den_re, den_im)
        });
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
            for i in 0..dst.len() {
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
    fn biquad_endpoint_limits_take_precedence_over_zero_q() {
        use BiquadFilterType::*;

        let check = |kind, frequency, q, scale| {
            let c = BiquadCoeffs::compute(kind, frequency, 0.0, q, 40.0, 48_000.0);
            assert_eq!([c.b0, c.b1, c.b2, c.a1, c.a2], [scale, 0.0, 0.0, 0.0, 0.0], "{kind:?} at {frequency}");
        };
        let gain = 10.0f64.det_powf(1.0);
        let boosted = gain * gain;
        for (kind, dc, nyquist) in [
            (Lowpass, 0.0, 1.0),
            (Highpass, 1.0, 0.0),
            (Bandpass, 0.0, 0.0),
            (Lowshelf, 1.0, boosted),
            (Highshelf, boosted, 1.0),
            (Peaking, 1.0, 1.0),
            (Notch, 1.0, 1.0),
            (Allpass, 1.0, 1.0),
        ] {
            check(kind, 0.0, 0.0, dc);
            check(kind, 24_000.0, 0.0, nyquist);
        }
        for (kind, mid) in [(Bandpass, 1.0), (Peaking, boosted), (Notch, 0.0), (Allpass, -1.0)] {
            check(kind, 12_000.0, -1.0, mid);
            check(kind, 12_000.0, 0.0, mid);
        }
    }

    #[test]
    fn biquad_automation_runs_direct_form_one_like_the_w3c_reference() {
        const Q: usize = RENDER_QUANTUM_FRAMES;
        let sr = 16_000.0f32;
        let mut f = BiquadFilterState::new(sr, 16);
        f.filter_type = BiquadFilterType::Bandpass;
        f.frequency.set_value_at_time(2_200.0, 0.0).unwrap();
        f.frequency.linear_ramp_to_value_at_time(6_600.0, (2 * Q) as f64 / sr as f64, 0.0).unwrap();
        let (mut input, mut out) = (AudioBus::new_max(1), AudioBus::new_max(1));
        let signal: Vec<f32> = (0..2 * Q).map(|k| (0.3 * k as f32).det_sin()).collect();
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
