// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0).
//! Anatomical regions and offsets use the unposed MHR frame, in centimetres.
//! Crease relaxation runs after skinning and before the UV seams are expanded.
#![forbid(unsafe_code)]

use super::{Binding, BodySpec, PARAMETERS};
use crate::character_mesh::smooth01 as smooth;
use crate::mesh;
use crate::transform::{add, mul};
use makepad_csg_math::portable::PortableFloat;

/// Continuous body-space masks, stable across stance changes and UV seams.
#[derive(Clone, Copy, Debug, Default)]
pub struct Regions {
    pub shirt: f32, pub shorts: f32, pub torso: f32,
    pub arms: f32, pub legs: f32, pub head: f32,
    pub hands: f32, pub feet: f32, pub eyes: f32, pub mouth: f32, pub neck: f32,
    pub toes: f32, pub fingers: f32, pub knees: f32, pub ankles: f32,
    pub shoulders: f32, pub elbows: f32, pub toe_grooves: f32, pub toenails: f32,
}

impl Regions {
    /// Blend the same per-vertex warmth used on the procedural limbs into
    /// the PBR albedo. Bind-space masks keep it stable across skinning.
    pub(super) fn skin_tint(self) -> [f64; 3] {
        let underarm = 4. * self.arms * (1. - self.arms) * self.shoulders;
        let shade = (1. - 0.087 * self.neck - 0.12 * underarm - 0.206 * self.toe_grooves).clamp(0., 1.);
        let warmth = (0.104 * self.elbows + 0.093 * self.knees + 0.047 * self.ankles
            + 0.058 * self.fingers + 0.072 * self.toes - 0.055 * self.toenails).clamp(0., shade);
        [shade, shade - warmth, shade - 0.89 * warmth].map(f64::from)
    }
}

fn regions([x, y, z]: [f64; 3], skin: &Binding) -> Regions {
    let x = x.abs();
    let (mut arm, mut leg, mut head, mut hand, mut fingers, mut foot) = (0., 0., 0., 0., 0., 0.);
    for (j, w) in skin.influences(0.) {
        let w = w as f64;
        if matches!(j, 2..=33) { leg += w; }
        if matches!(j, 4..=8 | 20..=24) { foot += w; }
        if matches!(j, 39..=73 | 75..=109) { arm += w; }
        if matches!(j, 42..=64 | 78..=100) { hand += w; }
        if matches!(j, 43..=64 | 79..=100) { fingers += w; }
        if j >= 113 { head += w; }
    }
    let neck = (x / 7.65).phypot((z - 0.65) / 8.9) + (y - 146.) * 0.025;
    let sleeve = (x - 17.6) * 0.67 + (142. - y) * 0.74;
    let neckline = smooth(0.78, 1.22, neck).max(smooth(146., 141., y)) * smooth(151., 147., y);
    let cuff = smooth(18.9, 13.5, sleeve).max(smooth(0.84, 0.38, arm));
    let eye = ((x - 3.18) / 1.57).phypot((y - 162.31 - 0.048 * (x - 3.18)) / 0.59);
    let lip_y = 155.59 + 0.038 * x * x + 0.08 * (-((x - 0.66) / 0.45).powi(2)).pexp();
    let mouth = (x / 2.62).phypot((y - lip_y) / if y > lip_y { 0.65 } else { 0.77 });
    Regions {
        shirt: (smooth(100.4, 105.4, y) * neckline * cuff * smooth(37., 31., x)) as f32,
        shorts: (smooth(61.5, 66.5, y + 0.035 * (x - 10.)) * smooth(109., 104., y) * smooth(30., 25., x)) as f32,
        torso: (1. - arm - leg - head).max(0.) as f32,
        arms: arm as f32, legs: leg as f32, head: head as f32,
        hands: hand as f32, feet: foot as f32, fingers: fingers as f32,
        eyes: (smooth(1.25, 0.87, eye) * smooth(9.7, 11.4, z)) as f32,
        mouth: (smooth(1.13, 0.8, mouth) * smooth(11.4, 13.15, z)) as f32,
        neck: (smooth(139., 146., y) * smooth(155., 150., y) * smooth(9., 6., x)) as f32,
        toes: (foot * smooth(6., 9., z)) as f32,
        knees: (leg * smooth(10., 4., (y - 49.7).abs())) as f32,
        ankles: (smooth(2., 5., y) * smooth(16., 10., y)) as f32,
        shoulders: smooth(15., 8., (x - 18.).phypot(y - 142.).phypot(z + 3.2)) as f32,
        elbows: (arm * smooth(9., 4., (x - 34.8).phypot(y - 123.).phypot(z + 1.85))) as f32,
        toe_grooves: 0., toenails: 0.,
    }
}

