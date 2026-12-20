//! Anatomical surface in a head-local frame. Coordinates are millimetres
//! above the chin, with positive depth toward the front of the face.
#![forbid(unsafe_code)]

use super::anatomy::{bell, join, tint, tip, SIDES};
use super::params::{FaceSpec, HumanoidLod, HumanoidSpec};
use super::skin::{noise, Palette};
use crate::character_mesh::{mix, smooth01, w1, wmix, Part};
use crate::transform::{mul, Vector3 as V};
use makepad_csg_math::portable::PortableFloat;
use std::f64::consts::{PI, TAU};

#[derive(Clone, Copy)]
pub(super) struct Head {
    pub chin: f64,
    pub k: f64,
    pub z: f64,
    pub width: f64,
    pub face: FaceSpec,
    pub frame: f64,
}

#[derive(Clone, Copy)]
struct Sample {
    id: u32,
    x: f64,
    y: f64,
    eye: [f64; 2],
    front: bool,
}

impl Head {
    pub fn new(spec: &HumanoidSpec, h: f64, height: f64) -> Self {
        let f = spec.face.normalized();
        let b = spec.body.normalized();
        Self { chin: height - h, k: h / 229., z: -0.013 * height / 1.73, face: f, frame: b.frame,
            width: 1. + 0.125 * f.face_width + 0.043 * b.frame + 0.043 * b.fullness - 0.05 * b.head_length }
    }

    pub fn point(&self, x: f64, y: f64, depth: f64) -> V {
        [self.k * x, self.chin + self.k * y, self.z - self.k * depth]
    }
    pub fn local(&self, p: V) -> V {
        [p[0] / self.k, (p[1] - self.chin) / self.k, (self.z - p[2]) / self.k]
    }
    pub(super) fn eye_center(&self) -> f64 { (31.12 + 5.08 * self.face.eye_spacing) * self.width }
    pub(super) fn eye_radius(&self) -> f64 { (14.53 + 2.45 * self.face.eye_size) * self.width }
    pub(super) fn mouth(&self) -> f64 { (24.91 + 6.45 * self.face.mouth_width) * self.width }
    fn nose(&self) -> (f64, f64) { (73. - 9.55 * self.face.nose_length, 1. + 0.34 * self.face.nose_width) }
    fn brow_height(&self) -> f64 { 125.9 + 6.83 * self.face.brow_height - 1.96 * self.frame }
    /// Common arc for the fine hairs and the pigment beneath them.
    fn brow_arc(&self, x: f64) -> (f64, f64) {
        let t = ((x - self.eye_center()) / self.width + 19.8) / 43.1;
        let envelope = smooth01(-0.035, 0.126, t).sqrt() * (1. - smooth01(0.363, 1.04, t));
        let thick = (3.11 + self.face.brow_thickness * 2.02 + self.frame * 0.611) * envelope;
        let y = self.brow_height() - 0.53 + (4.39 - 1.95 * self.frame) * smooth01(0.065, 0.67, t)
            - 6.11 * smooth01(0.628, 1.146, t);
        (y, thick)
    }
    pub(super) fn eye_uv(&self, x: f64, y: f64) -> [f64; 2] {
        [0.5 + (x - x.signum() * (self.eye_center() - 0.52)) / 34., 0.5 - (y - 108.71) / 34.]
    }

    pub fn place_joints(&self, joints: &mut [V]) {
        joints[4] = self.point(0., 44., -3.);
        joints[21] = self.point(0., 73., 3.);
        joints[42] = self.point(0., 108., -81.);
        joints[43] = self.point(0., -12., -102.);
        for (i, (s, _)) in SIDES.into_iter().enumerate() {
            let x = s * self.eye_center();
            joints[22 + i] = self.point(x, 108., 68.);
            joints[24 + i] = self.point(x, 108., 68.);
            joints[26 + i] = self.point(x, self.brow_height(), 78.);
            joints[28 + i] = self.point(s * self.mouth(), 43., 83.);
        }
    }

