//! Sierra water: clear mountain rivers and lakes. A body of water opts in
//! with a [`Sierra`] record on its surface: live controls ([`SierraLook`])
//! and, for a river, a solved depth-averaged [`FlowField`] (stage, current,
//! depth and the boulder pillows and wakes that make rapids). Boat wakes and
//! splashes are [`WaterPulse`]s in a fixed ring ([`WaterPulses`]): analytic
//! dispersive wave packets the sim sums for buoyancy and the renderer sums
//! for the visible surface, from the same records, so a hull rides exactly
//! the wake it sees.
//!
//! Adapted from Sierra Water by Rehan, MIT License — https://patch.gg/rehan/sierra-water
//! (Copyright (c) 2026 Rehan and Sierra Water contributors). The optical
//! constants (three-band absorption, dielectric Fresnel and the polarising
//! filter), the turbulence and standing-wave closures, the flow-map phases
//! and the wind spectrum bands follow that model; the analytic Kelvin pulses
//! and the world-grid potential solve are this port's own.
//!
//! Everything a physics probe reads goes through `makepad_math::deterministic`
//! so every machine floats the same boat.
use makepad_math::deterministic as dm;
use std::sync::Arc;

/// Refractive index of water.
pub const WATER_IOR: f32 = 1.333;
/// Gravity the dispersion relation of ripples and wakes uses.
pub const PULSE_GRAVITY: f32 = 9.81;
/// Surface tension over density (m³/s²): capillary stiffening of short waves.
pub const CAPILLARY: f32 = 7.4e-5;
/// Clear-lake absorption per metre, linear RGB (Sierra's measured bands).
pub const LAKE_ABSORPTION: [f32; 3] = [0.298, 0.058, 0.044];
/// Extra loss of a narrow beam and of diffuse downwelling light, per metre.
pub const BEAM_LOSS: f32 = 0.22;
pub const DIFFUSE_LOSS: f32 = 0.03;
/// A full-strength wake lives for 7.86 seconds. Five hulls shedding at
/// 4 Hz fit their entire trails, or four with room for splashes. At
/// saturation the oldest tails shorten without stopping new emissions.
pub const PULSE_CAP: usize = 5 * 32;
/// Texels per side of the Sierra wind-ripple map and of the foam atlas.
pub const SIERRA_MAP_N: usize = 64;
pub const SIERRA_ATLAS_N: usize = 128;
/// Wind-spectrum bands: (tile metres, peak wavelength, spread exponent,
/// target rms slope). The long band is sampled at p / 26.4, the short one at
/// p / 5.82 — two scales from one map.
pub const SIERRA_BANDS: [(f32, f32, f32, f32); 2] = [(26.4, 4.6, 3.9, 0.081), (5.82, 0.96, 2.25, 0.051)];
/// Ripple-map slope encoding: texel = 0.5 + slope · SLOPE_GAIN.
pub const SLOPE_GAIN: f32 = 2.2;

/// The live controls of a Sierra body of water. Every field is a script
/// option and a `game.water_set` key.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SierraLook {
    /// Discharge, m³/s. A river's current scales with it.
    pub flow: f32,
    /// Wind strength, 0..1.5: ripples, glitter and the wind sea's height.
    pub wind: f32,
    /// Water clarity, 0.4..1.6: divides the optical depth.
    pub clarity: f32,
    /// A polarising filter on the view: grazing glare drops, the bed shows.
    pub polar: bool,
    /// Wake and splash height multiplier, 0..3.
    pub wake: f32,
    /// Whitewater amount, 0..2.
    pub foam: f32,
    /// Bed caustics strength, 0..2.
    pub caustics: f32,
}

impl Default for SierraLook {
    fn default() -> Self {
        Self { flow: 60.0, wind: 1.0, clarity: 1.0, polar: false, wake: 1.0, foam: 1.0, caustics: 1.0 }
    }
}

impl SierraLook {
    pub const FLOW: (f32, f32) = (24.0, 120.0);
    pub const WIND: (f32, f32) = (0.0, 1.5);
    pub const CLARITY: (f32, f32) = (0.4, 1.6);
    pub const WAKE: (f32, f32) = (0.0, 3.0);
    pub const FOAM: (f32, f32) = (0.0, 2.0);
    pub const CAUSTICS: (f32, f32) = (0.0, 2.0);

    /// Every control inside its range (NaN takes the default).
    pub fn clamped(self) -> Self {
        let d = Self::default();
        let c = |v: f32, (lo, hi): (f32, f32), def: f32| if v.is_finite() { v.clamp(lo, hi) } else { def };
        Self {
            flow: c(self.flow, Self::FLOW, d.flow),
            wind: c(self.wind, Self::WIND, d.wind),
            clarity: c(self.clarity, Self::CLARITY, d.clarity),
            polar: self.polar,
            wake: c(self.wake, Self::WAKE, d.wake),
            foam: c(self.foam, Self::FOAM, d.foam),
            caustics: c(self.caustics, Self::CAUSTICS, d.caustics),
        }
    }
}

/// A Sierra body of water: its controls and, for a river, its flow field.
#[derive(Clone, Debug, Default)]
pub struct Sierra {
    pub look: SierraLook,
    /// None for a lake or sea: still water at the volume's level, moved only
    /// by its `current`, waves, wakes and ripples.
    pub field: Option<Arc<FlowField>>,
}

impl Sierra {
    /// The field sampled at the current discharge (clamped into range, as
    /// the renderer uploads it).
    pub fn sample(&self, x: f32, z: f32) -> Option<FlowSample> {
        self.field.as_ref()?.sample(x, z, self.look.clamped().flow)
    }
}

