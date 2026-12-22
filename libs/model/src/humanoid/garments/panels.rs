//! Cut a signed front/back, sleeve or trouser pattern on the bind mesh.
//! Shared cut points keep adjacent panels sewn along the same skin edge.
#![forbid(unsafe_code)]

use super::*;
use sections::Contour;
use std::collections::BTreeMap;

pub(super) fn body_normals(body: &Part) -> Vec<V> {
    let mut normals = vec![[0.; 3]; body.positions.len()];
    let mut neighbors = vec![Vec::new(); body.positions.len()];
    for (i, face) in body.polys.iter().enumerate() {
        if i % 512 == 0 { mesh::pace(); }
        let v = &face.vertices;
        let origin = body.positions[v[0] as usize];
        let mut area = [0.; 3];
        for pair in v[1..].windows(2) {
            area = add(area, cross(sub(body.positions[pair[0] as usize], origin),
                sub(body.positions[pair[1] as usize], origin)));
        }
        for (k, &a) in v.iter().enumerate() {
            normals[a as usize] = add(normals[a as usize], area);
            neighbors[a as usize].push(v[(k + 1) % v.len()] as usize);
        }
    }
    for n in &mut normals { *n = norm(*n); }
    // Ease anatomical creases before offsetting. A literal offset of the
    // inward crease at the groin otherwise folds the cloth through itself.
    let mut next = normals.clone();
    for _ in 0..2 {
        for (i, around) in neighbors.iter().enumerate() {
            if i % 1024 == 0 { mesh::pace(); }
            let mut sum = mul(normals[i], around.len() as f64);
            for &j in around { sum = add(sum, normals[j]); }
            next[i] = norm(sum);
        }
        std::mem::swap(&mut normals, &mut next);
    }
    normals
}

pub(super) struct Pattern<'a> {
    pub fit: &'a Measures,
    pub g: &'a GarmentSpec,
    pub hem: f64,
    pub bottom: bool,
    sleeve: f64,
    slack: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum Panel { Torso, Sleeve(usize), Leg(usize) }

struct Pin {
    skin: V,
    normal: V,
    rest: V,
    clearance: f64,
    grain: Option<(Panel, f64)>,
    covered: f64,
    welt: f64,
    edge: bool,
    binding: bool,
}

impl<'a> Pattern<'a> {
    fn has_lapels(&self) -> bool {
        matches!(self.g.kind.as_str(), "blazer" | "jacket" | "shirt")
    }

    pub fn lapel_end(&self) -> f64 {
        let length = match self.g.kind.as_str() {
            "blazer" => 0.302, "shirt" => 0.105, _ => 0.177,
        };
        self.fit.shoulder - length * self.fit.u
    }

    /// Half width of the front cut. A buttoned shirt closes below
    /// the collar. An unbuttoned front flares out over the pelvis.
    pub fn opening(&self, y: f64) -> f64 {
        let f = self.fit;
        let span = f.arms[1][0][0].abs();
        if !self.g.open {
            return if self.g.kind == "shirt" {
                0.32 * span * ((y - self.lapel_end()) / (0.127 * f.u)).min(1.)
            } else { 0. };
        }
        if !self.has_lapels() { return 0.; }
        let top = smooth01(f.shoulder - 0.22 * f.u, f.shoulder, y);
        let hem = smooth01(f.waistband + 0.055 * f.u, self.hem, y);
        span * (0.206 + 0.121 * top + 0.108 * hem)
    }

    pub fn draft(g: &'a GarmentSpec, fit: &'a Measures) -> Result<Self> {
        // Hem (relative to hip), shoulder-to-wrist coverage, ease in mm.
        let (hem, sleeve, room) = match g.kind.as_str() {
            "tshirt" => (0.004, 0.36, 10.),
            "mockneck" => (0.004, 0.99, 9.),
            "sweater" => (0.008, 0.976, 19.),
            "foldover_sweater" => (0.080, 0.98, 21.),
            "hoodie" => (-0.020, 0.976, 27.),
            "shirt" => (-0.053, 0.98, 12.),
            "jacket" => (0.018, 0.99, 23.),
            "blazer" => (-0.091, 0.97, 21.),
            "tank" => (0.034, 0., 6.),
            "bodysuit" => (-0.148, 0., 3.),
            "tactical_vest" => (0.095, 0., 29.),
            "armor" => (0.117, 0., 33.),
            "gi" => (-0.067, 0.74, 22.),
            "jeans" | "overalls" => (0., -1., 10.),
            "trousers" => (0., -1., 16.),
            "cargo" => (0., -1., 20.),
            "shorts" => (-0.284, -1., 16.),
            "leggings" => (0., -1., 3.),
            _ => return Err(crate::Error::Invalid("unknown garment pattern")),
        };
        let bottom = sleeve < 0.;
        let u = fit.u;
        let ankle = (fit.legs[0][2][1] + fit.legs[1][2][1]) * 0.5;
        let hem = if bottom {
            g.hem.map(|t| mix(fit.hip - 0.138 * u, ankle, t)).unwrap_or_else(|| {
                if hem == 0. { ankle + 0.02 * u } else { fit.hip + hem * u }
            })
        } else {
            g.hem.map(|t| mix(fit.waistband + 0.07 * u, fit.hip - 0.175 * u, t)).unwrap_or(fit.hip + hem * u)
        };
        let ease = g.ease.clamp(-1., 1.);
        let slack = u * 0.001 * (room + ease * if ease < 0. { room - 2.5 } else { 23. });
        Ok(Self { fit, g, hem, bottom, sleeve: g.sleeve.unwrap_or(sleeve), slack })
    }

