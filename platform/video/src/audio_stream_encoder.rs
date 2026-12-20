//! AAC-LC encoding for packet streams on a codec worker.

use crate::{audio_stream_decoder::AAC_RATES, VideoFileError};

/// Interleaved float PCM to raw MPEG-4 AAC access units, 1024 frames per unit.
/// The encoder may retain input for look-ahead until the next push or flush.
pub struct AacStreamEncoder {
    encoder: backend::Encoder,
    channels: usize,
    config: [u8; 2],
    ended: bool,
}

impl AacStreamEncoder {
    /// Rates are in Hz and bitrates in bits per second. Supports mono and stereo.
    pub fn new(rate: u32, channels: u32, bitrate: u32) -> Result<Self, VideoFileError> {
        let index = AAC_RATES.iter().position(|&r| r == rate).ok_or_else(|| VideoFileError::new("unsupported AAC rate"))? as u8;
        if !(1..=2).contains(&channels) || bitrate == 0 || bitrate > i32::MAX as u32 {
            return Err(VideoFileError::new("unsupported AAC channel count or bitrate"));
        }
        let config = [0x10 | (index >> 1), (index << 7) | ((channels as u8) << 3)];
        let encoder = backend::Encoder::new(rate, channels, bitrate)?;
        Ok(Self { encoder, channels: channels as usize, config, ended: false })
    }

    /// Decoder configuration to accompany raw packets in MP4 or WebCodecs.
    pub fn audio_specific_config(&self) -> [u8; 2] { self.config }

    pub fn push(&mut self, pcm: &[f32]) -> Result<Vec<Vec<u8>>, VideoFileError> {
        if self.ended { return Err(VideoFileError::new("PCM after AAC end of stream")); }
        if pcm.len() % self.channels != 0 || pcm.iter().any(|x| !x.is_finite()) {
            return Err(VideoFileError::new("invalid interleaved AAC input"));
        }
        if pcm.is_empty() { return Ok(Vec::new()); }
        self.encoder.fill(Some(pcm))
    }

    /// End the stream and drain delayed packets.
    pub fn flush(&mut self) -> Result<Vec<Vec<u8>>, VideoFileError> {
        if self.ended { return Ok(Vec::new()); }
        self.ended = true;
        self.encoder.fill(None)
    }
}

#[cfg(all(target_os = "linux", not(makepad_os)))]
#[path = "linux_audio_stream_encoder.rs"]
mod backend;

#[cfg(all(target_os = "macos", not(makepad_os)))]
#[path = "apple_audio_stream_encoder.rs"]
mod backend;

#[cfg(not(all(any(target_os = "macos", target_os = "linux"), not(makepad_os))))]
mod backend {
    use super::*;

    pub(super) struct Encoder;

    impl Encoder {
        pub fn new(_: u32, _: u32, _: u32) -> Result<Self, VideoFileError> {
            Err(VideoFileError::new("AAC encoding unavailable on this platform"))
        }
        pub fn fill(&mut self, _: Option<&[f32]>) -> Result<Vec<Vec<u8>>, VideoFileError> {
            Err(VideoFileError::new("AAC encoding unavailable on this platform"))
        }
    }
}