    /// Horizontal cranial sections. The posterior skull rounds upward
    /// into the occiput and the jaw turns under the zygomatic arch.
    pub fn section(&self, y: f64) -> [f64; 3] {
        let table = [
            [0., 32.2, 77., 48.], [5., 39.8, 84., 49.], [13., 46.5, 87.52, 51.],
            [21., 51.2, 86.46, 53.], [28., 54.3, 85.1, 55.], [35., 56.8, 86.96, 57.],
            [44., 59.4, 89.15, 60.], [53., 61.1, 89.8, 65.], [62., 62.8, 89.42, 70.],
            [71., 65.1, 88.87, 76.], [86., 69.3, 88.6, 85.], [97., 70.7, 86.8, 92.],
            [108., 71.2, 83.6, 97.], [117., 70.4, 84.9, 100.], [125., 69.5, 88.6, 102.],
            [136., 69.1, 90.2, 103.], [149., 70.4, 89., 102.], [163., 72.7, 85.8, 99.],
            [178., 73.2, 78.9, 92.], [191., 69.6, 69.5, 83.], [204., 60.9, 57., 71.],
            [214., 49.5, 43.1, 58.], [222., 34., 27.1, 41.], [227., 18., 11.6, 25.],
            [229., 0., -6.5, 6.5],
        ];
        let i = table.partition_point(|r| r[0] < y).clamp(1, table.len() - 1);
        let (a, b) = (table[i - 1], table[i]);
        let t = ((y - a[0]) / (b[0] - a[0])).clamp(0., 1.);
        // A shape-preserving Hermite section gives continuous slopes
        // through the chin, brow and temples, even at a local extremum.
        let axis = |k: usize| {
            let slope = |i: usize| (table[i][k] - table[i - 1][k]) / (table[i][0] - table[i - 1][0]);
            let tangent = |p: f64, q: f64| if p * q <= 0. { 0. } else { 2. * p * q / (p + q) };
            let rate = slope(i);
            let lo = if i == 1 { rate } else { tangent(slope(i - 1), rate) };
            let hi = if i + 1 == table.len() { rate } else { tangent(rate, slope(i + 1)) };
            mix(a[k], b[k], t * t * (3. - 2. * t)) + t * (1. - t) * (b[0] - a[0]) * mix(lo, -hi, t)
        };
        let mut width = axis(1) * self.width;
        width *= 1. + (0.211 * self.face.jaw_width + 0.064 * self.frame) * bell(y, 29., 60.);
        width += 3.78 * self.face.cheekbones * bell(y, 91., 32.);
        [width, axis(2), axis(3)]
    }

    pub(super) fn lip_line(&self, x: f64) -> f64 {
        let r = x.abs() / self.mouth();
        43. + 0.44 * bell(r, 0.225, 0.331) - 0.314 * bell(r, 0.603, 0.39) + 0.426 * r.min(1.).powi(3)
    }

    pub(super) fn lip_border(&self, x: f64) -> (f64, f64) {
        let r = x.abs() / self.mouth();
        let bow = 5.76 + 1.42 * bell(r, 0.295, 0.35) - 0.389 * bell(r, 0., 0.186);
        let width = (1. + self.face.lip_fullness * 0.524 - 0.082 * self.frame)
            * (1. - r * r).max(0.).ppowf(0.734);
        (-7.34 * width, bow * width)
    }

    pub(super) fn lip_uv(&self, x: f64, y: f64) -> [f64; 2] {
        let (lower, upper) = self.lip_border(x);
        let v = y - self.lip_line(x);
        let radius = if v < 0. { -lower } else { upper };
        [0.5 + 0.43 * x / self.mouth(), 0.5 - 0.428 * (v / radius.max(1.14)).clamp(-1.14, 1.14)]
    }

    fn lip(&self, x: f64, y: f64) -> (f64, f64) {
        let r = x.abs() / self.mouth();
        let above = y > 43.;
        let v = y - 43.;
        let (lower, upper) = self.lip_border(x);
        let width = -lower / 7.34;
        let edge = if above { 6. } else { 7. };
        let scale = ((if above { upper } else { -lower }) / edge).max(0.18);
        let shape = v * scale;
        let warped = if v.abs() <= edge { self.lip_line(x) + shape }
            else {
                let peak = self.lip_line(x) + shape.signum() * edge * scale;
                mix(peak, 43. + v.signum() * 18., (v.abs() - edge) / (18. - edge))
            };
        let shift = mix(y, warped, smooth01(1.165, 0.985, r));
        let depth = if above { 3.11 + 0.72 * bell(r, 0.301, 0.31) } else { 3.89 };
        let seam = 0.63 * bell(v.abs(), 0., 1.49);
        let relief = width * (depth * (0.57 * bell(v.abs(), 2.46, 4.57) + 0.67 * bell(v.abs(), 0., 7.4)) - seam);
        (shift, relief)
    }

    fn eye_line(&self, dx: f64) -> f64 {
        108. + (0.84 + 2.89 * self.face.eye_tilt) * (dx / self.eye_radius()).clamp(-1., 1.)
    }