    /// Distance inside the sewn pattern. Lengths live on their local grain
    /// direction, so a change to the arm length also moves its cuff.
    pub(super) fn inside(&self, p: V) -> f64 {
        let f = self.fit;
        let u = f.u;
        let axilla = f.armhole(p);
        if self.bottom {
            return (f.waistband - p[1]).min(p[1] - self.hem).min(-axilla);
        }
        let kind = self.g.kind.as_str();
        let [shoulder, _, wrist] = f.arms[side(p)];
        let x = p[0].abs() / u;
        let span = shoulder[0].abs();
        let scoop = x * 0.181 * u / span.max(0.113 * u);
        let front = smooth01(0., 0.065, -p[2] / u);
        let neckline = |width: f64| {
            let arch = (1. - (scoop / width).powi(2)).max(0.);
            arch.sqrt() * smooth01(0., 0.22, arch)
        };
        let neck = match kind {
            "mockneck" => 0.095,
            "foldover_sweater" => 0.061 - (0.033 + 0.040 * front) * smooth01(0.185, 0., scoop),
            "tank" | "bodysuit" => 0.088 - (0.054 + 0.125 * front) * neckline(0.086),
            _ if self.has_lapels() || kind == "tshirt" => {
                // Keep the entire front neck on one scoop. If the cut
                // tracks the rapid change of depth at the collarbone it
                // can cross the same strip of cloth three times.
                let facing = smooth01(-0.019, 0.022, -p[2] / u);
                if kind == "tshirt" {
                    0.075 - (0.031 + 0.069 * facing) * smooth01(0.126, 0., scoop)
                } else {
                    0.079 - (0.029 + 0.051 * facing) * smooth01(0.118, 0., scoop)
                }
            }
            "hoodie" | "sweater" => 0.092 - (0.029 + 0.051 * front) * neckline(0.085),
            _ => 0.095 - (0.038 + 0.061 * front) * neckline(0.082),
        };
        let below_jaw = f.neck + 0.065 * u * smooth01(0.055, 0.12, x);
        let opening = f.shoulder + (neck * u).min(below_jaw) - p[1];
        let tail = match kind {
            "shirt" if !self.g.open => 0.025 * u * smooth01(0.1, 0., x) * smooth01(0., 0.06, p[2] / u),
            "jacket" => -0.018 * u * smooth01(0.01, 0.07, -p[2] / u),
            _ => 0.,
        };
        let hem = (p[1] - self.hem + tail).max(axilla);
        let cuff = if self.sleeve <= 0. {
            // Widen at the clavicle. The strap must cross a full row
            // of the shoulder cage between the neck and arm openings.
            let strap = if kind == "tank" {
                span * mix(0.106, 0.205, smooth01(0., 0.095, (f.shoulder - p[1]) / u))
            } else { 0.006 * u };
            -axilla - strap
        } else {
            let arm = sub(wrist, shoulder);
            (self.sleeve * length(arm) - dot(sub(p, shoulder), norm(arm))).max(-axilla)
        };
        let gap = self.opening(p[1]);
        let front = if kind == "shirt" || gap > 0. { (p[0].abs() - gap).max(p[2] + 0.017 * u) } else { f64::INFINITY };
        opening.min(hem).min(cuff).min(front)
    }

    fn panel(&self, p: V) -> Panel {
        if self.fit.armhole(p) > 0. { return Panel::Sleeve(side(p)); }
        if (self.bottom || self.g.kind == "bodysuit") && p[1] < self.fit.hip - 0.066 * self.fit.u {
            return Panel::Leg(side(p));
        }
        Panel::Torso
    }

