//! CSS Transforms Level 2 §2.3–2.4 3D matrix decomposition, recomposition,
//! spherical interpolation, and `add` / `accumulate` transform list composition.
#![forbid(unsafe_code)]

use crate::anim_extra::CompositeOp;
use crate::anim_interp::{add_lp, lerp, mix_lp, Blend};
use makepad_web_css::{
    resolve_transform_matrix, resolve_transform_matrix3d, LengthPercentage, TransformOp, TransformOrigin,
};
use makepad_web_layout::transform_3d::{from_affine, mul4, Mat4, IDENTITY4};
use makepad_web_types::Rect;

#[path = "anim_transform_text.rs"]
mod text;
pub(crate) use text::{declared_functions, sampled_text, Functions};

fn to_mat4(ops: &[TransformOp]) -> (Mat4, bool) {
    if ops.is_empty() {
        return (IDENTITY4, false);
    }
    let origin = TransformOrigin::default();
    if let Some(mat3d) = resolve_transform_matrix3d(ops, &origin, Rect::ZERO) {
        return (mat3d.map(f64::from), true);
    }
    let m2 = resolve_transform_matrix(ops, &origin, Rect::ZERO)
        .unwrap_or([1., 0., 0., 1., 0., 0.]);
    (from_affine(m2), false)
}

fn mat4_inv(m: Mat4) -> Option<Mat4> {
    let mut inv = [0.0; 16];
    inv[0] = m[5] * m[10] * m[15] - m[5] * m[11] * m[14] - m[9] * m[6] * m[15]
        + m[9] * m[7] * m[14] + m[13] * m[6] * m[11] - m[13] * m[7] * m[10];
    inv[4] = -m[4] * m[10] * m[15] + m[4] * m[11] * m[14] + m[8] * m[6] * m[15]
        - m[8] * m[7] * m[14] - m[12] * m[6] * m[11] + m[12] * m[7] * m[10];
    inv[8] = m[4] * m[9] * m[15] - m[4] * m[11] * m[13] - m[8] * m[5] * m[15]
        + m[8] * m[7] * m[13] + m[12] * m[5] * m[11] - m[12] * m[7] * m[9];
    inv[12] = -m[4] * m[9] * m[14] + m[4] * m[10] * m[13] + m[8] * m[5] * m[14]
        - m[8] * m[6] * m[13] - m[12] * m[5] * m[10] + m[12] * m[6] * m[9];
    inv[1] = -m[1] * m[10] * m[15] + m[1] * m[11] * m[14] + m[9] * m[2] * m[15]
        - m[9] * m[3] * m[14] - m[13] * m[2] * m[11] + m[13] * m[3] * m[10];
    inv[5] = m[0] * m[10] * m[15] - m[0] * m[11] * m[14] - m[8] * m[2] * m[15]
        + m[8] * m[3] * m[14] + m[12] * m[2] * m[11] - m[12] * m[3] * m[10];
    inv[9] = -m[0] * m[9] * m[15] + m[0] * m[11] * m[13] + m[8] * m[1] * m[15]
        - m[8] * m[3] * m[13] - m[12] * m[1] * m[11] + m[12] * m[3] * m[9];
    inv[13] = m[0] * m[9] * m[14] - m[0] * m[10] * m[13] - m[8] * m[1] * m[14]
        + m[8] * m[2] * m[13] + m[12] * m[1] * m[10] - m[12] * m[2] * m[9];
    inv[2] = m[1] * m[6] * m[15] - m[1] * m[7] * m[14] - m[5] * m[2] * m[15]
        + m[5] * m[3] * m[14] + m[13] * m[2] * m[7] - m[13] * m[3] * m[6];
    inv[6] = -m[0] * m[6] * m[15] + m[0] * m[7] * m[14] + m[4] * m[2] * m[15]
        - m[4] * m[3] * m[14] - m[12] * m[2] * m[7] + m[12] * m[3] * m[6];
    inv[10] = m[0] * m[5] * m[15] - m[0] * m[7] * m[13] - m[4] * m[1] * m[15]
        + m[4] * m[3] * m[13] + m[12] * m[1] * m[7] - m[12] * m[3] * m[5];
    inv[14] = -m[0] * m[5] * m[14] + m[0] * m[6] * m[13] + m[4] * m[1] * m[14]
        - m[4] * m[2] * m[13] - m[12] * m[1] * m[6] + m[12] * m[2] * m[5];
    inv[3] = -m[1] * m[6] * m[11] + m[1] * m[7] * m[10] + m[5] * m[2] * m[11]
        - m[5] * m[3] * m[10] - m[9] * m[2] * m[7] + m[9] * m[3] * m[6];
    inv[7] = m[0] * m[6] * m[11] - m[0] * m[7] * m[10] - m[4] * m[2] * m[11]
        + m[4] * m[3] * m[10] + m[8] * m[2] * m[7] - m[8] * m[3] * m[6];
    inv[11] = -m[0] * m[5] * m[11] + m[0] * m[7] * m[9] + m[4] * m[1] * m[11]
        - m[4] * m[3] * m[9] - m[8] * m[1] * m[7] + m[8] * m[3] * m[5];
    inv[15] = m[0] * m[5] * m[10] - m[0] * m[6] * m[9] - m[4] * m[1] * m[10]
        + m[4] * m[2] * m[9] + m[8] * m[1] * m[6] - m[8] * m[2] * m[5];

    let det = m[0] * inv[0] + m[1] * inv[4] + m[2] * inv[8] + m[3] * inv[12];
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let scale = 1.0 / det;
    for v in &mut inv {
        *v *= scale;
    }
    Some(inv)
}