    fn lid_margins(&self, dx: f64) -> (f64, f64) {
        let t = dx / self.eye_radius();
        let size = 1. + 0.204 * self.face.eye_size - 0.095 * self.frame;
        let aperture = size * (1. - t * t).max(0.).ppowf(0.783);
        let cy = self.eye_line(dx);
        (cy - 0.177 - 3.74 * aperture * (1. + 0.216 * t), cy + 0.232 + 5.84 * aperture * (1. - 0.238 * t))
    }

    fn cornea(&self, dx: f64, dy: f64) -> f64 {
        let lens = bell(dx.phypot(dy), 0., 7.48);
        let turn = 0.143 + 0.19 * smooth01(2., 14., dx.abs());
        80.48 - turn * dx - 0.0249 * dx * dx - 0.0258 * dy * dy + 1.24 * lens
    }

    /// Lid margins surround the anterior eye patch. The cornea rises
    /// toward the centre of the iris, with a second curved wet rim.
    fn orbit(&self, x: f64, y: f64, depth: f64) -> (f64, f64, f64) {
        let dx = x - self.eye_center();
        let t = dx / self.eye_radius();
        let lateral = smooth01(1.47, 0.963, t.abs());
        let (lower, upper) = self.lid_margins(dx);
        let shifted = if y < 102. { mix(91., lower, (y - 91.) / 11.) }
            else if y > 114. { mix(upper, 127., (y - 114.) / 13.) }
            else { mix(lower, upper, (y - 102.) / 12.) };
        let rim = (102. - y).max(y - 114.).max(0.);
        // Continue the margin into the lids. Evaluating a whole sphere
        // up to the eyebrow would cut a trough at the inner canthus.
        let dy = shifted.clamp(lower, upper) - 108.;
        let curve = 1. - t.abs().min(1.).powi(2);
        let fold = if y < 102. { 2.17 + 1.97 * curve } else { 3.55 + 1.89 * curve };
        let lid = if y < 102. { 0.94 * bell(rim, 1.14, 1.98) - 0.31 * bell(rim, fold, 2.62) }
            else if y > 114. { 1.83 * bell(rim, 2.07, 3.21) - 0.93 * bell(rim, fold, 2.24) } else { 0. };
        let around = dx.clamp(-self.eye_radius(), self.eye_radius());
        let shape = self.cornea(around, dy) - 0.38 * (dx - around) + lid * (0.39 + 0.61 * curve);
        let crease = bell(rim, fold, 1.87) * lateral * (0.12 + 0.88 * curve);
        let distance = rim.phypot((dx - around) * 1.21);
        let weight = smooth01(if y < 102. { 11. } else { 13. }, 0.65, distance);
        (mix(y, shifted, lateral), mix(depth, shape, weight), crease)
    }

    fn front_depth(&self, x: f64, y: f64, baseline: f64) -> f64 {
        let f = self.face;
        let mid = bell(x, 0., 38.);
        let dx = x - self.eye_center();
        let zygoma = bell(x, 43., 32.) * bell(y, 84., 31.);
        let orbital = bell(dx, 0., 22.) * bell(y, 109., 18.);
        let brow = bell(dx, 0., 26.) * bell(y, self.brow_height() - 3., 10.);
        let philtrum = (0.49 * bell(x, 3.79, 3.61) - 0.62 * bell(x, 0., 4.01)) * bell(y, 56., 10.);
        let chin = bell(x, 0., 25.) * bell(y, 12., 20.);
        let cheek = (3.53 - 1.85 * self.frame) * bell(x, 32., 32.) * bell(y, 68., 31.);
        let fold = bell(x, 17. + (66. - y) * 0.426, 5.64) * bell(y, 55., 19.);
        let (nose_y, width) = self.nose();
        let nx = x / width;
        let bridge = (10.22 + 5.84 * f.nose_bridge + 2.82 * self.frame) * bell(nx, 0., 14.48 + 0.173 * (y - 89.).max(0.))
            * bell(y, nose_y + 19., 41.) * smooth01(nose_y - 9., nose_y + 9., y);
        let tip = (14.06 + 2.37 * f.nose_bridge + 1.1 * f.nose_length)
            * bell(nx, 0., 13.86) * bell(y, nose_y + 1.42, 14.95);
        let wing = 8.41 * bell(nx, 10.8, 10.49) * bell(y, nose_y - 2.04, 9.31);
        let septum = 3.53 * bell(nx, 0., 6.66) * bell(y, nose_y - 5.26, 7.12);
        let nostril = 1.47 * bell(nx, 7.91, 4.8) * bell(y, nose_y - 6.43, 3.68);
        let muscle = bell(x, 39., 23.) * bell(y, 46., 28.);
        baseline + (4.38 + 4.64 * f.cheekbones) * zygoma + cheek - 2.28 * orbital
            + (1.93 + 3.22 * self.frame) * brow + philtrum + 7.21 * f.chin_prominence * chin
            + (bridge + tip + wing + septum - nostril) * mid - 1.09 * fold
            + muscle * (1.87 * f.jaw_width - 0.92 * f.cheekbones)
    }