    /// Angle from centre front, distance down the grain and local scale.
    fn chart(&self, panel: Panel, p: V) -> (f64, f64, f64) {
        let f = self.fit;
        match panel {
            Panel::Torso => (p[0].patan2(-p[2]), f.shoulder - p[1], 0.13),
            Panel::Sleeve(s) => {
                let [sh, el, wr] = f.arms[s];
                let axis = norm(sub(wr, sh));
                let run = dot(sub(p, sh), axis);
                let centre = if run <= length(sub(el, sh)) {
                    lerp3(sh, el, run / length(sub(el, sh)).max(1e-6))
                } else {
                    lerp3(el, wr, (run - length(sub(el, sh))) / length(sub(wr, el)).max(1e-6))
                };
                let delta = sub(p, centre);
                let crosswise = norm(cross(axis, [0., 0., -1.]));
                (dot(delta, crosswise).patan2(-delta[2]), run, 0.046)
            }
            Panel::Leg(s) => {
                let [hip, knee, ankle, _] = f.legs[s];
                let (from, to) = if p[1] > knee[1] { (hip, knee) } else { (knee, ankle) };
                let local = sub(p, lerp3(from, to, (from[1] - p[1]) / (from[1] - to[1]).max(1e-6)));
                (local[0].patan2(-local[2]), f.hip - p[1], 0.066)
            }
        }
    }

    fn uv(&self, part: &Part, tri: [u32; 3]) -> Vec<[f64; 2]> {
        let p = tri.map(|i| part.positions[i as usize]);
        let centre = mul(add(add(p[0], p[1]), p[2]), 1. / 3.);
        // The yoke spans the sleeve head. A cylinder about either bone
        // collapses the cross-grain on the bridge between the two axes.
        // Cut the front and back on the same bias over the shoulder crown.
        if !self.bottom && centre[1] > self.fit.shoulder - 0.145 * self.fit.u {
            let front = if centre[2] < 0.009 * self.fit.u { -1. } else { 1. };
            return p.map(|x| {
                let depth = (x[2] - 0.009 * self.fit.u) * front;
                let v = self.fit.shoulder - x[1] + 0.64 * (depth - 0.078 * self.fit.u);
                [x[0] * 16., v * 16.]
            }).to_vec();
        }
        let panel = self.panel(centre);
        let coordinates = p.map(|x| self.chart(panel, x));
        let start = coordinates[0].0;
        coordinates.into_iter().map(|(angle, run, radius)| {
            let unwrapped = angle + TAU * ((start - angle) / TAU).round();
            [unwrapped * radius * self.fit.u * 16., run * 16.]
        }).collect()
    }

