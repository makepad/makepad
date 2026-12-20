//! Organic procedural geometry for programs: noise displacement, branching
//! trees and instanced scatter. Everything is a pure function of its spec
//! (seeded SplitMix64, portable transcendentals, ordered containers), so a
//! program builds the same bytes on every machine.

use crate::{mesh, transform::*, Error, Limits, Operation, Result, SurfaceOperation, Workspace};
use makepad_csg_math::portable::PortableFloat;
use std::collections::BTreeMap;

pub const MAX_SCATTER_COUNT: u32 = 20_000;
pub const MAX_SCATTER_TRIANGLES: usize = 2_000_000;
pub const MAX_LEAF_CARDS: usize = 40_000;

const UP: [f64; 3] = [0.0, 1.0, 0.0];
const TAU: f64 = std::f64::consts::TAU;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplaceNoise {
    /// Gradient noise summed over octaves.
    Fbm,
    /// Cellular noise: a bump round each feature point.
    Worley,
}

/// Moves a part's vertices by noise and recomputes its smooth normals.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplaceSpec {
    pub noise: DisplaceNoise,
    /// Noise cells per metre.
    pub scale: f64,
    /// 1..=8.
    pub octaves: u32,
    /// Largest displacement in metres.
    pub strength: f64,
    pub seed: u64,
    /// Model-space direction; the smooth vertex normal when `None`.
    pub axis: Option<[f64; 3]>,
    /// No displacement at or below this model-space Y, easing in above it.
    pub height_min: Option<f64>,
    /// No displacement at or above this model-space Y, easing out below it.
    pub height_max: Option<f64>,
}
impl Default for DisplaceSpec {
    fn default() -> Self {
        Self { noise: DisplaceNoise::Fbm, scale: 4.0, octaves: 4, strength: 0.05, seed: 1, axis: None, height_min: None, height_max: None }
    }
}

/// A recursive branching tree, bonsai or root system.
#[derive(Clone, Debug, PartialEq)]
pub struct BranchSpec {
    pub origin: [f64; 3],
    pub dir: [f64; 3],
    /// Trunk length in metres; each generation is about 0.72 of its parent.
    pub length: f64,
    pub radius: f64,
    pub tip_radius: f64,
    /// 1..=5; each generation adds three children per branch.
    pub generations: u32,
    /// Degrees between a child and its parent.
    pub split_angle: f64,
    /// 0 forks at the tip only, 1 lets side branches start low on the parent.
    pub spread: f64,
    /// 0..1: centreline wander and bark knobbiness.
    pub gnarl: f64,
    /// -1..1: outer branches bend down (positive) or up.
    pub droop: f64,
    /// Bark twist in degrees per metre.
    pub twist: f64,
    pub seed: u64,
    /// Rings along each branch, 2..=32.
    pub segments: u32,
    /// Sides of each ring, 3..=32.
    pub radial_segments: u32,
    pub material: u32,
    /// Leaf cards round the terminal twigs, as a second object.
    pub leaf_material: Option<u32>,
    pub leaf_size: f64,
    /// Cards per terminal twig, 0..=200.
    pub leaf_density: u32,
}
impl Default for BranchSpec {
    fn default() -> Self {
        Self {
            origin: [0.0; 3], dir: UP, length: 1.0, radius: 0.08, tip_radius: 0.01, generations: 4,
            split_angle: 40.0, spread: 0.6, gnarl: 0.4, droop: 0.1, twist: 0.0, seed: 1,
            segments: 8, radial_segments: 8, material: 0, leaf_material: None, leaf_size: 0.08, leaf_density: 16,
        }
    }
}

/// Copies of one part over another's surface, or floating in a box.
#[derive(Clone, Debug, PartialEq)]
pub struct ScatterSpec {
    /// The surface; unused when `volume_box` is set.
    pub target: Option<String>,
    /// The template: its local origin is the point placed.
    pub instance: String,
    /// The new part's parent, whose frame its vertices are written in.
    pub parent: Option<String>,
    pub count: u32,
    pub seed: u64,
    pub scale_min: f64,
    pub scale_max: f64,
    /// Random yaw in ±degrees, with tilt of a twelfth of it.
    pub rot_jitter: f64,
    /// 0 keeps copies upright, 1 turns their up to the surface normal.
    pub align_normal: f64,
    /// Steepest surface used, in degrees between its normal and +Y.
    pub slope_max: f64,
    pub height_min: Option<f64>,
    pub height_max: Option<f64>,
    /// Metres along the surface normal.
    pub offset: f64,
    /// Full width, height and depth, centred on the part's origin; every copy
    /// lies wholly inside.
    pub volume_box: Option<[f64; 3]>,
    /// Replaces the template's materials.
    pub material: Option<u32>,
}
impl Default for ScatterSpec {
    fn default() -> Self {
        Self {
            target: None, instance: String::new(), parent: None, count: 100, seed: 1, scale_min: 1.0, scale_max: 1.0,
            rot_jitter: 180.0, align_normal: 1.0, slope_max: 180.0, height_min: None, height_max: None,
            offset: 0.0, volume_box: None, material: None,
        }
    }
}

fn within(v: f64, lo: f64, hi: f64) -> bool { v.is_finite() && (lo..=hi).contains(&v) }
fn band_valid(lo: Option<f64>, hi: Option<f64>) -> bool {
    lo.is_none_or(f64::is_finite) && hi.is_none_or(f64::is_finite) && lo.zip(hi).is_none_or(|(a, b)| a < b)
}

