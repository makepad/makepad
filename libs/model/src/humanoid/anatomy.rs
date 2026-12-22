// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0)
//! An original anatomical cage in metres. Loops run counterclockwise as
//! seen from the growing tip. Branches reuse the edges of a cut in the
//! parent patch, including the saddle between two legs or adjacent digits.
#![forbid(unsafe_code)]

use super::face::{Ears, Head};
use super::params::{BodySpec, HumanoidLod, HumanoidSpec};
use super::skin::Palette;
use crate::character::{j, CHARACTER_JOINTS};
use crate::character_mesh::{mix, norm, smooth01, w1, wmix, Part, W};
use crate::transform::{add, cross, length, lerp, mul, sub, Vector3 as V};
use crate::{Joint, Skeleton};
use makepad_csg_math::portable::PortableFloat;
use std::f64::consts::{PI, TAU};

mod digits;

pub(super) fn bell(x: f64, center: f64, radius: f64) -> f64 {
    smooth01(radius, 0., (x - center).abs())
}

pub(super) fn hand_frame(elbow: V, wrist: V, sign: f64) -> [V; 3] {
    let dir = norm(sub(wrist, elbow));
    let normal = norm(mul(cross(dir, [0., 0., -1.]), -sign));
    [dir, normal, mul(cross(dir, normal), sign)]
}

/// All skeleton dimensions, surface anchors, sockets and motion derive
/// from the same world-space landmarks. Positive X is the wearer's right.
pub(super) struct Form {
    pub body: BodySpec,
    pub u: f64,
    pub head: Head,
    pub joints: Vec<V>,
    pub hand_len: f64,
    pub palm_width: f64,
    mitten: bool,
    pub shoulder: f64,
    pub hip: f64,
    pub waist: f64,
    pub foot_length: f64,
    pub foot_width: f64,
    pub hip_width: f64,
    pub chest_width: f64,
    pub neck_width: f64,
}

pub(super) const SIDES: [(f64, &str); 2] = [(-1., "l"), (1., "r")];

impl Form {
    pub fn new(spec: &HumanoidSpec) -> Self { Self::fit(spec, None) }