    fn pin(&self, cloth: &mut Part, skin: V, n: V, w: W, edge: bool, covered: f64) -> Pin {
        let f = self.fit;
        let u = f.u;
        let panel = self.panel(skin);
        let (a, v, _) = self.chart(panel, skin);
        let kind = self.g.kind.as_str();
        let h = (skin[1] - self.hem) / u;
        let distance = self.inside(skin).max(0.) / u;
        let knit = matches!(kind, "hoodie" | "sweater" | "foldover_sweater");
        let (roll, return_edge) = self.fold(skin);
        let band = if knit { 0.046 } else if self.bottom &&
            skin[1] > f.hip { 0.035 } else if kind == "tank" { 0.009 } else { 0.016 };
        let welt = mix(distance - band, return_edge, roll);
        let edging = smooth01(0.008, -0.002, welt);
        let ridge = |t: f64| (-t * t).pexp();
        let crease = |t: f64| ridge(t) - 0.76 * ridge(t - 1.32);
        let (mut slack, mut folds) = (self.slack, 0.);
        let mut detail = false;
        match panel {
            Panel::Torso if !self.bottom => {
                // Bias folds from the side seam and loose vertical pleats
                // where excess fabric settles over the hem.
                let side = a.psin().abs();
                let phase = 7. * a + 1.3 * (4. * a + h * 5.).psin() + 0.8 * (h * 8.).pcos();
                let drift = (2. * a + 0.64).psin();
                folds += 0.25 * phase.psin() * smooth01(0.40, 0.02, h);
                folds += 0.51 * crease((h - 0.093 - 0.022 * drift + 0.014 * side) / 0.022);
                folds += 0.42 * crease((h - 0.102 - side * 0.107) / 0.023) * side;
                folds += 0.24 * crease((h - 0.176 + 0.053 * drift) / 0.026) * (1. - side);
                // The webbing stiffens the lower front of a fitted vest.
                if matches!(kind, "tactical_vest" | "armor") { folds *= 0.25; }
                else { detail = h < 0.21; }
            }
            Panel::Sleeve(s) => {
                let [sh, el, wr] = f.arms[s];
                let elbow = (length(sub(el, sh)) - v) / u;
                let cuff = (self.sleeve * length(sub(wr, sh)) - v) / u - band;
                let tilt = (a + 0.42 + 0.36 * s as f64).psin();
                let bias = 0.8 * tilt + 0.2 * (3. * a + 0.7).psin();
                let inside = smooth01(-0.88, 0.74, a.pcos());
                // A dart closes on the inside of the elbow. Opposed
                // creases fan out into the slack above the ribbed cuff.
                folds += (0.18 + 0.21 * inside) * crease((elbow + bias * 0.045) / 0.026);
                folds += 0.28 * crease((elbow + 0.056 - tilt * 0.021) / 0.023) * inside;
                folds += 0.34 * crease((elbow - 0.055 + tilt * 0.027) / 0.024) * (1. - 0.55 * inside);
                folds += (0.50 * crease((cuff - 0.032 + 0.026 * bias) / 0.020)
                    + 0.34 * crease((cuff - 0.080 - 0.022 * tilt) / 0.023)) * (1. - roll);
                detail = elbow.abs() < 0.12 || (v > 0.15 * u && cuff < 0.135);
                slack *= 0.75;
            }
            Panel::Leg(s) if self.bottom => {
                let knee = (skin[1] - f.legs[s][1][1]) / u;
                // Gather long trousers against a boot opening on the shin.
                // The overlapping hem above the hips is a separate layer.
                let ankle = mix(h, h.min(-covered / u), smooth01(0.1, -0.05, knee));
                let length = smooth01(0., 0.14, (f.legs[s][1][1] - self.hem) / u);
                let tilt = (a + 0.32 * s as f64).psin();
                folds += 0.33 * crease((knee - 0.049 + 0.032 * tilt) / 0.025);
                folds += 0.31 * crease((knee + 0.039 - 0.028 * (a + 0.6).psin()) / 0.026);
                folds += length * (0.53 * crease((ankle - 0.057 + 0.023 * tilt) / 0.021)
                    + 0.33 * crease((ankle - 0.103 - 0.031 * tilt) / 0.022));
                detail = (length > 0. && ankle < 0.16) || knee.abs() < 0.124;
                if kind == "cargo" {
                    // A gathered cuff narrows over the shin before it
                    // enters the boot. Leave room for the knee to bend.
                    let taper = length * smooth01(0.174, 0.012, ankle);
                    slack *= 1. - 0.54 * taper;
                    folds *= 1. - 0.28 * taper;
                } else if matches!(kind, "trousers" | "jeans") {
                    slack += self.slack * 0.90 * smooth01(-0.15, -0.37, knee);
                }
                if kind == "trousers" { folds += 0.22 * ridge(a.psin() / 0.18); }
            }
            _ => {}
        }
        // The load rests on the shoulder crown. Allow the front to hang
        // free below it and turn a single ply over the chest and sleeves.
        let crown = if self.bottom { 0. } else { smooth01(-0.15, 0., (skin[1] - f.shoulder) / u) };
        let seam = ridge((a.abs() - 0.5 * PI) / 0.073) * (1. - crown);
        let facing = if self.has_lapels() { 0.61 * crown } else { 0.46 * roll };
        slack *= (1. - 0.34 * crown) * (1. - facing * smooth01(0.040, 0., distance));
        slack += roll * (0.004 * edging + 0.002 * ridge((welt + 0.012) / 0.019)) * u;
        let gather = if knit { 1. - 0.58 * edging * (1. - roll) } else { 1. };
        let relief = folds * (1. - edging) * slack.min(0.015 * u);
        let allowance = ((slack + relief) * gather + 0.0016 * u * seam).max(0.002 * u);
        // Ease the inner piece down to a single layer where it passes
        // under a shirt or into the shaft of a boot.
        let tuck = smooth01(-0.027 * u, 0.008 * u, covered);
        let mut amount = mix(allowance, 0.0007 * u, tuck);
        if let Panel::Leg(_) = panel {
            // The opposed side of the inseam limits cloth expansion.
            if n[0] * skin[0] < 0. {
                let across = 0.84 * skin[0].abs() / n[0].abs().max(0.01);
                amount = amount.min(across);
            }
        }
        let rest = add(skin, mul(n, amount));
        let dark = 0.27 * ridge(welt / 0.009) + 0.095 * seam + 0.66 * (-relief).max(0.) / slack.max(0.013 * u)
            + 0.16 * edging * (1. - 0.54 * roll) + 0.20 * tuck;
        let mut accent = if kind == "tank" { 0.075 * edging } else { 0.03 * edging };
        if kind == "mockneck" {
            // Printed piping follows the high collar and the shoulder seam.
            let outer = smooth01(0.103, 0.151, skin[0].abs() / u);
            let above = smooth01(-0.02, 0.025, (skin[1] - f.shoulder) / u);
            let band = ridge((skin[2] / u - 0.010) / 0.027);
            accent = accent.max(above * (0.55 * edging).max(0.89 * outer * band));
        } else if matches!(kind, "leggings" | "bodysuit") {
            // A curved side insert continues from the yoke onto the outer
            // leg. Keep the inseam in the main cloth.
            let seam = a.abs() - 1.36 + 0.18 * (6. * h).psin();
            if a * skin[0] > 0. {
                accent = accent.max(0.36 * smooth01(0.24, 0.04, seam.abs()));
            }
        } else if kind == "jeans" {
            accent += 0.15 * seam;
        }
        let dye = lerp3(self.g.color, self.g.accent_color, accent);
        vertex(cloth, rest, w, mul(dye, (1. - dark).max(0.26)));
        let clearance = (0.74 + 0.21 * smooth01(0., 0.008 * u, relief)) * amount;
        let binding = edge && distance < 0.009 && covered < 0.008 * u;
        let grain = (detail && !edge && tuck == 0. && welt > 0. &&
            self.slack >= 0.009 * u).then_some((panel, v / u));
        Pin { skin, normal: n, rest, clearance, grain, covered, welt, edge, binding }
    }

