//! Where a sound comes from, heard by two microphones: GCC-PHAT, the
//! cross-correlation of the two channels with their spectrum flattened.
//!
//! On a robot's face the microphones are a few centimetres apart, so at 16 kHz
//! the whole field of view spans about two samples of delay. The correlation
//! peak is therefore refined on the cross-spectrum, between samples.

#![forbid(unsafe_code)]

use std::f32::consts::TAU;
use std::sync::OnceLock;

/// The most samples one estimate reads (42 ms at 48 kHz); of a longer frame,
/// the latest.
pub const DOA_MAX_FRAME: usize = 2048;

const SPEED_OF_SOUND_M_S: f32 = 343.0;
/// Shorter frames have too few frequencies to tell a source from noise.
const MIN_FRAME: usize = 64;
/// Below this variance (-80 dBFS) a channel counts as silent.
const SILENCE: f32 = 1e-8;
/// Rumble and mains hum turn too slowly to tell a direction.
const LOW_CUT_HZ: f32 = 100.0;
/// Frequencies this far (40 dB) under the strongest are left out, or the
/// flattening would raise them towards its level.
const BIN_FLOOR: f32 = 1e-4;
/// Unrelated channels correlate this many standard deviations of a random sum
/// in about one frame out of ten thousand.
const NOISE_SIGMAS: f32 = 5.0;
/// A correlation this high counts even when few frequencies carry it.
const SURE_CONFIDENCE: f32 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DoaEstimate {
    /// 0 is straight ahead, positive towards the right microphone,
    /// `-PI/2..=PI/2`. Two microphones cannot tell front from back.
    pub azimuth_rad: f32,
    /// How much later the left microphone hears the source, at most the time
    /// sound takes between the microphones.
    pub lag_samples: f32,
    /// The normalized correlation peak: 1.0 when every frequency agrees on
    /// the delay. Echoes and noise lower it.
    pub confidence: f32,
}

type Complex = [f32; 2];

fn times(a: Complex, b: Complex) -> Complex {
    [a[0] * b[0] - a[1] * b[1], a[0] * b[1] + a[1] * b[0]]
}

/// `e^(-i TAU k / DOA_MAX_FRAME)`
fn twiddles() -> &'static [Complex; DOA_MAX_FRAME / 2] {
    static TABLE: OnceLock<[Complex; DOA_MAX_FRAME / 2]> = OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|k| {
            let (sin, cos) = (-std::f64::consts::TAU * k as f64 / DOA_MAX_FRAME as f64).sin_cos();
            [cos as f32, sin as f32]
        })
    })
}

/// In-place forward transform of a power-of-two length up to [`DOA_MAX_FRAME`].
fn fft(x: &mut [Complex]) {
    let bits = x.len().trailing_zeros();
    for i in 0..x.len() {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if i < j {
            x.swap(i, j);
        }
    }
    let table = twiddles();
    let mut half = 1;
    while half < x.len() {
        let step = DOA_MAX_FRAME / (2 * half);
        for block in x.chunks_exact_mut(2 * half) {
            let (low, high) = block.split_at_mut(half);
            for (k, (a, b)) in low.iter_mut().zip(high).enumerate() {
                let turned = times(*b, table[k * step]);
                *b = [a[0] - turned[0], a[1] - turned[1]];
                *a = [a[0] + turned[0], a[1] + turned[1]];
            }
        }
        half *= 2;
    }
}

