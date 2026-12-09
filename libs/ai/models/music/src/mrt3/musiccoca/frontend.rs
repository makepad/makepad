#![forbid(unsafe_code)]

//! Pure-Rust MusicCoCa reference audio frontend: interleaved mono/stereo downmix,
//! windowed-sinc rational resampler (48 kHz -> 16 kHz / target rate without aliasing),
//! radix-2 FFT, and Slaney/HTK mel filterbank log-mel spectrogram extraction.

use super::eval::{check_host_bytes, MAX_EVAL_ELEMENTS};
use super::MusicCoCaError;
use std::f64::consts::PI;

/// Maximum reference audio length accepted for style conditioning (60 s @ 48 kHz).
pub const MAX_AUDIO_REF_FRAMES: usize = 60 * 48_000;
/// Maximum mel filterbank element count (`n_mels * (n_fft / 2 + 1)`).
const MAX_MEL_FILTERBANK_ELEMS: usize = 4 * 1024 * 1024;
/// Maximum accepted audio sample rate (Hz).
const MAX_SAMPLE_RATE_HZ: u32 = 384_000;
/// Windowed-sinc resampler half-width (32 total taps per phase).
const SINC_HALF: i64 = 16;

#[derive(Clone, Debug, PartialEq)]
pub enum AudioFrontendSpec {
    /// Raw mono waveform `[1, expected_samples]` (or `[expected_samples]` when `rank1`).
    Waveform {
        sample_rate_hz: u32,
        expected_samples: usize,
        rank1: bool,
    },
    /// Log-mel spectrogram `[1, expected_frames, n_mels]` (or `[1, expected_frames, n_mels, 1]`).
    LogMel {
        sample_rate_hz: u32,
        n_fft: usize,
        hop_length: usize,
        n_mels: usize,
        f_min: f32,
        f_max: f32,
        log_floor: f32,
        expected_frames: usize,
        trailing_channel: bool,
    },
}

impl AudioFrontendSpec {
    pub fn default_log_mel(
        sample_rate_hz: u32,
        expected_frames: usize,
        n_mels: usize,
        trailing_channel: bool,
    ) -> Self {
        Self::LogMel {
            sample_rate_hz,
            n_fft: 512,
            hop_length: 160,
            n_mels,
            f_min: 60.0,
            f_max: (sample_rate_hz as f32 * 0.5).min(7_800.0),
            log_floor: 1e-6,
            expected_frames,
            trailing_channel,
        }
    }

    /// Validates this frontend contract (sample rate, FFT/mel bounds, element caps) against
    /// the audio graph's expected static input tensor shape.
    pub fn validate_against_shape(&self, input_shape: &[usize]) -> Result<(), MusicCoCaError> {
        match *self {
            Self::Waveform {
                sample_rate_hz,
                expected_samples,
                rank1,
            } => {
                if sample_rate_hz == 0 || sample_rate_hz > MAX_SAMPLE_RATE_HZ {
                    return Err(MusicCoCaError::InvalidSignature(format!(
                        "audio frontend sample_rate_hz {sample_rate_hz} out of 1..={MAX_SAMPLE_RATE_HZ}"
                    )));
                }
                if expected_samples == 0 || expected_samples > MAX_EVAL_ELEMENTS {
                    return Err(MusicCoCaError::InvalidSignature(format!(
                        "audio waveform expected_samples {expected_samples} out of 1..={MAX_EVAL_ELEMENTS}"
                    )));
                }
                let ok = if rank1 {
                    input_shape == [expected_samples]
                } else {
                    input_shape == [1, expected_samples]
                };
                if !ok {
                    return Err(MusicCoCaError::InvalidSignature(format!(
                        "audio waveform frontend shape mismatch against graph input {input_shape:?}"
                    )));
                }
                Ok(())
            }
            Self::LogMel {
                sample_rate_hz,
                n_fft,
                hop_length,
                n_mels,
                f_min,
                f_max,
                log_floor,
                expected_frames,
                trailing_channel,
            } => {
                validate_log_mel_params(
                    sample_rate_hz,
                    n_fft,
                    hop_length,
                    n_mels,
                    f_min,
                    f_max,
                    log_floor,
                    expected_frames,
                )?;
                let ok = if trailing_channel {
                    input_shape == [1, expected_frames, n_mels, 1]
                } else {
                    input_shape == [1, expected_frames, n_mels]
                };
                if !ok {
                    return Err(MusicCoCaError::InvalidSignature(format!(
                        "audio log-mel frontend shape mismatch against graph input {input_shape:?}"
                    )));
                }
                Ok(())
            }
        }
    }

