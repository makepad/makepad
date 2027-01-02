//! Placement ageing: what weather does to a surface because of where it
//! stands. A streak belongs below a particular ledge, so it cannot live in a
//! repeating tile. It is measured per vertex, by tracing a piece's mesh
//! against itself, and a material multiplies its streak and damp noise by it.
//!
//! Worker-thread work, about 40 short rays a point. +Y is up.

use crate::evaluate::{for_each_mut, Run};
use makepad_csg_math::{dvec3, Vec3d};
use makepad_csg_mesh::{bvh::Bvh, TriMesh};
use makepad_math::deterministic_f64 as gm;

/// One vertex's exposure, each 0..1.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlacementAgeing {
    /// Rain that lands here: 1 on an open flat roof, about a fifth of that on
    /// an open wall, 0 under cover or facing down.
    pub rain_exposure: f32,
    /// Water shed onto here by a ledge above: 1 on a wall right below a deep,
    /// rained-on ledge, fading down the wall, 0 with none above.
    pub runoff_from_above: f32,
    /// How enclosed the point is by geometry close by: 0 on an open face.
    pub crevice: f32,
    /// How near a wall is to what splashes it: 1 on the ground or a ledge
    /// below, 0 at [`SPLASH_REACH`] over it. Where the mesh has nothing below,
    /// its own lowest point is the ground. 0 on level surfaces.
    pub foot: f32,
}

impl PlacementAgeing {
    /// The four as a vertex carries them.
    pub fn to_bytes(self) -> [u8; 4] {
        [self.rain_exposure, self.runoff_from_above, self.crevice, self.foot].map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8)
    }
}

/// The height above its ground, in metres, past which nothing splashes a wall.
pub const SPLASH_REACH: f32 = 3.0;

/// The sizes the ageing is measured at, in the mesh's units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacementScale {
    /// A ledge this deep (or deeper) sheds the full run-off.
    pub ledge_depth: f32,
    /// The run-off's height below its ledge at which 1/e of it is left.
    pub runoff_length: f32,
    /// Geometry within this distance makes a crevice.
    pub crevice_radius: f32,
}

impl Default for PlacementScale {
    /// A building in metres.
    fn default() -> Self { Self { ledge_depth: 0.25, runoff_length: 1.5, crevice_radius: 0.3 } }
}

fn vec(v: &[f32; 3]) -> Vec3d { dvec3(v[0] as f64, v[1] as f64, v[2] as f64) }

const UP: Vec3d = Vec3d { x: 0.0, y: 1.0, z: 0.0 };
/// Steps outward a ledge's depth is measured in.
const LEDGE_STEPS: usize = 8;
/// Outward reaches tried for a ledge's lip: to about 17 ledge depths.
const LIP_REACHES: usize = 16;
const CREVICE_RAYS: usize = 16;

/// Directions rain comes from: straight down, and wind-driven at 30 and 55
/// degrees off it from eight sides.
fn rain_directions() -> Vec<Vec3d> {
    let mut out = vec![UP];
    for tilt in [30.0f64, 55.0] {
        let (s, c) = gm::sincos(tilt.to_radians());
        for side in 0..8 {
            let (sa, ca) = gm::sincos(side as f64 * std::f64::consts::FRAC_PI_4);
            out.push(dvec3(s * ca, c, s * sa));
        }
    }
    out
}

/// Cosine-weighted directions about +Z, a golden-angle spiral.
fn crevice_directions() -> Vec<Vec3d> {
    (0..CREVICE_RAYS).map(|i| {
        let r2 = (i as f64 + 0.5) / CREVICE_RAYS as f64;
        let (s, c) = gm::sincos(i as f64 * 2.399_963_229_728_653);
        dvec3(r2.sqrt() * c, r2.sqrt() * s, (1.0 - r2).sqrt())
    }).collect()
}

