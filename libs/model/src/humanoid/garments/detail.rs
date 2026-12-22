//! Project flat pocket, facing and lapel pieces onto the relaxed panels.
//! A small row index keeps each probe local to one horizontal slice.
#![forbid(unsafe_code)]

use super::*;
use panels::Pattern;

pub(super) struct Front {
    rows: Vec<Vec<[usize; 3]>>,
    bottom: f64,
    step: f64,
}

impl Front {
    pub fn new(part: &Part) -> Self { Self::select(part, |_| true) }

    pub(super) fn select(part: &Part, visible: impl Fn(usize) -> bool) -> Self {
        let bottom = part.positions.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
        let top = part.positions.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
        let count = (part.polys.len() as f64).sqrt().ceil() as usize;
        let step = (top - bottom).max(1e-6) / count as f64;
        let mut rows = vec![Vec::new(); count + 1];
        for poly in &part.polys {
            let v = &poly.vertices;
            let ids = [v[0], v[1], v[2]].map(|i| i as usize);
            if !ids.iter().all(|&id| visible(id)) { continue; }
            let bins = ids.map(|i| ((part.positions[i][1] - bottom) / step) as usize);
            let lo = bins[0].min(bins[1]).min(bins[2]);
            let hi = bins[0].max(bins[1]).max(bins[2]);
            if let Some(range) = rows.get_mut(lo..=hi) {
                for row in range { row.push(ids); }
            }
        }
        Self { rows, bottom, step }
    }

    pub fn trace(&self, part: &Part, x: f64, y: f64, dir: f64) -> Option<Anchor> {
        self.project(part, [x, y, 0.], [0., 0., dir])
    }

    fn project(&self, part: &Part, origin: V, axis: V) -> Option<Anchor> {
        let across = [-axis[2], 0., axis[0]];
        let (x, y) = (dot(origin, across), origin[1]);
        let mut closest = f64::NEG_INFINITY;
        let mut weights = None;
        for &[a, b, c] in self.rows.get(((y - self.bottom) / self.step) as usize)? {
            let p = part.positions[a];
            let q = part.positions[b];
            let r = part.positions[c];
            let [l, m, n] = [p, q, r].map(|v| dot(v, across));
            if x < l.min(m).min(n) || x > l.max(m).max(n) { continue; }
            let e = sub(q, p);
            let f = sub(r, p);
            let det = (m - l) * f[1] - e[1] * (n - l);
            if det.abs() < 1e-14 { continue; }
            let s = ((x - l) * f[1] - (y - p[1]) * (n - l)) / det;
            let t = ((y - p[1]) * (m - l) - (x - l) * e[1]) / det;
            if s < -1e-9 || t < -1e-9 || s + t > 1. + 1e-9 { continue; }
            let z = dot(add(sub(p, origin), add(mul(e, s), mul(f, t))), axis);
            // A neckline ray can miss the front panel but hit the back.
            if z >= 0. && z > closest {
                closest = z;
                weights = Some((a, b, c, s, t));
            }
        }
        let (a, b, c, s, t) = weights?;
        let w = wmix(&part.weights[a], &part.weights[b], s / (1. - t).max(1e-10));
        Some(Anchor { p: add(origin, mul(axis, closest)), w: wmix(&w, &part.weights[c], t) })
    }

    /// Upper bound of the fitted front panel at this horizontal station.
    fn neckline(&self, part: &Part, x: f64) -> Option<f64> {
        let mut high = f64::NEG_INFINITY;
        for (i, row) in self.rows.iter().enumerate().rev() {
            if high > self.bottom + (i + 1) as f64 * self.step { break; }
            for ids in row {
                for k in 0..3 {
                    let p = part.positions[ids[k]];
                    let q = part.positions[ids[(k + 1) % 3]];
                    if x < p[0].min(q[0]) || x > p[0].max(q[0]) || p[0] == q[0] { continue; }
                    let point = lerp3(p, q, (x - p[0]) / (q[0] - p[0]));
                    if point[2] < 0. { high = high.max(point[1]); }
                }
            }
        }
        high.is_finite().then_some(high)
    }

