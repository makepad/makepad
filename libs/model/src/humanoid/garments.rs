//! Tailoring on the evaluated bind surface. A signed pattern cut follows
//! the body's triangulation and interpolates its skin across every cut edge.
//! Skirts bridge both legs on measured sections. Shoes have their own last.
#![forbid(unsafe_code)]

use super::anatomy::tint as vertex;
use super::params::{Color, GarmentSpec, HumanoidLod, HumanoidSpec};
use crate::character_mesh::{lerp3, mix, norm, smooth01, wmix, Part, W};
use crate::transform::{add, cross, dot, length, mul, sub, Vector3 as V};
use crate::{mesh, Limits, Result, SurfaceMaterial};
use makepad_csg_math::portable::PortableFloat;
use std::f64::consts::{PI, TAU};

mod detail;
mod fabric;
mod panels;
mod sections;
#[cfg(test)]
mod tests;

use fabric::{Fabric, Swatches};
pub(super) use sections::Band;

#[derive(Clone)]
struct Anchor { p: V, w: W }

impl Anchor {
    fn between(&self, b: &Self, t: f64) -> Self {
        Self { p: lerp3(self.p, b.p, t), w: wmix(&self.w, &b.w, t) }
    }
}

/// Front and back seam allowances get their own UVs. Triangles keep the
/// fold line well-defined even when adjacent pattern rows turn sharply.
fn quad(part: &mut Part, [a, b, c, d]: [u32; 4], uv: [[f64; 2]; 4], mat: u32) {
    part.poly(vec![a, b, c], vec![uv[0], uv[1], uv[2]], mat);
    part.poly(vec![c, d, a], vec![uv[2], uv[3], uv[0]], mat);
}

/// Drape a second, smaller pattern on a finished panel or shoe last.
/// A missed projection at an open edge leaves that cell unsewn.
fn patch(part: &mut Part, mat: u32, nx: usize, ny: usize,
    sample: impl Fn(&Part, f64, f64) -> Option<(Anchor, V, [f64; 2], Color)>) {
    let mut last: Vec<Option<(u32, [f64; 2])>> = vec![None; nx + 1];
    let mut row = last.clone();
    for j in 0..=ny {
        row.fill(None);
        for i in 0..=nx {
            let Some((pin, axis, uv, dye)) = sample(part, i as f64 / nx as f64, j as f64 / ny as f64) else { continue };
            row[i] = Some((vertex(part, pin.p, pin.w, dye), uv));
            if i == 0 { continue; }
            let [Some(a), Some(b), Some(c), Some(d)] = [last[i - 1], last[i], row[i], row[i - 1]] else { continue };
            let p = [a, b, c].map(|(k, _)| part.positions[k as usize]);
            let normal = cross(sub(p[1], p[0]), sub(p[2], p[0]));
            let cell = if dot(normal, axis) >= 0. { [a, b, c, d] } else { [d, c, b, a] };
            quad(part, cell.map(|v| v.0), cell.map(|v| v.1), mat);
        }
        std::mem::swap(&mut last, &mut row);
    }
}

fn rivet(part: &mut Part, mat: u32, pin: Anchor, axis: V, size: f64, centre: Color, rim: Color) {
    let x = norm(cross(axis, if axis[1].abs() < 0.93 { [0., 1., 0.] } else { [1., 0., 0.] }));
    let y = cross(axis, x);
    let first = vertex(part, pin.p, pin.w.clone(), centre);
    for k in 0..8 {
        let (s, c) = (TAU * k as f64 / 8.).psin_cos();
        let radius = add(mul(x, c), mul(y, s));
        vertex(part, add(pin.p, mul(sub(radius, mul(axis, 0.22)), size)), pin.w.clone(), rim);
    }
    for k in 0..8 {
        part.poly(vec![first, first + 1 + k, first + 1 + (k + 1) % 8], vec![[0.5, 0.5], [0., 0.], [1., 0.]], mat);
    }
}

fn side(p: V) -> usize { usize::from(p[0] >= 0.) }

/// Dimensions are in metres in the standard A bind, +Y up, -Z forward.
struct Measures {
    lod: HumanoidLod,
    u: f64,
    shoulder: f64,
    neck: f64,
    hip: f64,
    /// Upper edge of the trousers, below the natural waist.
    waistband: f64,
    arms: [[V; 3]; 2],
    legs: [[V; 4]; 2],
}
impl Measures {
    fn new(joints: &[V], u: f64, lod: HumanoidLod) -> Self {
        let arms = [[joints[6], joints[7], joints[8]], [joints[10], joints[11], joints[12]]];
        let legs = [[joints[13], joints[14], joints[15], joints[16]], [joints[17], joints[18], joints[19], joints[20]]];
        let shoulder = (arms[0][0][1] + arms[1][0][1]) * 0.5;
        let hip = (legs[0][0][1] + legs[1][0][1]) * 0.5;
        let neck = (joints[4][1] - shoulder).max(0.) * 0.42;
        Self { lod, u, shoulder, neck, hip, waistband: mix(hip, shoulder, 0.30), arms, legs }
    }

