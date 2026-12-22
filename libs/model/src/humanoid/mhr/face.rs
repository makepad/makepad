// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0).
//! Fit the procedural facial features to a shaped MHR surface. All offsets are
//! measured in the shared millimetre frame and leave the neutral scan intact.
#![forbid(unsafe_code)]

use super::Archive;
use crate::character_mesh::{smooth01 as smooth, Part};
use crate::humanoid::anatomy::bell;
use crate::humanoid::face::Head;
use crate::humanoid::params::{FaceSpec, HumanoidSpec};
use crate::humanoid::skin::{face_uv, Palette};
use crate::mesh;
use crate::transform::{add, dot, lerp, mul, sub, Vector3 as V};
use makepad_csg_math::portable::PortableFloat;

impl Archive {
    /// Fit the shared head frame after body sculpting and height normalization.
    /// The eyes are the fixed reference. Crown and chin constrain scale on
    /// either side so a long lower face does not lift the groom off the scalp.
    pub(in crate::humanoid) fn fitted_head(&self, spec: &HumanoidSpec, joints: &[V], part: &Part) -> Head {
        let body = spec.body.normalized();
        let height = body.height * 0.01;
        let unit = height / 1730. * (1. + 0.123 * body.head_size) * (1. + 0.1 * body.head_length);
        let mut head = Head::new(spec, 229. * unit, height);
        let eyes = lerp(joints[22], joints[23], 0.5);
        let spacing = (joints[23][0] - joints[22][0]).abs();
        if spacing <= 0. { return head; }

        let marks = &self.landmarks;
        let eye_y = (self.base[marks.left.eye_upper][1] as f64 + self.base[marks.left.eye_lower][1] as f64) * 0.5;
        let chin_y = self.base[marks.chin][1] as f64;
        let drop = if eye_y > chin_y { (eye_y - chin_y) * 10. } else { 108. };
        let target = [0., eyes[1] - drop * unit, eyes[2] - 12. * unit];
        let mut best = f64::INFINITY;
        let mut chin = target;
        let mut crown = f64::NEG_INFINITY;
        for &p in &part.positions {
            if p[0].abs() > 25. * unit { continue; }
            crown = crown.max(p[1]);
            if p[2] > eyes[2] || p[1] > eyes[1] - 70. * unit { continue; }
            let v = sub(p, target);
            let d = dot(v, v);
            if d < best { best = d; chin = p; }
        }
        let lower = eyes[1] - chin[1];
        let upper = crown - eyes[1];
        head.k = if upper > 0. {
            (108. * lower + 121. * upper) / (108. * 108. + 121. * 121.)
        } else { lower / 108. };
        head.chin = eyes[1] - 108. * head.k;
        head.z = eyes[2] + 68. * head.k;
        head.width = spacing * (1. + 0.083 * head.face.face_width) / (63.4 * head.k);
        head
    }

    /// The fitting is independent of the statistical identity basis. Each
    /// control deforms a smooth local field, preserving native topology, skin
    /// influences, UV seams and the separation between the two lip surfaces.
    pub(in crate::humanoid) fn sculpt_face(&self, spec: &HumanoidSpec, head: &Head, part: &mut Part) {
        let f = spec.face.normalized();
        if f == FaceSpec::default() { return; }
        let base_width = head.width / (1. + 0.083 * f.face_width);
        let eye_radius = 14.69 * base_width;
        for (i, p) in part.positions.iter_mut().enumerate() {
            if i % 1024 == 0 { mesh::pace(); }
            let [x, y, d] = head.local(*p);
            let a = x.abs() / base_width;
            if y < -40. || y > 235. || a > 110. || d < -130. || d > 155. { continue; }
            let front = smooth(12., 56., d);
            let side = x.signum();
            let mask = smooth(-34., 22., y) * smooth(235., 204., y);
            let mut dx = 0.083 * f.face_width * x.abs() * mask;
            let (mut dy, mut dz) = (0., 0.);

            let jaw = bell(y, 30., 57.) * smooth(-33., 29., d);
            dx += 0.157 * f.jaw_width * x.abs() * jaw;
            let chin = bell(a, 0., 39.) * front;
            dy -= 4.68 * f.chin_length * chin * bell(y, 0., 41.);
            dz += 4.66 * f.chin_prominence * chin * bell(y, 11., 23.);
            let cheek = f.cheekbones * bell(y, 90., 31.) * smooth(-22., 31., d);
            dx += 2.92 * cheek * smooth(16., 54., a);
            dz += 3.89 * cheek * bell(a, 41., 24.);

            let nose = front * smooth(33., 11., a) * smooth(32., 9., (y - 72.).abs());
            dx += 0.184 * f.nose_width * x.abs() * nose;
            dy -= 5.1 * f.nose_length * nose;
            dz += f.nose_bridge * front * (4.4 * bell(a, 0., 14.) * bell(y, 91., 33.)
                + 1.72 * bell(a, 0., 12.) * bell(y, 73., 11.));

            let ex = x.abs() - 31.7 * base_width;
            let eye = front * smooth(31., 13., (a - 31.7).abs()) * smooth(23., 7., (y - 108.).abs());
            dx += eye * (4.12 * f.eye_spacing * head.width + 1.79 * f.eye_size * ex / 14.69);
            dy += eye * (0.195 * f.eye_size * (y - 108.) + 1.95 * f.eye_tilt * (ex / eye_radius).clamp(-1., 1.));
            let brow = front * bell(y, 128., 17.) * smooth(32., 11., (a - 31.7).abs());
            dy += brow * (5.6 * f.brow_height + (y - 128.) * 0.26 * f.brow_thickness);
            dz += brow * 1.02 * f.brow_thickness;

            let lip = front * smooth(45., 23., a) * smooth(19., 6., (y - 43.).abs());
            dx += f.mouth_width * (5.2 / 24.61) * x.abs() * lip;
            let fullness = f.lip_fullness * lip * smooth(28., 12., a);
            dy += 0.395 * fullness * (y - 43.);
            dz += 2.32 * fullness * bell(y, 43., 11.);

            let ear = 0.17 * f.ear_size * smooth(53., 69., a)
                * smooth(54., 26., (y - 94.).abs()) * smooth(43., 17., d.abs());
            dx += ear * (a - 69.47) * base_width;
            dy += ear * (y - 94.);
            dz += ear * d;
            *p = add(*p, mul([side * dx, dy, -dz], head.k));
        }
    }

