//! Eyewear and hats share the orbital and cranial fit with the face and groom.
#![forbid(unsafe_code)]

use super::anatomy::{join, tint, tip, SIDES};
use super::face::Head;
use super::params::{Color, GarmentSpec, HumanoidLod, HumanoidSpec};
use super::skin::solid;
use crate::character_mesh::{mix, tube, w1, Cap, Part, Ring};
use crate::transform::{lerp, mul, sub, Vector3 as V};
use crate::SurfaceMaterial;
use makepad_csg_math::portable::PortableFloat;
use std::f64::consts::TAU;

pub(super) fn is_accessory(kind: &str) -> bool {
    matches!(kind, "glasses" | "sunglasses" | "cap" | "beanie" | "headband")
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Cover { None, Band, Hat }

impl Cover {
    pub fn fit(spec: &HumanoidSpec) -> Self {
        if spec.outfit.iter().any(|g| matches!(g.kind.as_str(), "cap" | "beanie")) { Self::Hat }
        else if spec.outfit.iter().any(|g| g.kind == "headband") { Self::Band }
        else { Self::None }
    }
}

pub(super) fn band_height(cosine: f64) -> f64 { 137. + 16. * cosine }

pub(super) fn build(spec: &HumanoidSpec, head: &Head, parts: &mut Vec<Part>, materials: &mut Vec<SurfaceMaterial>) {
    let mut cloth = None;
    let mut frame = None;
    let mut glass = None;
    let mut add = |value| {
        let id = spec.material_base + materials.len() as u32;
        materials.push(value);
        id
    };
    for g in &spec.outfit {
        if !is_accessory(&g.kind) { continue; }
        let mut part = Part::new(&g.kind).hard(54.);
        if matches!(g.kind.as_str(), "glasses" | "sunglasses") {
            let frame = *frame.get_or_insert_with(|| add(solid([1.; 3], 0.294)));
            let lens = if g.kind == "sunglasses" {
                Some(*glass.get_or_insert_with(|| {
                    let mut m = solid([1.; 3], 0.137);
                    m.metallic = 0.32;
                    m.shading = Some(makepad_gltf::GlbShading { clearcoat: 0.61, ..Default::default() });
                    m.optics.clearcoat_roughness = 0.093;
                    add(m)
                }))
            } else { None };
            glasses(&mut part, head, g, frame, lens);
        } else {
            let mat = *cloth.get_or_insert_with(|| {
                let mut m = solid([1.; 3], if g.kind == "beanie" { 0.93 } else { 0.81 });
                m.double_sided = true;
                add(m)
            });
            hat(&mut part, head, g, mat);
        }
        parts.push(part);
    }
}

// A curved temple or bridge, with its ends let into the frame.
fn bar(part: &mut Part, head: &Head, path: &[V], radius: f64, color: Color, mat: u32) {
    let first = part.positions.len();
    let rings: Vec<_> = path.iter().enumerate().map(|(i, &[x, y, d])| {
        let axis = sub(path[(i + 1).min(path.len() - 1)], path[i.saturating_sub(1)]);
        let r = head.k * radius;
        Ring::around(head.point(x, y, d), [axis[0], axis[1], -axis[2]], [0., 1., 0.], r, 0.79 * r, w1(4))
    }).collect();
    tube(part, &rings, 6, Cap::Open, Cap::Open, &|_, _| mat, 1., 0., None);
    for c in &mut part.colors[first..] { *c = [color[0], color[1], color[2], 1.]; }
}

fn glasses(part: &mut Part, head: &Head, g: &GarmentSpec, frame: u32, lens: Option<u32>) {
    let w = head.width;
    let x0 = head.eye_center();
    let width = x0 - 6.6 * w;
    let flare = if lens.is_some() { (61.8 * w - x0 - width).max(0.) } else { 0. };
    let rise = if lens.is_some() { 18.4 } else { 16.8 };
    let bridge = 99.3 + 4.7 * head.face.nose_bridge;
    let depth = |x: f64, y: f64| bridge - 0.0044 * (x / w).powi(2) - 0.003 * (y - 108.).powi(2);
    let count = if head.lod == HumanoidLod::Game { 18 } else { 32 };
    for (s, _) in SIDES {
        let point = |angle: f64, r: f64, offset: f64| {
            let (sin, cos) = (-s * angle).psin_cos();
            let rounded = |x: f64| x.signum() * x.abs().ppowf(0.78);
            let lateral = width * rounded(cos) + flare * cos.max(0.);
            let x = s * (x0 + r * lateral * (1. + 0.118 * sin));
            let y = 108.6 + rise * r * rounded(sin) + 1.23 * cos;
            head.point(x, y, depth(x, y) + offset)
        };
        let mut last = Vec::new();
        // Bevels share the same curve as the inset, slightly convex lens.
        for (i, (r, d, shade)) in [(1.02, -2.7, 0.68), (1.039, 0.4, 0.87),
            (0.979, 1.69, 1.25), (0.883, 1.29, 1.), (0.873, -0.5, 0.68)].into_iter().enumerate() {
            let row: Vec<_> = (0..count).map(|k| {
                let a = TAU * k as f64 / count as f64;
                tint(part, point(a, r, d), w1(4), mul(g.color, shade))
            }).collect();
            if i > 0 { join(part, &last, &row, frame, (i - 1) as f64 / 4., i as f64 / 4.); }
            last = row;
        }
        if let Some(lens) = lens {
            let mut inside = Vec::new();
            for r in [0.892, 0.532] {
                let row: Vec<_> = (0..count).map(|k| {
                    let a = TAU * k as f64 / count as f64;
                    let p = point(a, r, 0.39 + 0.71 * (1. - r * r));
                    let y = head.local(p)[1];
                    let dye = mul(g.accent_color, 1.4 - 0.027 * (y - 91.));
                    let reflection = 0.074 * (-((y - 111.) / 5.3).powi(2)).pexp();
                    tint(part, p, w1(4), lerp(dye, [0.58, 0.68, 0.8], reflection))
                }).collect();
                if !inside.is_empty() { join(part, &inside, &row, lens, 0., 0.5); }
                inside = row;
            }
            let center = tint(part, head.point(s * x0, 108.6, depth(x0, 108.6) + 1.1), w1(4),
                lerp(g.accent_color, [0.58, 0.68, 0.8], 0.051));
            tip(part, &inside, center, lens, 0.5);
        }
        let outer = s * (x0 + width + flare);
        let ear = s * 73.2 * w;
        bar(part, head, &[[outer * 0.974, 115., depth(outer, 115.) - 0.8], [s * 66. * w, 115., 75.],
            [ear, 115., 43.], [ear, 117., 4.], [ear * 0.98, 113., -8.], [ear * 0.96, 93., -21.]],
            2.24, g.color, frame);
    }
    bar(part, head, &[[-8.3 * w, 110., bridge], [-4.6 * w, 113., bridge + 0.7], [0., 113.8, bridge + 1.],
        [4.6 * w, 113., bridge + 0.7], [8.3 * w, 110., bridge]], 1.92, g.color, frame);
}

fn hat(part: &mut Part, head: &Head, g: &GarmentSpec, mat: u32) {
    let band = g.kind == "headband";
    let knit = g.kind == "beanie";
    let count = if head.lod == HumanoidLod::Game { 32 } else { 52 };
    let mut last = Vec::new();
    let rows = if band { 4 } else { 10 };
    for j in 0..=rows {
        let mut row = Vec::new();
        for k in 0..count {
            let a = std::f64::consts::PI - TAU * k as f64 / count as f64;
            let base = band_height(a.pcos());
            let (y, lift) = if band {
                let (dy, r) = [(-10., 2.2), (-9., 5.7), (0., 6.91), (9., 5.9), (10., 2.4)][j];
                (base + dy, r)
            } else {
                let t = (j as f64 - 2.).max(0.) / (rows - 1) as f64;
                let rise = (t * TAU / 4.).psin();
                let edge = base + if knit { -8. } else { -2. };
                let y = if j == 0 { edge - 5. } else if j == 1 { edge - 3. } else { mix(edge, 229., rise) };
                let lift = if j == 0 { 3.9 } else if knit { 11. + 15. * rise.powi(3) } else { 7.6 + 4.1 * rise };
                (y, lift)
            };
            let [x, y, d] = head.scalp(a, y, lift);
            let seam = (a * 3.).psin().abs();
            let dye = if j == 0 { mul(g.color, 0.56) }
                else if band && j == 1 { lerp(g.color, g.accent_color, 0.41) }
                else if !band && seam < 0.055 { mul(g.color, 0.79) } else { g.color };
            row.push(tint(part, head.point(x, y, d), w1(4), dye));
        }
        if j > 0 { join(part, &last, &row, mat, (j - 1) as f64 / rows as f64, j as f64 / rows as f64); }
        last = row;
    }
    if band { return; }
    let top = tint(part, head.point(0., if knit { 255. } else { 241. }, -6.5), w1(4), g.color);
    tip(part, &last, top, mat, 1.);
    if knit { return; }
    // A pitched bill follows the crown at its root, curls down at the
    // temples and turns under a contrasting bound edge.
    let mut last = Vec::new();
    for (j, (t, drop, shade)) in [(0., 0., 0.62), (0.54, 2., 1.), (1., 6., 1.), (1., 9., 0.57)].into_iter().enumerate() {
        let mut row = Vec::new();
        for k in 0..=16 {
            let q = k as f64 / 8. - 1.;
            let a = 1.16 * q;
            let [x, y, d] = head.scalp(a, band_height(a.pcos()) - 3., 6.2);
            let p = head.point(mix(x, q * 74. * head.width, t), y - drop - 7. * q * q * t,
                mix(d, 154. - 29. * q * q - 37. * q.powi(6), t));
            row.push(tint(part, p, w1(4), mul(g.color, shade)));
            if j != 0 && k != 0 {
                part.poly(vec![last[k - 1], last[k], row[k], row[k - 1]],
                    vec![[q - 0.125, t], [q, t], [q, t + 0.25], [q - 0.125, t + 0.25]], mat);
            }
        }
        last = row;
    }
}