    fn sample(&self, part: &mut Part, t: f64, level: f64, spec: &HumanoidSpec) -> Sample {
        let (sn, cs) = t.psin_cos();
        let [width, front, back] = self.section(level);
        let x = -sn * width;
        let a = x.abs();
        let mut y = level;
        let mut intensity = 1.;
        let mut redness = 0.;
        let mut depth;
        if cs > 0. {
            let baseline = front * cs.ppowf(0.747 + 0.196 * smooth01(137., 215., y) + 0.21 * bell(y, 7., 27.));
            depth = self.front_depth(a, y, baseline);
            if (25. ..=61.).contains(&level) {
                let (shift, relief) = self.lip(a, level);
                y = shift;
                depth += relief;
                intensity -= 0.125 * bell(a, self.mouth(), 5.31) * bell(y, 44., 5.);
                // Occlusion at the lip seam and at the vermilion border.
                intensity -= (0.28 * bell(level, 43., 1.89) + 0.186 * bell(level, 47.2, 4.)
                    + 0.103 * bell(level, 36., 2.6)) * smooth01(1.09, 0.945, a / self.mouth());
            }
            if (91. ..=127.).contains(&level) {
                let (shift, sculpt, crease) = self.orbit(a, level, depth);
                y = shift;
                depth = sculpt;
                intensity -= (0.248 + 0.17 * spec.skin.age) * crease;
                redness += 0.221 * crease;
                let socket = bell(a, self.eye_center(), self.eye_radius() * 1.56);
                intensity -= socket * (0.48 * bell(level, 115., 7.9) + 0.28 * bell(level, 101.6, 4.64));
                redness += socket * (0.273 * bell(level, 116., 6.14) + 0.194 * bell(level, 101., 2.71));
                let duct = bell(a, self.eye_center() - self.eye_radius(), 3.28) * bell(y, 107., 3.82);
                redness += 0.31 * duct;
                intensity -= 0.123 * duct;
            }
            if (108. ..=146.).contains(&level) {
                let (arch, thick) = self.brow_arc(a);
                intensity -= 0.795 * smooth01(0., 1.41, thick) * bell(y, arch, thick + 2.67);
            }
            let (nose, scale) = self.nose();
            let nostril = bell(a / scale, 7.86, 5.18) * bell(y, nose - 6.61, 2.21);
            intensity -= 0.47 * nostril + 0.161 * bell(y, nose - 7., 5.) * bell(a, 0., 21.);
            intensity -= 0.114 * bell(y, 27., 4.93) * bell(a, 0., 24.);
            redness += 0.085 * bell(y, nose, 11.9) * bell(a, 0., 17.3);
        } else {
            depth = back * cs;
        }
        // The underside is one sloping arc from the mental eminence to
        // the nape. Its vertical derivative stays positive at the occiput.
        let under = (1. - (level / 121.).min(1.).ppowf(1.19)).powi(2);
        y += 59.4 * smooth01(0.868, -0.918, cs) * under;
        y += (5.74 - 4.27 * self.face.jaw_width) * sn * sn * bell(level, 0., 62.);
        y -= 9.72 * self.face.chin_length * bell(level, 0., 45.) * smooth01(0.12, 0.99, cs);
        let mut weights = w1(4);
        let jaw = smooth01(47., 18., y) * smooth01(0., 53., depth);
        if jaw > 0. { weights = wmix(&weights, &w1(21), jaw * 0.75); }
        if cs > 0. && (91. ..=150.).contains(&level) {
            let side = u32::from(x > 0.);
            let dx = a - self.eye_center();
            // Keep the canthi and the lid margins on the skull. Only
            // the exposed interior of each eye follows the gaze pivot.
            let eye = smooth01(1., 0.56, dx.abs() / self.eye_radius()) * smooth01(6., 1.8, (level - 108.).abs());
            if eye > 0. { weights = wmix(&weights, &w1(22 + side), eye); }
            let brow = bell(dx, 0., 28.) * bell(level, self.brow_height(), 14.) * smooth01(114., 123., level);
            if brow > 0. { weights = wmix(&weights, &w1(26 + side), 0.52 * brow); }
        }
        let color = [intensity, intensity * (1. - redness), intensity * (1. - redness * 0.785)];
        let id = tint(part, self.point(x, y, depth), weights, color);
        let eye = self.eye_uv(x, y);
        Sample { id, x, y, eye, front: cs > 0. }
    }

