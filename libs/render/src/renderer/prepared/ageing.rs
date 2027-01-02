//! Where a mesh's surfaces stand in the weather, measured while it loads. A
//! part whose material ages gets four bytes a vertex ([`PlacementAgeing`]),
//! and more vertices where one triangle spans a change: a wall of two
//! triangles still starts its drips right below its ledge.
//!
//! Worker threads only. Nothing here runs once the model is up.

use makepad_draw::Vec3f;
use makepad_texture_recipe::placement::{Placement, PlacementAgeing};
use std::collections::HashMap;

/// The longest edge a part keeps, in metres: on a wall, and on level ground,
/// where only rain and corners differ.
const WALL_EDGE: f32 = 3.0;
const LEVEL_EDGE: f32 = 8.0;
/// An edge longer than `FINE_EDGE` is halved where its middle is not what its
/// ends say: by its `TOLERANCE` of the range over a metre, by more over less.
/// Runoff starts at a line, the rain, a crevice and the ground fade in.
const FINE_EDGE: f32 = 0.3;
const TOLERANCE: [f32; 4] = [0.35, 0.16, 0.35, 0.35];
/// The triangles a part may come to: half as many again, spent where the most
/// is wrong first, or `least`. A plain wall of a level is drawn once and has
/// `LEVEL_WALL` to spend. A model may be drawn a thousand times over, so its
/// parts have the model's triangles over `MODEL_SHARE`: a plain wall gets its
/// drips where there is detail beside it to pay for.
pub(crate) const LEVEL_WALL: usize = 128;
pub(crate) const MODEL_SHARE: usize = 4;
fn budget(triangles: usize, least: usize) -> usize { (triangles + triangles / 2).max(least) }

/// One vertex of a part, unpacked.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Corner { pub pos: Vec3f, pub nrm: Vec3f, pub tint: [f32; 3], pub alpha: f32, pub uv: [f32; 2] }

impl Corner {
    fn middle(&self, other: &Self) -> Self {
        let mid = |a: f32, b: f32| (a + b) * 0.5;
        let mid3 = |a: Vec3f, b: Vec3f| Vec3f { x: mid(a.x, b.x), y: mid(a.y, b.y), z: mid(a.z, b.z) };
        let nrm = mid3(self.nrm, other.nrm);
        let len = (nrm.x * nrm.x + nrm.y * nrm.y + nrm.z * nrm.z).sqrt();
        Self {
            pos: mid3(self.pos, other.pos),
            nrm: if len > 1.0e-6 { Vec3f { x: nrm.x / len, y: nrm.y / len, z: nrm.z / len } } else { self.nrm },
            tint: std::array::from_fn(|i| mid(self.tint[i], other.tint[i])),
            alpha: mid(self.alpha, other.alpha),
            uv: std::array::from_fn(|i| mid(self.uv[i], other.uv[i])),
        }
    }
}