    // Sample compressive folds along the grain. Adjacent triangles share
    // one midpoint and its skin binding, even on a diagonal through a dart.
    fn stitch(&self, part: &mut Part, pins: &mut Vec<Pin>, mid: &mut BTreeMap<(u32, u32), u32>,
        tri: [u32; 3], mat: u32) {
        let points = [0usize, 1, 2].map(|i| {
            let (a, b) = (tri[i], tri[(i + 1) % 3]);
            let (p, q) = (&pins[a as usize], &pins[b as usize]);
            let (l, s) = p.grain?;
            let (r, t) = q.grain?;
            let pitch = if self.fit.lod == HumanoidLod::Game { 0.061 } else { 0.032 };
            if l != r || (s - t).abs() < pitch { return None; }
            let key = (a.min(b), a.max(b));
            if let Some(&v) = mid.get(&key) { return Some(v); }
            let skin = lerp3(p.skin, q.skin, 0.5);
            let n = norm(add(p.normal, q.normal));
            let w = wmix(&part.weights[a as usize], &part.weights[b as usize], 0.5);
            let v = pins.len() as u32;
            pins.push(self.pin(part, skin, n, w, false, 0.5 * (p.covered + q.covered)));
            mid.insert(key, v);
            Some(v)
        });
        let mut sew = |t: [u32; 3]| part.poly(t.to_vec(), self.uv(part, t), mat);
        if let [Some(a), Some(b), Some(c)] = points {
            sew([a, b, c]);
            sew([tri[0], a, c]);
            sew([tri[1], b, a]);
            sew([tri[2], c, b]);
        } else if let Some(i) = (0..3).find(|&i| points[i].is_some() && points[(i + 2) % 3].is_none()) {
            let (a, b, c) = (tri[i], tri[(i + 1) % 3], tri[(i + 2) % 3]);
            let m = points[i].unwrap();
            sew([a, m, c]);
            if let Some(n) = points[(i + 1) % 3] {
                sew([m, b, n]);
                sew([m, n, c]);
            } else {
                sew([m, b, c]);
            }
        } else {
            sew(tri);
        }
    }

    /// Blend from chest grain into sleeve grain so the fold drops at the
    /// same rate all the way around when the arms come to rest.
    fn fold(&self, p: V) -> (f64, f64) {
        if self.g.kind != "foldover_sweater" { return (0., 0.); }
        let f = self.fit;
        let [sh, el, _] = f.arms[side(p)];
        let x = p[0].abs() / f.u;
        let sleeve = smooth01(-0.067, 0.018, x - sh[0].abs() / f.u);
        let run = mix(f.shoulder - p[1], dot(sub(p, sh), norm(sub(el, sh))), sleeve) / f.u;
        let centre = smooth01(0.186, 0., x);
        let front = smooth01(-0.043, 0.057, -p[2] / f.u);
        (smooth01(0.178, 0.113, run), run - 0.064 - centre * mix(0.003, 0.025, front))
    }

    fn outward(&self, p: V, n: V, fold: bool) -> V {
        let field = |q| if fold { self.fold(q).1 * self.fit.u } else { self.inside(q) };
        let outward = std::array::from_fn(|axis| {
            let mut d = [0.; 3];
            d[axis] = 0.0005 * self.fit.u;
            field(sub(p, d)) - field(add(p, d))
        });
        norm(sub(outward, mul(n, dot(outward, n))))
    }