    pub(super) fn patch(&self, part: &mut Part, mat: u32, dir: f64, nx: usize, ny: usize,
        sample: impl Fn(f64, f64) -> (f64, f64, f64, Color)) {
        patch(part, mat, nx, ny, |part, a, b| {
            let (x, y, depth, dye) = sample(a, b);
            let mut pin = self.trace(part, x, y, dir)?;
            pin.p[2] += dir * depth;
            Some((pin, [0., 0., dir], [16. * x, -16. * y], dye))
        });
    }

    pub(super) fn button(&self, part: &mut Part, mat: u32, x: f64, y: f64, size: f64, dye: Color) {
        let Some(mut pin) = self.trace(part, x, y, -1.) else { return };
        pin.p[2] -= size * 0.95;
        rivet(part, mat, pin, [0., 0., -1.], size, dye, mul(dye, 0.73));
    }

    fn cargo(&self, part: &mut Part, pattern: &Pattern<'_>, sign: f64, mat: u32, metal: u32) {
        let (g, f) = (pattern.g, pattern.fit);
        let u = f.u;
        let [hip, knee, _, _] = f.legs[usize::from(sign > 0.)];
        let axis = [0.8 * sign, 0., -0.6];
        let across = [0.6 * sign, 0., 0.8];
        let centre = |drop: f64| lerp3(hip, knee, drop * u / (hip[1] - knee[1]).max(1e-6));
        let Some(pin) = self.project(part, centre(0.244), axis) else { return };
        let radius = length(sub(pin.p, centre(0.244)));
        let half = (radius * 0.69).min(0.063 * u);
        let opening = |a: f64| 0.036 + (PI * a).psin() * 0.010;
        // The side gussets fold in under the snap flap.
        for flap in [false, true] {
            let (across_count, rows) = if f.lod == HumanoidLod::Game { (6, if flap { 2 } else { 4 }) }
                else { (8, if flap { 3 } else { 7 }) };
            patch(part, mat, across_count, rows, |part, a, b| {
                let offset = half * (2. * a - 1.);
                let drop = 0.171 + b * if flap { opening(a) } else { 0.141 };
                let mut pin = self.project(part, add(centre(drop), mul(across, offset)), axis)?;
                let edge = (2. * a - 1.).abs();
                let fold = smooth01(0., 0.23, edge) * smooth01(1., 0.67, edge);
                let (rise, color) = if flap {
                    let shadow = if b == 1. || edge == 1. { 0.27 } else { 0.95 };
                    (0.012 + b * 0.012, mul(lerp3(g.color, g.accent_color, 0.28), shadow))
                } else {
                    let tension = (PI * b).psin() * fold;
                    let tone = if b < 0.33 || b == 1. { 0.26 } else { 0.43 + 0.52 * fold };
                    (0.003 + 0.016 * tension, mul(g.color, tone))
                };
                pin.p = add(pin.p, mul(axis, rise * u));
                Some((pin, axis, [16. * offset, 16. * drop * u], color))
            });
        }
        if let Some(mut pin) = self.project(part, centre(0.199), axis) {
            pin.p = add(pin.p, mul(axis, 0.023 * u));
            rivet(part, metal, pin, axis, 0.0065 * u, g.accent_color, mul(g.color, 0.3));
        }
    }
}

