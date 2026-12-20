//! Physical-modeling woodwind family including Willow Flute (*Pajupilli*),
//! Concert Flute, Clarinet, Saxophone, Oboe, and Bassoon.
//!
//! # Credit & Attribution
//! Bringing a Nordic Willow Flute (*Pajupilli*) and full woodwind physical-modeling
//! suite to Makepad Synth is inspired by **Jyrki Alakuijala**'s `pajupilli`
//! simulated-instrument work. All implementations here are original clean-room
//! Rust (`MIT OR Apache-2.0`) derived from first-principles acoustic physics
//! (Verge–Fabre–Hirschberg, Scavone, Fletcher & Rossing, Chaigne & Kergomard,
//! and Julius O. Smith III).

pub mod flute;
pub mod reed;

pub use flute::{ConcertFlute, WillowFlute};
pub use reed::{Bassoon, Clarinet, Oboe, Saxophone};

use std::f64::consts::{PI, TAU};

use makepad_phys_dsp::{clamp_sample_rate, flush_denormal};

/// Lightweight quadrature sinusoidal LFO (zero per-sample trig calls) for breath
/// and embouchure vibrato.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QuadLfo {
    cos_p: f64,
    sin_p: f64,
    step_c: f64,
    step_s: f64,
    ticks: u32,
}

impl QuadLfo {
    pub(crate) fn new(sample_rate: f64, rate_hz: f64, initial_phase: f64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let w = TAU * rate_hz.clamp(0.05, 30.0) / fs;
        Self {
            cos_p: initial_phase.cos(),
            sin_p: initial_phase.sin(),
            step_c: w.cos(),
            step_s: w.sin(),
            ticks: 0,
        }
    }

    #[inline]
    pub(crate) fn next(&mut self) -> f64 {
        let nc = self.cos_p * self.step_c - self.sin_p * self.step_s;
        let ns = self.sin_p * self.step_c + self.cos_p * self.step_s;
        self.cos_p = nc;
        self.sin_p = ns;
        self.ticks = self.ticks.wrapping_add(1);
        if self.ticks & 1023 == 0 {
            let inv = 1.0 / self.cos_p.hypot(self.sin_p).max(1e-12);
            self.cos_p *= inv;
            self.sin_p *= inv;
        }
        ns
    }
}

/// Level-normalised soft waveshaper for radiated reed tone: `drive` brightens
/// the spectrum (odd harmonics, plus even ones with a `bias`) at whatever the
/// signal level is, so loudness and tone colour stay separate controls. Its
/// power follower rises in a few milliseconds and falls over `release` seconds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ToneShaper {
    power: f64,
    up: f64,
    down: f64,
}

impl ToneShaper {
    pub(crate) fn new(fs: f64, release: f64) -> Self {
        Self {
            power: 0.0,
            up: 1.0 - (-1.0 / (fs * 0.003)).exp(),
            down: 1.0 - (-1.0 / (fs * release)).exp(),
        }
    }

    /// Shapes `x`. `drive` is the tanh gain per follower level (`0` is linear),
    /// `bias` the asymmetry that adds even harmonics.
    #[inline]
    pub(crate) fn process(&mut self, x: f64, drive: f64, bias: f64) -> f64 {
        let x2 = x * x;
        self.power += (if x2 > self.power { self.up } else { self.down }) * (x2 - self.power);
        let level = self.power.sqrt().max(1e-12);
        let drive = drive.max(1e-3);
        let floor = bias.tanh();
        let y = (drive * (x / level) + bias).tanh() - floor;
        let full = (drive + bias).tanh() - floor;
        level * y / full
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.power = 0.0;
    }

    #[inline]
    pub(crate) fn flush_denormals(&mut self) {
        self.power = flush_denormal(self.power);
    }
}

/// Strictly lossless 1st-order conical/flared-horn spherical-wave reflection
/// allpass (`H(s) = (s - w_h) / (s + w_h)`, `|H(e^{jw})| == 1` everywhere).
///
/// - At DC (`w = 0`): `H(1) = -1` (open bell vents DC pressure to zero!).
/// - Above the horn flare cutoff `f_h` (`w >> w_h`): `H(e^{jw}) -> +1`
///   (spherical-wave conical/flared bore reflection yields the complete even+odd
///   harmonic series `f_n = n * f_0` while preserving 100% of fundamental
///   standing-wave energy!).
#[derive(Clone, Copy, Debug)]
pub(crate) struct HornFlareAllpass {
    c: f64,
    s: f64,
}

impl HornFlareAllpass {
    pub(crate) fn new(fs_int: f64, flare_hz: f64) -> Self {
        let mut ap = Self { c: 0.99, s: 0.0 };
        ap.set_cutoff(fs_int, flare_hz);
        ap
    }

