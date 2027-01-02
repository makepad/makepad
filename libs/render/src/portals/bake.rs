//! The light a kit's corners receive.
//!
//! The shell is convex, so only furniture shades: daylight at a corner is the window's
//! exact form factor times the share of it the furniture leaves in view. What the
//! surfaces pass on to each other is gathered on a coarse grid of points in the room.

use super::*;
use super::shell::{self, CELLS, FACES, SHELL_MATERIALS};
use makepad_ray_bvh::{realtime::LitTri, Tri};
use std::collections::HashMap;
use std::f32::consts::{PI, TAU};

/// Points of the window a corner looks for, a stratum each.
const WINDOW_SAMPLES: usize = 6;
/// The grid the bounced light is gathered on, along x, y and z.
const GRID: [usize; 3] = [4, 3, 4];
const GATHER_RAYS: usize = 32;
/// How far a corner's rays start off its surface.
const LIFT: f32 = 0.004;

/// What a surface receives, over pi: through each side, and from the lamps.
#[derive(Clone, Copy, Debug, Default)]
struct Light {
    day: [f32; ROOM_SIDES],
    lamps: f32,
}

pub(super) struct Baked {
    pub(super) materials: Vec<RoomMaterial>,
    /// The furniture and the shell's light, as [`Room`] holds them.
    pub(super) sides: [(TriBvh, Vec<[f32; 2]>); ROOM_SIDES],
}

/// A point of a room by the side it is seen through: metres across the window, up, and
/// inward.
pub(super) fn from_side(size: f32, side: usize, across: f32, up: f32, inward: f32) -> Vec3f {
    match side {
        0 => vec3f(size - inward, up, across),
        1 => vec3f(across, up, size - inward),
        2 => vec3f(inward, up, across),
        _ => vec3f(across, up, inward),
    }
}

pub(super) fn bake(kit: &RoomKit, size: f32, storey: f32) -> Baked {
    let matte = |albedo| RoomMaterial { albedo, glow: 0.0 };
    let mut materials = vec![matte(kit.walls), matte(kit.floor), matte(kit.ceiling)];
    materials.extend(&kit.materials);
    let drapes = materials.len() as u32;
    materials.extend(kit.curtains.map(matte));
    let all: Vec<RoomTri> = kit.furniture.iter().map(|t| RoomTri { material: t.material + SHELL_MATERIALS as u32, ..*t }).collect();

    let shade = Shade {
        blockers: TriBvh::build(&all.iter().map(|t| lit(t, [Light::default(); 3], 0)).collect::<Vec<_>>()),
        lamps: &kit.lamps, size, storey,
    };
    // Corners shared by neighbouring triangles are lit once.
    let mut seen: HashMap<[i32; 6], usize> = HashMap::new();
    // The shell's come first, in its own order.
    let mut corners: Vec<(Vec3f, Vec3f)> = Vec::new();
    for face in 0..FACES {
        for j in 0..=CELLS {
            for i in 0..=CELLS {
                let (p, normal) = shell::face_point(face, i as f32 / CELLS as f32, j as f32 / CELLS as f32);
                corners.push((vec3f(p.x * size, p.y * storey, p.z * size), normal));
            }
        }
    }
    let shell_corners = corners.len();
    let index: Vec<[usize; 3]> = all.iter().map(|t| t.corners.map(|p| {
        let key = [(p.x * 1000.0) as i32, (p.y * 1000.0) as i32, (p.z * 1000.0) as i32,
            (t.normal.x * 64.0) as i32, (t.normal.y * 64.0) as i32, (t.normal.z * 64.0) as i32];
        *seen.entry(key).or_insert_with(|| { corners.push((p, t.normal)); corners.len() - 1 })
    })).collect();
    let mut light: Vec<Light> = corners.iter().map(|&(p, n)| shade.direct(p, n)).collect();
    let bounced = bounce(&shade, &all, &index, &light, &materials);
    for (l, (p, n)) in light.iter_mut().zip(&corners) {
        let b = bounced.at(*p + *n * 0.15);
        for (day, b) in l.day.iter_mut().zip(b.day) { *day += b; }
        l.lamps += b.lamps;
    }

    let sides = std::array::from_fn(|side| {
        let mut tris: Vec<LitTri> = all.iter().zip(&index).filter(|(t, _)| t.wall != Some(side))
            .map(|(t, i)| lit(t, i.map(|i| light[i]), side)).collect();
        if kit.curtains.is_some() {
            for end in [0.0, 1.0] {
                drape(size, storey, side, end, |corners, folds| {
                    let normal = Vec3f::cross(corners[1] - corners[0], corners[2] - corners[0]).normalize();
                    // Lit through the cloth from outside, by the room from within.
                    let l = corners.map(|p| {
                        let inside = bounced.at(p);
                        let mut day = inside.day;
                        day[side] += 0.42 * folds;
                        Light { day, lamps: inside.lamps * 1.5 }
                    });
                    tris.push(lit(&RoomTri { corners, normal, material: drapes, wall: None }, l, side));
                });
            }
        }
        (TriBvh::build(&tris), light[..shell_corners].iter().map(|l| [l.day[side], l.lamps]).collect())
    });
    Baked { materials, sides }
}

