//! Source and stream audio nodes:
//! - `PeriodicWaveData` (band-limited mipmap wavetables via `FftPlan::inverse`)
//! - `OscillatorNode` (`OscillatorState`)
//! - `AudioBufferSourceNode` (`AudioBufferSourceState`)
//! - `ConstantSourceNode` (`ConstantSourceState`)
//! - `MediaElementAudioSourceNode` (`MediaElementSourceState`, with CORS taint silence)
//! - `MediaStreamAudioSourceNode` (`MediaStreamSourceState`)
//! - `MediaStreamAudioDestinationNode` (`MediaStreamDestinationState`)

use crate::buffer::AudioBus;
use crate::fft::FftPlan;
use crate::param::{AudioParamState, AutomationRate};
use crate::sched::Schedule;
use crate::{AudioError, RENDER_QUANTUM_FRAMES};
use std::f64::consts::PI;
use std::sync::{Arc, OnceLock};

pub use crate::nodes_buffer_source::AudioBufferSourceState;
pub use crate::nodes_media::{
    MediaElementSourceState, MediaStreamDestinationState, MediaStreamSourceState,
};

/// The reference engines' table size at 44.1/48 kHz: linear interpolation of its harmonics
/// stays within the W3C PeriodicWave test's 2e-3.
const WAVE_TABLE_SIZE: usize = 4096;
const WAVE_TABLE_MASK: usize = WAVE_TABLE_SIZE - 1;
const MIPMAP_CUTOFFS: &[usize] = &[
    1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536, 2047,
];

/// Standard W3C `OscillatorType`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OscillatorType {
    #[default]
    Sine,
    Square,
    Sawtooth,
    Triangle,
    Custom,
}

impl OscillatorType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sine => "sine",
            Self::Square => "square",
            Self::Sawtooth => "sawtooth",
            Self::Triangle => "triangle",
            Self::Custom => "custom",
        }
    }
}

#[derive(Clone, Debug)]
struct WaveMip {
    max_harmonic: usize,
    samples: Box<[f32; WAVE_TABLE_SIZE]>,
}

/// Band-limited mipmap wavetable set built from W3C §1.27 Fourier series coefficients.
#[derive(Clone, Debug)]
pub struct PeriodicWaveData {
    mips: Vec<WaveMip>,
}