    pub fn fit(spec: &HumanoidSpec, character: Option<&crate::character::CharacterSpec>) -> Self {
        let b = spec.body.normalized();
        // The character interface specifies metres and a literal head count,
        // including stylised proportions outside the adult slider range.
        let (h, hh, u) = if let Some(sp) = character {
            let hh = sp.height / sp.heads;
            (sp.height, hh, (sp.height - hh) / (1.73 - 0.229))
        } else {
            let u = b.height / 173.;
            let hh = 0.229 * (0.56 + 0.44 * u) * (1. + 0.105 * b.head_size + 0.058 * b.head_length);
            (b.height * 0.01, hh, u)
        };
        let mut head = Head::new(spec, hh, h);
        if let Some(sp) = character {
            head.has_nose = sp.nose != "none";
            head.lid_drop = 3.7 * (sp.lid - 0.35);
            head.brow_slope = 0.42 * sp.brow_angle;
            head.ears = if crate::character::gear::head_cover(sp).ears || sp.ears == "none" { Ears::Hidden }
                else if matches!(sp.ears.as_str(), "pointy" | "pointed" | "elf") { Ears::Pointed }
                else { Ears::Round };
        }
        let shoulder = h - hh - (0.090 + 0.031 * b.neck_length - 0.009 * b.muscle) * u;
        let ankle = 0.076 * u;
        // Redistribute the available stature instead of stretching the body
        // a second time after fitting the arms, head and feet.
        let leg = 0.839 * (1. + 0.136 * b.leg_length) * character.map_or(1., |sp| sp.legs);
        let trunk = 0.496 * (1. + 0.144 * b.torso_length);
        let hip = ankle + (shoulder - ankle) * leg / (leg + trunk);
        let knee = ankle + (hip - ankle) * (0.488 - 0.054 * b.thigh_length);
        let waist = mix(hip, shoulder, 0.38 + 0.032 * b.pelvis);
        let chest = mix(hip, shoulder, 0.754);
        let girth = 1. + 0.082 * b.frame + 0.17 * b.fullness + 0.055 * b.muscle;
        let hip_width = 0.174 * u * (girth + 0.146 * b.hips + 0.065 * b.pelvis - 0.035 * b.frame);
        let chest_width = 0.150 * u * (girth + 0.142 * b.chest + 0.073 * b.ribcage + 0.055 * b.muscle);
        let neck_width = 0.049 * u * (1. + 0.097 * b.frame + 0.121 * b.fullness + 0.085 * b.muscle + 0.186 * b.neck_width);
        let socket = (0.180 * u * (1. + 0.12 * b.frame + 0.156 * b.shoulders + 0.06 * b.muscle + 0.048 * b.fullness))
            .max(0.91 * chest_width + 0.018 * u);
        let arms = u * character.map_or(1., |sp| sp.arms) * (1. + 0.137 * b.arm_length + 0.016 * b.frame);
        let hands = character.map_or(1., |sp| sp.hands);
        let feet = character.map_or(1., |sp| sp.feet);
        let hand_len = 0.185 * u * hands * (1. + 0.14 * b.hand_size + 0.048 * b.frame);
        let palm_width = 0.081 * u * hands * (1. + 0.126 * b.hand_size + 0.082 * b.frame + 0.044 * b.fullness);
        let foot_length = 0.252 * u * feet * (1. + 0.158 * b.foot_length + 0.042 * b.frame);
        let foot_width = 0.098 * u * feet * (1. + 0.166 * b.foot_width + 0.047 * b.frame + 0.063 * b.fullness);
        let mut joints = vec![[0.; 3]; CHARACTER_JOINTS.len()];
        joints[0] = [0., hip + 0.043 * u, 0.002 * u];
        joints[1] = [0., waist, 0.009 * u];
        joints[2] = [0., chest, 0.012 * u];
        joints[3] = [0., shoulder + (0.044 * u).min((head.chin - shoulder) * 0.55), 0.013 * u];
        head.place_joints(&mut joints);
        for (s, side) in SIDES {
            let set = |joints: &mut Vec<V>, name: &str, p: V| joints[j(&format!("{name}_{side}")) as usize] = p;
            set(&mut joints, "shoulder", [s * 0.026 * u, shoulder + 0.025 * u, -0.02 * u]);
            let p = [s * socket, shoulder, 0.004 * u];
            let angle = (46. + 4. * b.fullness + 2. * b.muscle + 2. * b.upper_arms).to_radians();
            let d = [s * angle.psin(), -angle.pcos(), 0.];
            let elbow = add(p, mul(d, 0.303 * arms));
            let wrist = add(elbow, mul(norm(add(d, [0., 0., -0.20])), 0.257 * arms));
            set(&mut joints, "upper_arm", p);
            set(&mut joints, "lower_arm", elbow);
            set(&mut joints, "hand", wrist);
            let extra = (0.009 * b.thighs + 0.012 * b.fullness + 0.005 * b.muscle).max(0.) * u;
            let hip_x = (0.515 * hip_width).max(0.073 * u) + extra;
            let knee_x = hip_x * 0.67 + 0.03 * u;
            let ankle_x = knee_x + 0.012 * u;
            set(&mut joints, "upper_leg", [s * hip_x, hip, 0.004 * u]);
            set(&mut joints, "lower_leg", [s * knee_x, knee, -0.023 * u]);
            set(&mut joints, "foot", [s * ankle_x, ankle, 0.013 * u]);
            set(&mut joints, "toe", [s * (ankle_x + 0.009 * u), 0.027 * u, 0.013 * u - 0.54 * foot_length]);
        }
        let mitten = character.is_some_and(|sp| sp.hand_style == "mitten");
        let mut form = Self { body: b, u, head, joints, hand_len, palm_width, mitten, shoulder, hip, waist,
            foot_length, foot_width, hip_width, chest_width, neck_width };
        digits::place_joints(&mut form);
        if character.is_some() { form.joints.truncate(CHARACTER_JOINTS.len()); }
        form
    }

    pub fn skeleton(&self) -> Skeleton {
        let mut joints = Vec::new();
        for (i, (name, parent)) in CHARACTER_JOINTS.iter().enumerate() {
            let translation = parent.map_or(self.joints[i], |p| sub(self.joints[i], self.joints[p]));
            joints.push(Joint { name: name.to_string(), parent: parent.map(|p| p as u32), translation });
        }
        if self.joints.len() > joints.len() { digits::append_joints(&mut joints, &self.joints); }
        Skeleton { joints }
    }

    pub fn waist_width(&self) -> f64 {
        let b = self.body;
        0.132 * self.u * (1. + 0.23 * b.waist + 0.25 * b.fullness + 0.10 * b.frame + 0.03 * b.muscle)
    }
    pub fn depth(&self) -> f64 {
        let b = self.body;
        1. + 0.187 * b.depth + 0.211 * b.fullness + 0.057 * b.frame
    }
    pub fn at(&self, name: &str) -> V { self.joints[j(name) as usize] }
    fn side(&self, name: &str, side: &str) -> V { self.at(&format!("{name}_{side}")) }
}

pub(super) fn tint(part: &mut Part, p: V, weights: W, color: [f64; 3]) -> u32 {
    let id = part.vertex(p, weights);
    part.colors[id as usize] = [color[0], color[1], color[2], 1.];
    id
}

/// Join two closed cross sections. A change in circumference resolution
/// inserts fans between adjacent columns without duplicating seam vertices.
pub(super) fn join(part: &mut Part, a: &[u32], b: &[u32], mat: u32, va: f64, vb: f64) {
    join_cells(part, a, b, mat, va, vb, |_| Cell::Face);
}