    // Trace an inset contour over the relaxed cloth. The rounded return
    // spans the cut grain and has a shaded lip facing into the main panel.
    fn welts(&self, part: &mut Part, pins: &[Pin], mat: u32) {
        let kind = self.g.kind.as_str();
        let knit = matches!(kind, "foldover_sweater" | "hoodie" | "sweater");
        if self.fit.lod == HumanoidLod::Game && !knit { return; }
        let width = if knit { 0.0045 } else if kind == "tank" { 0.003 } else { 0.0034 };
        let trim = if kind == "tank" { 0.54 } else if kind == "jeans" { 0.22 } else { 0.04 };
        let dye = lerp3(self.g.color, self.g.accent_color, trim);
        let mut columns = BTreeMap::new();
        let profile: &[_] = if self.fit.lod == HumanoidLod::Game {
            &[(-0.88, 0.34, 1.), (0.43, 0.19, 0.46)]
        } else {
            &[(-1.44, -0.06, 0.78), (-0.49, 0.49, 1.), (0.16, 0.31, 0.67), (0.52, -0.11, 0.24)]
        };
        for i in 0..part.polys.len() {
            if i % 512 == 0 { mesh::pace(); }
            let src = &part.polys[i].vertices;
            let ids = [src[0], src[1], src[2]];
            let mut ends = [None; 2];
            for k in 0..3 {
                let (a, b) = (ids[k], ids[(k + 1) % 3]);
                let (p, q) = (&pins[a as usize], &pins[b as usize]);
                if (p.welt < 0.) == (q.welt < 0.) { continue; }
                let key = (a.min(b), a.max(b));
                ends[usize::from(p.welt < 0.)] = Some(key);
                columns.entry(key).or_insert_with(|| {
                    let t = p.welt / (p.welt - q.welt);
                    let skin = lerp3(p.skin, q.skin, t);
                    let centre = lerp3(part.positions[a as usize], part.positions[b as usize], t);
                    let w = wmix(&part.weights[a as usize], &part.weights[b as usize], t);
                    let n = norm(lerp3(p.normal, q.normal, t));
                    let roll = self.fold(skin).0;
                    let down = mul(self.outward(skin, n, roll > 0.5), -1.);
                    let radius = mix(width, 0.007, roll) * self.fit.u;
                    profile.iter().map(|&(along, lift, tone)| {
                        let offset = mul(add(mul(down, along), mul(n, lift * (1. - 0.28 * roll))), radius);
                        vertex(part, add(centre, offset), w.clone(), mul(dye, tone))
                    }).collect::<Vec<_>>()
                });
            }
            let [Some(a), Some(b)] = ends else { continue };
            let (left, right) = (&columns[&a], &columns[&b]);
            for j in 1..left.len() {
                let [a, b, c, d] = [left[j - 1], right[j - 1], right[j], left[j]];
                for tri in [[a, b, c], [c, d, a]] {
                    part.poly(tri.to_vec(), self.uv(part, tri), mat);
                }
            }
        }
    }

    // Drop a continuous hem from the high hip. Below the saddle the skin
    // branches into two legs, while a long shirt or coat stays in one piece.
    fn tail(&self, body: &Part, yoke: f64, covered: &[f64], overlap: f64) -> Vec<Contour> {
        let u = self.fit.u;
        if self.bottom || self.g.open || self.g.kind == "bodysuit" || yoke - self.hem < 0.042 * u { return Vec::new(); }
        let trunk = |p| self.fit.armhole(p) < 0.;
        if body.positions.iter().zip(covered).any(|(&p, &d)|
            d > overlap && (p[1] - yoke).abs() < 0.025 * u && trunk(p)) { return Vec::new(); }
        let profile: &[f64] = if self.fit.lod == HumanoidLod::Game { &[0.48, 0.91, 1.] }
            else { &[0.20, 0.44, 0.67, 0.86, 0.96, 1.] };
        let heights: Vec<_> = profile.iter().map(|&t| mix(yoke, self.hem, t)).collect();
        Contour::slices(body, &heights, trunk).into_iter().collect::<Option<Vec<_>>>().unwrap_or_default()
    }

    fn drop_tail(&self, part: &mut Part, mat: u32, yoke: f64, sections: &[Contour], edges: &[(u32, u32)]) {
        let u = self.fit.u;
        let mut columns = BTreeMap::new();
        let thighs = [13, 17].map(crate::character_mesh::w1);
        for &(a, b) in edges {
            for index in [a, b] {
                if columns.contains_key(&index) { continue; }
                let top = part.positions[index as usize];
                let dir = norm([top[0], 0., top[2]]);
                let angle = dir[0].patan2(-dir[2]);
                let mut column = vec![index];
                // Across the fly the body is anchored to the pelvis,
                // but the shirt is supported by both raised thighs.
                let front = smooth01(0., 0.48, -dir[2]);
                let support = wmix(&thighs[0], &thighs[1], smooth01(-0.49, 0.49, dir[0]));
                for contour in sections {
                    let Anchor { mut p, w } = contour.ray([0.; 3], dir);
                    let t = (yoke - p[1]) / (yoke - self.hem);
                    let w = wmix(&w, &support, 0.74 * front * smooth01(0., 0.93, t));
                    let wave = (7. * angle + 1.2 * (3. * angle).psin() + t * 0.6).psin();
                    let swing = 0.006 * u + 0.22 * self.slack * wave;
                    let room = self.slack.max(dot(sub(top, p), dir) + t * swing);
                    p = add(p, mul(dir, room));
                    let tail = if self.g.kind == "shirt" { 0.025 * u * (1. - front) * smooth01(0.10 * u, 0., p[0].abs()) } else { 0. };
                    p[1] = mix(top[1], self.hem, t) - tail * t * t;
                    let seam = smooth01(0.85, 0.96, t) * smooth01(1., 0.96, t);
                    let dye = mul(self.g.color, 1. - 0.16 * seam + 0.058 * t * wave);
                    column.push(vertex(part, p, w, dye));
                }
                let end = *column.last().unwrap() as usize;
                let p = add(part.positions[end], mul(sub([0., 0.6, 0.], dir), 0.006 * u));
                let w = part.weights[end].clone();
                column.push(vertex(part, p, w, mul(self.g.color, 0.48)));
                columns.insert(index, column);
            }
            let (left, right) = (&columns[&a], &columns[&b]);
            for j in 1..left.len() {
                let [a, b, c, d] = [right[j - 1], left[j - 1], left[j], right[j]];
                for tri in [[a, b, c], [c, d, a]] {
                    part.poly(tri.to_vec(), self.uv(part, tri), mat);
                }
            }
        }
    }