/// The ageing of every vertex of an indexed triangle mesh. A vertex with no
/// usable normal has none.
pub fn placement_ageing(positions: &[[f32; 3]], normals: &[[f32; 3]], indices: &[u32], scale: &PlacementScale, run: &Run) -> Result<Vec<PlacementAgeing>, String> {
    if normals.len() != positions.len() { return Err(format!("placement ageing: {} normals for {} positions", normals.len(), positions.len())); }
    let placement = Placement::new(positions, indices, *scale)?;
    let mut out = vec![PlacementAgeing::default(); positions.len()];
    let mut bands: Vec<_> = out.chunks_mut(256).enumerate().collect();
    for_each_mut(run, &mut bands, |(band, out)| {
        for (i, out) in out.iter_mut().enumerate() {
            let i = *band * 256 + i;
            *out = placement.at(positions[i], normals[i]);
        }
    });
    Ok(out)
}

/// A mesh to measure points of, on it or beside it.
pub struct Placement { bvh: Bvh, rain: Vec<Vec3d>, near: Vec<Vec3d>, scale: PlacementScale, lift: f64, ground: f64 }

impl Placement {
    pub fn new(positions: &[[f32; 3]], indices: &[u32], scale: PlacementScale) -> Result<Self, String> {
        if indices.len() % 3 != 0 { return Err(format!("placement ageing: {} indices are not whole triangles", indices.len())); }
        if let Some(i) = indices.iter().find(|&&i| i as usize >= positions.len()) { return Err(format!("placement ageing: index {i} of {} positions", positions.len())); }
        if positions.iter().flatten().any(|v| !v.is_finite()) { return Err("placement ageing: a position is not finite".into()); }
        if ![scale.ledge_depth, scale.runoff_length, scale.crevice_radius].iter().all(|v| v.is_finite() && *v > 0.0) { return Err("placement ageing: every scale must be above 0".into()); }
        let mut mesh = TriMesh::new();
        mesh.vertices = positions.iter().map(vec).collect();
        mesh.triangles = indices.chunks_exact(3).map(|t| [t[0], t[1], t[2]]).collect();
        let ground = mesh.vertices.iter().fold(f64::INFINITY, |low, p| low.min(p.y));
        Ok(Self { bvh: Bvh::build(&mesh), rain: rain_directions(), near: crevice_directions(), scale, lift: scale.crevice_radius as f64 * 0.01, ground })
    }

    /// The ageing of a point facing `normal`; none without a usable normal.
    pub fn at(&self, point: [f32; 3], normal: [f32; 3]) -> PlacementAgeing {
        let n = vec(&normal);
        let len = n.length_sq().sqrt();
        if len.is_finite() && len > 1e-6 { self.vertex(vec(&point), n * (1.0 / len)) } else { PlacementAgeing::default() }
    }

    fn open(&self, from: Vec3d, to: Vec3d) -> bool { self.bvh.ray(from, to, f64::INFINITY, None).is_none() }

    fn vertex(&self, p: Vec3d, n: Vec3d) -> PlacementAgeing {
        let from = p + n * self.lift;
        let flat: f64 = self.rain.iter().map(|d| d.y).sum();
        let rain: f64 = self.rain.iter().map(|d| (n.dot(*d), d)).filter(|(facing, d)| *facing > 1e-6 && self.open(from, **d)).fold(0.0, |sum, (facing, _)| sum + facing);
        PlacementAgeing {
            rain_exposure: (rain / flat).clamp(0.0, 1.0) as f32,
            runoff_from_above: self.runoff(from, n).clamp(0.0, 1.0) as f32,
            crevice: self.crevice(from, n).clamp(0.0, 1.0) as f32,
            foot: self.foot(from, n).clamp(0.0, 1.0) as f32,
        }
    }

    fn foot(&self, from: Vec3d, n: Vec3d) -> f64 {
        if n.y.abs() > 0.8 { return 0.0; }
        let reach = SPLASH_REACH as f64;
        let height = self.bvh.ray(from, UP * -1.0, reach, None).map_or(from.y - self.ground, |(hit, _)| hit);
        1.0 - height / reach
    }

