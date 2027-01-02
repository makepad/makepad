//! What turns the dequantized lines into spectra: stereo coding, noise substitution, TNS.

use super::channel::{quarter_power, Channel, TnsFilter, INTENSITY, INTENSITY_OPPOSITE, MAX_BANDS, NOISE};
use super::tables::RateBands;
use crate::AudioError;
use relax_attr::relax;

/// ms_mask_present and the bands it marks.
#[derive(Clone, Copy)]
pub(super) enum StereoMask {
    None,
    Bands([bool; MAX_BANDS]),
    All,
}

impl StereoMask {
    fn band(&self, at: usize) -> bool {
        match self {
            Self::None => false,
            Self::Bands(bands) => bands[at],
            Self::All => true,
        }
    }
}

/// Fills in the noise bands of one channel, or of a pair, whose marked bands share their noise.
pub(super) fn substitute_noise(channels: &mut [&mut Channel], mask: &StereoMask, noise: &mut Noise) {
    for c in 0..channels.len() {
        let layout = channels[c].layout;
        for (group, (first, windows)) in layout.group_spans().enumerate() {
            for band in 0..layout.bands {
                let at = group * layout.bands + band;
                if channels[c].books[at] != NOISE { continue; }
                let shared = c == 1 && mask.band(at) && channels[0].books[at] == NOISE;
                for window in first..first + windows {
                    let lines = layout.lines(window, band);
                    if shared {
                        let ratio = quarter_power(channels[1].scales[at] - channels[0].scales[at]);
                        let [left, right] = channels else { unreachable!("a second channel") };
                        for (r, &l) in right.spectrum[lines.clone()].iter_mut().zip(&left.spectrum[lines]) { *r = l * ratio; }
                    } else {
                        let gain = quarter_power(channels[c].scales[at]);
                        noise.fill(&mut channels[c].spectrum[lines], gain);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Noise(u32);

impl Noise {
    pub(super) fn new() -> Self {
        Self(0x1f2e_3d4c)
    }

    /// Random lines whose squares add up to the square of `gain`.
    fn fill(&mut self, lines: &mut [f32], gain: f32) {
        let mut energy = 0.0;
        for line in lines.iter_mut() {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *line = (self.0 as i32 >> 8) as f32;
            energy += *line * *line;
        }
        // No run of a band's length of this generator is all zeros.
        let scale = gain / energy.sqrt().max(1.0);
        for line in lines { *line *= scale; }
    }
}

/// Mid and side to left and right, then the right channel's intensity bands from the left.
#[relax(O3, always)]
pub(super) fn join_stereo(left: &mut Channel, right: &mut Channel, mask: &StereoMask) -> Result<(), AudioError> {
    let layout = right.layout;
    let same_cut = left.layout.same_cut(&layout);
    for (group, (first, windows)) in layout.group_spans().enumerate() {
        for band in 0..layout.bands {
            let at = group * layout.bands + band;
            let book = right.books[at];
            if matches!(book, INTENSITY | INTENSITY_OPPOSITE) {
                if !same_cut {
                    return Err(AudioError::Corrupt("AAC intensity stereo between different windows"));
                }
                // A mask of single bands turns the phase around.
                let marked = matches!(mask, StereoMask::Bands(bands) if bands[at]);
                let gain = quarter_power(-right.scales[at]) * if (book == INTENSITY) != marked { 1.0 } else { -1.0 };
                for window in first..first + windows {
                    let lines = layout.lines(window, band);
                    for (r, &l) in right.spectrum[lines.clone()].iter_mut().zip(&left.spectrum[lines]) { *r = l * gain; }
                }
            } else if mask.band(at) && book != NOISE && left.books[at] != NOISE {
                for window in first..first + windows {
                    let lines = layout.lines(window, band);
                    for (l, r) in left.spectrum[lines.clone()].iter_mut().zip(&mut right.spectrum[lines]) {
                        (*l, *r) = (*l + *r, *l - *r);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Runs the channel's TNS filters over its spectrum.
#[relax(O3, always)]
pub(super) fn shape_noise(channel: &mut Channel, rate: &RateBands) {
    let layout = channel.layout;
    let size = layout.window_lines();
    let highest = layout.bands.min(if size == 128 { rate.tns_short } else { rate.tns_long });
    for (window, filters) in channel.spectrum.chunks_exact_mut(size).zip(&channel.tns) {
        let mut top = layout.edges.len() - 1;
        for filter in filters {
            let bottom = top.saturating_sub(filter.bands);
            let edge = |band: usize| usize::from(layout.edges[band.min(highest)]);
            let lines = &mut window[edge(bottom)..edge(top)];
            top = bottom;
            if filter.order != 0 { all_pole(lines, filter); }
        }
    }
}

/// Double precision: a resonant filter multiplies its own rounding errors.
fn all_pole(lines: &mut [f32], filter: &TnsFilter) {
    let order = filter.order;
    // The reflection coefficients as a direct form filter, one order after the other.
    let mut a = [0.0f64; 12];
    for (m, &k) in filter.reflection[..order].iter().enumerate() {
        let shorter = a;
        for i in 0..m { a[i] += k * shorter[m - 1 - i]; }
        a[m] = k;
    }
    let mut past = [0.0f64; 12];
    let mut step = |line: &mut f32| {
        let y = f64::from(*line) - a[..order].iter().zip(&past).map(|(a, y)| a * y).sum::<f64>();
        past.copy_within(..order - 1, 1);
        past[0] = y;
        *line = y as f32;
    };
    if filter.downward { lines.iter_mut().rev().for_each(&mut step) } else { lines.iter_mut().for_each(&mut step) }
}
