//! Planar `AudioBus` (blocks of up to 128 frames), W3C §1.6 speaker/discrete channel mixing matrices,
//! immutable `AudioBufferData`, and NaN/Inf/subnormal sanitization.

use crate::{AudioError, MAX_CHANNELS, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE, RENDER_QUANTUM_FRAMES};
use std::f32::consts::FRAC_1_SQRT_2;

/// W3C `ChannelCountMode` (§1.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChannelCountMode {
    #[default]
    Max,
    ClampedMax,
    Explicit,
}

impl ChannelCountMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Max => "max",
            Self::ClampedMax => "clamped-max",
            Self::Explicit => "explicit",
        }
    }
}

/// W3C `ChannelInterpretation` (§1.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChannelInterpretation {
    #[default]
    Speakers,
    Discrete,
}

impl ChannelInterpretation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Speakers => "speakers",
            Self::Discrete => "discrete",
        }
    }
}

/// Eliminate NaN, ±Inf, and denormal/subnormal floats that cause CPU stalls.
#[inline]
pub fn sanitize_sample(x: f32) -> f32 {
    if x.is_finite() && x.abs() >= 1e-25 {
        x
    } else {
        0.0
    }
}

/// Sanitize every sample in a mutable slice in place.
#[inline]
pub fn sanitize_slice(samples: &mut [f32]) {
    for s in samples.iter_mut() {
        *s = sanitize_sample(*s);
    }
}

/// Flush subnormal samples to zero in every active channel, keeping NaN and infinities:
/// W3C lets those flow between nodes (an `AudioParam` flushes NaN itself), and the device
/// output still goes through [`sanitize_sample`]. Normal floats pass untouched, so a node's
/// output stays exact down to the smallest normal value.
pub fn flush_denormals(bus: &mut AudioBus) {
    for c in 0..bus.channels() {
        for s in bus.channel_mut(c) {
            if s.abs() < f32::MIN_POSITIVE {
                *s = 0.0;
            }
        }
    }
}

/// Sanitize every active channel in an [`AudioBus`] in place.
#[inline]
pub fn sanitize_quantum(bus: &mut AudioBus) {
    let ch = bus.channels();
    for c in 0..ch {
        sanitize_slice(bus.channel_mut(c));
    }
}

/// Compute W3C §1.6 `computedNumberOfChannels` for an input port.
///
/// `max_connected_channels` is the maximum channel count among active connected upstream
/// outputs (or `0` when nothing is connected).
#[inline]
pub fn compute_channel_count(
    mode: ChannelCountMode,
    channel_count: usize,
    max_connected_channels: usize,
) -> usize {
    let configured = channel_count.clamp(1, MAX_CHANNELS);
    let active_in = max_connected_channels.max(1).min(MAX_CHANNELS);
    match mode {
        ChannelCountMode::Max => active_in,
        ChannelCountMode::ClampedMax => active_in.min(configured),
        ChannelCountMode::Explicit => configured,
    }
}

/// Pre-allocated planar 128-sample audio bus (`1..=MAX_CHANNELS`).
///
/// Adjusting active channel count or zeroing never allocates on the audio thread.
#[derive(Clone, Debug)]
pub struct AudioBus {
    storage: Box<[[f32; RENDER_QUANTUM_FRAMES]]>,
    active_channels: usize,
    /// Frames of the block being rendered (`1..=RENDER_QUANTUM_FRAMES`): the length of every
    /// channel slice. A render quantum larger than a block is rendered as several blocks.
    frames: usize,
}

impl AudioBus {
    /// Allocate a bus with capacity for `max_channels` (clamped to `1..=MAX_CHANNELS`).
    pub fn new(max_channels: usize, active_channels: usize) -> Self {
        let cap = max_channels.clamp(1, MAX_CHANNELS);
        let active = active_channels.clamp(1, cap);
        let storage = vec![[0.0f32; RENDER_QUANTUM_FRAMES]; cap].into_boxed_slice();
        Self {
            storage,
            active_channels: active,
            frames: RENDER_QUANTUM_FRAMES,
        }
    }

    /// Allocate a bus with full `MAX_CHANNELS` (32) capacity.
    pub fn new_max(initial_channels: usize) -> Self {
        Self::new(MAX_CHANNELS, initial_channels)
    }

    #[inline]
    pub fn max_channels(&self) -> usize {
        self.storage.len()
    }

    #[inline]
    pub fn channels(&self) -> usize {
        self.active_channels
    }

    #[inline]
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Sets the block length, clamped to the bus capacity.
    #[inline]
    pub fn set_frames(&mut self, frames: usize) {
        self.frames = frames.clamp(1, RENDER_QUANTUM_FRAMES);
    }

    /// Set active channel count (clamped to pre-allocated capacity) and zero all active channels.
    #[inline]
    pub fn silence(&mut self, channels: usize) {
        self.active_channels = channels.clamp(1, self.storage.len());
        for c in 0..self.active_channels {
            self.storage[c].fill(0.0);
        }
    }

