//! Cutting planes retain skin bindings. A convex bridge between thighs lets
//! a skirt move with both legs while the cloth remains clear of the seat.
#![forbid(unsafe_code)]

use super::*;

pub(super) struct Contour {
    points: Vec<Anchor>,
    centre: V,
}

fn cross_xz(a: V, b: V) -> f64 { a[0] * b[2] - a[2] * b[0] }

impl Contour {
    fn hull(mut input: Vec<Anchor>) -> Option<Self> {
        input.sort_by(|a, b| a.p[0].total_cmp(&b.p[0]).then(a.p[2].total_cmp(&b.p[2])));
        input.dedup_by(|a, b| a.p[0] == b.p[0] && a.p[2] == b.p[2]);
        if input.len() < 3 { return None; }
        let mut order: Vec<usize> = Vec::new();
        for reverse in [false, true] {
            let start = order.len();
            for k in 0..input.len() {
                let i = if reverse { input.len() - 1 - k } else { k };
                while order.len() >= start + 2 {
                    let a = input[order[order.len() - 2]].p;
                    let b = input[order[order.len() - 1]].p;
                    if cross_xz(sub(b, a), sub(input[i].p, a)) > 0. { break; }
                    order.pop();
                }
                order.push(i);
            }
            order.pop();
        }
        if order.len() < 3 { return None; }
        let points: Vec<_> = order.iter().map(|&i| input[i].clone()).collect();
        // Anchor the grain at the area centroid. Unequal tessellation of
        // the toe and heel, or a changing number of thigh samples, must
        // not steer successive sections in different directions.
        let origin = points[0].p;
        let (mut moment, mut area) = ([0.; 3], 0.);
        for pair in points[1..].windows(2) {
            let a = sub(pair[0].p, origin);
            let b = sub(pair[1].p, origin);
            let weight = cross_xz(a, b);
            moment = add(moment, mul(add(a, b), weight));
            area += weight;
        }
        if area <= 0. { return None; }
        let centre = add(origin, mul(moment, 1. / (3. * area)));
        Some(Self { points, centre })
    }

    /// Sweep all pattern stations through the triangles in one pass. The
    /// original cut order is preserved for drafting and UV coordinates.
    pub fn slices(body: &Part, heights: &[f64], keep: impl Fn(V) -> bool) -> Vec<Option<Self>> {
        Self::layers(&[body], heights, keep, std::convert::identity)
    }

    fn layers(parts: &[&Part], heights: &[f64], keep: impl Fn(V) -> bool,
        section: impl Fn(V) -> V) -> Vec<Option<Self>> {
        let mut ordered: Vec<_> = heights.iter().copied().enumerate().collect();
        ordered.sort_by(|a, b| a.1.total_cmp(&b.1));
        let mut samples = vec![Vec::new(); heights.len()];
        let faces = parts.iter().flat_map(|p| p.polys.iter().map(move |face| (p, face)));
        for (i, (body, face)) in faces.enumerate() {
            if i % 1024 == 0 { mesh::pace(); }
            let v = &face.vertices;
            for k in 0..v.len() {
                let (a, b) = (v[k] as usize, v[(k + 1) % v.len()] as usize);
                let (p, q) = (section(body.positions[a]), section(body.positions[b]));
                // A closed surface uses each crossing edge once upwards.
                if p[1] >= q[1] { continue; }
                let first = ordered.partition_point(|&(_, y)| y < p[1]);
                for &(row, y) in &ordered[first..] {
                    if y >= q[1] { break; }
                    let t = (y - p[1]) / (q[1] - p[1]);
                    let x = lerp3(p, q, t);
                    if keep(lerp3(body.positions[a], body.positions[b], t)) { samples[row].push(Anchor { p: x, w: wmix(&body.weights[a], &body.weights[b], t) }); }
                }
            }
        }
        samples.into_iter().map(Self::hull).collect()
    }

    pub(super) fn shoulders(layers: &[&Part], f: &Measures, xs: &[f64]) -> Vec<Option<Self>> {
        Self::layers(layers, xs, |p| p[1] < f.shoulder + 0.078 * f.u && p[1] >= f.waistband, |[x, y, z]| [y, x, z])
    }

    pub(super) fn strap(&self, y: f64, angle: f64, offset: f64) -> (Anchor, V) {
        let (s, c) = angle.psin_cos();
        let outward = [0., s, -c];
        let mut pin = self.ray([y, self.centre[1], 0.], [s, 0., -c]);
        pin.p.swap(0, 1);
        pin.p = add(pin.p, mul(outward, offset));
        (pin, outward)
    }

    pub fn at(&self, dir: V) -> Anchor {
        self.ray(self.centre, dir)
    }

    pub fn ray(&self, origin: V, dir: V) -> Anchor {
        let mut a = &self.points[self.points.len() - 1];
        for b in &self.points {
            let (l, r) = (cross_xz(dir, sub(a.p, origin)), cross_xz(dir, sub(b.p, origin)));
            if l <= 0. && r > 0. { return a.between(b, -l / (r - l)); }
            a = b;
        }
        self.points[0].clone()
    }