    pub(crate) fn set_cutoff(&mut self, fs_int: f64, flare_hz: f64) {
        let fc = flare_hz.clamp(2.0, 0.25 * fs_int);
        let k = (PI * fc / fs_int).tan().max(1e-6);
        self.c = ((1.0 - k) / (1.0 + k)).clamp(0.0, 0.99999);
    }

    /// Process one sample through `H(z) = (c - z^-1) / (1 - c * z^-1)`.
    #[inline]
    pub(crate) fn process(&mut self, x: f64) -> f64 {
        let y = self.c * x + self.s;
        self.s = -x + self.c * y;
        y
    }

    /// Exact positive phase lead `arg H(e^{jw})` in radians at angular frequency `omega`.
    #[inline]
    pub(crate) fn phase_lead(&self, omega: f64) -> f64 {
        let cw = omega.cos();
        let sw = omega.sin();
        // Num = (c - cos w) + j sin w; Den = (1 - c cos w) + j (c sin w)
        let nr = self.c - cw;
        let ni = sw;
        let dr = 1.0 - self.c * cw;
        let di = self.c * sw;
        let re = nr * dr + ni * di;
        let im = ni * dr - nr * di;
        im.atan2(re)
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.s = 0.0;
    }

    #[inline]
    pub(crate) fn flush_denormals(&mut self) {
        self.s = flush_denormal(self.s);
    }
}

/// Complex multiply helper `(a_re + j a_im) * (b_re + j b_im)`.
#[inline]
pub(crate) fn cmul(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 * b.0 - a.1 * b.1, a.0 * b.1 + a.1 * b.0)
}

/// Complex divide helper `(a_re + j a_im) / (b_re + j b_im)`.
#[inline]
pub(crate) fn cdiv(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let denom = b.0 * b.0 + b.1 * b.1;
    if denom <= 1e-30 {
        return (1.0, 0.0);
    }
    ((a.0 * b.0 + a.1 * b.1) / denom, (a.1 * b.0 - a.0 * b.1) / denom)
}

/// Solve the exact steady-state limit-cycle reflection phase `arg(R_exc)` for a
/// Bernoulli-coupled linearised exciter with admittance `Y(lambda) = g0 + lambda * (hr + j*hi)`
/// (where `hr < 0` in the active negative-resistance band) such that the limit-cycle
/// gain condition `|(1 - Y) / (1 + Y)| == 1 / |R_bore|` is satisfied identically.
pub(crate) fn solve_limit_cycle_phase(g0: f64, hr: f64, hi: f64, r_bore_mag: f64) -> f64 {
    let rho = (1.0 / r_bore_mag.clamp(0.15, 0.995)).max(1.005);
    if hr >= -1e-9 {
        return 0.0;
    }
    let rho2 = rho * rho;
    let a = (rho2 - 1.0) * (hr * hr + hi * hi);
    let b = 2.0 * hr * ((rho2 + 1.0) + (rho2 - 1.0) * g0);
    let c = (rho2 - 1.0) * (1.0 + g0 * g0) + 2.0 * (rho2 + 1.0) * g0;
    let disc = b * b - 4.0 * a * c;
    let lambda = if disc >= 0.0 && a > 1e-18 {
        (2.0 * c) / (-b + disc.sqrt()).max(1e-18)
    } else if a > 1e-18 {
        (-b / (2.0 * a)).max(0.0)
    } else {
        0.0
    };
    let yr = g0 + lambda * hr;
    let yi = lambda * hi;
    let r = cdiv((1.0 - yr, -yi), (1.0 + yr, yi));
    r.1.atan2(r.0)
}

/// Reusable 4-voice polyphonic voice-slot allocator (zero heap allocations).
pub(crate) fn select_voice_slot<const N: usize>(
    active: &[bool; N],
    releasing: &[bool; N],
    notes: &[u8; N],
    ages: &[u64; N],
    note: u8,
) -> usize {
    // 1. Retrigger matching active note to prevent duplicate pitch phase pileup.
    for i in 0..N {
        if active[i] && notes[i] == note {
            return i;
        }
    }
    // 2. First completely idle voice.
    for i in 0..N {
        if !active[i] {
            return i;
        }
    }
    // 3. Oldest releasing voice.
    let mut best_rel = None;
    let mut oldest_rel_age = u64::MAX;
    for i in 0..N {
        if releasing[i] && ages[i] < oldest_rel_age {
            oldest_rel_age = ages[i];
            best_rel = Some(i);
        }
    }
    if let Some(idx) = best_rel {
        return idx;
    }
    // 4. Oldest active voice.
    let mut best = 0usize;
    let mut oldest_age = ages[0];
    for i in 1..N {
        if ages[i] < oldest_age {
            oldest_age = ages[i];
            best = i;
        }
    }
    best
}