enum Cell { Face, Mirror, Open }

fn join_cells(part: &mut Part, a: &[u32], b: &[u32], mat: u32, va: f64, vb: f64, cell: impl Fn(usize) -> Cell) {
    let (n, m) = (a.len(), b.len());
    let (mut i, mut k) = (0, 0);
    while i < n || k < m {
        let (aa, bb) = ((i + 1) * m, (k + 1) * n);
        let old_i = i;
        let mut v = vec![a[i % n]];
        let mut uv = vec![[i as f64 / n as f64, va]];
        if aa <= bb {
            i += 1;
            v.push(a[i % n]);
            uv.push([i as f64 / n as f64, va]);
        }
        if aa >= bb {
            v.push(b[(k + 1) % m]);
            uv.push([(k + 1) as f64 / m as f64, vb]);
        }
        v.push(b[k % m]);
        uv.push([k as f64 / m as f64, vb]);
        if aa >= bb { k += 1; }
        match cell(old_i) {
            Cell::Open => continue,
            Cell::Mirror => { v.rotate_left(1); uv.rotate_left(1); }
            Cell::Face => {}
        }
        part.poly(v, uv, mat);
    }
}

pub(super) fn tip(part: &mut Part, last: &[u32], point: u32, mat: u32, v: f64) {
    for i in 0..last.len() {
        let u = i as f64 / last.len() as f64;
        let d = 1. / last.len() as f64;
        part.poly(vec![last[i], last[(i + 1) % last.len()], point], vec![[u, v], [u + d, v], [u + 0.5 * d, v + d]], mat);
    }
}

/// Boundary of a rectangular opening in a periodic grid. Walk in the
/// winding of the omitted faces, beginning at the middle of the low edge.
fn branch(rows: &[Vec<u32>], middle: usize, half: usize) -> Vec<u32> {
    let n = rows[0].len();
    let mut ring = Vec::new();
    let hi = rows.len() - 1;
    let (lo_x, hi_x) = (middle + n - half, middle + n + half);
    for x in middle..middle + half { ring.push(rows[0][x % n]); }
    for row in &rows[..hi] { ring.push(row[hi_x % n]); }
    for x in (lo_x + 1..=hi_x).rev() { ring.push(rows[hi][x % n]); }
    for row in rows[1..].iter().rev() { ring.push(row[lo_x % n]); }
    for x in lo_x..middle + n { ring.push(rows[0][x % n]); }
    ring
}

fn torso_point(f: &Form, y: f64, w: f64, front: f64, back: f64, center: f64, t: f64) -> (V, W, [f64; 3]) {
    let b = f.body;
    let (sn, cs) = t.psin_cos();
    let s = -sn.signum();
    let x = -sn * w;
    let a = x.abs() / f.u;
    let mut z = (center - cs * if cs > 0. { front } else { back }) * f.u;
    let level = (y - f.hip) / (f.shoulder - f.hip);
    let mut dy = 0.;
    let m = b.muscle;
    let pec = bell(level, 0.745, 0.205) * bell(a, 0.083, 0.088);
    let glute = bell(level, 0.012, 0.224) * bell(a, 0.071, 0.098);
    // The clavicle rolls out of the sternum, above the pectoral fan.
    // Its medial end is lower and further forward than the acromion.
    let clavicle = 0.963 + 0.073 * smooth01(0., 0.143, a);
    let middle = bell(a, 0., 0.019);
    let mut ao = 0.;
    if cs > 0. {
        let bust = (0.014 + 0.034 * b.bust - 0.006 * b.frame + 0.007 * m).max(0.001);
        let abs = bell(a, 0.042, 0.061) * bell(level, 0.43, 0.37) * (0.7 + 0.3 * (level * 45.).pcos());
        let navel = bell(level, 0.295, 0.036) * bell(a, 0., 0.012);
        let underarm = bell(level, 0.78, 0.13) * bell(a, 0.133, 0.05);
        let collar = bell(level, clavicle, 0.043) * bell(a, 0.072, 0.091);
        let fossa = bell(level, clavicle + 0.066, 0.055) * bell(a, 0.048, 0.079);
        let sternum = bell(level, 0.983, 0.061) * bell(a, 0., 0.021);
        z -= f.u * cs * (bust * pec + 0.0052 * collar - 0.003 * fossa - 0.0038 * sternum
            - 0.004 * navel - 0.005 * underarm
            - 0.004 * middle * bell(level, 0.79, 0.24) + (0.002 + 0.006 * m.max(0.)) * abs);
        // The suprasternal notch is lower than the nape of the neck.
        // Drop the front of the upper chest into the clavicular fossa.
        dy = 0.005 * b.bust * pec - 0.386 * smooth01(0.03, 1., cs) * (y - f.shoulder).max(0.) / f.u
            - 0.013 * bell(a, 0., 0.071) * bell(level, 1.01, 0.131);
        ao += 0.14 * navel + 0.03 * underarm + 0.041 * fossa + 0.08 * sternum;
    } else {
        z -= f.u * cs * ((0.016 + 0.03 * b.seat) * glute - 0.011 * middle * bell(level, 0., 0.18)
            + 0.006 * bell(a, 0.085, 0.063) * bell(level, 0.832, 0.208)
            - 0.006 * middle * bell(level, 0.6, 0.65));
        ao += 0.08 * middle;
    }
    let mut w = wmix(&w1(0), &w1(1), smooth01(0.12, 0.49, level));
    w = wmix(&w, &w1(2), smooth01(0.44, 0.78, level));
    w = wmix(&w, &w1(3), smooth01(1.038, 1.2, level));
    let shoulder = smooth01(0.78, 1.01, level) * smooth01(0.06, 0.158, a);
    w = wmix(&w, &w1(if s > 0. { 9 } else { 5 }), shoulder);
    let leg = smooth01(0.15, -0.14, level) * smooth01(0.005, 0.087, a);
    w = wmix(&w, &w1(if s > 0. { 17 } else { 13 }), 0.61 * leg);
    ([x, y + dy * f.u, z], w, [1. - ao; 3])
}