/// One cell of a solved flow field. Raw solver output; the turbulence and
/// the standing-wave height derive from it at the live discharge
/// ([`FlowField::sample`]), identically on the GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
pub struct FlowCell {
    /// Still-water surface height, world y.
    pub stage: f32,
    /// Depth-averaged velocity at the design discharge, m/s.
    pub ux: f32,
    pub uz: f32,
    /// Water column, metres (0 = dry: a bank, a boulder above the surface).
    pub depth: f32,
    /// Boulder pillow (upstream face) and wake (lee), 0..1.
    pub bow: f32,
    pub wake: f32,
    /// Static roughness: the turbulence a reach has even when slow.
    pub rough: f32,
    /// Standing-wave grain, -1..1 (baked noise, so CPU and GPU agree).
    pub grain: f32,
}

/// What the water does at one point of a flow field.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FlowSample {
    pub stage: f32,
    pub vx: f32,
    pub vz: f32,
    pub depth: f32,
    pub speed: f32,
    /// Turbulence 0..1: rapids, boulder wakes, whitewater.
    pub rapid: f32,
    /// Standing-wave height over the stage (pillows, rapid trains), metres.
    pub stand: f32,
    /// 0 on a dry cell, 1 a few cm deep.
    pub wet: f32,
}

/// A depth-averaged flow field on a world-aligned grid: cell (i, j) is
/// centred at `origin + (i + 0.5, j + 0.5) · cell`. Velocities are solved for
/// `design_flow` and scale linearly with the live discharge (the normalised
/// solution depends on geometry and roughness alone).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FlowField {
    pub origin: [f32; 2],
    pub cell: f32,
    pub nx: usize,
    pub nz: usize,
    pub design_flow: f32,
    pub cells: Vec<FlowCell>,
}

/// Sierra's turbulence closure: Froude boil plus roughness, 0..1.
#[inline]
pub fn rapid_of(speed: f32, depth: f32, rough: f32) -> f32 {
    let h = depth.max(0.18);
    let froude2 = speed * speed / (PULSE_GRAVITY * h);
    let boil = (0.36 * froude2).min(1.0);
    (0.39 * boil + rough).clamp(0.0, 1.0)
}

/// The deepest trough and highest crest a field's standing waves make
/// relative to its stage, metres.
pub const STAND_MIN: f32 = -0.21;
pub const STAND_MAX: f32 = 0.32;

/// Sierra's standing surface: boulder pillow up, lee trough down, rapid
/// grain riding the turbulence. Clamped to STAND_MIN..STAND_MAX as the
/// reference does.
#[inline]
pub fn stand_of(bow: f32, wake: f32, rapid: f32, grain: f32, intensity: f32) -> f32 {
    ((0.10 * bow - 0.045 * wake) * intensity + rapid * 0.072 * grain).clamp(STAND_MIN, STAND_MAX)
}

/// Sierra's thin-film fade: a cell starts carrying current a few cm deep.
#[inline]
pub fn wet_of(depth: f32) -> f32 {
    smoothstep(0.0, 0.18, depth)
}

#[inline]
fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

impl FlowField {
    pub fn new(origin: [f32; 2], cell: f32, nx: usize, nz: usize, design_flow: f32) -> Self {
        Self { origin, cell, nx, nz, design_flow, cells: vec![FlowCell::default(); nx * nz] }
    }

    #[inline]
    pub fn at(&self, i: usize, j: usize) -> &FlowCell {
        &self.cells[j * self.nx + i]
    }

    /// World rectangle (min x, min z, max x, max z).
    pub fn rect(&self) -> [f32; 4] {
        [
            self.origin[0],
            self.origin[1],
            self.origin[0] + self.nx as f32 * self.cell,
            self.origin[1] + self.nz as f32 * self.cell,
        ]
    }

    /// Bilinear blend of the four raw cells around (x, z); None outside the
    /// grid. Deterministic: only + − × ÷.
    pub fn raw(&self, x: f32, z: f32) -> Option<FlowCell> {
        if self.nx < 2 || self.nz < 2 || self.cells.len() < self.nx * self.nz {
            return None;
        }
        let r = self.rect();
        if !(x >= r[0] && x <= r[2] && z >= r[1] && z <= r[3]) {
            return None;
        }
        let fx = ((x - self.origin[0]) / self.cell - 0.5).clamp(0.0, (self.nx - 1) as f32);
        let fz = ((z - self.origin[1]) / self.cell - 0.5).clamp(0.0, (self.nz - 1) as f32);
        let i = (fx as usize).min(self.nx - 2);
        let j = (fz as usize).min(self.nz - 2);
        let (s, t) = (fx - i as f32, fz - j as f32);
        let (a, b, c, d) = ((1.0 - s) * (1.0 - t), s * (1.0 - t), (1.0 - s) * t, s * t);
        let (p, q, u, v) = (self.at(i, j), self.at(i + 1, j), self.at(i, j + 1), self.at(i + 1, j + 1));
        let mix = |f: fn(&FlowCell) -> f32| a * f(p) + b * f(q) + c * f(u) + d * f(v);
        Some(FlowCell {
            stage: mix(|c| c.stage),
            ux: mix(|c| c.ux),
            uz: mix(|c| c.uz),
            depth: mix(|c| c.depth),
            bow: mix(|c| c.bow),
            wake: mix(|c| c.wake),
            rough: mix(|c| c.rough),
            grain: mix(|c| c.grain),
        })
    }

    /// The water at (x, z) at discharge `flow`. The shader's `sierra_raw` and
    /// `sierra_derive` evaluate the same expressions over the same texels.
    pub fn sample(&self, x: f32, z: f32, flow: f32) -> Option<FlowSample> {
        let c = self.raw(x, z)?;
        let scale = if self.design_flow > 1.0e-6 { flow.max(0.0) / self.design_flow } else { 0.0 };
        let intensity = scale.min(1.7);
        let wet = wet_of(c.depth);
        let (vx, vz) = (c.ux * scale * wet, c.uz * scale * wet);
        let speed = dm::sqrt(vx * vx + vz * vz);
        let rough = c.rough + (0.58 * c.wake + 0.48 * c.bow) * intensity;
        let rapid = rapid_of(speed, c.depth, rough) * wet;
        let stand = stand_of(c.bow, c.wake, rapid, c.grain, intensity) * wet;
        Some(FlowSample { stage: c.stage, vx, vz, depth: c.depth, speed, rapid, stand, wet })
    }

