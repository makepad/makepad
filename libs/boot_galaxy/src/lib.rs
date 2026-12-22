//! The JIT galaxy shared by makepad run, early boot and hosted app launch.
//! A star is indexed by birth order. Its position survives later tier changes.
#![forbid(unsafe_code)]
use std::f32::consts::{PI, TAU};

/// the warp's ease into the turn: the disk's spin speeds up from rest over about this (s)
const SPIN_EASE: f32 = 0.9;
// the spiral, shared with boot.splash (`arm_phase`): an arm at base angle b runs along
// a = b - WIND * ln(r / R0), a logarithmic spiral of pitch atan(1 / WIND) (about 23 degrees)
pub const WIND: f32 = 2.3;
pub const R0: f32 = 0.08;
/// the disk's reach after the first star and its growth: the reach after `g` stars is
/// REACH0 + (1 - REACH0) * (1 - exp(-g / REACH_STARS))
pub const REACH0: f32 = 0.18;
pub const REACH_STARS: f32 = 5600.0;

/// The weights (`boot_stats::weight_of`: 8 log2 of the code's bytes) of the lightest star and of
/// the heaviest, 32 bytes and 8 KB: lighter code is as light, heavier as heavy. (A cold run's
/// functions: median 116-144 bytes, p90 650-770, p99 4-7 KB, p99.9 16-44 KB, the largest 70-230 KB.)
pub const WEIGHT_LIGHT: f32 = 8.0 * 5.0;
pub const WEIGHT_HEAVY: f32 = 8.0 * 13.0;
/// A star's size (boot.splash `star_px`, about its glow's sigma in 0.42 points at scale 1) for
/// the lightest and the heaviest code; the shader reads the weight back from it.
pub const SIZE_LIGHT: f32 = 0.45;
pub const SIZE_HEAVY: f32 = 2.85;
pub fn hash(x: u32, salt: u32) -> f32 {
    let mut h = x.wrapping_mul(0x9E37_79B1) ^ salt.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^= h >> 15;
    (h >> 8) as f32 / (1u32 << 24) as f32
}

pub fn reach_of(stars: f32) -> f32 {
    REACH0 + (1.0 - REACH0) * (1.0 - (-stars / REACH_STARS).exp())
}

/// A star's size for its code's weight: from SIZE_LIGHT to SIZE_HEAVY by the square of the
/// weight's place between WEIGHT_LIGHT and WEIGHT_HEAVY, so most functions are small points (the
/// median about 0.6, a 1 KB function 1.4) and the heaviest few percent grow a halo and rays
/// (boot.splash: from size 2.0, about 2.8 KB, in full from 2.8, about 7.5 KB).
pub fn size_of(weight: u8) -> f32 {
    let t = ((weight as f32 - WEIGHT_LIGHT) / (WEIGHT_HEAVY - WEIGHT_LIGHT)).clamp(0.0, 1.0);
    SIZE_LIGHT + (SIZE_HEAVY - SIZE_LIGHT) * t * t
}

/// The angle and radius (in disk radii, before the turn) and seed of the `g`th star born: a tenth
/// in the bulge, most along the arms (two main, two faint), the rest between them; the radius
/// falls off exponentially inside the reach the disk had at its birth.
pub fn star_at(g: u32) -> (f32, f32, f32) {
    let h = |salt| hash(g, salt);
    let reach = reach_of(g as f32);
    let kind = h(1);
    let (a, r) = if kind < 0.1 {
        let r = (0.12 * (-(h(2).max(1e-4)).ln()).sqrt()).min(0.4).min(reach);
        (h(3) * TAU, r)
    } else {
        // a truncated exponential on [0, 1] of scale 0.5
        let s: f32 = 0.5;
        let x = -s * (1.0 - h(2) * (1.0 - (-1.0 / s).exp())).ln();
        let r = 0.03 + x * reach;
        let (base, spread) = if kind < 0.86 {
            let arm = h(4);
            let base = if arm < 0.4 {
                0.0
            } else if arm < 0.8 {
                PI
            } else if arm < 0.9 {
                0.5 * PI
            } else {
                1.5 * PI
            };
            // about Gaussian across the arm, wider outward
            (base, (h(5) + h(6) - 1.0) * (0.26 + 0.2 * r))
        } else {
            (h(5) * TAU, 0.0)
        };
        (base + spread - WIND * (r / R0).ln(), r)
    };
    (a, r, h(8))
}

pub const DUST: usize = 1200;
/// Stars up to about this many keep their full light; past it the light ones dim as
/// sqrt(STARS_LIT / stars), the heaviest not at all (boot.splash `star_px`).
const STARS_LIT: f32 = 6000.0;

pub fn exposure(stars: f32) -> f32 {
    (STARS_LIT / stars.max(1.0)).sqrt().min(1.0)
}

pub fn geometry(w: f32, h: f32, halted: bool) -> (f32, f32) {
    let narrow = w < 600.0;
    let tiny = w < 300.0 || h < 220.0;
    if halted {
        ((w * 0.40).min(h * 0.40).max(12.0), h * 0.5)
    } else {
        let radius = (w * if narrow { 0.36 } else { 0.30 })
            .min(h * if tiny { 0.30 } else { 0.33 })
            .max(16.0);
        (radius, h * if tiny { 0.46 } else { 0.48 })
    }
}

