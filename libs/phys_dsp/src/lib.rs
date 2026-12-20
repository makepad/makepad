#![forbid(unsafe_code)]

//! Provably passive, zero-allocation physical-modeling DSP primitives.
//!
//! All internal waveguide states, filter accumulators, and nonlinear solvers
//! operate in `f64` across arbitrary sample rates (`22_050..=192_000 Hz`) with
//! zero heap allocations, locks, or panics on real-time processing methods.
//!
//! Acoustic physical-modeling inspiration credited to Jyrki Alakuijala alongside
//! standard digital waveguide, wave digital filter, and modal acoustics theory.
//! Implemented as original clean-room Rust (`MIT OR Apache-2.0`).

pub mod body;
pub mod delay;
pub mod dispersion;
pub mod filter;
pub mod junction;
pub mod nonlinear;
pub mod spatial;

pub use body::{BodyFdn, BodyFdn16, BodyFdn8, BodyResonator, FeedbackMatrix, ModalBank, ModalSpec};
pub use delay::{FracDelay, ThiranAllpass, ThiranOrder};
pub use dispersion::{AllpassBiquad, DispersionCascade, MAX_DISPERSION_RHO, MAX_DISPERSION_SECTIONS};
pub use filter::{
    Biquad, Butterworth2, Butterworth4, DcBlocker, LinkwitzRiley2, LinkwitzRiley4, OnePoleHp,
    OnePoleLp, PassiveLoss, PassiveShelf1, RbjBandpass,
};
pub use junction::{
    scatter_star_pressure, scatter_star_velocity, BridgeOutput, CoupledBridge2x2, ResistiveStar,
    WdfCompliance, WdfMass, WdfParallelGcl, WdfSeriesRlc,
};
pub use nonlinear::{
    ln_cosh, solve_bernoulli_flow, solve_stulov_force, Adaa1Tanh, BandlimitedSquarer,
    BernoulliSolution, CrownKernel, HalfBandDecimator2x, HalfBandDecimator4x, MswBowSolver,
    MswParams, MswSolution, StulovHammer, StulovHammerParams,
};
pub use spatial::{MicArrayPreset, RoomFdn, RoomFdnConfig, StereoMicArray, StereoMicSource};

/// Minimum supported audio sample rate in Hz.
pub const MIN_SAMPLE_RATE: f64 = 22_050.0;

/// Maximum supported audio sample rate in Hz.
pub const MAX_SAMPLE_RATE: f64 = 192_000.0;

/// Threshold below which feedback states are flushed to zero to prevent subnormals.
pub const DENORMAL_FLOOR: f64 = 1e-24;

/// Clamp a sample rate into the supported range `[22_050, 192_000]` Hz, falling back to `48_000` Hz
/// if non-finite.
#[inline]
pub fn clamp_sample_rate(sample_rate: f64) -> f64 {
    if sample_rate.is_finite() {
        sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE)
    } else {
        48_000.0
    }
}

/// Flush subnormal or near-zero `f64` values below `1e-24` to exact `0.0`.
#[inline]
pub fn flush_denormal(x: f64) -> f64 {
    if x.abs() < DENORMAL_FLOOR {
        0.0
    } else {
        x
    }
}

/// Flush subnormal or near-zero `f32` values below `1e-24` to exact `0.0`.
#[inline]
pub fn flush_denormal_f32(x: f32) -> f32 {
    if x.abs() < 1e-24_f32 {
        0.0
    } else {
        x
    }
}

/// Replace non-finite (`NaN`/`Inf`) or subnormal `f64` values with `0.0`.
#[inline]
pub fn sanitize(x: f64) -> f64 {
    if !x.is_finite() || x.abs() < DENORMAL_FLOOR {
        0.0
    } else {
        x
    }
}

/// Replace non-finite (`NaN`/`Inf`) or subnormal `f32` values with `0.0`.
#[inline]
pub fn sanitize_f32(x: f32) -> f32 {
    if !x.is_finite() || x.abs() < 1e-24_f32 {
        0.0
    } else {
        x
    }
}