/// The direction of the loudest source in one stereo frame (20-40 ms works
/// well), or `None` for silence, unrelated channels, a delay the spacing does
/// not allow, or unusable input.
///
/// `mic_spacing_m` is the distance between the microphones. Allocates nothing.
pub fn estimate_azimuth_rad(left: &[f32], right: &[f32], sample_rate_hz: u32, mic_spacing_m: f32) -> Option<DoaEstimate> {
    let n = left.len();
    if n != right.len() || n < MIN_FRAME || sample_rate_hz == 0 || !mic_spacing_m.is_finite() || mic_spacing_m <= 0.0 {
        return None;
    }
    let recent = n.saturating_sub(DOA_MAX_FRAME);
    let (left, right) = (&left[recent..], &right[recent..]);
    let n = left.len();
    // A constant offset is no sound, and both channels having one would agree
    // on a source straight ahead.
    let offset = |x: &[f32]| (x.iter().map(|&x| x as f64).sum::<f64>() / n as f64) as f32;
    let (left_offset, right_offset) = (offset(left), offset(right));
    let audible = |x: &[f32], offset: f32| {
        let power = x.iter().map(|x| (x - offset) * (x - offset)).sum::<f32>() / n as f32;
        power.is_finite() && power > SILENCE
    };
    if !audible(left, left_offset) || !audible(right, right_offset) {
        return None;
    }
    let size = n.next_power_of_two();
    let half = size / 2;
    let low_bin = ((LOW_CUT_HZ * size as f32 / sample_rate_hz as f32).ceil() as usize).max(1);
    let max_lag = mic_spacing_m / SPEED_OF_SOUND_M_S * sample_rate_hz as f32;
    if low_bin >= half || max_lag == 0.0 || max_lag >= (half - 1) as f32 {
        return None;
    }

    // Both real channels go through one complex transform. The Hann window
    // keeps a tone's energy in its own bins.
    let mut buffer = [[0.0; 2]; DOA_MAX_FRAME];
    let spectrum = &mut buffer[..size];
    let (turn_sin, turn_cos) = (TAU / n as f32).sin_cos();
    let mut phase = [1.0, 0.0];
    for ((x, &l), &r) in spectrum.iter_mut().zip(left).zip(right) {
        let hann = 0.5 - 0.5 * phase[0];
        *x = [(l - left_offset) * hann, (r - right_offset) * hann];
        phase = times(phase, [turn_cos, turn_sin]);
    }
    fft(spectrum);

    // The cross-spectrum L * conj(R), in place over the lower half.
    let mut strongest = 0.0f32;
    for k in low_bin..half {
        let (a, b) = (spectrum[k], spectrum[size - k]);
        let l = [a[0] + b[0], a[1] - b[1]];
        let r = [a[1] + b[1], b[0] - a[0]];
        spectrum[k] = times(l, [r[0], -r[1]]);
        strongest = strongest.max(spectrum[k][0].abs().max(spectrum[k][1].abs()));
    }
    if strongest <= 0.0 || !strongest.is_finite() {
        return None;
    }
    // Each frequency keeps the fourth root of its magnitude. Flat weights
    // would let the skirts of a tone, which share its phase, pull the peak.
    let (mut weights, mut squares) = (0.0f32, 0.0f32);
    for bin in &mut spectrum[low_bin..half] {
        // Scaled first: squares of a quiet frame would underflow.
        let [re, im] = bin.map(|x| x / strongest);
        let magnitude = (re * re + im * im).sqrt();
        *bin = if magnitude > BIN_FLOOR {
            let weight = magnitude.sqrt().sqrt();
            weights += weight;
            squares += weight * weight;
            [re, im].map(|x| x * weight / magnitude)
        } else {
            [0.0; 2]
        };
    }
    if weights == 0.0 {
        return None;
    }
    let bins = &spectrum[low_bin..half];

    // Find the best half-sample step, then close in on the peak by halving
    // the interval on the sign of the slope.
    let steps = (2.0 * max_lag).ceil() as i32 + 1;
    let mut best = (f32::NEG_INFINITY, 0.0);
    for step in -steps..=steps {
        let lag = step as f32 * 0.5;
        let (value, _) = correlation(bins, low_bin, size, lag);
        if value > best.0 {
            best = (value, lag);
        }
    }
    let (mut from, mut to) = (best.1 - 0.5, best.1 + 0.5);
    for _ in 0..10 {
        let middle = 0.5 * (from + to);
        if correlation(bins, low_bin, size, middle).1 > 0.0 {
            from = middle;
        } else {
            to = middle;
        }
    }
    let lag = 0.5 * (from + to);
    let confidence = (correlation(bins, low_bin, size, lag).0 / weights).clamp(0.0, 1.0);

    // Zero padding and the window leave this many independent frequencies.
    let independent = (weights * weights / squares * n as f32 / size as f32 / 1.5).max(1.0);
    let chance = NOISE_SIGMAS * (0.5 / independent).sqrt();
    if confidence < chance.min(SURE_CONFIDENCE) {
        return None;
    }
    // A little past the end is measurement error of a source at the side.
    if lag.abs() > 1.05 * max_lag + 0.1 {
        return None;
    }
    let lag = lag.clamp(-max_lag, max_lag);
    Some(DoaEstimate { azimuth_rad: (lag / max_lag).asin(), lag_samples: lag, confidence })
}