fn forefoot([x, y, z]: [f64; 3], mask: &mut Regions) -> [f64; 3] {
    if y > 5. || z < 4.5 { return [0.; 3]; }
    // Local transverse and longitudinal coordinates for each toe ray.
    let ray = |a: f64, b: f64, slope: f64| {
        let inv = 1. / (1. + slope * slope).sqrt();
        let delta = x.abs() - a;
        ((delta - slope * (z - b)) * inv, (b - z - slope * delta) * inv, inv)
    };
    let (mut dx, mut dy, mut dz) = (0., 0., 0.);
    for [a, b, slope, depth, width, length] in [
        [18.86, 12.79, 0.089, 1.03, 0.445, 4.3],
        [20.48, 12.28, 0.178, 0.961, 0.412, 4.],
        [21.94, 11.39, 0.274, 0.907, 0.41, 3.7],
        [23.34, 9.96, 0.375, 0.791, 0.397, 3.35],
    ] {
        let (across, along, inv) = ray(a, b, slope);
        let slip = (-(across / width).powi(2)).pexp() * smooth(length, 0., along);
        dx -= slip * depth * slope * inv;
        dy += 0.65 * (1.18 - 0.075 * (x.abs() - 19.) - y) * slip;
        dz -= slip * depth * inv;
        mask.toe_grooves = mask.toe_grooves.max(slip as f32);
    }
    for [a, b, slope, width, height] in [
        [17.68, 12.86, 0.025, 1.18, 1.4],
        [19.73, 12.62, 0.132, 0.766, 1.27],
        [21.18, 11.94, 0.224, 0.747, 1.22],
        [22.68, 10.69, 0.32, 0.725, 1.1],
        [23.98, 9.04, 0.442, 0.69, 1.],
    ] {
        let (across, along, _) = ray(a, b, slope);
        let pad = (-1.8 * (across / width).powi(2)).pexp() * smooth(2.9, 1., along);
        dz += 0.138 * pad;
        dy += 0.122 * pad * smooth(0.8, 1.65, y);
        let nail = (across / (0.66 * width)).phypot((along - 0.82) / (0.48 * height));
        mask.toenails = mask.toenails.max((smooth(0.85, 1.38, y) * smooth(1.1, 0.58, nail)) as f32);
    }
    [dx * x.signum(), dy, dz]
}

struct Crease {
    vertex: usize,
    neighbours: Vec<u32>,
    strength: f32,
    channel: usize,
}

pub(super) struct Anatomy {
    pub(super) regions: Vec<Regions>,
    offsets: Vec<(usize, [f64; 3])>,
    creases: Vec<Crease>,
}

