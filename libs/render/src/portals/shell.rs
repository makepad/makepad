//! A room's walls, floor and ceiling. They are the six faces of a box, so where a ray leaves
//! them is computed and only furniture is walked to. Each face keeps its light at the corners
//! of a square grid, blended between them.

use super::*;

/// The faces of a room: -x, +x, floor, ceiling, -z, +z.
pub(super) const FACES: usize = 6;
/// Cells along a face: enough for a lamp's pool.
pub(super) const CELLS: usize = 6;
/// Texels of a room's shell light: a row of cells along each row of corners, each texel the
/// daylight and lamps at its cell's two corners there.
pub(super) const SHELL_TEXELS: usize = FACES * (CELLS + 1) * CELLS;
/// A room's first materials: walls, floor and ceiling.
pub(super) const SHELL_MATERIALS: usize = 3;

/// Where a ray from within a room leaves it: `u` and `v`, 0 to 1, run along the face's
/// first and second axes, or along z and y on the x faces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Exit {
    pub(super) t: f32,
    pub(super) face: usize,
    pub(super) u: f32,
    pub(super) v: f32,
}

pub(super) fn exit(size: Vec3f, ro: Vec3f, rd: Vec3f) -> Exit {
    let reach = |o: f32, d: f32, size: f32| {
        let (end, inv) = if d < 0.0 { (0.0, 1.0 / d.min(-1e-6)) } else { (size, 1.0 / d.max(1e-6)) };
        ((end - o) * inv).max(0.0)
    };
    let (x, y, z) = (reach(ro.x, rd.x, size.x), reach(ro.y, rd.y, size.y), reach(ro.z, rd.z, size.z));
    let t = x.min(y).min(z);
    let at = |o: f32, d: f32, size: f32| ((o + d * t) / size).clamp(0.0, 1.0);
    let (u, v, w) = (at(ro.x, rd.x, size.x), at(ro.y, rd.y, size.y), at(ro.z, rd.z, size.z));
    if t == x { return Exit { t, face: usize::from(rd.x >= 0.0), u: w, v } }
    if t == y { return Exit { t, face: 2 + usize::from(rd.y >= 0.0), u, v: w } }
    Exit { t, face: 4 + usize::from(rd.z >= 0.0), u, v }
}

/// The point of a face, 0 to 1 along each axis, and its inward normal.
pub(super) fn face_point(face: usize, u: f32, v: f32) -> (Vec3f, Vec3f) {
    let (end, inward) = if face % 2 == 0 { (0.0, 1.0) } else { (1.0, -1.0) };
    match face / 2 {
        0 => (vec3f(end, v, u), vec3f(inward, 0.0, 0.0)),
        1 => (vec3f(u, end, v), vec3f(0.0, inward, 0.0)),
        _ => (vec3f(u, v, end), vec3f(0.0, 0.0, inward)),
    }
}

/// The face a side's wall is.
pub(super) fn side_face(side: usize) -> usize { [1, 5, 0, 4][side] }

pub(super) fn face_material(face: usize) -> usize {
    match face { 2 => 1, 3 => 2, _ => 0 }
}

/// Corner `i` along a face's `u` and `j` along its `v`, in a list of all faces' corners.
pub(super) fn corner(face: usize, i: usize, j: usize) -> usize { (face * (CELLS + 1) + j) * (CELLS + 1) + i }

/// The four corners around a point of a face and the weight of each.
pub(super) fn around(at: &Exit) -> [(usize, f32); 4] {
    let cell = |x: f32| {
        let x = x * CELLS as f32;
        let i = (x as usize).min(CELLS - 1);
        (i, x - i as f32)
    };
    let ((i, fu), (j, fv)) = (cell(at.u), cell(at.v));
    [
        (corner(at.face, i, j), (1.0 - fu) * (1.0 - fv)), (corner(at.face, i + 1, j), fu * (1.0 - fv)),
        (corner(at.face, i, j + 1), (1.0 - fu) * fv), (corner(at.face, i + 1, j + 1), fu * fv),
    ]
}

/// The corners' (daylight, lamps) as the atlas holds them.
pub(super) fn texels(light: &[[f32; 2]]) -> impl Iterator<Item = f32> + '_ {
    (0..FACES).flat_map(|face| (0..=CELLS).flat_map(move |j| (0..CELLS).map(move |i| corner(face, i, j))))
        .flat_map(|k| [light[k][0], light[k][1], light[k + 1][0], light[k + 1][1]])
}