    pub fn prepare_input(
        &self,
        pcm_interleaved: &[f32],
        channels: usize,
        sample_rate_hz: u32,
    ) -> Result<(Vec<usize>, Vec<f32>), MusicCoCaError> {
        let mono = downmix_to_mono(pcm_interleaved, channels, sample_rate_hz)?;
        match *self {
            Self::Waveform {
                sample_rate_hz: target_sr,
                expected_samples,
                rank1,
            } => {
                if expected_samples == 0 || expected_samples > MAX_EVAL_ELEMENTS {
                    return Err(MusicCoCaError::ShapeMismatch(format!(
                        "audio waveform expected_samples {expected_samples} out of bounds"
                    )));
                }
                check_host_bytes((expected_samples as u64).saturating_mul(4), "audio waveform")?;
                let resampled = resample_mono(&mono, sample_rate_hz, target_sr)?;
                let mut buf = vec![0.0f32; expected_samples];
                let take = resampled.len().min(expected_samples);
                buf[..take].copy_from_slice(&resampled[..take]);
                let shape = if rank1 {
                    vec![expected_samples]
                } else {
                    vec![1, expected_samples]
                };
                Ok((shape, buf))
            }
            Self::LogMel {
                sample_rate_hz: target_sr,
                n_fft,
                hop_length,
                n_mels,
                f_min,
                f_max,
                log_floor,
                expected_frames,
                trailing_channel,
            } => {
                let resampled = resample_mono(&mono, sample_rate_hz, target_sr)?;
                let mel = compute_log_mel(
                    &resampled,
                    target_sr,
                    n_fft,
                    hop_length,
                    n_mels,
                    f_min,
                    f_max,
                    log_floor,
                    expected_frames,
                )?;
                let shape = if trailing_channel {
                    vec![1, expected_frames, n_mels, 1]
                } else {
                    vec![1, expected_frames, n_mels]
                };
                Ok((shape, mel))
            }
        }
    }
}

/// Validates interleaved PCM and downmixes to mono `f32`.
pub fn downmix_to_mono(
    pcm_interleaved: &[f32],
    channels: usize,
    sample_rate_hz: u32,
) -> Result<Vec<f32>, MusicCoCaError> {
    if channels == 0 || channels > 8 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "invalid reference audio channels {channels} (expected 1..=8)"
        )));
    }
    if sample_rate_hz == 0 || sample_rate_hz > 384_000 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "invalid reference audio sample rate {sample_rate_hz} Hz"
        )));
    }
    if pcm_interleaved.is_empty() || pcm_interleaved.len() % channels != 0 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "reference audio len {} must be non-empty multiple of {channels} channels",
            pcm_interleaved.len()
        )));
    }
    let frames = pcm_interleaved.len() / channels;
    if frames > MAX_AUDIO_REF_FRAMES {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "reference audio {frames} frames exceeds cap {MAX_AUDIO_REF_FRAMES}"
        )));
    }
    if pcm_interleaved.iter().any(|v| !v.is_finite()) {
        return Err(MusicCoCaError::NumericError(
            "reference audio contains non-finite samples".into(),
        ));
    }
    if channels == 1 {
        return Ok(pcm_interleaved.to_vec());
    }
    let inv = 1.0 / (channels as f64);
    let mut mono = Vec::with_capacity(frames);
    for frame in pcm_interleaved.chunks_exact(channels) {
        let sum: f64 = frame.iter().map(|&v| f64::from(v)).sum();
        mono.push((sum * inv) as f32);
    }
    Ok(mono)
}

