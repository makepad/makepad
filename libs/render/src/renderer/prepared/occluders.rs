//! The walls of a model that can hide what stands behind them: its flat,
//! solid, rectangular faces, found on the preparation worker from the
//! triangles it draws. The occlusion raster (stream.rs) draws the large ones
//! near the camera.

use super::PreparedStaticLayer;
use crate::model::MODEL_VERTEX_FLOATS as STRIDE;
use makepad_draw::{vec3f, Vec3f};
use std::{collections::HashMap, sync::Arc};

/// Metres. A smaller face hides little even from close by, unless its model
/// is small and drawn stretched (a unit block): then a share of the model.
const SHORT_SIDE: f32 = 0.5;
const SHORT_SHARE: f32 = 0.25;
/// How far a corner may lie off the plane or the rectangle, metres.
const FLAT: f32 = 1.0e-3;

/// One rectangle that its layer's triangles cover whole.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OccluderFace {
    /// Counter-clockwise from the side it is drawn on.
    pub(crate) corners: [Vec3f; 4],
    /// The face across the edge from corner `i` to the next, and which of
    /// its edges that is; `u32::MAX` where none meets it.
    pub(crate) across: [(u32, u8); 4],
    /// Index in [`Occluders::layers`].
    pub(crate) layer: u16,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Occluders {
    pub(crate) faces: Vec<OccluderFace>,
    pub(crate) layers: Vec<WallLayer>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WallLayer {
    /// Its material: a copy's own one of that name may cut or move it.
    pub(crate) name: Arc<str>,
    /// The base texture has low alpha. The PBR and paint lanes draw an opaque
    /// surface whole all the same; the diffuse lane cuts it.
    pub(crate) pbr_only: bool,
}

/// Every pixel of the layer's triangles is drawn, where they are
/// ([`WallLayer::pbr_only`] aside).
fn solid(layer: &PreparedStaticLayer) -> bool {
    layer.pbr.transmission <= 0.0 && layer.surface.as_ref().map_or(!layer.cutout, |s| {
        let d = &s.definition;
        d.alpha_mode == 0 && d.base_alpha >= 1.0 && d.impostor <= 0.0 && d.wind <= 0.0 && d.fur.is_none() && d.msdf.is_none()
    })
}

pub(super) fn find<'a>(layers: impl Iterator<Item = &'a PreparedStaticLayer>, min: Vec3f, max: Vec3f) -> Occluders {
    let mut out = Occluders::default();
    let span = (max.x - min.x).max(max.y - min.y).max(max.z - min.z);
    let short = SHORT_SIDE.min(span * SHORT_SHARE);
    let mut corners = Vec::new();
    for layer in layers.filter(|l| solid(l)) {
        let start = out.faces.len();
        let at = out.layers.len() as u16;
        rectangles(&layer.vertices, &layer.indices, short, &mut |quad| {
            out.faces.push(OccluderFace { corners: quad, across: [(u32::MAX, 0); 4], layer: at });
        });
        if out.faces.len() > start { out.layers.push(WallLayer { name: layer.name.clone(), pbr_only: layer.cutout }); }
        if out.layers.len() == u16::MAX as usize { break; }
    }
    // Faces that share an edge, corner for corner, run on without a gap.
    let key = |p: Vec3f| [p.x + 0.0, p.y + 0.0, p.z + 0.0].map(f32::to_bits);
    corners.extend(out.faces.iter().enumerate().flat_map(|(f, face)| {
        (0..4usize).map(move |i| ((key(face.corners[i]), key(face.corners[(i + 1) % 4])), (f as u32, i as u8)))
    }));
    let edges: HashMap<_, _> = corners.into_iter().collect();
    for f in 0..out.faces.len() {
        for i in 0..4 {
            let face = &mut out.faces[f];
            if let Some(&other) = edges.get(&(key(face.corners[(i + 1) % 4]), key(face.corners[i]))) { face.across[i] = other; }
        }
    }
    out
}

