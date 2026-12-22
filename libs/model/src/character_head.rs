//! Layout of the mesh-free character rig and first-person eye anchors.
use makepad_csg_math::portable::PortableFloat;
use super::*;
use super::body::{sfx, side_sign};
use crate::transform::*;

/// Face layout in normalized head coordinates (x, y in -1..1 on the front
/// of the ellipsoid) plus metric results.
#[derive(Clone)]
pub(crate) struct Face {
    pub c: [f64; 3], pub r: [f64; 3],
    pub s: f64,
    pub eye_x: f64, pub eye_y: f64, pub re: f64,
    pub nose_y: f64, pub nose_h: f64, pub nose_w: f64, pub bridge: f64,
    pub mouth_y: f64, pub mouth_w: f64,
    pub jaw_narrow: f64, pub chin: f64,
    pub cheeks: f64,
    /// Brow ridge height; heavier jaws get heavier brows.
    pub ridge: f64,
}
fn gauss(x: f64) -> f64 { (-x * x).pexp() }

impl Face {
    pub fn new(sp: &CharacterSpec, b: &body::Body) -> Face {
        let s = sp.stylize;
        let (nose_h, nose_w, bridge) = match sp.nose.as_str() {
            "none" => (0., 0.1, 0.),
            "straight" => (0.11, 0.075, 0.1),
            "broad" => (0.1, 0.13, 0.04),
            "pointy" => (0.15, 0.07, 0.05),
            "hook" => (0.12, 0.08, 0.1),
            _ => (0.09, 0.1, 0.045),
        };
        let re = b.hh * mix(0.064, 0.105, s) * sp.eye_size;
        Face {
            c: b.head_c, r: b.head_r, s,
            eye_x: 0.37 * sp.eye_spacing * mix(1., 1.05, s), eye_y: mix(0.04, -0.05, s), re,
            nose_y: mix(-0.28, -0.3, s), nose_h: nose_h * sp.nose_size * mix(1., 0.7, s), nose_w: nose_w * sp.nose_size.sqrt(), bridge: bridge * sp.nose_size * mix(1., 0.4, s),
            mouth_y: mix(-0.54, -0.5, s), mouth_w: 0.25 * sp.mouth_width * mix(1., 0.85, s),
            jaw_narrow: mix(0.3, 0.16, s) / sp.jaw.ppowf(0.7), chin: sp.chin,
            cheeks: mix(0.03, 0.06, s),
            ridge: 0.035 * sp.jaw.ppowf(1.3),
        }
    }
    /// Head surface point for a unit direction (Y up, face toward -Z).
    pub fn point(&self, d: [f64; 3]) -> [f64; 3] { self.point_opt(d, true) }
    pub fn point_opt(&self, d: [f64; 3], sockets: bool) -> [f64; 3] {
        let [a, b, c] = self.r;
        let (dx, dy, dz) = (d[0], d[1], d[2]);
        let mut p = [dx * a, dy * b, dz * c];
        let front = (-dz).max(0.);
        if dy < 0. {
            let k = (-dy).ppowf(2.2);
            p[0] *= 1. - self.jaw_narrow * k;
            if dz > 0. { p[2] *= 1. - 0.32 * k; }
            p[2] -= self.chin * 0.1 * c * k * front.sqrt() * gauss(dx / 0.6);
            p[1] -= 0.04 * b * k * front;
        }
        if dy > 0. && dz > 0. { p[2] *= 1. + 0.07 * dy; }
        if dz < 0. { p[2] *= 1. - 0.08 * (1. - (-dy).max(0.)); }
        // Features, in face coordinates, fading off the front.
        let wf = smooth01(0.15, 0.75, front);
        let (fx, fy) = (dx, dy);
        let ax = fx.abs();
        let mut disp = 0.;
        // Nose: a ridge growing from the brow to a rounded tip, with wings.
        let ridge = smooth01(self.eye_y + 0.02, self.nose_y + 0.02, fy) * (1. - smooth01(self.nose_y - 0.02, self.nose_y - 0.09, fy));
        disp += c * (self.nose_h * 0.6 * ridge + self.bridge * 0.4 * ridge) * gauss(fx / (self.nose_w * 0.45));
        disp += c * self.nose_h * gauss(fx / (self.nose_w * 0.7)) * gauss((fy - self.nose_y - 0.01) / 0.065);
        disp += c * self.nose_h * 0.4 * gauss((ax - self.nose_w * 0.75) / 0.05) * gauss((fy - self.nose_y + 0.015) / 0.05);
        if sockets { disp -= self.re * 0.55 * gauss((ax - self.eye_x) / 0.14) * gauss((fy - self.eye_y) / 0.12); }
        disp += c * self.ridge * gauss((fy - self.eye_y - 0.2) / 0.07) * gauss((ax - self.eye_x) / 0.3);
        disp += c * self.cheeks * gauss((ax - 0.42) / 0.2) * gauss((fy - self.eye_y + 0.27) / 0.14);
        // Lips: fuller on realistic faces (stylised ones keep the small mouth).
        let lips = mix(1.35, 1., smooth01(0., 0.5, self.s));
        disp += c * 0.03 * lips * gauss(fx / self.mouth_w) * gauss((fy - self.mouth_y - 0.04) / 0.03);
        disp += c * 0.036 * lips * gauss(fx / (self.mouth_w * 0.85)) * gauss((fy - self.mouth_y + 0.05) / 0.035);
        // Cheekbones: a ridge under the outer eye that catches the light.
        disp += c * 0.025 * (1. - smooth01(0., 0.5, self.s)) * gauss((ax - 0.5) / 0.14) * gauss((fy - self.eye_y + 0.17) / 0.07);
        disp -= c * 0.01 * gauss(fx / self.mouth_w) * gauss((fy - self.mouth_y) / 0.02);
        // Chin ball.
        disp += c * 0.03 * self.chin * gauss(fx / 0.25) * gauss((fy + 0.88) / 0.1);
        let radial = norm(p);
        add(self.c, add(p, mul(radial, disp * wf)))
    }
    /// Direction for face coordinates on the front.
    pub fn dir(&self, fx: f64, fy: f64) -> [f64; 3] { let z = (1. - fx * fx - fy * fy).max(0.02).sqrt(); norm([fx, fy, -z]) }
    pub fn eye_centre(&self, side: usize) -> [f64; 3] {
        let d = self.dir(side_sign(side) * self.eye_x, self.eye_y);
        let p = self.point_opt(d, false);
        add(p, [0., 0., self.re * 0.78])
    }
    pub fn mouth_corner(&self, side: usize) -> [f64; 3] { self.point(self.dir(side_sign(side) * self.mouth_w * 1.05, self.mouth_y)) }
}

pub(crate) fn place_face_joints(sp: &CharacterSpec, b: &mut body::Body) {
    let face = Face::new(sp, b);
    for side in 0..2 {
        let x = sfx(side);
        let e = face.eye_centre(side);
        b.joints[j(&format!("eye_{x}")) as usize] = e;
        b.joints[j(&format!("lid_{x}")) as usize] = e;
        b.joints[j(&format!("brow_{x}")) as usize] = face.point(face.dir(side_sign(side) * face.eye_x, face.eye_y + 0.22));
        b.joints[j(&format!("mouth_{x}")) as usize] = face.mouth_corner(side);
    }
}

pub(crate) fn hair_clearance(sp: &CharacterSpec, a: f64) -> f64 {
    if gear::head_cover(sp).hair { return 0.; }
    let lift = match sp.hair.as_str() {
        "bald" | "none" => return 0.,
        "buzz" | "mohawk" => 0.022,
        "ponytail" | "bun" => 0.11,
        "swept" | "quiff" => 0.39,
        "afro" => 0.64,
        _ => 0.18,
    };
    (lift * sp.hair_volume + 0.03) * a
}