/// The correlation at a fractional `lag` and its slope (up to a positive
/// factor), summed over the weighted cross-spectrum `bins` starting at `low_bin`.
fn correlation(bins: &[Complex], low_bin: usize, size: usize, lag: f32) -> (f32, f32) {
    let step = TAU * lag / size as f32;
    // Four phases a bin apart, each turned by four bins, vectorize the sum.
    let phase = |bin: usize| {
        let (sin, cos) = ((step * bin as f32) % TAU).sin_cos();
        [cos, sin]
    };
    let mut phases: [Complex; 4] = std::array::from_fn(|i| phase(low_bin + i));
    let turn = phase(4);
    let (mut value, mut slope) = ([0.0f32; 4], [0.0f32; 4]);
    for (block, bins) in bins.chunks(4).enumerate() {
        for (i, bin) in bins.iter().enumerate() {
            let turned = times(*bin, phases[i]);
            value[i] += turned[0];
            slope[i] -= turned[1] * (low_bin + block * 4 + i) as f32;
            phases[i] = times(phases[i], turn);
        }
    }
    (value.iter().sum(), slope.iter().sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPACING: f32 = 0.05;

    struct Noise(u32);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            self.0 as f32 / u32::MAX as f32 * 2.0 - 1.0
        }
    }

    /// Tones `(Hz, phase)` reaching the two microphones from `azimuth_deg`.
    fn stereo(tones: &[(f32, f32)], azimuth_deg: f32, rate: u32, len: usize) -> [Vec<f32>; 2] {
        let delay = SPACING / SPEED_OF_SOUND_M_S * azimuth_deg.to_radians().sin();
        [0.5 * delay, -0.5 * delay].map(|delay| {
            (0..len)
                .map(|i| {
                    let t = i as f32 / rate as f32 - delay;
                    tones.iter().map(|&(hz, phase)| (TAU * (hz * t) + phase).sin()).sum::<f32>() * 0.2 / tones.len() as f32
                })
                .collect()
        })
    }

    #[test]
    fn azimuths_are_found_within_three_degrees() {
        let mut noise = Noise(7);
        let broadband: Vec<_> = (0..150).map(|i| (150.0 + 45.0 * i as f32 + 20.0 * noise.next(), 3.0 * noise.next())).collect();
        for tones in [&broadband[..], &[(1000.0, 0.4)]] {
            for (rate, len) in [(16_000, 320), (16_000, 640), (48_000, 960), (48_000, 1920)] {
                for azimuth in [-60.0f32, -30.0, 0.0, 30.0, 60.0] {
                    let [mut left, mut right] = stereo(tones, azimuth, rate, len);
                    // Independent microphone noise, 40 dB down.
                    for x in left.iter_mut().chain(&mut right) {
                        *x += 2e-4 * noise.next();
                    }
                    let found = estimate_azimuth_rad(&left, &right, rate, SPACING).expect("a clear source");
                    let error = found.azimuth_rad.to_degrees() - azimuth;
                    assert!(error.abs() < 3.0, "{} tones, {rate} Hz, {len}: {azimuth} came out {error} off", tones.len());
                    assert!((0.5..=1.0).contains(&found.confidence), "{found:?}");
                    assert_eq!(found.lag_samples > 0.0, found.azimuth_rad > 0.0);
                }
            }
        }
    }

    #[test]
    fn silence_unrelated_channels_and_bad_input_have_no_direction() {
        let mut noise = Noise(3);
        for len in [320, 640] {
            for _ in 0..200 {
                let mut channel = || (0..len).map(|_| 0.1 * noise.next()).collect::<Vec<_>>();
                assert_eq!(estimate_azimuth_rad(&channel(), &channel(), 16_000, SPACING), None);
            }
        }
        let [left, right] = stereo(&[(900.0, 0.0)], 20.0, 16_000, 320);
        let quiet = vec![0.0; 320];
        assert_eq!(estimate_azimuth_rad(&quiet, &quiet, 16_000, SPACING), None);
        assert_eq!(estimate_azimuth_rad(&left, &quiet, 16_000, SPACING), None);
        assert_eq!(estimate_azimuth_rad(&left, &right[1..], 16_000, SPACING), None);
        assert_eq!(estimate_azimuth_rad(&[], &[], 16_000, SPACING), None);
        assert_eq!(estimate_azimuth_rad(&left, &right, 0, SPACING), None);
        // At 200 Hz and below nothing lies between the low cut and Nyquist.
        for rate in [1, 100, 200] {
            assert_eq!(estimate_azimuth_rad(&left, &right, rate, SPACING), None);
        }
        // 1e-45 is a positive spacing whose delay rounds to zero samples.
        for spacing in [0.0, -1.0, f32::NAN, f32::INFINITY, 1e6, 1e-45] {
            assert_eq!(estimate_azimuth_rad(&left, &right, 16_000, spacing), None);
        }
        let mut broken = left.clone();
        broken[5] = f32::NAN;
        assert_eq!(estimate_azimuth_rad(&broken, &right, 16_000, SPACING), None);
        // Five samples of delay cannot come from microphones 5 cm apart.
        let source: Vec<f32> = (0..325).map(|_| 0.1 * noise.next()).collect();
        assert_eq!(estimate_azimuth_rad(&source[..320], &source[5..], 16_000, SPACING), None);
    }

    #[test]
    fn a_constant_offset_is_not_a_source() {
        for offset in [0.001f32, -0.3, 0.9] {
            for len in [320, 640, 5000] {
                let constant = vec![offset; len];
                assert_eq!(estimate_azimuth_rad(&constant, &constant, 16_000, SPACING), None);
            }
        }
        // Nor does it pull a real source towards the middle.
        let [mut left, mut right] = stereo(&[(700.0, 0.0), (1900.0, 1.0)], 40.0, 16_000, 640);
        for x in left.iter_mut().chain(&mut right) {
            *x += 0.5;
        }
        let found = estimate_azimuth_rad(&left, &right, 16_000, SPACING).unwrap();
        assert!((found.azimuth_rad.to_degrees() - 40.0).abs() < 3.0, "{found:?}");
    }

    #[test]
    fn a_lag_just_past_the_end_is_the_end() {
        let broadband: Vec<_> = (0..150).map(|i| (150.0 + 45.0 * i as f32, i as f32)).collect();
        for side in [-90.0f32, 90.0] {
            // The microphones are 3% further apart than claimed.
            let [left, right] = stereo(&broadband, side, 48_000, 1920);
            let claimed = SPACING / 1.03;
            let max_lag = claimed / SPEED_OF_SOUND_M_S * 48_000.0;
            let found = estimate_azimuth_rad(&left, &right, 48_000, claimed).unwrap();
            assert_eq!(found.lag_samples, max_lag.copysign(side));
            assert!((found.azimuth_rad.to_degrees() - side).abs() < 1e-3, "{found:?}");
        }
    }

    #[test]
    fn an_estimate_allocates_nothing() {
        let [left, right] = stereo(&[(700.0, 0.0), (1900.0, 1.0)], 40.0, 16_000, 640);
        let mut found = None;
        let allocations = crate::test_alloc::measured(|| found = estimate_azimuth_rad(&left, &right, 16_000, SPACING));
        assert_eq!(allocations, 0);
        assert!(found.is_some());
    }
}
