#![forbid(unsafe_code)]

use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Digit { Finger, Thumb, Toe }

struct Finger {
    origin: V,
    axis: V,
    len: f64,
    radius: f64,
    joints: [u32; 3],
}

fn fingers(f: &Form, s: f64, side: &str) -> [Finger; 5] {
    let wrist = f.side("hand", side);
    let [dir, palm, thumb] = hand_frame(f.side("lower_arm", side), wrist, s);
    let l = f.hand_len;
    let w = f.palm_width;
    let base = if s > 0. { 36 } else { 30 };
    let extra = if s > 0. { 52 } else { 44 };
    let joints = if f.joints.len() == CHARACTER_JOINTS.len() {
        // The original hand rig groups the three outer fingers on two
        // phalanges. Bind all their tips to the final segment.
        let shared = [base + 4, base + 5, base + 5];
        [[base + 2, base + 3, base + 3], shared, shared, shared, [base, base + 1, base + 1]]
    } else {
        [[base + 2, base + 3, extra], [base + 4, base + 5, extra + 1],
        [extra + 2, extra + 3, extra + 4], [extra + 5, extra + 6, extra + 7], [base, base + 1, base + 1]]
    };
    std::array::from_fn(|i| {
        let origin = add(add(wrist, mul(thumb, [0.373, 0.125, -0.124, -0.366, 0.486][i] * w)),
            add(mul(dir, [0.508, 0.523, 0.508, 0.462, 0.244][i] * l), mul(palm, if i == 4 { 0.068 * w } else { 0. })));
        let axis = norm(add(add(dir, mul(thumb, [0.077, 0.014, -0.039, -0.118, 0.72][i])),
            mul(palm, [0.042, 0.061, 0.099, 0.149, 0.52][i])));
        Finger { origin, axis, len: l * [0.435, 0.476, 0.445, 0.367, 0.354][i],
            radius: w * [0.115, 0.119, 0.109, 0.095, 0.135][i], joints: joints[i] }
    })
}

pub(super) fn place_joints(f: &mut Form) {
    f.joints.resize(60, [0.; 3]);
    for (s, side) in SIDES {
        for (i, finger) in fingers(f, s, side).into_iter().enumerate() {
            for (k, t) in [0., 0.46, 0.739].into_iter().enumerate() {
                if i == 4 && k == 2 { break; }
                f.joints[finger.joints[k] as usize] = add(finger.origin, mul(finger.axis, t * finger.len));
            }
        }
    }
}

pub(super) fn append_joints(joints: &mut Vec<Joint>, positions: &[V]) {
    for (_, side) in SIDES {
        let hand = j(&format!("hand_{side}"));
        let start = joints.len() as u32;
        for (name, parent) in [("index_3", hand), ("middle_3", hand), ("ring_1", hand),
            ("ring_2", start + 2), ("ring_3", start + 3), ("little_1", hand),
            ("little_2", start + 5), ("little_3", start + 6)] {
            let parent = match name {
                "index_3" => j(&format!("index_2_{side}")),
                "middle_3" => j(&format!("fingers_2_{side}")),
                _ => parent,
            };
            joints.push(Joint { name: format!("{name}_{side}"), parent: Some(parent),
                translation: sub(positions[joints.len()], positions[parent as usize]) });
        }
    }
}

/// Partition an end loop into independent digit loops. Two consecutive
/// loops traverse their shared interdigital web in opposite directions.
fn fork(part: &mut Part, root: &[u32], count: usize, axis: V, depth: f64) -> Vec<Vec<u32>> {
    let n = root.len();
    let front = |i| root[(3 * n / 4 + i) % n];
    let back = |i| root[(3 * n / 4 - i) % n];
    let cuts: Vec<_> = (0..=count).map(|k| (k * (n / 2) + count / 2) / count).collect();
    let mut seams = vec![None; count + 1];
    for i in 1..count {
        let (a, b) = (front(cuts[i]) as usize, back(cuts[i]) as usize);
        let p = add(lerp(part.positions[a], part.positions[b], 0.5), mul(axis, depth));
        let w = wmix(&part.weights[a], &part.weights[b], 0.5);
        seams[i] = Some(tint(part, p, w, [0.82, 0.755, 0.73]));
    }
    cuts.windows(2).enumerate().map(|(i, ab)| {
        let (a, b) = (ab[0], ab[1]);
        let mut ring: Vec<_> = (a..=b).map(front).collect();
        if let Some(web) = seams[i + 1] { ring.extend([web, back(b)]); }
        for k in (a + 1..b).rev() { ring.push(back(k)); }
        if let Some(web) = seams[i] { ring.extend([back(a), web]); }
        ring
    }).collect()
}