impl DisplaceSpec {
    pub fn validate(&self) -> std::result::Result<(), &'static str> {
        if !within(self.scale, 1e-3, 1e4) { return Err("scale is 0.001..10000 noise cells per metre"); }
        if !(1..=8).contains(&self.octaves) { return Err("octaves is 1..8"); }
        if !within(self.strength, 0.0, 100.0) { return Err("strength is 0..100 metres"); }
        if self.axis.is_some_and(|a| normalized(a).is_err()) { return Err("axis must be a nonzero vec3"); }
        if !band_valid(self.height_min, self.height_max) { return Err("height_min must be below height_max"); }
        Ok(())
    }
}

impl BranchSpec {
    pub fn validate(&self) -> std::result::Result<(), &'static str> {
        if !self.origin.iter().all(|v| within(*v, -1e5, 1e5)) { return Err("origin must be a finite vec3"); }
        if normalized(self.dir).is_err() { return Err("dir must be a nonzero vec3"); }
        if !within(self.length, 0.01, 1000.0) { return Err("length is 0.01..1000 metres"); }
        if !within(self.radius, 1e-4, 100.0) { return Err("radius is 0.0001..100 metres"); }
        if !within(self.tip_radius, 1e-5, self.radius) { return Err("tip_radius is 0.00001..radius"); }
        if !(1..=5).contains(&self.generations) { return Err("generations is 1..5"); }
        if !within(self.split_angle, 0.0, 120.0) { return Err("split_angle is 0..120 degrees"); }
        if !within(self.spread, 0.0, 1.0) || !within(self.gnarl, 0.0, 1.0) { return Err("spread and gnarl are 0..1"); }
        if !within(self.droop, -1.0, 1.0) { return Err("droop is -1..1"); }
        if !within(self.twist, -3600.0, 3600.0) { return Err("twist is -3600..3600 degrees per metre"); }
        if !(2..=32).contains(&self.segments) { return Err("segments is 2..32"); }
        if !(3..=32).contains(&self.radial_segments) { return Err("radial_segments is 3..32"); }
        if !within(self.leaf_size, 1e-4, 100.0) { return Err("leaf_size is 0.0001..100 metres"); }
        if self.leaf_density > 200 { return Err("leaf_density is 0..200 cards per twig"); }
        if self.leaf_material.is_some() && 3usize.pow(self.generations - 1) * self.leaf_density as usize > MAX_LEAF_CARDS {
            return Err("too many leaves: lower leaf_density or generations");
        }
        Ok(())
    }
    /// The bounds of the generated geometry, bark and leaves.
    pub fn bounds(&self) -> Option<[[f64; 3]; 2]> {
        self.validate().ok()?;
        let (bark, leaves) = grow(self);
        let mut points = bark.positions.iter().chain(&leaves.positions);
        let first = *points.next()?;
        Some(points.fold([first, first], |[lo, hi], p| [std::array::from_fn(|d| lo[d].min(p[d])), std::array::from_fn(|d| hi[d].max(p[d]))]))
    }
}

impl ScatterSpec {
    pub fn validate(&self) -> std::result::Result<(), &'static str> {
        if !(1..=MAX_SCATTER_COUNT).contains(&self.count) { return Err("count is 1..20000"); }
        if !within(self.scale_min, 1e-4, 1000.0) || !within(self.scale_max, self.scale_min, 1000.0) { return Err("scale_min and scale_max are 0.0001..1000, min no larger than max"); }
        if !within(self.rot_jitter, 0.0, 180.0) { return Err("rot_jitter is 0..180 degrees"); }
        if !within(self.align_normal, 0.0, 1.0) { return Err("align_normal is 0..1"); }
        if !within(self.slope_max, 0.0, 180.0) { return Err("slope_max is 0..180 degrees"); }
        if !band_valid(self.height_min, self.height_max) { return Err("height_min must be below height_max"); }
        if !within(self.offset, -1000.0, 1000.0) { return Err("offset is -1000..1000 metres"); }
        if self.volume_box.is_some_and(|b| !b.iter().all(|v| within(*v, 1e-4, 1e4))) { return Err("volume_box is a vec3 of positive sizes"); }
        if self.volume_box.is_none() && self.target.is_none() { return Err("scatter needs a target part or a volume_box"); }
        Ok(())
    }
}

// ── random and noise ────────────────────────────────────────────────────

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        mix(self.0)
    }
    /// 0..1.
    fn unit(&mut self) -> f64 { (self.next() >> 11) as f64 / (1u64 << 53) as f64 }
    fn range(&mut self, lo: f64, hi: f64) -> f64 { lo + (hi - lo) * self.unit() }
    fn signed(&mut self) -> f64 { self.range(-1.0, 1.0) }
    /// Uniform on the unit sphere.
    fn direction(&mut self) -> [f64; 3] {
        let y = self.signed();
        let (s, c) = self.range(0.0, TAU).psin_cos();
        let r = (1.0 - y * y).max(0.0).sqrt();
        [r * c, y, r * s]
    }
}