fn lit(t: &RoomTri, light: [Light; 3], side: usize) -> LitTri {
    let [v0, v1, v2] = t.corners;
    LitTri { tri: Tri { v0, v1, v2 }, daylight: light.map(|l| l.day[side]), lamps: light.map(|l| l.lamps), material: t.material }
}

/// A gathered curtain at one end of the window; `push` takes a triangle and how much
/// light its fold passes.
fn drape(size: f32, storey: f32, side: usize, end: f32, mut push: impl FnMut([Vec3f; 3], f32)) {
    const PLEATS: usize = 12;
    let width = (size * 0.1).clamp(0.25, 0.7);
    let point = |k: usize, up: f32| {
        let along = k as f32 / PLEATS as f32 * width;
        let across = if end > 0.5 { size - along } else { along };
        from_side(size, side, across, up, if k % 2 == 0 { 0.1 } else { 0.18 })
    };
    let rows = [0.02, storey * 0.35, storey * 0.7, storey - 0.06];
    for k in 0..PLEATS {
        let passes = if k % 2 == 0 { 1.0 } else { 0.72 };
        for pair in rows.windows(2) {
            let (a, b, c, d) = (point(k, pair[0]), point(k + 1, pair[0]), point(k + 1, pair[1]), point(k, pair[1]));
            push([a, b, c], passes);
            push([a, c, d], passes);
        }
    }
}

struct Shade<'a> {
    blockers: TriBvh,
    lamps: &'a [RoomLamp],
    size: f32,
    storey: f32,
}

impl Shade<'_> {
    fn direct(&self, p: Vec3f, n: Vec3f) -> Light {
        let from = p + n * LIFT;
        let clear = |to: Vec3f| self.blockers.trace(from, to - from, 0.999).is_none();
        let day = std::array::from_fn(|side| {
            let window = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]
                .map(|(u, v)| from_side(self.size, side, u * self.size, v * self.storey, 0.0));
            let share = form_factor(from, n, window);
            if share < 0.002 { return 0.0; }
            let (mut ahead, mut open) = (0, 0);
            for k in 0..WINDOW_SAMPLES {
                let (u, v) = (((k % 3) as f32 + 0.5) / 3.0, ((k / 3) as f32 + 0.5) / 2.0);
                let to = from_side(self.size, side, u * self.size, v * self.storey, 0.0);
                if (to - from).dot(n) <= 0.0 { continue; }
                ahead += 1;
                open += usize::from(clear(to));
            }
            share * if ahead == 0 { 1.0 } else { open as f32 / ahead as f32 }
        });
        let lamps = self.lamps.iter().map(|lamp| {
            let to = lamp.at - from;
            let facing = to.dot(n);
            if facing <= 0.0 { return 0.0; }
            let d2 = to.dot(to);
            // The lamp's own shade hides behind its last few centimetres.
            let stop = from + to * (1.0 - 0.3 / d2.sqrt().max(0.3));
            if d2 > 0.1 && !clear(stop) { return 0.0; }
            lamp.power * facing / d2.sqrt() / (d2 + 0.08)
        }).sum();
        Light { day, lamps }
    }
}

