//! Brightness and white balance, from the raw means of each frame. No statistics unit of the hardware is used.
//!
//! The sensor's exposure does as much as it can, and a digital gain the rest. Red and blue get gains that make the
//! mean of the picture grey.

use crate::convert::{BayerOrder, Correction};
use crate::sensor::{EXPOSURE_MAX, EXPOSURE_MIN, START_EXPOSURE};

/// 1.0 for every gain here.
const ONE: u32 = 256;
/// The 10-bit mean of the corrected luma to aim at: 115 of 255.
const AIM: u32 = 115 * 4;
const MAX_GAIN: u32 = 4 * ONE;
/// For red and blue against green.
const BALANCE: [u32; 2] = [ONE * 3 / 4, ONE * 2];
/// Fraction bits of the means.
const FRACTION: u32 = 4;
/// Of the way to the wanted gain, each frame goes this part.
const PACE: i32 = 4;
/// So many frames from one look at the exposure to the next. How soon the sensor follows is not known.
const EXPOSURE_FRAMES: u8 = 5;

/// The raw levels of a frame, from one quad in 36: one line of quads in three, and in it one in twelve.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meter {
    /// Green counts two samples of each quad.
    sums: [u32; 3],
    quads: u32,
}

impl Meter {
    /// Adds the first two lines of `block`, raw lines `stride` bytes apart with one pixel in each halfword.
    pub fn add(&mut self, block: &[u8], stride: usize, bayer: BayerOrder) {
        const QUAD_BYTES: usize = 4;
        const STEP: usize = 12 * QUAD_BYTES;
        let Some((upper, lower)) = block.split_at_checked(stride) else { return };
        let red = bayer.red();
        for (upper, lower) in upper.chunks_exact(STEP).zip(lower.chunks_exact(STEP)) {
            let sample = |line: &[u8], at: usize| u32::from(u16::from_le_bytes([line[at], line[at + 1]]));
            let quad = [sample(upper, 0), sample(upper, 2), sample(lower, 0), sample(lower, 2)];
            self.sums[0] += quad[red];
            self.sums[1] += quad[red ^ 1] + quad[red ^ 2];
            self.sums[2] += quad[red ^ 3];
            self.quads += 1;
        }
    }

    /// The mean of each colour above its black level, with [`FRACTION`] bits, and never 0.
    fn means(&self, black: [u16; 3]) -> [u32; 3] {
        let quads = self.quads.max(1);
        let mean = |colour: usize, samples: u32| {
            let mean = (u64::from(self.sums[colour]) << FRACTION) / u64::from(quads * samples);
            (mean as u32).saturating_sub(u32::from(black[colour]) << FRACTION).max(1)
        };
        [mean(0, 1), mean(1, 2), mean(2, 1)]
    }
}

/// Follows the light from frame to frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoExposure {
    correction: Correction,
    exposure: u16,
    /// Frames until the next look at the exposure.
    rest: u8,
    /// It has seen a frame.
    has_gains: bool,
}

impl AutoExposure {
    pub const fn new(black: u16) -> Self {
        let correction = Correction { black: [black; 3], ..Correction::NONE };
        Self { correction, exposure: START_EXPOSURE, rest: EXPOSURE_FRAMES, has_gains: false }
    }

    /// For the next frame.
    pub fn correction(&self) -> Correction {
        self.correction
    }

    /// The lines that the sensor exposes for.
    pub fn exposure(&self) -> u16 {
        self.exposure
    }

    /// Whether [`Self::follow`] has seen a frame. Until then the correction is only a start.
    pub fn has_gains(&self) -> bool {
        self.has_gains
    }

    /// The sensor now exposes for `lines`: after a start, and after what [`Self::follow`] asked for was set.
    pub fn exposure_is(&mut self, lines: u16) {
        (self.exposure, self.rest) = (lines, EXPOSURE_FRAMES);
    }

    /// Takes in a frame's levels. Returns the exposure to set, if it should change. The first frame sets the gains,
    /// and each later one moves them part of the way.
    pub fn follow(&mut self, meter: &Meter) -> Option<u16> {
        let [red, green, blue] = meter.means(self.correction.black);
        let balance = |mean: u32| (green * ONE / mean).clamp(BALANCE[0], BALANCE[1]);
        let balance = [balance(red), ONE, balance(blue)];
        let luma = (77 * red * balance[0] / ONE + 150 * green + 29 * blue * balance[2] / ONE) / 256;
        // What the frame lacks, as a gain without limits.
        let lack = (AIM << FRACTION) * ONE / luma.max(1);
        let gain = lack.clamp(ONE, MAX_GAIN);
        for (now, balance) in self.correction.gain.iter_mut().zip(balance) {
            let wanted = (gain * balance / ONE) as i32;
            let step = wanted - i32::from(*now);
            *now = if self.has_gains { i32::from(*now) + step / PACE } else { wanted } as u16;
        }
        self.has_gains = true;

        self.rest = self.rest.saturating_sub(1);
        if self.rest > 0 {
            return None;
        }
        self.rest = EXPOSURE_FRAMES;
        let now = u32::from(self.exposure);
        // At most twice or half in one go, and nothing for less than an eighth.
        let wanted = (now * lack.clamp(ONE / 2, 2 * ONE) / ONE).clamp(EXPOSURE_MIN.into(), EXPOSURE_MAX.into());
        (wanted.abs_diff(now) > now / 8).then_some(wanted as u16)
    }
}