fn v3_dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn v3_len(v: [f64; 3]) -> f64 {
    v3_dot(v, v).sqrt()
}

fn v3_cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[derive(Clone, Copy)]
struct Decomposed3d {
    translate: [f64; 3],
    scale: [f64; 3],
    skew: [f64; 3], // [xy, xz, yz]
    perspective: [f64; 4],
    quat: [f64; 4], // [x, y, z, w]
}

/// W3C CSS Transforms 2 §2.3 `Decomposing a 3D matrix`.
fn decompose_3d(mut m: Mat4) -> Option<Decomposed3d> {
    if m[15].abs() < 1e-12 {
        return None;
    }
    let inv_m33 = 1.0 / m[15];
    for v in &mut m {
        *v *= inv_m33;
    }
    let mut persp_mat = m;
    persp_mat[3] = 0.0;
    persp_mat[7] = 0.0;
    persp_mat[11] = 0.0;
    persp_mat[15] = 1.0;
    let inv_persp = mat4_inv(persp_mat)?;
    let perspective = if m[3] != 0.0 || m[7] != 0.0 || m[11] != 0.0 {
        let rhs = [m[3], m[7], m[11], m[15]];
        // Multiply rhs by transpose(inv_persp):
        std::array::from_fn(|i| (0..4).map(|k| inv_persp[i * 4 + k] * rhs[k]).sum())
    } else {
        [0.0, 0.0, 0.0, 1.0]
    };
    let translate = [m[12], m[13], m[14]];
    let mut row = [
        [m[0], m[1], m[2]],
        [m[4], m[5], m[6]],
        [m[8], m[9], m[10]],
    ];
    let mut scale = [0.0; 3];
    let mut skew = [0.0; 3];

    scale[0] = v3_len(row[0]);
    if scale[0] < 1e-12 { return None; }
    for c in &mut row[0] { *c /= scale[0]; }

    skew[0] = v3_dot(row[0], row[1]);
    for i in 0..3 { row[1][i] -= row[0][i] * skew[0]; }

    scale[1] = v3_len(row[1]);
    if scale[1] < 1e-12 { return None; }
    for c in &mut row[1] { *c /= scale[1]; }
    skew[0] /= scale[1];

    skew[1] = v3_dot(row[0], row[2]);
    for i in 0..3 { row[2][i] -= row[0][i] * skew[1]; }
    skew[2] = v3_dot(row[1], row[2]);
    for i in 0..3 { row[2][i] -= row[1][i] * skew[2]; }

    scale[2] = v3_len(row[2]);
    if scale[2] < 1e-12 { return None; }
    for c in &mut row[2] { *c /= scale[2]; }
    skew[1] /= scale[2];
    skew[2] /= scale[2];

    if v3_dot(row[0], v3_cross(row[1], row[2])) < 0.0 {
        for i in 0..3 {
            scale[i] = -scale[i];
            for c in &mut row[i] { *c = -*c; }
        }
    }

    let trace = row[0][0] + row[1][1] + row[2][2];
    let mut quat = if trace > 0.0 {
        let r = (1.0 + trace).sqrt();
        let s = 0.5 / r;
        [(row[1][2] - row[2][1]) * s, (row[2][0] - row[0][2]) * s, (row[0][1] - row[1][0]) * s, 0.5 * r]
    } else if row[0][0] > row[1][1] && row[0][0] > row[2][2] {
        let r = (1.0 + row[0][0] - row[1][1] - row[2][2]).sqrt();
        let s = 0.5 / r;
        [0.5 * r, (row[0][1] + row[1][0]) * s, (row[0][2] + row[2][0]) * s, (row[1][2] - row[2][1]) * s]
    } else if row[1][1] > row[2][2] {
        let r = (1.0 + row[1][1] - row[0][0] - row[2][2]).sqrt();
        let s = 0.5 / r;
        [(row[0][1] + row[1][0]) * s, 0.5 * r, (row[1][2] + row[2][1]) * s, (row[2][0] - row[0][2]) * s]
    } else {
        let r = (1.0 + row[2][2] - row[0][0] - row[1][1]).sqrt();
        let s = 0.5 / r;
        [(row[0][2] + row[2][0]) * s, (row[1][2] + row[2][1]) * s, 0.5 * r, (row[0][1] - row[1][0]) * s]
    };
    let qlen = (quat[0] * quat[0] + quat[1] * quat[1] + quat[2] * quat[2] + quat[3] * quat[3]).sqrt();
    if qlen > 0.0 {
        for c in &mut quat { *c /= qlen; }
    }
    Some(Decomposed3d { translate, scale, skew, perspective, quat })
}

