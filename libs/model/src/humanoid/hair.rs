//! Scalp guides, layered locks and fine flyaways. Each guide is swept
//! with a transported ribbon frame, a tapered tip and a strand normal map.
#![forbid(unsafe_code)]

use super::anatomy::{bell, join, tint, tip};
use super::face::Head;
use super::params::{HairSpec, HumanoidLod, HumanoidSpec};
use super::skin::{channel, encode, noise, solid};
use crate::character_mesh::{mix, norm, smooth01, w1, wmix, Part, W};
use crate::transform::{add, cross, dot, lerp, mul, sub, Vector3 as V};
use crate::{mesh, SurfaceAlpha, SurfaceChannel, SurfaceMaterial};
use makepad_csg_math::portable::PortableFloat;
use std::collections::BTreeMap;
use std::f64::consts::{PI, TAU};

fn fibers() -> SurfaceMaterial {
    let mut mat = solid([1.; 3], 0.71);
    mat.double_sided = true;
    mat.shading = Some(makepad_gltf::GlbShading { rim: 0.009, ..Default::default() });
    mat.alpha = SurfaceAlpha::Mask;
    mat.alpha_cutoff = 0.41;
    mat.normal_scale = 0.65;
    let (w, h) = (128, 128);
    let mut color = Vec::new();
    let mut normals = Vec::new();
    for y in 0..h {
        let v = y as f64 / h as f64;
        for x in 0..w {
            let u = (x as f64 + 0.5) / w as f64;
            let phase = u * TAU * 10. + (TAU * v + u * 17.).psin() * 1.17;
            let fiber = 0.5 * (noise(x, 13) + noise(x / 4, 17));
            let density = 0.724 + 0.315 * phase.psin() + 0.577 * (fiber - 0.5)
                + 0.161 * (phase * 0.42 + 0.995 * v).psin();
            let edges = 1. - (2. * u - 1.).abs();
            let taper = smooth01(0.75, 1., v) * (1. - fiber) * 0.617;
            // Separate loose fibres at the margins. Keep the centre
            // dense so the colour below survives minification.
            let alpha = (1.25 * fiber + 0.167 + 0.29 * edges) * smooth01(0., 0.319, edges - taper);
            // Retain the pigment in cut-away texels. Linear filters
            // interpolate their RGB before testing the coverage threshold.
            color.extend(encode([density; 3], alpha.clamp(1. / 255., 1.)));
            let slope = (0.61 * phase.pcos() + 0.37 * (fiber - 0.5)) * 0.75;
            normals.extend([(128. + 126. * slope) as u8, 128, (128. + 126. * (1. - slope * slope).sqrt()) as u8, 255]);
        }
    }
    channel(&mut mat, SurfaceChannel::BaseColor, "filaments", w, h, color);
    channel(&mut mat, SurfaceChannel::Normal, "strand direction", w, h, normals);
    mat
}

/// The collision envelope uses the actual dressed shoulders. Each cell
/// records front and rear depths of the nearby pattern or skin.
#[derive(Default)]
struct Clearance(BTreeMap<(i32, i32), [f64; 2]>);
impl Clearance {
    fn new(head: &Head, parts: &[Part]) -> Self {
        let mut cells = BTreeMap::new();
        for part in parts {
            for &p in &part.positions {
                let [x, y, d] = head.local(p);
                if y > 32. || x.abs() > 269. || y < -580. { continue; }
                let (u, v) = ((x / 16.).floor() as i32, (y / 16.).floor() as i32);
                // Project the shoulder upward as well as outward. A raised
                // arm brings the yoke up beside the jaw in mid-stride.
                for i in u - 1..=u + 1 { for j in v - 1..=v + 4 {
                    let range = cells.entry((i, j)).or_insert([d, d]);
                    range[0] = range[0].min(d);
                    range[1] = range[1].max(d);
                }}
            }
        }
        Self(cells)
    }

