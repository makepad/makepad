//! Deterministic procedural foley: footsteps on seven surfaces, dry or wet,
//! and the looping rain and draught beds of a weathered scene.
//!
//! A footstep is three phases from one `xorshift64` seed: the heel strikes
//! (the floor's modes ring and the heel thumps), the ball rolls (grit in a
//! band the surface sets), the toe scuffs. Water on the ground or in the shoe
//! crossfades the grit into a 3–8 kHz splash and adds two to four droplets
//! (sine chirps gliding up from ~900 Hz to ~2400 Hz over 12–28 ms), and
//! damps the floor's ring. [`FootWetnessTracker`] keeps the shoe's water: a
//! puddle soaks it, every dry step after it wrings out a fifth of what is
//! left, and each step's seed is `(entity, step)`, so every device renders
//! the same steps without sending a sample.
//!
//! Everything here renders PCM off the audio thread, for a sample bank or a
//! cache. The synthesis uses only IEEE-754 basic arithmetic (its own `exp`,
//! the polynomial sine), so a seed renders the same bits on every platform,
//! desktop or wasm.
#![forbid(unsafe_code)]

use crate::dsp::{finite, sin_turns, TAU};

/// What a foot lands on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SurfaceMaterial {
    Tile,
    #[default]
    Stone,
    Wood,
    Metal,
    Dirt,
    Carpet,
    Water,
}

impl SurfaceMaterial {
    pub const ALL: [SurfaceMaterial; 7] = [
        SurfaceMaterial::Tile,
        SurfaceMaterial::Stone,
        SurfaceMaterial::Wood,
        SurfaceMaterial::Metal,
        SurfaceMaterial::Dirt,
        SurfaceMaterial::Carpet,
        SurfaceMaterial::Water,
    ];