/// The flat rectangles `indices` cover completely, short sides at least
/// `short`. Triangles that run on in one plane across shared edges are one
/// patch, and its outline must lie on the rectangle's four sides: then
/// nothing inside is left open.
fn rectangles(vertices: &[f32], indices: &[u32], short: f32, found: &mut dyn FnMut([Vec3f; 4])) {
    let position = |i: u32| {
        let v = &vertices[i as usize * STRIDE..];
        vec3f(v[0], v[1], v[2])
    };
    // Fine tessellation (a car's body, a carving) is no wall, and is most
    // of the triangles there are: passed over before anything is stored.
    let least = short * short * (1.0 / 64.0);
    let mut welded: HashMap<[u32; 3], u32> = HashMap::new();
    let mut points: Vec<Vec3f> = Vec::new();
    let mut tris: Vec<([u32; 3], Vec3f)> = Vec::new();
    for t in indices.chunks_exact(3) {
        let p = [position(t[0]), position(t[1]), position(t[2])];
        let n = Vec3f::cross(p[1] - p[0], p[2] - p[0]);
        let length = n.length();
        if !(length * 0.5 >= least) { continue; }
        let id = p.map(|p| *welded.entry([p.x + 0.0, p.y + 0.0, p.z + 0.0].map(f32::to_bits)).or_insert_with(|| {
            points.push(p);
            points.len() as u32 - 1
        }));
        tris.push((id, n * (1.0 / length)));
    }
    let mut edges: HashMap<(u32, u32), u32> = HashMap::with_capacity(tris.len() * 3);
    for (t, (id, _)) in tris.iter().enumerate() {
        for k in 0..3 { edges.insert((id[k], id[(k + 1) % 3]), t as u32); }
    }
    let mut taken = vec![false; tris.len()];
    let (mut patch, mut outline) = (Vec::new(), Vec::new());
    for seed in 0..tris.len() {
        if taken[seed] { continue; }
        taken[seed] = true;
        patch.clear();
        patch.push(seed);
        outline.clear();
        let (origin, normal) = (points[tris[seed].0[0] as usize], tris[seed].1);
        let mut next = 0;
        while let Some(&t) = patch.get(next) {
            next += 1;
            let id = tris[t].0;
            for k in 0..3 {
                let (a, b) = (id[k], id[(k + 1) % 3]);
                // The neighbour lists the shared edge the other way round.
                let across = edges.get(&(b, a)).map(|&o| o as usize).filter(|&o| {
                    tris[o].1.dot(normal) > 0.99999
                        && tris[o].0.iter().all(|&i| (points[i as usize] - origin).dot(normal).abs() <= FLAT)
                });
                match across {
                    // Only one triangle may lie on each side of an edge.
                    Some(o) if edges.get(&(a, b)) == Some(&(t as u32)) => {
                        if !taken[o] {
                            taken[o] = true;
                            patch.push(o);
                        }
                    }
                    _ => outline.push((a, b)),
                }
            }
        }
        if let Some(quad) = rectangle(&points, &outline, normal, short) { found(quad); }
    }
}