impl PeriodicWaveData {
    /// Construct a `PeriodicWaveData` from Fourier `(real, imag)` arrays (`len >= 2`, equal length).
    ///
    /// Per W3C §1.27:
    /// `x(t) = sum_{n=1}^{L-1} (real[n] * cos(2*pi*n*f*t) + imag[n] * sin(2*pi*n*f*t))`
    /// with DC (`n == 0`) ignored and peak normalized to `1.0` unless `disable_normalization`.
    pub fn from_fourier(
        real: &[f32],
        imag: &[f32],
        disable_normalization: bool,
        max_len: usize,
    ) -> Result<Self, AudioError> {
        if real.len() != imag.len() {
            return Err(AudioError::IndexSize(
                "PeriodicWave real and imag arrays must have equal length".into(),
            ));
        }
        if real.len() < 2 {
            return Err(AudioError::IndexSize(
                "PeriodicWave arrays must have length >= 2".into(),
            ));
        }
        if real.len() > max_len {
            return Err(AudioError::QuotaExceeded(format!(
                "PeriodicWave length {} exceeds limit {}",
                real.len(),
                max_len
            )));
        }
        if real.iter().any(|v| !v.is_finite()) || imag.iter().any(|v| !v.is_finite()) {
            return Err(AudioError::Range(
                "PeriodicWave coefficients must be finite".into(),
            ));
        }

        let max_supported = (real.len() - 1).min(WAVE_TABLE_SIZE / 2 - 1);
        let mut highest_nonzero = 0usize;
        for h in 1..=max_supported {
            if real[h] != 0.0 || imag[h] != 0.0 {
                highest_nonzero = h;
            }
        }

        let fft = FftPlan::new(WAVE_TABLE_SIZE).expect("the table size is a power of two");
        let mut cutoffs: Vec<usize> = MIPMAP_CUTOFFS
            .iter()
            .copied()
            .filter(|&c| c <= highest_nonzero)
            .collect();
        if highest_nonzero == 0 {
            cutoffs.push(0);
        } else if cutoffs.last().copied() != Some(highest_nonzero) {
            cutoffs.push(highest_nonzero);
        }

        let mut mips = Vec::with_capacity(cutoffs.len());
        let mut re = vec![0.0f32; WAVE_TABLE_SIZE];
        let mut im = vec![0.0f32; WAVE_TABLE_SIZE];
        let half_n = 0.5 * (WAVE_TABLE_SIZE as f32);

        for cutoff in cutoffs {
            re.fill(0.0);
            im.fill(0.0);
            for h in 1..=cutoff {
                let a = real[h];
                let b = imag[h];
                re[h] = half_n * a;
                im[h] = -half_n * b;
                re[WAVE_TABLE_SIZE - h] = half_n * a;
                im[WAVE_TABLE_SIZE - h] = half_n * b;
            }
            fft.inverse(&mut re, &mut im);
            let mut tbl = Box::new([0.0f32; WAVE_TABLE_SIZE]);
            tbl.copy_from_slice(&re);
            mips.push(WaveMip {
                max_harmonic: cutoff,
                samples: tbl,
            });
        }

        if !disable_normalization {
            if let Some(full) = mips.last() {
                let mut peak = 0.0f32;
                for &s in full.samples.iter() {
                    peak = peak.max(s.abs());
                }
                if peak > 0.0 && peak.is_finite() {
                    let inv = 1.0 / peak;
                    for mip in &mut mips {
                        for s in mip.samples.iter_mut() {
                            *s *= inv;
                        }
                    }
                }
            }
        }

        Ok(Self { mips })
    }

    /// Cached standard W3C sine wave.
    pub fn builtin_sine() -> Arc<Self> {
        static WAVE: OnceLock<Arc<PeriodicWaveData>> = OnceLock::new();
        Arc::clone(WAVE.get_or_init(|| {
            Arc::new(Self::from_fourier(&[0.0, 0.0], &[0.0, 1.0], false, 8192).unwrap())
        }))
    }

    /// Cached standard W3C band-limited square wave (`b_n = 4/(n*pi)` for odd `n`).
    pub fn builtin_square() -> Arc<Self> {
        static WAVE: OnceLock<Arc<PeriodicWaveData>> = OnceLock::new();
        Arc::clone(WAVE.get_or_init(|| {
            let n = WAVE_TABLE_SIZE / 2;
            let real = vec![0.0f32; n];
            let mut imag = vec![0.0f32; n];
            for h in (1..n).step_by(2) {
                imag[h] = (4.0 / (h as f64 * PI)) as f32;
            }
            Arc::new(Self::from_fourier(&real, &imag, true, 8192).unwrap())
        }))
    }

    /// Cached standard W3C band-limited sawtooth wave (`b_n = (-1)^(n+1) * 2/(n*pi)`).
    pub fn builtin_sawtooth() -> Arc<Self> {
        static WAVE: OnceLock<Arc<PeriodicWaveData>> = OnceLock::new();
        Arc::clone(WAVE.get_or_init(|| {
            let n = WAVE_TABLE_SIZE / 2;
            let real = vec![0.0f32; n];
            let mut imag = vec![0.0f32; n];
            for h in 1..n {
                let sign = if h % 2 == 1 { 1.0 } else { -1.0 };
                imag[h] = (sign * 2.0 / (h as f64 * PI)) as f32;
            }
            Arc::new(Self::from_fourier(&real, &imag, true, 8192).unwrap())
        }))
    }