fn lattice(cell: [i64; 3], seed: u64) -> u64 {
    cell.iter().fold(mix(seed ^ 0x9e37_79b9_7f4a_7c15), |h, &c| mix(h ^ (c as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9)))
}
fn gradient_noise(p: [f64; 3], seed: u64) -> f64 {
    const G: [[f64; 3]; 12] = [[1., 1., 0.], [-1., 1., 0.], [1., -1., 0.], [-1., -1., 0.], [1., 0., 1.], [-1., 0., 1.],
        [1., 0., -1.], [-1., 0., -1.], [0., 1., 1.], [0., -1., 1.], [0., 1., -1.], [0., -1., -1.]];
    let base = p.map(f64::floor);
    let f = sub(p, base);
    let fade = f.map(|t| t * t * t * (t * (t * 6.0 - 15.0) + 10.0));
    let cell = base.map(|v| v as i64);
    let mut out = 0.0;
    for corner in 0..8u32 {
        let o: [u32; 3] = std::array::from_fn(|d| (corner >> d) & 1);
        let g = G[(lattice(std::array::from_fn(|d| cell[d] + o[d] as i64), seed) % 12) as usize];
        let v = dot(g, std::array::from_fn(|d| f[d] - o[d] as f64));
        let w: f64 = (0..3).map(|d| if o[d] == 1 { fade[d] } else { 1.0 - fade[d] }).product();
        out += v * w;
    }
    out.clamp(-1.0, 1.0)
}
/// 1 at a feature point, -1 one cell or more away.
fn worley_noise(p: [f64; 3], seed: u64) -> f64 {
    let cell = p.map(|v| v.floor() as i64);
    let mut best = 1.0f64;
    for x in -1..=1 {
        for y in -1..=1 {
            for z in -1..=1 {
                let c = [cell[0] + x, cell[1] + y, cell[2] + z];
                let mut rng = Rng(lattice(c, seed));
                let feature: [f64; 3] = std::array::from_fn(|d| c[d] as f64 + rng.unit());
                let d = sub(feature, p);
                best = best.min(dot(d, d));
            }
        }
    }
    1.0 - 2.0 * best.sqrt()
}
fn fractal(spec: &DisplaceSpec, p: [f64; 3]) -> f64 {
    let (mut sum, mut total, mut amplitude, mut frequency) = (0.0, 0.0, 1.0, spec.scale);
    for octave in 0..spec.octaves {
        let seed = spec.seed.wrapping_add(octave as u64);
        // Shifted off the lattice, where gradient noise is always zero.
        let mut rng = Rng(mix(seed));
        let q: [f64; 3] = std::array::from_fn(|d| p[d] * frequency + rng.unit());
        sum += amplitude * match spec.noise { DisplaceNoise::Fbm => gradient_noise(q, seed), DisplaceNoise::Worley => worley_noise(q, seed) };
        total += amplitude;
        amplitude *= 0.5;
        frequency *= 2.0;
    }
    sum / total
}

// ── generated meshes ────────────────────────────────────────────────────

/// Polygons with per-corner normals and optional per-vertex colours.
#[derive(Default)]
struct Soup {
    positions: Vec<[f64; 3]>,
    polygons: Vec<mesh::Polygon>,
    /// One per corner, in polygon order; `None` leaves the face's own.
    normals: Vec<Option<[f64; 3]>>,
    /// Empty, or one per vertex.
    colors: Vec<[f64; 4]>,
}
impl Soup {
    fn face(&mut self, corners: &[(u32, [f64; 2], [f64; 3])], material: u32) {
        self.polygons.push(mesh::Polygon { vertices: corners.iter().map(|c| c.0).collect(), uvs: corners.iter().map(|c| c.1).collect(), material });
        self.normals.extend(corners.iter().map(|c| Some(c.2)));
    }
    fn operations(self, object: &str, limits: &Limits) -> Result<Vec<Operation>> {
        let mut ctx = mesh::Context::new(limits.mesh.clone(), None);
        let mut built = crate::ops::polygon_mesh(&self.positions, &self.polygons, &mut ctx)?;
        let normals: Vec<_> = built.corners().iter().zip(&self.normals).filter_map(|(c, n)| n.map(|n| (c.id, Some(n)))).collect();
        built.set_corner_normals_bulk(&normals, &mut ctx)?;
        let mut ops = vec![Operation::ImportMesh { object: object.into(), source: built.to_bytes(&mut ctx)? }];
        if !self.colors.is_empty() {
            ops.push(Operation::Surface(SurfaceOperation::VertexColors {
                object: object.into(), vertices: built.vertices().iter().map(|v| v.id).collect(), colors: self.colors,
            }));
        }
        Ok(ops)
    }
}

// ── branches ────────────────────────────────────────────────────────────

fn unit(v: [f64; 3]) -> [f64; 3] { normalized(v).unwrap_or(UP) }
fn perpendicular(d: [f64; 3]) -> [f64; 3] {
    unit(cross(d, if d[1].abs() < 0.9 { UP } else { [1.0, 0.0, 0.0] }))
}

struct Limb { start: [f64; 3], dir: [f64; 3], length: f64, r0: f64, r1: f64, generation: u32, v: f64 }
struct Station { point: [f64; 3], dir: [f64; 3], radius: f64, v: f64 }