/// Anti-aliased windowed-sinc rational resampler (Blackman-windowed low-pass kernel).
pub fn resample_mono(
    input: &[f32],
    in_rate: u32,
    out_rate: u32,
) -> Result<Vec<f32>, MusicCoCaError> {
    if in_rate == 0 || out_rate == 0 || in_rate > MAX_SAMPLE_RATE_HZ || out_rate > MAX_SAMPLE_RATE_HZ {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "resampler rates ({in_rate}, {out_rate}) out of 1..={MAX_SAMPLE_RATE_HZ}"
        )));
    }
    if input.is_empty() || in_rate == out_rate {
        return Ok(input.to_vec());
    }
    let out_len_u128 = (input.len() as u128)
        .checked_mul(u128::from(out_rate))
        .map(|n| n / u128::from(in_rate))
        .ok_or_else(|| MusicCoCaError::ShapeMismatch("resampled length overflow".into()))?;
    let out_len = usize::try_from(out_len_u128)
        .ok()
        .filter(|&n| n <= MAX_AUDIO_REF_FRAMES)
        .ok_or_else(|| MusicCoCaError::ShapeMismatch("resampled audio exceeds frame cap".into()))?
        .max(1);

    let cutoff = 0.5 * 0.92 * (out_rate.min(in_rate) as f64 / in_rate as f64);
    let step = f64::from(in_rate) / f64::from(out_rate);
    let in_len = input.len() as i64;
    let mut out = Vec::with_capacity(out_len);

    for o in 0..out_len {
        let center = o as f64 * step;
        let base = center.floor() as i64;
        let mut acc = 0.0f64;
        let mut wsum = 0.0f64;
        for k in (1 - SINC_HALF)..=SINC_HALF {
            let idx = base + k;
            let dx = center - idx as f64;
            let u = (dx + SINC_HALF as f64) / (2.0 * SINC_HALF as f64);
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            // Blackman window.
            let win = 0.42 - 0.5 * (2.0 * PI * u).cos() + 0.08 * (4.0 * PI * u).cos();
            let sinc = if dx.abs() < 1e-12 {
                2.0 * cutoff
            } else {
                (2.0 * PI * cutoff * dx).sin() / (PI * dx)
            };
            let w = win * sinc;
            wsum += w;
            if idx >= 0 && idx < in_len {
                acc += f64::from(input[idx as usize]) * w;
            }
        }
        out.push(if wsum.abs() > 1e-12 { (acc / wsum) as f32 } else { 0.0 });
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn validate_log_mel_params(
    sample_rate_hz: u32,
    n_fft: usize,
    hop_length: usize,
    n_mels: usize,
    f_min: f32,
    f_max: f32,
    log_floor: f32,
    expected_frames: usize,
) -> Result<(usize, usize), MusicCoCaError> {
    if sample_rate_hz == 0 || sample_rate_hz > MAX_SAMPLE_RATE_HZ {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "log-mel sample_rate_hz {sample_rate_hz} out of 1..={MAX_SAMPLE_RATE_HZ}"
        )));
    }
    if !n_fft.is_power_of_two() || !(16..=4096).contains(&n_fft) || hop_length == 0 || n_mels == 0 || expected_frames == 0 {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "invalid log-mel parameters n_fft={n_fft} hop={hop_length} n_mels={n_mels} frames={expected_frames}"
        )));
    }
    if !f_min.is_finite()
        || !f_max.is_finite()
        || f_min < 0.0
        || f_max <= f_min
        || f64::from(f_max) > f64::from(sample_rate_hz) * 0.5
    {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "invalid log-mel frequency band [{f_min}, {f_max}] for sr={sample_rate_hz}"
        )));
    }
    if !log_floor.is_finite() || log_floor <= 0.0 {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "invalid log-mel floor {log_floor}"
        )));
    }
    let n_bins = n_fft / 2 + 1;
    let fb_len = n_mels
        .checked_mul(n_bins)
        .filter(|&n| n <= MAX_MEL_FILTERBANK_ELEMS)
        .ok_or_else(|| MusicCoCaError::InvalidSignature("log-mel filterbank size exceeds cap".into()))?;
    let out_len = expected_frames
        .checked_mul(n_mels)
        .filter(|&n| n <= MAX_EVAL_ELEMENTS)
        .ok_or_else(|| MusicCoCaError::InvalidSignature("log-mel output size exceeds cap".into()))?;
    Ok((fb_len, out_len))
}