    fn sample(&self, p: V, cell: impl Fn(Option<&[f64; 2]>) -> f64) -> f64 {
        let (x, y) = (p[0] / 16. - 0.5, p[1] / 16. - 0.5);
        let (i, j) = (x.floor() as i32, y.floor() as i32);
        let f = |row| mix(cell(self.0.get(&(i, row))), cell(self.0.get(&(i + 1, row))), x - i as f64);
        mix(f(j), f(j + 1), y - j as f64)
    }

    fn outside(&self, mut p: V, front: bool) -> V {
        if p[1] > 82. { return p; }
        let depth = self.sample(p, |range| range.map_or(p[2], |r| {
            if front { p[2].max(r[1] + 16.) } else { p[2].min(r[0] - 16.) }
        }));
        p[2] = mix(p[2], depth, smooth01(82., -27., p[1]));
        p
    }

    // Inside the contact band, carry the lock with the chest as it
    // counter-rotates against the head. Loose ends retain their inertia.
    fn contact(&self, p: V) -> f64 {
        if p[1] > 72. { return 0.; }
        let near = self.sample(p, |range| range.map_or(0., |r| {
            let gap = (p[2] - r[1]).max(r[0] - p[2]);
            smooth01(117., 29., gap)
        }));
        near * smooth01(72., -43., p[1])
    }
}

struct Groom<'a> {
    head: &'a Head,
    hair: &'a HairSpec,
    clearance: Clearance,
    mat: u32,
    scale: usize,
}