/// The rectangle whose four sides hold all of `outline`.
fn rectangle(points: &[Vec3f], outline: &[(u32, u32)], normal: Vec3f, short: f32) -> Option<[Vec3f; 4]> {
    let at = |i: u32| points[i as usize];
    let length = |&(a, b): &(u32, u32)| (at(b) - at(a)).length();
    let longest = outline.iter().max_by(|a, b| length(a).total_cmp(&length(b)))?;
    let u = (at(longest.1) - at(longest.0)) * (1.0 / length(longest));
    let v = Vec3f::cross(normal, u);
    let origin = at(longest.0);
    let flat = |i: u32| { let d = at(i) - origin; [d.dot(u), d.dot(v)] };
    let (mut lo, mut hi) = ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]);
    for &(a, _) in outline {
        let p = flat(a);
        for k in 0..2 { (lo[k], hi[k]) = (lo[k].min(p[k]), hi[k].max(p[k])); }
    }
    if !((hi[0] - lo[0]).min(hi[1] - lo[1]) >= short) { return None; }
    let on_side = |&(a, b): &(u32, u32)| {
        let (p, q) = (flat(a), flat(b));
        (0..2).any(|k| [lo[k], hi[k]].iter().any(|side| (p[k] - side).abs() <= FLAT && (q[k] - side).abs() <= FLAT))
    };
    if !outline.iter().all(on_side) { return None; }
    // The outline turns at each corner, so a vertex stands there.
    let mut quad = [Vec3f::default(); 4];
    for (slot, corner) in quad.iter_mut().zip([[lo[0], lo[1]], [hi[0], lo[1]], [hi[0], hi[1]], [lo[0], hi[1]]]) {
        *slot = outline.iter().map(|&(a, _)| a).find(|&a| {
            let p = flat(a);
            (p[0] - corner[0]).abs() <= FLAT && (p[1] - corner[1]).abs() <= FLAT
        }).map(at)?;
    }
    Some(quad)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mesh(points: &[[f32; 3]]) -> Vec<f32> {
        points.iter().flat_map(|p| [p[0], p[1], p[2], 0.0, 0.0, 0.0, 0.0]).collect()
    }

    fn found(points: &[[f32; 3]], indices: &[u32]) -> Vec<[Vec3f; 4]> {
        let mut out = Vec::new();
        rectangles(&mesh(points), indices, SHORT_SIDE, &mut |q| out.push(q));
        out
    }

    /// An `n` by `n` wall of unit cells in the plane z = 0, facing +z.
    fn wall(n: u32, skip: impl Fn(u32, u32) -> bool) -> (Vec<[f32; 3]>, Vec<u32>) {
        let points = (0..=n).flat_map(|y| (0..=n).map(move |x| [x as f32, y as f32, 0.0])).collect();
        let mut indices = Vec::new();
        for y in 0..n {
            for x in 0..n {
                if skip(x, y) { continue; }
                let a = y * (n + 1) + x;
                indices.extend([a, a + 1, a + n + 2, a, a + n + 2, a + n + 1]);
            }
        }
        (points, indices)
    }

    #[test]
    fn a_tessellated_wall_is_one_face_and_an_open_one_is_none() {
        let (points, indices) = wall(6, |_, _| false);
        let quads = found(&points, &indices);
        assert_eq!(quads.len(), 1);
        let [a, b, c, _] = quads[0];
        assert_eq!(Vec3f::cross(b - a, c - a), vec3f(0.0, 0.0, 36.0), "it keeps its size and the side it is drawn on");
        for hole in [(2, 3), (0, 0), (5, 2)] {
            let (points, indices) = wall(6, |x, y| (x, y) == hole);
            assert!(found(&points, &indices).is_empty(), "a window at {hole:?} lets the view through");
        }
        // A triangle alone, and a bent pair, are no rectangle.
        assert!(found(&[[0.0, 0.0, 0.0], [4.0, 0.0, 0.0], [4.0, 4.0, 0.0]], &[0, 1, 2]).is_empty());
        assert!(found(&[[0.0, 0.0, 0.0], [4.0, 0.0, 0.0], [4.0, 4.0, 0.0], [0.0, 4.0, 0.5]], &[0, 1, 2, 0, 2, 3]).is_empty());
        // A wall narrower than a face is worth, and one laid over itself twice.
        assert!(found(&[[0.0, 0.0, 0.0], [0.4, 0.0, 0.0], [0.4, 9.0, 0.0], [0.0, 9.0, 0.0]], &[0, 1, 2, 0, 2, 3]).is_empty());
        let (points, mut indices) = wall(2, |x, y| (x, y) == (1, 1));
        indices.extend_from_within(..6);
        assert!(found(&points, &indices).is_empty(), "a doubled cell does not stand in for the missing one");
    }
}