    fn perimeter(&self) -> f64 {
        let n = self.points.len();
        (0..n).map(|k| length(sub(self.points[k].p, self.points[(k + 1) % n].p))).sum()
    }
}

/// A continuous front grain runs down the panels. Duplicate UVs only at the
/// centre seam, so the two sides can share positions, normals and weights.
pub(super) fn strip(part: &mut Part, high: &[u32], low: &[u32], width: f64, top: f64, bottom: f64, mat: u32) {
    for k in 0..high.len() {
        let j = (k + 1) % high.len();
        let x = width * k as f64 / high.len() as f64;
        let y = width * (k + 1) as f64 / high.len() as f64;
        quad(part, [high[k], high[j], low[j], low[k]], [[x, top], [y, top], [y, bottom], [x, bottom]], mat);
    }
}

/// Sample both limbs in planes normal to their bones. The outer envelope
/// may run over a sleeve, bare skin and a glove in the same short span.
#[derive(Clone, Copy)]
pub(in super::super) enum Band { UpperArm, Forearm, Shin }

impl Band {
    pub(in super::super) fn wrap(self, name: &str, parts: &[Part], form: &super::super::anatomy::Form,
        mat: u32, span: [f64; 2], rise: f64) -> Part {
        let u = form.u;
        let mut part = Part::new(name).hard(54.);
        let layers = parts.iter().collect::<Vec<_>>();
        let first = match self { Self::UpperArm => 6, Self::Forearm => 7, Self::Shin => 14 };
        let n = 16;
        for side in 0..2 {
            let j = first + side * 4;
            let a = form.joints[j];
            let bone = sub(form.joints[j + 1], a);
            let dir = norm(bone);
            let x = norm(cross(dir, [0., 0., -1.]));
            let z = cross(dir, x);
            let local = |p| {
                let v = sub(p, a);
                [dot(v, x), dot(v, dir), dot(v, z)]
            };
            let keep = |p: V| {
                let [r, _, t] = local(p);
                p[0] * a[0] > 0. && r * r + t * t < (0.124 * u).powi(2)
                    && (matches!(self, Self::Shin) || p[0].abs() > form.joints[6][0].abs() - 0.011 * u)
            };
            let [start, end] = span.map(|t| t * length(bone));
            let bevel = (0.005 * u).min((end - start) * 0.18);
            let steps = ((end - start) / (0.036 * u)).ceil() as usize;
            let mut rows = vec![(start, -0.0015), (start, rise * 0.64)];
            for k in 0..=steps {
                rows.push((mix(start + bevel, end - bevel, k as f64 / steps as f64), rise));
            }
            rows.extend([(end, rise * 0.64), (end, -0.0015)]);
            let heights: Vec<_> = rows.iter().map(|r| r.0).collect();
            let contours = Contour::layers(&layers, &heights, keep, local);
            let mut last = Vec::new();
            for (i, section) in contours.into_iter().enumerate() {
                let Some(section) = section else { continue };
                let (h, offset) = rows[i];
                let row = (0..n).map(|k| {
                    let (sn, cs) = (TAU * k as f64 / n as f64).psin_cos();
                    let pin = section.at([cs, 0., sn]);
                    let radial = add(mul(x, pin.p[0] + cs * offset * u), mul(z, pin.p[2] + sn * offset * u));
                    let p = add(add(a, mul(dir, h)), radial);
                    let color = if offset < 0. { 0.39 } else if offset < rise { 0.71 } else { 1. };
                    vertex(&mut part, p, pin.w, [color; 3])
                }).collect::<Vec<_>>();
                if !last.is_empty() {
                    strip(&mut part, &last, &row, section.perimeter() * 12., heights[i - 1] * 12., h * 12., mat);
                }
                last = row;
            }
        }
        part
    }
}