    /// The diagonal boundary separates the sleeve from the side seam even
    /// on a broad torso. Positive coordinates are on the sleeve.
    fn armhole(&self, p: V) -> f64 {
        let sh = self.arms[side(p)][0];
        p[0].abs() - sh[0].abs() + (p[1] - sh[1]).min(0.) * 0.53 + 0.014 * self.u
    }
}

/// Fit the load to the outermost layer. Follow the shoulder and ribs
/// with the same skin weights as the garment under the webbing.
pub(super) fn backpack(parts: &[Part], form: &super::anatomy::Form, fabric: u32, trim: u32) -> (Part, V) {
    use crate::character_mesh::{rounded_box, w1, ID3};
    let (u, sh) = (form.u, form.shoulder);
    let f = Measures::new(&form.joints, u, form.head.lod);
    let coat = parts.iter().skip(1).find(|p| matches!(p.name.as_str(),
        "jacket" | "blazer" | "hoodie" | "shirt" | "tshirt" | "mockneck" | "sweater" | "tank" |
        "foldover_sweater" | "tactical_vest" | "gi" | "armor" | "bodysuit")).unwrap_or(&parts[0]);
    let path: [(f64, f64); 9] = [
        (0.091, 0.79),
        (0.138, 0.82), (0.177, 0.95), (0.204, 1.16), (0.227, 1.45), (0.237, 1.75),
        (0.247, 2.07), (0.253, 2.38), (0.256, 2.69),
    ];
    let heights = path.map(|(drop, _)| sh - drop * u);
    let sections = sections::Contour::slices(coat, &heights, |p| f.armhole(p) < 0.);
    let back = sections.iter().flatten().map(|section| section.at([0., 0., 1.]).p[2])
        .fold(0.095 * u, f64::max);
    let c = [0., sh - 0.148 * u, back + 0.062 * u];
    let mut part = Part::new("backpack").hard(56.);
    rounded_box(&mut part, c, mul([0.118, 0.15, 0.067], u), ID3, 3.2, w1(2), fabric, 12);
    rounded_box(&mut part, add(c, mul([0., -0.066, 0.061], u)), mul([0.094, 0.06, 0.026], u),
        ID3, 3.5, w1(2), trim, 10);
    for (arm, sign) in f.arms.iter().zip([-1., 1.]) {
        // Both selvages follow the slope of the shoulder and carry their
        // own bindings through the turn from the clavicle to the ribs.
        let across = [-1., 1.];
        let xs = across.map(|side| arm[0][0] * 0.59 + side * 0.016 * u);
        let arches = sections::Contour::shoulders(&[coat], &f, &xs);
        let attach = |x, y| {
            let pin = Anchor { p: add(c, mul([x, y, -0.024], u)), w: w1(2) };
            (pin, [0., 0., 1.])
        };
        let mut line = vec![across.map(|side| attach(0.073 * sign + side * 0.016, 0.062))];
        if let [Some(a), Some(b)] = arches.as_slice() {
            for i in 0..=12 {
                let t = PI * (1. - i as f64 / 12.);
                line.push([a, b].map(|edge| edge.strap(sh - 0.065 * u, t, 0.)));
            }
        }
        for (i, section) in sections.iter().enumerate() {
            let Some(section) = section else { continue };
            let (drop, angle) = path[i];
            let width = mix(0.016, 0.009, smooth01(0.13, 0.235, drop));
            let (s, cos) = angle.psin_cos();
            let radial = [sign * s, 0., -cos];
            let target = section.at(radial);
            line.push(std::array::from_fn(|k| {
                let edge = add(target.p, mul([cos, 0., sign * s], across[k] * width * u));
                let chest = [xs[k], heights[i], edge[2]];
                let ray = norm(lerp3([0., 0., -1.], radial, smooth01(0.091, 0.204, drop)));
                let aim = lerp3(chest, edge, smooth01(0.075, 0.174, drop));
                (section.ray(sub(aim, mul(ray, 0.072 * u)), ray), ray)
            }));
        }
        line.push(across.map(|side| attach(0.088 * sign - side * 0.009, -0.113)));
        let mut last = [0; 4];
        let mut v = 0.;
        for (i, edges) in line.iter().enumerate() {
            let row = [(0, 0.0058), (1, 0.0058), (1, 0.0007), (0, 0.0007)].map(|(k, offset)| {
                let (pin, axis) = &edges[k];
                part.vertex(add(pin.p, mul(*axis, offset * u)), pin.w.clone())
            });
            if i > 0 {
                let next = v + 10. * length(sub(edges[0].0.p, line[i - 1][0].0.p));
                sections::strip(&mut part, &last, &row, 0.81, v, next, fabric);
                v = next;
            }
            last = row;
        }
    }
    (part, add(c, [0., 0., 0.07 * u]))
}

