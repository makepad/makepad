//! Scalp guides, layered locks and fine flyaways. Each guide is swept
//! with a transported ribbon frame, a tapered tip and a strand normal map.
#![forbid(unsafe_code)]

use super::accessories::{band_height, Cover};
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
    mat.alpha_cutoff = 0.52;
    mat.normal_scale = 0.48;
    let (w, h) = (128, 128);
    let mut color = Vec::new();
    let mut normals = Vec::new();
    for y in 0..h {
        let v = y as f64 / h as f64;
        for x in 0..w {
            let u = (x as f64 + 0.5) / w as f64;
            let phase = u * TAU * 10. + (TAU * v + u * 17.).psin() * 1.17;
            let fiber = 0.5 * (noise(x, 13) + noise(x / 4, 17));
            let density = 0.852 + 0.175 * phase.psin() + 0.297 * (fiber - 0.5)
                + 0.109 * (phase * 0.42 + 0.995 * v).psin();
            let edges = 1. - (2. * u - 1.).abs();
            let taper = smooth01(0.75, 1., v) * (1. - fiber) * 0.617;
            // Separate loose fibres at the margins. Keep the centre
            // dense so the colour below survives minification.
            let alpha = (0.834 * fiber + 0.284 + 0.517 * edges) * smooth01(0., 0.236, edges - taper);
            // Retain the pigment in cut-away texels. Linear filters
            // interpolate their RGB before testing the coverage threshold.
            color.extend(encode([density; 3], alpha.clamp(0.26, 1.)));
            let slope = (0.61 * phase.pcos() + 0.37 * (fiber - 0.5)) * 0.75;
            normals.extend([(128. + 126. * slope) as u8, 128, (128. + 126. * (1. - slope * slope).sqrt()) as u8, 255]);
        }
    }
    channel(&mut mat, SurfaceChannel::BaseColor, "filaments", w, h, color);
    channel(&mut mat, SurfaceChannel::Normal, "strand direction", w, h, normals);
    mat
}

