//! Source and stream audio nodes:
//! - `PeriodicWaveData` (band-limited mipmap wavetables via `FftPlan::inverse`)
//! - `OscillatorNode` (`OscillatorState`)
//! - `AudioBufferSourceNode` (`AudioBufferSourceState`)
//! - `ConstantSourceNode` (`ConstantSourceState`)
//! - `MediaElementAudioSourceNode` (`MediaElementSourceState`, with CORS taint silence)
//! - `MediaStreamAudioSourceNode` (`MediaStreamSourceState`)
//! - `MediaStreamAudioDestinationNode` (`MediaStreamDestinationState`)

use crate::detmath::DetMath;
use crate::buffer::AudioBus;
use crate::fft::FftPlan;
use crate::param::{AudioParamState, AutomationRate, CurveSink};
use crate::sched::Schedule;
use crate::{AudioError, Refusal, RENDER_QUANTUM_FRAMES};
use std::f64::consts::PI;
use std::sync::{Arc, OnceLock};

pub use crate::nodes_buffer_source::AudioBufferSourceState;
pub use crate::nodes_media::{
    MediaElementSourceState, MediaStreamDestinationState, MediaStreamSourceState,
};

/// Platform facilities for filling AudioBuffer sources. The host supplies only immutable
/// machine facts and a constructor. Decoder state and codec permission belong to each caller.
pub struct AudioBufferHost {
    pub physical_memory_bytes: Option<u64>,
    pub aac_decoder: fn(usize) -> Box<dyn crate::AacPacketDecoder>,
}

static BUFFER_HOST: OnceLock<AudioBufferHost> = OnceLock::new();

impl AudioBufferHost {
    pub fn install(init: fn() -> Self) { BUFFER_HOST.get_or_init(init); }

    pub fn get() -> Option<&'static Self> { BUFFER_HOST.get() }
}

/// Wavetable length: linear interpolation of its harmonics stays within the W3C PeriodicWave
/// test's 2e-3 at 44.1/48 kHz.
const WAVE_TABLE_SIZE: usize = 4096;
const WAVE_TABLE_MASK: usize = WAVE_TABLE_SIZE - 1;
/// Band-limited tables are spaced a third of an octave apart in harmonic count.
const TABLES_PER_OCTAVE: f64 = 3.0;

/// Harmonics kept by band-limited table `j`: `floor(2^(j / 3))`.
fn table_harmonics(j: usize) -> usize {
    crate::detmath::exp2(j as f64 / TABLES_PER_OCTAVE).floor() as usize
}