    /// A ledge above is found by looking up beside the surface, and its depth
    /// by stepping outward until nothing at its height is overhead.
    fn runoff(&self, from: Vec3d, n: Vec3d) -> f64 {
        let across = (n.x * n.x + n.z * n.z).sqrt();
        if across < 0.1 { return 0.0; }
        let outward = dvec3(n.x / across, 0.0, n.z / across);
        let (ledge, length) = (self.scale.ledge_depth as f64, self.scale.runoff_length as f64);
        // A touch lower, so a vertex in the corner below a ledge still meets it.
        let from = from - UP * self.lift;
        let Some((height, _)) = self.bvh.ray(from, UP, length * 5.0, None) else { return 0.0 };
        let step = ledge / LEDGE_STEPS as f64;
        let steps = (1..=LEDGE_STEPS).take_while(|&k| {
            self.bvh.ray(from + outward * (step * k as f64), UP, height + ledge, None).is_some_and(|(h, _)| h > height - ledge)
        }).count();
        if steps == 0 { return 0.0; }
        // Dry when no rain reaches the ledge's lip: an indoor cornice stays
        // clean. A deeper ledge's lip is found by reaching on in thirds.
        let covered = |reach: f64| self.bvh.ray(from + outward * reach, UP, height + ledge, None).is_some();
        let Some(reach) = std::iter::successors(Some(step * (steps + 1) as f64), |r| Some(r * 4.0 / 3.0)).take(LIP_REACHES).find(|r| !covered(*r)) else { return 0.0 };
        let lip = from + outward * reach + UP * height;
        let wet = self.rain.iter().filter(|d| self.open(lip, **d)).count() as f64 / self.rain.len() as f64;
        across * steps as f64 / LEDGE_STEPS as f64 * wet * gm::exp(-height / length)
    }