    /// The GPU copy: two RGBA32F texels per cell, `nx` wide and `2 · nz`
    /// tall — rows 0..nz hold (stage, ux, uz, depth), rows nz..2nz hold
    /// (bow, wake, rough, grain). Written into `out` (cleared first) so a
    /// re-upload reuses the allocation.
    pub fn texels_into(&self, out: &mut Vec<f32>) {
        out.clear();
        out.reserve(self.cells.len() * 8);
        for c in &self.cells {
            out.extend_from_slice(&[c.stage, c.ux, c.uz, c.depth]);
        }
        for c in &self.cells {
            out.extend_from_slice(&[c.bow, c.wake, c.rough, c.grain]);
        }
    }

    /// Lowest and highest stage over the wet cells (None when all dry).
    pub fn stage_range(&self) -> Option<(f32, f32)> {
        let mut lo = f32::MAX;
        let mut hi = f32::MIN;
        for c in self.cells.iter().filter(|c| c.depth > 0.0) {
            lo = lo.min(c.stage);
            hi = hi.max(c.stage);
        }
        (lo <= hi).then_some((lo, hi))
    }
}

/// One wake or splash: a dispersive ring packet. The ring's centre drifts
/// (the current carries it; a hull's Kelvin shift moves it forward), its
/// radius grows at the group speed, and the carrier runs through it at the
/// phase speed. A moving hull emits one every few ticks; the envelopes of
/// rings growing at a quarter of the hull speed from centres shifted a
/// quarter of the way forward meet on the Kelvin wedge (sin⁻¹ 1/3, 19.47°).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WaterPulse {
    pub x: f32,
    pub z: f32,
    /// Birth, water-time seconds.
    pub t0: f32,
    /// Crest height at birth, metres. 0 = an empty slot.
    pub amp: f32,
    /// Carrier wavenumber (rad/m) and angular frequency (rad/s).
    pub k: f32,
    pub omega: f32,
    /// Ring growth (the packet's group speed), m/s.
    pub ring: f32,
    /// Packet half-width at birth, metres.
    pub width: f32,
    /// Centre drift, m/s.
    pub drift_x: f32,
    pub drift_z: f32,
    /// Seconds for the height to fall to 1/e.
    pub life: f32,
    /// Foam it leaves at its centre, 0..1 (stern wash, splash froth).
    pub foam: f32,
    /// Which water volume it belongs to (declaration order).
    pub volume: u32,
}

/// The sum of the live pulses at one point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PulseSample {
    pub height: f32,
    /// dh/dx, dh/dz.
    pub slope_x: f32,
    pub slope_z: f32,
    /// dh/dt at a fixed point, including drift and spreading.
    pub dhdt: f32,
    pub foam: f32,
}

/// Capillary-gravity dispersion ω(k) = √(g·k + σ·k³).
#[inline]
pub fn dispersion_omega(k: f32) -> f32 {
    dm::sqrt(PULSE_GRAVITY * k + CAPILLARY * k * k * k)
}

/// Group speed dω/dk of the same relation.
#[inline]
pub fn group_speed(k: f32) -> f32 {
    let w = dispersion_omega(k).max(1.0e-4);
    (PULSE_GRAVITY + 3.0 * CAPILLARY * k * k) / (2.0 * w)
}

impl WaterPulse {
    /// The packet height falls below a millimetre after this many seconds.
    pub fn lifetime(&self) -> f32 {
        if self.amp <= 0.0 || self.life <= 0.0 {
            return 0.0;
        }
        self.life * dm::ln((self.amp / 0.001).max(1.0)) + 0.5
    }

    pub fn alive(&self, t: f32) -> bool {
        let age = t - self.t0;
        self.amp > 0.0 && age >= 0.0 && age <= self.lifetime()
    }

    /// A splash: rings of a wavelength about the splash's size, moving at
    /// their group speed (`game.water_ripple`).
    pub fn ripple(x: f32, z: f32, t0: f32, radius: f32, strength: f32, drift: [f32; 2], volume: u32) -> Self {
        let radius = radius.clamp(0.4, 6.0);
        let k = std::f32::consts::TAU / radius;
        Self {
            x,
            z,
            t0,
            amp: strength.clamp(0.0, 1.5),
            k,
            omega: dispersion_omega(k),
            ring: group_speed(k),
            width: radius * 1.2,
            drift_x: drift[0],
            drift_z: drift[1],
            life: 1.6 + 0.35 * radius,
            foam: (strength * 1.6).clamp(0.0, 1.0),
            volume,
        }
    }

    /// One wake packet shed at the stern of a hull moving at `rel` (m/s,
    /// relative to the water) over water moving at `current`. The carrier
    /// is the transverse wave that keeps pace with the hull (phase speed =
    /// hull speed), its length kept between 1.5 and 8 m.
    pub fn wake(x: f32, z: f32, t0: f32, amp: f32, rel: [f32; 2], current: [f32; 2], foam: f32, volume: u32) -> Self {
        let speed = dm::sqrt(rel[0] * rel[0] + rel[1] * rel[1]);
        let k = (PULSE_GRAVITY / (speed * speed).max(0.01)).clamp(std::f32::consts::TAU / 8.0, std::f32::consts::TAU / 1.5);
        Self {
            x,
            z,
            t0,
            amp: amp.clamp(0.0, 0.6),
            k,
            omega: dispersion_omega(k),
            ring: speed * 0.25,
            width: (0.35 * std::f32::consts::TAU / k).max(0.8),
            drift_x: current[0] + rel[0] * 0.25,
            drift_z: current[1] + rel[1] * 0.25,
            life: 1.15,
            foam: foam.clamp(0.0, 1.0),
            volume,
        }
    }