    /// Cached standard W3C band-limited triangle wave (`b_n = 8*sin(n*pi/2)/(n*pi)^2`).
    pub fn builtin_triangle() -> Arc<Self> {
        static WAVE: OnceLock<Arc<PeriodicWaveData>> = OnceLock::new();
        Arc::clone(WAVE.get_or_init(|| {
            let n = WAVE_TABLE_SIZE / 2;
            let real = vec![0.0f32; n];
            let mut imag = vec![0.0f32; n];
            for h in (1..n).step_by(2) {
                let sign = if (h / 2) % 2 == 0 { 1.0 } else { -1.0 };
                let denom = (h as f64) * PI;
                imag[h] = (sign * 8.0 / (denom * denom)) as f32;
            }
            Arc::new(Self::from_fourier(&real, &imag, true, 8192).unwrap())
        }))
    }

    /// Sample the band-limited wavetable at normalized `phase` in `[0, 1)` for instantaneous
    /// frequency `freq_abs` at `sample_rate`. Harmonics above Nyquist are completely excluded.
    #[inline]
    pub fn sample(&self, phase: f64, freq_abs: f64, sample_rate: f64) -> f32 {
        if self.mips.is_empty() {
            return 0.0;
        }
        let mip = if freq_abs <= 1e-6 {
            self.mips.last().unwrap()
        } else {
            let h_limit = (0.5 * sample_rate / freq_abs).floor() as usize;
            if h_limit == 0 {
                return 0.0;
            }
            // Pick highest mip with max_harmonic <= h_limit (if none, all harmonics exceed Nyquist).
            let mut chosen: Option<&WaveMip> = None;
            for m in &self.mips {
                if m.max_harmonic <= h_limit {
                    chosen = Some(m);
                } else {
                    break;
                }
            }
            match chosen {
                Some(m) => m,
                None => return 0.0,
            }
        };

        let pos = phase.rem_euclid(1.0) * (WAVE_TABLE_SIZE as f64);
        let idx0 = (pos as usize) & WAVE_TABLE_MASK;
        let idx1 = (idx0 + 1) & WAVE_TABLE_MASK;
        let frac = (pos - (idx0 as f64)) as f32;
        let s0 = mip.samples[idx0];
        let s1 = mip.samples[idx1];
        s0 + (s1 - s0) * frac
    }
}

/// W3C `OscillatorNode` DSP state.
#[derive(Clone, Debug)]
pub struct OscillatorState {
    pub osc_type: OscillatorType,
    pub custom_wave: Option<Arc<PeriodicWaveData>>,
    pub frequency: AudioParamState,
    pub detune: AudioParamState,
    phase: f64,
    sched: Schedule,
}

impl OscillatorState {
    pub fn new(sample_rate: f32, max_events: usize) -> Self {
        let nyq = sample_rate * 0.5;
        Self {
            osc_type: OscillatorType::Sine,
            custom_wave: None,
            frequency: AudioParamState::new(440.0, -nyq, nyq, AutomationRate::ARate, false, max_events),
            detune: AudioParamState::new(
                0.0,
                -153_600.0,
                153_600.0,
                AutomationRate::ARate,
                false,
                max_events,
            ),
            phase: 0.0,
            sched: Schedule::default(),
        }
    }

    pub fn set_type(&mut self, osc_type: OscillatorType) -> Result<(), AudioError> {
        if osc_type == OscillatorType::Custom {
            return Err(AudioError::InvalidState(
                "cannot set OscillatorNode type to 'custom' directly; use setPeriodicWave".into(),
            ));
        }
        self.osc_type = osc_type;
        Ok(())
    }

    pub fn set_periodic_wave(
        &mut self,
        wave: Arc<PeriodicWaveData>,
    ) -> Option<Arc<PeriodicWaveData>> {
        self.osc_type = OscillatorType::Custom;
        self.custom_wave.replace(wave)
    }

    pub fn start(&mut self, when: f64) -> Result<(), AudioError> {
        self.sched.start(when, "OscillatorNode")
    }

