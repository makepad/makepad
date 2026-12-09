//! Small rational polyphase resampler (windowed-sinc) for feeding platform
//! AAC encoders: the Windows Media Foundation AAC MFT only accepts 44.1/48 kHz
//! PCM, while e.g. the MiniMax H3 audio VAE emits 32 kHz — a clean 2:3
//! upsample. Linear interpolation is deliberately avoided (audible imaging);
//! this is a proper lowpass-interpolating kernel, still only ~25 lines of hot
//! loop.

/// Resample one mono f32 channel from `in_rate` to `out_rate`.
/// Output length = floor(len * out_rate / in_rate). Identity when rates match.
pub fn resample_channel(input: &[f32], in_rate: u32, out_rate: u32) -> Vec<f32> {
    assert!(in_rate > 0 && out_rate > 0);
    if in_rate == out_rate || input.is_empty() {
        return input.to_vec();
    }
    let resampler = ChannelResampler::new(input.len(), in_rate, out_rate);
    let mut out = Vec::with_capacity(resampler.out_len() as usize);
    resampler.process(input, 1, 0, 0..resampler.out_len(), &mut out);
    out
}

/// The output length of resampling `in_len` samples (floor(len * out_rate / in_rate)), or
/// `None` when it does not fit a `u64`.
pub fn resampled_len(in_len: usize, in_rate: u32, out_rate: u32) -> Option<u64> {
    if in_rate == 0 {
        return None;
    }
    u64::try_from(in_len as u128 * u128::from(out_rate) / u128::from(in_rate)).ok()
}

/// Kernel taps each side of a phase.
const HALF: i64 = 16;
type Taps = [f64; (2 * HALF) as usize];

/// [`resample_channel`] in pieces: one input channel, read at a stride from interleaved
/// samples, produced over ranges of output samples. A caller doing a long clip checks for
/// cancellation between ranges and writes each piece where it goes, with no planar copy;
/// the pieces together equal `resample_channel` of that channel.
pub struct ChannelResampler {
    in_len: usize,
    up: u64,
    down: u64,
    cutoff: f64,
    out_len: u64,
    cache: Option<Vec<Taps>>,
}

impl ChannelResampler {
    /// For a channel of `in_len` samples. `in_rate`, `out_rate` > 0.
    pub fn new(in_len: usize, in_rate: u32, out_rate: u32) -> Self {
        assert!(in_rate > 0 && out_rate > 0);
        let g = gcd(in_rate as u64, out_rate as u64);
        let up = out_rate as u64 / g; // L: phases
        let down = in_rate as u64 / g; // M: input step per L outputs
        // Windowed-sinc kernel, HALF taps each side, cutoff at the lower of the
        // two Nyquists (with a little rolloff margin so the transition band stays
        // inside).
        let cutoff = 0.5 * 0.92 * (out_rate.min(in_rate) as f64 / in_rate as f64);
        let out_len = (in_len as u128 * up as u128 / down as u128).min(u64::MAX as u128) as u64;
        let mut resampler = Self { in_len, up, down, cutoff, out_len, cache: None };
        // Co-prime rates can have millions of phases even for a short clip. Cache the
        // table only when its storage fits within the space needed for the output.
        if up <= out_len / (4 * HALF as u64) {
            resampler.cache = Some((0..up).map(|phase| resampler.kernel(phase)).collect());
        }
        resampler
    }

    pub fn out_len(&self) -> u64 {
        self.out_len
    }

    /// Per-phase FIR: phase p covers fractional offset p/up (in input samples).
    fn kernel(&self, phase: u64) -> Taps {
        let frac = phase as f64 / self.up as f64;
        let mut taps = [0.0; (2 * HALF) as usize];
        let mut sum = 0.0f64;
        for (i, k) in (-HALF + 1..=HALF).enumerate() {
            let t = k as f64 - frac;
            let sinc = if t == 0.0 {
                1.0
            } else {
                let x = std::f64::consts::PI * 2.0 * self.cutoff * t;
                x.sin() / x
            };
            // Blackman window over the tap span.
            let wx = (t + HALF as f64) / (2.0 * HALF as f64);
            let window = if (0.0..=1.0).contains(&wx) {
                0.42 - 0.5 * (2.0 * std::f64::consts::PI * wx).cos()
                    + 0.08 * (4.0 * std::f64::consts::PI * wx).cos()
            } else {
                0.0
            };
            let tap = 2.0 * self.cutoff * sinc * window;
            sum += tap;
            taps[i] = tap;
        }
        // Normalize each phase to unity DC gain (windowing slightly detunes it).
        for tap in &mut taps {
            *tap /= sum;
        }
        taps
    }