    /// This packet at (x, z, t). THE pulse expression: the shader's
    /// `sierra_pulse_term` is the same arithmetic over the same twelve numbers.
    pub fn eval(&self, x: f32, z: f32, t: f32) -> PulseSample {
        let age = t - self.t0;
        if self.amp <= 0.0 || age < 0.0 {
            return PulseSample::default();
        }
        let cx = self.x + self.drift_x * age;
        let cz = self.z + self.drift_z * age;
        let (dx, dz) = (x - cx, z - cz);
        let r = dm::sqrt(dx * dx + dz * dz);
        let ring = self.ring * age;
        let width = self.width * (1.0 + 0.25 * age);
        let u = (r - ring) / width;
        let mut out = PulseSample::default();
        // Foam: a patch at the centre that spreads and fades (the stern
        // wash trail is the chain of these behind a hull).
        if self.foam > 0.0 {
            let fw = self.width * 0.6 + 0.35 * age;
            let fr = r / fw;
            if fr < 3.0 {
                out.foam = self.foam * dm::exp(-age / (0.8 * self.life.max(0.05))) * dm::exp(-fr * fr);
            }
        }
        if u * u >= 9.0 {
            return out;
        }
        let life = self.life.max(0.05);
        let decay = dm::exp(-age / life);
        let env = dm::exp(-u * u);
        let spread = dm::sqrt(self.width / (self.width + ring));
        let a = self.amp * decay * spread * env;
        let (s, c) = dm::sincos(self.k * r - self.omega * age);
        out.height = a * c;
        if r > 1.0e-4 {
            let dhdr = a * (-self.k * s - 2.0 * u / width * c);
            out.slope_x = dhdr * dx / r;
            out.slope_z = dhdr * dz / r;
        }
        // Differentiate the carrier and its growing, decaying envelope,
        // then account for the moving centre with the spatial gradient.
        let du = -(self.ring + 0.25 * self.width * u) / width;
        let loss = 1.0 / life + 0.5 * self.ring / (self.width + ring) + 2.0 * u * du;
        out.dhdt = a * (self.omega * s - loss * c) - self.drift_x * out.slope_x - self.drift_z * out.slope_z;
        out
    }

    /// The twelve floats the GPU receives: three RGBA texels.
    pub fn texels(&self) -> [f32; 12] {
        [
            self.x, self.z, self.t0, self.amp,
            self.k, self.omega, self.ring, self.width,
            self.drift_x, self.drift_z, self.life, self.foam,
        ]
    }
}

/// The fixed ring of wakes and splashes. Copy, no heap: it travels into
/// every presentation frame by value.
#[derive(Clone, Copy, Debug)]
pub struct WaterPulses {
    pub items: [WaterPulse; PULSE_CAP],
    /// Break ties between packets born on the same tick.
    pub cursor: u32,
    /// Bumped on every push and retirement: the renderer re-uploads on it.
    pub rev: u64,
}

impl Default for WaterPulses {
    fn default() -> Self {
        Self { items: [WaterPulse::default(); PULSE_CAP], cursor: 0, rev: 0 }
    }
}

impl WaterPulses {
    /// Add a packet in the first empty slot, else over the oldest. Returns
    /// whether a live packet was overwritten.
    pub fn push(&mut self, pulse: WaterPulse) -> bool {
        if pulse.amp <= 0.0 {
            return false;
        }
        self.rev += 1;
        if let Some(free) = self.items.iter().position(|p| p.amp <= 0.0) {
            self.items[free] = pulse;
            return false;
        }
        // Wake and splash lifetimes differ. Reusing an expired slot can
        // put the newest packet directly under the cursor.
        let mut at = self.cursor as usize % PULSE_CAP;
        for (i, p) in self.items.iter().enumerate() {
            if p.t0 < self.items[at].t0 {
                at = i;
            }
        }
        self.items[at] = pulse;
        self.cursor = ((at + 1) % PULSE_CAP) as u32;
        true
    }

    /// Empty the slots whose packets have died by `t`.
    pub fn retire(&mut self, t: f32) {
        let mut changed = false;
        for p in self.items.iter_mut() {
            if p.amp > 0.0 && !p.alive(t) && t >= p.t0 {
                *p = WaterPulse::default();
                changed = true;
            }
        }
        if changed {
            self.rev += 1;
        }
    }

    pub fn clear(&mut self) {
        if self.items.iter().any(|p| p.amp > 0.0) {
            self.items = [WaterPulse::default(); PULSE_CAP];
            self.cursor = 0;
            self.rev += 1;
        }
    }

    pub fn live(&self, volume: u32) -> impl Iterator<Item = &WaterPulse> {
        self.items.iter().filter(move |p| p.amp > 0.0 && p.volume == volume)
    }

    /// Any live packet in this volume (a floater on it cannot sleep).
    pub fn any_in(&self, volume: u32) -> bool {
        self.live(volume).next().is_some()
    }

    /// Upper bound of the packets' heights in this volume (probe headroom).
    pub fn amp_sum(&self, volume: u32) -> f32 {
        self.live(volume).map(|p| p.amp).sum()
    }

    /// Sum of every live packet of `volume` at (x, z, t). Fixed slot order:
    /// deterministic.
    pub fn eval(&self, volume: u32, x: f32, z: f32, t: f32) -> PulseSample {
        let mut acc = PulseSample::default();
        for p in self.live(volume) {
            let s = p.eval(x, z, t);
            acc.height += s.height;
            acc.slope_x += s.slope_x;
            acc.slope_z += s.slope_z;
            acc.dhdt += s.dhdt;
            acc.foam += s.foam;
        }
        acc.foam = acc.foam.min(1.0);
        acc
    }
}