/// W3C CSS Transforms 2 §2.4 `Recomposing a 3D matrix`.
fn recompose_3d(d: &Decomposed3d) -> Mat4 {
    let mut m = IDENTITY4;
    m[3] = d.perspective[0];
    m[7] = d.perspective[1];
    m[11] = d.perspective[2];
    m[15] = d.perspective[3];

    for i in 0..4 {
        m[12 + i] += d.translate[0] * m[i] + d.translate[1] * m[4 + i] + d.translate[2] * m[8 + i];
    }

    let [x, y, z, w] = d.quat;
    let rot = [
        1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y + z * w),       2.0 * (x * z - y * w),       0.0,
        2.0 * (x * y - z * w),       1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z + x * w),       0.0,
        2.0 * (x * z + y * w),       2.0 * (y * z - x * w),       1.0 - 2.0 * (x * x + y * y), 0.0,
        0.0,                         0.0,                         0.0,                         1.0,
    ];
    m = mul4(&m, &rot);

    if d.skew[2] != 0.0 {
        let mut s = IDENTITY4;
        s[9] = d.skew[2];
        m = mul4(&m, &s);
    }
    if d.skew[1] != 0.0 {
        let mut s = IDENTITY4;
        s[8] = d.skew[1];
        m = mul4(&m, &s);
    }
    if d.skew[0] != 0.0 {
        let mut s = IDENTITY4;
        s[4] = d.skew[0];
        m = mul4(&m, &s);
    }

    for i in 0..3 {
        for r in 0..4 {
            m[i * 4 + r] *= d.scale[i];
        }
    }
    m
}

fn quat_slerp(qa: [f64; 4], mut qb: [f64; 4], p: f64) -> [f64; 4] {
    let mut dot = qa[0] * qb[0] + qa[1] * qb[1] + qa[2] * qb[2] + qa[3] * qb[3];
    if dot < 0.0 {
        dot = -dot;
        for c in &mut qb { *c = -*c; }
    }
    let dot = dot.clamp(-1.0, 1.0);
    if dot >= 1.0 - 1e-12 {
        return qa;
    }
    let theta = dot.acos();
    let sin_t = theta.sin();
    let k = ((1.0 - p) * theta).sin() / sin_t;
    let w = (p * theta).sin() / sin_t;
    std::array::from_fn(|i| qa[i] * k + qb[i] * w)
}

