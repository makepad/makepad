//! The scenes and rays the CPU tests and the GPU test share.

use makepad_draw::*;
use makepad_ray_bvh::{
    realtime::{LitTri, OrientedBox, TriBvh},
    Tri,
};

/// A small random sequence, the same on every run.
pub struct Lcg(pub u32);

impl Lcg {
    /// The next number in 0..1.
    pub fn unit(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
        (self.0 >> 8) as f32 / 16777216.0
    }

    fn within(&mut self, lo: Vec3f, hi: Vec3f) -> Vec3f {
        vec3f(lo.x + (hi.x - lo.x) * self.unit(), lo.y + (hi.y - lo.y) * self.unit(), lo.z + (hi.z - lo.z) * self.unit())
    }

    fn dir(&mut self) -> Vec3f {
        self.within(vec3f(-1.0, -1.0, -1.0), vec3f(1.0, 1.0, 1.0)).normalize()
    }
}

/// An 8 x 3 x 6 m room of `n` triangles, open at its window (z = 0): walls, furniture standing on
/// the floor, and small leaves.
pub fn room(n: usize) -> Vec<LitTri> {
    let mut s = Lcg(11);
    let mut tris = Vec::new();
    let mut quad = |a: Vec3f, b: Vec3f, c: Vec3f, d: Vec3f| {
        tris.push(Tri { v0: a, v1: b, v2: c });
        tris.push(Tri { v0: a, v1: c, v2: d });
    };
    let (x, y, z) = (8.0, 3.0, 6.0);
    let p = vec3f;
    quad(p(0.0, 0.0, 0.0), p(0.0, 0.0, z), p(x, 0.0, z), p(x, 0.0, 0.0));
    quad(p(0.0, y, 0.0), p(x, y, 0.0), p(x, y, z), p(0.0, y, z));
    quad(p(0.0, 0.0, z), p(0.0, y, z), p(x, y, z), p(x, 0.0, z));
    quad(p(0.0, 0.0, 0.0), p(0.0, y, 0.0), p(0.0, y, z), p(0.0, 0.0, z));
    quad(p(x, 0.0, 0.0), p(x, 0.0, z), p(x, y, z), p(x, y, 0.0));
    for _ in 0..40 {
        let lo = p(s.unit() * 7.0, 0.0, s.unit() * 5.0);
        let hi = lo + p(0.1 + s.unit(), 0.1 + s.unit(), 0.1 + s.unit());
        quad(p(lo.x, hi.y, lo.z), p(lo.x, hi.y, hi.z), hi, p(hi.x, hi.y, lo.z));
        quad(lo, p(lo.x, hi.y, lo.z), p(hi.x, hi.y, lo.z), p(hi.x, lo.y, lo.z));
        quad(p(lo.x, lo.y, hi.z), p(hi.x, lo.y, hi.z), hi, p(lo.x, hi.y, hi.z));
        quad(lo, p(lo.x, lo.y, hi.z), p(lo.x, hi.y, hi.z), p(lo.x, hi.y, lo.z));
        quad(p(hi.x, lo.y, lo.z), p(hi.x, hi.y, lo.z), hi, p(hi.x, lo.y, hi.z));
    }
    while tris.len() < n {
        let c = s.within(p(0.2, 0.2, 0.2), p(7.8, 2.8, 5.8));
        let mut corner = || c + s.dir() * 0.1;
        tris.push(Tri { v0: corner(), v1: corner(), v2: corner() });
    }
    tris.truncate(n);
    tris.into_iter()
        .enumerate()
        .map(|(i, tri)| LitTri {
            tri,
            daylight: [s.unit(), s.unit(), s.unit()],
            lamps: [s.unit(), s.unit(), s.unit()],
            material: i as u32 % 13,
        })
        .collect()
}

/// Rays through the window, along the floor and the furniture tops, at corners and edges, and in
/// any direction from outside.
pub fn room_rays(bvh: &TriBvh, n: usize) -> Vec<(Vec3f, Vec3f)> {
    let mut s = Lcg(29);
    (0..n)
        .map(|i| {
            let pane = vec3f(s.unit() * 8.0, s.unit() * 3.0, -0.01);
            let tri = &bvh.tris[(s.unit() * bvh.tris.len() as f32) as usize].tri;
            match i % 4 {
                0 => (pane, (s.within(vec3f(0.0, 0.0, 1.0), vec3f(8.0, 3.0, 6.0)) - pane).normalize()),
                1 => {
                    let y = tri.v0.y + 1.0e-4 * s.unit();
                    (vec3f(pane.x, y, -0.5), vec3f(s.unit() - 0.5, -1.0e-5 * s.unit(), 1.0).normalize())
                }
                2 => {
                    let target = if s.unit() < 0.5 { tri.v0 } else { (tri.v1 + tri.v2) * 0.5 };
                    (pane, (target - pane).normalize())
                }
                _ => (pane, s.dir()),
            }
        })
        .collect()
}

const STREET: f32 = 40.0;

/// `n` towers on a square grid of blocks, most of them turned a little and some leaning.
pub fn city(n: usize) -> Vec<OrientedBox> {
    let mut s = Lcg(17);
    let side = (n as f32).sqrt().ceil() as usize;
    (0..n)
        .map(|i| {
            let half = vec3f(6.0 + 8.0 * s.unit(), 5.0 + 60.0 * s.unit() * s.unit(), 6.0 + 8.0 * s.unit());
            let center = vec3f((i % side) as f32 * STREET, half.y, (i / side) as f32 * STREET);
            let turn = if i % 3 == 0 { 0.0 } else { s.unit() * 3.0 };
            let lean = if i % 7 == 0 { 0.2 } else { 0.0 };
            OrientedBox::new(center, half, vec3f(turn.cos(), 0.0, turn.sin()), vec3f(lean, 1.0, 0.0))
        })
        .collect()
}

/// Rays from the streets of a 64 x 64 [`city`]: at other towers, along the streets, straight along
/// an axis, and up.
pub fn city_rays(n: usize) -> Vec<(Vec3f, Vec3f)> {
    let mut s = Lcg(41);
    (0..n)
        .map(|i| {
            let block = vec3f((s.unit() * 63.0).floor() + 0.5, 0.0, (s.unit() * 63.0).floor() + 0.5) * STREET;
            let ro = block + vec3f(0.0, 1.0 + 30.0 * s.unit(), 0.0);
            let rd = s.dir();
            match i % 4 {
                0 => (ro, vec3f(rd.x, rd.y * 0.1, rd.z).normalize()),
                1 => (ro, vec3f(rd.x * 1.0e-3, rd.y * 1.0e-3, 1.0).normalize()),
                2 => (ro + vec3f(20.0 * rd.x, 0.0, 0.0), vec3f(0.0, 0.0, if rd.z < 0.0 { -1.0 } else { 1.0 })),
                _ => (ro, vec3f(rd.x, rd.y.abs(), rd.z)),
            }
        })
        .collect()
}