    /// Appends output samples `range` (clipped to `out_len`) to `out`. The channel's sample `i`
    /// is `interleaved[i * stride + offset]` (`stride` 1, `offset` 0 for a mono slice).
    pub fn process(&self, interleaved: &[f32], stride: usize, offset: usize, range: std::ops::Range<u64>, out: &mut Vec<f32>) {
        let sample = |i: usize| interleaved[i * stride + offset];
        for n in range.start..range.end.min(self.out_len) {
            let num = n as u128 * self.down as u128;
            let base = (num / self.up as u128) as i64;
            let phase = (num % self.up as u128) as u64;
            let computed;
            let taps = match &self.cache {
                Some(table) => &table[phase as usize],
                None => {
                    computed = self.kernel(phase);
                    &computed
                }
            };
            let mut acc = 0.0f64;
            for (i, k) in (-HALF + 1..=HALF).enumerate() {
                let idx = base + k;
                if idx >= 0 && (idx as usize) < self.in_len {
                    acc += sample(idx as usize) as f64 * taps[i];
                }
            }
            out.push(acc as f32);
        }
    }
}

/// Interleave two equal-length channels and quantize to i16 with clamping.
pub fn interleave_stereo_i16(left: &[f32], right: &[f32]) -> Vec<i16> {
    let len = left.len().min(right.len());
    let mut out = Vec::with_capacity(len * 2);
    for i in 0..len {
        out.push(quantize_i16(left[i]));
        out.push(quantize_i16(right[i]));
    }
    out
}

pub fn quantize_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_when_rates_match() {
        let x = vec![0.1, -0.2, 0.3];
        assert_eq!(resample_channel(&x, 32000, 32000), x);
    }

    #[test]
    fn length_ratio_32k_to_48k() {
        let x = vec![0.0f32; 32000];
        let y = resample_channel(&x, 32000, 48000);
        assert_eq!(y.len(), 48000);
    }

    #[test]
    fn dc_preserved() {
        let x = vec![0.7f32; 4000];
        let y = resample_channel(&x, 32000, 48000);
        // Interior samples (away from the kernel edges).
        for &v in &y[100..y.len() - 100] {
            assert!((v - 0.7).abs() < 1e-3, "dc drifted: {v}");
        }
    }

    #[test]
    fn sine_reconstruction_32k_to_48k() {
        let in_rate = 32000u32;
        let out_rate = 48000u32;
        let freq = 1000.0f64;
        let x: Vec<f32> = (0..3200)
            .map(|n| (2.0 * std::f64::consts::PI * freq * n as f64 / in_rate as f64).sin() as f32)
            .collect();
        let y = resample_channel(&x, in_rate, out_rate);
        let mut err = 0.0f64;
        let mut count = 0usize;
        for n in 100..y.len() - 100 {
            let t = n as f64 / out_rate as f64;
            let want = (2.0 * std::f64::consts::PI * freq * t).sin();
            err += (y[n] as f64 - want).powi(2);
            count += 1;
        }
        let rms = (err / count as f64).sqrt();
        assert!(rms < 2e-3, "sine rms error {rms}");
    }

    #[test]
    fn ranged_strided_pieces_equal_the_whole_channel() {
        let left: Vec<f32> = (0..3000).map(|n| (n as f32 * 0.013).sin()).collect();
        let interleaved: Vec<f32> = left.iter().flat_map(|v| [*v, -0.5 * v]).collect();
        for (in_rate, out_rate) in [(44_100, 48_000), (24_000, 48_000), (96_000, 48_000), (7_919, 48_000)] {
            let whole = resample_channel(&left, in_rate, out_rate);
            let resampler = ChannelResampler::new(left.len(), in_rate, out_rate);
            assert_eq!(resampler.out_len(), whole.len() as u64);
            assert_eq!(resampled_len(left.len(), in_rate, out_rate), Some(whole.len() as u64));
            let mut pieces = Vec::new();
            for start in (0..resampler.out_len()).step_by(777) {
                resampler.process(&interleaved, 2, 0, start..start + 777, &mut pieces);
            }
            assert_eq!(pieces, whole, "{in_rate} -> {out_rate}: pieces from the left of interleaved stereo");
        }
        #[cfg(target_pointer_width = "64")]
        assert_eq!(resampled_len(usize::MAX, 1, u32::MAX), None, "too long for a u64");
    }

    #[test]
    fn interleave_and_quantize() {
        let out = interleave_stereo_i16(&[0.5, -2.0], &[-0.5, 2.0]);
        assert_eq!(out, vec![16384, -16384, -32767, 32767]);
    }
}