/// How one frequency reads the tables: a blend of two neighbouring band limits.
#[derive(Clone, Copy, Debug)]
pub struct TableMix {
    lo: usize,
    hi: usize,
    weight: f32,
}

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
        let mut cutoffs: Vec<usize> = Vec::new();
        if highest_nonzero == 0 {
            cutoffs.push(0);
        } else {
            let mut j = 0;
            loop {
                let harmonics = table_harmonics(j);
                if harmonics >= highest_nonzero {
                    break;
                }
                if cutoffs.last() != Some(&harmonics) {
                    cutoffs.push(harmonics);
                }
                j += 1;
            }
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

    /// Build the cached tables `osc_type` plays from, so that the audio thread finds them ready.
    pub fn prepare(osc_type: OscillatorType) {
        let _ = Self::builtin(osc_type);
    }

    fn builtin(osc_type: OscillatorType) -> Option<&'static Self> {
        Some(match osc_type {
            OscillatorType::Sine => Self::sine(),
            OscillatorType::Square => Self::square(),
            OscillatorType::Sawtooth => Self::sawtooth(),
            OscillatorType::Triangle => Self::triangle(),
            OscillatorType::Custom => return None,
        })
    }

    /// Cached standard W3C sine wave.
    pub fn builtin_sine() -> Arc<Self> {
        Arc::clone(Self::sine())
    }

    fn sine() -> &'static Arc<Self> {
        static WAVE: OnceLock<Arc<PeriodicWaveData>> = OnceLock::new();
        WAVE.get_or_init(|| {
            Arc::new(Self::from_fourier(&[0.0, 0.0], &[0.0, 1.0], false, 8192).unwrap())
        })
    }

    /// Cached standard W3C band-limited square wave, scaled to a peak of 1 (`b_n = 4/(n*pi)` for odd `n`).
    pub fn builtin_square() -> Arc<Self> {
        Arc::clone(Self::square())
    }

    fn square() -> &'static Arc<Self> {
        static WAVE: OnceLock<Arc<PeriodicWaveData>> = OnceLock::new();
        WAVE.get_or_init(|| {
            let n = WAVE_TABLE_SIZE / 2;
            let real = vec![0.0f32; n];
            let mut imag = vec![0.0f32; n];
            for h in (1..n).step_by(2) {
                imag[h] = (4.0 / (h as f64 * PI)) as f32;
            }
            Arc::new(Self::from_fourier(&real, &imag, false, 8192).unwrap())
        })
    }

    /// Cached standard W3C band-limited sawtooth wave, scaled to a peak of 1 (`b_n = (-1)^(n+1) * 2/(n*pi)`).
    pub fn builtin_sawtooth() -> Arc<Self> {
        Arc::clone(Self::sawtooth())
    }

    fn sawtooth() -> &'static Arc<Self> {
        static WAVE: OnceLock<Arc<PeriodicWaveData>> = OnceLock::new();
        WAVE.get_or_init(|| {
            let n = WAVE_TABLE_SIZE / 2;
            let real = vec![0.0f32; n];
            let mut imag = vec![0.0f32; n];
            for h in 1..n {
                let sign = if h % 2 == 1 { 1.0 } else { -1.0 };
                imag[h] = (sign * 2.0 / (h as f64 * PI)) as f32;
            }
            Arc::new(Self::from_fourier(&real, &imag, false, 8192).unwrap())
        })
    }

    /// Cached standard W3C band-limited triangle wave, scaled to a peak of 1 (`b_n = 8*sin(n*pi/2)/(n*pi)^2`).
    pub fn builtin_triangle() -> Arc<Self> {
        Arc::clone(Self::triangle())
    }

    fn triangle() -> &'static Arc<Self> {
        static WAVE: OnceLock<Arc<PeriodicWaveData>> = OnceLock::new();
        WAVE.get_or_init(|| {
            let n = WAVE_TABLE_SIZE / 2;
            let real = vec![0.0f32; n];
            let mut imag = vec![0.0f32; n];
            for h in (1..n).step_by(2) {
                let sign = if (h / 2) % 2 == 0 { 1.0 } else { -1.0 };
                let denom = (h as f64) * PI;
                imag[h] = (sign * 8.0 / (denom * denom)) as f32;
            }
            Arc::new(Self::from_fourier(&real, &imag, false, 8192).unwrap())
        })
    }

    /// The tables that serve instantaneous frequency `freq_abs` at `sample_rate`, or `None` when
    /// not even the fundamental fits below Nyquist. Every table used keeps all its harmonics
    /// below Nyquist; the blend follows the frequency smoothly.
    pub fn mix_for(&self, freq_abs: f64, sample_rate: f64) -> Option<TableMix> {
        let last = self.mips.len().checked_sub(1)?;
        if freq_abs <= 1e-6 {
            return Some(TableMix { lo: last, hi: last, weight: 0.0 });
        }
        let headroom = 0.5 * sample_rate / freq_abs;
        if headroom < 1.0 {
            return None;
        }
        // One table of margin: position `q` blends the tables of `floor(q)` and `floor(q) + 1`.
        let q = TABLES_PER_OCTAVE * crate::detmath::ln(headroom) / std::f64::consts::LN_2 - 1.0;
        if q <= 0.0 {
            return Some(TableMix { lo: 0, hi: 0, weight: 0.0 });
        }
        let base = q.floor();
        let lo = self.table_with_at_most(table_harmonics(base as usize));
        let hi = self.table_with_at_most(table_harmonics(base as usize + 1));
        Some(TableMix { lo, hi, weight: (q - base) as f32 })
    }

    fn table_with_at_most(&self, harmonics: usize) -> usize {
        self.mips.iter().rposition(|m| m.max_harmonic <= harmonics).unwrap_or(0)
    }

    /// Read the blended tables at normalized `phase` in `[0, 1)`.
    #[inline]
    pub fn sample(&self, mix: TableMix, phase: f64) -> f32 {
        let pos = phase.rem_euclid(1.0) * (WAVE_TABLE_SIZE as f64);
        let idx0 = (pos as usize) & WAVE_TABLE_MASK;
        let idx1 = (idx0 + 1) & WAVE_TABLE_MASK;
        let frac = (pos - (idx0 as f64)) as f32;
        let read = |mip: usize| {
            let t = &self.mips[mip].samples;
            t[idx0] + (t[idx1] - t[idx0]) * frac
        };
        let lo = read(mix.lo);
        if mix.weight == 0.0 || mix.lo == mix.hi {
            return lo;
        }
        lo + (read(mix.hi) - lo) * mix.weight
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
    /// Tables chosen for the last absolute frequency read.
    mix: Option<(f64, Option<TableMix>)>,
    sched: Schedule,
}