fn quat_mul<T>(a: [T; 4], b: [T; 4]) -> [T; 4]
where
    T: Copy + std::ops::Mul<Output = T> + std::ops::Add<Output = T> + std::ops::Sub<Output = T>,
{
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

fn clean_zero(v: f64) -> f32 {
    let f = v as f32;
    if f == 0.0 { 0.0 } else { f }
}

fn is_2d_mat4(m: &Mat4) -> bool {
    const EPS: f64 = 1e-6;
    m[2].abs() < EPS
        && m[3].abs() < EPS
        && m[6].abs() < EPS
        && m[7].abs() < EPS
        && m[8].abs() < EPS
        && m[9].abs() < EPS
        && (m[10] - 1.0).abs() < EPS
        && m[11].abs() < EPS
        && m[14].abs() < EPS
        && (m[15] - 1.0).abs() < EPS
}

fn mat4_to_transform_op(m: Mat4) -> TransformOp {
    if is_2d_mat4(&m) {
        TransformOp::Matrix([
            clean_zero(m[0]),
            clean_zero(m[1]),
            clean_zero(m[4]),
            clean_zero(m[5]),
            clean_zero(m[12]),
            clean_zero(m[13]),
        ])
    } else {
        TransformOp::Matrix3d(m.map(clean_zero))
    }
}

impl Blend {
    // Decomposed scales and homogeneous w accumulate from one, all other axes from zero.
    fn components<const N: usize>(self, a: [f64; N], b: [f64; N], identity: [f64; N]) -> [f64; N] {
        match self {
            Self::Mix(p) => std::array::from_fn(|i| a[i] + (b[i] - a[i]) * f64::from(p)),
            Self::Add => std::array::from_fn(|i| a[i] + b[i] - identity[i]),
        }
    }

    fn matrix3d(self, a: Mat4, b: Mat4) -> Option<TransformOp> {
        let (a, b) = (decompose_3d(a)?, decompose_3d(b)?);
        let parts = Decomposed3d {
            translate: self.components(a.translate, b.translate, [0.; 3]),
            scale: self.components(a.scale, b.scale, [1.; 3]),
            skew: self.components(a.skew, b.skew, [0.; 3]),
            perspective: self.components(a.perspective, b.perspective, [0., 0., 0., 1.]),
            quat: match self {
                Self::Mix(p) => quat_slerp(a.quat, b.quat, f64::from(p)),
                Self::Add => quat_mul(a.quat, b.quat),
            },
        };
        Some(mat4_to_transform_op(recompose_3d(&parts)))
    }

    fn matrix2d(self, a: [f32; 6], b: [f32; 6]) -> Option<TransformOp> {
        let (a, mut b) = (decompose_2d(a)?, decompose_2d(b)?);
        let delta = b[4] - a[4];
        if matches!(self, Self::Mix(_)) && delta.abs() > std::f64::consts::PI {
            b[4] -= delta.signum() * std::f64::consts::TAU;
        }
        let [x, y, sx, sy, angle, skew] = self.components(a, b, [0., 0., 1., 1., 0., 0.]);
        let (sin, cos) = angle.sin_cos();
        Some(TransformOp::Matrix([
            clean_zero(cos * sx), clean_zero(sin * sx),
            clean_zero(sy * (skew * cos - sin)), clean_zero(sy * (skew * sin + cos)),
            clean_zero(x), clean_zero(y),
        ]))
    }

    /// Compose two transform lists as matrices. A singular matrix has no decomposition.
    fn matrices(self, a: &[TransformOp], b: &[TransformOp]) -> Option<TransformOp> {
        if a.iter().chain(b).any(TransformOp::is_3d) {
            return self.matrix3d(to_mat4(a).0, to_mat4(b).0);
        }
        let matrix = |ops| resolve_transform_matrix(ops, &TransformOrigin::default(), Rect::ZERO).unwrap_or([1., 0., 0., 1., 0., 0.]);
        self.matrix2d(matrix(a), matrix(b))
    }
}

fn decompose_2d(m: [f32; 6]) -> Option<[f64; 6]> {
    let [a, b, c, d, tx, ty] = m.map(f64::from);
    let mut sx = a.hypot(b);
    let det = a * d - b * c;
    if sx == 0.0 || !det.is_finite() || det == 0.0 {
        return None;
    }
    if det < 0.0 { sx = -sx; }
    Some([tx, ty, sx, det / sx, (b / sx).atan2(a / sx), (a * c + b * d) / det])
}

/// Whether two functions other than translations mix in one primitive.
fn ops_match(a: &TransformOp, b: &TransformOp) -> bool {
    use TransformOp::*;
    match (a, b) {
        (Scale(..) | Scale3(..), Scale(..) | Scale3(..)) | (Skew(..), Skew(..))
            | (Rotate(_) | RotateAxis { .. }, Rotate(_) | RotateAxis { .. }) => true,
        // Each matrix mixes on its own, as long as both decompose.
        (Matrix(x), Matrix(y)) => decompose_2d(*x).is_some() && decompose_2d(*y).is_some(),
        (Matrix3d(x), Matrix3d(y)) => [x, y].iter().all(|m| decompose_3d(m.map(f64::from)).is_some()),
        _ => false,
    }
}

/// The translation a list starts with, and the ops it takes: `translate3d()` is stored as a
/// `Translate` and a `TranslateZ`, and every two translations have it in common.
struct Translation<'a> { xy: Option<(&'a LengthPercentage, &'a LengthPercentage)>, z: Option<f32>, used: usize }

fn translation(ops: &[TransformOp]) -> Option<Translation<'_>> {
    use TransformOp::*;
    Some(match ops {
        [Translate(x, y), TranslateZ(z), ..] => Translation { xy: Some((x, y)), z: Some(*z), used: 2 },
        [Translate(x, y), ..] => Translation { xy: Some((x, y)), z: None, used: 1 },
        [TranslateZ(z), ..] => Translation { xy: None, z: Some(*z), used: 1 },
        _ => return None,
    })
}

fn mix_translations(a: &Translation, b: &Translation, p: f32, out: &mut Vec<TransformOp>) {
    let zero = LengthPercentage::ZERO;
    // A zero percentage against a missing axis is that axis's zero length.
    let axis = |x: &LengthPercentage, y: &LengthPercentage| match mix_lp(x, y, p, false) {
        LengthPercentage::Percent(v) if v == 0.0 && (*x == zero || *y == zero) => zero.clone(),
        v => v,
    };
    if a.xy.is_some() || b.xy.is_some() {
        let ((x, y), (u, v)) = (a.xy.unwrap_or((&zero, &zero)), b.xy.unwrap_or((&zero, &zero)));
        out.push(TransformOp::Translate(axis(x, u), axis(y, v)));
    }
    if a.z.is_some() || b.z.is_some() {
        out.push(TransformOp::TranslateZ(lerp(a.z.unwrap_or(0.0), b.z.unwrap_or(0.0), p)));
    }
}