pub(super) fn build(f: &Form, spec: &HumanoidSpec, palette: &Palette) -> Part {
    let mut part = Part::new("humanoid");
    let mat = palette.skin;
    let b = f.body;
    let u = f.u;
    let n = match spec.lod { HumanoidLod::Game => 24, HumanoidLod::Medium => 40, HumanoidLod::High => 48, HumanoidLod::Studio => 56 };
    let half = n / 8 - 1;
    let (hip, shoulder) = (f.hip, f.shoulder);
    let y = |t| mix(hip, shoulder, t);
    let waist = f.waist_width();
    let depth = f.depth();
    let d_waist = depth + 0.18 * b.waist;
    let d_rib = depth + 0.102 * b.chest + 0.06 * b.ribcage + 0.058 * b.muscle;
    let hw = f.hip_width;
    let cw = f.chest_width;
    let nw = f.neck_width;
    let arm = f.joints[6][0].abs();
    // Keep the trapezius below the mandible, even for short necks on
    // long torsos. Compress the intermediate sections in the same ratio.
    let rise = (y(1.125) - shoulder).min(f.head.chin - shoulder - 0.017 * u);
    let trap = |level: f64| shoulder + level * rise;
    let depth_front = |v: f64| v * depth + 0.01 * b.fullness;
    let depth_back = |v: f64| v * depth + 0.011 * b.seat;
    // Width, anterior and posterior radii follow the iliac crest, floating
    // ribs and neck independently. Armholes span four of these intervals.
    let sections = [
        (y(-0.066), hw * 0.982, depth_front(0.089), depth_back(0.097), 0.004),
        (y(-0.012), hw, depth_front(0.093), depth_back(0.102), 0.003),
        (y(0.046), hw * 0.998, depth_front(0.096), depth_back(0.106), 0.003),
        (y(0.11), hw * 0.963, depth_front(0.099), depth_back(0.103), 0.002),
        (y(0.176), hw * 0.935, depth_front(0.101), 0.097 * depth, 0.),
        (y(0.24), mix(hw, waist, 0.54), mix(depth_front(0.1), 0.097 * d_waist, 0.55), 0.088 * depth, -0.002),
        (y(0.296), mix(hw, waist, 0.82), 0.097 * d_waist, 0.083 * d_waist, -0.002),
        (f.waist, waist, 0.091 * d_waist, 0.079 * d_waist, 0.),
        (y(0.46), mix(waist, cw, 0.13), mix(0.091 * d_waist, 0.1 * d_rib, 0.3), mix(0.081 * d_waist, 0.09 * d_rib, 0.4), 0.003),
        (y(0.536), mix(waist, cw, 0.47), 0.099 * d_rib, 0.087 * d_rib, 0.006),
        (y(0.617), mix(waist, cw, 0.74), 0.102 * d_rib, 0.095 * d_rib, 0.007),
        (y(0.678), cw * 0.955, 0.103 * d_rib, 0.1 * d_rib, 0.008),
        (y(0.73), cw * 0.99, 0.11 * d_rib, 0.103 * d_rib, 0.009),
        (y(0.784), cw, 0.111 * d_rib, 0.104 * d_rib, 0.009),
        (y(0.84), cw * 0.988, 0.107 * d_rib, 0.103 * d_rib, 0.01),
        (y(0.906), cw * 0.983, 0.101 * d_rib, 0.102 * d_rib, 0.011),
        (y(0.973), arm * 0.958, 0.089 * d_rib, 0.092 * d_rib, 0.012),
        (trap(0.168), arm * 0.927, 0.078 * d_rib, 0.079 * d_rib, 0.011),
        (trap(0.413), arm * 0.768, 0.068 * d_rib, 0.067 * d_rib, 0.011),
        (trap(0.694), mix(nw, arm, 0.37), 0.063 * d_rib, 0.065 * d_rib, 0.01),
        (trap(1.), nw * 1.14, 1.12 * nw / u, 1.12 * nw / u, 0.009),
    ];
    let mut rows: Vec<Vec<u32>> = Vec::new();
    let (start, end) = (14, 18);
    for (i, &(y, width, front, back, center)) in sections.iter().enumerate() {
        let mut row = Vec::new();
        for k in 0..n {
            let t = TAU * k as f64 / n as f64;
            let (mut p, w, c) = torso_point(f, y, width, front, back, center, t);
            if i == 0 { p[1] -= u * 0.032 * t.pcos().powi(4); }
            row.push(tint(&mut part, p, w, c));
        }
        if i > 0 {
            join_cells(&mut part, &rows[i - 1], &row, mat, (sections[i - 1].0 - hip) * 2., (y - hip) * 2.,
                |k| if i > start && i <= end && [n / 4, n * 3 / 4].iter().any(|&a| (a - half..a + half).contains(&k)) {
                    Cell::Open
                } else { Cell::Face });
        }
        rows.push(row);
    }
    for (s, side) in SIDES {
        let ring = branch(&rows[start..=end], if s < 0. { n / 4 } else { n * 3 / 4 }, half);
        build_arm(f, s, side, ring, &mut part, palette);
    }
    pelvis(f, &rows[0], &mut part, palette);
    f.head.build(&mut part, &rows[sections.len() - 1], spec, palette, nw);
    // Diffusion along the cage yields multi-bone weights at the branch
    // saddles without mixing points across a gap between adjacent limbs.
    relax_weights(&mut part, f);
    part
}

