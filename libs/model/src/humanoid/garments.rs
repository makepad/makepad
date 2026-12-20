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
    u: f64,
    shoulder: f64,
    neck: f64,
    hip: f64,
    waist: f64,
    arms: [[V; 3]; 2],
    legs: [[V; 4]; 2],
}
impl Measures {
    fn new(joints: &[V], u: f64) -> Self {
        let arms = [[joints[6], joints[7], joints[8]], [joints[10], joints[11], joints[12]]];
        let legs = [[joints[13], joints[14], joints[15], joints[16]], [joints[17], joints[18], joints[19], joints[20]]];
        let shoulder = (arms[0][0][1] + arms[1][0][1]) * 0.5;
        let hip = (legs[0][0][1] + legs[1][0][1]) * 0.5;
        let neck = (joints[4][1] - shoulder).max(0.) * 0.42;
        Self { u, shoulder, neck, hip, waist: mix(hip, shoulder, 0.30), arms, legs }
    }

    /// The diagonal boundary separates the sleeve from the side seam even
    /// on a broad torso. Positive coordinates are on the sleeve.
    fn armhole(&self, p: V) -> f64 {
        let sh = self.arms[side(p)][0];
        p[0].abs() - sh[0].abs() + (p[1] - sh[1]).min(0.) * 0.53 + 0.014 * self.u
    }
}

pub(super) fn build(spec: &HumanoidSpec, body: &mut Part, joints: &[V],
    materials: &mut Vec<SurfaceMaterial>, limits: &Limits) -> Result<Vec<Part>> {
    if spec.outfit.is_empty() { return Ok(Vec::new()); }
    if joints.len() < 21 { return Err(crate::Error::Invalid("garments need a complete humanoid rig")); }
    let fit = Measures::new(joints, spec.body.normalized().height / 173.);
    let mut swatches = Swatches::new(spec, materials, limits);
    let mut parts = Vec::new();
    let mut covered = vec![f64::NEG_INFINITY; body.positions.len()];
    let mut cut = covered.clone();
    let mut hidden = vec![false; body.polys.len()];
    let mut layers: Vec<_> = spec.outfit.iter().rev().collect();
    // Work inwards. A small allowance under the outer cut keeps openings
    // closed when the skeleton bends, without retaining every hidden layer.
    layers.sort_by_key(|g| match g.kind.as_str() {
        "boots" | "heels" | "loafers" | "sneakers" | "barefoot" => 0,
        "jacket" | "blazer" | "tactical_vest" => 1,
        "sweater" | "foldover_sweater" | "hoodie" => 2,
        "shirt" | "tank" | "tshirt" => 3,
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
        let mat = swatches.get(Fabric::parse(&g.material)?)?;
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
                pattern.cut(&mut part, body, normals, mat, &covered, &mut cut);
                if !part.is_empty() { detail::finish(&mut part, &pattern, mat, &mut swatches)?; }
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
    let mut hidden = hidden.into_iter();
    body.polys.retain(|_| !hidden.next().unwrap_or(false));
    Ok(parts)
}