    /// Assign face materials on the evaluated mesh. The UV of each eye is
    /// independent of the archive's texture layouts and the other eye.
    pub(in crate::humanoid) fn shade_face(&self, head: &Head, part: &mut Part, palette: &Palette) {
        let center = head.eye_center();
        let radius = head.eye_radius();
        let eye_size = 1. + 0.195 * head.face.eye_size - 0.086 * head.frame;
        for (i, poly) in part.polys.iter_mut().enumerate() {
            if i % 1024 == 0 { mesh::pace(); }
            if poly.material != palette.skin { continue; }
            let centroid = poly.vertices.iter().fold([0.; 3], |p, &id| add(p, part.positions[id as usize]));
            let [x, y, d] = head.local(mul(centroid, 1. / poly.vertices.len() as f64));
            if !(-9. ..=167.).contains(&y) || d <= 0. || x.abs() > 97. * head.width { continue; }
            let t = (x.abs() - center) / radius;
            let eyelid = y - 108. - (0.97 + 1.95 * head.face.eye_tilt) * t;
            let aperture = (1. - t * t).max(0.).ppowf(0.706) * eye_size;
            let upper = 0.417 + 5.46 * aperture * (1. - 0.121 * t);
            let lower = -0.394 - 3.87 * aperture;
            let r = x.abs() / head.mouth();
            let lip = y - head.lip_line(x);
            let (bottom, bow) = head.lip_border(x);
            poly.material = if d > 48. && t.abs() < 1. && (lower..=upper).contains(&eyelid) {
                palette.eye
            } else if d > 48. && t.abs() < 1.02 && (upper..upper + 0.97).contains(&eyelid) {
                palette.lash
            } else if d > 60. && r < 1.01 && lip.abs() < 0.53 {
                palette.shadow
            } else if d > 60. && r < 1. && (bottom..=bow).contains(&lip) {
                palette.lip
            } else { palette.face };
            for (&id, uv) in poly.vertices.iter().zip(&mut poly.uvs) {
                let [vx, vy, depth] = head.local(part.positions[id as usize]);
                *uv = if poly.material == palette.eye {
                    head.eye_uv(vx, vy)
                } else if poly.material == palette.lip {
                    head.lip_uv(vx, vy)
                } else { face_uv(vx, vy, depth) };
            }
        }
    }

    /// Project the appended brow hairs and nostril insets onto the foremost
    /// native face triangle under each point. A vertical sweep visits only
    /// detail points whose heights overlap the triangle.
    pub(in crate::humanoid) fn conform_details(&self, head: &Head, part: &mut Part, first: usize) {
        if first >= part.positions.len() { return; }
        let mut targets: Vec<_> = (first..part.positions.len()).map(|i| {
            (i, head.local(part.positions[i]), f64::NEG_INFINITY)
        }).collect();
        targets.sort_unstable_by(|a, b| a.1[1].total_cmp(&b.1[1]).then(a.0.cmp(&b.0)));
        let low = targets[0].1[1];
        let high = targets[targets.len() - 1].1[1];
        for (i, poly) in part.polys.iter().enumerate() {
            if i % 1024 == 0 { mesh::pace(); }
            let &[a, b, c] = poly.vertices.as_slice() else { continue; };
            if a.max(b).max(c) as usize >= first { continue; }
            let [a, b, c] = [a, b, c].map(|v| head.local(part.positions[v as usize]));
            let y0 = a[1].min(b[1]).min(c[1]);
            let y1 = a[1].max(b[1]).max(c[1]);
            if y0 > high || y1 < low || a[2].max(b[2]).max(c[2]) < 0. { continue; }
            let edge = |u: V, v: V| u[0] * v[1] - u[1] * v[0];
            let u = sub(b, a);
            let v = sub(c, a);
            let det = edge(u, v);
            if det.abs() < 1e-12 { continue; }
            let begin = targets.partition_point(|p| p.1[1] < y0);
            let end = targets.partition_point(|p| p.1[1] <= y1);
            for (_, point, depth) in &mut targets[begin..end] {
                let q = sub(*point, a);
                let r = edge(q, v) / det;
                let s = edge(u, q) / det;
                if r >= 0. && s >= 0. && r + s <= 1. {
                    *depth = depth.max(a[2] + r * u[2] + s * v[2]);
                }
            }
        }
        for (i, [x, y, _], d) in targets {
            if d > 0. { part.positions[i] = head.point(x, y, d + if y > 100. { 0.88 } else { 0.647 }); }
        }
    }
}