/// Wrap the belt around the dressed waist. The section includes the
/// outer hem, so a buckle moves with the layer it is fastened to.
pub(super) fn belt(part: &mut Part, layers: &[&Part], f: &Measures, g: &GarmentSpec, mat: u32, trim: u32) {
    let sash = g.kind == "gi";
    let u = f.u;
    let dye = if sash { g.accent_color } else { g.color };
    let middle = f.waistband - u * if sash { 0.012 } else { 0.038 };
    let heights = [-0.023, -0.019, 0., 0.019, 0.023].map(|d| middle + d * u);
    let slices = Contour::layers(layers, &heights, |p| f.armhole(p) < 0., std::convert::identity);
    let n = if f.lod == HumanoidLod::Game { 24 } else { 40 };
    let mut last = Vec::new();
    for (i, section) in slices.iter().enumerate() {
        let Some(section) = section else { continue };
        let row: Vec<_> = (0..n).map(|k| {
            let (s, c) = (TAU * k as f64 / n as f64).psin_cos();
            let normal = [s, 0., -c];
            let pin = section.at(normal);
            let edge = i == 0 || i + 1 == slices.len();
            let p = add(pin.p, mul(normal, u * if edge { 0.003 } else { 0.009 }));
            vertex(part, p, pin.w, mul(dye, if edge { 0.38 } else { 1. }))
        }).collect();
        if !last.is_empty() {
            strip(part, &row, &last, 16. * section.perimeter(), -16. * heights[i], -16. * heights[i - 1], mat);
        }
        last = row;
    }
    let Some(front) = &slices[2] else { return };
    let pin = front.at([0., 0., -1.]);
    if sash {
        let gi = layers.iter().find(|p| p.name == "gi").unwrap_or(&layers[0]);
        let surface = detail::Front::new(gi);
        for sign in [-1., 1.] {
            patch(part, mat, 2, 8, |_, a, b| {
                let x = sign * (0.008 + 0.063 * b + 0.034 * (a - 0.5)) * u;
                let y = middle - (0.14 - 0.016 * sign) * b * u;
                let mut pin = surface.trace(gi, x, y, -1.)?;
                pin.p[2] -= (0.012 + 0.016 * b) * u;
                Some((pin, [0., 0., -1.], [a, b * 3.], mul(dye, if a == 0. { 0.47 } else { 1. })))
            });
        }
    }
    let (width, height) = if sash { (0.034, 0.026) } else { (0.031, 0.021) };
    patch(part, if sash { mat } else { trim }, 4, 4, |_, a, b| {
        let (x, y) = (2. * a - 1., 2. * b - 1.);
        let edge = x.abs().max(y.abs());
        let depth = if sash { 0.034 - 0.012 * edge } else { 0.017 - 0.004 * edge };
        let c = if sash { mul(dye, 1. - 0.33 * edge) }
            else if edge == 1. { g.accent_color } else { [0.49, 0.42, 0.34] };
        let p = add(pin.p, mul([width * x, height * y, -depth], u));
        Some((Anchor { p, w: pin.w.clone() }, [0., 0., -1.], [a, b], c))
    });
}

/// Front bib, back yoke and two straps cut over the dressed shoulders.
pub(super) fn bib(part: &mut Part, layers: &[&Part], f: &Measures, g: &GarmentSpec, mat: u32, metal: u32) {
    let u = f.u;
    let top = mix(f.waistband, f.shoulder, 0.66);
    let span = f.arms[1][0][0].abs();
    let levels: [f64; 9] = std::array::from_fn(|k| mix(f.waistband - 0.014 * u, top, k as f64 / 8.));
    let sections = Contour::layers(layers, &levels, |p| f.armhole(p) < 0., std::convert::identity);
    for side in [-1., 1.] {
        let axis = [0., 0., side];
        patch(part, mat, 10, 8, |_, a, b| {
            let idx = (8. * b) as usize;
            let x = (2. * a - 1.) * span * mix(0.82, 0.635, b);
            let mut pin = sections[idx].as_ref()?.ray([x, levels[idx], 0.], axis);
            pin.p[2] += side * 0.009 * u;
            let seam = if a == 0. || a == 1. || b == 1. { 0.59 } else { 1. };
            Some((pin, axis, [16. * x, -16. * levels[idx]], mul(g.color, seam)))
        });
    }
    let surface = detail::Front::new(part);
    surface.patch(part, mat, -1., 6, 4, |a, b| {
        let x = (a - 0.5) * 0.68 * span;
        let y = top - (0.032 + b * (0.083 + 0.015 * (PI * a).psin())) * u;
        (x, y, 0.005 * u, mul(g.color, if b == 0. { 0.61 } else { 1.08 }))
    });
    // In a sagittal section the same convex hull rolls from chest to back.
    for sign in [-1., 1.] {
        let xs: [f64; 3] = std::array::from_fn(|i| sign * (0.51 * span + 0.019 * u * (i as f64 - 1.)));
        let over = Contour::shoulders(layers, f, &xs);
        patch(part, mat, 2, 16, |_, a, b| {
            let i = (a * 2.) as usize;
            let (pin, axis) = over[i].as_ref()?.strap(top, b * PI, 0.009 * u);
            Some((pin, axis, [a * 0.62, b * 8.], mul(g.color, if a == 0. { 0.64 } else { 1. })))
        });
        surface.button(part, metal, xs[1], top - 0.014 * u, 0.009 * u, [0.85, 0.55, 0.18]);
    }
}

struct Drape {
    anchor: Anchor,
    direction: V,
    floor: f64,
    preferred: f64,
    ridge: f64,
    dye: Color,
}