// ------------------------------------------------------------------ optics

/// Exact dielectric reflectance of the air-water interface for a ray at
/// `cos_i` to the normal: (Rs, Rp), the s- and p-polarised parts.
pub fn fresnel_sp(cos_i: f32) -> (f32, f32) {
    let v = cos_i.clamp(0.0, 1.0);
    let inv = 1.0 / (WATER_IOR * WATER_IOR);
    let t = dm::sqrt((1.0 - inv) + inv * v * v);
    let rs = (v - WATER_IOR * t) / (v + WATER_IOR * t);
    let rp = (t - WATER_IOR * v) / (t + WATER_IOR * v);
    (rs * rs, rp * rp)
}

/// Unpolarised reflectance; with a polarising filter whose transmission axis
/// makes cos² = `s2` with the s-axis, the filtered reflectance (6% of the
/// light leaks past the filter, as in the reference).
pub fn reflectance(cos_i: f32, polar: Option<f32>) -> f32 {
    let (rs, rp) = fresnel_sp(cos_i);
    let f = 0.5 * (rs + rp);
    match polar {
        Some(s2) => {
            let s2 = s2.clamp(0.0, 1.0);
            f + ((rp + (rs - rp) * s2) - f) * 0.94
        }
        None => f,
    }
}

/// cos² between a level polariser's transmission axis (world up, projected
/// across the view ray `v`) and the s-axis of a reflection off normal `n`.
pub fn polar_alignment(v: [f32; 3], n: [f32; 3]) -> f32 {
    let an = [-v[0] * v[1], 1.0 - v[1] * v[1], -v[2] * v[1]];
    let s = [v[1] * n[2] - v[2] * n[1], v[2] * n[0] - v[0] * n[2], v[0] * n[1] - v[1] * n[0]];
    let dot = an[0] * s[0] + an[1] * s[1] + an[2] * s[2];
    let la = an[0] * an[0] + an[1] * an[1] + an[2] * an[2];
    let ls = s[0] * s[0] + s[1] * s[1] + s[2] * s[2];
    if la * ls < 1.0e-12 {
        return 0.5;
    }
    (dot * dot / (la * ls)).clamp(0.0, 1.0)
}

/// Refracted path length through `depth` metres of water for a view whose
/// direction makes `cos_v` with the vertical: depth / cos θt.
pub fn refracted_path(depth: f32, cos_v: f32) -> f32 {
    let inv = 1.0 / (WATER_IOR * WATER_IOR);
    depth.max(0.0) / dm::sqrt((1.0 - inv) + inv * cos_v * cos_v)
}

/// Three-band transmittance of light that came down `incoming` metres to the
/// bed and back up `path` metres to the eye through a column `drop` deep, at
/// `clarity` (0.4..1.6, dividing the optical depth).
pub fn lake_transmittance(path: f32, incoming: f32, drop: f32, clarity: f32) -> [f32; 3] {
    let c = clarity.max(0.05);
    let mut out = [0.0; 3];
    for (o, a) in out.iter_mut().zip(LAKE_ABSORPTION) {
        let tau = a * (path + incoming) + BEAM_LOSS * path + DIFFUSE_LOSS * drop;
        *o = dm::exp(-tau / c);
    }
    out
}

// --------------------------------------------------------- generated maps

/// SplitMix64: the seeded randomness of the maps.
struct Mix(u64);
impl Mix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn uniform(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
}

/// The wind-ripple map: Sierra's two directional k⁻⁴ bands as periodic
/// slope fields, SIERRA_MAP_N² BGRA8 texels — long band in (R, G), short band
/// in (B, A), each `0.5 + slope · SLOPE_GAIN`. Sampled at p / 26.4 (R, G) and
/// p / 5.82 (B, A); the tile sizes are [`SIERRA_BANDS`]. Lattice modes only,
/// so both tile exactly; the strongest modes of each band, normalised to the
/// band's rms slope. Made once per (seed, wind direction).
pub fn sierra_ripple_map(seed: u32, wind_dir: [f32; 2]) -> Vec<u32> {
    let n = SIERRA_MAP_N;
    let mut rng = Mix(seed as u64 ^ 0x5349_4552_5241);
    let mut slopes = vec![[0.0f32; 4]; n * n];
    let heading = dm::atan2(wind_dir[0], wind_dir[1]);
    for (band, &(tile, peak, spread, rms)) in SIERRA_BANDS.iter().enumerate() {
        let dk = std::f32::consts::TAU / tile;
        let kp = std::f32::consts::TAU / peak;
        let (hs, hc) = dm::sincos(heading);
        // Every lattice mode inside the circular cutoff, by spectral density.
        let half = (n / 2) as i32;
        let mut modes: Vec<(f32, i32, i32)> = Vec::new();
        for j in -half..half {
            for i in -half..half {
                let m = ((i * i + j * j) as f32).sqrt();
                if m == 0.0 || m >= 0.45 * n as f32 {
                    continue;
                }
                let k = m * dk;
                let ca = (hc * j as f32 + hs * i as f32) / m;
                let fwd = dm::pow(ca.max(0.0), spread);
                let back = dm::pow((-ca).max(0.0), spread * 0.53);
                let d = 0.012 + 0.96 * fwd + 0.08 * back;
                let taper = 1.0 - smoothstep(0.24, 0.45, m / n as f32);
                let r = kp / k;
                let density = d * taper * taper * dm::exp(-1.28 * r * r) / (k * k * k * k);
                modes.push((density, i, j));
            }
        }
        modes.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        modes.truncate(160);
        let mut field = vec![[0.0f32; 2]; n * n];
        let mut var = 0.0f32;
        for &(density, i, j) in &modes {
            let u = rng.uniform().max(1.0e-7);
            let amp = dm::sqrt(-2.0 * dm::ln(u) * density);
            let phase = rng.uniform() * std::f32::consts::TAU;
            let (kx, kz) = (i as f32 * dk, j as f32 * dk);
            var += 0.5 * amp * amp * (kx * kx + kz * kz);
            for z in 0..n {
                for x in 0..n {
                    let arg = std::f32::consts::TAU * (i as f32 * x as f32 + j as f32 * z as f32) / n as f32 + phase;
                    let s = -amp * dm::sin(arg);
                    let f = &mut field[z * n + x];
                    f[0] += s * kx;
                    f[1] += s * kz;
                }
            }
        }
        let norm = if var > 0.0 { rms / dm::sqrt(var) } else { 0.0 };
        for (s, f) in slopes.iter_mut().zip(&field) {
            s[band * 2] = f[0] * norm;
            s[band * 2 + 1] = f[1] * norm;
        }
    }
    let q = |v: f32| ((0.5 + v * SLOPE_GAIN).clamp(0.0, 1.0) * 255.0).round() as u32;
    slopes.iter().map(|s| (q(s[3]) << 24) | (q(s[0]) << 16) | (q(s[1]) << 8) | q(s[2])).collect()
}