    /// Set active channel count without clearing existing channel contents.
    #[inline]
    pub fn set_active_channels(&mut self, channels: usize) {
        let new_ch = channels.clamp(1, self.storage.len());
        if new_ch > self.active_channels {
            for c in self.active_channels..new_ch {
                self.storage[c].fill(0.0);
            }
        }
        self.active_channels = new_ch;
    }

    /// True when every active channel is all zeros.
    pub fn is_silent(&self) -> bool {
        self.storage[..self.active_channels].iter().all(|c| c[..self.frames].iter().all(|&s| s == 0.0))
    }

    #[inline]
    pub fn channel(&self, ch: usize) -> &[f32] {
        &self.storage[ch][..self.frames]
    }

    #[inline]
    pub fn channel_mut(&mut self, ch: usize) -> &mut [f32] {
        &mut self.storage[ch][..self.frames]
    }

    pub(crate) fn active_planes_mut(&mut self) -> &mut [[f32; RENDER_QUANTUM_FRAMES]] {
        &mut self.storage[..self.active_channels]
    }

    /// Copy active channels verbatim from `src` (clamped to this bus's capacity).
    pub fn copy_from(&mut self, src: &AudioBus) {
        let ch = src.active_channels.min(self.storage.len());
        self.active_channels = ch;
        self.storage[..ch].copy_from_slice(&src.storage[..ch]);
    }

    /// Accumulate (`+=`) `src` into `self` according to W3C §1.6 up-mix / down-mix matrices.
    pub fn mix_from(&mut self, src: &AudioBus, interp: ChannelInterpretation) {
        let source = &src.storage[..src.active_channels];
        let destination = &mut self.storage[..self.active_channels];
        if interp == ChannelInterpretation::Speakers && source.len() != destination.len() {
            match (source, destination.len()) {
                // W3C §1.6.1 Speaker up-mixing. Stereo already occupies the first two
                // channels of quad and 5.1, so it follows the channel-wise path below.
                ([mono], 2 | 4) => {
                    add_to(&mut destination[0], mono);
                    add_to(&mut destination[1], mono);
                    return;
                }
                ([mono], 6) => {
                    // Mono -> 5.1 center channel (index 2).
                    add_to(&mut destination[2], mono);
                    return;
                }
                ([l, r, sl, sr], 6) => {
                    add_to(&mut destination[0], l);
                    add_to(&mut destination[1], r);
                    add_to(&mut destination[4], sl);
                    add_to(&mut destination[5], sr);
                    return;
                }
                // W3C §1.6.2 Speaker down-mixing.
                (_, 1) => return Self::mix_planes_to_mono(source, &mut destination[0]),
                ([l, r, sl, sr], 2) => {
                    for i in 0..RENDER_QUANTUM_FRAMES {
                        destination[0][i] += 0.5 * (l[i] + sl[i]);
                        destination[1][i] += 0.5 * (r[i] + sr[i]);
                    }
                    return;
                }
                ([l, r, c, _, sl, sr], 2) => {
                    for i in 0..RENDER_QUANTUM_FRAMES {
                        destination[0][i] += l[i] + FRAC_1_SQRT_2 * (c[i] + sl[i]);
                        destination[1][i] += r[i] + FRAC_1_SQRT_2 * (c[i] + sr[i]);
                    }
                    return;
                }
                ([l, r, c, _, sl, sr], 4) => {
                    for i in 0..RENDER_QUANTUM_FRAMES {
                        destination[0][i] += l[i] + FRAC_1_SQRT_2 * c[i];
                        destination[1][i] += r[i] + FRAC_1_SQRT_2 * c[i];
                        destination[2][i] += sl[i];
                        destination[3][i] += sr[i];
                    }
                    return;
                }
                _ => {}
            }
        }
        // Equal counts, discrete mixing or non-canonical speaker counts.
        for (dst, src) in destination.iter_mut().zip(source) {
            add_to(dst, src);
        }
    }

    /// Accumulate (`+=`) this bus down-mixed to mono using W3C `Speakers` rules
    /// (used for `AudioParam` modulation inputs and `AnalyserNode` mono taps).
    pub fn mix_to_mono(&self, out: &mut [f32]) {
        Self::mix_planes_to_mono(&self.storage[..self.active_channels], out);
    }

    pub(crate) fn mix_planes_to_mono(planes: &[impl AsRef<[f32]>], out: &mut [f32]) {
        let n = out.len().min(RENDER_QUANTUM_FRAMES);
        match planes {
            [] => {}
            [l, r] => {
                let (l, r) = (l.as_ref(), r.as_ref());
                for i in 0..n {
                    out[i] += 0.5 * (l[i] + r[i]);
                }
            }
            [l, r, sl, sr] => {
                let (l, r, sl, sr) = (l.as_ref(), r.as_ref(), sl.as_ref(), sr.as_ref());
                for i in 0..n {
                    out[i] += 0.25 * (l[i] + r[i] + sl[i] + sr[i]);
                }
            }
            [l, r, c, _, sl, sr] => {
                let (l, r, c) = (l.as_ref(), r.as_ref(), c.as_ref());
                let (sl, sr) = (sl.as_ref(), sr.as_ref());
                for i in 0..n {
                    out[i] += FRAC_1_SQRT_2 * (l[i] + r[i]) + c[i] + 0.5 * (sl[i] + sr[i]);
                }
            }
            [first, ..] => add_to(out, first.as_ref()),
        }
    }
}