pub fn star_record(entry: u32, kind: f32, weight: u8, at: f32, gold: f32, twinkle: f32) -> ([f32; 4], [f32; 4]) {
    let (a, r, seed) = star_at(entry);
    let mark = |t: f32| if t > 0.0 { t + 1.0 } else { 0.0 };
    ([a, r, size_of(weight), at], [kind, mark(gold), mark(twinkle), seed])
}

pub fn spin(time: f32) -> f32 {
    0.035 * (time - SPIN_EASE * (1.0 - (-time / SPIN_EASE).exp()))
}

#[derive(Clone, Copy, Debug)]
pub struct Dust {
    pub angle: f32,
    pub radius: f32,
    pub target: f32,
    pub size: f32,
    pub delay: f32,
    pub turn: f32,
    pub seed: f32,
}

/// Each grain takes the shortest turn to the ridge of its arm.
pub fn dust_at(i: u32) -> Dust {
    let h = |salt| hash(i, salt);
    let a = h(11) * TAU;
    let r = 0.08 + 1.02 * h(12).powf(0.65);
    let to = (r * (0.9 + 0.1 * h(13))).min(1.0);
    let kind = h(16);
    let delta = if kind < 0.86 {
        // two main arms, a few grains on the faint pair between them
        let base = if kind < 0.7 { 0.0 } else { 0.5 * PI };
        let spread = (h(17) + h(18) - 1.0) * (0.26 + 0.2 * to);
        let ridge = base + spread - WIND * (to / R0).ln();
        (ridge - a + 0.5 * PI).rem_euclid(PI) - 0.5 * PI
    } else {
        // between the arms: a small drift
        (h(17) - 0.5) * 0.4
    };
    let size = 0.8 + 1.0 * h(14).powi(3);
    Dust { angle: a, radius: r, target: to, size, delay: h(19), turn: delta, seed: h(15) }
}

/// The blurred app's darkening under the galaxy.
pub const BLUR_DIM: f32 = 0.55;
/// The blur's sigma, in quarter-size texels (one pass per direction).
pub const SIGMA: f32 = 4.0;

const FADE_IN: f32 = 0.5;
/// the crossfade from readiness to the live app (s): it starts on readiness's own frame
const LIFT: f32 = 0.24;
pub fn smooth(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The first present fades in as a dim blur. Readiness starts the lift at once: the live app
/// crossfades in over the field as the field recedes, with no hold on the blur.
#[derive(Clone, Copy, Debug)]
pub struct Reveal {
    pub sharp: f32,
    pub galaxy: f32,
    pub done: bool,
}

impl Reveal {
    pub fn backdrop(since_present: f32) -> f32 {
        1.0 - smooth(0.0, FADE_IN, since_present)
    }

    pub fn at(since_ready: f32, reduce_motion: bool) -> Self {
        let lift = if reduce_motion { LIFT * 0.5 } else { LIFT };
        let sharp = smooth(0.0, lift, since_ready);
        Self { sharp, galaxy: 1.0 - sharp, done: since_ready >= lift }
    }
}

/// A JIT install crosses the host boundary as one scalar. Zero is an
/// unpublished slot. The high bit distinguishes it from a zero-sized item.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Install {
    pub slot: u32,
    pub weight: u8,
    pub o3: bool,
    pub aux: bool,
}

impl Install {
    pub fn pack(self) -> u64 {
        (1 << 63) | self.slot as u64 | (self.weight as u64) << 32
            | (self.o3 as u64) << 40 | (self.aux as u64) << 41
    }

    pub fn unpack(n: u64) -> Option<Self> {
        (n >> 63 != 0).then_some(Self {
            slot: n as u32, weight: (n >> 32) as u8,
            o3: n & (1 << 40) != 0, aux: n & (1 << 41) != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_gives_way_to_blur_and_then_live_pixels() {
        let start = Reveal::at(0.0, false);
        assert_eq!((Reveal::backdrop(0.0), start.galaxy, start.sharp), (1.0, 1.0, 0.0));
        assert_eq!(Reveal::backdrop(0.5), 0.0);
        // the live app starts in on the frame after readiness: no dead time on the blur
        let next = Reveal::at(1.0 / 60.0, false);
        assert!(next.sharp > 0.0 && next.galaxy < 1.0 && !next.done);
        let half = Reveal::at(0.12, false);
        assert!((half.sharp - 0.5).abs() < 1e-4 && (half.galaxy - 0.5).abs() < 1e-4 && !half.done);
        assert!(Reveal::at(0.12, true).done);
        let end = Reveal::at(LIFT, false);
        assert_eq!((end.sharp, end.galaxy, end.done), (1.0, 0.0, true));
    }

    #[test]
    fn install_boundary_preserves_weight_and_tier() {
        assert_eq!(Install::unpack(0), None);
        for slot in [0, u32::MAX] {
            for weight in [0, 255] {
                for (o3, aux) in [(true, false), (false, true)] {
                    let f = Install { slot, weight, o3, aux };
                    assert_eq!(Install::unpack(f.pack()), Some(f));
                }
            }
        }
    }

    #[test]
    fn an_install_keeps_its_place_when_its_weight_changes() {
        let a = star_at(73);
        assert!(size_of(96) > size_of(53));
        assert_eq!(a, star_at(73));
        assert_ne!(a, star_at(74));
        assert!(reach_of(12000.0) > reach_of(12.0));
        assert!(dust_at(84).turn.abs() <= PI / 2.0);
    }
}