/// Smooth lattice value noise on a periodic `cells`-wide grid.
fn value_noise(lattice: &[f32], cells: usize, x: f32, z: f32) -> f32 {
    let (ix, iz) = (x.floor(), z.floor());
    let (fx, fz) = (x - ix, z - iz);
    let (ix, iz) = (ix as i64, iz as i64);
    let at = |a: i64, b: i64| lattice[(b.rem_euclid(cells as i64) as usize) * cells + a.rem_euclid(cells as i64) as usize];
    let (sx, sz) = (fx * fx * (3.0 - 2.0 * fx), fz * fz * (3.0 - 2.0 * fz));
    let top = at(ix, iz) + (at(ix + 1, iz) - at(ix, iz)) * sx;
    let bottom = at(ix, iz + 1) + (at(ix + 1, iz + 1) - at(ix, iz + 1)) * sx;
    top + (bottom - top) * sz
}

/// The foam and surface atlas (Sierra's `surfaceAtlas`): SIERRA_ATLAS_N²
/// BGRA8 tiling texels. R, G: slopes of a four-octave value-noise height
/// (0.5 = flat); B: intensity noise; A: Worley cell edges (F2 − F1), the
/// lace whitewater breaks into. Pure procedural, made once per seed.
pub fn sierra_foam_atlas(seed: u32) -> Vec<u32> {
    let n = SIERRA_ATLAS_N;
    let mut rng = Mix(seed as u64 ^ 0x0719_CADA);
    let octaves = [8usize, 16, 32, 64];
    let lattices: Vec<Vec<f32>> = octaves.iter().map(|&c| (0..c * c).map(|_| rng.uniform()).collect()).collect();
    let height = |x: f32, z: f32| -> f32 {
        let w = [0.43, 0.33, 0.17, 0.07];
        octaves.iter().zip(&lattices).zip(w).map(|((&c, l), w)| {
            w * value_noise(l, c, x * c as f32 / n as f32, z * c as f32 / n as f32)
        }).sum()
    };
    let intensity = |x: f32, z: f32| -> f32 {
        let w = [0.41, 0.29, 0.19, 0.18];
        let v: f32 = octaves.iter().zip(&lattices).zip(w).map(|((&c, l), w)| {
            w * value_noise(l, c, (x + 37.0) * c as f32 / n as f32, (z + 11.0) * c as f32 / n as f32)
        }).sum();
        v - 0.07
    };
    // Worley points: one per cell of a 16² grid.
    let wc = 16usize;
    let points: Vec<[f32; 2]> = (0..wc * wc).map(|_| [rng.uniform(), rng.uniform()]).collect();
    let mut out = Vec::with_capacity(n * n);
    for z in 0..n {
        for x in 0..n {
            let (xf, zf) = (x as f32, z as f32);
            let gx = height(xf + 1.0, zf) - height(xf - 1.0, zf);
            let gz = height(xf, zf + 1.0) - height(xf, zf - 1.0);
            let r = 0.5 - 3.6 * gx;
            let g = 0.5 - 3.6 * gz;
            let b = intensity(xf, zf);
            let (px, pz) = (xf / n as f32 * wc as f32, zf / n as f32 * wc as f32);
            let (cx, cz) = (px.floor() as i64, pz.floor() as i64);
            let (mut f1, mut f2) = (f32::MAX, f32::MAX);
            for dz in -1..=1i64 {
                for dx in -1..=1i64 {
                    let (ax, az) = (cx + dx, cz + dz);
                    let p = points[(az.rem_euclid(wc as i64) as usize) * wc + ax.rem_euclid(wc as i64) as usize];
                    let (qx, qz) = (ax as f32 + p[0] - px, az as f32 + p[1] - pz);
                    let d = (qx * qx + qz * qz).sqrt();
                    if d < f1 {
                        f2 = f1;
                        f1 = d;
                    } else if d < f2 {
                        f2 = d;
                    }
                }
            }
            let a = ((f2 - f1) * 1.64).clamp(0.0, 1.0);
            let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
            out.push((q(a) << 24) | (q(r) << 16) | (q(g) << 8) | q(b));
        }
    }
    out
}