pub(super) fn hand(f: &Form, s: f64, side: &str, frame: [V; 3], mut root: Vec<u32>, part: &mut Part, palette: &Palette) {
    let wrist = f.side("hand", side);
    let [d, normal, _] = frame;
    let across = cross(d, normal);
    let hand = j(&format!("hand_{side}"));
    let fingers = fingers(f, s, side);
    // Give each of the four digit bases the same span on the dorsal
    // and palmar sides even when the sleeve resolution is coarser.
    let n = root.len().div_ceil(8) * 8;
    let mid = if s > 0. { n / 4 } else { n * 3 / 4 };
    let mut rows = Vec::new();
    for (i, (t, width, thickness)) in [
        (0.077, 0.398, 0.242), (0.152, 0.443, 0.253), (0.236, 0.486, 0.252),
        (0.33, 0.493, 0.22), (0.419, 0.506, 0.192), (0.478, 0.502, 0.156),
    ].into_iter().enumerate() {
        let mut row = Vec::new();
        for k in 0..n {
            let t_angle = TAU * k as f64 / n as f64;
            let (sn, cs) = t_angle.psin_cos();
            let span = mix(sn, sn.pasin() * 2. / PI, smooth01(0.1, 0.48, t));
            let x = span * s;
            let contour = 0.54 + 0.46 * cs.abs();
            let dz = contour * smooth01(0., 0.28, cs.abs()) * cs.signum() * thickness
                + 0.067 * bell(x, 0.45, 0.59) * bell(t, 0.254, 0.186)
                + 0.055 * x * x * smooth01(0., 0.237, t);
            let extension = (t + (0.023 - 0.044 * x * x + 0.021 * x) * smooth01(0.23, 0.49, t)) * f.hand_len;
            let p = add(wrist, add(mul(d, extension), mul(add(mul(normal, dz), mul(across, span * width)), f.palm_width)));
            let knuckle = smooth01(0.43, 0.51, t) * (1. - cs.max(0.));
            row.push(tint(part, p, w1(hand), [1., 0.975 - 0.085 * knuckle, 0.966 - 0.08 * knuckle]));
        }
        let v = t * 1.15;
        join_cells(part, &root, &row, palette.skin, v - 0.09, v,
            |k| if (2..=3).contains(&i) && (mid - 2..mid + 2).contains(&k) { Cell::Open } else { Cell::Face });
        root = row.clone();
        rows.push(row);
    }
    let thenar = branch(&rows[1..=3], mid, 2);
    let thumb = &fingers[4];
    // Continue the curved thenar pad around the thumb opening before
    // turning the cross sections onto the oblique axis of the phalanx.
    let center = add(thumb.origin, mul(across, s * f.palm_width * 0.073));
    let thumb_ring: Vec<_> = (0..thenar.len()).map(|i| {
        let (sn, cs) = (TAU * i as f64 / thenar.len() as f64).psin_cos();
        let delta = add(mul(d, -0.155 * cs), mul(normal, -s * 0.145 * sn));
        let web = wmix(&w1(hand), &w1(thumb.joints[0]), 0.32);
        let rim = part.positions[thenar[i] as usize];
        let p = lerp(rim, add(center, mul(delta, f.palm_width)), 0.93);
        part.vertex(p, web)
    }).collect();
    join(part, &thenar, &thumb_ring, palette.skin, 0., 0.05);
    let side_axis = norm(cross(thumb.axis, normal));
    let thumb_pad = norm(add(mul(normal, 0.55), mul(side_axis, -s)));
    digit(part, thumb_ring, thumb, thumb_pad, hand, palette, Digit::Thumb);
    if f.mitten {
        // Keep the mobile thumb and both finger hinges. The bag grows
        // directly from the palm with a shorter drop at the little finger.
        let [base, mid, _] = fingers[1].joints;
        let mut prev = 0.478 * 1.15;
        for (t, width, thickness) in [(0.549, 0.493, 0.154), (0.667, 0.484, 0.151),
            (0.736, 0.468, 0.146), (0.813, 0.445, 0.137), (0.893, 0.396, 0.124),
            (0.946, 0.307, 0.105), (0.984, 0.177, 0.071)] {
            let proximal = wmix(&w1(hand), &w1(base), smooth01(0.47, 0.611, t));
            let w = wmix(&proximal, &w1(mid), smooth01(0.634, 0.829, t));
            let mut row = Vec::new();
            for k in 0..n {
                let (sn, cs) = (TAU * k as f64 / n as f64).psin_cos();
                let x = s * sn;
                let tip = smooth01(0.72, 1., t);
                let length = t - (0.033 * x * x - 0.036 * x) * (1. - tip);
                let span = sn * width + s * 0.069 * tip;
                let pad = cs * thickness + 0.054 * x * x * (1. - tip) + 0.094 * tip;
                let cross = add(mul(across, span), mul(normal, pad));
                let p = add(wrist, add(mul(d, f.hand_len * length), mul(cross, f.palm_width)));
                row.push(tint(part, p, w.clone(), [1., 0.966, 0.942]));
            }
            join(part, &root, &row, palette.skin, prev, t * 1.15);
            root = row;
            prev = t * 1.15;
        }
        let p = add(add(wrist, mul(d, f.hand_len)), mul(add(mul(across, s * 0.07), mul(normal, 0.097)), f.palm_width));
        let end = part.vertex(p, w1(mid));
        tip(part, &root, end, palette.skin, prev);
        return;
    }
    for (k, ring) in fork(part, &root, 4, d, -0.0016 * f.u).into_iter().enumerate() {
        let i = if s > 0. { 3 - k } else { k };
        digit(part, ring, &fingers[i], normal, hand, palette, Digit::Finger);
    }
}