pub(super) fn skirt(part: &mut Part, f: &Measures, g: &GarmentSpec, lod: HumanoidLod, mat: u32,
    body: &Part, covered: &mut [f64], limits: &Limits) -> Result<()> {
    let u = f.u;
    let pleated = g.kind == "pleated_skirt";
    let ankle = f.legs[0][2][1];
    let knee = 0.5 * (f.legs[0][1][1] + f.legs[1][1][1]);
    let length_fraction = g.hem.unwrap_or(if pleated { 0.49 } else { 0.75 });
    let hem = mix(f.hip, ankle, 0.19 + 0.58 * length_fraction);
    let include = |p| f.armhole(p) < 0.;
    let (columns, rows) = match lod {
        HumanoidLod::Game => (36usize, 10), HumanoidLod::Medium => (48, 13),
        HumanoidLod::High => (64, 16), HumanoidLod::Studio => (80, 20),
    };
    let height = f.waistband - hem;
    let mut drops = vec![0., 0.005 * u, 0.032 * u];
    for j in 0..=rows {
        drops.push(mix(0.038 * u, height - 0.014 * u, j as f64 / rows as f64));
    }
    drops.extend([height - 0.006 * u, height]);
    let mut heights: Vec<_> = drops.iter().map(|d| f.waistband - d).collect();
    heights.extend([f.hip, mix(f.hip, knee, 0.56)]);
    let mut sections = Contour::slices(body, &heights, include);
    let Some(Some(thigh)) = sections.pop() else { return Ok(()) };
    let Some(Some(seat)) = sections.pop() else { return Ok(()) };
    // Sample the hang points on the fitted skin, including native twists.
    // A pleat hanging free between the knees spans both thighs. Binding it
    // directly to the nearest shin makes one half buckle at each footfall.
    let left = thigh.at([-1., 0., 0.]);
    let right = thigh.at([1., 0., 0.]);
    let centre = seat.at([0., 0., -1.]).between(&seat.at([0., 0., 1.]), 0.5);
    let width = seat.perimeter();
    let requested = g.pleats.unwrap_or(if pleated { 18 } else { 0 }) as usize;
    // Each knife return takes two 4 mm folds and a flat between them.
    let count = requested.min((width / (0.012 * u)) as usize);
    if count < requested { eprintln!("skirt: fitted {count} of {requested} pleats to the measured hip"); }
    let folds = count.checked_mul(5).ok_or(crate::Error::Budget("skirt pleats"))?;
    let per = if count == 0 { columns } else { 5 * columns.div_ceil(folds) };
    let n = per.checked_mul(count.max(1)).ok_or(crate::Error::Budget("skirt columns"))?;
    let vertices = n.checked_mul(drops.len()).ok_or(crate::Error::Budget("skirt pattern"))?;
    let needed = vertices.saturating_mul(std::mem::size_of::<Drape>() + 2 * std::mem::size_of::<f64>());
    if needed > limits.mesh.max_bytes {
        return Err(crate::Error::WorkingBytes { what: "skirt drape", needed, limit: limits.mesh.max_bytes });
    }
    let mut pattern = Vec::with_capacity(vertices);
    for (&d, section) in drops.iter().zip(sections) {
        let y = f.waistband - d;
        let Some(section) = section else { return Ok(()) };
        let open = smooth01(0.032 * u, 0.202 * u, d);
        let swing = smooth01(f.hip + 0.022 * u, hem, y);
        let drop = (f.hip - y) / (f.hip - knee).max(0.001 * u);
        let released = smooth01(0., 0.43, drop) * (1. - 0.34 * smooth01(0.95, 1.4, drop));
        let calf = smooth01(0.78, 1.06, drop);
        let pitch = width / count.max(1) as f64;
        let pleat = if count > 0 { open * (pitch * 0.48).min(0.031 * u) } else { 0. };
        for k in 0..n {
            // Each return folds back under its leading edge. At the
            // waistband all five landmarks are laid flat in pattern order.
            let (fold, relief, stain) = if count > 0 {
                let profile = [(0., 0., 0.49), (0.22, 0.37, 0.80), (0.70, 0.94, 1.),
                    (0.78, 1., 0.96), (0.65, 0.12, 0.29), (1., 0., 0.49)];
                let phase = (k % per) as f64 / per as f64;
                let index = (phase * 5.) as usize;
                let t = phase * 5. - index as f64;
                let (a, b) = (profile[index], profile[index + 1]);
                let shift = (mix(a.0, b.0, t) - phase) * open * (0.079 * u / pitch).min(1.);
                (shift / count as f64, mix(a.1, b.1, t), mix(a.2, b.2, t))
            } else { (0., 0., 1.) };
            let angle = TAU * (k as f64 / n as f64 + fold);
            let (s, c) = angle.psin_cos();
            let dir = [s, 0., -c];
            let mut anchor = section.at(dir);
            let hip = seat.at(dir);
            let room = (0.008 + g.ease * if g.ease < 0. { 0.005 } else { 0.026 }) * u;
            let floor = 0.003 * u;
            let front = c.max(0.);
            let train = calf * c.min(0.).powi(2);
            if pleated {
                // A raised knee carries the front panel. The rear remains
                // closer to the seat instead of catching on the other leg.
                let support = wmix(&left.w, &right.w, smooth01(-0.64, 0.64, s));
                let held = 0.20 + 0.095 * smooth01(0.35, 1.05, drop) + 0.061 * train;
                let hang = wmix(&support, &centre.w, mix(held, 0.055, front * front));
                // Lift the rear fold with the retreating calf as it bends.
                anchor.w = wmix(&anchor.w, &hang, released * (1. - 0.112 * train));
                // Keep the grain on the hip meridian as the contour centre
                // moves forward over the knees and back over the calves.
                let drift = sub(hip.p, anchor.p);
                let across = sub(drift, mul(dir, dot(drift, dir)));
                anchor.p[0] += across[0] * released;
                anchor.p[2] += across[2] * released;
                // Curve the lower back edge up over the calf.
                anchor.p[1] += 0.016 * u * train * smooth01(0.52, 1., swing);
            }
            // Give the back of a longer cut clearance for the heel lift.
            let flare = if pleated { 0.061 + 0.035 * c * c + 0.048 * front * front + 0.034 * train } else { -0.024 };
            let line = dot(sub(hip.p, anchor.p), dir) + (flare + 0.047 * g.ease) * u * swing;
            let preferred = room + line.max(0.) * smooth01(f.hip + 0.033 * u, f.hip - 0.046 * u, y);
            let ripple = 0.004 * u * swing * (5. * angle + 0.8 * (3. * angle).psin()).psin();
            let ridge = pleat * relief + ripple + if d < 0.035 * u { 0.002 * u } else { 0. };
            let accent = if d == 0.005 * u || d == height - 0.006 * u { 0.24 } else { 0. };
            let shadow = 0.64 + 0.36 * smooth01(0.033 * u, 0.13 * u, d);
            let dye = mul(lerp3(g.color, g.accent_color, accent), mix(1., stain, open) * shadow);
            pattern.push(Drape { anchor, direction: dir, floor, preferred, ridge, dye });
        }
    }
    // Relax the envelope first. The knife returns are pressed into it after
    // fairing, so the bend constraint cannot erase the sharp fold.
    let mut offset: Vec<_> = pattern.iter().map(|p| p.preferred).collect();
    let mut next = offset.clone();
    for _ in 0..4 {
        for j in 1..drops.len() - 1 {
            for k in 0..n {
                let i = j * n + k;
                let pin = &pattern[i];
                let along = offset[i - n] + offset[i + n];
                let across = offset[j * n + (k + n - 1) % n] + offset[j * n + (k + 1) % n];
                next[i] = (0.39 * pin.preferred + 0.22 * along + 0.085 * across).max(pin.floor);
            }
        }
        std::mem::swap(&mut offset, &mut next);
    }
    let mut last = Vec::new();
    for (j, d) in drops.iter().enumerate() {
        let mut row = Vec::with_capacity(n);
        for k in 0..n {
            let i = j * n + k;
            let pin = &pattern[i];
            let mut p = add(pin.anchor.p, mul(pin.direction, (offset[i] + pin.ridge).max(pin.floor)));
            p[1] -= smooth01(0.7, 1., d / height) * 0.004 * u * (TAU * 3. * k as f64 / n as f64).psin();
            row.push(vertex(part, p, pin.anchor.w.clone(), pin.dye));
        }
        if j != 0 { strip(part, &last, &row, width * 16., drops[j - 1] * 16., d * 16., mat); }
        last = row;
    }
    for (i, &p) in body.positions.iter().enumerate() {
        if include(p) {
            let overlap = if pleated { 0.072 } else { 0.045 };
            let distance = (f.waistband - p[1]).min(p[1] - hem - overlap * u);
            covered[i] = covered[i].max(distance);
        }
    }
    Ok(())
}