/// Measures one part and adds the vertices it needs, to `least` triangles or
/// half as many again. `indices` count from the part's first corner. Returns
/// each corner's bytes.
pub(crate) fn place(placement: &Placement, ageing: [f32; 4], least: usize, corners: &mut Vec<Corner>, indices: &mut Vec<u32>) -> Vec<[u8; 4]> {
    let measure = |c: &Corner| {
        let at = placement.at([c.pos.x, c.pos.y, c.pos.z], [c.nrm.x, c.nrm.y, c.nrm.z]);
        // What the material does not show needs no vertices.
        PlacementAgeing {
            runoff_from_above: if ageing[0] > 0.0 { at.runoff_from_above } else { 0.0 },
            foot: if ageing[3] > 0.0 { at.foot } else { 0.0 },
            ..at
        }
    };
    let values = |a: &PlacementAgeing| [a.rain_exposure, a.runoff_from_above, a.crevice, a.foot];
    let mut ages: Vec<PlacementAgeing> = corners.iter().map(measure).collect();
    // Corners at one place are one point, so faces meeting in a hard edge
    // split it alike and stay closed.
    let mut points: HashMap<[u32; 3], u32> = HashMap::new();
    let mut point_of: Vec<u32> = corners.iter().map(|c| {
        let next = points.len() as u32;
        *points.entry([c.pos.x, c.pos.y, c.pos.z].map(|v| (v + 0.0).to_bits())).or_insert(next)
    }).collect();
    let mut point_count = points.len() as u32;
    let key = |a: u32, b: u32| (a.min(b), a.max(b));
    let length = |a: &Corner, b: &Corner| {
        let d = [a.pos.x - b.pos.x, a.pos.y - b.pos.y, a.pos.z - b.pos.z];
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
    };
    let mut faces: Vec<[u32; 3]> = indices.chunks_exact(3).map(|t| [t[0], t[1], t[2]]).collect();
    let budget = budget(faces.len(), least);
    // Each edge is asked once. Its middle is measured then, and kept for the
    // split with how much the edge wants it: 1 is just worth it.
    let mut asked: HashMap<(u32, u32), Option<(Corner, PlacementAgeing, f32)>> = HashMap::new();
    while faces.len() < budget {
        // The edges worth halving, the most wanted first.
        let mut wanted: HashMap<(u32, u32), f32> = HashMap::new();
        for [a, b, c] in &faces {
            for (a, b) in [(*a, *b), (*b, *c), (*c, *a)] {
                let answer = asked.entry(key(a, b)).or_insert_with(|| {
                    let (from, to) = (&corners[a as usize], &corners[b as usize]);
                    let length = length(from, to);
                    let mid = from.middle(to);
                    if !length.is_finite() || length <= FINE_EDGE || mid.pos == from.pos || mid.pos == to.pos { return None; }
                    let age = measure(&mid);
                    let (at, a, b) = (values(&age), values(&ages[a as usize]), values(&ages[b as usize]));
                    let longest = if mid.nrm.y.abs() > 0.8 { LEVEL_EDGE } else { WALL_EDGE };
                    let want = (0..4).map(|i| (at[i] - (a[i] + b[i]) * 0.5).abs() * length / TOLERANCE[i]).fold(length / longest, f32::max);
                    (want > 1.0).then_some((mid, age, want))
                });
                if let Some((_, _, want)) = answer {
                    let most = wanted.entry(key(point_of[a as usize], point_of[b as usize])).or_insert(0.0);
                    *most = most.max(*want);
                }
            }
        }
        if wanted.is_empty() { break; }
        let mut wanted: Vec<_> = wanted.into_iter().collect();
        wanted.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        // Halving an edge splits the two faces beside it, and often a neighbour's
        // longest edge with them. Rounds of a part of the budget keep the order.
        wanted.truncate(((budget - faces.len()) / 4).max(1));
        // The edges to halve this round, each with its middle's point.
        let mut halved: HashMap<(u32, u32), u32> = HashMap::new();
        for (edge, _) in wanted { halved.insert(edge, point_count); point_count += 1; }
        // A face that splits at all splits its longest edge: halving only its
        // shorter ones would leave ever thinner slivers, without an end.
        for face in &mut faces {
            let rank = |i: usize| {
                let (a, b) = (face[i], face[(i + 1) % 3]);
                (length(&corners[a as usize], &corners[b as usize]), key(point_of[a as usize], point_of[b as usize]))
            };
            let longest = (0..3).max_by(|&i, &j| { let (i, j) = (rank(i), rank(j)); i.0.total_cmp(&j.0).then(i.1.cmp(&j.1)) }).unwrap_or(0);
            face.rotate_left(longest);
        }
        loop {
            let before = halved.len();
            for &[a, b, c] in &faces {
                let [ab, bc, ca] = [(a, b), (b, c), (c, a)].map(|(a, b)| key(point_of[a as usize], point_of[b as usize]));
                if !halved.contains_key(&ab) && (halved.contains_key(&bc) || halved.contains_key(&ca)) { halved.insert(ab, point_count); point_count += 1; }
            }
            if halved.len() == before { break; }
        }
        let mut middles: HashMap<(u32, u32), u32> = HashMap::new();
        for [a, b, c] in std::mem::take(&mut faces) {
            let mut middle = |a: u32, b: u32| {
                let point = *halved.get(&key(point_of[a as usize], point_of[b as usize]))?;
                Some(*middles.entry(key(a, b)).or_insert_with(|| {
                    let (mid, age) = asked.get(&key(a, b)).copied().flatten().map(|(mid, age, _)| (mid, age)).unwrap_or_else(|| {
                        let mid = corners[a as usize].middle(&corners[b as usize]);
                        (mid, measure(&mid))
                    });
                    corners.push(mid);
                    ages.push(age);
                    point_of.push(point);
                    corners.len() as u32 - 1
                }))
            };
            match (middle(a, b), middle(b, c), middle(c, a)) {
                (None, ..) => faces.push([a, b, c]),
                (Some(m), None, None) => faces.extend([[a, m, c], [m, b, c]]),
                (Some(m), Some(n), None) => faces.extend([[a, m, c], [m, b, n], [m, n, c]]),
                (Some(m), None, Some(k)) => faces.extend([[a, m, k], [k, m, c], [m, b, c]]),
                (Some(m), Some(n), Some(k)) => faces.extend([[a, m, k], [m, b, n], [k, n, c], [m, n, k]]),
            }
        }
    }
    indices.clear();
    indices.extend(faces.iter().flatten());
    ages.into_iter().map(PlacementAgeing::to_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_draw::vec3f;

    fn quad(corners: &mut Vec<Corner>, indices: &mut Vec<u32>, p: [[f32; 3]; 4], n: [f32; 3]) {
        let first = corners.len() as u32;
        corners.extend(p.map(|p| Corner { pos: vec3f(p[0], p[1], p[2]), nrm: vec3f(n[0], n[1], n[2]), tint: [1.0; 3], alpha: 1.0, uv: [p[0], p[1]] }));
        indices.extend([0, 1, 2, 0, 2, 3].map(|i| first + i));
    }

    #[test]
    fn a_wall_of_two_triangles_starts_its_drips_at_its_ledge() {
        let (mut wall, mut walls) = (Vec::new(), Vec::new());
        quad(&mut wall, &mut walls, [[-4.0, 0.0, 0.0], [4.0, 0.0, 0.0], [4.0, 8.0, 0.0], [-4.0, 8.0, 0.0]], [0.0, 0.0, 1.0]);
        let (mut all, mut faces) = (wall.clone(), walls.clone());
        quad(&mut all, &mut faces, [[-1.0, 5.0, 0.0], [1.0, 5.0, 0.0], [1.0, 5.0, 0.3], [-1.0, 5.0, 0.3]], [0.0, -1.0, 0.0]);
        let positions: Vec<_> = all.iter().map(|c| [c.pos.x, c.pos.y, c.pos.z]).collect();
        let placement = Placement::new(&positions, &faces, Default::default()).unwrap();
        let bytes = place(&placement, [1.0, 1.0, 1.0, 1.0], LEVEL_WALL, &mut wall, &mut walls);
        assert_eq!(bytes.len(), wall.len());
        assert!(walls.len() / 3 < 200, "{} triangles", walls.len() / 3);
        let runoff = |keep: &dyn Fn(&Corner) -> bool| wall.iter().zip(&bytes).filter(|(c, _)| keep(c)).map(|(_, b)| b[1]).max().unwrap();
        assert!(runoff(&|c| c.pos.x.abs() < 0.9 && (4.0..5.0).contains(&c.pos.y)) > 100, "below the ledge");
        assert_eq!(runoff(&|c| c.pos.x.abs() > 1.1 || c.pos.y > 5.0), 0, "nowhere else");
        // The same wall, facing the same way, and its texture with it.
        let area: f32 = walls.chunks_exact(3).map(|t| {
            let [a, b, c] = [0, 1, 2].map(|i| wall[t[i] as usize].pos);
            ((b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)) * 0.5
        }).inspect(|area| assert!(*area > 0.0)).sum();
        assert!((area - 64.0).abs() < 0.01, "{area}");
        assert!(wall.iter().all(|c| c.uv == [c.pos.x, c.pos.y]));
        // An edge is split for both of its triangles or for neither.
        let mut edges = HashMap::<(u32, u32), i32>::new();
        for t in walls.chunks_exact(3) { for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] { *edges.entry((a.min(b), a.max(b))).or_default() += if a < b { 1 } else { -1 }; } }
        let rim = |i: u32| { let p = wall[i as usize].pos; p.x.abs() == 4.0 || p.y == 0.0 || p.y == 8.0 };
        assert!(edges.iter().all(|((a, b), n)| *n == 0 || rim(*a) && rim(*b)), "no cracks");
    }
}