/// One closed tapered tube along a wandering centreline.
fn tube(spec: &BranchSpec, limb: &Limb, rng: &mut Rng, out: &mut Soup) -> Vec<Station> {
    let (n, sides) = (spec.segments, spec.radial_segments);
    let step = limb.length / n as f64;
    let outer = (limb.generation - 1) as f64 / spec.generations as f64;
    let mut dir = limb.dir;
    let mut point = limb.start;
    let mut wander = [0.0; 3];
    let mut side = perpendicular(dir);
    let (mut arc, mut v) = (0.0, limb.v);
    let mut stations: Vec<Station> = Vec::with_capacity(n as usize + 1);
    let mut rings = Vec::with_capacity(n as usize + 1);
    let slope = (limb.r0 - limb.r1) / limb.length;
    for i in 0..=n {
        let t = i as f64 / n as f64;
        if i > 0 {
            wander = add(mul(wander, 0.5), mul(rng.direction(), 0.5));
            let bend = add(mul(wander, spec.gnarl * 2.2 / (n as f64).sqrt()), [0.0, -spec.droop * (0.25 + outer) * 1.5 / n as f64, 0.0]);
            dir = unit(add(dir, bend));
            point = add(point, mul(dir, step));
            arc += step;
        }
        let smooth_radius = limb.r0 + (limb.r1 - limb.r0) * t;
        // Ends stay round and exact so children and caps meet them.
        let knob = if i == 0 || i == n { 0.0 } else { spec.gnarl * 0.22 * rng.signed() };
        let radius = smooth_radius * (1.0 + knob);
        // Arc length in circumferences keeps bark texels square as it tapers.
        if i > 0 { v += step / (TAU * (smooth_radius + stations[i as usize - 1].radius) * 0.5); }
        // Parallel transport keeps the ring from spinning round bends.
        side = normalized(sub(side, mul(dir, dot(side, dir)))).unwrap_or_else(|_| perpendicular(dir));
        let other = cross(dir, side);
        let twist = (spec.twist * arc).to_radians();
        let first = out.positions.len() as u32;
        let mut normals = Vec::with_capacity(sides as usize);
        for k in 0..sides {
            let (s, c) = (TAU * k as f64 / sides as f64 + twist).psin_cos();
            let radial = add(mul(side, c), mul(other, s));
            let bump = if i == 0 || i == n { 0.0 } else { spec.gnarl * 0.12 * rng.signed() };
            out.positions.push(add(point, mul(radial, radius * (1.0 + bump))));
            normals.push(unit(add(radial, mul(dir, slope))));
        }
        rings.push((first, normals));
        stations.push(Station { point, dir, radius, v });
    }
    let u = |k: u32| k as f64 / sides as f64;
    for i in 0..n as usize {
        let ((a, an), (b, bn)) = (&rings[i], &rings[i + 1]);
        for k in 0..sides {
            let next = (k + 1) % sides;
            out.face(&[
                (a + k, [u(k), stations[i].v], an[k as usize]),
                (a + next, [u(k + 1), stations[i].v], an[next as usize]),
                (b + next, [u(k + 1), stations[i + 1].v], bn[next as usize]),
                (b + k, [u(k), stations[i + 1].v], bn[k as usize]),
            ], spec.material);
        }
    }
    for (end, station, ring, sign) in [(false, &stations[0], rings[0].0, -1.0), (true, &stations[n as usize], rings[n as usize].0, 1.0)] {
        let centre = out.positions.len() as u32;
        out.positions.push(station.point);
        let normal = mul(station.dir, sign);
        let rim = |k: u32| {
            let (s, c) = (TAU * k as f64 / sides as f64).psin_cos();
            (ring + k % sides, [0.5 + 0.5 * c, 0.5 + 0.5 * s], normal)
        };
        for k in 0..sides {
            let (a, b) = if end { (rim(k), rim(k + 1)) } else { (rim(k + 1), rim(k)) };
            out.face(&[(centre, [0.5, 0.5], normal), a, b], spec.material);
        }
    }
    stations
}

