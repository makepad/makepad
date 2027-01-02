//! The inverse filterbank: IMDCT, window, overlap with the frame before.

use super::channel::{Layout, WindowSequence};
use crate::vorbis::mdct::Mdct;
use relax_attr::relax;
use std::f64::consts::PI;

const LONG: usize = 1024;
const SHORT: usize = 128;
/// The flat part on either side of a short slope in a long window.
const FLAT: usize = (LONG - SHORT) / 2;

/// The rising halves of a shape's long and short window. The falling ones mirror them.
struct Slopes {
    long: Vec<f32>,
    short: Vec<f32>,
}

/// What every channel of a stream shares.
pub(super) struct Filterbank {
    long: Mdct,
    short: Mdct,
    sine: Slopes,
    kaiser: Slopes,
    block: Box<[f32; 2 * SHORT]>,
}

/// A frame's 2048 windowed samples: the first half completes the frame before, the second is for the next.
pub(super) type Windowed = [f32; 2 * LONG];

/// What a channel keeps from frame to frame.
pub(super) struct Overlap {
    tail: Box<[f32; LONG]>,
    /// The shape of the last frame's window, which the next one's first half takes.
    kaiser: bool,
}

impl Overlap {
    pub(super) fn new() -> Self {
        Self { tail: Box::new([0.0; LONG]), kaiser: false }
    }

    /// Completes the frame's first half, which becomes its samples, and keeps the second. Samples stay
    /// within `limit`.
    pub(super) fn join(&mut self, layout: &Layout, time: &mut Windowed, limit: f32) {
        let (head, tail) = time.split_at_mut(LONG);
        for (t, last) in head.iter_mut().zip(&*self.tail) { *t = (*t + last).clamp(-limit, limit); }
        self.tail.copy_from_slice(tail);
        self.kaiser = layout.kaiser;
    }
}

impl Filterbank {
    pub(super) fn new() -> Self {
        Self {
            long: Mdct::new(2 * LONG),
            short: Mdct::new(2 * SHORT),
            sine: Slopes { long: sine(LONG), short: sine(SHORT) },
            kaiser: Slopes { long: kaiser(LONG, 4.0), short: kaiser(SHORT, 6.0) },
            block: Box::new([0.0; 2 * SHORT]),
        }
    }

    /// One frame of a channel, with full scale at 1. `overlap` is that of the frame before, which
    /// [`Overlap::join`] adds once the whole unit has proved sound.
    #[relax(O3, always)]
    pub(super) fn synthesize(&mut self, layout: &Layout, spectrum: &[f32; LONG], overlap: &Overlap, time: &mut Windowed) {
        // The standard's samples are 16-bit integers in size.
        const FULL_SCALE: f32 = 32_768.0;
        let Self { long, short, sine, kaiser, block } = self;
        let shape = |is_kaiser| if is_kaiser { &*kaiser } else { &*sine };
        let (rise, fall) = (shape(overlap.kaiser), shape(layout.kaiser));
        if layout.sequence == WindowSequence::EightShort {
            time.fill(0.0);
            for (i, lines) in spectrum.chunks_exact(SHORT).enumerate() {
                short.imdct(lines, &mut block[..]);
                let (head, tail) = block.split_at_mut(SHORT);
                window(head, &if i == 0 { rise } else { fall }.short);
                window_reversed(tail, &fall.short);
                for (t, b) in time[FLAT + i * SHORT..].iter_mut().zip(block.iter()) { *t += b / (SHORT as f32 * FULL_SCALE); }
            }
        } else {
            long.imdct(spectrum, &mut time[..]);
            let (head, tail) = time.split_at_mut(LONG);
            if layout.sequence == WindowSequence::Stop {
                head[..FLAT].fill(0.0);
                window(&mut head[FLAT..FLAT + SHORT], &rise.short);
            } else {
                window(head, &rise.long);
            }
            if layout.sequence == WindowSequence::Start {
                window_reversed(&mut tail[FLAT..FLAT + SHORT], &fall.short);
                tail[FLAT + SHORT..].fill(0.0);
            } else {
                window_reversed(tail, &fall.long);
            }
            for t in time.iter_mut() { *t /= LONG as f32 * FULL_SCALE; }
        }
    }
}

fn window(samples: &mut [f32], slope: &[f32]) {
    for (s, w) in samples.iter_mut().zip(slope) { *s *= w; }
}

fn window_reversed(samples: &mut [f32], slope: &[f32]) {
    for (s, w) in samples.iter_mut().zip(slope.iter().rev()) { *s *= w; }
}

fn sine(half: usize) -> Vec<f32> {
    (0..half).map(|n| (PI / (2 * half) as f64 * (n as f64 + 0.5)).sin() as f32).collect()
}

/// The Kaiser-Bessel derived slope: the square root of a Kaiser window's running sum.
fn kaiser(half: usize, alpha: f64) -> Vec<f32> {
    let kernel: Vec<f64> = (0..=half)
        .map(|n| {
            let x = 2.0 * n as f64 / half as f64 - 1.0;
            bessel_i0(PI * alpha * (1.0 - x * x).max(0.0).sqrt())
        })
        .collect();
    let total: f64 = kernel.iter().sum();
    kernel[..half]
        .iter()
        .scan(0.0, |sum, k| {
            *sum += k;
            Some((*sum / total).sqrt() as f32)
        })
        .collect()
}

/// The modified Bessel function of the first kind and order zero, by its power series.
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    while term > sum * 1e-17 {
        term *= (x / (2.0 * k)).powi(2);
        sum += term;
        k += 1.0;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slopes_reconstruct_what_overlaps() {
        let bank = Filterbank::new();
        for slope in [&bank.sine.long, &bank.sine.short, &bank.kaiser.long, &bank.kaiser.short] {
            for (a, b) in slope.iter().zip(slope.iter().rev()) { assert!((a * a + b * b - 1.0).abs() < 1e-6); }
            assert!(slope.windows(2).all(|w| w[0] < w[1] || w[1] > 0.999_999));
        }
    }
}