    pub fn cut(&self, part: &mut Part, body: &Part, normals: &[V], mat: u32, covered: &[f64], cut: &mut [f64]) -> detail::Front {
        let mut mapped = vec![u32::MAX; body.positions.len()];
        let mut crossings = BTreeMap::new();
        let mut midpoints = BTreeMap::new();
        let mut pins = Vec::new();
        let mut edges = Vec::new();
        let overlap = 0.018 * self.fit.u;
        let yoke = self.fit.hip + 0.008 * self.fit.u;
        let sections = self.tail(body, yoke, covered, overlap);
        let mut seam = Vec::new();
        let mut distance = Vec::with_capacity(body.positions.len());
        for (i, &p) in body.positions.iter().enumerate() {
            if i % 512 == 0 { mesh::pace(); }
            let own = self.inside(p);
            let fitted = if sections.is_empty() { own } else { own.min((p[1] - yoke).max(self.fit.armhole(p))) };
            distance.push(fitted);
            cut[i] = own;
        }
        for (i, face) in body.polys.iter().enumerate() {
            if i % 512 == 0 { mesh::pace(); }
            let src = &face.vertices;
            // Cull whole covered faces. Intersecting both cuts on the same
            // edge can otherwise lose the cloth between two negative ends.
            if src.iter().all(|&a| distance[a as usize] < 0.) ||
                src.iter().all(|&a| covered[a as usize] > overlap) { continue; }
            for pair in src[1..].windows(2) {
                let v = [src[0], pair[0], pair[1]].map(|x| x as usize);
                let mut out = [0u32; 4];
                let mut count = 0;
                for k in 0..3 {
                    let (a, b) = (v[k], v[(k + 1) % 3]);
                    if distance[a] >= 0. {
                        if mapped[a] == u32::MAX {
                            mapped[a] = pins.len() as u32;
                            let edge = distance[a] == 0.;
                            pins.push(self.pin(part, body.positions[a], normals[a], body.weights[a].clone(), edge, covered[a]));
                        }
                        out[count] = mapped[a];
                        count += 1;
                    }
                    if (distance[a] < 0.) == (distance[b] < 0.) || distance[a] == 0. || distance[b] == 0. { continue; }
                    out[count] = *crossings.entry((a.min(b), a.max(b))).or_insert_with(|| {
                        let mut t = distance[a] / (distance[a] - distance[b]);
                        let id = pins.len() as u32;
                        // The neckline can turn within one edge. Refine the
                        // crossing on that edge without detaching the skin.
                        if !self.bottom && (self.g.open || body.positions[a][1] > self.fit.shoulder - 0.18 * self.fit.u) &&
                            distance[a] == cut[a] && distance[b] == cut[b] {
                            let (mut lo, mut hi) = (0., 1.);
                            let (mut x, mut y) = (distance[a], distance[b]);
                            for _ in 0..4 {
                                let mid = self.inside(lerp3(body.positions[a], body.positions[b], t));
                                if mid.abs() < 1e-6 * self.fit.u { break; }
                                if (x < 0.) == (mid < 0.) { lo = t; x = mid; }
                                else { hi = t; y = mid; }
                                t = mix(lo, hi, x / (x - y));
                            }
                        }
                        let p = lerp3(body.positions[a], body.positions[b], t);
                        let n = norm(lerp3(normals[a], normals[b], t));
                        let w = wmix(&body.weights[a], &body.weights[b], t);
                        let outer = mix(covered[a].max(-self.fit.u), covered[b].max(-self.fit.u), t);
                        pins.push(self.pin(part, p, n, w, true, outer));
                        id
                    });
                    count += 1;
                }
                if count < 3 { continue; }
                for k in 0..count {
                    let (a, b) = (out[k], out[(k + 1) % count]);
                    let (l, r) = (&pins[a as usize], &pins[b as usize]);
                    let at_yoke = |p: &Pin| p.edge && (p.skin[1] - yoke).abs() < 1e-6 * self.fit.u;
                    if !sections.is_empty() && at_yoke(l) && at_yoke(r) { seam.push((a, b)); }
                    else if l.binding && r.binding { edges.push((a, b)); }
                }
                for pair in out[1..count].windows(2) {
                    let tri = [out[0], pair[0], pair[1]];
                    self.stitch(part, &mut pins, &mut midpoints, tri, mat);
                }
            }
        }
        drape(part, &pins);
        self.welts(part, &pins, mat);
        self.drop_tail(part, mat, yoke, &sections, &seam);
        // Turn back the exposed hems and armholes. The backing meets the
        // skin, closing even a nearly edge-on opening.
        let mut rolled = vec![None; pins.len()];
        for (a, b) in edges {
            for id in [a, b] {
                let i = id as usize;
                if rolled[i].is_some() { continue; }
                let pin = &pins[i];
                let u = self.fit.u;
                let trim = if self.g.kind == "tank" { 0.14 } else { 0.10 };
                let dye = lerp3(self.g.color, self.g.accent_color, trim);
                let inner = sub(pin.skin, mul(pin.normal, 0.001 * u));
                let w = part.weights[i].clone();
                let ridge = if self.fit.lod == HumanoidLod::Game {
                    id
                } else {
                    let tangent = self.outward(pin.skin, pin.normal, false);
                    let lapel = self.has_lapels() && pin.skin[1] > self.fit.shoulder - 0.065 * u;
                    let width = if lapel { 0.001 } else { 0.0018 };
                    let outer = add(pin.rest, mul(add(pin.normal, mul(tangent, 1.8)), width * u));
                    vertex(part, outer, w.clone(), dye)
                };
                // Grow the collar stand and fall from the actual neckline.
                // At the clavicles the raised edge runs into the lapels.
                let [x, y, z] = pin.skin;
                let rise = if self.has_lapels() {
                    smooth01(-0.029, 0.018, (y - self.fit.shoulder) / u) * smooth01(-0.092, -0.011, z / u)
                        * smooth01(0.118, 0.081, x.abs() / u)
                } else { 0. };
                let (stand, fall) = if rise > 0. {
                    let radial = norm([x, 0., z - 0.007 * u]);
                    let up = add(pin.rest, mul(add(mul(radial, 0.002), [0., 0.022, 0.]), rise * u));
                    let out = add(pin.rest, mul(add(mul(radial, 0.016), [0., 0.001, 0.]), rise * u));
                    (vertex(part, up, w.clone(), dye), vertex(part, out, w.clone(), mul(self.g.color, 0.79)))
                } else { (ridge, ridge) };
                let backing = vertex(part, inner, w, mul(self.g.color, 0.48));
                rolled[i] = Some((ridge, backing, stand, fall));
            }
            let Some((ar, ai, ac, af)) = rolled[a as usize] else { continue };
            let Some((br, bi, bc, bf)) = rolled[b as usize] else { continue };
            let width = length(sub(part.positions[a as usize], part.positions[b as usize])) * 16.;
            if a != ar {
                quad(part, [b, a, ar, br], [[0., 0.], [width, 0.], [width, 0.04], [0., 0.04]], mat);
            }
            if ac != ar || bc != br {
                quad(part, [br, ar, af, bf], [[0., 0.], [width, 0.], [width, 0.42], [0., 0.42]], mat);
                quad(part, [bf, af, ac, bc], [[0., 0.42], [width, 0.42], [width, 0.96], [0., 0.96]], mat);
            }
            quad(part, [bc, ac, ai, bi], [[0., 0.04], [width, 0.04], [width, 0.26], [0., 0.26]], mat);
        }
        // A turned waistband stays under the hem above it. Exclude
        // tucked faces from the support for raised fly and pocket trim.
        detail::Front::select(part, |i| !self.bottom || pins.get(i)
            .is_some_and(|p| p.covered < -0.003 * self.fit.u))
    }
}