impl Groom<'_> {
    fn hairline(&self, angle: f64) -> f64 {
        let a = angle.abs().min(PI);
        let side = smooth01(0.52, 1.42, a);
        let peak = bell(angle, self.hair.part * 0.375, 0.27);
        let temple = bell(a, 1.177, 0.22);
        let ear = bell(a, 1.537, 0.377);
        168. - 4.1 * peak - 47. * side - 23. * temple + 13. * ear - 68. * smooth01(1.59, 2.62, a)
    }

    fn scalp(&self, angle: f64, y: f64, lift: f64) -> V {
        let (sn, cs) = angle.psin_cos();
        let [w, front, back] = self.head.section(y);
        let top = smooth01(159., 229., y);
        let depth = if cs > 0. { front * cs.ppowf(0.75 + 0.2 * top) } else { back * cs };
        let z = mix(depth, 0.5 * (front - back + cs * (front + back)), smooth01(204., 229., y));
        let radial = lift * (1. - top * top).max(0.).sqrt();
        [sn * (w + radial), y + top * lift, z + cs * radial]
    }

    fn cap_lift(&self, t: f64) -> f64 {
        let h = self.hair;
        let length = match h.style.as_str() {
            "buzz" | "undercut" => 2.68,
            "braids" | "ponytail" | "updo" => 6. + h.volume * 9. + (5. + 7. * h.volume) * smooth01(0.19, 0.81, t),
            _ => 6. + h.volume * 9.,
        };
        1.35 + length * smooth01(0., 0.39, t)
    }

    fn surface_lift(&self, a: f64, y: f64) -> f64 {
        let edge = self.hairline(a) + 1.8 * (a * 8.).psin();
        let rise = ((y - edge) / (229. - edge)).clamp(0., 1.);
        self.cap_lift(rise.pasin() * 2. / PI)
    }

    fn cap(&self, part: &mut Part, mat: u32) {
        let n = 48 + self.scale * 8;
        let mut last = Vec::new();
        let h = self.hair;
        for i in 0..=13 {
            let t = i as f64 / 14.;
            let mut row = Vec::new();
            for k in 0..n {
                let angle = PI - TAU * k as f64 / n as f64;
                let start = self.hairline(angle) + 1.8 * (angle * 8.).psin();
                let y = mix(start, 229., (t * PI / 2.).psin());
                let lift = self.cap_lift(t);
                let [x, y, d] = self.scalp(angle, y, lift);
                let value = 0.381 + 0.114 * noise(k as u32, 0) + 0.16 * t;
                row.push(tint(part, self.head.point(x, y, d), w1(4), mul(h.color, value)));
            }
            if i > 0 { join(part, &last, &row, mat, t - 1. / 14., t); }
            last = row;
        }
        let top = tint(part, self.head.point(0., 229. + self.cap_lift(1.), -6.5), w1(4), mul(h.color, 0.685));
        tip(part, &last, top, mat, 0.934);
    }

    fn weights(&self, p: V) -> W {
        let y = p[1];
        let collar = wmix(&w1(4), &w1(3), 0.21 * smooth01(102., -86., y));
        let flow = wmix(&w1(42), &w1(43), smooth01(-23., -219., y));
        let hanging = wmix(&collar, &flow, smooth01(100., -204., y) * 0.82);
        wmix(&hanging, &w1(2), self.clearance.contact(p) * 0.86)
    }

    fn ribbon(&self, part: &mut Part, seed: u32, steps: usize, width: f64, guide: impl Fn(f64) -> (V, V)) {
        let h = self.hair;
        let streak = noise(seed, 18) < h.streak_amount;
        let tinting = if streak {
            let highlight = h.streak_color.unwrap_or([0.48, 0.293, 0.126]);
            lerp(h.color, highlight, 0.312 + 0.384 * noise(seed, 19))
        } else { h.color };
        let tip = h.tip_color.unwrap_or_else(|| mul(h.color, 1.43));
        let end = if streak { lerp(tip, tinting, 0.53) } else { tip };
        let shade = 0.472 + 0.628 * noise(seed, 109);
        let samples: Vec<_> = (0..=steps).map(|k| {
            let (p, n) = guide(k as f64 / steps as f64);
            (self.head.point(p[0], p[1], p[2]), [n[0], n[1], -n[2]], p)
        }).collect();
        // A short hair ends near the root of a full lock. Dyeing its
        // very tip like a long strand paints stray streaks onto the scalp.
        let reach = samples.windows(2).map(|p| {
            let d = sub(p[1].0, p[0].0);
            dot(d, d).sqrt()
        }).sum::<f64>() / self.head.k;
        let dye = smooth01(21., 137., reach);
        let mut previous = [0; 3];
        let mut across = [0.; 3];
        let taper = 0.666 + 0.204 * noise(seed, 159);
        let columns = if width > 6.1 { 2 } else { 1 };
        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            let (p, normal, local) = samples[i];
            let tangent = norm(sub(samples[(i + 1).min(steps)].0, samples[i.saturating_sub(1)].0));
            let mut target = norm(cross(tangent, normal));
            if dot(across, target) < 0. { target = mul(target, -1.); }
            let carried = sub(across, mul(tangent, dot(across, tangent)));
            across = norm(lerp(carried, target, 0.565));
            let normal = norm(cross(across, tangent));
            let radius = width * self.head.k * 0.5 * (0.613 + 0.387 * smooth01(0., 0.24, t))
                * (1. - 0.957 * smooth01(taper, 1., t));
            let fade = smooth01(0., 0.554, t);
            let base = lerp(mul(h.color, 0.724), lerp(h.color, tinting, dye), fade);
            let c = lerp(base, end, dye * smooth01(0.26, 1., t));
            let w = self.weights(local);
            let mut row = [0; 3];
            for k in 0..=columns {
                let u = k as f64 / columns as f64;
                let a = 2. * u - 1.;
                let point = add(p, mul(add(mul(across, a), mul(normal, 0.129 * (1. - a * a))), radius));
                row[k] = tint(part, point, w.clone(), mul(c, shade * (1. - 0.128 * a.abs())));
                if i > 0 && k > 0 {
                    let low = (k - 1) as f64 / columns as f64;
                    let v = (i - 1) as f64 / steps as f64;
                    part.poly(vec![previous[k - 1], previous[k], row[k], row[k - 1]],
                        vec![[low, v], [u, v], [u, t], [low, t]], self.mat);
                }
            }
            previous = row;
        }
    }

    /// Guides begin at a sagittal part and fan across the cranial dome.
    /// The descending section separates into face-framing and rear locks.
    fn waves(&self, part: &mut Part) {
        let h = self.hair;
        let bob = h.style == "bob";
        let curl = h.style == "curly";
        let straight = h.style == "long_straight";
        let layers = 2 + self.scale / 2;
        let density = 17 + self.scale * 4 + if curl { 5 } else { 0 };
        let wave = if straight { 0.089 } else if bob { 0.243 } else if curl { 0.944 } else { 0.745 };
        let length = if bob { 108. + 82. * h.length } else if curl { 106. + h.length * 183. } else { 213. + 261. * h.length };
        for (side, (s, _)) in super::anatomy::SIDES.into_iter().enumerate() {
            for layer in 0..layers {
                let outside = layer + 1 == layers;
                let count = if layer == 0 { density * 2 / 3 } else if outside { density * 5 / 4 } else { density };
                let detail = if layer == 0 { self.scale / 2 } else { self.scale };
                let crown = 9 + detail * 2;
                let tail = if curl { 31 + detail * 6 } else if straight || bob { 10 + detail * 3 }
                    else { 15 + detail * 4 };
                let steps = crown + tail;
                for k in 0..count {
                    mesh::pace();
                    let seed = (side * 991 + layer * 139 + k) as u32 + 17;
                    let q = (k as f64 + 0.71 * noise(seed, 2)) / count as f64;
                    let alpha = layer as f64 / (layers - 1) as f64;
                    let ruffle = bell(q, 0., 0.412);
                    let fan = -h.part * s * ruffle;
                    let front = q < 0.148 + 0.039 * alpha + 0.055 * fan;
                    let angle = s * mix(0.911 + 0.062 * alpha - 0.104 * fan, PI + 0.042, q);
                    let split = h.part * (0.664 - 0.279 * q) + s * (0.093 * noise(seed, 59) - 0.058)
                        + 0.027 * (q * 27.1).psin();
                    let arc = mix(0.366 + 0.148 * noise(seed, 15), PI - 0.655, q);
                    let radial = (1. - split * split).sqrt();
                    let start = [split, arc.psin() * radial, arc.pcos() * radial];
                    let finish = [angle.psin(), -0.023, angle.pcos()];
                    let lift = (6.7 + (0.495 + 0.702 * alpha + 0.286 * fan) * (8.4 + 22.6 * h.volume))
                        * (0.858 + 0.247 * noise(seed, 3));
                    let phase = 7.94 * q + (if curl { 2.03 } else { 1.21 }) * noise(seed, 4) + 0.836 * s;
                    let span = length * (1. - 0.223 * alpha + 0.174 * (noise(seed, 6) - 0.5)
                        - 0.139 * bell(q, 0., 0.194) + 0.119 * fan);
                    let turns = if curl { 3.72 + h.wave * 1.231 } else { 1.71 + h.wave * 0.39 };
                    let width = (15.3 + 8.9 * noise(seed, 5)) * 22. / count as f64
                        * if noise(seed, 18) < h.streak_amount { 0.42 } else if outside { 0.781 } else { 1. };
                    let guide = |t: f64| {
                        let station = t * steps as f64;
                        let top = (station / crown as f64).min(1.);
                        let v = ((station - crown as f64) / tail as f64).max(0.);
                        // Turn into the fall with a vertical tangent at the
                        // temple. The longer side of the part sweeps lower.
                        let u = top * (2. - top);
                        let mut dir = lerp(start, finish, u);
                        dir[1] += (1.414 - 0.578 * ruffle - 0.51 * fan) * top * (1. - top);
                        let ray = norm(dir);
                        let a = ray[0].patan2(ray[2]);
                        let y = 138. + 90.984 * ray[1];
                        // Root each guide at the surface of the same cap.
                        // A buried root would leave a band of exposed cap
                        // down the parting, especially at the crown.
                        let root = self.surface_lift(a, y) + 0.42;
                        let dist = mix(root, lift, smooth01(0., 0.558, top))
                            + (4.72 + 9.16 * fan) * (PI * top).psin() * ruffle;
                        let mut p = self.scalp(a, y.min(228.99), dist);
                        let mut n = ray;
                        // Continue the same helical guide across the temple.
                        // Starting the lateral swing only below the hairline
                        // would introduce a kink at every lock's first bend.
                        let osc = (v * turns + 0.216 * top) * TAU + phase;
                        let amplitude = wave * (6.8 + 14.2 * h.wave) * smooth01(0.41, 1., top);
                        let wobble = (if curl { 0.79 } else { 0.519 }) * amplitude * osc.psin();
                        let swing = amplitude * osc.pcos() + s * (4. - 11. * q) * v;
                        p[0] += wobble * angle.psin() + swing * angle.pcos();
                        p[2] += wobble * angle.pcos() - swing * angle.psin();
                        if v > 0. {
                            p[1] -= span * v;
                            let plane = if front { 1. } else { -1. };
                            let cascade = smooth01(0., 0.625, v);
                            // Beneath the ear the inner layers settle in
                            // the hollow between the jaw and the shoulder.
                            let tuck = if front { 0. } else {
                                (1. - 0.86 * alpha) * bell(q, 0.29, 0.27)
                                    * smooth01(66., -29., p[1]) * smooth01(-185., -78., p[1])
                            };
                            let spread = if bob { -3. } else if front { 17. + 10. * fan } else { 12. + 7. * fan };
                            p[0] += s * (cascade * spread * angle.psin().abs() - 19.8 * tuck);
                            p[2] += plane * smooth01(0., 0.569, v) * (if front { 26. } else { 23. });
                            if bob { p[0] -= s * 13.76 * smooth01(0.77, 1., v); }
                            n = norm(lerp(ray, [0.414 * angle.psin(), 0., plane], cascade));
                            p = self.clearance.outside(p, front);
                            p[2] += plane * (9.94 * alpha + 2.61 * noise(seed, 81)) * cascade;
                        }
                        (p, n)
                    };
                    self.ribbon(part, seed, steps, width, guide);
                    if outside && k % 2 == 0 {
                        let flutter = 1.067 + 2.27 * noise(seed, 95);
                        self.ribbon(part, seed + 13_201, steps, 0.612 + 0.903 * noise(seed, 41), |t| {
                            let (p, n) = guide(t);
                            let mut p = add(p, mul(n, 0.284 + 4.7 * (PI * t).psin()));
                            p[0] += s * 4.9 * (flutter * PI * t).psin();
                            (p, n)
                        });
                    }
                }
            }
        }
    }

    fn crop(&self, part: &mut Part) {
        let h = self.hair;
        let buzz = h.style == "buzz";
        let undercut = h.style == "undercut";
        // A short fade follows the contour up from the nape and temples.
        // Scatter its roots over the cap so their tips never form courses.
        let count = 183 + self.scale * 101;
        for i in 0..count {
            let seed = (371 + i) as u32;
            let a = ((i as f64 + noise(seed, 1)) / count as f64 - 0.5) * TAU;
            let edge = self.hairline(a);
            let range: f64 = if buzz { 227. } else if undercut { 184. } else { 158. };
            let start = mix(edge, range.max(edge), noise(seed, 6));
            let s = if a < 0.61 * h.part { -1. } else { 1. };
            let short = buzz || undercut;
            let width = if short { 2.23 } else { 4.5 + 2.7 * noise(seed, 4) };
            let reach = (if short { 6. + h.length * 5. } else { 27. + h.length * 24. })
                * (0.76 + 0.54 * noise(seed, 27));
            self.ribbon(part, seed, if short { 3 } else { 6 }, width, |t| {
                let angle = a + s * (0.0043 + 0.003 * noise(seed, 84)) * reach * t;
                let y = mix(start, (start + reach).min(228.61), t).max(self.hairline(angle));
                let lift = self.surface_lift(angle, y) + 0.37 + reach * 0.197 * (t * 2.36).psin();
                (self.scalp(angle, y, lift), norm([angle.psin(), smooth01(156., 228., y), angle.pcos()]))
            });
        }
        if buzz { return; }
        // The base of a quiff grows up and across the forehead, filling
        // the curved volume between the hairline and the swept top locks.
        let comb = 29 + self.scale * 16;
        for i in 0..comb {
            let seed = 7941 + i as u32;
            let a = 1.99 * ((i as f64 + noise(seed, 2)) / comb as f64 - 0.5);
            let s = (a - 0.62 * h.part).signum();
            let crown = bell(a, 0.36 * h.part, 1.31);
            let start = self.hairline(a) + 1.8 * (a * 8.).psin() + 4.68 * noise(seed, 6);
            let reach = (0.39 + 0.33 * noise(seed, 4)) * (0.83 + 0.35 * crown);
            let height = (32. + 19. * crown) * (0.82 + 0.36 * noise(seed, 12));
            let volume = (5. + h.volume * 12. + 4.16 * crown) * (0.581 + 0.438 * noise(seed, 19));
            let width = (4.72 + 2.71 * noise(seed, 9)) * 49. / comb as f64;
            self.ribbon(part, seed, 8 + self.scale, width, |t| {
                let angle = a + s * reach * t * (0.414 + 0.586 * t);
                let y = start + height * (2.24 * t).psin();
                let lift = self.surface_lift(angle, y) + 0.34 + volume * (2.55 * t).psin();
                (self.scalp(angle, y, lift), norm([angle.psin(), smooth01(159., 224., y), angle.pcos()]))
            });
        }
        // A comb traverses the dome from a curved part towards each
        // temple. The two sides overlap at the roots. A high side part
        // gives the quiff more length and volume on its swept side.
        let count = 25 + self.scale * 9;
        for (side, (s, _)) in super::anatomy::SIDES.into_iter().enumerate() {
            for layer in 0..(2 + self.scale / 2) {
                for i in 0..count {
                    if i % 8 == 0 { mesh::pace(); }
                    let seed = (951 + side * 511 + layer * 91 + i) as u32;
                    let q = (i as f64 + noise(seed, 1)) / count as f64;
                    let arc = mix(0.346, PI + 0.392, q);
                    let x = h.part * (0.61 - 0.366 * q) + s * (noise(seed, 7) * 0.108 - 0.076);
                    let radial = (1. - x * x).sqrt();
                    let start = [x, arc.psin() * radial, arc.pcos() * radial];
                    let a = s * mix(1.021, PI + 0.239, q) + 0.19 * (noise(seed, 6) - 0.5);
                    let edge = self.hairline(a);
                    let height = if undercut { 181. - 49. * q } else { edge + 14. + 37. * (1. - h.length) };
                    let y = ((height - 135. + 18. * (noise(seed, 99) - 0.5)) / 94.).clamp(-0.88, 0.833);
                    let r = (1. - y * y).sqrt();
                    let finish = [r * a.psin(), y, r * a.pcos()];
                    let sweep = (1. - s * h.part * 0.45) * bell(q, 0., 0.47);
                    let lift = (4. + 10.6 * h.volume + 7.3 * sweep + 2.78 * layer as f64)
                        * (0.781 + 0.32 * noise(seed, 8));
                    let width = (9.63 + 6.46 * noise(seed, 5)) * 29. / count as f64
                        * if noise(seed, 18) < h.streak_amount { 0.53 } else { 1. };
                    let wave = if undercut { 0.056 } else { 0.094 + 0.114 * h.wave };
                    self.ribbon(part, seed, 15 + self.scale * 3, width, |t| {
                        let mut dir = lerp(start, finish, t);
                        let flow = (t * PI).psin();
                        let bend = (6.88 * t + q * 22. + noise(seed, 74)).psin();
                        dir[1] += flow * (0.196 + 0.082 * sweep + wave * bend);
                        dir[2] += flow * wave * (bend + 0.276 * s);
                        let n = norm(dir);
                        let a = n[0].patan2(n[2]);
                        let y = (135. + 93.93 * n[1]).max(self.hairline(a) + 0.72);
                        let dist = self.surface_lift(a, y) + 0.356 + lift * (t * 2.894).psin();
                        (self.scalp(a, y, dist), n)
                    });
                }
            }
        }
    }

    fn tied(&self, part: &mut Part) {
        let h = self.hair;
        let updo = h.style == "updo";
        let braid = h.style == "braids";
        let y0 = if updo { 198. } else if braid { 83. } else { 148. };
        let count = 61 + 19 * self.scale;
        for i in 0..count {
            let seed = i as u32 + 7104;
            let a = (i as f64 + 0.21 + 0.58 * noise(seed, 8)) * TAU / count as f64 - PI;
            let edge = self.hairline(a) + 1.3 * (a * 8.).psin();
            let split = h.part * 0.321;
            let dir = if a < split { -1. } else { 1. };
            let crown = (a - split).pcos().max(0.).powi(2);
            let peak = mix(0.5 * (edge + y0) + 22., 228.95, crown);
            let volume = 3.14 + 5.85 * h.volume + 4.12 * noise(seed, 2);
            let width = (9.73 + 5.08 * noise(seed, 1)) * (93. / count as f64).sqrt();
            self.ribbon(part, seed, 18 + self.scale * 3, width, |t| {
                let aim = if braid { 2.362 } else { PI };
                let sweep = mix(t, smooth01(0.21, 0.797, t), crown);
                let angle = mix(a, dir * aim, sweep);
                let level = if t < 0.5 { mix(edge, peak, (PI * t).psin()) }
                    else { mix(y0, peak, (PI * t).psin()) };
                let y = level.max(self.hairline(angle));
                let rise = ((y - self.hairline(angle)) / (229. - self.hairline(angle))).clamp(0., 1.);
                let crown_height = 1. - 0.957 * smooth01(199., 228., y);
                let lift = self.cap_lift(rise.pasin() * 2. / PI) + 0.51 + volume * crown_height * (t * PI).psin();
                let p = self.scalp(angle, y.min(228.95), lift);
                let up = smooth01(153., 228., y);
                (p, norm([angle.psin() * (1. - up), up, angle.pcos() * (1. - up)]))
            });
        }
        if updo {
            let count = 32 + 10 * self.scale;
            for k in 0..count {
                let a = k as f64 / count as f64 * TAU;
                let radius = 30. + 20. * h.volume;
                self.ribbon(part, k as u32 + 9177, 18, 12.3, |t| {
                    let b = TAU * t;
                    let phase = a + t * 1.71;
                    let n = [b.psin() * phase.pcos(), b.psin() * phase.psin(), b.pcos()];
                    (add([0., 199., -86.], mul(n, radius * (1. + 0.126 * phase.psin()))), n)
                });
            }
        } else {
            for s in if braid { &[-1., 1.][..] } else { &[0.][..] } {
                let locks = if braid { 18 } else { 21 + 9 * self.scale };
                for k in 0..locks {
                    let seed = (k + 9481) as u32;
                    let az = TAU * k as f64 / locks as f64;
                    let extent = (174. + 241. * h.length) * (0.854 + 0.142 * noise(seed, 19));
                    self.ribbon(part, seed, 25 + self.scale * 6, if braid { 6.7 } else { 10.1 }, |t| {
                        let phase = if braid { az + TAU * (t * 6. + ((k % 3) as f64 / 3.)) } else { az + t * 1.32 };
                        let n = [phase.pcos(), 0., phase.psin()];
                        let diameter = if braid { 11.8 + 5.3 * h.volume } else { 16. + 21. * h.volume };
                        let radius = diameter * (0.456 + 0.543 * smooth01(0., 0.179, t)) * (1. - 0.84 * smooth01(0.73, 1., t));
                        let x = s * (60. + 53. * smooth01(0., 0.61, t)) + 9. * (t * 11. + 0.47 * s).psin();
                        let y = y0 - extent * t + 21. * (TAU * t).psin() * (1. - t);
                        let depth = if braid { -68. - 62. * smooth01(0., 0.36, t) }
                            else { -102. - 78. * smooth01(0., 0.32, t) + h.wave * 16.1 * (t * 16.).psin() };
                        let p = add([x, y, depth], mul(n, radius));
                        (self.clearance.outside(p, false), n)
                    });
                }
            }
        }
    }

    /// Short hairs at the hairline are finer than a lock. Their uneven
    /// roots soften the transition from the temple to the scalp.
    fn hairline_strands(&self, part: &mut Part) {
        let h = self.hair;
        let count = 41 + self.scale * 29;
        for i in 0..count {
            let seed = i as u32 + 17348;
            let a = 2.99 * ((i as f64 + noise(seed, 11)) / count as f64 - 0.5);
            let side = (a - 0.387 * h.part).signum();
            let origin = self.hairline(a) + 1.8 * (a * 8.).psin() - 0.13 - 2.43 * noise(seed, 2);
            let span = 0.171 + 0.207 * noise(seed, 9);
            let rise = 7. + 9. * noise(seed, 34);
            self.ribbon(part, seed, 6, 0.365 + 1.032 * noise(seed, 3), |t| {
                let angle = a + side * span * t;
                let y = origin + rise * (PI * 0.759 * t).psin();
                let lift = 0.34 + (2.98 + 2.7 * noise(seed, 33)) * smooth01(0., 0.922, t);
                (self.scalp(angle, y, lift), norm([angle.psin(), smooth01(160., 222., y), angle.pcos()]))
            });
        }
    }

    fn fringe(&self, part: &mut Part) {
        let h = self.hair;
        let count = 23 + 14 * self.scale;
        // A parted fringe sweeps around the forehead. As the fringe
        // lengthens its ends meet above the brows and form a full bang.
        let straight = smooth01(0.325, 0.761, h.bangs);
        for k in 0..count {
            let seed = k as u32 + 1747;
            let q = (k as f64 + noise(seed, 6)) / count as f64 * 2. - 1.;
            let line = 0.58 * h.part;
            let s = (q - line).signum();
            let spread = (q - line).abs() / (1. - s * line);
            let start = mix(line + s * (0.139 * spread - 0.057), h.part * 0.475 + q * 0.816, straight)
                + 0.066 * (noise(seed, 29) - 0.5);
            let angle = mix(s * (0.761 + 0.445 * spread - 0.24 * h.bangs), 1.19 * q, straight);
            let top = mix(168.1 + 38.2 * spread, 201. - 14. * q.abs(), straight) + 5.7 * noise(seed, 3);
            let bottom = mix(118. + 26. * spread - 35. * h.bangs,
                157. - 28. * h.bangs - 35. * q.abs().powi(4), straight) + 5.61 * noise(seed, 18);
            let width = (7.4 + 8.76 * h.bangs + 2.4 * noise(seed, 2)) * 32. / count as f64;
            self.ribbon(part, seed, 16 + self.scale, width, |t| {
                let a = mix(start, angle, mix(t * (2. - t), t, straight));
                let fall = (1. - spread).powi(2) * ((-s * h.part).max(0.) + 0.18 * noise(seed, 34));
                let y = mix(top, bottom, mix(t.powi(2) + 0.416 * (t * PI).psin() * fall, t, straight));
                let root = self.surface_lift(start, top) + 0.39;
                let end = 5.9 + 12. * h.volume + 3.9 * noise(seed, 32) + 4.5 * (1. - straight) * spread;
                let lift = mix(root, end, smooth01(0., 0.48, t))
                    + (10.4 + h.volume * 15. + 6.37 * noise(seed, 45)) * (t * PI).psin();
                (self.scalp(a, y, lift), norm([a.psin(), smooth01(160., 222., y), a.pcos()]))
            });
        }
    }
}

pub(super) fn build(spec: &HumanoidSpec, head: &Head, parts: &mut Vec<Part>, materials: &mut Vec<SurfaceMaterial>) {
    if spec.hair.style == "bald" { return; }
    let base = spec.material_base + materials.len() as u32;
    materials.push(solid([1.; 3], 0.61));
    materials.push(fibers());
    let scale = match spec.lod { HumanoidLod::Game => 0, HumanoidLod::Medium => 1,
        HumanoidLod::High => 2, HumanoidLod::Studio => 3 };
    let groom = Groom { head, hair: &spec.hair, clearance: Clearance::new(head, parts), mat: base + 1, scale };
    let mut part = Part::new("hair");
    groom.cap(&mut part, base);
    let style = spec.hair.style.as_str();
    match style {
        "bob" | "layered_waves" | "long_straight" | "curly" => groom.waves(&mut part),
        "ponytail" | "updo" | "braids" => groom.tied(&mut part),
        _ => groom.crop(&mut part),
    }
    if style != "buzz" {
        groom.hairline_strands(&mut part);
        if spec.hair.bangs > 0.015 { groom.fringe(&mut part); }
    }
    parts.push(part);
}