    fn columns(&self, lod: HumanoidLod) -> Vec<f64> {
        let (inner, eye, temple, rear) = match lod {
            HumanoidLod::Game => (7, 14, 8, 10),
            HumanoidLod::Medium => (9, 16, 10, 12),
            HumanoidLod::High => (11, 20, 12, 14),
            HumanoidLod::Studio => (14, 24, 14, 18),
        };
        let width = self.section(108.)[0];
        let first = ((self.eye_center() - self.eye_radius()) / width).pasin();
        let last = ((self.eye_center() + self.eye_radius()) / width).pasin();
        let mut half = Vec::new();
        for (a, b, count) in [(0., first, inner), (first, last, eye), (last, PI * 0.5, temple), (PI * 0.5, PI, rear)] {
            half.extend((0..count).map(|i| mix(a, b, i as f64 / count as f64)));
        }
        half.iter().copied().chain([PI]).chain(half.iter().skip(1).rev().map(|t| TAU - t)).collect()
    }

    fn neck(&self, part: &mut Part, root: &[u32], jaw: &[Sample], angles: &[f64], width: f64, mat: u32) {
        let n = root.len();
        let mut last = root.to_vec();
        let mut previous = 0.;
        for (r, t) in [0.17, 0.31, 0.45, 0.554, 0.651, 0.752, 0.83, 0.907, 0.968].into_iter().enumerate() {
            let mut row = Vec::new();
            for (i, &angle) in angles.iter().enumerate() {
                let (sn, cs) = angle.psin_cos();
                let target = part.positions[jaw[i].id as usize];
                let station = angle * n as f64 / TAU;
                let k = station.floor() as usize;
                let origin = |k: usize| part.positions[root[k % n] as usize];
                let base_y = mix(origin(k)[1], origin(k + 1)[1], station - k as f64);
                let sternum = bell(sn.abs(), 0.352 + 0.716 * t, 0.246) * smooth01(-0.135, 0.4, cs);
                let throat = bell(t, 0.446, 0.217) * bell(sn, 0., 0.411) * cs.max(0.);
                let radius = width * (1.14 - 0.239 * smooth01(0., 0.691, t) + 0.069 * sternum + 0.03 * throat);
                let mut p = [-radius * sn, mix(base_y, target[1], t), width * (0.174 - 0.334 * t) - radius * cs];
                // Smooth the cylinder into the final elliptical chest ring.
                // The angular samples are much closer on the front of the neck.
                let blend = smooth01(0.425, 0., t);
                for d in [0, 2] {
                    let base = mix(origin(k)[d], origin(k + 1)[d], station - k as f64);
                    p[d] = mix(p[d], base, blend);
                }
                let turn = smooth01(0.334 + 0.25 * cs, 1., t);
                p[0] = mix(p[0], target[0], turn);
                p[2] = mix(p[2], target[2], turn);
                p[1] += 0.261 * (target[1] - base_y) * t * (1. - t) * cs.max(0.);
                let shade = 1. - 0.063 * cs.max(0.) * bell(t, 0.75, 0.64) + 0.044 * sternum;
                // Posterior rows rise to the occiput, so they turn with
                // the skull earlier than the same ring at the throat.
                let cranial = smooth01(-31., 46., (p[1] - self.chin) / self.k);
                let w = wmix(&w1(3), &w1(4), smooth01(0.203, 0.963, t).max(cranial));
                row.push(tint(part, p, w, [shade, shade.powi(2), shade.powi(2)]));
            }
            if r == 0 {
                // The facial grid is denser near the orbits. Match angular
                // intervals across the neck to avoid a spiral seam.
                let mut i = 0;
                let mut k = 0;
                let m = row.len();
                while i < n || k < m {
                    let a = (i + 1) as f64 / n as f64;
                    let b = angles.get(k + 1).copied().unwrap_or(TAU) / TAU;
                    let u = i as f64 / n as f64;
                    let v = angles.get(k).copied().unwrap_or(TAU) / TAU;
                    let mut vertices = vec![last[i % n]];
                    let mut uv = vec![[u, 0.]];
                    if i < n && (k == m || a <= b + 1e-8) {
                        i += 1;
                        vertices.push(last[i % n]);
                        uv.push([a, 0.]);
                    }
                    if k < m && b <= a + 1e-8 {
                        vertices.push(row[(k + 1) % m]);
                        uv.push([b, t]);
                    }
                    vertices.push(row[k % m]);
                    uv.push([v, t]);
                    part.poly(vertices, uv, mat);
                    if k < m && b <= a + 1e-8 { k += 1; }
                }
            } else { join(part, &last, &row, mat, previous, t); }
            last = row;
            previous = t;
        }
        let edge: Vec<_> = jaw.iter().map(|p| p.id).collect();
        join(part, &last, &edge, mat, previous, 1.);
    }