fn grow(spec: &BranchSpec) -> (Soup, Soup) {
    let mut rng = Rng(mix(spec.seed));
    let (mut bark, mut twigs) = (Soup::default(), Vec::new());
    let end_radius = |r0: f64, generation: u32| if generation >= spec.generations { spec.tip_radius.min(r0) } else { (r0 * 0.69).max(spec.tip_radius).min(r0) };
    let mut limbs = vec![Limb { start: spec.origin, dir: unit(spec.dir), length: spec.length, r0: spec.radius, r1: end_radius(spec.radius, 1), generation: 1, v: 0.0 }];
    let mut at = 0;
    while at < limbs.len() {
        let limb = &limbs[at];
        let stations = tube(spec, limb, &mut rng, &mut bark);
        let (generation, length) = (limb.generation, limb.length);
        at += 1;
        if generation >= spec.generations {
            twigs.push(stations);
            continue;
        }
        let next = generation + 1;
        let phase = rng.range(0.0, TAU);
        // Two side branches and the leader.
        for child in 0..3 {
            let leader = child == 2;
            let t = if leader { 1.0 } else { 1.0 - spec.spread * rng.range(0.08, 0.7) };
            let from = &stations[((t * spec.segments as f64).round() as usize).min(stations.len() - 1)];
            let (s, c) = (phase + [0.0, 0.5, 0.25][child] * TAU + rng.signed() * 0.5).psin_cos();
            let side = perpendicular(from.dir);
            let outward = add(mul(side, c), mul(cross(from.dir, side), s));
            let angle = (spec.split_angle * rng.range(0.8, 1.2) * if leader { 0.4 } else { 1.0 }).to_radians();
            let (sin, cos) = angle.psin_cos();
            let r0 = if leader { from.radius } else { (from.radius * 0.69).max(spec.tip_radius) };
            limbs.push(Limb {
                start: from.point,
                dir: unit(add(mul(from.dir, cos), mul(outward, sin))),
                length: length * 0.72 * rng.range(0.85, 1.15),
                r0, r1: end_radius(r0, next), generation: next, v: from.v,
            });
        }
    }
    let mut leaves = Soup::default();
    let Some(material) = spec.leaf_material else { return (bark, leaves) };
    let crown = mul(twigs.iter().fold([0.0; 3], |sum, twig| add(sum, twig[twig.len() - 1].point)), 1.0 / twigs.len() as f64);
    let size = spec.leaf_size;
    for twig in &twigs {
        for _ in 0..spec.leaf_density {
            let along = rng.range(0.35, 1.0) * spec.segments as f64;
            let i = (along as usize).min(twig.len() - 2);
            let base = add(lerp(twig[i].point, twig[i + 1].point, along - i as f64), mul(rng.direction(), size * rng.range(0.0, 0.9)));
            let axis = unit(add(mul(twig[i].dir, 0.5), rng.direction()));
            let mut across = normalized(cross(axis, add(UP, mul(rng.direction(), 0.8)))).unwrap_or_else(|_| perpendicular(axis));
            let outward = normalized(sub(base, crown)).unwrap_or(UP);
            // Winding follows `across`: keep the card's front toward the outside of the crown.
            if dot(cross(across, axis), outward) < 0.0 { across = mul(across, -1.0); }
            let front = unit(cross(across, axis));
            let normal = unit(lerp(front, outward, 0.6));
            let scale = size * rng.range(0.75, 1.2);
            let mirrored = rng.unit() < 0.5;
            let brightness = rng.range(0.72, 1.0);
            let color = [brightness * rng.range(0.9, 1.0), brightness, brightness * rng.range(0.82, 1.0), 1.0];
            let first = leaves.positions.len() as u32;
            // A pointed leaf: (across, along) in units of its length.
            let corners = [[0.0, 0.0], [0.28, 0.28], [0.24, 0.66], [0.0, 1.0], [-0.24, 0.66], [-0.28, 0.28]];
            let card: Vec<_> = corners.iter().enumerate().map(|(k, [x, y])| {
                leaves.positions.push(add(base, add(mul(across, x * scale), mul(axis, y * scale))));
                leaves.colors.push(color);
                let u = 0.5 + x * 1.6;
                (first + k as u32, [if mirrored { 1.0 - u } else { u }, 1.0 - y], normal)
            }).collect();
            leaves.face(&card, material);
        }
    }
    (bark, leaves)
}

/// The bark mesh as `object`, and the leaf cards as `leaves` when the spec has
/// a leaf material and any card.
pub(crate) fn branch_operations(spec: &BranchSpec, object: &str, leaves: &str, limits: &Limits) -> Result<Vec<Operation>> {
    spec.validate().map_err(Error::Invalid)?;
    let (bark, cards) = grow(spec);
    let mut ops = bark.operations(object, limits)?;
    if !cards.polygons.is_empty() { ops.extend(cards.operations(leaves, limits)?); }
    Ok(ops)
}

// ── displacement ────────────────────────────────────────────────────────

/// Area-weighted normals, shared by every vertex at one position so seams and
/// hard edges move together.
fn smooth_normals(source: &mesh::Mesh, positions: &BTreeMap<mesh::VertexId, [f64; 3]>) -> Result<BTreeMap<mesh::VertexId, [f64; 3]>> {
    let key = |p: [f64; 3]| p.map(|v| (v * 1e6).round() as i64);
    let mut sums = BTreeMap::<[i64; 3], [f64; 3]>::new();
    for face in source.faces() {
        let corners = source.face_corners(face.id)?;
        let mut normal = [0.0; 3];
        for i in 0..corners.len() {
            let (a, b) = (positions[&corners[i].vertex], positions[&corners[(i + 1) % corners.len()].vertex]);
            normal = add(normal, cross(a, b));
        }
        for corner in corners {
            let sum = sums.entry(key(positions[&corner.vertex])).or_insert([0.0; 3]);
            *sum = add(*sum, normal);
        }
    }
    Ok(positions.iter().map(|(&id, &p)| (id, sums.get(&key(p)).map_or(UP, |&n| unit(n)))).collect())
}

pub(crate) fn displace(doc: &mut Workspace, object: &str, spec: &DisplaceSpec, cancelled: Option<&dyn Fn() -> bool>) -> Result<()> {
    spec.validate().map_err(Error::Invalid)?;
    let world = doc.scene().world_matrix(object)?;
    let back = inverse(world)?;
    let mut ctx = mesh::Context::new(doc.limits().mesh.clone(), cancelled);
    let mut target = doc.object(object).ok_or_else(|| Error::MissingObject(object.into()))?.clone();
    let positions: BTreeMap<_, _> = target.vertices().iter().map(|v| (v.id, transform_point(world, v.position))).collect();
    let normals = smooth_normals(&target, &positions)?;
    let (bottom, top) = positions.values().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| (lo.min(p[1]), hi.max(p[1])));
    let fade = ((top - bottom) * 0.2).min(spec.height_min.zip(spec.height_max).map_or(f64::INFINITY, |(a, b)| (b - a) * 0.5)).max(1e-9);
    let ease = |t: f64| { let t = t.clamp(0.0, 1.0); t * t * (3.0 - 2.0 * t) };
    let axis = spec.axis.map(unit);
    let mut moved = BTreeMap::new();
    for (&id, &p) in &positions {
        ctx.checkpoint(spec.octaves as u64)?;
        let mask = spec.height_min.map_or(1.0, |h| ease((p[1] - h) / fade)) * spec.height_max.map_or(1.0, |h| ease((h - p[1]) / fade));
        let amount = spec.strength * mask * fractal(spec, p);
        moved.insert(id, add(p, mul(axis.unwrap_or(normals[&id]), amount)));
    }
    let local: Vec<_> = moved.iter().map(|(&id, &p)| (id, transform_point(back, p))).collect();
    target.set_positions_bulk(&local, &mut ctx)?;
    let local: BTreeMap<_, _> = local.into_iter().collect();
    let normals = smooth_normals(&target, &local)?;
    let corners: Vec<_> = target.corners().iter().map(|c| (c.id, Some(normals[&c.vertex]))).collect();
    target.set_corner_normals_bulk(&corners, &mut ctx)?;
    doc.set_mesh(object, target)
}