impl Anatomy {
    pub(super) fn new(base: &[[f32; 3]], bindings: &[Binding], triangles: &[[u32; 3]]) -> Self {
        let mut masks = Vec::with_capacity(base.len());
        let mut offsets = Vec::new();
        let mut creases = Vec::new();
        let mut active = vec![usize::MAX; base.len()];
        let bell = |v: f64, r: f64| smooth(1., 0.38, v.abs() / r);
        for (i, (&p, skin)) in base.iter().zip(bindings).enumerate() {
            if i % 1024 == 0 { mesh::pace(); }
            let point = p.map(f64::from);
            let mut mask = regions(point, skin);
            let mut delta = forefoot(point, &mut mask);
            masks.push(mask);
            let [x, y, z] = point;
            let left = x > 0.;
            let x = x.abs();
            let lip = bell(x, 3.8) * bell(y - 155.68, 0.52) * smooth(10.8, 12.5, z);
            if lip > 0. {
                let jaw = skin.joints.iter().zip(&skin.weights)
                    .filter(|&(&j, _)| j == 114).map(|(_, &w)| w as f64).sum::<f64>();
                let e = ((0.5 - jaw) * 48.).pexp();
                delta[1] += (e - 1.) / (e + 1.) * 0.086 * lip;
            }
            if lip > 0. || delta.iter().map(|x| x.abs()).sum::<f64>() > 1e-6 {
                offsets.push((i, delta));
            }
            let shoulder = bell(x - 19.7, 7.4) * bell(y - 130.4, 9.5) * bell(z + 3., 12.4);
            let collar = bell(x - 7.85, 5.8) * bell(y - 148.8, 5.4) * bell(z + 0.75, 9.2);
            let hip = bell(x, 5.) * bell(y - 81., 8.5) * bell(z - 1.4, 13.6);
            let knee = bell(x - 13.8, 7.6) * bell(y - 51.2, 8.4) * bell(z + 10.25, 5.4);
            let groin = bell(x - 10., 9.4) * bell(y - 88.4, 9.3) * bell(z - 12.4, 6.1);
            let corner = bell(x - 2.3, 0.89) * bell(y - 155.6, 0.43) * smooth(10.8, 12.5, z);
            let strength = (0.75 * shoulder).max(0.48 * hip).max(0.36 * corner)
                .max(0.57 * knee).max(0.42 * groin).max(0.61 * collar);
            if strength < 0.001 { continue; }
            let channel = if collar > 0. {
                if left { 45 } else { 35 }
            } else if groin > 0. && hip < 0.001 {
                if left { 61 } else { 52 }
            } else if knee > 0. {
                if left { 62 } else { 53 }
            } else { 0 };
            active[i] = creases.len();
            creases.push(Crease { vertex: i, neighbours: Vec::new(), strength: strength as f32, channel });
        }
        // Each directed half-edge contributes one neighbour in the welded fan.
        for t in triangles {
            for j in 0..3 {
                let index = active[t[j] as usize];
                if index != usize::MAX { creases[index].neighbours.push(t[(j + 1) % 3]); }
            }
        }
        creases.retain(|c| !c.neighbours.is_empty());
        Self { regions: masks, offsets, creases }
    }

    pub(super) fn fair(&self, points: &mut [[f32; 3]], params: &[f32; PARAMETERS]) {
        let mut active = Vec::with_capacity(self.creases.len());
        for crease in &self.creases {
            let value = params[crease.channel] as f64;
            let flex = match crease.channel {
                53 | 62 => smooth(0.45, 1.1, value),
                35 | 45 => smooth(0.85, 1.65, value),
                52 | 61 => smooth(0.3, 0.91, -value),
                _ => 1.,
            };
            let blend = (crease.strength as f64 * flex) as f32;
            if blend > 0. { active.push((crease, blend as f64, [0.; 3])); }
        }
        if active.is_empty() { return; }
        // Jacobi updates read only the previous pass. Opposing sides of a
        // crease must stay independent of vertex numbering.
        for _ in 0..18 {
            mesh::pace();
            for (crease, blend, next) in &mut active {
                let mut sum = [0.; 3];
                for &v in &crease.neighbours { sum = add(sum, points[v as usize].map(f64::from)); }
                let local = mul(points[crease.vertex].map(f64::from), 1. - *blend);
                *next = add(local, mul(sum, *blend / crease.neighbours.len() as f64)).map(|v| v as f32);
            }
            for &(crease, _, next) in &active { points[crease.vertex] = next; }
        }
    }