fn build_arm(f: &Form, s: f64, side: &str, mut ring: Vec<u32>, part: &mut Part, palette: &Palette) {
    let root = ring.len();
    let b = f.body;
    let (a, e, w) = (f.side("upper_arm", side), f.side("lower_arm", side), f.side("hand", side));
    let (upper, lower) = (j(&format!("upper_arm_{side}")), j(&format!("lower_arm_{side}")));
    let d1 = norm(sub(e, a));
    let d2 = norm(sub(w, e));
    let frame = hand_frame(e, w, s);
    let common = 1. + 0.076 * b.frame + 0.185 * b.fullness;
    let deltoid = 0.973 * common + 0.079 * b.muscle + 0.153 * b.deltoids + 0.049 * b.shoulders;
    let biceps = common + 0.196 * b.upper_arms + 0.133 * b.muscle;
    let forearm = common + 0.193 * b.forearms + 0.108 * b.muscle;
    let wrist = 1. + 0.155 * b.wrists + 0.064 * b.frame + 0.075 * b.fullness;
    let profile = [
        (0.075, 0.052 * deltoid, 0.061 * deltoid),
        (0.12, 0.056 * deltoid, 0.065 * deltoid),
        (0.172, 0.058 * deltoid, 0.066 * deltoid),
        (0.222, 0.057 * mix(deltoid, biceps, 0.17), 0.064 * mix(deltoid, biceps, 0.17)),
        (0.28, 0.054 * mix(deltoid, biceps, 0.42), 0.06 * mix(deltoid, biceps, 0.42)),
        (0.38, 0.05 * mix(deltoid, biceps, 0.72), 0.056 * biceps),
        (0.51, 0.047 * biceps, 0.054 * biceps), (0.64, 0.045 * biceps, 0.052 * biceps),
        (0.76, 0.042 * biceps, 0.048 * biceps), (0.87, 0.038 * mix(biceps, common, 0.59), 0.043 * mix(biceps, common, 0.5)),
        (0.93, 0.037 * common, 0.039 * common), (0.965, 0.0372 * common, 0.0372 * common),
        (1., 0.0375 * common, 0.0368 * common), (1.035, 0.0369 * common, 0.0374 * common),
        (1.079, 0.0366 * common, 0.039 * common), (1.16, 0.038 * forearm, 0.042 * forearm),
        (1.27, 0.039 * forearm, 0.044 * forearm), (1.4, 0.037 * forearm, 0.043 * forearm),
        (1.55, 0.032 * forearm, 0.04 * forearm), (1.703, 0.026 * mix(forearm, wrist, 0.4), 0.035 * mix(forearm, wrist, 0.4)),
        (1.831, 0.022 * wrist, 0.031 * wrist), (1.932, 0.020 * wrist, 0.03 * wrist),
        (2., 0.0195 * wrist, 0.03 * wrist),
    ];
    let mut prev = 0.;
    for (r, &(t, rx, rz)) in profile.iter().enumerate() {
        // Keep the full branch resolution around the deltoid. The shaft
        // needs fewer meridians, but all the axial rings around the elbow.
        let n = if root == 16 && r >= 4 { 12 } else { root };
        let c = if t < 1. { lerp(a, e, t) } else { lerp(e, w, t - 1.) };
        let axis = norm(lerp(d1, d2, smooth01(0.86, 1.12, t)));
        let x = norm(mul(cross(axis, [0., 0., -1.]), -s));
        let z = cross(axis, x);
        let mut row = Vec::new();
        for k in 0..n {
            let (sn, cs) = (TAU * k as f64 / n as f64).psin_cos();
            let front = sn * s;
            let peak = bell(t, 0.581, 0.25) * (0.005 + 0.006 * b.muscle);
            let triceps = bell(t, 0.501, 0.331) * (0.004 + 0.003 * b.muscle);
            let ridge = bell(t, 1.268 - 0.064 * front, 0.309) * bell(cs, -0.622, 0.491);
            let insertion = bell(t, 0.389 + 0.067 * cs, 0.106) * bell(front, 0.64, 0.42);
            let elbow = bell(t, 1., 0.112);
            let carpal = bell(t, 1.95, 0.075) * bell(front, -0.85, 0.4);
            let axilla = bell(t, 0.329, 0.36) * cs.max(0.);
            let acromion = bell(t, 0.12, 0.291) * (-cs).max(0.);
            let dx = cs * (rx * (1. - 0.256 * axilla) + 0.003 * carpal + 0.0035 * acromion + 0.003 * ridge
                + 0.002 * bell(t, 1.24, 0.36) * (s * sn + 0.5));
            let dz = sn * (rz + peak * front.max(0.) + (triceps + 0.006 * elbow) * (-front).max(0.)
                + 0.002 * ridge - (0.0025 + 0.0018 * b.muscle) * insertion);
            // The outside deltoid rises above the socket. The armpit is
            // further along the humerus than the top of the shoulder.
            let skew = (0.026 + 0.012 * cs) * cs * smooth01(0.39, 0., t) - elbow * 0.006 * front;
            let p = add(c, mul(add(add(mul(x, dx), mul(z, dz)), mul(axis, skew)), f.u));
            // The acromion turns with the upper arm. The axillary fold
            // stays on the thorax much longer as the arm comes down.
            let cap = smooth01(0.66, -1., cs);
            let shoulder_weight = smooth01(-0.104 * cap, 0.39 - 0.128 * cap, t);
            let mut weights = wmix(&w1(upper - 1), &w1(upper), shoulder_weight);
            // Spread the bend over the inside of the elbow to leave
            // room for the biceps and flexors in a running swing.
            let span = 0.195 + 0.302 * smooth01(-0.21, 0.903, front) * (0.5 * (biceps + forearm));
            weights = wmix(&weights, &w1(lower), smooth01(1. - span, 1. + span, t + 0.012 * front));
            weights = wmix(&weights, &w1(lower + 1), smooth01(1.84, 2.094, t));
            let redness = elbow * (0.5 - front * 0.5);
            let shade = 1. - 0.13 * cs.max(0.) * smooth01(0.27, 0., t);
            row.push(tint(part, p, weights, [shade, shade - 0.104 * redness, shade - 0.093 * redness]));
        }
        let v = t * 1.15;
        if r == 0 {
            soften_branch(part, &ring, &row, 0.42);
            // The acromion turns from the clavicle into the rounded
            // deltoid. Carry the axillary crease under it, keeping the
            // cuff of the armhole attached to the same edge loop.
            let edge = ring.clone();
            for q in [0.37, 0.719] {
                let mut cap = Vec::with_capacity(n);
                for k in 0..n {
                    let (sn, cs) = (TAU * k as f64 / n as f64).psin_cos();
                    let (i, j) = (edge[k] as usize, row[k] as usize);
                    let (a, b) = (part.positions[i], part.positions[j]);
                    let top = (-cs).max(0.);
                    let arch = [s * 0.004 * top, 0.0032 * top - 0.005 * cs.max(0.), -s * 0.005 * sn];
                    let p = add(lerp(a, b, q), mul(arch, f.u * 4. * q * (1. - q)));
                    let w = wmix(&part.weights[i], &part.weights[j], q);
                    cap.push(tint(part, p, w, [1. - 0.127 * cs.max(0.); 3]));
                }
                join(part, &ring, &cap, palette.skin, prev, q * v);
                ring = cap;
                prev = q * v;
            }
        }
        join(part, &ring, &row, palette.skin, prev, v);
        ring = row;
        prev = v;
    }
    digits::hand(f, s, side, frame, ring, part, palette);
}