// ── scatter ─────────────────────────────────────────────────────────────

/// The part of a polygon on the kept side of `y = limit`.
fn clip(points: &[[f64; 3]], limit: f64, keep_above: bool) -> Vec<[f64; 3]> {
    let side = |p: [f64; 3]| if keep_above { p[1] - limit } else { limit - p[1] };
    let mut out = Vec::new();
    for i in 0..points.len() {
        let (a, b) = (points[i], points[(i + 1) % points.len()]);
        let (da, db) = (side(a), side(b));
        if da >= 0.0 { out.push(a); }
        if (da >= 0.0) != (db >= 0.0) { out.push(lerp(a, b, da / (da - db))); }
    }
    out
}

struct Surface { triangles: Vec<([[f64; 3]; 3], [f64; 3])>, cumulative: Vec<f64> }
impl Surface {
    fn new(doc: &Workspace, object: &str, spec: &ScatterSpec, ctx: &mut mesh::Context<'_>) -> Result<Self> {
        let world = doc.scene().world_matrix(object)?;
        let source = doc.object(object).ok_or_else(|| Error::MissingObject(object.into()))?;
        let triangles = source.triangulate(ctx)?;
        let flattest = spec.slope_max.to_radians().pcos();
        let mut out = Self { triangles: Vec::new(), cumulative: Vec::new() };
        let mut total = 0.0;
        for triangle in &triangles.triangles {
            ctx.checkpoint(1)?;
            let p = triangle.indices.map(|i| transform_point(world, triangles.vertices[i as usize].position));
            let Ok(normal) = normalized(cross(sub(p[1], p[0]), sub(p[2], p[0]))) else { continue };
            if spec.slope_max < 180.0 && normal[1] < flattest - 1e-9 { continue; }
            let mut polygon = p.to_vec();
            if let Some(h) = spec.height_min { polygon = clip(&polygon, h, true); }
            if let Some(h) = spec.height_max { polygon = clip(&polygon, h, false); }
            for i in 1..polygon.len().saturating_sub(1) {
                let piece = [polygon[0], polygon[i], polygon[i + 1]];
                let area = length(cross(sub(piece[1], piece[0]), sub(piece[2], piece[0]))) * 0.5;
                if area > 1e-12 {
                    total += area;
                    out.triangles.push((piece, normal));
                    out.cumulative.push(total);
                }
            }
        }
        if out.triangles.is_empty() { return Err(Error::Invalid("scatter: no target surface passes slope_max and height_min/height_max")); }
        Ok(out)
    }
    fn sample(&self, rng: &mut Rng) -> ([f64; 3], [f64; 3]) {
        let pick = rng.unit() * self.cumulative[self.cumulative.len() - 1];
        let (p, normal) = &self.triangles[self.cumulative.partition_point(|&c| c <= pick).min(self.triangles.len() - 1)];
        let (r, s) = (rng.unit().sqrt(), rng.unit());
        (add(add(mul(p[0], 1.0 - r), mul(p[1], r * (1.0 - s))), mul(p[2], r * s)), *normal)
    }
}