/// Jacobi fairing with fixed cut lines and a unilateral contact constraint.
/// The tangent projection stays local so the skin binding remains valid.
fn drape(part: &mut Part, pins: &[Pin]) {
    let mut neighbors = vec![Vec::new(); pins.len()];
    for face in &part.polys {
        let a = &face.vertices;
        for i in 0..a.len() { neighbors[a[i] as usize].push(a[(i + 1) % a.len()] as usize); }
    }
    let mut next = part.positions.clone();
    for _ in 0..4 {
        for (i, pin) in pins.iter().enumerate() {
            if i % 512 == 0 { mesh::pace(); }
            if pin.edge || neighbors[i].is_empty() { continue; }
            let mut sum = [0.; 3];
            for &j in &neighbors[i] { sum = add(sum, part.positions[j]); }
            let avg = mul(sum, 1. / neighbors[i].len() as f64);
            let delta = sub(avg, pin.rest);
            let normal = dot(delta, pin.normal);
            let tangent = sub(delta, mul(pin.normal, normal));
            let lift = (0.53 * normal).min(0.35 * pin.clearance);
            let candidate = add(pin.rest, add(mul(tangent, 0.12), mul(pin.normal, lift)));
            let gap = dot(sub(candidate, pin.skin), pin.normal);
            next[i] = add(candidate, mul(pin.normal, (pin.clearance - gap).max(0.)));
        }
        std::mem::swap(&mut part.positions, &mut next);
    }
}