fn soften_branch(part: &mut Part, ring: &[u32], next: &[u32], amount: f64) {
    let n = ring.len();
    let moved: Vec<_> = (0..n).map(|i| {
        let point = |k| part.positions[ring[k] as usize];
        let avg = lerp(point((i + 1) % n), point((i + n - 1) % n), 0.5);
        lerp(point(i), lerp(avg, part.positions[next[i] as usize], 0.31), amount)
    }).collect();
    for (&id, p) in ring.iter().zip(moved) { part.positions[id as usize] = p; }
}

fn pelvis(f: &Form, root: &[u32], part: &mut Part, palette: &Palette) {
    let half = root.len() / 2;
    // The saddle spans about one third of each thigh. Keep its share
    // as the torso resolution increases and preserve all four meridians.
    let steps = ((half + 4) / 8) * 4;
    let mut saddle = Vec::new();
    let front = part.positions[root[0] as usize];
    let back = part.positions[root[half] as usize];
    let rise = (front[1] - mix(f.hip, f.joints[14][1], 0.245)).clamp(0.006 * f.u, 0.044 * f.u);
    let thighs = wmix(&w1(13), &w1(17), 0.5);
    for i in 1..steps {
        let t = PI * i as f64 / steps as f64;
        let v = 0.5 - 0.5 * t.pcos();
        // Keep the front tangent nearly vertical through hip flexion.
        let mut p = lerp(front, back, mix(v, smooth01(0., 1., v), 0.81));
        p[1] -= rise * t.psin();
        // Blend the front of the saddle into both adductors. With the
        // hips flexed it must lift with the inner thighs, unlike the seat.
        let weights = wmix(&w1(0), &thighs, 0.27 * smooth01(0.57 * PI, 0., t));
        saddle.push(tint(part, p, weights, [0.85; 3]));
    }
    for (s, side) in SIDES {
        let mut ring: Vec<_> = (0..=half).map(|k| root[if s < 0. { k } else { (root.len() - k) % root.len() }]).collect();
        ring.extend(saddle.iter().rev());
        // Start on the +X meridian, in the same winding for both legs.
        if s < 0. {
            ring.reverse();
            ring.rotate_left(steps / 2 - 1);
        } else {
            ring.rotate_left(half / 2);
        }
        build_leg(f, s, side, ring, part, palette);
    }
}