// A closed underlayer carries the short fibres between individual locks.
// Its relief is also visible on the fade or when the crown is clipped.
fn underlayer(hair: &HairSpec) -> SurfaceMaterial {
    let style = hair.style.as_str();
    let coil = style == "afro";
    let fade = style == "buzz" || style == "mohawk";
    let mut mat = solid([1.; 3], if fade || coil { 0.76 } else { 0.608 });
    mat.double_sided = style == "bob";
    let (width, height) = (512, 128);
    let mut color = Vec::with_capacity((width * height * 4) as usize);
    let mut normal = Vec::with_capacity(color.capacity());
    for y in 0..height {
        mesh::pace();
        let t = (y as f64 + 0.5) / height as f64;
        for x in 0..width {
            let a = TAU * ((x as f64 + 0.5) / width as f64 - 0.5);
            let grain = noise(x, y) - 0.5;
            let (density, dx, dy) = if coil {
                // Stagger the whorls across the rows, varying the phase
                // within each tuft. The same field drives colour and relief.
                let v = (y as f64 + 2.6 * (a * 13. + 4.7 * t).psin() + 1.76 * (a * 7. + t * 9.).pcos() + 7.) / 6.;
                let row = v as u32;
                let u = (x as f64 + 3. * (row % 2) as f64 + 3.7 * (t * 29. + a * 4.).psin()) / 6.4 + 1.;
                let seed = noise(u as u32, row);
                let a = u.fract() - 0.44 - 0.18 * seed;
                let b = v.fract() - 0.31 - 0.18 * noise(u as u32, row + 21);
                let phase = 13. * (a * a + b * b).sqrt() + 1.86 * seed;
                let (s, c) = phase.psin_cos();
                (0.78 + 0.24 * s + 0.53 * grain + 0.26 * seed, 0.92 * a * c + 0.45 * grain, 0.91 * b * c)
            } else if fade {
                (0.88 + 0.58 * grain, grain * 0.55, (noise(x, y / 3) - 0.5) * 0.53)
            } else {
                // Bend the grain over the crown towards the parting.
                let flow = match style {
                    "swept" => 0.83 * hair.part.signum() * (0.5 + 0.5 * a.pcos()),
                    "ponytail" | "updo" | "braids" => 0.86 * a.psin(),
                    _ => 0.51 * (a + hair.part * 0.65).psin(),
                };
                let q = a - flow * t * t + 0.01 * (23. * a + 8. * t).psin();
                let group = q * 46. + 1.07 * (12. * q + 7. * t).psin() + 0.61 * (17. * q - 8. * t).psin();
                let root = ((q / TAU + 0.5).rem_euclid(1.) * width as f64) as u32;
                let fibre = noise(root, y / 19) * 0.34 + noise(root, 1) * 0.66 - 0.5;
                let groove = 0.72 * group.psin() + 0.28 * (17. * q + 4.1 * t).pcos();
                (0.984 + 0.65 * fibre + 0.15 * grain + 0.128 * groove,
                    0.132 * group.pcos() + 0.55 * fibre, 0.084 * groove * flow + 0.106 * grain)
            };
            color.extend(encode([density; 3], 1.));
            let nz = (1. - dx * dx - dy * dy).max(0.).sqrt();
            normal.extend([dx, dy, nz].map(|v| (128. + 126. * v) as u8));
            normal.push(255);
        }
    }
    channel(&mut mat, SurfaceChannel::BaseColor, "short fibres", width, height, color);
    channel(&mut mat, SurfaceChannel::Normal, "short fibres", width, height, normal);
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
        // Below the jaw, the front of the sleeve advances past the
        // chest when the arm swings. Allow for this at the shoulder.
        let arm = smooth01(49., 126., p[0].abs()) * smooth01(-27., -179., p[1]);
        let depth = self.sample(p, |range| range.map_or(p[2], |r| {
            if front { p[2].max(r[1] + 16. + 13. * arm) } else { p[2].min(r[0] - 16.) }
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
    cover: Cover,
    clearance: Clearance,
    mat: u32,
    scale: usize,
}

impl HairSpec {
    pub(super) fn hairline(&self, angle: f64) -> f64 {
        let a = angle.abs().min(PI);
        let side = smooth01(0.52, 1.42, a);
        let peak = bell(angle, self.part * 0.375, 0.27);
        let temple = bell(a, 1.206, 0.285);
        let ear = bell(a, 1.537, 0.377);
        let fringe = if self.style == "bob" { -9. * bell(angle, -self.part, 0.61) } else { 0. };
        let irregular = 1.4 * (angle * 8.).psin() + 0.85 * (angle * 15. + 0.5).psin();
        166. + fringe + irregular - 3.9 * peak - 43. * side - 15.6 * temple + 10. * ear
            - 79. * smooth01(1.59, 2.82, a)
    }

    /// Omit only whole faces under the opaque cap of the fitted skull.
    /// Leave an overlap at the hairline, and retain the ears and brows.
    pub(super) fn cover_scalp(&self, head: &Head, part: &mut Part, palette: &super::skin::Palette) {
        if self.style == "bald" || head.lod != HumanoidLod::Game { return; }
        let covered: Vec<_> = part.positions.iter().map(|&p| {
            let [x, y, d] = head.local(p);
            if y < 72. || (d > -26. && y < 139.) { return false; }
            let a = x.patan2(d);
            let edge = self.hairline(a);
            y > edge + head.occipital_rise(edge, a.psin(), a.pcos()) + 11.
        }).collect();
        part.polys.retain(|p| (p.material != palette.skin && p.material != palette.face)
            || !p.vertices.iter().all(|&id| covered[id as usize]));
    }
}

impl Groom<'_> {
    fn scalp(&self, angle: f64, y: f64, lift: f64) -> V {
        let lift = match self.cover {
            Cover::Hat => lift.min(2.8),
            Cover::Band => {
                let gap = (y - band_height(angle.pcos())).abs();
                mix(lift.min(1.63), lift, smooth01(13., 32., gap))
            }
            Cover::None => lift,
        };
        self.head.scalp(angle, y, lift)
    }

    fn cap_lift(&self, a: f64, t: f64) -> f64 {
        let h = self.hair;
        let crest = (PI * t).psin();
        let length = match h.style.as_str() {
            "buzz" | "mohawk" => 2.68,
            "afro" => 21. + 43. * h.volume + 15. * smooth01(0., 0.66, t) + 6. * a.psin() * crest,
            "braids" | "ponytail" | "updo" => 3.1 + h.volume * 5.6 + (2.1 + 4. * h.volume) * smooth01(0.19, 0.81, t),
            "short_textured" | "swept" | "undercut" | "spiky" => {
                let undercut = h.style == "undercut";
                let swept = h.style == "swept";
                let side = if undercut { 2.5 } else { 3.3 + 5.3 * h.volume };
                let crown = smooth01(if undercut { 0.39 } else { 0.1 }, 0.83, t);
                let sweep = if swept { 0.87 } else { 0.41 } * h.part.signum();
                let part = 0.54 * h.part - sweep * t * t;
                let tuft = bell(a + 0.43 * sweep, 0., 1.12);
                let ridge = 1.38 * (a * 11. + 4. * t).psin() + 1.25 * (a * 7. - 6. * t).psin();
                let quiff = (6. + 12. * h.volume + 6. * h.length) * if swept { 1.11 } else { 0.67 };
                side + (4.5 + 7. * h.volume) * crown
                    + crest * (quiff * tuft + ridge - 5. * bell(a, part, 0.124))
            }
            _ => 6. + h.volume * 9.,
        };
        let side = smooth01(0.5, 1.52, a.abs());
        let finish = if h.style == "afro" { 0.31 - 0.121 * side } else { 0.365 };
        let margin = if self.scale == 0 { 2.35 } else { 1.62 };
        mix(-1.25, margin, smooth01(0., 0.086, t)) + length.max(1.7) * smooth01(0., finish, t)
    }

    fn surface_lift(&self, a: f64, y: f64) -> f64 {
        let edge = self.hair.hairline(a);
        let rise = ((y - edge) / (229. - edge)).clamp(0., 1.);
        self.cap_lift(a, rise.pasin() * 2. / PI)
    }

    fn cap(&self, part: &mut Part, mat: u32) {
        let coil = self.hair.style == "afro";
        let n = if self.scale == 0 { if coil { 40 } else { 32 } } else { 48 + self.scale * 8 };
        let rows = if self.scale == 0 { if coil { 12 } else { 9 } } else { 14 };
        let mut last = Vec::new();
        let h = self.hair;
        for i in 0..rows {
            let t = i as f64 / rows as f64;
            let mut row = Vec::new();
            for k in 0..n {
                let longitude = PI - TAU * k as f64 / n as f64;
                let angle = longitude - 0.21 * longitude.psin();
                let start = self.hair.hairline(angle);
                let y = mix(start, 229., (t * PI / 2.).psin());
                let mut lift = self.cap_lift(angle, t);
                if coil {
                    let lump = 3.9 * (angle * 8. + 4.2 * t).psin() + 8.2 * noise(k as u32, i as u32);
                    lift += lump * (PI * t).psin();
                }
                let [x, y, d] = self.scalp(angle, y, lift);
                let seed = k as u32 + 992;
                let value = 0.71 + 0.153 * noise(seed, 0) + 0.21 * t;
                let mut color = lerp(h.color, h.tip_color.unwrap_or(h.color), 0.67 * t);
                if noise(seed, 18) < h.streak_amount {
                    color = lerp(color, h.streak_color.unwrap_or([0.48, 0.293, 0.126]), 0.41 * (PI * t).psin());
                }
                row.push(tint(part, self.head.point(x, y, d), w1(4), mul(color, value)));
            }
            if i > 0 { join(part, &last, &row, mat, t - 1. / rows as f64, t); }
            last = row;
        }
        let [x, y, d] = self.scalp(0., 229., self.cap_lift(0., 1.));
        let top = tint(part, self.head.point(x, y, d), w1(4), mul(h.color, 0.862));
        tip(part, &last, top, mat, 1. - 1. / rows as f64);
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
        let shade = 0.726 + 0.383 * noise(seed, 109);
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
        let taper = 0.613 + 0.207 * noise(seed, 159);
        let columns = if width > 6.1 && (self.scale > 0 || width > 32.) { 2 } else { 1 };
        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            let (p, normal, local) = samples[i];
            let tangent = norm(sub(samples[(i + 1).min(steps)].0, samples[i.saturating_sub(1)].0));
            let mut target = norm(cross(tangent, normal));
            if dot(across, target) < 0. { target = mul(target, -1.); }
            let carried = sub(across, mul(tangent, dot(across, tangent)));
            across = norm(lerp(carried, target, 0.565));
            // The transported frame keeps the two edges continuous
            // through a curl. Face its convex side away from the head.
            let surface = norm(cross(across, tangent));
            let reverse = dot(surface, normal) < 0.;
            let normal = if reverse { mul(surface, -1.) } else { surface };
            let radius = width * self.head.k * 0.5 * (0.822 + 0.178 * smooth01(0., 0.24, t))
                * (1. - 0.957 * smooth01(taper, 1., t));
            let fade = smooth01(0., 0.554, t);
            let base = lerp(mul(h.color, 0.879), lerp(h.color, tinting, dye), fade);
            let c = lerp(base, end, dye * smooth01(0.26, 1., t));
            let w = self.weights(local);
            let mut row = [0; 3];
            for k in 0..=columns {
                let u = k as f64 / columns as f64;
                let a = 2. * u - 1.;
                let point = add(p, mul(add(mul(across, a), mul(normal, 0.129 * (1. - a * a))), radius));
                row[k] = tint(part, point, w.clone(), mul(c, shade * (1. - 0.071 * a.abs())));
                if i > 0 && k > 0 {
                    let low = (k - 1) as f64 / columns as f64;
                    let v = (i - 1) as f64 / steps as f64;
                    let mut vertices = vec![previous[k - 1], previous[k], row[k], row[k - 1]];
                    let mut uv = vec![[low, v], [u, v], [u, t], [low, t]];
                    if reverse {
                        vertices.reverse();
                        uv.reverse();
                    }
                    part.poly(vertices, uv, self.mat);
                }
            }
            previous = row;
        }
    }

    /// Continuous side panels with a graduated nape. Each course starts
    /// at one temple, runs around the occiput and ends at the other.
    fn bob(&self, part: &mut Part, mat: u32) {
        let h = self.hair;
        let n = 28;
        let steps = 10;
        let mut last = Vec::new();
        // Sweep the short layers forward from the part. Turn the ends
        // back towards the jaw and return the cut edge under the hair.
        for i in 0..=steps + 1 {
            let t = i.min(steps) as f64 / steps as f64;
            let mut row = Vec::new();
            for k in 0..=n {
                let f = k as f64 / n as f64;
                let angle = mix(0.858, TAU - 0.858, f);
                let frame = smooth01(-0.15, 0.68, angle.pcos());
                let end = 31. - 55. * h.length - 19. * frame + 3.2 * (angle * 8.).psin()
                    + 7.6 * noise(k as u32, 54);
                let phase = angle * 9. + 1.85 * t;
                let wave = 0.103 * (5.24 * t - 0.56).psin() - 0.04 * t;
                let a = angle + (wave * angle.psin() - 0.16 * h.part) * frame;
                let y = mix(214., end, t);
                let crown = smooth01(0., 0.29, t);
                let gather = smooth01(0.61, 1., t);
                let lift = self.surface_lift(a, 214.) - 5.;
                let loose = 11.6 + 14.7 * h.volume + 2.4 * phase.psin() + 1.97 * (phase * 2.1).psin();
                let mut p = self.scalp(a, y.max(139.), mix(lift, loose, crown));
                p[0] *= 1. - 0.107 * gather - 0.021 * frame * t;
                p[1] += (y - 139.).min(0.);
                p[2] += gather * (14. - 19. * frame) + 1.63 * phase.pcos();
                if p[2] < -34. { p = self.clearance.outside(p, false); }
                if i > steps { p = [p[0] * 0.952, p[1] + 4.1, p[2] * 0.964]; }
                let highlight = if i > steps { 0.56 } else { 0.85 + 0.098 * phase.pcos() + 0.16 * noise(k as u32, 77) };
                let dye = lerp(h.color, h.tip_color.unwrap_or(h.color), t);
                let w = wmix(&w1(4), &self.weights(p), 0.41 + 0.59 * smooth01(0., -40., p[1]));
                let v = tint(part, self.head.point(p[0], p[1], p[2]), w, mul(dye, highlight));
                row.push(v);
                if i > 0 && k > 0 {
                    let (u, v) = (1. - f, 1. - i as f64 / (steps + 1) as f64);
                    let (x, y) = (u + 1. / n as f64, v + 1. / (steps + 1) as f64);
                    part.poly(vec![last[k - 1], last[k], row[k], row[k - 1]],
                        vec![[x, y], [u, y], [u, v], [x, v]], mat);
                }
            }
            last = row;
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
        let density = if self.scale == 0 { 9 } else { 17 + self.scale * 4 } + if curl { 4 } else { 0 };
        let wave = if straight { 0.089 } else if bob { 0.243 } else if curl { 0.944 } else { 0.745 };
        let length = if bob { 108. + 82. * h.length } else if curl { 106. + h.length * 183. } else { 213. + 261. * h.length };
        for (side, (s, _)) in super::anatomy::SIDES.into_iter().enumerate() {
            for layer in 0..layers {
                let outside = layer + 1 == layers;
                let count = if layer == 0 { density * 2 / 3 } else if outside { density * 5 / 4 } else { density };
                let detail = if layer == 0 { self.scale / 2 } else { self.scale };
                let crown = if self.scale == 0 { 5 } else { 9 + detail * 2 };
                let tail = if self.scale == 0 { if curl { 19 } else if straight || bob { 6 } else { 9 } }
                    else if curl { 31 + detail * 6 } else if straight || bob { 10 + detail * 3 }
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
                    let width = (16.7 + 7.3 * noise(seed, 5)) * 22. / count as f64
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
                    if self.cover == Cover::Hat {
                        // Only the lengths below the hat emerge from its band.
                        self.ribbon(part, seed, tail, width, |t| {
                            let (mut p, n) = guide((crown as f64 + tail as f64 * t) / steps as f64);
                            let root = self.scalp(angle, band_height(angle.pcos()) - 6., 1.);
                            p = lerp(root, p, smooth01(0., 0.21, t));
                            (p, n)
                        });
                    } else {
                        self.ribbon(part, seed, steps, width, guide);
                    }
                    if self.cover != Cover::Hat && outside && k % (if self.scale == 0 { 4 } else { 2 }) == 0 {
                        let flutter = 1.067 + 2.27 * noise(seed, 95);
                        let wisps = if self.scale == 0 { tail } else { steps };
                        self.ribbon(part, seed + 13_201, wisps, 0.612 + 0.903 * noise(seed, 41), |t| {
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
        let swept = h.style == "swept";
        if self.scale == 0 {
            if buzz { return; }
            // The broad sweep is part of the continuous crown. Trace
            // fine highlights along it from the roots into the parting.
            for i in 0..11 {
                let seed = 7941 + i;
                let a = 0.195 * (i as f64 + noise(seed, 1) - 5.5);
                let s = if swept { -h.part.signum() } else { (a - 0.62 * h.part).signum() };
                let rise = 0.41 + 0.27 * noise(seed, 3);
                self.ribbon(part, seed, 6, 1.24 + 1.1 * noise(seed, 5), |t| {
                    let angle = a + s * (0.25 + 0.45 * noise(seed, 4)) * t * t;
                    let edge = h.hairline(angle);
                    let v = (0.054 + 0.946 * t) * rise;
                    let y = mix(edge, 229., (v * PI / 2.).psin());
                    let lift = self.cap_lift(angle, v) + 0.26 + 0.61 * (PI * t).psin();
                    (self.scalp(angle, y, lift), norm([angle.psin(), smooth01(156., 224., y), angle.pcos()]))
                });
            }
            return;
        }
        // A short fade follows the contour up from the nape and temples.
        // Scatter its roots over the cap so their tips never form courses.
        let count = 183 + self.scale * 101;
        for i in 0..count {
            let seed = (371 + i) as u32;
            let a = ((i as f64 + noise(seed, 1)) / count as f64 - 0.5) * TAU;
            let edge = self.hair.hairline(a);
            let range: f64 = if buzz { 227. } else if undercut { 184. } else { 158. };
            let start = mix(edge, range.max(edge), noise(seed, 6));
            let s = if a < 0.61 * h.part { -1. } else { 1. };
            let short = buzz || undercut;
            let width = if short { 2.23 } else { 4.5 + 2.7 * noise(seed, 4) };
            let reach = (if short { 6. + h.length * 5. } else { 27. + h.length * 24. })
                * (0.76 + 0.54 * noise(seed, 27));
            self.ribbon(part, seed, if short { 4 } else { 6 }, width, |t| {
                let angle = a + s * (0.0043 + 0.003 * noise(seed, 84)) * reach * t;
                let y = mix(start, (start + reach).min(228.61), t).max(self.hair.hairline(angle));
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
            let s = if swept { -h.part.signum() } else { (a - 0.62 * h.part).signum() };
            let crown = bell(a, 0.36 * h.part, 1.31);
            let start = self.hair.hairline(a) + 4.68 * noise(seed, 6);
            let reach = (0.39 + 0.33 * noise(seed, 4)) * (0.83 + 0.35 * crown);
            let height = (32. + 19. * crown) * (0.82 + 0.36 * noise(seed, 12));
            let volume = (5. + h.volume * 12. + if swept { 13.4 } else { 4.16 } * crown) * (0.581 + 0.438 * noise(seed, 19));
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
        let layers = 2 + self.scale / 2;
        for (side, (s, _)) in super::anatomy::SIDES.into_iter().enumerate() {
            for layer in 0..layers {
                for i in 0..count {
                    if i % 8 == 0 { mesh::pace(); }
                    let seed = (951 + side * 511 + layer * 91 + i) as u32;
                    let q = (i as f64 + noise(seed, 1)) / count as f64;
                    let arc = mix(0.346, PI + 0.392, q);
                    let parting = if swept { h.part + 0.42 * h.part.signum() * (1. - h.part.abs()) } else { h.part };
                    let x = parting * (0.61 - 0.366 * q) + s * (noise(seed, 7) * 0.108 - 0.076);
                    let radial = (1. - x * x).sqrt();
                    let start = [x, arc.psin() * radial, arc.pcos() * radial];
                    let a = s * mix(1.021, PI + 0.239, q) + 0.19 * (noise(seed, 6) - 0.5);
                    let edge = self.hair.hairline(a);
                    let height = if undercut { 181. - 49. * q } else { edge + 14. + 37. * (1. - h.length) };
                    let y = ((height - 135. + 18. * (noise(seed, 99) - 0.5)) / 94.).clamp(-0.88, 0.833);
                    let r = (1. - y * y).sqrt();
                    let finish = [r * a.psin(), y, r * a.pcos()];
                    let sweep = (1. - s * parting * 0.45) * bell(q, 0., 0.47) * if swept { 2.67 } else { 1. };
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
                        let y = (135. + 93.93 * n[1]).max(self.hair.hairline(a) + 0.72);
                        let dist = self.surface_lift(a, y) + 0.356 + lift * (t * 2.894).psin();
                        (self.scalp(a, y, dist), n)
                    });
                }
            }
        }
    }

    /// Small coils nest in a continuous rounded silhouette. Stagger
    /// latitude by the golden angle to avoid a band around the temples.
    fn coils(&self, part: &mut Part) {
        if self.scale == 0 { return; }
        let count = 196 + self.scale * 101;
        for i in 0..count {
            let seed = 8627 + i as u32;
            let a = (2.39996323 * i as f64) % TAU - PI;
            let v = (i as f64 + 0.5) / count as f64;
            let y = mix(self.hair.hairline(a), 228.9, v);
            let lift = self.surface_lift(a, y);
            let center = self.scalp(a, y, lift - 3.2);
            let n = norm([a.psin() * (1. - v), v - 0.16, a.pcos() * (1. - v)]);
            let u = [a.pcos(), 0., -a.psin()];
            let b = cross(n, u);
            let r = 5.2 + 5.5 * noise(seed, 4);
            let phi = TAU * noise(seed, 7);
            self.ribbon(part, seed, 11, 0.34 * r, |t| {
                let (s, c) = (phi + 1.07 * TAU * t).psin_cos();
                let tangent = add(mul(u, r * c), mul(b, r * s));
                let arch = (PI * t).psin();
                (add(add(center, tangent), mul(n, r * 0.86 * arch)), n)
            });
        }
    }

    fn tufts(&self, part: &mut Part, mat: u32) {
        let h = self.hair;
        let ridge = h.style == "mohawk";
        let count = if ridge { 28 } else { 39 } + 19 * self.scale;
        for i in 0..count {
            let seed = i as u32 + 31842;
            let t = (i as f64 + noise(seed, 2)) / count as f64;
            let ray = if ridge {
                let b = mix(0.35, 3.58, t);
                norm([0.49 * (noise(seed, 8) - 0.5), b.psin(), b.pcos()])
            } else {
                let a = i as f64 * 2.39996323;
                norm([a.psin(), 2.27 * t - 0.22, a.pcos()])
            };
            let a = ray[0].patan2(ray[2]);
            let y = (138. + 90.88 * ray[1]).max(self.hair.hairline(a) + 1.);
            let root = self.scalp(a, y, self.surface_lift(a, y) - 6.);
            let crest = if ridge { 1.4 } else { smooth01(135., 218., y) };
            let reach = if ridge { 14. + h.length * 31. } else { 12. + h.length * 23. };
            let length = (10. + reach * crest) * (0.63 + 0.69 * noise(seed, 3));
            let width = (9.3 + 6. * noise(seed, 5)) / (1. + 0.14 * self.scale as f64);
            let sweep = [0.48 * (noise(seed, 4) - 0.5) - 1.51 * h.part, 0.37, -1.14];
            let out = norm(add(sweep, mul(ray, if ridge { 1.46 } else { 0.881 })));
            let x = norm(cross(out, [0., 1., 0.]));
            // Local depth points forward, reversing the triangle winding.
            let z = cross(x, out);
            let point = |p: V| self.head.point(p[0], p[1], p[2]);
            let dye = lerp(h.color, h.tip_color.unwrap_or_else(|| mul(h.color, 1.37)), 0.42 + 0.47 * noise(seed, 3));
            let sides = 4 + self.scale;
            let mut last = Vec::new();
            let mut last_v = 0.;
            for (v, r) in [(0., width), (0.41, width * 0.68), (0.742, width * 0.295)] {
                let lift = sub(mul(ray, 0.14), mul(sweep, 0.064));
                let center = add(root, mul(add(mul(out, v), mul(lift, (v * PI).psin())), length));
                let mut row = Vec::new();
                for j in 0..sides {
                    let (s, c) = (TAU * j as f64 / sides as f64).psin_cos();
                    let p = add(center, add(mul(x, c * r), mul(z, s * r * 0.587)));
                    row.push(tint(part, point(p), w1(4), lerp(h.color, dye, v)));
                }
                if !last.is_empty() { join(part, &last, &row, mat, last_v, v); }
                last = row;
                last_v = v;
            }
            let apex = tint(part, point(add(root, mul(out, length))), w1(4), dye);
            tip(part, &last, apex, mat, last_v);
        }
    }

    fn tied(&self, part: &mut Part) {
        let h = self.hair;
        let updo = h.style == "updo";
        let braid = h.style == "braids";
        let y0 = if braid { 83. } else if self.cover == Cover::Hat { 101. } else if updo { 198. } else { 148. };
        let count = if self.cover == Cover::Hat || self.scale == 0 { 0 } else { 61 + 19 * self.scale };
        for i in 0..count {
            let seed = i as u32 + 7104;
            let a = (i as f64 + 0.21 + 0.58 * noise(seed, 8)) * TAU / count as f64 - PI;
            let edge = self.hair.hairline(a);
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
                let y = level.max(self.hair.hairline(angle));
                let rise = ((y - self.hair.hairline(angle)) / (229. - self.hair.hairline(angle))).clamp(0., 1.);
                let crown_height = 1. - 0.957 * smooth01(199., 228., y);
                let lift = self.cap_lift(angle, rise.pasin() * 2. / PI) + 0.51 + volume * crown_height * (t * PI).psin();
                let p = self.scalp(angle, y.min(228.95), lift);
                let up = smooth01(153., 228., y);
                (p, norm([angle.psin() * (1. - up), up, angle.pcos() * (1. - up)]))
            });
        }
        if updo {
            let count = if self.scale == 0 { 14 } else { 32 + 10 * self.scale };
            for k in 0..count {
                let a = k as f64 / count as f64 * TAU;
                let radius = 30. + 20. * h.volume;
                self.ribbon(part, k as u32 + 9177, if self.scale == 0 { 9 } else { 18 }, 12.3, |t| {
                    let b = TAU * t;
                    let phase = a + t * 1.71;
                    let n = [b.psin() * phase.pcos(), b.psin() * phase.psin(), b.pcos()];
                    (add([0., y0, -86.], mul(n, radius * (1. + 0.126 * phase.psin()))), n)
                });
            }
        } else {
            for s in if braid { &[-1., 1.][..] } else { &[0.][..] } {
                let locks = if self.scale == 0 { if braid { 8 } else { 13 } }
                    else if braid { 18 } else { 21 + 9 * self.scale };
                let steps = if self.scale == 0 { if braid { 19 } else { 17 } } else { 25 + self.scale * 6 };
                for k in 0..locks {
                    let seed = (k + 9481) as u32;
                    let az = TAU * k as f64 / locks as f64;
                    let extent = (174. + 241. * h.length) * (0.854 + 0.142 * noise(seed, 19));
                    let width = if self.scale == 0 { if braid { 14. } else { 17. } } else if braid { 6.7 } else { 10.1 };
                    self.ribbon(part, seed, steps, width, |t| {
                        let phase = if braid { az + TAU * (t * 6. + ((k % 3) as f64 / 3.)) } else { az + t * 1.32 };
                        let spread = if braid { 11.8 + 5.3 * h.volume } else { 14. + 19. * h.volume };
                        let radius = spread * (0.454 + 0.546 * smooth01(0.053, 0.269, t))
                            * (1. - 0.89 * smooth01(0.56 + 0.24 * noise(seed, 28), 1., t));
                        let x = s * (60. + 53. * smooth01(0., 0.61, t)) + 8. * (t * 10. + 0.47 * s).psin();
                        let (y, depth, n) = if braid {
                            (y0 - extent * t + 21. * (TAU * t).psin() * (1. - t),
                                -68. - 62. * smooth01(0., 0.36, t), [phase.pcos(), 0., phase.psin()])
                        } else {
                            // Transport the cross section over the tie and
                            // down the tail. Horizontal rings pinch the arc.
                            let lift = extent + 24.;
                            let wave = 15. * h.wave;
                            let y = y0 - extent * t + lift * t * (1. - t).powi(4);
                            let depth = -91. - 89. * (1. - (1. - t).powi(5)) + wave * (t * 15.).psin();
                            let dy = -extent + lift * (1. - 5. * t) * (1. - t).powi(3);
                            let dz = -445. * (1. - t).powi(4) + wave * 15. * (t * 15.).pcos();
                            let up = norm([0., dz, -dy]);
                            (y, depth, add([phase.pcos(), 0., 0.], mul(up, phase.psin())))
                        };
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
        let count = if self.scale == 0 { 15 } else { 41 + self.scale * 29 };
        for i in 0..count {
            let seed = i as u32 + 17348;
            let a = 2.99 * ((i as f64 + noise(seed, 11)) / count as f64 - 0.5);
            let side = (a - 0.387 * h.part).signum();
            let root = -0.57 - 1.39 * noise(seed, 2);
            let span = 0.142 + 0.148 * noise(seed, 9);
            let rise = 7. + 9. * noise(seed, 34);
            self.ribbon(part, seed, if self.scale == 0 { 3 } else { 6 }, 0.365 + 1.032 * noise(seed, 3), |t| {
                let angle = a + side * span * t;
                // Follow the turn above the ear. Wind the end back
                // into the cap as the short hair reaches the temple.
                let y = self.hair.hairline(angle) + root + rise * (PI * 0.58 * t).psin();
                let lift = mix(-0.74, self.surface_lift(angle, y).max(0.51),
                    smooth01(0., 0.325, t)) + 0.89 * (PI * t).psin() - 0.79 * t;
                (self.scalp(angle, y, lift), norm([angle.psin(), smooth01(160., 222., y), angle.pcos()]))
            });
        }
    }

    fn fringe(&self, part: &mut Part) {
        let h = self.hair;
        let count = if self.scale == 0 { 11 } else { 23 + 14 * self.scale };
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
            self.ribbon(part, seed, if self.scale == 0 { 7 } else { 16 + self.scale }, width, |t| {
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
    materials.push(underlayer(&spec.hair));
    materials.push(fibers());
    let scale = match spec.lod { HumanoidLod::Game => 0, HumanoidLod::Medium => 1,
        HumanoidLod::High => 2, HumanoidLod::Studio => 3 };
    let cover = Cover::fit(spec);
    let groom = Groom { head, hair: &spec.hair, cover, clearance: Clearance::new(head, parts), mat: base + 1, scale };
    let mut part = Part::new("hair");
    groom.cap(&mut part, base);
    let style = spec.hair.style.as_str();
    match style {
        "bob" if scale == 0 => groom.bob(&mut part, base),
        "bob" | "layered_waves" | "long_straight" | "curly" => groom.waves(&mut part),
        "ponytail" | "updo" | "braids" => groom.tied(&mut part),
        _ if cover == Cover::Hat => {}
        "afro" => groom.coils(&mut part),
        "spiky" | "mohawk" => groom.tufts(&mut part, base),
        _ => groom.crop(&mut part),
    }
    if style != "buzz" && cover != Cover::Hat {
        groom.hairline_strands(&mut part);
        if spec.hair.bangs > 0.015 { groom.fringe(&mut part); }
    }
    parts.push(part);
}
