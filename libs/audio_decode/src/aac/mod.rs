//! AAC-LC (ISO/IEC 14496-3 subpart 4) for one and two channels: raw access units, as MP4, fragmented
//! MP4 and HLS carry them, to interleaved `f32`.
//!
//! An access unit is read whole before anything of it is played, so a damaged one costs its own 1024
//! samples and leaves the stream as it was. Of a stream with spectral band replication or parametric
//! stereo this decodes the AAC-LC part.

mod channel;
mod config;
mod filterbank;
mod tables;
#[cfg(test)]
mod tests;
mod tools;
#[cfg(test)]
mod units;

pub use config::AacConfig;

use crate::mp3::bits::BitReader;
use crate::AudioError;
use channel::{Channel, Layout, Powers, INTENSITY, INTENSITY_OPPOSITE, MAX_BANDS};
use config::{Element, Program};
use filterbank::{Filterbank, Overlap, Windowed};
use tables::{RateBands, RATE_BANDS};
use tools::{join_stereo, shape_noise, substitute_noise, Noise, StereoMask};

/// Samples of each channel in an access unit.
pub const FRAME_SAMPLES: usize = 1024;

/// The highest level a unit may have by itself, and all the output: 12 dB over full scale.
const MAX_SAMPLE: f32 = 4.0;

/// A stream's decoder. It allocates when it opens and never again, besides the caller's output.
pub struct AacDecoder {
    config: AacConfig,
    rate: &'static RateBands,
    powers: Powers,
    noise: Noise,
    channels: Vec<Channel>,
    overlaps: Vec<Overlap>,
    bank: Filterbank,
    windowed: Vec<Windowed>,
}

impl AacDecoder {
    pub fn new(config: AacConfig) -> Self {
        let rate = &RATE_BANDS[config.band_index];
        let count = usize::from(config.channels());
        Self {
            config,
            rate,
            powers: Powers::new(),
            noise: Noise::new(),
            channels: (0..count).map(|_| Channel::new(rate)).collect(),
            overlaps: (0..count).map(|_| Overlap::new()).collect(),
            bank: Filterbank::new(),
            windowed: vec![[0.0; 2 * FRAME_SAMPLES]; count],
        }
    }

    pub fn config(&self) -> AacConfig {
        self.config
    }

    /// Forgets the unit before, as after a seek.
    pub fn reset(&mut self) {
        self.overlaps.fill_with(Overlap::new);
    }

    /// Decodes one access unit and appends its 1024 frames to `out`; an error appends nothing. The
    /// first unit after an open or a reset fades in, as it lacks the one it overlaps with.
    pub fn decode_into(&mut self, unit: &[u8], out: &mut Vec<f32>) -> Result<(), AudioError> {
        let mut noise = self.noise;
        self.read_unit(unit, &mut noise)?;
        for ((channel, overlap), windowed) in self.channels.iter_mut().zip(&self.overlaps).zip(&mut self.windowed) {
            shape_noise(channel, self.rate);
            self.bank.synthesize(&channel.layout, &channel.spectrum, overlap, windowed);
        }
        // Both halves, before the overlap: a unit is judged by what it holds itself, so that what is wrong
        // with it never comes out as the fault of the one after.
        if self.windowed.iter().flatten().any(|s| !(-MAX_SAMPLE..=MAX_SAMPLE).contains(s)) {
            return Err(AudioError::Corrupt("AAC sample level"));
        }
        // The unit is sound: from here on nothing fails, and only here does the stream's state change.
        self.noise = noise;
        for ((channel, overlap), windowed) in self.channels.iter().zip(&mut self.overlaps).zip(&mut self.windowed) {
            overlap.join(&channel.layout, windowed, MAX_SAMPLE);
        }
        out.reserve(FRAME_SAMPLES * self.windowed.len());
        match &self.windowed[..] {
            [left, right] => out.extend(left[..FRAME_SAMPLES].iter().zip(right).flat_map(|(&l, &r)| [l, r])),
            channels => out.extend(channels.iter().flat_map(|c| &c[..FRAME_SAMPLES])),
        }
        Ok(())
    }

