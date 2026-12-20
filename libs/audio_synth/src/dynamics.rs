//! Master-bus dynamics: a glue compressor, a look-ahead peak limiter and a
//! ducker, all stereo-linked so the image never wanders.

use crate::dsp::{db_to_gain, finite, gain_to_db, sinc_phase};

/// Feed-forward RMS-ish compressor with a soft knee.
#[derive(Clone, Copy, Debug)]
pub struct Compressor {
    pub threshold_db: f32,
    pub ratio: f32,
    pub knee_db: f32,
    pub makeup_db: f32,
    attack: f32,
    release: f32,
    env_db: f32,
}

impl Compressor {
    pub fn new(rate: f32, threshold_db: f32, ratio: f32, attack_s: f32, release_s: f32) -> Self {
        let rate = finite(rate, 48_000.0).max(1.0);
        Compressor {
            threshold_db,
            ratio: ratio.max(1.0),
            knee_db: 6.0,
            makeup_db: 0.0,
            attack: 1.0 - (-1.0 / (attack_s.max(1.0e-4) * rate)).exp(),
            release: 1.0 - (-1.0 / (release_s.max(1.0e-4) * rate)).exp(),
            env_db: -120.0,
        }
    }

    /// Gain reduction (dB, ≤ 0) currently applied.
    pub fn reduction_db(&self) -> f32 {
        -self.curve(self.env_db).max(0.0)
    }

    #[inline]
    fn curve(&self, level_db: f32) -> f32 {
        let over = level_db - self.threshold_db;
        let k = self.knee_db * 0.5;
        let slope = 1.0 - 1.0 / self.ratio;
        if over <= -k {
            0.0
        } else if over >= k {
            over * slope
        } else {
            slope * (over + k) * (over + k) / (4.0 * k)
        }
    }

    #[inline]
    pub fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let level = gain_to_db(l.abs().max(r.abs()));
        let coef = if level > self.env_db { self.attack } else { self.release };
        self.env_db += (level - self.env_db) * coef;
        let g = db_to_gain(self.makeup_db - self.curve(self.env_db));
        (l * g, r * g)
    }
}

/// Number of frames the limiter delays its stereo input for look-ahead.
pub const LOOKAHEAD: usize = 128;

const TAPS: usize = 32;
const ATTACK: usize = LOOKAHEAD - TAPS;
const HOLD: usize = LOOKAHEAD + TAPS;
const TAP_SUM: f32 = 2.5;
const TAP_MOMENT: f32 = 5.1;

/// Stereo-linked 4x true-peak limiter. The detector and the entire attack
/// fit inside the look-ahead, even for the first tap of a transient.
#[derive(Clone, Copy, Debug)]
pub struct Limiter {
    pub ceiling: f32,
    buf_l: [f32; LOOKAHEAD],
    buf_r: [f32; LOOKAHEAD],
    at: usize,
    quarter: [f32; TAPS],
    half: [f32; TAPS],
    previous_peak: f32,
    block_peak: f32,
    hold_left: usize,
    fast: f32,
    slow: f32,
    fast_release: f32,
    slow_attack: f32,
    slow_release: f32,
    gains: [f32; ATTACK],
    gain_at: usize,
    gain_sum: f64,
}

impl Limiter {
    pub fn new(rate: f32, ceiling_db: f32) -> Self {
        let rate = finite(rate, 48_000.0).max(1.0);
        Limiter {
            ceiling: db_to_gain(ceiling_db),
            buf_l: [0.0; LOOKAHEAD],
            buf_r: [0.0; LOOKAHEAD],
            at: 0,
            quarter: sinc_phase(0.25),
            half: sinc_phase(0.5),
            previous_peak: 0.0,
            block_peak: 0.0,
            hold_left: HOLD,
            fast: 1.0,
            slow: 1.0,
            fast_release: 1.0 - (-1.0 / (0.020 * rate)).exp(),
            slow_attack: 1.0 - (-1.0 / (0.035 * rate)).exp(),
            slow_release: 1.0 - (-1.0 / (0.200 * rate)).exp(),
            gains: [1.0; ATTACK],
            gain_at: 0,
            gain_sum: ATTACK as f64,
        }
    }

    /// The limiter's latency in samples.
    pub const fn latency() -> usize {
        LOOKAHEAD
    }

    // Same 32-tap Hann-windowed sinc as the offline loudness meter. Phase
    // 3/4 mirrors 1/4 and the middle phase is symmetric.
    #[inline]
    fn intersample_peak(&self, buf: &[f32; LOOKAHEAD]) -> f32 {
        let newest = self.at + LOOKAHEAD - 1;
        let (mut q, mut h, mut tq) = (0.0f32, 0.0f32, 0.0f32);
        for k in 0..TAPS / 2 {
            let j = TAPS - 1 - k;
            let a = buf[(newest - k) % LOOKAHEAD];
            let b = buf[(newest - j) % LOOKAHEAD];
            q += a * self.quarter[k] + b * self.quarter[j];
            h += (a + b) * self.half[k];
            tq += a * self.quarter[j] + b * self.quarter[k];
        }
        q.abs().max(h.abs()).max(tq.abs())
    }