    pub fn parse(s: &str) -> Option<SurfaceMaterial> {
        Some(match s {
            "tile" | "tiles" | "ceramic" | "marble" => SurfaceMaterial::Tile,
            "stone" | "concrete" | "asphalt" | "rock" | "brick" => SurfaceMaterial::Stone,
            "wood" | "planks" | "boards" | "timber" => SurfaceMaterial::Wood,
            "metal" | "steel" | "iron" | "grate" => SurfaceMaterial::Metal,
            "dirt" | "earth" | "mud" | "grass" | "gravel" | "sand" => SurfaceMaterial::Dirt,
            "carpet" | "rug" | "fabric" | "cloth" => SurfaceMaterial::Carpet,
            "water" | "puddle" | "shallows" => SurfaceMaterial::Water,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            SurfaceMaterial::Tile => "tile",
            SurfaceMaterial::Stone => "stone",
            SurfaceMaterial::Wood => "wood",
            SurfaceMaterial::Metal => "metal",
            SurfaceMaterial::Dirt => "dirt",
            SurfaceMaterial::Carpet => "carpet",
            SurfaceMaterial::Water => "water",
        }
    }

    fn surface(self) -> Surface {
        let s = |body_hz, body_s, body, ring_hz, ring_s, ring, thump, grit_hz, grit, scuff| Surface {
            body_hz,
            body_s,
            body,
            ring_hz,
            ring_s,
            ring,
            thump,
            grit_hz,
            grit,
            scuff,
        };
        match self {
            SurfaceMaterial::Tile => s(240.0, 0.035, 0.5, 2300.0, 0.05, 0.25, 0.5, 3400.0, 0.10, 0.10),
            SurfaceMaterial::Stone => s(160.0, 0.025, 0.55, 1500.0, 0.02, 0.12, 0.6, 2600.0, 0.18, 0.12),
            SurfaceMaterial::Wood => s(210.0, 0.06, 0.6, 640.0, 0.045, 0.3, 0.7, 1500.0, 0.10, 0.08),
            SurfaceMaterial::Metal => s(320.0, 0.09, 0.4, 1900.0, 0.2, 0.3, 0.4, 4200.0, 0.08, 0.10),
            SurfaceMaterial::Dirt => s(100.0, 0.015, 0.35, 700.0, 0.01, 0.0, 0.8, 1800.0, 0.35, 0.18),
            SurfaceMaterial::Carpet => s(120.0, 0.01, 0.3, 500.0, 0.01, 0.0, 0.5, 900.0, 0.06, 0.04),
            SurfaceMaterial::Water => s(110.0, 0.012, 0.2, 500.0, 0.01, 0.0, 0.3, 2500.0, 0.0, 0.0),
        }
    }
}

/// How a surface answers a foot.
#[derive(Clone, Copy)]
struct Surface {
    /// The heel's main floor mode: Hz, ring time (s) and level.
    body_hz: f32,
    body_s: f32,
    body: f32,
    /// A second, brighter mode: a tile's ring, a board's hollow, a plate.
    ring_hz: f32,
    ring_s: f32,
    ring: f32,
    /// The heel's weight landing.
    thump: f32,
    /// Grit under the rolling ball: band centre and level.
    grit_hz: f32,
    grit: f32,
    /// The toe's scuff as it leaves.
    scuff: f32,
}

/// xorshift64: the foley's own noise, one stream per seed.
#[derive(Clone, Copy, Debug)]
pub struct Xorshift64(u64);

impl Xorshift64 {
    pub fn new(seed: u64) -> Self {
        Xorshift64(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// Uniform in [0, 1).
    #[inline]
    pub fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 * (1.0 / 16_777_216.0)
    }

    /// Uniform in [-1, 1).
    #[inline]
    pub fn bipolar(&mut self) -> f32 {
        self.unit() * 2.0 - 1.0
    }
}

/// The splitmix64 finaliser: spreads nearby integers over the whole range.
fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The seed of one body's `step`-th footstep: the same on every device.
pub fn step_seed(entity_id: u64, step_index: u64) -> u64 {
    mix64(entity_id ^ mix64(step_index))
}

/// `e^x` by halving into the series' fast range and squaring back up.
fn exp_det(x: f32) -> f32 {
    let mut y = finite(x, 0.0).clamp(-80.0, 80.0);
    let mut halvings = 0;
    while y.abs() > 0.125 {
        y *= 0.5;
        halvings += 1;
    }
    let mut e = 1.0 + y * (1.0 + y * 0.5 * (1.0 + y / 3.0 * (1.0 + y * 0.25 * (1.0 + y * 0.2))));
    for _ in 0..halvings {
        e *= e;
    }
    e
}

/// Raised-cosine window over `x` in 0..1.
#[inline]
fn hann(x: f32) -> f32 {
    let s = sin_turns(0.5 * x.clamp(0.0, 1.0));
    s * s
}

/// A struck mode: an impulse of 1 rings at amplitude 1, decaying to 1/e
/// over `secs`.
#[derive(Clone, Copy)]
struct Mode {
    b0: f32,
    a1: f32,
    a2: f32,
    y1: f32,
    y2: f32,
}

impl Mode {
    fn new(hz: f32, secs: f32, rate: f32) -> Self {
        let turns = hz.clamp(20.0, rate * 0.45) / rate;
        let r = exp_det(-1.0 / (secs.max(0.0005) * rate));
        Mode { b0: sin_turns(turns), a1: 2.0 * r * sin_turns(turns + 0.25), a2: -r * r, y1: 0.0, y2: 0.0 }
    }

    /// A band-pass of `bw` Hz around `hz` that keeps white noise's RMS.
    fn band(hz: f32, bw: f32, rate: f32) -> Self {
        let turns = hz.clamp(20.0, rate * 0.45) / rate;
        let bw = bw.clamp(10.0, rate * 0.4);
        let r = exp_det(-core::f32::consts::PI * bw / rate);
        let peak = (1.0 - r) * 2.0 * sin_turns(turns).max(0.01);
        let keep_rms = 1.0 / (core::f32::consts::PI * bw / rate).sqrt();
        Mode { b0: peak * keep_rms, a1: 2.0 * r * sin_turns(turns + 0.25), a2: -r * r, y1: 0.0, y2: 0.0 }
    }