fn outsole(part: &mut Part, row: &[u32], mat: u32) {
    // Bridge the underside across the foot so forefoot flex stays local.
    let n = row.len();
    for k in 0..n / 2 {
        let ids = [row[k], row[k + 1], row[n - k - 1], row[(n - k) % n]];
        let uv = ids.map(|i| { let p = part.positions[i as usize]; [p[0] * 16., p[2] * 16.] });
        if k != n / 2 - 1 { part.poly(ids[..3].to_vec(), uv[..3].to_vec(), mat); }
        if k != 0 { part.poly(vec![ids[0], ids[2], ids[3]], vec![uv[0], uv[2], uv[3]], mat); }
    }
}

struct Upper<'a> {
    rows: &'a [Vec<u32>],
    u: f64,
    mat: u32,
}

impl Upper<'_> {
    /// Sample the actual diagonal used by strip, including its binding.
    /// The sharp turn from instep to shaft needs the local surface normal.
    fn anchor(&self, part: &Part, row: f64, angle: f64, lift: f64) -> (Anchor, V) {
        let n = self.rows[0].len();
        let at = (angle / TAU).rem_euclid(1.) * n as f64;
        let (i, k) = (at as usize % n, (at as usize + 1) % n);
        let j = (row as usize).min(self.rows.len() - 2);
        let (lo, hi) = (&self.rows[j], &self.rows[j + 1]);
        let (x, y) = (at.fract(), row - j as f64);
        let (ids, s, t) = if x + y >= 1. {
            ([hi[i], hi[k], lo[k]], x + y - 1., 1. - y)
        } else {
            ([lo[i], hi[i], lo[k]], y, x)
        };
        let [a, b, c] = ids.map(|id| id as usize);
        let p = part.positions[a];
        let ab = sub(part.positions[b], p);
        let ac = sub(part.positions[c], p);
        let normal = norm(cross(ab, ac));
        let p = add(add(p, add(mul(ab, s), mul(ac, t))), mul(normal, lift * self.u));
        let w = wmix(&part.weights[a], &part.weights[b], s / (1. - t).max(1e-10));
        (Anchor { p, w: wmix(&w, &part.weights[c], t) }, normal)
    }

    fn piece(&self, part: &mut Part, nx: usize, ny: usize,
        sample: impl Fn(f64, f64) -> (f64, f64, f64, Color)) {
        patch(part, self.mat, nx, ny, |part, a, b| {
            let (row, angle, lift, dye) = sample(a, b);
            let (pin, n) = self.anchor(part, row, angle, lift);
            Some((pin, n, [angle * self.u, -row * 0.41], dye))
        });
    }

    fn finish(&self, part: &mut Part, g: &GarmentSpec, metal: u32) {
        let (dye, trim) = (g.color, g.accent_color);
        let n = self.rows[0].len();
        let boots = g.kind == "boots";
        if g.kind == "loafers" {
            self.piece(part, n / 3, 3, |a, b| {
                let edge = (PI * b).psin();
                (7.42 + b * 0.64, (2. * a - 1.) * 1.10, 0.002 + 0.002 * edge,
                    mul(lerp3(dye, trim, 0.41), 0.5 + 0.50 * edge))
            });
            return;
        }
        // A stitched toe cap turns into the quarter at the ball of the foot.
        let thread = lerp3(dye, trim, if boots { 0.23 } else { 0.48 });
        self.piece(part, n / 3, 1, |a, b| {
            let t = 2. * a - 1.;
            (6.70 - t * t * 0.64 + b * 0.062, t * 1.08, 0.002, thread)
        });
        for side in [-1., 1.] {
            if boots && self.rows.len() > 13 {
                let band = (self.rows.len() - 2) as f64;
                self.piece(part, 1, (self.rows.len() - 10) * if n == 16 { 1 } else { 4 }, |a, b| {
                    let row = mix(8.36, band, b);
                    let angle = boot_seam(row) + 0.055 + a * 0.031;
                    let stitch = 0.54 + 0.46 * (4. * PI * row).pcos();
                    (row, side * angle, 0.0019, lerp3(mul(dye, 0.64), thread, stitch))
                });
            } else if !boots {
                // Sweep the runner's reinforcement from the instep to the heel.
                self.piece(part, n / 3, 2, |a, b| {
                    let row = 7.59 - 1.10 * (a * PI).psin() + a * 0.72;
                    let width = 0.35 + (PI * a).psin() * 0.53;
                    (row + b * width, side * (0.78 + a * 1.98), 0.002, mul(trim, 0.64 + 0.36 * b))
                });
            }
        }
        // Padded tongue, paired eye stays and brass eyelets.
        self.piece(part, n / 4, 4, |a, b| {
            let middle = (PI * a).psin();
            (7. + 3. * b, (2. * a - 1.) * 0.57, 0.0015 + 0.001 * middle, mul(dye, 0.39 + 0.38 * middle))
        });
        for side in [-1., 1.] {
            self.piece(part, if n == 16 { 2 } else { 3 }, 4, |a, b| {
                let edge = (PI * a).psin();
                let leather = lerp3(dye, trim, if boots { 0.06 } else { 0.28 });
                (6.87 + b * 3.12, side * (0.42 + a * 0.39), 0.0023 + 0.0016 * edge, mul(leather, 0.38 + 0.65 * edge))
            });
            for j in 0..4 {
                let (pin, normal) = self.anchor(part, 7.12 + j as f64 * 0.85, side * 0.603, 0.005);
                rivet(part, metal, pin, normal, 0.0051 * self.u, mul(dye, 0.14), trim);
            }
        }
        // Run both diagonals between each pair. The upper lace clears
        // the lower cord at the crossing and both dive into their eyes.
        let cord = lerp3(dye, trim, if boots { 0.42 } else { 0.86 });
        for j in 0..3 {
            for crossed in [false, true] {
                self.piece(part, n / 4, if n == 16 { 1 } else { 2 }, |a, b| {
                    let t = if crossed { 1. - a } else { a };
                    let row = 7.12 + (j as f64 + t) * 0.85 + (b - 0.5) * 0.152;
                    let arch = (PI * t).psin();
                    let rise = 0.0048 + arch * if crossed { 0.0042 } else { 0.0015 };
                    let crest = if n == 16 { 0.71 } else { (PI * b).psin() };
                    (row, (2. * a - 1.) * 0.603, rise + crest * 0.0007, mul(cord, 0.46 + 0.54 * crest))
                });
            }
        }
    }
}