    fn crevice(&self, from: Vec3d, n: Vec3d) -> f64 {
        let radius = self.scale.crevice_radius as f64;
        let side = if n.y.abs() < 0.9 { UP } else { dvec3(1.0, 0.0, 0.0) };
        let t = side.cross(n);
        let t = t * (1.0 / t.length_sq().sqrt());
        let b = n.cross(t);
        self.near.iter().filter_map(|d| {
            let (hit, _) = self.bvh.ray(from, t * d.x + b * d.y + n * d.z, radius, None)?;
            Some(1.0 - hit / radius)
        }).fold(0.0, |sum, near| sum + near) / self.near.len() as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_inline;

    #[derive(Default)]
    struct Mesh { p: Vec<[f32; 3]>, n: Vec<[f32; 3]>, i: Vec<u32> }
    impl Mesh {
        /// A grid of `cells` over the parallelogram at `o` spanned by `u` and `v`, facing u x v.
        fn face(&mut self, o: [f32; 3], u: [f32; 3], v: [f32; 3], cells: [u32; 2]) {
            let n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
            let first = self.p.len() as u32;
            for y in 0..=cells[1] { for x in 0..=cells[0] {
                let (s, t) = (x as f32 / cells[0] as f32, y as f32 / cells[1] as f32);
                self.p.push(std::array::from_fn(|k| o[k] + u[k] * s + v[k] * t));
                self.n.push(n);
            } }
            for y in 0..cells[1] { for x in 0..cells[0] {
                let a = first + y * (cells[0] + 1) + x;
                self.i.extend([a, a + 1, a + cells[0] + 2, a, a + cells[0] + 2, a + cells[0] + 1]);
            } }
        }
        fn ledge(&mut self, x: [f32; 2], y: [f32; 2], depth: f32) {
            let w = x[1] - x[0];
            self.face([x[0], y[0], 0.0], [w, 0.0, 0.0], [0.0, 0.0, depth], [1, 1]);
            self.face([x[0], y[1], depth], [w, 0.0, 0.0], [0.0, 0.0, -depth], [1, 1]);
            self.face([x[0], y[0], depth], [w, 0.0, 0.0], [0.0, y[1] - y[0], 0.0], [1, 1]);
        }
        fn age(&self) -> Vec<PlacementAgeing> { placement_ageing(&self.p, &self.n, &self.i, &PlacementScale::default(), &run_inline).unwrap() }
        fn at(&self, ages: &[PlacementAgeing], p: [f32; 3]) -> PlacementAgeing {
            let d = |q: &[f32; 3]| (0..3).map(|k| (q[k] - p[k]) * (q[k] - p[k])).sum::<f32>();
            ages[(0..self.p.len()).min_by(|&a, &b| d(&self.p[a]).total_cmp(&d(&self.p[b]))).unwrap()]
        }
    }

    #[test]
    fn drips_start_below_a_real_ledge_and_nowhere_else() {
        let mut m = Mesh::default();
        // A 4 x 4 wall facing +Z with a ledge at y = 3 over its middle.
        m.face([-2.0, 0.0, 0.0], [4.0, 0.0, 0.0], [0.0, 4.0, 0.0], [16, 32]);
        m.ledge([-1.0, 1.0], [3.0, 3.1], 0.3);
        let ages = m.age();
        let below = m.at(&ages, [0.0, 2.875, 0.0]);
        let lower = m.at(&ages, [0.0, 1.5, 0.0]);
        let above = m.at(&ages, [0.0, 3.5, 0.0]);
        let beside = m.at(&ages, [1.75, 2.875, 0.0]);
        assert!(below.runoff_from_above > 0.4, "right below the ledge: {below:?}");
        assert!(lower.runoff_from_above > 0.05 && lower.runoff_from_above < below.runoff_from_above * 0.6, "fades down the wall: {lower:?} of {below:?}");
        assert_eq!((above.runoff_from_above, beside.runoff_from_above), (0.0, 0.0), "no ledge above");
        assert!(below.rain_exposure < beside.rain_exposure * 0.7, "the ledge shelters the wall: {below:?} {beside:?}");
        assert!(below.crevice > beside.crevice + 0.05, "the corner is enclosed: {below:?} {beside:?}");
        assert_eq!(beside.crevice, 0.0, "an open face is not");
        let foot = |y| m.at(&ages, [1.75, y, 0.0]).foot;
        assert!((foot(0.0) - 1.0).abs() < 0.01 && (foot(1.5) - 0.5).abs() < 0.01 && foot(3.5) == 0.0, "splash-back stands on the ground");
        assert!(m.at(&ages, [0.0, 3.125, 0.0]).foot > 0.95, "and on a ledge");
        assert_eq!(PlacementAgeing { rain_exposure: 1.0, runoff_from_above: 0.5, crevice: 0.0, foot: 2.0 }.to_bytes(), [255, 128, 0, 255]);
    }

    #[test]
    fn a_covered_ledge_sheds_nothing_and_a_roof_takes_all_the_rain() {
        let mut m = Mesh::default();
        m.face([-2.0, 0.0, 0.0], [4.0, 0.0, 0.0], [0.0, 4.0, 0.0], [8, 32]);
        m.ledge([-1.0, 1.0], [3.0, 3.1], 0.3);
        // A hall round it: a floating roof far wider than the rain's slant.
        m.face([-50.0, 5.0, 50.0], [100.0, 0.0, 0.0], [0.0, 0.0, -100.0], [1, 1]);
        let ages = m.age();
        let below = m.at(&ages, [0.0, 2.875, 0.0]);
        assert_eq!((below.runoff_from_above, below.rain_exposure), (0.0, 0.0), "indoors: {below:?}");
        assert!((m.at(&ages, [50.0, 5.0, 50.0]).rain_exposure - 1.0).abs() < 1e-5, "an open roof");
    }

    #[test]
    fn malformed_meshes_are_errors() {
        let (p, n, s) = ([[0.0; 3]; 3], [[0.0, 1.0, 0.0]; 3], PlacementScale::default());
        assert!(placement_ageing(&p, &n[..2], &[0, 1, 2], &s, &run_inline).is_err());
        assert!(placement_ageing(&p, &n, &[0, 1], &s, &run_inline).is_err());
        assert!(placement_ageing(&p, &n, &[0, 1, 3], &s, &run_inline).is_err());
        assert!(placement_ageing(&p, &n, &[0, 1, 2], &PlacementScale { crevice_radius: 0.0, ..s }, &run_inline).is_err());
        assert_eq!(placement_ageing(&p, &[[0.0; 3]; 3], &[0, 1, 2], &s, &run_inline).unwrap(), [PlacementAgeing::default(); 3]);
    }
}