    pub(super) fn sculpt(&self, base: &[[f32; 3]], u: &BodySpec, shape: &mut [f32]) {
        let calf_fit = smooth(0.05, 0.68, -u.thigh_length) * smooth(0.05, 0.79, u.leg_length);
        for (i, (p, &reference)) in shape.chunks_exact_mut(3).zip(base).enumerate() {
            if i % 1024 == 0 { mesh::pace(); }
            let [x, y, z] = reference.map(f64::from);
            let sign = if x < 0. { -1. } else { 1. };
            let x = x.abs();
            let px = p[0] as f64 * sign;
            let py = p[1] as f64;
            let pz = p[2] as f64;
            let region = self.regions[i];
            let arm = region.arms as f64;
            let leg = region.legs as f64;
            let torso = 1. - arm;
            let (mut dx, mut dy, mut dz) = (0., 0., 0.);
            let bell = |v: f64, center: f64, radius: f64| smooth(radius, 0., (v - center).abs());
            if y > 68. && y < 149. && torso > 0.001 {
                let waist = bell(y, 112., 18.5);
                let rib = bell(y, 129., 17.);
                let pelvis = bell(y, 90., 20.);
                let bust = bell(y, 128.7, 10.4) * bell(x, 8.2, 9.4) * smooth(6.4, 12.2, z);
                let hip = pelvis * smooth(5., 16.5, x);
                let back = bell(y, 91., 16.) * smooth(-2., -10., z);
                let cross = smooth(74., 94., y) * smooth(149., 135., y);
                let chest = 0.166 * u.chest + 0.067 * u.muscle;
                let underarm = bell(x, 19.6, 7.8) * bell(y, 130.4, 9.2) * bell(z, -2.2, 13.4);
                let inset = 0.48 * smooth(-0.17, -0.73, u.shoulders) * underarm * chest.max(0.);
                dx += torso * (px * (u.waist * 0.235 * waist + (chest - inset) * rib) + hip * 2.89 * u.hips);
                dz += torso * ((pz - 1.5) * (0.18 * u.waist * waist + 0.102 * u.chest * rib
                    + 0.187 * u.depth * cross) + 4.28 * bust * (u.bust - 0.22 * u.frame)
                    - 3.65 * back * u.seat + 0.84 * u.muscle * rib * smooth(6., 12., z));
                dy += torso * bust * (0.48 * u.bust + 0.44 * u.muscle);
                // Additional lower-rib and pelvic volume controls.
                let lower_rib = bell(y, 120., 14.) * u.ribcage;
                let brim = bell(y, 97., 13.) * u.pelvis;
                dx += torso * px * (0.095 * lower_rib + 0.092 * brim);
                dz += torso * (pz - 1.5) * (0.088 * lower_rib + 0.072 * brim);
            }
            if y < 94. && leg > 0.001 {
                let thigh = bell(y, 69., 23.);
                let knee = bell(y, 49., 12.);
                let calf = bell(y, 32.8, 17.7);
                let ankle = bell(y, 11., 13.);
                let width = (0.24 * u.thighs + 0.111 * u.muscle) * thigh + 0.158 * u.knees * knee
                    + (0.264 * u.calves + 0.119 * u.muscle) * calf + 0.161 * u.ankles * ankle * smooth(3., 8., y);
                dx += leg * (px - cubic(&AXIS_X, y)) * (width + 0.01 * calf_fit * cubic(&CALF_PROFILE, y));
                dz += leg * (pz - cubic(&AXIS_Z, y)) * width;
                if y < 14. {
                    let center = 18.8 + 0.069 * (z + 5.);
                    dx += leg * (px - center) * (0.166 * u.foot_width - 0.031 * u.arch) * smooth(12., 4., y);
                    dy += leg * 1.18 * u.arch * bell(z, 1., 7.75) * smooth(22., 15., x) * smooth(8., 1., y);
                    dx += (px - center) * 0.14 * u.forefoot * region.feet as f64 * smooth(0., 8., z);
                }
            }
            if arm > 0.001 && x > 10. {
                let upper = (px - 17.6) * 0.67 - (py - 141.94) * 0.741 + (pz + 3.22) * 0.054;
                let lower = (px - 34.8) * 0.712 - (py - 122.92) * 0.43 + (pz + 1.85) * 0.558;
                let biceps = arm * (bell(upper, 13.9, 15.2) * (0.261 * u.upper_arms + 0.17 * u.muscle)
                    + (0.077 * u.muscle + 0.039 * u.shoulders) * bell(x, 20., 9.));
                let forearm = arm * (bell(lower, 10., 14.) * (0.209 * u.forearms + 0.119 * u.muscle)
                    + 0.156 * u.wrists * bell(x, 53., 6.));
                dx += biceps * (px - 17.6 - 0.67 * upper) + forearm * (px - 34.8 - 0.712 * lower);
                dy += biceps * (py - 141.94 + 0.741 * upper) + forearm * (py - 122.92 + 0.43 * lower);
                dz += biceps * (pz + 3.22 - 0.054 * upper) + forearm * (pz + 1.85 - 0.558 * lower);
            }
            let cap = region.shoulders as f64 * u.deltoids * 0.14;
            dx += cap * (px - 17.6);
            dy += cap * (py - 141.94);
            dz += cap * (pz + 3.22);
            if y > 138. && x < 12. {
                let neck = region.neck as f64 * (0.186 * u.neck_width + 0.051 * u.muscle);
                dx += px * neck;
                dz += (pz - 0.68) * neck;
            }
            dy += region.head as f64 * (py - 161.5) * 0.1 * u.head_length;
            p[0] = (sign * (px + dx)) as f32;
            p[1] = (py + dy) as f32;
            p[2] = (pz + dz) as f32;
        }
        for &(i, delta) in &self.offsets {
            for d in 0..3 { shape[i * 3 + d] = (shape[i * 3 + d] as f64 + delta[d]) as f32; }
        }
    }
}