fn boot_seam(row: f64) -> f64 {
    0.94 + 0.22 * smooth01(9., 12., row) - 0.085 * smooth01(12., 15., row)
}

#[cfg(test)]
#[test]
fn lace_and_eyelet_follow_the_two_halves_of_a_warped_upper() {
    let mut part = Part::new("upper");
    let p = [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [1., 1., 1.]];
    for (i, point) in p.into_iter().enumerate() {
        part.vertex(point, crate::character_mesh::w1(i as u32));
    }
    let rows = [vec![0, 1], vec![2, 3]];
    let upper = Upper { rows: &rows, u: 1., mat: 0 };
    for (x, z) in [(0.25, 0.), (0.5, 0.), (0.75, 0.5)] {
        let (pin, normal) = upper.anchor(&part, x, PI * x, 0.004);
        let mut bind = [0.; 3];
        for w in pin.w { bind = add(bind, mul(p[w.joint as usize], w.weight)); }
        assert!(length(sub(bind, [x, x, z])) < 1e-10);
        assert!(length(sub(sub(pin.p, bind), mul(normal, 0.004))) < 1e-10);
        assert!(normal[2] < 0.);
    }
}

pub(super) fn shoes(part: &mut Part, f: &Measures, g: &GarmentSpec, lod: HumanoidLod, mat: u32,
    rubber: u32, metal: u32, body: &Part, covered: &mut [f64]) {
    let n = match lod { HumanoidLod::Game => 16, HumanoidLod::Medium => 28,
        HumanoidLod::High => 32, HumanoidLod::Studio => 36 };
    let (u, dye, trim) = (f.u, g.color, g.accent_color);
    let kind = g.kind.as_str();
    let sneaker = kind == "sneakers";
    let boots = kind == "boots";
    let heeled = kind == "heels";
    let loafer = kind == "loafers";
    let thickness = u * if sneaker { 0.021 } else if boots { 0.018 } else { 0.009 };
    let rubber_dye: Color = if sneaker { [0.79, 0.75, 0.66] } else { [0.026, 0.019, 0.018] };
    let room = u * (if sneaker { 0.011 } else if boots { 0.012 } else { 0.007 } + 0.004 * g.ease);
    for s in 0..2 {
        let [_, _, ankle, toe] = f.legs[s];
        let axis = norm([toe[0] - ankle[0], 0., toe[2] - ankle[2]]);
        let lateral = [-axis[2], 0., axis[0]];
        let same_side = |p| side(p) == s;
        let mut points = Vec::new();
        for (i, &p) in body.positions.iter().enumerate() {
            if same_side(p) && p[1] < ankle[1] + 0.016 * u {
                points.push(Anchor { p: [p[0], 0., p[2]], w: body.weights[i].clone() });
            }
        }
        let Some(sole) = Contour::hull(points) else { continue };
        let circumference = sole.perimeter();
        let throat = ankle[1] + u * if heeled { 0.042 } else if loafer { 0.012 } else { 0.031 };
        let top = if boots { throat + u * mix(0.072, 0.267, g.hem.unwrap_or(0.38)) } else { throat };
        let shaft = [(0.12, 0.018), (0.22, 0.024), (0.39, 0.018), (0.81, 0.021), (0.85, 0.024), (1., 0.024)];
        let mut heights = vec![throat];
        if boots { heights.extend(shaft.iter().map(|&(t, _)| mix(throat, top, t))); }
        let sections = Contour::slices(body, &heights, same_side);
        let Some(ankle_cut) = &sections[0] else { continue };
        let mut grid = vec![Vec::with_capacity(n); 11];
        for k in 0..n {
            let (sin, cos) = (TAU * k as f64 / n as f64).psin_cos();
            let radial = add(mul(axis, cos), mul(lateral, sin));
            let ray = norm(add(mul(axis, cos), mul(lateral, sin * 0.42)));
            // The heel counter and outsole sit on the foot, even when
            // the last was measured from skin blending into the calf.
            let mut foot = sole.at(ray);
            let joint = 15 + s as u32 * 4;
            let flex = foot.w.iter().find(|w| w.joint == joint + 1).map_or(0., |w| w.weight);
            foot.w = wmix(&crate::character_mesh::w1(joint), &crate::character_mesh::w1(joint + 1), flex);
            let throat_point = ankle_cut.at(radial);
            let along = dot(sub(foot.p, ankle), axis);
            let ball = dot(sub(toe, ankle), axis).max(0.06 * u);
            let heel = smooth01(ball, 0., along);
            let toe_spring = smooth01(ball * 0.95, ball * 1.55, along);
            let lift = (toe_spring * 0.011 + if heeled { heel * 0.053 } else { 0. }) * u;
            let turn = if heeled { toe_spring * 0.019 * u } else { 0. };
            let medial = if s == 0 { sin } else { -sin };
            let arch = 0.008 * u * medial.max(0.) * (PI * (along / ball).clamp(0., 1.)).psin();
            let toe_box = add(foot.p, mul(radial, room + turn - arch));
            let tongue = add(throat_point.p, mul(radial, room + if boots { 0.007 * u } else { 0. }));
            let high = lift + thickness + 0.019 * u;
            let cap = smooth01(-0.15, 0.65, cos);
            let band_dye = if sneaker { lerp3(dye, trim, 0.10) } else { mul(dye, 0.69) };
            for (j, row) in grid.iter_mut().enumerate() {
                let (t, y, extra, mut color) = match j {
                    0 => (0., lift, -0.003, mul(rubber_dye, if sneaker { 0.24 } else { 0.57 })),
                    1 => (0., lift + 0.003 * u, 0.001, mul(rubber_dye, 0.74)),
                    2 => (0., lift + thickness * 0.86, 0.0015, rubber_dye),
                    3 => (0., lift + thickness, 0.0007, lerp3(rubber_dye, trim, 0.24)),
                    4 => (0., lift + thickness + 0.002 * u, -0.002, mul(dye, 0.79)),
                    5 => (0., high, -0.001, dye),
                    6 => (0.08, mix(high, throat, 0.19), 0.0003, lerp3(band_dye, dye, cap)),
                    7 => (0.26, mix(high, throat, 0.31), 0., lerp3(dye, band_dye, cap)),
                    8 => (0.53, mix(high, throat, 0.53), 0., dye),
                    9 => (0.80, mix(high, throat, 0.77), 0.001, band_dye),
                    _ => (1., throat, 0., dye),
                };
                let mut p = add(lerp3(toe_box, tongue, t), mul(radial, extra * u));
                if (boots || sneaker) && j > 3 {
                    let quarter = smooth01(0.52, 0.29, cos) * smooth01(-0.91, -0.65, cos);
                    let rise = smooth01(4., 7., j as f64);
                    let contrast = if boots { 0.31 } else { 0.19 };
                    color = mul(color, 1. - contrast * quarter * rise);
                    p = add(p, mul(radial, 0.002 * u * quarter * rise));
                }
                p[1] = y;
                let weight = wmix(&foot.w, &throat_point.w, t);
                row.push(vertex(part, p, weight, color));
            }
        }
        outsole(part, &grid[0], rubber);
        for j in 1..grid.len() {
            let v = -0.27 * j as f64;
            strip(part, &grid[j], &grid[j - 1], circumference * 16., v, v + 0.27, if j < 4 { rubber } else { mat });
        }
        if boots {
            let mut last_y = throat;
            for ((t, flare), section) in shaft.into_iter().zip(&sections[1..]) {
                let y = mix(throat, top, t);
                let Some(section) = section else { continue };
                let mut row = Vec::with_capacity(n);
                for k in 0..n {
                    let (sn, cs) = (TAU * k as f64 / n as f64).psin_cos();
                    let radial = add(mul(axis, cs), mul(lateral, sn));
                    let skin = section.at(radial);
                    let angle = sn.abs().patan2(cs);
                    let offset = angle - boot_seam(grid.len() as f64);
                    let quarter = smooth01(-0.12, 0.13, offset) * smooth01(2.62, 2.39, angle);
                    let crease = 0.0031 * (4. * sn + 12. * t).psin() * smooth01(0.85, 0.15, t);
                    let allowance = (flare + crease + 0.005 * g.ease + 0.002 * quarter) * u;
                    let color = if cs < -0.97 || t >= 0.85 {
                        lerp3(dye, trim, if t == 0.85 { 0.23 } else { 0.08 })
                    } else { mul(dye, 1. - 0.33 * quarter - 0.24 * smooth01(0.14, 0., offset.abs())) };
                    row.push(vertex(part, add(skin.p, mul(radial, allowance)), skin.w, color));
                }
                strip(part, &row, grid.last().unwrap(), circumference * 9., -16. * y, -16. * last_y, mat);
                grid.push(row);
                last_y = y;
            }
        }
        if let Some(Some(section)) = sections.last() {
            let mut inside = Vec::with_capacity(n);
            for k in 0..n {
                let (sn, cs) = (TAU * k as f64 / n as f64).psin_cos();
                let radial = add(mul(axis, cs), mul(lateral, sn));
                let pin = section.at(radial);
                let mut p = sub(pin.p, mul(radial, 0.002 * u));
                p[1] -= 0.007 * u;
                inside.push(vertex(part, p, pin.w, mul(dye, 0.36)));
            }
            strip(part, &inside, grid.last().unwrap(), circumference * 9., 0., 0.19, mat);
        }
        for (i, &p) in body.positions.iter().enumerate() {
            if same_side(p) { covered[i] = covered[i].max(top - p[1]); }
        }
        if heeled {
            let mut base = Vec::<u32>::new();
            let profile = [(0., 0.012, rubber_dye), (0.032, 0.014, dye), (0.057, 0.030, dye)];
            for (j, (rise, radius, color)) in profile.into_iter().enumerate() {
                let mut row = Vec::<u32>::with_capacity(12);
                for k in 0..12 {
                    let (sn, cs) = (TAU * k as f64 / 12.).psin_cos();
                    let radial = add(mul(axis, cs), mul(lateral, sn));
                    let mut p = add(ankle, mul(radial, radius * u));
                    p[1] = rise * u;
                    let pin = ankle_cut.at(radial);
                    row.push(vertex(part, p, pin.w, color));
                }
                if j == 0 { outsole(part, &row, rubber); }
                else { strip(part, &row, &base, 1.9, 0., 0.6, mat); }
                base = row;
            }
            continue;
        }
        Upper { rows: &grid, u, mat }.finish(part, g, metal);
    }
}
