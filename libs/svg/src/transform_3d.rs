#![forbid(unsafe_code)]

//! CSS Transforms 2 functions on SVG elements: `translateZ()`, `translate3d()`, `scale3d()`,
//! `rotateX/Y()`, `rotate3d()`, `perspective()` and `matrix3d()`, and the parent's
//! `perspective` property. They fold into one column-major 4x4 matrix, which the SVG
//! rasterizer draws as the 2D affine map it gives the element's plane (z = 0) near the centre
//! of its reference box: exact when the plane stays parallel to the screen (a translation in
//! z under perspective is a uniform scale), a first-order fit when it tilts.
//!
//! Cost: a few 4x4 products per transformed element, only when it names a 3D function or
//! its parent sets `perspective`.

use crate::transform::Transform2d;
use crate::values::{parse_angle_deg, parse_f32, parse_len, SvgLen};

/// A column-major 4x4 matrix, as `matrix3d()` lists it.
pub type Mat4 = [f32; 16];

pub const IDENTITY4: Mat4 = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];

/// `a * b`: applies `b` first, then `a`.
pub fn mul4(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [0.0; 16];
    for c in 0..4 {
        for r in 0..4 {
            out[c * 4 + r] = (0..4).map(|k| a[k * 4 + r] * b[c * 4 + k]).sum();
        }
    }
    out
}

/// A 2D affine map as a 4x4 matrix that leaves z alone.
pub fn from_2d(t: &Transform2d) -> Mat4 {
    [t.a, t.b, 0.0, 0.0, t.c, t.d, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, t.e, t.f, 0.0, 1.0]
}

pub fn translate4(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = IDENTITY4;
    (m[12], m[13], m[14]) = (x, y, z);
    m
}

/// `perspective(d)`: lengths below 1px clamp to 1px (CSS Transforms 2 §13).
pub fn perspective4(d: f32) -> Mat4 {
    let mut m = IDENTITY4;
    m[11] = -1.0 / d.max(1.0);
    m
}

/// `rotate3d(x, y, z, angle)` (CSS Transforms 2 §13); a zero axis is the identity.
fn rotate4(x: f32, y: f32, z: f32, deg: f32) -> Mat4 {
    let len = (x * x + y * y + z * z).sqrt();
    if len == 0.0 || !len.is_finite() {
        return IDENTITY4;
    }
    let (x, y, z) = (x / len, y / len, z / len);
    let (s, c) = deg.to_radians().sin_cos();
    let t = 1.0 - c;
    [
        c + t * x * x, t * x * y + s * z, t * x * z - s * y, 0.0,
        t * x * y - s * z, c + t * y * y, t * y * z + s * x, 0.0,
        t * x * z + s * y, t * y * z - s * x, c + t * z * z, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ]
}

fn px(tok: &str) -> Option<f32> {
    match parse_f32(tok) {
        Some(v) => (v == 0.0).then_some(0.0),
        None => match parse_len(tok)? {
            SvgLen::Px(v) => Some(v),
            _ => None,
        },
    }
}

fn angle(tok: &str) -> Option<f32> {
    match parse_f32(tok) {
        Some(v) => (v == 0.0).then_some(0.0),
        None => parse_angle_deg(&tok.trim().to_ascii_lowercase()),
    }
}

fn scale_num(tok: &str) -> Option<f32> {
    match tok.trim().strip_suffix('%') {
        Some(p) => parse_f32(p).map(|v| v * 0.01),
        None => parse_f32(tok),
    }
}

/// The matrix of CSS 3D transform function `name` (lowercase) with arguments `args`.
pub(crate) fn parse_3d_fn(name: &str, args: &[&str]) -> Option<Mat4> {
    Some(match (name, args) {
        ("translatez", [z]) => translate4(0.0, 0.0, px(z)?),
        ("translate3d", [x, y, z]) => translate4(px(x)?, px(y)?, px(z)?),
        ("scalez", [z]) => {
            let mut m = IDENTITY4;
            m[10] = scale_num(z)?;
            m
        }
        ("scale3d", [x, y, z]) => {
            let mut m = IDENTITY4;
            (m[0], m[5], m[10]) = (scale_num(x)?, scale_num(y)?, scale_num(z)?);
            m
        }
        ("rotatex", [a]) => rotate4(1.0, 0.0, 0.0, angle(a)?),
        ("rotatey", [a]) => rotate4(0.0, 1.0, 0.0, angle(a)?),
        ("rotate3d", [x, y, z, a]) => rotate4(parse_f32(x)?, parse_f32(y)?, parse_f32(z)?, angle(a)?),
        ("perspective", [d]) if d.trim().eq_ignore_ascii_case("none") => IDENTITY4,
        ("perspective", [d]) => perspective4(px(d).filter(|d| *d >= 0.0)?),
        ("matrix3d", list) if list.len() == 16 => {
            let mut m = [0.0; 16];
            for (v, tok) in m.iter_mut().zip(list) {
                *v = parse_f32(tok)?;
            }
            m
        }
        _ => return None,
    })
}

/// The `perspective` property: `none`, or a non-negative length (below 1px clamps to 1px).
pub fn parse_perspective_prop(s: &str) -> Option<f32> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("none") {
        return None;
    }
    px(s).filter(|d| *d >= 0.0).map(|d| d.max(1.0))
}

/// The 2D affine map `m` gives the plane z = 0 around point `(cx, cy)`: its value there and
/// its derivative. A point behind the viewer (w <= 0) is not drawn: the map collapses.
pub fn flatten(m: &Mat4, cx: f32, cy: f32) -> Transform2d {
    let x = m[0] * cx + m[4] * cy + m[12];
    let y = m[1] * cx + m[5] * cy + m[13];
    let w = m[3] * cx + m[7] * cy + m[15];
    if !(w > 0.0) || !w.is_finite() {
        return Transform2d::from_array([0.0; 6]);
    }
    let w2 = w * w;
    let (a, c) = ((m[0] * w - x * m[3]) / w2, (m[4] * w - x * m[7]) / w2);
    let (b, d) = ((m[1] * w - y * m[3]) / w2, (m[5] * w - y * m[7]) / w2);
    let (px, py) = (x / w, y / w);
    Transform2d { a, b, c, d, e: px - a * cx - c * cy, f: py - b * cx - d * cy }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translate_z_under_perspective_scales_about_the_origin() {
        // perspective(200px) translateZ(-200px) about (100, 100): a scale of 0.5.
        let m = mul4(&translate4(100.0, 100.0, 0.0), &mul4(&perspective4(200.0), &mul4(&translate4(0.0, 0.0, -200.0), &translate4(-100.0, -100.0, 0.0))));
        let t = flatten(&m, 100.0, 100.0);
        let (x0, y0) = t.apply(40.0, 40.0);
        let (x1, y1) = t.apply(160.0, 160.0);
        assert!((x0 - 70.0).abs() < 1e-3 && (y0 - 70.0).abs() < 1e-3, "near corner: {x0},{y0}");
        assert!((x1 - 130.0).abs() < 1e-3 && (y1 - 130.0).abs() < 1e-3, "far corner: {x1},{y1}");
        assert_eq!(parse_3d_fn("perspective", &["0"]), Some(perspective4(1.0)), "perspective(0) clamps to 1px");
        assert_eq!(parse_3d_fn("translatez", &["5%"]), None, "translateZ takes no percentage");
    }
}