/// The ops the next function takes in each list, the shorter one being padded with the
/// identity; `None` where the lists stop pairing up.
fn next_pair(a: &[TransformOp], b: &[TransformOp]) -> Option<(usize, usize)> {
    match (translation(a), translation(b)) {
        (Some(x), Some(y)) => Some((x.used, y.used)),
        (Some(x), None) => b.is_empty().then_some((x.used, 0)),
        (None, Some(y)) => a.is_empty().then_some((0, y.used)),
        (None, None) => {
            // A padded matrix still needs to decompose.
            let (x, y) = (a.first().or(b.first())?, b.first().or(a.first())?);
            ops_match(x, y).then_some((a.len().min(1), b.len().min(1)))
        }
    }
}

pub(crate) fn transform_invertible_3d(list: &[TransformOp]) -> bool {
    if list.is_empty() {
        return true;
    }
    let (m, is_3d) = to_mat4(list);
    if is_3d {
        mat4_inv(m).is_some()
    } else {
        let det = m[0] * m[5] - m[1] * m[4];
        det.is_finite() && det.abs() > 1e-12
    }
}

pub(crate) fn transforms_interpolable(mut a: &[TransformOp], mut b: &[TransformOp]) -> bool {
    while !a.is_empty() || !b.is_empty() {
        let Some((m, n)) = next_pair(a, b) else { return transform_invertible_3d(a) && transform_invertible_3d(b) };
        (a, b) = (&a[m..], &b[n..]);
    }
    true
}

/// The text of two transform lists mixed as one matrix each; `None` when a percentage waits for
/// the box's size or a matrix does not decompose.
pub(crate) fn mix_matrix_text(a: &str, b: &str, p: f32) -> Option<String> {
    let ((a, a_2d), (b, b_2d)) = (crate::cssom_extra::geometry::transform_matrix(a)?, crate::cssom_extra::geometry::transform_matrix(b)?);
    let flat = |m: Mat4| [m[0], m[1], m[4], m[5], m[12], m[13]].map(|v| v as f32);
    let blend = Blend::Mix(p);
    let op = if a_2d && b_2d { blend.matrix2d(flat(a), flat(b)) } else { blend.matrix3d(a, b) }?;
    let name = if op.is_3d() { "matrix3d" } else { "matrix" };
    text::function_text(name, &[op]).map(|(text, _)| text)
}

type Rotation = ([f32; 3], f32);

fn unit_axis(axis: [f32; 3]) -> Option<[f32; 3]> {
    let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
    (len > 0.0 && len.is_finite()).then(|| [axis[0] / len, axis[1] / len, axis[2] / len])
}

pub(crate) fn compose_rotate(a: Option<Rotation>, b: Option<Rotation>) -> Option<Rotation> {
    let (Some((ax, ang_a)), Some((bx, ang_b))) = (a, b) else { return a.or(b) };
    let ua = unit_axis(ax).unwrap_or([0.0, 0.0, 1.0]);
    let ub = unit_axis(bx).unwrap_or([0.0, 0.0, 1.0]);
    if (ua[0] - ub[0]).abs() < 1e-5 && (ua[1] - ub[1]).abs() < 1e-5 && (ua[2] - ub[2]).abs() < 1e-5 {
        return Some((ua, ang_a + ang_b));
    }
    if (ua[0] + ub[0]).abs() < 1e-5 && (ua[1] + ub[1]).abs() < 1e-5 && (ua[2] + ub[2]).abs() < 1e-5 {
        return Some((ua, ang_a - ang_b));
    }
    let quat = |u: [f32; 3], ang: f32| {
        let (s, c) = (ang * 0.5).sin_cos();
        [u[0] * s, u[1] * s, u[2] * s, c]
    };
    let q = quat_mul(quat(ua, ang_a), quat(ub, ang_b));
    let s = (1.0 - q[3] * q[3]).max(0.0).sqrt();
    if s < 1e-6 {
        Some(([0.0, 0.0, 1.0], 0.0))
    } else {
        Some(([q[0] / s, q[1] / s, q[2] / s], 2.0 * q[3].clamp(-1.0, 1.0).acos()))
    }
}