    #[inline]
    fn tick(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.a1 * self.y1 + self.a2 * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// One-pole low-pass (high-pass as the remainder).
#[derive(Clone, Copy)]
struct Pole {
    a: f32,
    z: f32,
}

impl Pole {
    fn new(hz: f32, rate: f32) -> Self {
        Pole { a: 1.0 - exp_det(-TAU * hz.clamp(1.0, rate * 0.45) / rate), z: 0.0 }
    }

    #[inline]
    fn lp(&mut self, x: f32) -> f32 {
        self.z += (x - self.z) * self.a;
        self.z
    }

    #[inline]
    fn hp(&mut self, x: f32) -> f32 {
        x - self.lp(x)
    }
}

/// Scale so the loudest sample sits at `peak`.
fn peak_to(out: &mut [f32], peak: f32) {
    let max = out.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    if max > 1.0e-9 {
        let g = peak / max;
        for x in out.iter_mut() {
            *x *= g;
        }
    }
}

fn rate_of(rate: f32) -> f32 {
    finite(rate, 48_000.0).clamp(8_000.0, 384_000.0)
}

/// One footstep to render.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FootstepParams {
    pub material: SurfaceMaterial,
    /// How wet the ground is, 0..1 (rain on stone, a damp floor).
    pub surface_wetness: f32,
    /// Water the shoe carries, 0..1 ([`FootWetnessTracker`]).
    pub shoe_water: f32,
    /// How hard the foot lands: ~0.5 creeping, 1 walking, 1.5 landing a jump.
    pub force: f32,
    pub seed: u64,
}

impl FootstepParams {
    /// The wetness the step sounds with: the wetter of ground and shoe.
    pub fn wetness(&self) -> f32 {
        if self.material == SurfaceMaterial::Water {
            return 1.0;
        }
        finite(self.surface_wetness, 0.0).max(finite(self.shoe_water, 0.0)).clamp(0.0, 1.0)
    }
}

/// How long a footstep at `wetness` lasts, s (water adds a dripping tail).
pub fn footstep_secs(wetness: f32) -> f32 {
    0.14 + 0.06 * finite(wetness, 0.0).clamp(0.0, 1.0)
}

/// Render one footstep: mono PCM at `rate`, peak 0.8. Off the audio thread.
pub fn footstep(params: &FootstepParams, rate: f32) -> Vec<f32> {
    let rate = rate_of(rate);
    let wet = params.wetness();
    let force = finite(params.force, 1.0).clamp(0.2, 1.6);
    let s = params.material.surface();
    let mut rng = Xorshift64::new(params.seed);
    let n = (footstep_secs(wet) * rate) as usize;
    let at = |secs: f32| ((secs * rate) as usize).min(n);
    let mut out = vec![0.0f32; n];

    // Every take differs a little: tuning, timing and the heel's weight.
    let detune = 0.94 + 0.12 * rng.unit();
    let ring_detune = 0.92 + 0.16 * rng.unit();
    let thump_hz = 55.0 + 30.0 * rng.unit();
    let ball_secs = 0.032 + 0.02 * rng.unit();
    let ball_len = 0.03 + 0.02 * rng.unit();
    let toe_secs = 0.08 + 0.02 * rng.unit();
    let toe_len = 0.015 + 0.012 * rng.unit();

    // 1. The heel strikes: the floor's modes ring (struck again, softer,
    // as the ball comes down), the heel's weight thumps, and a millisecond
    // of contact noise rides on top. Water on the floor damps its ring.
    let mut body = Mode::new(s.body_hz * detune, s.body_s, rate);
    let mut ring = Mode::new(s.ring_hz * ring_detune, s.ring_s * (1.0 - 0.5 * wet), rate);
    let ball_at = at(ball_secs);
    let contact = at(0.001).max(2);
    let thump_decay = exp_det(-1.0 / (0.018 * rate));
    let mut thump = s.thump * force;
    let mut phase = 0.0f32;
    for (i, y) in out.iter_mut().enumerate() {
        let strike = if i == 0 { force } else if i == ball_at { 0.35 * force } else { 0.0 };
        let noise = if i < contact { rng.bipolar() * 0.15 * force * (1.0 - i as f32 / contact as f32) } else { 0.0 };
        let x = strike + noise;
        *y += body.tick(x) * s.body + ring.tick(x) * s.ring + noise + sin_turns(phase) * thump;
        thump *= thump_decay;
        phase += thump_hz / rate;
        if phase >= 1.0 {
            phase -= 1.0;
        }
    }

    // 2. The ball rolls: grit in the surface's band, washed out by water.
    let grit = s.grit * force * (1.0 - 0.75 * wet);
    if grit > 0.0 {
        let mut band = Mode::band(s.grit_hz * detune, s.grit_hz * 0.6, rate);
        let (start, len) = (ball_at, at(ball_len).max(1));
        for i in 0..len.min(n - start) {
            out[start + i] += band.tick(rng.bipolar()) * hann(i as f32 / len as f32) * grit;
        }
    }

    // 3. The toe scuffs off.
    let scuff = s.scuff * force * (1.0 - 0.5 * wet);
    if scuff > 0.0 {
        let mut high = Pole::new(2500.0, rate);
        let (start, len) = (at(toe_secs), at(toe_len).max(1));
        for i in 0..len.min(n - start) {
            out[start + i] += high.hp(rng.bipolar()) * hann(i as f32 / len as f32) * scuff;
        }
    }

    // 4. Water: a bright splash at the heel and a smaller one under the
    // ball, then droplets chirping up as they fall back.
    if wet > 0.0 {
        for (start, level, decay) in [(0, 0.5, 0.045), (ball_at, 0.35, 0.03)] {
            let mut band = Mode::band(5000.0, 5000.0, rate);
            let attack = at(0.001).max(1);
            let fall = exp_det(-1.0 / (decay * rate));
            let mut env = level * wet * force;
            for i in 0..n - start {
                let rise = if i < attack { i as f32 / attack as f32 } else { 1.0 };
                out[start + i] += band.tick(rng.bipolar()) * env * rise;
                if i >= attack {
                    env *= fall;
                }
            }
        }
    }
    if wet > 0.15 {
        let drops = 2 + (rng.next_u64() % 3) as usize;
        for _ in 0..drops {
            let start = at(0.012 + 0.11 * rng.unit());
            let len = at(0.012 + 0.016 * rng.unit()).max(1);
            let from = 900.0 * (0.85 + 0.3 * rng.unit());
            let to = 2400.0 * (0.85 + 0.3 * rng.unit());
            let level = (0.15 + 0.1 * rng.unit()) * wet;
            let mut phase = 0.0f32;
            for i in 0..len.min(n - start) {
                let x = i as f32 / len as f32;
                out[start + i] += sin_turns(phase) * hann(x) * level;
                phase += (from + (to - from) * x) / rate;
                if phase >= 1.0 {
                    phase -= 1.0;
                }
            }
        }
    }
    if params.material == SurfaceMaterial::Water {
        // Wading: a low slosh under it all.
        let mut band = Mode::band(600.0, 900.0, rate);
        let fall = exp_det(-1.0 / (0.07 * rate));
        let mut env = 0.6 * force;
        for y in out.iter_mut() {
            *y += band.tick(rng.bipolar()) * env;
            env *= fall;
        }
    }
    peak_to(&mut out, 0.8);
    out
}

/// What a puddle leaves in a shoe: soaked to 1, and each dry step after it
/// keeps this share, so a walk dries out over about a dozen steps.
pub const SHOE_DRYING: f32 = 0.78;
/// Below this the shoe is dry.
const SHOE_DRY: f32 = 0.02;

/// One body's feet: the water its shoes carry and how many steps it took,
/// which seed every step the same on every device.
#[derive(Clone, Debug, PartialEq)]
pub struct FootWetnessTracker {
    entity: u64,
    steps: u64,
    shoe_water: f32,
}

impl FootWetnessTracker {
    pub fn new(entity_id: u64) -> Self {
        FootWetnessTracker { entity: entity_id, steps: 0, shoe_water: 0.0 }
    }