#[inline]
fn add_to(dst: &mut [f32], src: &[f32]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d += *s;
    }
}

/// Planar PCM audio buffer backing W3C `AudioBuffer`, `AudioBufferSourceNode`,
/// `ConvolverNode`, `decode_audio_data`, and `OfflineRenderEngine`.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioBufferData {
    sample_rate: f32,
    length: usize,
    channels: Vec<Vec<f32>>,
}

impl AudioBufferData {
    /// Create a zero-filled buffer, validating W3C channel count, length, sample rate, and byte quota.
    pub fn new(
        number_of_channels: usize,
        length: usize,
        sample_rate: f32,
        max_bytes: usize,
    ) -> Result<Self, AudioError> {
        if number_of_channels == 0 || number_of_channels > MAX_CHANNELS {
            return Err(AudioError::NotSupported(format!(
                "invalid channel count {number_of_channels} (must be 1..={MAX_CHANNELS})"
            )));
        }
        if length == 0 {
            return Err(AudioError::NotSupported(
                "AudioBuffer length must be greater than 0".into(),
            ));
        }
        if !sample_rate.is_finite()
            || !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate)
        {
            return Err(AudioError::NotSupported(format!(
                "invalid sampleRate {sample_rate} (must be {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE})"
            )));
        }
        let bytes = number_of_channels
            .checked_mul(length)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| AudioError::QuotaExceeded("AudioBuffer byte size overflow".into()))?;
        if bytes > max_bytes {
            return Err(AudioError::QuotaExceeded(format!(
                "AudioBuffer size {bytes} exceeds limit {max_bytes}"
            )));
        }
        let channels = vec![vec![0.0f32; length]; number_of_channels];
        Ok(Self {
            sample_rate,
            length,
            channels,
        })
    }

    /// Wrap existing planar channels after validating invariants.
    pub fn from_planar(sample_rate: f32, channels: Vec<Vec<f32>>) -> Result<Self, AudioError> {
        if channels.is_empty() || channels.len() > MAX_CHANNELS {
            return Err(AudioError::NotSupported(format!(
                "invalid channel count {}",
                channels.len()
            )));
        }
        if !sample_rate.is_finite()
            || !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate)
        {
            return Err(AudioError::NotSupported(format!(
                "invalid sampleRate {sample_rate}"
            )));
        }
        let length = channels[0].len();
        if length == 0 {
            return Err(AudioError::NotSupported("empty AudioBuffer".into()));
        }
        for ch in &channels {
            if ch.len() != length {
                return Err(AudioError::InvalidState(
                    "mismatched planar channel lengths".into(),
                ));
            }
        }
        Ok(Self {
            sample_rate,
            length,
            channels,
        })
    }

    #[inline]
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    #[inline]
    pub fn length(&self) -> usize {
        self.length
    }

    #[inline]
    pub fn number_of_channels(&self) -> usize {
        self.channels.len()
    }

    #[inline]
    pub fn duration(&self) -> f64 {
        self.length as f64 / self.sample_rate as f64
    }

    #[inline]
    pub fn byte_size(&self) -> usize {
        self.channels.len() * self.length * std::mem::size_of::<f32>()
    }

    pub fn channel_data(&self, ch: usize) -> Result<&[f32], AudioError> {
        self.channels
            .get(ch)
            .map(Vec::as_slice)
            .ok_or_else(|| AudioError::IndexSize(format!("channel index {ch} out of range")))
    }

    pub fn channel_data_mut(&mut self, ch: usize) -> Result<&mut [f32], AudioError> {
        self.channels
            .get_mut(ch)
            .map(Vec::as_mut_slice)
            .ok_or_else(|| AudioError::IndexSize(format!("channel index {ch} out of range")))
    }

    pub fn copy_from_channel(
        &self,
        destination: &mut [f32],
        channel_number: usize,
        buffer_offset: usize,
    ) -> Result<(), AudioError> {
        let src = self.channel_data(channel_number)?;
        if buffer_offset >= src.len() {
            destination.fill(0.0);
            return Ok(());
        }
        let avail = src.len() - buffer_offset;
        let n = destination.len().min(avail);
        destination[..n].copy_from_slice(&src[buffer_offset..buffer_offset + n]);
        if n < destination.len() {
            destination[n..].fill(0.0);
        }
        Ok(())
    }

    pub fn copy_to_channel(
        &mut self,
        source: &[f32],
        channel_number: usize,
        buffer_offset: usize,
    ) -> Result<(), AudioError> {
        let dst = self.channel_data_mut(channel_number)?;
        if buffer_offset >= dst.len() {
            return Ok(());
        }
        let avail = dst.len() - buffer_offset;
        let n = source.len().min(avail);
        dst[buffer_offset..buffer_offset + n].copy_from_slice(&source[..n]);
        Ok(())
    }
}