pub(crate) fn mix_rotate_f64(a: Option<Rotation>, b: Option<Rotation>, p: f32) -> Option<Rotation> {
    if a.is_none() && b.is_none() {
        return None;
    }
    let unit = |ax: [f32; 3]| -> Option<[f64; 3]> {
        let axis = ax.map(f64::from);
        let len = v3_len(axis);
        (len > 0.0 && len.is_finite()).then(|| axis.map(|v| v / len))
    };
    let (ax_a, ang_a) = a.map_or(([0.0, 0.0, 0.0], 0.0f64), |(ax, r)| (ax, f64::from(r)));
    let (ax_b, ang_b) = b.map_or(([0.0, 0.0, 0.0], 0.0f64), |(ax, r)| (ax, f64::from(r)));
    let (ua, ub) = (unit(ax_a), unit(ax_b));
    let same = |u: [f64; 3], v: [f64; 3]| (0..3).all(|i| (u[i] - v[i]).abs() < 1e-6);
    let axis = match (ua, ub) {
        (Some(u), Some(v)) if same(u, v) || ang_b == 0.0 => Some(u),
        (Some(_), Some(v)) if ang_a == 0.0 => Some(v),
        (Some(u), None) | (None, Some(u)) => Some(u),
        (None, None) => Some([0.0, 0.0, 1.0]),
        _ => None,
    };
    let pf = f64::from(p);
    if let Some(u) = axis {
        let ang = ang_a + (ang_b - ang_a) * pf;
        return Some(([u[0] as f32, u[1] as f32, u[2] as f32], ang as f32));
    }
    let quat = |u: [f64; 3], ang: f64| {
        let reduced = ang % f64::from(std::f32::consts::TAU);
        let (s, c) = (reduced * 0.5).sin_cos();
        [u[0] * s, u[1] * s, u[2] * s, c]
    };
    let q = quat_slerp(quat(ua.unwrap(), ang_a), quat(ub.unwrap(), ang_b), pf);
    let s = (1.0 - q[3] * q[3]).max(0.0).sqrt();
    if s < 1e-6 {
        return Some(([0.0, 0.0, 1.0], 0.0));
    }
    let ang = 2.0 * q[3].clamp(-1.0, 1.0).acos();
    Some(([(q[0] / s) as f32, (q[1] / s) as f32, (q[2] / s) as f32], ang as f32))
}

fn identity_transform_op(op: &TransformOp) -> TransformOp {
    use TransformOp::*;
    match op {
        Translate(..) => Translate(LengthPercentage::ZERO, LengthPercentage::ZERO),
        Scale(..) => Scale(1.0, 1.0),
        Rotate(_) => Rotate(0.0),
        Skew(..) => Skew(0.0, 0.0),
        Matrix(_) => Matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        RotateAxis { axis, .. } => RotateAxis { axis: *axis, angle: 0.0 },
        Scale3(..) => Scale3(1.0, 1.0, 1.0),
        TranslateZ(_) => TranslateZ(0.0),
        Matrix3d(_) => Matrix3d(IDENTITY4.map(|v| v as f32)),
    }
}

fn mix_rotation_op(a: Rotation, b: Rotation, p: f32) -> TransformOp {
    let Some((axis, angle)) = mix_rotate_f64(Some(a), Some(b), p) else {
        return TransformOp::Rotate(0.);
    };
    // A common X or Y axis remains a 3D primitive even at zero degrees.
    // Quaternion interpolation of an identity has no preferred rotation axis.
    if axis == [0., 0., 1.] { TransformOp::Rotate(angle) } else { TransformOp::RotateAxis { axis, angle } }
}

// The typed list stores perspective as a matrix. Keep its primitive identity
// for function-list matching (a matrix3d with the same coefficients can be
// followed by a different primitive and must still follow the matrix rules).
fn perspective_slots(style: &makepad_web_css::BoxStyle) -> Vec<bool> {
    use makepad_web_css::{PropId, Token, tokenize};
    let Some(css) = style.ext.as_ref().and_then(|e| e.extra(PropId::Transform)) else { return Vec::new() };
    if !css.contains("perspective(") { return Vec::new(); }
    let mut slots = Vec::new();
    let mut depth = 0;
    for token in tokenize(css) {
        if depth == 0 {
            if let Token::Function(name) = &token {
                slots.push(name.eq_ignore_ascii_case("perspective"));
                if name.eq_ignore_ascii_case("translate3d") { slots.push(false); }
            }
        }
        if token.is_open() { depth += 1; }
        if token.is_close() { depth -= 1; }
    }
    slots
}

/// The function-list text of `a`'s list followed by `b`'s, as an additive composition joins
/// them, so the `perspective()` slots of both survive into the composed list (see
/// [`perspective_slots`]). A list stored without text has no `perspective()`; each of its
/// functions keeps its slot as a `matrix()`. `None` when neither list has a perspective.
pub(crate) fn concat_slot_text(a: &makepad_web_css::BoxStyle, b: &makepad_web_css::BoxStyle) -> Option<String> {
    use makepad_web_css::PropId;
    let text = |s: &makepad_web_css::BoxStyle| s.ext.as_ref().and_then(|e| e.extra(PropId::Transform)).map(str::to_owned);
    let (ta, tb) = (text(a), text(b));
    if ta.is_none() && tb.is_none() {
        return None;
    }
    let slots = |t: Option<String>, s: &makepad_web_css::BoxStyle| {
        t.unwrap_or_else(|| vec!["matrix(1, 0, 0, 1, 0, 0)"; s.fx.transform.len()].join(" "))
    };
    Some(format!("{} {}", slots(ta, a), slots(tb, b)).trim().to_owned())
}