pub(super) fn finish(part: &mut Part, surface: &Front, pattern: &Pattern<'_>, mat: u32, swatches: &mut Swatches<'_>) -> Result<()> {
    let (f, g) = (pattern.fit, pattern.g);
    let kind = g.kind.as_str();
    if matches!(kind, "tank" | "mockneck" | "bodysuit" | "leggings" | "sweater" | "foldover_sweater") { return Ok(()); }
    let (u, sh, hem) = (f.u, f.shoulder, pattern.hem);
    let (base, trim) = (g.color, g.accent_color);
    let chest = f.arms[1][0][0].abs();
    if pattern.bottom {
        let waist = f.waistband;
        for sign in [-1., 1.] {
            let hip = f.legs[usize::from(sign > 0.)][0][0].abs();
            let top = waist - 0.039 * u;
            // Slanted welt and turned belt loop on each hip.
            surface.patch(part, mat, -1., 2, 6, |a, b| {
                let x = hip * mix(0.94, 1.48, b) + (a - 0.5) * 0.009 * u;
                (sign * x, top - b * 0.087 * u, 0.003 * u, mul(base, 0.58 + a * 0.42))
            });
            surface.patch(part, mat, -1., 2, 3, |a, b| {
                let x = hip * 0.64 + (a - 0.5) * 0.015 * u;
                (sign * x, waist - (0.002 + b * 0.046) * u, 0.005 * u, base)
            });
            if kind == "cargo" {
                surface.cargo(part, pattern, sign, mat, swatches.get(Fabric::Metal)?);
            } else if matches!(kind, "jeans" | "overalls") {
                let steps = if f.lod == HumanoidLod::Game { 4 } else { 6 };
                surface.patch(part, mat, 1., steps, steps, |a, b| {
                    let x = hip + (a - 0.5) * 0.092 * u;
                    let drop = b * (0.091 + 0.019 * (1. - (2. * a - 1.).abs()));
                    (sign * x, f.hip + (0.029 - drop) * u, 0.004 * u, mul(base, 0.87 + b * 0.13))
                });
            }
        }
        surface.patch(part, mat, -1., 2, 8, |a, b| {
            ((a - 0.28) * 0.022 * u, waist - (0.003 + b * 0.155) * u, 0.005 * u, mul(base, 0.76 + 0.24 * a))
        });
        surface.button(part, swatches.get(Fabric::Metal)?, 0., waist - 0.018 * u, 0.008 * u, trim);
        return Ok(());
    }

    match kind {
        "hoodie" => {
            // Doubled hood pooled across the back and the kangaroo pocket.
            surface.patch(part, mat, 1., 16, 11, |a, b| {
                let t = 2. * a - 1.;
                let fullness = (PI * a).psin() * (PI * b).psin();
                let x = 0.78 * chest * t * (1. - 0.44 * b * b);
                let y = sh + (0.047 - t.abs() * 0.051 - (0.236 - t * t * 0.070) * b) * u;
                let rise = 0.007 + fullness * (0.070 + 0.016 * (b * 12. + t * t * 7.).psin());
                (x, y, rise * u, mul(base, 0.80 + 0.19 * fullness))
            });
            let width = |b: f64| (0.074 + 0.056 * smooth01(0., 0.77, b)) * u;
            let drop = |b: f64| hem + (0.213 - b * 0.143) * u;
            surface.patch(part, mat, -1., 12, 9, |a, b| {
                let x = (2. * a - 1.) * width(b);
                let fullness = (PI * a).psin() * (PI * b).psin();
                let shade = if a == 0. || a == 1. || b == 1. { 0.24 } else if b == 0. { 0.45 } else { 0.71 + 0.27 * fullness };
                (x, drop(b), (0.005 + 0.017 * fullness) * u, mul(base, shade))
            });
            for sign in [-1., 1.] {
                // A folded facing on either hand opening catches the light.
                surface.patch(part, mat, -1., 3, 8, |a, b| {
                    let t = 0.029 + b * 0.734;
                    let x = width(t) + (a - 0.81) * 0.019 * u;
                    let rim = (PI * a).psin();
                    let color = if a == 1. { mul(base, 0.12) } else { lerp3(base, trim, 0.09 * rim) };
                    (sign * x, drop(t), (0.010 + 0.004 * rim) * u, color)
                });
                // Follow the measured opening as the hood rolls over the
                // collarbone. The eye and drawcord share one fastening point.
                let x = |a: f64| sign * (0.006 + 0.114 * a) * u;
                let neckline: [f64; 9] = std::array::from_fn(|i|
                    surface.neckline(part, x(i as f64 / 8.)).unwrap_or(sh) - 0.003 * u);
                surface.patch(part, mat, -1., 8, 4, |a, b| {
                    let y = neckline[(a * 8.) as usize] - b * u * (0.029 + 0.017 * (PI * a).psin());
                    let roll = (PI * a).psin() * (PI * b).psin();
                    (x(a), y, (0.003 + 0.016 * roll) * u, mul(base, 0.45 + 0.51 * roll))
                });
                let eye = x(0.375);
                let top = neckline[3] - 0.022 * u;
                if let Some(mut pin) = surface.trace(part, eye, top, -1.) {
                    pin.p[2] -= 0.021 * u;
                    rivet(part, swatches.get(Fabric::Metal)?, pin, [0., 0., -1.], 0.007 * u, mul(base, 0.14), trim);
                }
                surface.patch(part, mat, -1., 3, 15, |a, b| {
                    let x = eye + sign * (-0.019 * (b * 3.8).psin() + (a - 0.5) * 0.007) * u;
                    let curve = (PI * a).psin();
                    let dye = if b > 0.93 { mul(base, 0.34) } else { mul(trim, 0.54 + 0.46 * curve) };
                    let loft = 0.009 + 0.013 * smooth01(0.28, 0., b) + 0.003 * curve;
                    (x, top - (0.186 + sign * 0.012) * b * u, loft * u, dye)
                });
            }
        }
        "jacket" | "blazer" | "shirt" => {
            let blazer = kind == "blazer";
            let shirt = kind == "shirt";
            let edge = pattern.lapel_end();
            if !g.open && !shirt {
                let lining = lerp3(base, [0.65, 0.61, 0.55], if blazer { 0.93 } else { 0.20 });
                surface.patch(part, mat, -1., 8, 14, |a, b| {
                    let x = (2. * a - 1.) * mix(0.073, 0.008, b) * u;
                    let arc = (2. * a - 1.).powi(2);
                    let y = mix(sh + (-0.014 + 0.036 * arc) * u, edge, b);
                    let shadow = if b == 0. { 0.46 } else { 1. - 0.47 * arc };
                    (x, y, 0.004 * u, mul(lining, shadow))
                });
            }
            if !g.open {
                let zipped = kind == "jacket";
                let rows = if f.lod == HumanoidLod::Game { 12 } else { 20 };
                surface.patch(part, mat, -1., 2, rows, |a, b| {
                    let x = (a - 0.5) * if zipped { 0.011 } else { 0.026 };
                    let dye = if zipped { if a == 0.5 { trim } else { mul(base, 0.24) } } else { mul(base, 0.45 + 0.55 * a) };
                    (x * u, mix(edge, hem + 0.004 * u, b), 0.004 * u, dye)
                });
            }
            for sign in [-1., 1.] {
                // The outer fold follows the cut edge and rolls back
                // towards the shoulder. The higher notch turns the collar.
                let breadth = if shirt { 0.032 } else { 0.049 };
                let collar = |a| pattern.opening(sh + 0.022 * u).max(0.048 * u) + (0.003 + (breadth * 0.61 + 0.006) * a) * u;
                let neckline: [f64; 5] = std::array::from_fn(|i| {
                    let a = i as f64 / 4.;
                    surface.neckline(part, sign * collar(a)).unwrap_or(sh).min(sh + 0.026 * u) - (0.006 + 0.014 * a) * u
                });
                surface.patch(part, mat, -1., 4, 8, |a, b| {
                    let notch = if !shirt && b == 0.25 { 0.016 } else { 0. };
                    let flare = 1. - (b * 1.55 - 0.55).abs();
                    let y = mix(neckline[(a * 4.) as usize], edge, b);
                    let edge = (0.006 + breadth * flare - notch) * a * u;
                    let inner = if g.open || shirt { pattern.opening(y) + 0.005 * u } else { mix(0.048, 0.002, b) * u };
                    let x = sign * mix(collar(a), inner + edge, smooth01(0., 0.37, b));
                    let lapel = lerp3(base, trim, if shirt { 0.035 } else { 0.075 });
                    let roll = (PI * a).psin();
                    let tone = if a == 1. || a == 0. { 0.65 } else { 0.82 + 0.18 * roll };
                    let turnover = (PI * b).psin();
                    (x, y, (0.002 + turnover * (0.009 - 0.008 * a + 0.005 * roll)) * u, mul(lapel, tone))
                });
                if g.open {
                    surface.patch(part, mat, -1., 2, 12, |a, b| {
                        let y = mix(edge, hem + 0.006 * u, b);
                        let x = sign * (pattern.opening(y) + u * (0.003 + a * 0.014));
                        let color = if a == 0. { mul(base, 0.45) } else { lerp3(base, trim, 0.071) };
                        (x, y, (0.006 - 0.003 * a) * u, color)
                    });
                }
                if shirt { continue; }
                surface.patch(part, mat, -1., 6, 2, |a, b| {
                    let x = sign * (0.047 + 0.081 * a) * u;
                    let drop = if blazer { 0.016 } else { 0.064 };
                    (x, hem + (0.145 - a * drop - b * 0.021) * u, 0.007 * u, mul(base, 1. - b * 0.70))
                });
            }
            let metal = swatches.get(Fabric::Metal)?;
            let n = if shirt { 5 } else if blazer { 2 } else { 1 };
            for i in 0..n {
                let y = mix(edge, hem + 0.059 * u, (i as f64 + 0.22) / n as f64);
                let x = if g.open { pattern.opening(y) + 0.012 * u } else { 0. };
                surface.button(part, metal, x, y, if shirt { 0.006 } else { 0.009 } * u, trim);
            }
        }
        "gi" => {
            for sign in [-1., 1.] {
                surface.patch(part, mat, -1., 4, 14, |a, b| {
                    let x = sign * (mix(0.073, -0.035, b) + (a - 0.5) * 0.043) * u;
                    let y = mix(sh + 0.018 * u, f.waistband, b);
                    let edge = (a * PI).psin();
                    let rise = 0.004 + 0.005 * edge + b * (sign + 1.) * 0.003;
                    (x, y, rise * u, mul(base, 0.52 + edge * 0.46))
                });
            }
        }
        "armor" => {
            let metal = swatches.get(Fabric::Metal)?;
            // Bevel the plate against the torso and split its lower edge
            // into smaller articulated lames above the waist.
            for i in 0..3 {
                surface.patch(part, metal, -1., 10, if i == 0 { 6 } else { 3 }, |a, b| {
                    let x = 2. * a - 1.;
                    let edge = smooth01(1., 0.74, x.abs()) * smooth01(0., 0.32, b) * smooth01(1., 0.68, b);
                    let drop = if i == 0 { b * 0.145 } else { 0.149 + 0.048 * (i - 1) as f64 + b * 0.043 };
                    let y = sh - (0.068 + drop - 0.019 * x.abs() + 0.013 * x.powi(4)) * u;
                    let color = if i == 0 { trim } else { lerp3(base, trim, 0.33) };
                    (x * chest * (0.71 - drop * 0.39), y, (0.006 + 0.012 * edge) * u, mul(color, 0.51 + 0.49 * edge))
                });
            }
        }
        "tactical_vest" => {
            for sign in [-1., 1.] {
                for row in 0..4 {
                    surface.patch(part, mat, -1., 8, 3, |a, b| {
                        let x = sign * mix(0.009 * u, chest * (0.74 - row as f64 * 0.029), a);
                        let y = sh - (0.100 + row as f64 * 0.058 + b * 0.039) * u;
                        let rib = 0.004 * (a * 4. * PI).psin().abs();
                        let edge = if b == 1. { 0.39 } else if b == 0. { 0.71 } else { 1. };
                        (x, y, (0.007 + rib) * u, mul(lerp3(base, trim, 0.091), edge))
                    });
                }
            }
        }
        "tshirt" => {
            surface.patch(part, mat, -1., 6, 5, |a, b| {
                let x = -chest * 0.48 + 0.083 * (a - 0.5) * u;
                let y = sh - (0.110 + b * (0.091 - 0.012 * (a * 2. - 1.).abs())) * u;
                (x, y, 0.004 * u, lerp3(base, trim, if b == 0. { 0.16 } else { 0.025 }))
            });
        }
        _ => {}
    }
    Ok(())
}