pub(crate) fn scatter_operations(doc: &Workspace, object: &str, spec: &ScatterSpec, cancelled: Option<&dyn Fn() -> bool>) -> Result<Vec<Operation>> {
    spec.validate().map_err(Error::Invalid)?;
    let mut ctx = mesh::Context::new(doc.limits().mesh.clone(), cancelled);
    let template = doc.object(&spec.instance).ok_or_else(|| Error::MissingObject(spec.instance.clone()))?;
    let triangles: usize = template.faces().iter().map(|f| f.corner_count as usize - 2).sum();
    if triangles == 0 { return Err(Error::Invalid("scatter: the instance part has no faces")); }
    if triangles.saturating_mul(spec.count as usize) > MAX_SCATTER_TRIANGLES {
        return Err(Error::Invalid("scatter: count times the instance's triangles is over 2000000; lower count or use a simpler instance"));
    }
    let surface = match (&spec.volume_box, &spec.target) {
        (None, Some(target)) => Some(Surface::new(doc, target, spec, &mut ctx)?),
        _ => None,
    };
    // Surface samples are in model space; a child's vertices are in its
    // parent's. A box is already in the part's own.
    let parent = match (&surface, &spec.parent) {
        (Some(_), Some(parent)) => doc.scene().world_matrix(parent)?,
        _ => IDENTITY_MATRIX,
    };
    let frame = inverse(parent)?;
    let vertices: BTreeMap<_, _> = template.vertices().iter().enumerate().map(|(i, v)| (v.id, i)).collect();
    let coloured = &doc.surface().vertex_colors;
    let colors: Vec<_> = template.vertices().iter().map(|v| coloured.get(&(spec.instance.clone(), v.id)).copied()).collect();
    let has_colors = colors.iter().any(Option::is_some);
    let mut rng = Rng(mix(spec.seed));
    let mut out = Soup::default();
    let mut placed = Vec::with_capacity(vertices.len());
    for _ in 0..spec.count {
        ctx.checkpoint(template.corners().len() as u64)?;
        let scale = rng.range(spec.scale_min, spec.scale_max);
        let yaw = (rng.signed() * spec.rot_jitter).to_radians();
        let tilt = (rng.signed() * spec.rot_jitter / 12.0).to_radians();
        let heading = rng.range(0.0, TAU);
        let (s, c) = heading.psin_cos();
        let mut rotation = quat_mul(quat_axis_angle([c, 0.0, s], tilt)?, quat_axis_angle(UP, yaw)?);
        let sample = surface.as_ref().map(|surface| surface.sample(&mut rng));
        if let Some((_, normal)) = sample {
            // An upside-down surface has no single turn from +Y; lerp would pass through zero.
            let up = normalized(lerp(UP, normal, spec.align_normal)).unwrap_or(normal);
            rotation = quat_mul(quat_from_to(UP, up)?, rotation);
        }
        placed.clear();
        placed.extend(template.vertices().iter().map(|v| quat_rotate(rotation, mul(v.position, scale))));
        let anchor = match (sample, spec.volume_box) {
            (Some((point, normal)), _) => add(point, mul(normal, spec.offset)),
            (None, Some(size)) => {
                let mut anchor = [0.0; 3];
                for d in 0..3 {
                    let (lo, hi) = placed.iter().fold((0.0f64, 0.0f64), |(lo, hi), p| (lo.min(p[d]), hi.max(p[d])));
                    let (min, max) = (-size[d] * 0.5 - lo, size[d] * 0.5 - hi);
                    if min > max { return Err(Error::Invalid("scatter: a scaled instance does not fit in volume_box")); }
                    anchor[d] = rng.range(min, max);
                }
                anchor
            }
            (None, None) => return Err(Error::Invalid("scatter needs a target part or a volume_box")),
        };
        let first = out.positions.len() as u32;
        out.positions.extend(placed.iter().map(|&p| transform_point(frame, add(anchor, p))));
        if has_colors { out.colors.extend(colors.iter().map(|c| c.unwrap_or([1.0; 4]))); }
        for face in template.faces() {
            let corners = template.face_corners(face.id)?;
            out.polygons.push(mesh::Polygon {
                vertices: corners.iter().map(|c| first + vertices[&c.vertex] as u32).collect(),
                uvs: corners.iter().map(|c| c.uv).collect(),
                material: spec.material.unwrap_or(face.material),
            });
            out.normals.extend(corners.iter().map(|c| c.normal.map(|n| {
                let n = quat_rotate(rotation, n);
                // Normals take the inverse transpose of the frame.
                unit(std::array::from_fn(|i| (0..3).map(|k| parent[k][i] * n[k]).sum()))
            })));
        }
    }
    out.operations(object, doc.limits())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_program, BuiltProgram, MeshPrimitive, ProgramOp};

    fn build(ops: &[ProgramOp]) -> BuiltProgram {
        build_program(ops, Limits::default(), &mut |_| Err("no inputs".into()), None).unwrap_or_else(|e| panic!("{e}"))
    }
    fn cube(object: &str, size: f64) -> ProgramOp {
        ProgramOp::Op(Operation::Cube { object: object.into(), size: [size; 3] })
    }
    fn positions(built: &BuiltProgram, object: &str) -> Vec<[f64; 3]> {
        built.document.object(object).unwrap().vertices().iter().map(|v| v.position).collect()
    }
    /// The centre of each of the equal copies a scatter merged.
    fn centres(built: &BuiltProgram, object: &str, count: usize) -> Vec<[f64; 3]> {
        let all = positions(built, object);
        assert_eq!(all.len() % count, 0);
        all.chunks(all.len() / count).map(|c| mul(c.iter().fold([0.0; 3], |a, &b| add(a, b)), 1.0 / c.len() as f64)).collect()
    }
    fn assert_unit_normals(built: &BuiltProgram, object: &str) {
        for corner in built.document.object(object).unwrap().corners() {
            assert!((length(corner.normal.expect("a generated normal")) - 1.0).abs() < 1e-9);
        }
    }

    #[test]
    fn displacement_moves_smoothly_and_repeats() {
        let sphere = ProgramOp::Mesh(MeshPrimitive::Sphere { object: "rock".into(), radius: 0.5, segments: 32, rings: 16, smooth: true });
        let base = positions(&build(std::slice::from_ref(&sphere)), "rock");
        for noise in [DisplaceNoise::Fbm, DisplaceNoise::Worley] {
            let spec = DisplaceSpec { noise, strength: 0.05, height_min: Some(-0.25), ..Default::default() };
            let ops = [sphere.clone(), ProgramOp::Displace { object: "rock".into(), spec: spec.clone() }];
            let built = build(&ops);
            let moved = positions(&built, "rock");
            let steps: Vec<f64> = base.iter().zip(&moved).map(|(&a, &b)| length(sub(a, b))).collect();
            assert!(steps.iter().all(|&s| s <= 0.05 + 1e-9), "{noise:?}");
            assert!(steps.iter().any(|&s| s > 0.01), "{noise:?}");
            assert!(base.iter().zip(&steps).filter(|(p, _)| p[1] <= -0.25).all(|(_, &s)| s < 1e-12), "the base stays seated");
            assert_unit_normals(&built, "rock");
            assert_eq!(build(&ops).compiled.glb, built.compiled.glb);
            let other = [sphere.clone(), ProgramOp::Displace { object: "rock".into(), spec: DisplaceSpec { seed: 2, ..spec } }];
            assert_ne!(positions(&build(&other), "rock"), moved);
        }
    }

    #[test]
    fn a_later_failure_is_still_attributed_after_a_displacement() {
        let ops = [
            cube("rock", 1.0),
            ProgramOp::Displace { object: "rock".into(), spec: DisplaceSpec::default() },
            ProgramOp::Op(Operation::DeleteObject { object: "nothing".into() }),
        ];
        let failure = build_program(&ops, Limits::default(), &mut |_| Err("no inputs".into()), None).err().unwrap();
        assert_eq!(failure.index, 2, "{failure}");
    }

    #[test]
    fn branches_are_closed_tapered_tubes_with_leaf_cards() {
        let spec = BranchSpec { generations: 3, leaf_material: Some(0), leaf_density: 4, twist: 90.0, ..Default::default() };
        let ops = [ProgramOp::Branch { object: "trunk".into(), leaves: "crown".into(), spec: Box::new(spec.clone()) }];
        let built = build(&ops);
        let bark = built.document.object("trunk").unwrap();
        let mut edges = BTreeMap::new();
        let mut volume = 0.0;
        for face in bark.faces() {
            let corners = bark.face_corners(face.id).unwrap();
            let p = |i: usize| bark.vertex(corners[i].vertex).unwrap().position;
            for i in 0..corners.len() {
                let (a, b) = (corners[i].vertex, corners[(i + 1) % corners.len()].vertex);
                assert!(edges.insert((a, b), ()).is_none(), "each directed edge once");
                assert!(corners[i].uv.iter().all(|v| v.is_finite()));
            }
            for i in 1..corners.len() - 1 { volume += dot(p(0), cross(p(i), p(i + 1))) / 6.0; }
        }
        assert!(edges.keys().all(|&(a, b)| edges.contains_key(&(b, a))), "watertight");
        assert!(volume > 0.0, "faces wind outward");
        // 13 branches of 8 rings of 8 sides, plus two caps each.
        assert_eq!(bark.faces().len(), 13 * (8 * 8 + 16));
        assert_eq!(built.document.object("crown").unwrap().faces().len(), 9 * 4);
        assert_unit_normals(&built, "trunk");
        assert_unit_normals(&built, "crown");
        let [lo, hi] = spec.bounds().unwrap();
        for p in positions(&built, "trunk").into_iter().chain(positions(&built, "crown")) {
            assert!((0..3).all(|d| p[d] >= lo[d] && p[d] <= hi[d]));
        }
        assert_eq!(build(&ops).compiled.glb, built.compiled.glb);
        assert_ne!(BranchSpec { seed: 2, ..spec.clone() }.bounds(), spec.bounds());
        assert!(BranchSpec { generations: 6, ..Default::default() }.validate().is_err());
    }

    #[test]
    fn scatter_keeps_to_the_slope_height_and_box() {
        let scatter = |spec: ScatterSpec| ProgramOp::Scatter { object: "copies".into(), spec: Box::new(spec) };
        let base = ScatterSpec { target: Some("mound".into()), instance: "tuft".into(), count: 200, ..Default::default() };
        let run = |spec: ScatterSpec| {
            let ops = [cube("mound", 2.0), cube("tuft", 0.02), scatter(spec)];
            let built = build(&ops);
            assert_eq!(build(&ops).compiled.glb, built.compiled.glb);
            assert_unit_normals_or_flat(&built);
            centres(&built, "copies", 200)
        };
        let top = run(ScatterSpec { slope_max: 30.0, offset: 0.1, ..base.clone() });
        assert!(top.iter().all(|p| (p[1] - 1.1).abs() < 1e-9 && p[0].abs() <= 1.0 && p[2].abs() <= 1.0));
        let band = run(ScatterSpec { height_min: Some(0.2), height_max: Some(0.5), scale_max: 2.0, ..base.clone() });
        assert!(band.iter().all(|p| p[1] >= 0.2 - 1e-9 && p[1] <= 0.5 + 1e-9));

        let size = [1.0, 0.5, 2.0];
        let spec = ScatterSpec { target: None, volume_box: Some(size), ..base.clone() };
        let ops = [cube("tuft", 0.02), scatter(spec.clone())];
        let built = build(&ops);
        assert!(positions(&built, "copies").iter().all(|p| (0..3).all(|d| p[d].abs() <= size[d] * 0.5 + 1e-9)));
        assert_eq!(build(&ops).compiled.glb, built.compiled.glb);
        let other = build(&[cube("tuft", 0.02), scatter(ScatterSpec { seed: 2, ..spec })]);
        assert_ne!(positions(&other, "copies"), positions(&built, "copies"));

        let heavy = [cube("tuft", 0.02), scatter(ScatterSpec { count: 20_001, volume_box: Some(size), ..base })];
        assert!(build_program(&heavy, Limits::default(), &mut |_| Err("no inputs".into()), None).is_err());
    }

    /// A template with flat faces keeps them; any authored normal stays unit.
    fn assert_unit_normals_or_flat(built: &BuiltProgram) {
        let corners = built.document.object("copies").unwrap().corners();
        assert!(corners.iter().filter_map(|c| c.normal).all(|n| (length(n) - 1.0).abs() < 1e-9));
    }
}