/// Sample-rate-invariant exponential decay multiplier `exp(-dt / tau)` in `[0, 1]`.
///
/// Returns `0.0` when `tau <= 0` or non-finite, and `1.0` when `dt <= 0`.
#[inline]
pub fn tau_alpha(dt: f64, tau: f64) -> f64 {
    if !dt.is_finite() || dt <= 0.0 {
        return 1.0;
    }
    if !tau.is_finite() || tau <= 0.0 {
        return 0.0;
    }
    (-dt / tau).exp().clamp(0.0, 1.0)
}

/// Sample-rate-invariant 1-pole smoothing step `1 - exp(-dt / tau)` in `[0, 1]`.
#[inline]
pub fn one_pole_coeff(dt: f64, tau: f64) -> f64 {
    1.0 - tau_alpha(dt, tau)
}

/// Transparent C1 soft-clip ceiling: exact identity for `|x| <= threshold`, smoothly saturating
/// toward `+/- 1.0` above `threshold` via `tanh`.
#[inline]
pub fn soft_clip_c1(x: f64, threshold: f64) -> f64 {
    let x = sanitize(x);
    let t = threshold.clamp(0.1, 0.999);
    let ax = x.abs();
    if ax <= t {
        x
    } else {
        let headroom = 1.0 - t;
        x.signum() * (t + headroom * ((ax - t) / headroom).tanh())
    }
}

/// Select an oversampling factor (`1`, `2`, or `4`) so that `factor * sample_rate` reaches at least
/// `0.9 * target_rate`.
#[inline]
pub fn oversample_factor(sample_rate: f64, target_rate: f64) -> usize {
    let fs = clamp_sample_rate(sample_rate);
    if fs >= target_rate * 0.9 {
        1
    } else if fs * 2.0 >= target_rate * 0.9 {
        2
    } else {
        4
    }
}

/// Smallest prime integer `>= n` (for mutually prime FDN delay line lengths).
pub fn next_prime_at_least(mut n: usize) -> usize {
    if n <= 2 {
        return 2;
    }
    if n % 2 == 0 {
        n += 1;
    }
    while !is_prime(n) {
        n += 2;
    }
    n
}

fn is_prime(n: usize) -> bool {
    if n < 2 {
        return false;
    }
    if n % 2 == 0 {
        return n == 2;
    }
    let mut d = 3usize;
    while d.saturating_mul(d) <= n {
        if n % d == 0 {
            return false;
        }
        d += 2;
    }
    true
}

/// Fast deterministic zero-allocation white-noise generator (`xorshift64*`) for acoustic breath
/// turbulence, rosin micro-noise, and mechanical action hiss.
#[derive(Clone, Debug)]
pub struct NoiseGen {
    state: u64,
}

impl NoiseGen {
    /// Create a generator from an arbitrary seed (zero seeds are remapped automatically).
    #[inline]
    pub fn new(seed: u64) -> Self {
        let state = if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        };
        Self { state }
    }

    /// Generate the next raw `u64` sample.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Generate a uniform `f64` sample in `[-1.0, 1.0]`.
    #[inline]
    pub fn next_f64(&mut self) -> f64 {
        // Use the top 53 bits for full f64 mantissa precision in [-1, 1).
        let u = (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64));
        2.0 * u - 1.0
    }
}

/// Number of two-pole components summed by [`SlowDrift`].
const DRIFT_COMPONENTS: usize = 4;

/// Slow, smooth random drift with an approximately `1/f` spectrum between two corners: the
/// unsteadiness of a player's breath, bow force or embouchure, or of a warming material.
///
/// Sums [`DRIFT_COMPONENTS`] independent white noises, each through two identical one-pole
/// low-passes, with corners spaced evenly in log frequency and equal variance, so the sum falls
/// about `1/f` across the band and is smooth from tick to tick above it. The output has unit
/// variance and starts in its stationary spread, so a fresh note drifts from its first tick.
/// Deterministic per seed; never allocates.
#[derive(Clone, Debug)]
pub struct SlowDrift {
    noise: NoiseGen,
    stage1: [f64; DRIFT_COMPONENTS],
    stage2: [f64; DRIFT_COMPONENTS],
    coeff: [f64; DRIFT_COMPONENTS],
    gain: [f64; DRIFT_COMPONENTS],
}