    pub fn build(&self, part: &mut Part, neck: &[u32], spec: &HumanoidSpec, palette: &Palette, neck_width: f64) {
        let angles = self.columns(spec.lod);
        let levels = [
            0., 3., 6., 10., 14., 18., 22., 25., 28., 31., 34., 36., 38., 40., 41.7, 42.64, 43.36,
            44.16, 45.7, 47.4, 49., 51., 53., 55.5, 58., 60., 62., 64., 65.4, 66.7, 68., 69.5, 71.,
            73., 75., 77., 80., 83., 86., 89., 91., 94., 96.6, 98.4, 100., 101.24, 102., 103.5,
            105., 106.5, 108., 109.5, 111., 112.5, 114., 114.88, 116., 117.5, 119.6, 121., 123.6,
            127., 130., 133.6, 137., 142., 148., 155., 162., 169., 176., 183., 190., 197., 204.,
            211., 217., 222., 225.4, 227.6,
        ];
        let mut last: Vec<Sample> = Vec::new();
        for (r, &level) in levels.iter().enumerate() {
            crate::mesh::pace();
            let row: Vec<_> = angles.iter().map(|&t| self.sample(part, t, level, spec)).collect();
            if r == 0 {
                self.neck(part, neck, &row, &angles, neck_width, palette.skin);
            } else {
                for k in 0..row.len() {
                    let next = (k + 1) % row.len();
                    let points = [last[k], last[next], row[next], row[k]];
                    let y = (level + levels[r - 1]) * 0.5;
                    let x = (points[0].x + points[1].x).abs() * 0.5;
                    let r_eye = ((x - self.eye_center()) / self.eye_radius()).abs();
                    let lip = x / self.mouth();
                    let mat = if !points[0].front || !points[1].front { palette.skin }
                        else if r_eye < 1. && (102. ..114.).contains(&y) { palette.eye }
                        else if r_eye < 1.03 && (114. ..114.88).contains(&y) { palette.lash }
                        else if lip < 1.025 && (42.64 ..43.36).contains(&y) { palette.shadow }
                        else if lip < 0.985 && (36. ..49.).contains(&y) { palette.lip }
                        else if level < 167. { palette.face } else { palette.skin };
                    let uv = |p: &Sample| if mat == palette.eye { p.eye }
                        else if mat == palette.lip { self.lip_uv(p.x, p.y) }
                        else { [0.5 + p.x / 224., 1. - p.y / 224.] };
                    part.poly(points.iter().map(|p| p.id).collect(), points.iter().map(uv).collect(), mat);
                }
            }
            last = row;
        }
        let crown = part.vertex(self.point(0., 229., -6.5), w1(4));
        tip(part, &last.iter().map(|v| v.id).collect::<Vec<_>>(), crown, palette.skin, 0.95);
        for (s, _) in SIDES {
            self.ear(part, s, palette);
            self.eyelashes(part, s, spec.lod, palette.lash);
        }
        self.details(part, palette);
    }