fn build_leg(f: &Form, s: f64, side: &str, mut ring: Vec<u32>, part: &mut Part, palette: &Palette) {
    let root = ring.len();
    let b = f.body;
    let (hip, knee, ankle) = (f.side("upper_leg", side), f.side("lower_leg", side), f.side("foot", side));
    let upper = j(&format!("upper_leg_{side}"));
    let common = 1. + 0.06 * b.frame + 0.164 * b.fullness;
    let thigh = common + 0.226 * b.thighs + 0.111 * b.muscle;
    let calf = common + 0.235 * b.calves + 0.119 * b.muscle;
    let kn = 1. + 0.075 * b.frame + 0.103 * b.fullness + 0.16 * b.knees;
    let an = 1. + 0.061 * b.frame + 0.053 * b.fullness + 0.161 * b.ankles;
    let profile = [
        (0.275, 0.087 * mix(f.hip_width / (0.174 * f.u), thigh, 0.51), 0.091 * thigh, 0.009),
        (0.35, 0.084 * thigh, 0.089 * thigh, 0.006),
        (0.448, 0.079 * thigh, 0.084 * thigh, 0.004),
        (0.58, 0.072 * thigh, 0.076 * thigh, 0.001),
        (0.69, 0.064 * mix(thigh, kn, 0.14), 0.068 * mix(thigh, kn, 0.15), 0.),
        (0.792, 0.057 * mix(thigh, kn, 0.44), 0.061 * mix(thigh, kn, 0.49), 0.001),
        (0.873, 0.052 * kn, 0.056 * kn, 0.002), (0.931, 0.049 * kn, 0.052 * kn, 0.003),
        (0.965, 0.048 * kn, 0.051 * kn, 0.0035), (1., 0.0476 * kn, 0.051 * kn, 0.004),
        (1.033, 0.047 * kn, 0.05 * kn, 0.0045), (1.068, 0.046 * kn, 0.049 * kn, 0.005),
        (1.135, 0.046 * mix(kn, calf, 0.34), 0.048 * mix(kn, calf, 0.39), 0.007),
        (1.215, 0.049 * calf, 0.052 * calf, 0.011), (1.3, 0.053 * calf, 0.056 * calf, 0.014),
        (1.382, 0.055 * calf, 0.058 * calf, 0.016), (1.47, 0.053 * calf, 0.056 * calf, 0.016),
        (1.587, 0.046 * mix(calf, an, 0.14), 0.049 * mix(calf, an, 0.14), 0.014),
        (1.717, 0.036 * mix(calf, an, 0.59), 0.041 * mix(calf, an, 0.59), 0.011),
        (1.846, 0.029 * an, 0.035 * an, 0.008), (1.935, 0.029 * an, 0.035 * an, 0.006),
        (2., 0.031 * an, 0.037 * an, 0.004),
    ];
    let mut prev = 0.;
    for (r, &(t, rx, rz, cz)) in profile.iter().enumerate() {
        let n = if root == 20 && r >= 2 { 12 } else { root };
        let center = if t < 1. { lerp(hip, knee, t) } else { lerp(knee, ankle, t - 1.) };
        let mut row = Vec::new();
        for k in 0..n {
            let (sn, cs) = (k as f64 * TAU / n as f64).psin_cos();
            let outside = cs * s;
            let quad = bell(t, 0.566, 0.36) * (0.003 + 0.006 * b.muscle.max(0.));
            let patella = bell(t, 0.987, 0.126) * bell(cs, 0., 0.77) * (-sn).max(0.);
            // The medial head descends lower and is fuller than the
            // lateral head. Both taper into the Achilles tendon.
            let gastroc = bell(t, 1.376 - 0.058 * outside, 0.331) * sn.max(0.);
            let soleus = bell(t, 1.474 - 0.089 * outside, 0.317) * (0.5 - 0.5 * outside);
            let hamstring = bell(t, 0.584, 0.365) * sn.max(0.);
            let malleolus = bell(t, 1.977 + 0.02 * outside, 0.091) * cs.abs();
            let dx = cs * (rx + quad * 0.48 + 0.005 * malleolus + 0.004 * gastroc
                + 0.0031 * soleus + 0.004 * bell(t, 0.827, 0.174) * (-outside).max(0.));
            let dz = sn * (rz + 0.004 * hamstring + (0.007 + 0.004 * b.muscle) * gastroc
                + quad * (-sn).max(0.) + 0.007 * patella + 0.003 * bell(t, 1.48, 0.44) * bell(sn, -1., 0.25));
            let x = s * (s * (center[0] + dx * f.u)).max(0.003 * f.u);
            let mut p = [x, center[1], center[2] + (cz + dz) * f.u];
            if r < 2 { p[1] += 0.034 * f.u * smooth01(0.445, 0.275, t) * (0.5 + 0.5 * outside); }
            // Keep the gluteal fold with the pelvis as the thigh swings.
            // The anterior and lateral surfaces follow the femur earlier.
            let fold = 0.077 * sn.max(0.) * (1. - outside.max(0.));
            let mut weights = wmix(&w1(0), &w1(upper), smooth01(-0.035, 0.38 + fold, t));
            // Spread rotation over a longer arc at the hollow behind
            // the knee. The patella keeps a short anterior transition.
            let span = 0.165 + 0.197 * smooth01(-0.32, 0.96, sn);
            weights = wmix(&weights, &w1(upper + 1), smooth01(1. - span, 1. + span, t + sn * 0.008));
            weights = wmix(&weights, &w1(upper + 2), smooth01(1.813, 2.072, t));
            let shade = 1. - 0.11 * smooth01(0.61, 0.26, t) * (-outside).max(0.);
            row.push(tint(part, p, weights, [shade, shade - 0.093 * patella, shade - 0.08 * patella]));
        }
        // The saddle flexes across the same diagonal on both sides.
        let v = t * 1.51;
        join_cells(part, &ring, &row, palette.skin, prev, v, |_| {
            if r == 0 && s > 0. { Cell::Mirror } else { Cell::Face }
        });
        ring = row;
        prev = v;
    }
    digits::foot(f, s, side, ring, part, palette);
}