pub(crate) fn mix_transform_list(start: &makepad_web_css::BoxStyle, end: &makepad_web_css::BoxStyle, p: f32) -> Vec<TransformOp> {
    let (a, b) = (&start.fx.transform, &end.fx.transform);
    let (start_persp, end_persp) = (perspective_slots(start), perspective_slots(end));
    if !transforms_interpolable(a, b) {
        return if p < 0.5 { a.to_vec() } else { b.to_vec() };
    }
    if a.is_empty() && b.is_empty() {
        return Vec::new();
    }
    use TransformOp::*;
    let mut out = Vec::with_capacity(a.len().max(b.len()) + 1);
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let (ta, tb) = (&a[i..], &b[j..]);
        let pair = next_pair(ta, tb);
        let (at, bt) = (translation(ta), translation(tb));
        if let (Some((m, n)), true) = (pair, at.is_some() || bt.is_some()) {
            let none = Translation { xy: None, z: None, used: 0 };
            mix_translations(at.as_ref().unwrap_or(&none), bt.as_ref().unwrap_or(&none), p, &mut out);
            (i, j) = (i + m, j + n);
            continue;
        }
        let Some((m, n)) = pair else {
            match Blend::Mix(p).matrices(ta, tb) {
                Some(op) => { out.push(op); break; }
                None => return if p < 0.5 { a.to_vec() } else { b.to_vec() },
            }
        };
        let x_id;
        let y_id;
        let left = match ta.first() { Some(v) => v, None => { x_id = identity_transform_op(&tb[0]); &x_id } };
        let right = match tb.first() { Some(v) => v, None => { y_id = identity_transform_op(&ta[0]); &y_id } };
        let perspective = (ta.is_empty() || start_persp.get(i) == Some(&true))
            && (tb.is_empty() || end_persp.get(j) == Some(&true));
        let op = match (left, right) {
            (Matrix3d(x), Matrix3d(y)) if perspective => {
                let mut m = IDENTITY4.map(|v| v as f32);
                m[11] = lerp(x[11], y[11], p).clamp(-1.0, 0.0);
                Matrix3d(m)
            }
            (Scale(x, y), Scale(u, v)) => Scale(lerp(*x, *u, p), lerp(*y, *v, p)),
            (Rotate(x), Rotate(y)) => Rotate(lerp(*x, *y, p)),
            (Skew(x, y), Skew(u, v)) => Skew(lerp(*x, *u, p), lerp(*y, *v, p)),
            (Scale3(x, y, z), Scale3(u, v, w)) => Scale3(lerp(*x, *u, p), lerp(*y, *v, p), lerp(*z, *w, p)),
            (Scale(x, y), Scale3(u, v, w)) => Scale3(lerp(*x, *u, p), lerp(*y, *v, p), lerp(1., *w, p)),
            (Scale3(x, y, z), Scale(u, v)) => Scale3(lerp(*x, *u, p), lerp(*y, *v, p), lerp(*z, 1., p)),
            (RotateAxis { axis, angle }, RotateAxis { axis: to, angle: end }) => {
                mix_rotation_op((*axis, *angle), (*to, *end), p)
            }
            (Rotate(x), RotateAxis { axis, angle }) => mix_rotation_op(([0., 0., 1.], *x), (*axis, *angle), p),
            (RotateAxis { axis, angle }, Rotate(y)) => mix_rotation_op((*axis, *angle), ([0., 0., 1.], *y), p),
            (left, right) => match Blend::Mix(p).matrices(std::slice::from_ref(left), std::slice::from_ref(right)) {
                Some(op) => op,
                None => return if p < 0.5 { a.to_vec() } else { b.to_vec() },
            },
        };
        out.push(op);
        (i, j) = (i + m, j + n);
    }
    out
}