impl OscillatorState {
    pub fn new(sample_rate: f32, max_events: usize) -> Self {
        PeriodicWaveData::prepare(OscillatorType::Sine);
        let nyq = sample_rate * 0.5;
        Self {
            osc_type: OscillatorType::Sine,
            custom_wave: None,
            frequency: AudioParamState::new(440.0, -nyq, nyq, AutomationRate::ARate, false, max_events),
            detune: AudioParamState::detune_a_rate(max_events),
            phase: 0.0,
            mix: None,
            sched: Schedule::default(),
        }
    }

    pub fn set_type(&mut self, osc_type: OscillatorType) -> Result<(), Refusal> {
        if osc_type == OscillatorType::Custom {
            return Err(Refusal::InvalidState(
                "cannot set OscillatorNode type to 'custom' directly; use setPeriodicWave",
            ));
        }
        PeriodicWaveData::prepare(osc_type);
        self.osc_type = osc_type;
        self.mix = None;
        Ok(())
    }

    pub fn set_periodic_wave(
        &mut self,
        wave: Arc<PeriodicWaveData>,
    ) -> Option<Arc<PeriodicWaveData>> {
        self.osc_type = OscillatorType::Custom;
        self.mix = None;
        self.custom_wave.replace(wave)
    }

    pub fn start(&mut self, when: f64) -> Result<(), Refusal> {
        self.sched.start(when)
    }

    pub fn stop(&mut self, when: f64) -> Result<(), Refusal> {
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
        freq_mod: Option<&[f32]>,
        detune_mod: Option<&[f32]>,
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) -> bool {
        out.silence(1);
        let mut freq_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut detune_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let n = out.frames();
        self.frequency
            .compute_quantum(start_frame, sample_rate, freq_mod, &mut freq_buf[..n], retire_curve);
        self.detune
            .compute_quantum(start_frame, sample_rate, detune_mod, &mut detune_buf[..n], retire_curve);
        let sr = sample_rate as f64;
        let Some(w) = self.sched.window(start_frame, sr, n) else { return false };
        let wave = PeriodicWaveData::builtin(self.osc_type).or(self.custom_wave.as_deref());
        let nyq = 0.5 * sr;
        // The phase step is computed in single precision from the reciprocal rate, as the
        // float32 parameters it comes from are.
        let seconds_per_frame = 1.0f32 / sample_rate;
        let dst = out.channel_mut(0);
        for i in w.first..w.end {
            let detune_ratio = if detune_buf[i] == 0.0 {
                1.0
            } else {
                (detune_buf[i] as f64 / 1200.0).det_exp2()
            };
            let f = freq_buf[i] as f64 * detune_ratio;
            // A computed frequency at or beyond Nyquist has no representable harmonic.
            if !(f.abs() < nyq) {
                continue;
            }
            dst[i] = match wave {
                None => 0.0,
                Some(w) => {
                    let abs = f.abs();
                    let mix = match self.mix {
                        Some((cached, mix)) if cached == abs => mix,
                        _ => {
                            let mix = w.mix_for(abs, sr);
                            self.mix = Some((abs, mix));
                            mix
                        }
                    };
                    mix.map_or(0.0, |mix| w.sample(mix, self.phase))
                }
            };
            self.phase = (self.phase + (f as f32 * seconds_per_frame) as f64).rem_euclid(1.0);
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
            offset: AudioParamState::full_range(1.0, max_events),
            sched: Schedule::default(),
        }
    }

    pub fn start(&mut self, when: f64) -> Result<(), Refusal> {
        self.sched.start(when)
    }

    pub fn stop(&mut self, when: f64) -> Result<(), Refusal> {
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
        offset_mod: Option<&[f32]>,
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) -> bool {
        out.silence(1);
        let mut off_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
        let n = out.frames();
        self.offset
            .compute_quantum(start_frame, sample_rate, offset_mod, &mut off_buf[..n], retire_curve);
        let Some(w) = self.sched.window(start_frame, sample_rate as f64, n) else { return false };
        out.channel_mut(0)[w.first..w.end].copy_from_slice(&off_buf[w.first..w.end]);
        self.sched.finish_quantum(w.end > w.first, w.stops)
    }
}