/// Two Jacobi passes on cage edges. The stencil never sees a bone on a
/// nearby disconnected surface (lips, nails, the other hand).
fn relax_weights(part: &mut Part, f: &Form) {
    let mut neighbors = vec![Vec::new(); part.positions.len()];
    for poly in &part.polys {
        for (i, &v) in poly.vertices.iter().enumerate() {
            let w = poly.vertices[(i + 1) % poly.vertices.len()];
            let p = part.positions[v as usize];
            if p[1] > f.head.chin || p[1] < f.u * 0.053 { continue; }
            let distance = length(sub(p, part.positions[w as usize])).max(0.003 * f.u);
            neighbors[v as usize].push((w as usize, 1. / distance));
            neighbors[w as usize].push((v as usize, 1. / distance));
        }
    }
    for _ in 0..2 {
        let mut updates = Vec::new();
        for (i, adjacent) in neighbors.iter().enumerate() {
            if adjacent.is_empty() || adjacent.iter().all(|&(other, _)| part.weights[other] == part.weights[i]) { continue; }
            let total = adjacent.iter().map(|(_, weight)| weight).sum::<f64>();
            let mut mix = Vec::<crate::mesh::JointWeight>::new();
            for (v, factor) in adjacent.iter().map(|&(v, weight)| (v, weight * 0.38 / total)).chain([(i, 0.62)]) {
                for weight in &part.weights[v] {
                    let contribution = factor * weight.weight;
                    if let Some(old) = mix.iter_mut().find(|x| x.joint == weight.joint) {
                        old.weight += contribution;
                    } else { mix.push(crate::mesh::JointWeight { joint: weight.joint, weight: contribution }); }
                }
            }
            updates.push((i, crate::character_mesh::prune(mix)));
        }
        for (i, weights) in updates { part.weights[i] = weights; }
    }
}