fn digit(part: &mut Part, mut ring: Vec<u32>, digit: &Finger, pad: V, parent: u32, palette: &Palette, kind: Digit) {
    let toe = kind == Digit::Toe;
    let axis = digit.axis;
    let z = norm(cross(axis, pad));
    let x = cross(z, axis);
    let n = if kind == Digit::Finger && ring.len() <= 8 { 6 } else { ring.len() };
    let start = sub(part.positions[ring[0] as usize], digit.origin);
    let phase = crate::transform::dot(start, z).patan2(crate::transform::dot(start, x));
    let radius = digit.radius;
    let curl = match kind {
        Digit::Toe => -0.1,
        // Without a separate distal joint the fingertip follows the
        // middle phalanx. Leave the last segment slightly flexed.
        Digit::Finger if digit.joints[1] == digit.joints[2] => 0.71,
        _ => 0.42,
    };
    let center = |t: f64| add(digit.origin, add(mul(axis, digit.len * t), mul(x, radius * t * t * curl)));
    let weights = |t: f64| {
        let [a, b, c] = digit.joints;
        let base = wmix(&w1(parent), &w1(a), smooth01(-0.15, 0.21, t));
        let mid = wmix(&base, &w1(b), smooth01(0.32, 0.59, t));
        wmix(&mid, &w1(c), smooth01(0.62, 0.84, t))
    };
    let mut prev = 0.;
    let profile: &[(f64, f64)] = match kind {
        Digit::Toe => &[(0.17, 1.), (0.54, 0.96), (0.8, 0.83), (0.94, 0.58)],
        // The thumb pivots inside the thenar pad. Its first free section
        // begins further along the bone than the fingers'.
        Digit::Thumb => &[(0.382, 1.), (0.46, 0.972), (0.537, 0.911), (0.615, 0.882),
            (0.724, 0.843), (0.853, 0.772), (0.93, 0.684), (0.978, 0.432)],
        Digit::Finger if n == 6 => &[(0.124, 1.), (0.381, 0.924), (0.519, 0.909),
            (0.722, 0.847), (0.91, 0.718), (0.977, 0.412)],
        Digit::Finger => &[(0.126, 1.), (0.326, 0.89), (0.458, 0.944), (0.595, 0.812),
            (0.724, 0.832), (0.853, 0.772), (0.93, 0.684), (0.978, 0.432)],
    };
    for &(t, rad) in profile {
        let mut row = Vec::new();
        let knuckle = bell(t, 0.466, 0.152) + bell(t, 0.72, 0.107) * 0.6;
        for k in 0..n {
            let (sn, cs) = (phase + TAU * k as f64 / n as f64).psin_cos();
            let mut p = add(center(t), mul(add(mul(x, cs * if toe { 0.78 } else { 1.04 }), mul(z, sn)), radius * rad));
            if toe { p[1] = p[1].max(0.0004); }
            row.push(tint(part, p, weights(t), [1., 0.948 - 0.12 * knuckle, 0.925 - 0.092 * knuckle]));
        }
        join(part, &ring, &row, palette.skin, prev, t);
        prev = t;
        ring = row;
    }
    let end = tint(part, center(1.), weights(1.), [1., 0.924, 0.901]);
    tip(part, &ring, end, palette.skin, 1.);
    // The thin curved nail plate has a warm bed and a lighter distal edge.
    let across = if n <= 8 { 2 } else { 4 };
    let mut prev = Vec::new();
    for (i, (t, half, rise)) in [(0.754, 0.28, 0.792), (0.807, 0.51, 0.82), (0.909, 0.51, 0.766), (0.953, 0.398, 0.652)].into_iter().enumerate() {
        let mut row = Vec::new();
        for k in 0..=across {
            let lateral = (2. * k as f64 / across as f64 - 1.) * half;
            let base = if toe { 0.91 } else { 1. };
            let p = add(center(t), mul(add(mul(x, -(rise - 0.54 * lateral * lateral) * base), mul(z, lateral)), radius));
            row.push(tint(part, p, weights(t), if i < 3 { [1., 0.876, 0.844] } else { [1., 0.981, 0.96] }));
        }
        if i > 0 {
            for k in 0..across {
                let uv = |a: usize, b: usize| [a as f64 / across as f64, b as f64 / 3.];
                part.poly(vec![prev[k], row[k], row[k + 1], prev[k + 1]],
                    vec![uv(k, i - 1), uv(k, i), uv(k + 1, i), uv(k + 1, i - 1)], palette.nail);
            }
        }
        prev = row;
    }
}