    /// Reads a raw_data_block into the spectra of `channels`.
    fn read_unit(&mut self, unit: &[u8], noise: &mut Noise) -> Result<(), AudioError> {
        let mut r = BitReader::new(unit);
        let mut elements = self.config.program.elements();
        let mut filled = 0;
        loop {
            let element = r.read(3);
            if r.overran() {
                return Err(AudioError::Truncated);
            }
            match element {
                // Single channel and channel pair.
                0 | 1 => {
                    let found = Element { pair: element == 1, tag: r.read(4) as u8 };
                    if !elements.next().is_some_and(|wanted| self.config.program.admits(wanted, found)) {
                        return Err(AudioError::Corrupt("AAC unit with other channels than its stream"));
                    }
                    let next = filled..filled + 1 + element as usize;
                    filled = next.end;
                    match &mut self.channels[next] {
                        [channel] => read_single(&mut r, channel, self.rate, &self.powers, noise)?,
                        [left, right] => read_pair(&mut r, left, right, self.rate, &self.powers, noise)?,
                        _ => unreachable!("an element of one or two channels"),
                    }
                }
                2 => return Err(AudioError::Unsupported("AAC coupling channel")),
                3 => return Err(AudioError::Unsupported("AAC low frequency channel")),
                4 => {
                    r.skip(4);
                    let align = r.read(1) != 0;
                    let mut bytes = r.read(8) as usize;
                    if bytes == 255 { bytes += r.read(8) as usize; }
                    if align { r.seek(r.pos().next_multiple_of(8)); }
                    r.skip(8 * bytes);
                }
                5 => {
                    let program = Program::read(&mut r)?;
                    if self.config.program.tagged && program != self.config.program {
                        return Err(AudioError::Unsupported("AAC program change within a stream"));
                    }
                }
                6 => {
                    let mut bytes = r.read(4) as usize;
                    if bytes == 15 { bytes = 14 + r.read(8) as usize; }
                    r.skip(8 * bytes);
                }
                _ => break,
            }
        }
        if elements.next().is_none() { Ok(()) } else { Err(AudioError::Corrupt("AAC unit with fewer channels than its stream")) }
    }
}

fn read_single(r: &mut BitReader, channel: &mut Channel, rate: &RateBands, powers: &Powers, noise: &mut Noise) -> Result<(), AudioError> {
    channel.read(r, rate, None, powers)?;
    refuse_intensity(channel)?;
    substitute_noise(&mut [channel], &StereoMask::None, noise);
    Ok(())
}

fn read_pair(r: &mut BitReader, left: &mut Channel, right: &mut Channel, rate: &RateBands, powers: &Powers, noise: &mut Noise) -> Result<(), AudioError> {
    let (mut shared, mut mask) = (None, StereoMask::None);
    if r.read(1) != 0 {
        let layout = Layout::read(r, rate)?;
        shared = Some(layout);
        mask = match r.read(2) {
            0 => StereoMask::None,
            1 => {
                let mut bands = [false; MAX_BANDS];
                for band in &mut bands[..layout.groups * layout.bands] { *band = r.read_bit() != 0; }
                StereoMask::Bands(bands)
            }
            2 => StereoMask::All,
            _ => return Err(AudioError::Corrupt("AAC stereo mask")),
        };
    }
    left.read(r, rate, shared, powers)?;
    right.read(r, rate, shared, powers)?;
    refuse_intensity(left)?;
    substitute_noise(&mut [&mut *left, &mut *right], &mask, noise);
    join_stereo(left, right, &mask)
}

/// Only the right channel of a pair has another to copy.
fn refuse_intensity(channel: &Channel) -> Result<(), AudioError> {
    let layout = &channel.layout;
    if channel.books[..layout.groups * layout.bands].iter().any(|book| matches!(*book, INTENSITY | INTENSITY_OPPOSITE)) {
        return Err(AudioError::Corrupt("AAC intensity stereo without a left channel"));
    }
    Ok(())
}