impl SlowDrift {
    /// A drift spanning `lo_hz..hi_hz`, advanced by [`SlowDrift::tick`] `tick_hz` times a second.
    pub fn new(seed: u64, tick_hz: f64, lo_hz: f64, hi_hz: f64) -> Self {
        let mut drift = Self {
            noise: NoiseGen::new(seed),
            stage1: [0.0; DRIFT_COMPONENTS],
            stage2: [0.0; DRIFT_COMPONENTS],
            coeff: [0.0; DRIFT_COMPONENTS],
            gain: [0.0; DRIFT_COMPONENTS],
        };
        drift.set_band(tick_hz, lo_hz, hi_hz);
        drift.reseed(seed);
        drift
    }

    /// Move the band without disturbing the current state (allocation-free).
    pub fn set_band(&mut self, tick_hz: f64, lo_hz: f64, hi_hz: f64) {
        let tick_hz = if tick_hz.is_finite() && tick_hz > 0.0 { tick_hz } else { 1000.0 };
        let top = 0.2 * tick_hz;
        let lo = if lo_hz.is_finite() { lo_hz.clamp(1e-3, top) } else { 0.1 };
        let hi = if hi_hz.is_finite() { hi_hz.clamp(lo, top) } else { lo };
        let ratio = hi / lo;
        let norm = 1.0 / (DRIFT_COMPONENTS as f64).sqrt();
        for k in 0..DRIFT_COMPONENTS {
            let fc = lo * ratio.powf(k as f64 / (DRIFT_COMPONENTS - 1) as f64);
            let a = 1.0 - (-std::f64::consts::TAU * fc / tick_hz).exp();
            let p2 = (1.0 - a) * (1.0 - a);
            // Two cascaded one-poles `a / (1 - p z^-1)` fed unit-variance white noise:
            // variance a^4 (1 + p^2) / (1 - p^2)^3.
            let var = a.powi(4) * (1.0 + p2) / (1.0 - p2).powi(3);
            self.coeff[k] = a;
            self.gain[k] = norm / var.sqrt().max(1e-300);
        }
    }

    /// Restart the random sequence from `seed` at a fresh value of the stationary spread.
    pub fn reseed(&mut self, seed: u64) {
        self.noise = NoiseGen::new(seed);
        let norm = 1.0 / (DRIFT_COMPONENTS as f64).sqrt();
        for k in 0..DRIFT_COMPONENTS {
            // Uniform `[-1, 1]` has variance 1/3: scale it to the component's stationary spread.
            let x = 3.0_f64.sqrt() * norm / self.gain[k].max(1e-300) * self.noise.next_f64();
            self.stage1[k] = x;
            self.stage2[k] = x;
        }
    }

    /// Advance one tick and return the new unit-variance value.
    #[inline]
    pub fn tick(&mut self) -> f64 {
        for k in 0..DRIFT_COMPONENTS {
            let w = 3.0_f64.sqrt() * self.noise.next_f64();
            let a = self.coeff[k];
            self.stage1[k] = flush_denormal(self.stage1[k] + a * (w - self.stage1[k]));
            self.stage2[k] = flush_denormal(self.stage2[k] + a * (self.stage1[k] - self.stage2[k]));
        }
        self.value()
    }