// Leg centre line and calf radius change sampled at 3 cm intervals from y=2.
const AXIS_X: [f64; 32] = [
    18., 18., 18., 17.9, 17.7, 17.5, 17.3, 17.1, 16.7, 16.4, 16.2, 16., 15.8, 15.5, 14.9, 14.1,
    13.2, 12.6, 12.2, 11.9, 11.7, 11.5, 11.2, 11., 10.8, 10.6, 10.3, 10.4, 10.5, 10.5, 10.4, 10.1,
];
const AXIS_Z: [f64; 32] = [
    -5.2, -5.2, -5.2, -6.1, -6.5, -6.8, -6.8, -6.8, -6.9, -6.9, -6.9, -6.9, -6.7, -6.5, -6.1, -5.1,
    -4., -3.2, -2.4, -1.7, -1.1, -0.8, -0.1, 0.3, 0.8, 1.3, 1.6, 1.3, 0.7, 0.4, 0.4, 0.6,
];
const CALF_PROFILE: [f64; 32] = [
    0., 0., 4.8, 8.4, 9.2, 0.1, -6.2, -7.6, -6.2, -4.1, -1.4, 1., 2.5, 4.5, 6.5, 5.1,
    -1.1, -7.2, -6.1, -2.6, 0.9, 3.1, 4.4, 2.5, 0.1, 0., 0., 0., 0., 0., 0., 0.,
];

fn cubic(samples: &[f64; 32], y: f64) -> f64 {
    let row = ((y - 2.) / 3.).clamp(1., samples.len() as f64 - 2.001);
    let k = row as usize;
    let t = row - k as f64;
    let [a, b, c, d] = [samples[k - 1], samples[k], samples[k + 1], samples[k + 2]];
    b + 0.5 * t * (c - a + t * (2. * a - 5. * b + 4. * c - d + t * (3. * (b - c) + d - a)))
}