pub(super) fn build(spec: &HumanoidSpec, body: &mut Part, joints: &[V], u: f64,
    materials: &mut Vec<SurfaceMaterial>, limits: &Limits) -> Result<Vec<Part>> {
    if spec.outfit.is_empty() { return Ok(Vec::new()); }
    if joints.len() < 21 { return Err(crate::Error::Invalid("garments need a complete humanoid rig")); }
    let fit = Measures::new(joints, u, spec.lod);
    let mut swatches = Swatches::new(spec, materials, limits);
    let mut parts = Vec::new();
    let mut covered = vec![f64::NEG_INFINITY; body.positions.len()];
    let mut cut = covered.clone();
    let mut hidden = vec![false; body.polys.len()];
    let trousers: Vec<_> = spec.outfit.iter().filter(|g| g.kind == "gi").map(|g| GarmentSpec {
        kind: "trousers".into(), hem: Some(0.84), ease: 0.36, ..g.clone()
    }).collect();
    let mut layers: Vec<_> = spec.outfit.iter().rev().chain(&trousers)
        .filter(|g| g.kind != "belt" && !super::accessories::is_accessory(&g.kind)).collect();
    // Work inwards. A small allowance under the outer cut keeps openings
    // closed when the skeleton bends, without retaining every hidden layer.
    layers.sort_by_key(|g| match g.kind.as_str() {
        "boots" | "heels" | "loafers" | "sneakers" | "barefoot" => 0,
        "jacket" | "blazer" | "tactical_vest" | "armor" | "overalls" => 1,
        "sweater" | "foldover_sweater" | "hoodie" => 2,
        "shirt" | "tank" | "tshirt" | "mockneck" | "gi" => 3,
        "pleated_skirt" | "pencil_skirt" => 4,
        "bodysuit" => 6,
        _ => 5,
    });
    let mut normals = None;
    for g in layers {
        mesh::pace();
        let kind = g.kind.as_str();
        if kind == "barefoot" { continue; }
        cut.fill(f64::NEG_INFINITY);
        let fabric = Fabric::parse(&g.material)?;
        let mat = swatches.get(fabric)?;
        let crease = match kind {
            "pleated_skirt" => 39.,
            "boots" | "heels" | "loafers" | "sneakers" => 52.,
            _ => 74.,
        };
        let mut part = Part::new(kind).hard(crease);
        match kind {
            "sneakers" | "boots" | "heels" | "loafers" => {
                let rubber = swatches.get(Fabric::Rubber)?;
                let metal = if matches!(kind, "boots" | "sneakers") { swatches.get(Fabric::Metal)? } else { mat };
                sections::shoes(&mut part, &fit, g, spec.lod, mat, rubber, metal, body, &mut cut);
            }
            "pleated_skirt" | "pencil_skirt" => {
                sections::skirt(&mut part, &fit, g, spec.lod, mat, body, &mut cut, limits)?;
            }
            _ => {
                let pattern = panels::Pattern::draft(g, &fit)?;
                let normals = normals.get_or_insert_with(|| panels::body_normals(body));
                let surface = pattern.cut(&mut part, body, normals, mat, &covered, &mut cut);
                if !part.is_empty() { detail::finish(&mut part, &surface, &pattern, mat, &mut swatches)?; }
            }
        }
        let repeat = fabric.repeat();
        if repeat != 1. {
            for poly in &mut part.polys {
                if poly.material != mat { continue; }
                for uv in &mut poly.uvs {
                    uv[0] /= repeat;
                    uv[1] /= repeat;
                }
            }
        }
        // A triangle across the gap between a short top and waistband can
        // have all three corners covered, but by different garments.
        for (face, hide) in body.polys.iter().zip(&mut hidden) {
            *hide |= face.vertices.iter().all(|&v| cut[v as usize] > 0.006 * fit.u);
        }
        for (outer, &inner) in covered.iter_mut().zip(&cut) { *outer = (*outer).max(inner); }
        if !part.is_empty() { parts.push(part); }
    }
    for g in spec.outfit.iter().filter(|g| matches!(g.kind.as_str(), "overalls" | "belt" | "gi")) {
        let dressed: Vec<_> = std::iter::once(&*body).chain(&parts).collect();
        let mat = swatches.get(Fabric::parse(&g.material)?)?;
        let metal = swatches.get(Fabric::Metal)?;
        let mut part = Part::new(if g.kind == "overalls" { "bib" } else { "belt" }).hard(54.);
        if g.kind == "overalls" {
            sections::bib(&mut part, &dressed, &fit, g, mat, metal);
        } else {
            sections::belt(&mut part, &dressed, &fit, g, mat, metal);
        }
        if !part.is_empty() { parts.push(part); }
    }
    let mut hidden = hidden.into_iter();
    body.polys.retain(|_| !hidden.next().unwrap_or(false));
    Ok(parts)
}