    /// Small tapered fans follow the upper lid. The roots share the
    /// corneal surface and blink field with the dark waterline.
    fn eyelashes(&self, part: &mut Part, s: f64, lod: HumanoidLod, mat: u32) {
        let count = match lod { HumanoidLod::Game => 19, HumanoidLod::Medium => 26,
            HumanoidLod::High => 36, HumanoidLod::Studio => 47 };
        for k in 0..count {
            let t = -0.846 + 1.816 * (k as f64 + 0.55 + 0.24 * (noise(k, 1) - 0.5)) / count as f64;
            let dx = t * self.eye_radius();
            let (_, upper) = self.lid_margins(dx);
            let base = self.cornea(dx, upper - 108.) + 0.718;
            let full = (0.413 + 0.587 * bell(t, 0.253, 1.153)) * (0.78 + 0.44 * noise(k, 2));
            let curl = full * (2.43 - 0.46 * self.frame);
            let sweep = full * (1.22 + 2.25 * t + noise(k, 4) - 0.5);
            let thickness = (0.392 + 0.144 * noise(k, 3)) * (47. / count as f64).sqrt();
            let mut last = [0; 2];
            for (i, q) in [0., 0.47, 1.].into_iter().enumerate() {
                let y = upper + 0.302 + curl * q * (1.48 * q - 0.48);
                let z = base + (4.38 + 2.07 * full) * q * (1.32 - 0.32 * q);
                let mut row = [0; 2];
                for a in 0..2 {
                    let x = self.eye_center() + dx + sweep * q + (a as f64 - 0.5) * thickness * (1. - 0.84 * q);
                    row[a] = part.vertex(self.point(s * x, y, z), w1(4));
                }
                if i > 0 {
                    let mut v = vec![last[0], row[0], row[1], last[1]];
                    if s < 0. { v.reverse(); }
                    part.poly(v, vec![[0., 0.], [0., 1.], [1., 1.], [1., 0.]], mat);
                }
                last = row;
            }
        }
    }

    fn ear(&self, part: &mut Part, s: f64, palette: &Palette) {
        let scale = 1. + 0.17 * self.face.ear_size;
        let center = 69.47 * self.width;
        let n = 20;
        let inner = tint(part, self.point(s * (center + 1.), 91., 4.), w1(4), [0.755, 0.539, 0.488]);
        let mut prev = Vec::new();
        let mut last = 0.;
        // The concha, antihelix, groove and rolled helix form a single
        // closed surface folded back behind the temporal bone.
        for (i, (radius, offset, shade)) in [(0.23, 3.2, 0.74), (0.445, 7.87, 0.965), (0.659, 5.6, 0.781),
            (0.818, 8.86, 0.98), (0.968, 7.21, 1.), (1., 3.12, 0.94), (0.857, -1.57, 0.869), (0.45, -3.4, 0.81)].into_iter().enumerate() {
            let mut row = Vec::new();
            for k in 0..n {
                let (sin, cos) = (-s * k as f64 * TAU / n as f64).psin_cos();
                let y = radius * sin;
                let z = radius * cos * (0.911 + 0.14 * sin);
                let x = center + scale * (offset + 2.98 * y - 6.61 * z + 2.45 * bell(y, -0.8, 0.34));
                let p = self.point(s * x, 94. + scale * 29.8 * y, 0.42 + scale * (14.2 * z - 6.34 * y));
                row.push(tint(part, p, w1(4), [shade, shade * 0.831, shade * 0.798]));
            }
            let v = (i + 1) as f64 / 10.;
            if i == 0 {
                let mut rev = row.clone();
                rev.reverse();
                tip(part, &rev, inner, palette.skin, 0.);
            } else { join(part, &prev, &row, palette.skin, last, v); }
            prev = row;
            last = v;
        }
        let rear = part.vertex(self.point(s * (center - 4.7), 94., 0.), w1(4));
        tip(part, &prev, rear, palette.skin, last);
    }