pub(crate) fn compose_transforms(a: &[TransformOp], b: &[TransformOp], op: CompositeOp) -> Vec<TransformOp> {
    if op != CompositeOp::Accumulate || (a.is_empty() && b.is_empty()) {
        let mut out = Vec::with_capacity(a.len() + b.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        return out;
    }
    use TransformOp::*;
    let len = a.len().max(b.len());
    let mut acc = Vec::with_capacity(len);
    for i in 0..len {
        let x_id;
        let y_id;
        let x = match a.get(i) { Some(v) => v, None => { x_id = identity_transform_op(&b[i]); &x_id } };
        let y = match b.get(i) { Some(v) => v, None => { y_id = identity_transform_op(&a[i]); &y_id } };
        let combined = match (x, y) {
            (Translate(x1, y1), Translate(x2, y2)) => Some(Translate(add_lp(x1, x2, false), add_lp(y1, y2, false))),
            (Scale(x1, y1), Scale(x2, y2)) => Some(Scale(x1 + x2 - 1.0, y1 + y2 - 1.0)),
            (Scale3(x1, y1, z1), Scale3(x2, y2, z2)) => Some(Scale3(x1 + x2 - 1.0, y1 + y2 - 1.0, z1 + z2 - 1.0)),
            (Scale(x1, y1), Scale3(x2, y2, z2)) => Some(Scale3(x1 + x2 - 1.0, y1 + y2 - 1.0, *z2)),
            (Scale3(x1, y1, z1), Scale(x2, y2)) => Some(Scale3(x1 + x2 - 1.0, y1 + y2 - 1.0, *z1)),
            (Rotate(a1), Rotate(a2)) => Some(Rotate(a1 + a2)),
            (Skew(x1, y1), Skew(x2, y2))
                if !((*x1 != 0.0 && *y1 == 0.0 && *x2 == 0.0 && *y2 != 0.0)
                    || (*x1 == 0.0 && *y1 != 0.0 && *x2 != 0.0 && *y2 == 0.0)) =>
            {
                Some(Skew(x1 + x2, y1 + y2))
            }
            (TranslateZ(z1), TranslateZ(z2)) => Some(TranslateZ(z1 + z2)),
            (RotateAxis { axis: ax1, angle: a1 }, RotateAxis { axis: ax2, angle: a2 }) if ax1 == ax2 => {
                Some(RotateAxis { axis: *ax1, angle: a1 + a2 })
            }
            _ => None,
        };
        if let Some(m) = combined {
            acc.push(m);
        } else if matches!((x, y), (Translate(..), TranslateZ(_)) | (TranslateZ(_), Translate(..))) {
            acc.push(x.clone());
            acc.push(y.clone());
        } else if let (Some(ra), Some(rb)) = (rot_of(x), rot_of(y)) {
            let keep_3d = matches!(x, RotateAxis { .. }) || matches!(y, RotateAxis { .. });
            if let Some((ax, ang)) = compose_rotate(Some(ra), Some(rb)) {
                acc.push(if !keep_3d && ax == [0., 0., 1.] { Rotate(ang) } else { RotateAxis { axis: ax, angle: ang } });
            }
        } else {
            let ta = &a[i.min(a.len())..];
            let tb = &b[i.min(b.len())..];
            match Blend::Add.matrices(ta, tb) {
                Some(m) => { acc.push(m); return acc; }
                // CSS Transforms 2: accumulation of non-invertible matrices falls back to replace.
                None => return b.to_vec(),
            }
        }
    }
    acc
}

fn rot_of(op: &TransformOp) -> Option<Rotation> {
    match *op {
        TransformOp::Rotate(a) => Some(([0.0, 0.0, 1.0], a)),
        TransformOp::RotateAxis { axis, angle } => Some((axis, angle)),
        _ => None,
    }
}

#[test]
fn transform_matrix_and_rotation_identities_differ_for_interpolation_and_accumulation() {
    use crate::anim_composite::compose_property;
    use makepad_web_css::{ComputedStyle, PropId};
    use TransformOp::*;
    let style = |op| {
        let mut s = ComputedStyle::default();
        s.box_style.fx_mut().transform.push(op);
        s
    };
    let mix = |a: &ComputedStyle, b: &ComputedStyle| mix_transform_list(&a.box_style, &b.box_style, 0.5);
    let acc = |a, b| compose_property(PropId::Transform, a, b, CompositeOp::Accumulate).box_style.fx.transform.clone();
    let a = style(Matrix([2., 0., 0., 4., 4., 6.]));
    let b = style(Matrix([4., 0., 0., 2., 8., 2.]));
    assert_eq!(mix(&a, &b), [Matrix([3., 0., 0., 3., 6., 4.])]);
    assert_eq!(acc(&a, &b), [Matrix([5., 0., 0., 5., 12., 8.])]);
    let singular = style(Matrix([0.; 6]));
    assert_eq!(acc(&singular, &b), b.box_style.fx.transform);
    assert_eq!(mix(&singular, &b), b.box_style.fx.transform);

    let depth = |z, dz| {
        let mut m = IDENTITY4.map(|v| v as f32);
        m[10] = z;
        m[14] = dz;
        Matrix3d(m)
    };
    let (a, b) = (style(depth(2., 4.)), style(depth(4., 6.)));
    assert_eq!(mix(&a, &b), [depth(3., 5.)]);
    assert_eq!(acc(&a, &b), [depth(5., 10.)]);

    let turn = |axis| style(RotateAxis { axis, angle: std::f32::consts::FRAC_PI_2 });
    let (a, b) = (turn([1., 0., 0.]), turn([0., 1., 0.]));
    let [RotateAxis { axis, angle }] = acc(&a, &b)[..] else { panic!("axis rotation") };
    assert!(axis.iter().all(|v| (*v - 1. / 3f32.sqrt()).abs() < 1e-6));
    assert!((angle - std::f32::consts::TAU / 3.).abs() < 1e-6);
    let [RotateAxis { axis, angle }] = mix(&a, &b)[..] else { panic!("axis rotation") };
    assert_eq!(axis[0], axis[1]);
    assert_eq!(axis[2], 0.);
    assert!((angle - (1. / 3f32).acos()).abs() < 1e-6);
}