pub(super) fn foot(f: &Form, s: f64, side: &str, mut ring: Vec<u32>, part: &mut Part, palette: &Palette) {
    let b = f.body;
    let ankle = f.side("foot", side);
    let foot = j(&format!("foot_{side}"));
    let len = f.foot_length;
    let width = f.foot_width;
    // Keep the sole and instep meridians and five complete toe intervals.
    let n = (ring.len() + 10) / 20 * 20;
    let mut prev = 0.;
    // Each station connects a point on the top of the instep to a point
    // under the heel or sole. The first stations roll around the calcaneus.
    let stations = [
        (0.17, 0.067, -0.195, 0.059, 0.323), (0.222, 0.062, -0.228, 0.034, 0.346),
        (0.267, 0.057, -0.218, 0.014, 0.353), (0.304, 0.054, -0.164, 0.004, 0.364),
        (0.34, 0.051, -0.072, 0., 0.366), (0.375, 0.049, 0.04, 0., 0.381),
        (0.419, 0.046, 0.206, 0., 0.405), (0.467, 0.042, 0.362, 0., 0.458),
        (0.532, 0.036, 0.493, 0., 0.5), (0.593, 0.029, 0.572, 0., 0.495),
        (0.623, 0.024, 0.617, 0.001, 0.462),
    ];
    for (i, &(top, rise, bottom, sole, w)) in stations.iter().enumerate() {
        let t = (i + 1) as f64 / stations.len() as f64;
        let mut row = Vec::new();
        for k in 0..n {
            let (sn, cs) = (TAU * k as f64 / n as f64).psin_cos();
            let linear = cs.pasin() * 2. / PI;
            let fan = linear + s * 0.123 * (1. - linear * linear);
            let span = mix(cs, fan, smooth01(0.83, 1., t));
            let arch = bell(t, 0.627, 0.265) * smooth01(0.15, -0.88, s * cs);
            let across = span * width * w * (1. + 0.115 * b.forefoot * smooth01(0.56, 1., t));
            let x = ankle[0] + across + s * (0.009 * f.u * t + 0.008 * arch * (1. + 0.7 * b.arch));
            let vertical = mix(sn, sn.signum() * sn.abs().ppowf(0.635), smooth01(0.21, 0.6, t));
            let floor = sole + arch * (0.014 + 0.012 * b.arch);
            let y = mix(rise, floor, 0.5 + 0.5 * vertical) * f.u;
            let z = ankle[2] - len * (mix(top, bottom, 0.5 + 0.5 * sn)
                - 0.036 * span * s * smooth01(0.78, 1., t));
            let weights = wmix(&w1(foot), &w1(foot + 1), smooth01(0.755, 1.09, t));
            row.push(tint(part, [x, y, z], weights, [1., 0.967, 0.95]));
        }
        join(part, &ring, &row, palette.skin, prev, t);
        ring = row;
        prev = t;
    }
    ring.rotate_left(n / 4);
    let axis = [0., 0., -1.];
    for (k, base) in fork(part, &ring, 5, axis, -0.0007 * f.u).into_iter().enumerate() {
        let i = if s > 0. { 4 - k } else { k };
        let r = width * [0.114, 0.093, 0.087, 0.078, 0.068][i] * (1. + 0.114 * b.forefoot);
        let lateral = [-0.355, -0.132, 0.067, 0.245, 0.397][i] * (1. + 0.114 * b.forefoot);
        let x = ankle[0] + s * (0.009 * f.u + width * lateral);
        let origin = [x, 0.011 * f.u, ankle[2] - len * (0.62 - 0.076 * lateral)];
        let toe = Finger { origin, axis, len: len * [0.133, 0.143, 0.126, 0.109, 0.088][i],
            radius: r, joints: [foot + 1; 3] };
        digit(part, base, &toe, [0., -1., 0.], foot, palette, Digit::Toe);
    }
}