/// Deterministic standing-wave grain at a world point, -1..1 (Sierra's
/// `.072 · noise(x · .49, z · .61)` lattice, hashed instead of tabled).
pub fn grain_at(x: f32, z: f32) -> f32 {
    let (px, pz) = (x * 0.49, z * 0.61);
    let (ix, iz) = (px.floor(), pz.floor());
    let (fx, fz) = (px - ix, pz - iz);
    let hash = |a: f32, b: f32| -> f32 {
        let h = ((a as i64 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (b as i64 as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F))
            .wrapping_mul(0x1656_67B1_9E37_79F9);
        ((h >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    };
    let (sx, sz) = (fx * fx * (3.0 - 2.0 * fx), fz * fz * (3.0 - 2.0 * fz));
    let top = hash(ix, iz) + (hash(ix + 1.0, iz) - hash(ix, iz)) * sx;
    let bottom = hash(ix, iz + 1.0) + (hash(ix + 1.0, iz + 1.0) - hash(ix, iz + 1.0)) * sx;
    top + (bottom - top) * sz
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_field() -> FlowField {
        let mut f = FlowField::new([0.0, 0.0], 1.0, 4, 3, 60.0);
        for j in 0..3 {
            for i in 0..4 {
                f.cells[j * 4 + i] = FlowCell {
                    stage: 2.0 - 0.1 * j as f32,
                    ux: 0.1 * i as f32,
                    uz: 1.5,
                    depth: 1.2,
                    bow: if i == 2 { 0.8 } else { 0.0 },
                    wake: 0.0,
                    rough: 0.016,
                    grain: 0.5,
                };
            }
        }
        f
    }

    #[test]
    fn look_clamps_every_control_into_range() {
        let wild = SierraLook { flow: 1.0e6, wind: -3.0, clarity: f32::NAN, polar: true, wake: 9.0, foam: -1.0, caustics: 7.0 };
        let c = wild.clamped();
        assert_eq!((c.flow, c.wind, c.clarity, c.wake, c.foam, c.caustics), (120.0, 0.0, 1.0, 3.0, 0.0, 2.0));
        assert!(c.polar);
        assert_eq!(SierraLook::default().clamped(), SierraLook::default());
    }

    #[test]
    fn field_samples_bilinearly_and_scales_with_discharge() {
        let f = test_field();
        // At a cell centre the sample is that cell.
        let s = f.sample(1.5, 0.5, 60.0).unwrap();
        assert_eq!(s.stage, 2.0);
        assert!((s.vx - 0.1).abs() < 1.0e-6 && (s.vz - 1.5).abs() < 1.0e-6);
        // Between centres: the blend.
        let m = f.sample(2.0, 1.0, 60.0).unwrap();
        assert!((m.stage - 1.95).abs() < 1.0e-6, "{}", m.stage);
        // Doubling the discharge doubles the current; the stage holds.
        let d = f.sample(1.5, 0.5, 120.0).unwrap();
        assert!((d.vz - 3.0).abs() < 1.0e-5 && d.stage == s.stage);
        assert!(d.rapid >= s.rapid, "faster water is no calmer");
        assert!(f.sample(-0.1, 0.5, 60.0).is_none() && f.sample(4.1, 0.5, 60.0).is_none());
        // Bit-identical on repeat (the determinism the boats rely on).
        assert_eq!(f.sample(1.37, 2.11, 77.0), f.sample(1.37, 2.11, 77.0));
    }

    #[test]
    fn boulder_pillows_raise_the_standing_surface_and_turbulence() {
        let f = test_field();
        let open = f.sample(0.5, 1.5, 60.0).unwrap();
        let pillow = f.sample(2.5, 1.5, 60.0).unwrap();
        assert!(pillow.stand > open.stand + 0.05, "pillow {} open {}", pillow.stand, open.stand);
        assert!(pillow.rapid > open.rapid);
        assert!((STAND_MIN..=STAND_MAX).contains(&pillow.stand));
        let mut tex = Vec::new();
        f.texels_into(&mut tex);
        assert_eq!(tex.len(), 4 * 3 * 8);
        assert_eq!(&tex[0..4], &[2.0, 0.0, 1.5, 1.2]);
        assert_eq!(&tex[4 * 3 * 4 + 2 * 4..4 * 3 * 4 + 3 * 4], &[0.8, 0.0, 0.016, 0.5]);
    }

    #[test]
    fn pulses_ring_outward_decay_and_are_deterministic() {
        let p = WaterPulse::ripple(0.0, 0.0, 1.0, 1.2, 0.3, [0.0, 0.0], 0);
        // Before birth: nothing. At birth: a crest at the centre.
        assert_eq!(p.eval(0.0, 0.0, 0.5), PulseSample::default());
        assert!((p.eval(0.0, 0.0, 1.0).height - 0.3).abs() < 1.0e-5);
        // Far outside the packet's shell: exactly still.
        assert_eq!(p.eval(9.0, 0.0, 1.5).height, 0.0);
        // The shell moves out at the group speed: the strongest point of a
        // radial scan sits farther out later on.
        let peak_at = |t: f32| {
            let mut best = (0.0f32, 0.0f32);
            for i in 0..400 {
                let r = i as f32 * 0.02;
                let s = p.eval(r, 0.0, t);
                let e = s.height.abs() + s.slope_x.abs() / p.k;
                if e > best.1 {
                    best = (r, e);
                }
            }
            best.0
        };
        let (early, late) = (peak_at(1.5), peak_at(5.0));
        assert!(late > early + 1.0, "shell at {early} then {late}");
        assert_eq!(p.eval(0.7, -0.4, 2.3), p.eval(0.7, -0.4, 2.3));
        assert!(!p.alive(1.0 + p.lifetime() + 0.1));
        // The slope is the height's gradient.
        let (x, z, t, e) = (1.1f32, 0.4f32, 2.0f32, 1.0e-3f32);
        let s = p.eval(x, z, t);
        let gx = (p.eval(x + e, z, t).height - p.eval(x - e, z, t).height) / (2.0 * e);
        assert!((gx - s.slope_x).abs() < 0.02 * (1.0 + gx.abs()), "{gx} vs {}", s.slope_x);
        let wake = WaterPulse::wake(0.0, 0.0, 1.0, 0.2, [4.0, 1.0], [1.3, -0.5], 0.5, 0);
        for pulse in [p, wake] {
            let gt = (pulse.eval(x, z, t + e).height - pulse.eval(x, z, t - e).height) / (2.0 * e);
            let vel = pulse.eval(x, z, t).dhdt;
            assert!((gt - vel).abs() < 0.002 * (1.0 + gt.abs()), "{gt} vs {vel}");
        }
    }

    #[test]
    fn the_ring_never_grows_and_overwrites_its_oldest_when_full() {
        let mut ring = WaterPulses::default();
        let base = WaterPulse::ripple(0.0, 0.0, 0.0, 1.0, 0.2, [0.0, 0.0], 3);
        for i in 0..PULSE_CAP {
            assert!(!ring.push(WaterPulse { t0: i as f32 * 0.01, ..base }));
        }
        assert!(ring.push(WaterPulse { x: 9.0, ..base }), "a full ring overwrites");
        assert_eq!(ring.items[0].x, 9.0, "the oldest slot went first");
        assert_eq!(ring.live(3).count(), PULSE_CAP);
        assert_eq!(ring.live(0).count(), 0);
        ring.retire(1.0e4);
        assert!(!ring.any_in(3), "every packet dies");
        let wake = WaterPulse::wake(0.0, 0.0, 0.0, 0.1, [6.0, 0.0], [0.0, 1.0], 0.5, 0);
        assert!((wake.ring - 1.5).abs() < 1.0e-6 && (wake.drift_x - 1.5).abs() < 1.0e-6 && wake.drift_z == 1.0);
        assert!(wake.k >= std::f32::consts::TAU / 8.0 - 1.0e-6);
    }

    #[test]
    fn five_full_wake_trails_fit_and_refilled_slots_keep_their_age() {
        let mut ring = WaterPulses::default();
        let wake = WaterPulse::wake(0.0, 0.0, 0.0, 0.6, [8.0, 0.0], [0.0, 1.0], 1.0, 0);
        for step in 0..64 {
            let t0 = step as f32 * 0.25;
            ring.retire(t0);
            for hull in 0..5 {
                assert!(!ring.push(WaterPulse { x: hull as f32, t0, ..wake }), "cut a live tail at {t0}");
            }
        }
        assert_eq!(ring.live(0).count(), 5 * 32);
        ring.clear();
        ring.push(WaterPulse { amp: 0.001, ..wake });
        for i in 1..PULSE_CAP {
            ring.push(WaterPulse { t0: i as f32 * 0.001, ..wake });
        }
        ring.retire(0.6);
        assert!(!ring.push(WaterPulse { t0: 0.6, ..wake }));
        assert!(!ring.push(WaterPulse::default()));
        assert!(ring.push(WaterPulse { t0: 0.7, ..wake }));
        assert_eq!(ring.live(0).count(), PULSE_CAP);
        assert!(ring.live(0).any(|p| p.t0 == 0.6), "fresh wake survived the rollover");
        assert!(!ring.live(0).any(|p| p.t0 == 0.001), "oldest tail yielded its slot");
    }

    #[test]
    fn fresnel_is_exact_and_the_filter_kills_brewster_glare() {
        // Normal incidence: ((n-1)/(n+1))² ≈ 0.0204.
        let r0 = reflectance(1.0, None);
        assert!((r0 - 0.0204).abs() < 2.0e-4, "{r0}");
        // Grazing: total.
        assert!(reflectance(0.0, None) > 0.99);
        // At Brewster (tan θ = n) the p part vanishes: a filter passing p
        // only (s2 = 0) leaves just the 6% leak of the unpolarised glare.
        let cos_b = (1.0 / (1.0 + WATER_IOR * WATER_IOR)).sqrt();
        let (rs, rp) = fresnel_sp(cos_b);
        assert!(rp < 1.0e-6 && rs > 0.03);
        let filtered = reflectance(cos_b, Some(0.0));
        assert!(filtered < 0.1 * reflectance(cos_b, None) + 1.0e-6);
        // A level filter looking across a level surface is aligned with s
        // never: the s-axis is horizontal, the transmission axis vertical.
        let v = [0.0, (0.3f32).sin(), (0.3f32).cos()];
        assert!(polar_alignment(v, [0.0, 1.0, 0.0]) < 1.0e-6);
    }

    #[test]
    fn clear_water_reddens_out_first_and_clarity_sees_deeper() {
        let t = lake_transmittance(3.0, 3.0, 3.0, 1.0);
        assert!(t[0] < t[1] && t[0] < t[2], "red absorbs first: {t:?}");
        let clear = lake_transmittance(3.0, 3.0, 3.0, 1.6);
        assert!(clear.iter().zip(t).all(|(c, m)| *c > m));
        assert!((refracted_path(2.0, 1.0) - 2.0).abs() < 1.0e-6);
        assert!(refracted_path(2.0, 0.0) > 2.0 && refracted_path(2.0, 0.0) < 3.1);
    }

    #[test]
    fn maps_are_deterministic_and_tile() {
        let a = sierra_ripple_map(7, [0.0, 1.0]);
        assert_eq!(a.len(), SIERRA_MAP_N * SIERRA_MAP_N);
        assert_eq!(a, sierra_ripple_map(7, [0.0, 1.0]));
        assert_ne!(a, sierra_ripple_map(8, [0.0, 1.0]));
        let atlas = sierra_foam_atlas(1);
        assert_eq!(atlas.len(), SIERRA_ATLAS_N * SIERRA_ATLAS_N);
        assert_eq!(atlas, sierra_foam_atlas(1));
        assert!((-1.0..=1.0).contains(&grain_at(12.3, -4.5)));
        assert_eq!(grain_at(3.0, 4.0), grain_at(3.0, 4.0));
    }
}
