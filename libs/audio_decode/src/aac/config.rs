//! AudioSpecificConfig and program_config_element.

use crate::mp3::bits::BitReader;
use crate::AudioError;

pub(super) const SAMPLE_RATES: [u32; 13] =
    [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];

/// Audio object types.
const AAC_LC: u32 = 2;
const SBR: u32 = 5;
const PS: u32 = 29;

/// What an MP4's AudioSpecificConfig says of an AAC-LC stream of one or two channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacConfig {
    sample_rate: u32,
    /// The row of the band tables for this rate.
    pub(super) band_index: usize,
    pub(super) program: Program,
}

/// single_channel_element or channel_pair_element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Element {
    pub pair: bool,
    pub tag: u8,
}

/// The elements of every access unit, in the order of their channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Program {
    first: Element,
    /// The right channel of two single ones.
    second: Option<Element>,
    /// A program_config_element gave the tags. A channel configuration leaves them open.
    pub tagged: bool,
}

impl Program {
    pub(super) fn elements(&self) -> impl Iterator<Item = Element> {
        [Some(self.first), self.second].into_iter().flatten()
    }

    pub(super) fn admits(&self, wanted: Element, found: Element) -> bool {
        found.pair == wanted.pair && (!self.tagged || found.tag == wanted.tag)
    }

    pub(super) fn channels(&self) -> u8 {
        self.elements().map(|e| 1 + u8::from(e.pair)).sum()
    }

    /// Reads a program_config_element after its ID. Of its layouts this takes one front channel, one
    /// front pair, and two single front channels, left and right.
    pub(super) fn read(r: &mut BitReader) -> Result<Self, AudioError> {
        // Its tag, profile and sampling frequency index: the AudioSpecificConfig says what the stream is.
        r.skip(4 + 2 + 4);
        let [front, side, back, lfe, data, coupling] = [4, 4, 4, 2, 3, 4].map(|bits| r.read(bits));
        // Mono, stereo and matrix mixdown.
        for bits in [4, 4, 3] {
            if r.read(1) != 0 {
                r.skip(bits);
            }
        }
        let mut elements = [None; 2];
        for i in 0..front + side + back {
            let element = Element { pair: r.read(1) != 0, tag: r.read(4) as u8 };
            if let Some(slot) = elements.get_mut(i as usize) { *slot = Some(element); }
        }
        r.skip((4 * (lfe + data) + 5 * coupling) as usize);
        r.seek(r.pos().next_multiple_of(8));
        let comment = r.read(8) as usize;
        r.skip(8 * comment);
        if r.overran() {
            return Err(AudioError::Truncated);
        }
        match elements {
            [Some(first), second] if (front, side, back, lfe) == (1 + u32::from(second.is_some()), 0, 0, 0)
                && second.is_none_or(|second| !first.pair && !second.pair && first.tag != second.tag) =>
                Ok(Self { first, second, tagged: true }),
            _ => Err(AudioError::Unsupported("AAC program other than front mono or stereo")),
        }
    }
}

impl AacConfig {
    /// The rate of the AAC-LC stream. Spectral band replication, which this decoder leaves out, would
    /// double it.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u8 {
        self.program.channels()
    }

    /// Reads a config. One that wraps AAC-LC in spectral band replication or parametric stereo gives
    /// the AAC-LC stream inside, which is complete in itself.
    pub fn parse(config: &[u8]) -> Result<Self, AudioError> {
        let mut r = BitReader::new(config);
        let mut object = read_object_type(&mut r);
        let (sample_rate, band_index) = read_rate(&mut r)?;
        let layout = r.read(4);
        if matches!(object, SBR | PS) {
            read_rate(&mut r)?;
            object = read_object_type(&mut r);
        }
        if r.overran() {
            return Err(AudioError::Truncated);
        }
        if object != AAC_LC {
            return Err(AudioError::Unsupported("AAC object type other than LC"));
        }
        if r.read(1) != 0 {
            return Err(AudioError::Unsupported("AAC frames of 960 samples"));
        }
        if r.read(1) != 0 {
            r.skip(14); // the core coder's delay
        }
        let extended = r.read(1) != 0;
        let program = match layout {
            0 => Program::read(&mut r)?,
            1 | 2 => Program { first: Element { pair: layout == 2, tag: 0 }, second: None, tagged: false },
            _ => return Err(AudioError::Unsupported("AAC with more than two channels")),
        };
        if extended {
            r.skip(1); // extensionFlag3, all that LC has of the extension
        }
        if r.overran() {
            return Err(AudioError::Truncated);
        }
        Ok(Self { sample_rate, band_index, program })
    }
}

fn read_object_type(r: &mut BitReader) -> u32 {
    match r.read(5) {
        31 => 32 + r.read(6),
        object => object,
    }
}

/// A sampling rate and its row of the band tables.
fn read_rate(r: &mut BitReader) -> Result<(u32, usize), AudioError> {
    let index = r.read(4) as usize;
    if index != 15 {
        let &rate = SAMPLE_RATES.get(index).ok_or(AudioError::BadHeader("AAC sampling frequency index"))?;
        return Ok((rate, index));
    }
    let rate = r.read(24);
    // The table's own range. A rate far below it has a second of sound in every few samples, which a
    // caller that resamples pays for in memory.
    if !(7_350..=96_000).contains(&rate) {
        return Err(AudioError::BadHeader("AAC sampling rate"));
    }
    // A rate outside the table takes the bands of the one around it.
    const LOWEST: [u32; 11] = [92_017, 75_132, 55_426, 46_009, 37_566, 27_713, 23_004, 18_783, 13_856, 11_502, 9_391];
    Ok((rate, LOWEST.iter().position(|&lowest| rate >= lowest).unwrap_or(LOWEST.len())))
}