/// The share of a surface's cosine-weighted view that `quad` fills (Lambert's formula),
/// with the part under the surface's horizon cut away.
pub(super) fn form_factor(p: Vec3f, n: Vec3f, quad: [Vec3f; 4]) -> f32 {
    let mut poly = [Vec3f::default(); 5];
    let mut count = 0;
    for k in 0..4 {
        let (a, b) = (quad[k] - p, quad[(k + 1) % 4] - p);
        let (ha, hb) = (a.dot(n), b.dot(n));
        if ha > 0.0 { poly[count] = a; count += 1; }
        if (ha > 0.0) != (hb > 0.0) && count < 5 { poly[count] = a + (b - a) * (ha / (ha - hb)); count += 1; }
    }
    if count < 3 { return 0.0; }
    let mut sum = 0.0;
    for k in 0..count {
        let (a, b) = (poly[k], poly[(k + 1) % count]);
        let cross = Vec3f::cross(a, b);
        let (sine, cosine) = (cross.length(), a.dot(b));
        if sine > 1e-9 { sum += sine.atan2(cosine) * (cross.dot(n) / sine); }
    }
    (sum.abs() / TAU).min(1.0)
}

/// Bounced light, by place alone.
struct Bounced {
    points: Vec<Light>,
    size: f32,
    storey: f32,
}

impl Bounced {
    fn at(&self, p: Vec3f) -> Light {
        let axis = |v: f32, extent: f32, n: usize| {
            let x = (v / extent * n as f32 - 0.5).clamp(0.0, (n - 1) as f32);
            let i = (x as usize).min(n - 2);
            (i, x - i as f32)
        };
        let ((x, fx), (y, fy), (z, fz)) = (axis(p.x, self.size, GRID[0]), axis(p.y, self.storey, GRID[1]), axis(p.z, self.size, GRID[2]));
        let mut out = Light::default();
        for k in 0..8 {
            let (i, j, l) = (k & 1, k >> 1 & 1, k >> 2);
            let weight = |bit: usize, f: f32| if bit == 1 { f } else { 1.0 - f };
            let w = weight(i, fx) * weight(j, fy) * weight(l, fz);
            let from = &self.points[x + i + GRID[0] * (y + j + GRID[1] * (z + l))];
            for (o, d) in out.day.iter_mut().zip(from.day) { *o += d * w; }
            out.lamps += from.lamps * w;
        }
        out
    }
}

fn bounce(shade: &Shade, all: &[RoomTri], index: &[[usize; 3]], light: &[Light], materials: &[RoomMaterial]) -> Bounced {
    let (size, storey) = (shade.size, shade.storey);
    let grey = |m: &RoomMaterial| 0.2126 * m.albedo[0] + 0.7152 * m.albedo[1] + 0.0722 * m.albedo[2];
    let mut points = Vec::with_capacity(GRID.iter().product());
    for z in 0..GRID[2] {
        for y in 0..GRID[1] {
            for x in 0..GRID[0] {
                let cell = |i: usize, n: usize, extent: f32| (i as f32 + 0.5) / n as f32 * extent;
                let from = vec3f(cell(x, GRID[0], size), cell(y, GRID[1], storey), cell(z, GRID[2], size));
                let mut sum = Light::default();
                for k in 0..GATHER_RAYS {
                    let h = 1.0 - 2.0 * (k as f32 + 0.5) / GATHER_RAYS as f32;
                    let (r, turn) = ((1.0 - h * h).sqrt(), k as f32 * PI * (3.0 - 5f32.sqrt()));
                    let rd = vec3f(r * turn.cos(), h, r * turn.sin());
                    let exit = shell::exit(vec3f(size, storey, size), from, rd);
                    // A wall lets in the day it is the window of, and returns none of it.
                    let mut gather = |material: usize, wall: Option<usize>, corners: &[(usize, f32)]| {
                        let albedo = grey(&materials[material]);
                        for &(corner, w) in corners {
                            let l = &light[corner];
                            for side in 0..ROOM_SIDES {
                                if wall != Some(side) { sum.day[side] += l.day[side] * w * albedo; }
                            }
                            sum.lamps += l.lamps * w * albedo;
                        }
                    };
                    if let Some(hit) = shade.blockers.trace(from, rd, exit.t) {
                        let i = shade.blockers.order[hit.tri as usize] as usize;
                        let [a, b, c] = index[i];
                        gather(all[i].material as usize, all[i].wall, &[(a, 1.0 - hit.u - hit.v), (b, hit.u), (c, hit.v)]);
                    } else {
                        let wall = (0..ROOM_SIDES).find(|&side| shell::side_face(side) == exit.face);
                        gather(shell::face_material(exit.face), wall, &shell::around(&exit));
                    }
                }
                // The bounces after the first, at a furnished room's mean albedo.
                let gain = 1.6 / GATHER_RAYS as f32;
                points.push(Light { day: sum.day.map(|d| d * gain), lamps: sum.lamps * gain });
            }
        }
    }
    Bounced { points, size, storey }
}