    /// The current value without advancing.
    #[inline]
    pub fn value(&self) -> f64 {
        let mut sum = 0.0;
        for k in 0..DRIFT_COMPONENTS {
            sum += self.gain[k] * self.stage2[k];
        }
        sum
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hygiene_helpers_sanitize_and_scale() {
        assert_eq!(flush_denormal(1e-30), 0.0);
        assert_eq!(flush_denormal(-1e-30), 0.0);
        assert_eq!(flush_denormal(1e-12), 1e-12);
        assert_eq!(sanitize(f64::NAN), 0.0);
        assert_eq!(sanitize(f64::INFINITY), 0.0);
        assert_eq!(sanitize(f64::NEG_INFINITY), 0.0);
        assert_eq!(sanitize(1e-25), 0.0);
        assert_eq!(sanitize(0.5), 0.5);

        // tau_alpha sample-rate invariance: 2 steps at 2x rate == 1 step at 1x rate
        let a1 = tau_alpha(1.0 / 48_000.0, 0.025);
        let a2 = tau_alpha(1.0 / 96_000.0, 0.025);
        assert!((a2 * a2 - a1).abs() < 1e-15);

        // C1 soft clip identity below threshold, smoothly bounded in (threshold, 1.0] above
        assert_eq!(soft_clip_c1(0.5, 0.891), 0.5);
        assert_eq!(soft_clip_c1(-0.891, 0.891), -0.891);
        let mid = soft_clip_c1(1.0, 0.891);
        assert!(mid > 0.891 && mid < 1.0);
        let loud = soft_clip_c1(10.0, 0.891);
        assert!(loud > mid && loud <= 1.0);
        // Check C1 continuity at threshold
        let eps = 1e-6;
        let slope_right = (soft_clip_c1(0.891 + eps, 0.891) - 0.891) / eps;
        assert!((slope_right - 1.0).abs() < 1e-4);

        assert_eq!(oversample_factor(44_100.0, 192_000.0), 4);
        assert_eq!(oversample_factor(48_000.0, 192_000.0), 4);
        assert_eq!(oversample_factor(96_000.0, 192_000.0), 2);
        assert_eq!(oversample_factor(192_000.0, 192_000.0), 1);

        let mut rng = NoiseGen::new(42);
        let mut sum = 0.0;
        for _ in 0..10_000 {
            let v = rng.next_f64();
            assert!((-1.0..=1.0).contains(&v));
            sum += v;
        }
        assert!((sum / 10_000.0).abs() < 0.05);
    }

    #[test]
    fn slow_drift_has_unit_variance_and_more_slow_than_fast_motion() {
        // 200 s at a 1 kHz tick across 0.1..8 Hz.
        let n = 200_000;
        let mut drift = SlowDrift::new(11, 1000.0, 0.1, 8.0);
        let first = drift.value();
        assert!(first != 0.0, "starts in its stationary state, not at rest");
        let (mut sum, mut sq, mut step_sq) = (0.0, 0.0, 0.0);
        let mut prev = first;
        // Mean square of averages over 1 s windows (slow motion) vs of 1-tick steps (fast).
        let (mut win, mut win_sq, mut wins) = (0.0, 0.0, 0usize);
        for i in 0..n {
            let x = drift.tick();
            assert!(x.is_finite());
            sum += x;
            sq += x * x;
            step_sq += (x - prev) * (x - prev);
            prev = x;
            win += x;
            if i % 1000 == 999 {
                win_sq += (win / 1000.0) * (win / 1000.0);
                wins += 1;
                win = 0.0;
            }
        }
        let mean = sum / n as f64;
        let var = sq / n as f64 - mean * mean;
        assert!((0.6..1.5).contains(&var), "variance {var}");
        // Smooth: one tick moves it by a small fraction of its spread.
        let step_rms = (step_sq / n as f64).sqrt();
        assert!(step_rms < 0.04, "step rms {step_rms}");
        // Most of the variance lives below 1 Hz (1/f, not white).
        let slow = win_sq / wins as f64;
        assert!(slow > 0.25 * var, "1 s averages keep {slow} of {var}");

        let mut again = SlowDrift::new(11, 1000.0, 0.1, 8.0);
        let mut other = SlowDrift::new(12, 1000.0, 0.1, 8.0);
        let (a, b) = (again.tick(), other.tick());
        let mut fresh = SlowDrift::new(11, 1000.0, 0.1, 8.0);
        assert_eq!(fresh.tick(), a, "deterministic per seed");
        assert!(a != b, "seeds decorrelate");
    }
}