    pub fn shoe_water(&self) -> f32 {
        self.shoe_water
    }

    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// A foot lands: in water or a puddle the shoe soaks, on anything else
    /// it dries a little. Returns the step to render.
    pub fn step(&mut self, material: SurfaceMaterial, surface_wetness: f32, puddle: bool, force: f32) -> FootstepParams {
        self.shoe_water = if puddle || material == SurfaceMaterial::Water {
            1.0
        } else {
            let left = self.shoe_water * SHOE_DRYING;
            if left < SHOE_DRY { 0.0 } else { left }
        };
        let seed = step_seed(self.entity, self.steps);
        self.steps += 1;
        FootstepParams { material, surface_wetness, shoe_water: self.shoe_water, force, seed }
    }
}

/// `raw` holds `n + fade` samples: the tail past `n` crossfades (equal
/// power) into the head, so the first `n` loop without a seam.
fn seamless(mut raw: Vec<f32>, n: usize, fade: usize) -> Vec<f32> {
    for i in 0..fade {
        let x = (i as f32 + 0.5) / fade as f32;
        raw[i] = raw[i] * sin_turns(0.25 * x) + raw[n + i] * sin_turns(0.25 * (1.0 - x));
    }
    raw.truncate(n);
    raw
}

fn loop_lengths(rate: f32, secs: f32) -> (usize, usize) {
    let n = (finite(secs, 4.0).clamp(0.5, 30.0) * rate) as usize;
    (n, ((0.25 * rate) as usize).min(n / 2))
}

/// A seamless loop of rain, `secs` long: a hiss of distant drops and the
/// patter of near ones. `muffle_hz` low-passes it at 12 dB/oct, as heard
/// through a roof; the same seed keeps both takes in step for a crossfade.
pub fn rain_bed(seed: u64, rate: f32, secs: f32, muffle_hz: Option<f32>) -> Vec<f32> {
    let rate = rate_of(rate);
    let (n, fade) = loop_lengths(rate, secs);
    let mut rng = Xorshift64::new(seed);
    let mut hiss_low = Pole::new(7000.0, rate);
    let mut hiss_high = Pole::new(400.0, rate);
    let mut drops = [
        Mode::new(1600.0, 0.005, rate),
        Mode::new(2300.0, 0.004, rate),
        Mode::new(3700.0, 0.003, rate),
        Mode::new(5200.0, 0.0025, rate),
    ];
    let density = 700.0 / rate;
    let mut raw = Vec::with_capacity(n + fade);
    for _ in 0..n + fade {
        let hiss = hiss_high.hp(hiss_low.lp(rng.bipolar())) * 0.35;
        let hit = rng.unit() < density;
        let (amp, which) = if hit { ((0.2 + 0.8 * rng.unit()) * 0.6, (rng.next_u64() % 4) as usize) } else { (0.0, 0) };
        let mut patter = 0.0;
        for (k, drop) in drops.iter_mut().enumerate() {
            patter += drop.tick(if k == which { amp } else { 0.0 });
        }
        raw.push(hiss + patter);
    }
    if let Some(hz) = muffle_hz {
        let (mut a, mut b) = (Pole::new(finite(hz, 1600.0), rate), Pole::new(finite(hz, 1600.0), rate));
        for x in raw.iter_mut() {
            *x = b.lp(a.lp(*x));
        }
    }
    let mut out = seamless(raw, n, fade);
    peak_to(&mut out, 0.8);
    out
}

/// A seamless loop of draught through a doorway, `secs` long: low rushing
/// air whose gusts swell and fall.
pub fn draft_bed(seed: u64, rate: f32, secs: f32) -> Vec<f32> {
    let rate = rate_of(rate);
    let (n, fade) = loop_lengths(rate, secs);
    let mut rng = Xorshift64::new(seed);
    let mut low = Pole::new(500.0, rate);
    let mut rumble = Pole::new(60.0, rate);
    let gusts = [0.13 + 0.1 * rng.unit(), 0.21 + 0.1 * rng.unit()];
    let offset = rng.unit();
    let mut raw = Vec::with_capacity(n + fade);
    for i in 0..n + fade {
        let t = i as f32 / rate;
        let swell = 0.55 + 0.25 * sin_turns(t * gusts[0]) + 0.2 * sin_turns(t * gusts[1] + offset);
        raw.push(rumble.hp(low.lp(rng.bipolar())) * swell);
    }
    let mut out = seamless(raw, n, fade);
    peak_to(&mut out, 0.8);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(v: &[f32]) -> Vec<u32> {
        v.iter().map(|x| x.to_bits()).collect()
    }

    /// High-frequency share: first-difference energy over energy.
    fn brightness(v: &[f32]) -> f32 {
        let e: f32 = v.iter().map(|x| x * x).sum();
        let d: f32 = v.windows(2).map(|w| (w[1] - w[0]) * (w[1] - w[0])).sum();
        d / e.max(1.0e-12)
    }

    fn step(material: SurfaceMaterial, wet: f32, seed: u64) -> Vec<f32> {
        footstep(&FootstepParams { material, surface_wetness: wet, shoe_water: 0.0, force: 1.0, seed }, 48_000.0)
    }

    #[test]
    fn footsteps_are_bit_identical_per_seed_and_differ_between_steps() {
        for material in SurfaceMaterial::ALL {
            assert_eq!(SurfaceMaterial::parse(material.name()), Some(material));
            for wet in [0.0, 0.6, 1.0] {
                let a = step(material, wet, step_seed(7, 3));
                let b = step(material, wet, step_seed(7, 3));
                let c = step(material, wet, step_seed(7, 4));
                assert_eq!(bits(&a), bits(&b), "{material:?} at {wet}");
                assert_ne!(bits(&a), bits(&c), "{material:?}: the next step is another take");
                let wetness = if material == SurfaceMaterial::Water { 1.0 } else { wet };
                assert_eq!(a.len(), (footstep_secs(wetness) * 48_000.0) as usize);
                let peak = a.iter().fold(0.0f32, |m, x| m.max(x.abs()));
                assert!(a.iter().all(|x| x.is_finite()) && (peak - 0.8).abs() < 1.0e-5, "{material:?}: {peak}");
            }
        }
        assert_ne!(step_seed(7, 3), step_seed(3, 7));
        assert_eq!(step_seed(1, 0), step_seed(1, 0));
    }

    #[test]
    fn water_brightens_a_step_and_hard_floors_ring_longer_than_soft_ones() {
        let dry = step(SurfaceMaterial::Stone, 0.0, 11);
        let wet = step(SurfaceMaterial::Stone, 1.0, 11);
        assert!(wet.len() > dry.len());
        assert!(brightness(&wet) > brightness(&dry) * 3.0, "{} vs {}", brightness(&wet), brightness(&dry));
        let tail = |v: &[f32]| v[(0.13 * 48_000.0) as usize..].iter().map(|x| x * x).sum::<f32>();
        let metal = step(SurfaceMaterial::Metal, 0.0, 11);
        let carpet = step(SurfaceMaterial::Carpet, 0.0, 11);
        assert!(tail(&metal) > 1.0e-3 && tail(&metal) > tail(&carpet) * 10.0, "{} vs {}", tail(&metal), tail(&carpet));
        // Garbage in renders a quiet, finite step at any rate.
        for rate in [8_000.0, 44_100.0, f32::NAN] {
            let odd = FootstepParams { material: SurfaceMaterial::Tile, surface_wetness: f32::NAN, shoe_water: 2.0, force: f32::INFINITY, seed: 0 };
            assert!(footstep(&odd, rate).iter().all(|x| x.is_finite()));
        }
    }

    #[test]
    fn a_soaked_shoe_dries_over_a_dozen_dry_steps() {
        let mut feet = FootWetnessTracker::new(42);
        assert_eq!(feet.step(SurfaceMaterial::Stone, 0.0, false, 1.0).shoe_water, 0.0);
        let soaked = feet.step(SurfaceMaterial::Stone, 0.0, true, 1.0);
        assert_eq!(soaked.shoe_water, 1.0);
        assert_eq!(soaked.wetness(), 1.0);
        let mut expected = 1.0f32;
        for k in 1..=15 {
            expected *= SHOE_DRYING;
            let p = feet.step(SurfaceMaterial::Tile, 0.1, false, 1.0);
            assert!((p.shoe_water - expected).abs() < 1.0e-6, "step {k}: {} vs {expected}", p.shoe_water);
            assert_eq!(p.wetness(), p.shoe_water.max(0.1));
        }
        assert_eq!(feet.step(SurfaceMaterial::Tile, 0.0, false, 1.0).shoe_water, 0.0, "dry after 16 steps");
        assert_eq!(feet.step(SurfaceMaterial::Water, 0.0, false, 1.0).shoe_water, 1.0, "wading soaks it too");
        assert_eq!(feet.steps(), 19);
        // Another device following the same body renders the same steps.
        let mut a = FootWetnessTracker::new(9);
        let mut b = FootWetnessTracker::new(9);
        for k in 0..20 {
            let puddle = k % 7 == 3;
            assert_eq!(a.step(SurfaceMaterial::Wood, 0.2, puddle, 1.0), b.step(SurfaceMaterial::Wood, 0.2, puddle, 1.0));
        }
        assert_eq!(a.step(SurfaceMaterial::Wood, 0.0, false, 1.0).seed, step_seed(9, 20));
    }

    #[test]
    fn beds_loop_without_a_seam_and_a_roof_muffles_the_rain() {
        // The seam: a sine whose loop point would jump.
        let raw: Vec<f32> = (0..1100).map(|i| sin_turns(i as f32 * 0.010_25)).collect();
        assert!((raw[999] - raw[0]).abs() > 0.9);
        let looped = seamless(raw, 1000, 100);
        let steps = looped.windows(2).map(|w| (w[1] - w[0]).abs()).chain([(looped[0] - looped[999]).abs()]);
        assert!(steps.fold(0.0f32, f32::max) < 0.15);

        let open = rain_bed(5, 48_000.0, 1.0, None);
        let muffled = rain_bed(5, 48_000.0, 1.0, Some(1600.0));
        assert_eq!(open.len(), 48_000);
        assert_eq!(bits(&open), bits(&rain_bed(5, 48_000.0, 1.0, None)));
        assert!(open.iter().chain(&muffled).all(|x| x.is_finite()));
        // The share of energy above ~4 kHz (two one-pole high-passes).
        let highs = |v: &[f32]| {
            let (mut a, mut b) = (Pole::new(4000.0, 48_000.0), Pole::new(4000.0, 48_000.0));
            let e: f32 = v.iter().map(|x| x * x).sum();
            v.iter().map(|&x| b.hp(a.hp(x))).map(|y| y * y).sum::<f32>() / e.max(1.0e-12)
        };
        assert!(highs(&muffled) < highs(&open) * 0.3, "{} vs {}", highs(&muffled), highs(&open));
        let draft = draft_bed(5, 48_000.0, 1.0);
        assert_eq!(draft.len(), 48_000);
        assert!(draft.iter().all(|x| x.is_finite()) && highs(&draft) < highs(&open) * 0.5);
    }
}