    #[inline]
    pub fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        // For a fixed ceiling each gain in the moving average is <= G,
        // the limit for this FIR window. Adjacent averages differ by at
        // most G / ATTACK. Reserve the resulting interpolation error:
        // max over phases of sum(|tap[k]| * |k - 16|) is 5.093.
        let c = finite(self.ceiling, 0.0).max(0.0);
        let limit = c / (1.0 + TAP_MOMENT / ATTACK as f32);
        // Keep both blocks so a smaller peak behind a spike is never lost.
        // Every tap's sample peak is held through the last tap's output.
        let i = (self.at + LOOKAHEAD - 1) % LOOKAHEAD;
        self.block_peak = self.block_peak.max(self.buf_l[i].abs()).max(self.buf_r[i].abs());
        // Skip the FIR on quiet audio. Each phase's absolute tap sum < 2.5.
        if self.previous_peak.max(self.block_peak) * TAP_SUM > limit {
            let peak = self.intersample_peak(&self.buf_l).max(self.intersample_peak(&self.buf_r));
            self.block_peak = self.block_peak.max(peak);
        }
        let held = self.previous_peak.max(self.block_peak);
        if held == 0.0 {
            self.hold_left = HOLD;
        } else {
            self.hold_left -= 1;
            if self.hold_left == 0 {
                self.previous_peak = self.block_peak;
                self.block_peak = 0.0;
                self.hold_left = HOLD;
            }
        }
        let target = if held > limit { limit / held } else { 1.0 };
        // A short hit barely moves the slow envelope. Sustained limiting
        // brings it down, so the fast stage recovers only to that level.
        let coef = if target < self.slow { self.slow_attack } else { self.slow_release };
        self.slow += coef * (target - self.slow);
        self.fast = (self.fast + self.fast_release * (self.slow - self.fast)).min(target);
        self.gain_sum += self.fast as f64 - self.gains[self.gain_at] as f64;
        self.gains[self.gain_at] = self.fast;
        self.gain_at = (self.gain_at + 1) % ATTACK;
        let gain = (self.gain_sum / ATTACK as f64) as f32;
        let out_l = self.buf_l[self.at];
        let out_r = self.buf_r[self.at];
        self.buf_l[self.at] = finite(l, 0.0);
        self.buf_r[self.at] = finite(r, 0.0);
        self.at = (self.at + 1) % LOOKAHEAD;
        // A sudden ceiling edit can overtake the look-ahead. Join unity
        // with unit slope, then approach the new ceiling asymptotically.
        let safety = |x: f32| {
            let width = 0.04 * c;
            let over = x.abs() - (c - width);
            if over > 0.0 { (c - width * (width / (over + width))).copysign(x) } else { x }
        };
        (safety(out_l * gain), safety(out_r * gain))
    }
}

/// Side-chain ducker: `key` is an envelope 0..1 (voice activity); the bus is
/// pulled down by up to `depth_db` while it is up.
#[derive(Clone, Copy, Debug)]
pub struct Ducker {
    pub depth_db: f32,
    level: f32,
    attack: f32,
    release: f32,
}

impl Ducker {
    pub fn new(rate: f32, depth_db: f32) -> Self {
        let rate = finite(rate, 48_000.0).max(1.0);
        Ducker {
            depth_db,
            level: 0.0,
            attack: 1.0 - (-1.0 / (0.03 * rate)).exp(),
            release: 1.0 - (-1.0 / (0.4 * rate)).exp(),
        }
    }