    pub fn stop(&mut self, when: f64) -> Result<(), AudioError> {
        self.sched.stop(when)
    }

    pub fn is_active_or_pending(&self) -> bool {
        self.sched.is_active_or_pending()
    }

    /// Whether the node played at least part of the last quantum (it was actively processing).
    pub fn playing(&self) -> bool {
        self.sched.playing
    }

    /// Process one 128-sample quantum. Returns `true` if `SourceEnded` should fire now.
    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        freq_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        detune_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        out: &mut AudioBus,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) -> bool {
        out.silence(1);
        let mut freq_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut detune_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        self.frequency
            .compute_quantum(start_frame, sample_rate, freq_mod, &mut freq_buf, retire_curve);
        self.detune
            .compute_quantum(start_frame, sample_rate, detune_mod, &mut detune_buf, retire_curve);
        let sr = sample_rate as f64;
        let Some(w) = self.sched.window(start_frame, sr) else { return false };
        let wave: Option<Arc<PeriodicWaveData>> = match self.osc_type {
            OscillatorType::Sine => None,
            OscillatorType::Square => Some(PeriodicWaveData::builtin_square()),
            OscillatorType::Sawtooth => Some(PeriodicWaveData::builtin_sawtooth()),
            OscillatorType::Triangle => Some(PeriodicWaveData::builtin_triangle()),
            OscillatorType::Custom => self.custom_wave.clone(),
        };
        let nyq = 0.5 * sr;
        let dst = out.channel_mut(0);
        for i in w.first..w.end {
            let detune_ratio = if detune_buf[i] == 0.0 {
                1.0
            } else {
                (detune_buf[i] as f64 / 1200.0).exp2()
            };
            let f = freq_buf[i] as f64 * detune_ratio;
            // A computed frequency at or beyond Nyquist has no representable harmonic.
            if !(f.abs() < nyq) {
                continue;
            }
            dst[i] = match &wave {
                None => (2.0 * PI * self.phase).sin() as f32,
                Some(w) => w.sample(self.phase, f.abs(), sr),
            };
            self.phase = (self.phase + f / sr).rem_euclid(1.0);
        }
        self.sched.finish_quantum(w.end > w.first, w.stops)
    }
}

/// W3C `ConstantSourceNode` DSP state.
#[derive(Clone, Debug)]
pub struct ConstantSourceState {
    pub offset: AudioParamState,
    sched: Schedule,
}

impl ConstantSourceState {
    pub fn new(max_events: usize) -> Self {
        Self {
            offset: AudioParamState::new(
                1.0,
                -f32::MAX,
                f32::MAX,
                AutomationRate::ARate,
                false,
                max_events,
            ),
            sched: Schedule::default(),
        }
    }

    pub fn start(&mut self, when: f64) -> Result<(), AudioError> {
        self.sched.start(when, "ConstantSourceNode")
    }

    pub fn stop(&mut self, when: f64) -> Result<(), AudioError> {
        self.sched.stop(when)
    }

    pub fn is_active_or_pending(&self) -> bool {
        self.sched.is_active_or_pending()
    }

    /// Whether the node played at least part of the last quantum (it was actively processing).
    pub fn playing(&self) -> bool {
        self.sched.playing
    }

    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        offset_mod: Option<&[f32; RENDER_QUANTUM_FRAMES]>,
        out: &mut AudioBus,
        retire_curve: &mut impl FnMut(Arc<[f32]>),
    ) -> bool {
        out.silence(1);
        let mut off_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        self.offset
            .compute_quantum(start_frame, sample_rate, offset_mod, &mut off_buf, retire_curve);
        let Some(w) = self.sched.window(start_frame, sample_rate as f64) else { return false };
        out.channel_mut(0)[w.first..w.end].copy_from_slice(&off_buf[w.first..w.end]);
        self.sched.finish_quantum(w.end > w.first, w.stops)
    }
}