/// Computes `[expected_frames, n_mels]` log-mel spectrogram with periodic Hann window & HTK mel scale.
#[allow(clippy::too_many_arguments)]
pub fn compute_log_mel(
    mono: &[f32],
    sample_rate_hz: u32,
    n_fft: usize,
    hop_length: usize,
    n_mels: usize,
    f_min: f32,
    f_max: f32,
    log_floor: f32,
    expected_frames: usize,
) -> Result<Vec<f32>, MusicCoCaError> {
    let (fb_len, out_len) = validate_log_mel_params(
        sample_rate_hz,
        n_fft,
        hop_length,
        n_mels,
        f_min,
        f_max,
        log_floor,
        expected_frames,
    )?;
    check_host_bytes((fb_len as u64).saturating_mul(4), "mel filterbank")?;
    check_host_bytes((out_len as u64).saturating_mul(4), "log-mel output")?;
    let n_bins = n_fft / 2 + 1;
    let fb = build_mel_filterbank(n_mels, n_fft, sample_rate_hz as f64, f64::from(f_min), f64::from(f_max));
    let hann: Vec<f64> = (0..n_fft)
        .map(|n| 0.5 - 0.5 * (2.0 * PI * n as f64 / n_fft as f64).cos())
        .collect();

    let mut out = vec![0.0f32; out_len];
    let mut fft_buf = vec![(0.0f64, 0.0f64); n_fft];
    let mut power = vec![0.0f64; n_bins];
    let floor = f64::from(log_floor).max(1e-12);

    for frame in 0..expected_frames {
        let start = frame.checked_mul(hop_length);
        for i in 0..n_fft {
            let s = start
                .and_then(|st| st.checked_add(i))
                .and_then(|idx| mono.get(idx))
                .copied()
                .unwrap_or(0.0);
            fft_buf[i] = (f64::from(s) * hann[i], 0.0);
        }
        fft_radix2(&mut fft_buf);
        for (k, p) in power.iter_mut().enumerate() {
            let (re, im) = fft_buf[k];
            let mag2 = re * re + im * im;
            if !mag2.is_finite() {
                return Err(MusicCoCaError::NumericError("log-mel FFT power overflowed".into()));
            }
            *p = mag2;
        }
        let dst = &mut out[frame * n_mels..(frame + 1) * n_mels];
        for m in 0..n_mels {
            let row = &fb[m * n_bins..(m + 1) * n_bins];
            let mut energy = 0.0f64;
            for (&w, &p) in row.iter().zip(&power) {
                energy += f64::from(w) * p;
            }
            if !energy.is_finite() {
                return Err(MusicCoCaError::NumericError("log-mel energy is non-finite".into()));
            }
            let val = energy.max(floor).ln() as f32;
            if !val.is_finite() {
                return Err(MusicCoCaError::NumericError("log-mel value is non-finite".into()));
            }
            dst[m] = val;
        }
    }
    Ok(out)
}

fn hz_to_mel(hz: f64) -> f64 {
    2595.0 * (1.0 + hz / 700.0).log10()
}

fn mel_to_hz(mel: f64) -> f64 {
    700.0 * (10.0f64.powf(mel / 2595.0) - 1.0)
}

fn build_mel_filterbank(n_mels: usize, n_fft: usize, sr: f64, f_min: f64, f_max: f64) -> Vec<f32> {
    let n_bins = n_fft / 2 + 1;
    let hi = f_max.min(sr * 0.5).max(f_min + 1.0);
    let m_lo = hz_to_mel(f_min.max(0.0));
    let m_hi = hz_to_mel(hi);
    let mut edges_hz = Vec::with_capacity(n_mels + 2);
    for i in 0..=(n_mels + 1) {
        let m = m_lo + (m_hi - m_lo) * (i as f64) / (n_mels + 1) as f64;
        edges_hz.push(mel_to_hz(m));
    }
    let mut fb = vec![0.0f32; n_mels * n_bins];
    for m in 0..n_mels {
        let (f_left, f_center, f_right) = (edges_hz[m], edges_hz[m + 1], edges_hz[m + 2]);
        let norm = 2.0 / (f_right - f_left).max(1e-9);
        for k in 0..n_bins {
            let freq = (k as f64) * sr / (n_fft as f64);
            let w = if freq > f_left && freq <= f_center {
                (freq - f_left) / (f_center - f_left).max(1e-9)
            } else if freq > f_center && freq < f_right {
                (f_right - freq) / (f_right - f_center).max(1e-9)
            } else {
                0.0
            };
            fb[m * n_bins + k] = (w * norm) as f32;
        }
    }
    fb
}

/// In-place radix-2 Cooley-Tukey FFT (forward, unnormalized, f64 precision).
fn fft_radix2(buf: &mut [(f64, f64)]) {
    let n = buf.len();
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = (i as u32).reverse_bits().wrapping_shr(32 - bits) as usize;
        if i < j {
            buf.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let half = len / 2;
        let angle_step = -2.0 * PI / (len as f64);
        for start in (0..n).step_by(len) {
            for k in 0..half {
                let angle = angle_step * (k as f64);
                let (wr, wi) = (angle.cos(), angle.sin());
                let u = buf[start + k];
                let t = buf[start + k + half];
                let vr = t.0 * wr - t.1 * wi;
                let vi = t.0 * wi + t.1 * wr;
                buf[start + k] = (u.0 + vr, u.1 + vi);
                buf[start + k + half] = (u.0 - vr, u.1 - vi);
            }
        }
        len *= 2;
    }
}