    /// Brows taper past the outer orbit. Each nostril follows the ala.
    pub fn details(&self, part: &mut Part, palette: &Palette) {
        for (i, (s, _)) in SIDES.into_iter().enumerate() {
            // Fine hairs are upright near the nose and comb outward at the
            // tail. Each one follows the actual upper orbital surface.
            for k in 0..154 {
                let n = |salt| noise(k + i as u32 * 154, salt);
                let t = (k as f64 + n(0)) / 154.;
                let x0 = self.eye_center() + (t * 39.05 - 19.8) * self.width;
                let lay = smooth01(0., 0.74, t);
                let dx = (0.88 + 5.81 * lay) * (0.76 + 0.51 * n(1));
                let root = 1.53 * n(2) - 1.02;
                let tip = mix(0.58 + 0.43 * n(3), 0.316 * root, lay);
                let radius = (0.171 + 0.117 * n(4)) * (1. - 0.347 * lay);
                let mut v = Vec::new();
                for (u, a) in [(0., -1.), (1., -1.), (1., 1.), (0., 1.)] {
                    let r = a * radius * (1. - 0.718 * u);
                    let x = x0 + u * dx - r * (1. - lay);
                    let (arch, thick) = self.brow_arc(x);
                    let y = arch + mix(root, tip, u) * thick + r * (0.37 + lay * 0.63);
                    let offset = x - self.eye_center();
                    let (_, upper) = self.lid_margins(offset);
                    let edge = smooth01(1.47, 0.963, (offset / self.eye_radius()).abs());
                    let level = if y >= 127. { y } else {
                        127. - (127. - y) * 13. / (127. - mix(114., upper, edge).min(y))
                    };
                    let [w, depth, _] = self.section(level);
                    let base = self.front_depth(x, level, depth * (1. - (x / w).powi(2)).max(0.).ppowf(0.3735));
                    let (_, z, _) = self.orbit(x, level, base);
                    let p = self.point(s * x, y, z + 0.41 + 0.34 * n(5));
                    let influence = bell(offset, 0., 28.) * bell(level, self.brow_height(), 14.) * smooth01(114., 123., level);
                    let w = wmix(&w1(4), &w1(26 + i as u32), 0.52 * influence);
                    v.push(tint(part, p, w, [0.61 + 0.639 * n(6); 3]));
                }
                if s > 0. { v.reverse(); }
                part.poly(v, vec![[0., 0.], [1., 0.], [1., 1.], [0., 1.]], palette.brow);
            }
            let mut last = [0; 2];
            for k in 0..=10 {
                let t = k as f64 / 10.;
                let (nose, scale) = self.nose();
                let x = (4.67 + t * 6.85) * scale;
                let base = nose - 6.88 + 1.21 * (PI * t).psin() + 0.83 * t;
                let mut row = [0; 2];
                for a in 0..2 {
                    let y = base + (a as f64 - 0.5) * (0.22 + 1.27 * (PI * t).psin());
                    let [w, depth, _] = self.section(y);
                    let z = self.front_depth(x, y, depth * (1. - (x / w).powi(2)).ppowf(0.3735));
                    row[a] = part.vertex(self.point(s * x, y, z + 0.647), w1(4));
                }
                if k > 0 {
                    let mut v = vec![last[0], row[0], row[1], last[1]];
                    if s > 0. { v.reverse(); }
                    part.poly(v, vec![[t - 0.1, 0.], [t, 0.], [t, 1.], [t - 0.1, 1.]], palette.shadow);
                }
                last = row;
            }
        }
    }

    /// Shape-key fields use the same local landmarks on a native archive.
    /// Independently closing each eyelid retains a narrow wet line at rest.
    pub fn deltas(&self, point: V) -> [V; 7] {
        let [x, y, depth] = self.local(point);
        let mut out = [[0.; 3]; 7];
        if !(0. ..=159.).contains(&y) || depth < 21. || x.abs() > 71. { return out; }
        let sign = x.signum();
        let x = x.abs();
        let cheek = bell(x, 39., 27.) * bell(y, 76., 31.);
        let corner = bell(x, self.mouth(), 23.) * bell(y, 43., 19.);
        let lip = bell(x, 0., 36.) * bell(y, 44., 16.);
        let brow = bell(x, self.eye_center(), 34.) * bell(y, self.brow_height(), 14.);
        let lower = smooth01(self.lip_line(x) + 0.68, self.lip_line(x) - 0.67, y);
        let jaw = lower * smooth01(61., 15., y) * smooth01(16., 74., depth);
        out[0] = [sign * 3.8 * corner, 6.8 * corner + 2.5 * cheek + 0.55 * lip, 1.74 * corner - 1.8 * cheek];
        out[1] = [-sign * 1.2 * corner, -4.78 * corner + 0.456 * lip, -0.73 * lip];
        out[2] = [-sign * 3.17 * corner, 5.53 * brow - 5.4 * jaw + 0.751 * lip, -1.06 * lip];
        let dx = x - self.eye_center();
        let cy = self.eye_line(dx) - 0.62;
        let aperture = smooth01(1.34, 0.922, (dx / self.eye_radius()).abs());
        let (lower, upper) = self.lid_margins(dx);
        let margin = if y < cy { cy - lower } else { upper - cy };
        let eye = aperture * smooth01(17., margin + 0.35, (y - cy).abs());
        let dy = (cy - y) * 0.967 * eye;
        let z = (self.cornea(dx, y - 108.) - self.cornea(dx, y + dy - 108.)) * eye;
        out[if sign < 0. { 3 } else { 4 }] = [0., dy, z];
        let furrow = bell(x, 16., 29.) * bell(y, self.brow_height(), 17.);
        out[5] = [-sign * 2.72 * furrow, -3.747 * furrow + 0.83 * brow, -0.934 * furrow];
        out[6] = [-sign * 0.41 * corner, -14.2 * jaw - 2.184 * lip * lower, 2.493 * jaw];
        out.map(|v| mul(v, self.k))
    }
}