    #[inline]
    pub fn gain(&mut self, key: f32) -> f32 {
        let key = finite(key, 0.0).clamp(0.0, 1.0);
        let c = if key > self.level { self.attack } else { self.release };
        self.level += (key - self.level) * c;
        db_to_gain(-self.depth_db.abs() * self.level)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limiter_never_passes_the_ceiling() {
        let mut lim = Limiter::new(48_000.0, -1.0);
        let ceiling = db_to_gain(-1.0);
        for i in 0..48_000 {
            let x = if i % 997 == 0 { 8.0 } else { ((i as f32) * 0.05).sin() * 2.0 };
            let (l, r) = lim.process(x, -x);
            assert!(l.abs() <= ceiling + 1.0e-6 && r.abs() <= ceiling + 1.0e-6);
        }
    }

    #[test]
    fn limiter_bounds_cover_all_interpolation_phases() {
        for phase in [0.25, 0.5, 0.75] {
            let taps = sinc_phase::<TAPS>(phase);
            let mut weight = 0.0;
            let mut moment = 0.0;
            for (k, tap) in taps.iter().enumerate() {
                weight += tap.abs();
                moment += tap.abs() * k.abs_diff(TAPS / 2) as f32;
            }
            assert!(weight < TAP_SUM && moment < TAP_MOMENT);
        }
    }

    #[test]
    fn catches_peaks_between_samples_of_a_sine_and_a_doublet() {
        let mut lim = Limiter::new(48_000.0, -1.0);
        // A 12 kHz sine at 45 degrees. The samples all fit, but the
        // continuous amplitude is sqrt(2) times the sample peak.
        let a = 0.8;
        assert!(a < lim.ceiling && a * std::f32::consts::SQRT_2 > lim.ceiling);
        for i in 0..1024 {
            let (l, r) = lim.process(if i % 4 < 2 { a } else { -a }, 0.0);
            assert_eq!(r, 0.0);
            if i >= Limiter::latency() {
                assert!(l.abs() > 0.5 && l.abs() * std::f32::consts::SQRT_2 <= lim.ceiling);
            }
        }
        let mut lim = Limiter::new(48_000.0, -1.0);
        for _ in 0..2 {
            lim.process(0.0, a);
        }
        for _ in 2..Limiter::latency() {
            lim.process(0.0, 0.0);
        }
        // Isolated adjacent samples each contribute sinc(1/2) at midpoint.
        let sum = lim.process(0.0, 0.0).1 + lim.process(0.0, 0.0).1;
        let midpoint = sum * std::f32::consts::FRAC_2_PI;
        assert!(midpoint > 0.8 && midpoint <= lim.ceiling, "{midpoint}");
    }

    #[test]
    fn limiting_a_hot_tone_produces_less_distortion_than_clipping() {
        let mut lim = Limiter::new(48_000.0, -1.0);
        let mut limited = [0.0; 48];
        let mut clipped = [0.0; 48];
        for i in 0..960 {
            let k = i % 48;
            let x = 2.0 * (crate::dsp::TAU * k as f32 / 48.0).sin();
            limited[k] = lim.process(x, x).0;
            clipped[k] = x.clamp(-lim.ceiling, lim.ceiling);
        }
        // Everything outside the fundamental in one steady 1 kHz cycle.
        let thd = |cycle: [f32; 48]| {
            let (mut sin, mut cos, mut energy) = (0.0, 0.0, 0.0);
            for (i, &x) in cycle.iter().enumerate() {
                let phase = std::f64::consts::TAU * i as f64 / 48.0;
                sin += x as f64 * phase.sin();
                cos += x as f64 * phase.cos();
                energy += (x as f64).powi(2);
            }
            let fundamental = (sin * sin + cos * cos) / 24.0;
            assert!(fundamental > 10.0);
            (energy / fundamental - 1.0).max(0.0).sqrt()
        };
        assert!(thd(limited) < thd(clipped) * 0.1);
    }

    #[test]
    fn brief_peaks_recover_faster_than_sustained_limiting() {
        let recovered = |duration| {
            let mut lim = Limiter::new(48_000.0, 0.0);
            for _ in 0..duration {
                lim.process(2.0, 0.0);
            }
            for _ in 0..2400 {
                lim.process(0.0, 0.25);
            }
            lim.process(0.0, 0.25).1
        };
        assert!(recovered(1) > recovered(7200) * 1.3);
    }

    #[test]
    fn silence_before_audio_does_not_shift_limiter_phase() {
        let run = |lead_silence| {
            let mut lim = Limiter::new(48_000.0, -1.0);
            for _ in 0..lead_silence {
                lim.process(0.0, 0.0);
            }
            (0..600).map(|i| {
                let x = if i < 40 { 2.0 * (i as f32 * 0.15).sin() } else { 0.3 };
                lim.process(x, x).0
            }).collect::<Vec<_>>()
        };
        assert_eq!(run(0), run(2048));
    }

    #[test]
    fn the_compressor_reduces_loud_and_leaves_quiet() {
        let mut c = Compressor::new(48_000.0, -18.0, 4.0, 0.005, 0.1);
        let mut loud = 0.0f32;
        for i in 0..48_000 {
            let x = ((i as f32) * 0.05).sin() * 0.9;
            loud = c.process(x, x).0.abs().max(loud * 0.9999);
        }
        assert!(c.reduction_db() < -6.0);
        let mut c = Compressor::new(48_000.0, -18.0, 4.0, 0.005, 0.1);
        for i in 0..48_000 {
            let x = ((i as f32) * 0.05).sin() * 0.01;
            c.process(x, x);
        }
        assert!(c.reduction_db() > -0.1);
    }
}
