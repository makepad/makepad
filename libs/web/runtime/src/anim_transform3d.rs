//! CSS Transforms Level 2 §2.3–2.4 3D matrix decomposition, recomposition,
//! spherical interpolation, and `add` / `accumulate` transform list composition.
#![forbid(unsafe_code)]

use crate::anim_extra::CompositeOp;
use crate::anim_interp::{identity_transform_op, lerp, mix_lp};
use makepad_web_css::{
    resolve_transform_matrix, resolve_transform_matrix3d, TransformOp, TransformOrigin,
};
use makepad_web_types::Rect;

/// Column-major 4×4 matrix (`m[col * 4 + row]`).
type M4 = [f64; 16];

const IDENT4: M4 = [
    1., 0., 0., 0.,
    0., 1., 0., 0.,
    0., 0., 1., 0.,
    0., 0., 0., 1.,
];

fn from_2d(m: [f32; 6]) -> M4 {
    let [a, b, c, d, e, f] = m.map(f64::from);
    [
        a, b, 0., 0.,
        c, d, 0., 0.,
        0., 0., 1., 0.,
        e, f, 0., 1.,
    ]
}

fn to_mat4(ops: &[TransformOp]) -> (M4, bool) {
    if ops.is_empty() {
        return (IDENT4, false);
    }
    let origin = TransformOrigin::default();
    if let Some(mat3d) = resolve_transform_matrix3d(ops, &origin, Rect::ZERO) {
        let mut out = [0.0; 16];
        for (dst, &src) in out.iter_mut().zip(&mat3d) {
            *dst = f64::from(src);
        }
        return (out, true);
    }
    let m2 = resolve_transform_matrix(ops, &origin, Rect::ZERO)
        .unwrap_or([1., 0., 0., 1., 0., 0.]);
    (from_2d(m2), false)
}

fn mat4_mul(a: M4, b: M4) -> M4 {
    let mut out = [0.0; 16];
    for col in 0..4 {
        for row in 0..4 {
            out[col * 4 + row] = (0..4)
                .map(|k| a[k * 4 + row] * b[col * 4 + k])
                .sum();
        }
    }
    out
}

fn mat4_inv(m: M4) -> Option<M4> {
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
fn decompose_3d(mut m: M4) -> Option<Decomposed3d> {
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
fn recompose_3d(d: &Decomposed3d) -> M4 {
    let mut m = IDENT4;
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
    m = mat4_mul(m, rot);

    if d.skew[2] != 0.0 {
        let mut s = IDENT4;
        s[9] = d.skew[2];
        m = mat4_mul(m, s);
    }
    if d.skew[1] != 0.0 {
        let mut s = IDENT4;
        s[8] = d.skew[1];
        m = mat4_mul(m, s);
    }
    if d.skew[0] != 0.0 {
        let mut s = IDENT4;
        s[4] = d.skew[0];
        m = mat4_mul(m, s);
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

fn quat_mul(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

fn lerp64(a: f64, b: f64, p: f64) -> f64 {
    a + (b - a) * p
}

fn clean_zero(v: f64) -> f32 {
    let f = v as f32;
    if f == 0.0 { 0.0 } else { f }
}

fn is_2d_mat4(m: &M4) -> bool {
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

fn mat4_to_transform_op(m: M4) -> TransformOp {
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

fn mix_matrix3d_pair(a: M4, b: M4, p: f32) -> Option<TransformOp> {
    let da = decompose_3d(a)?;
    let db = decompose_3d(b)?;
    let pf = f64::from(p);
    let mixed = Decomposed3d {
        translate: std::array::from_fn(|i| lerp64(da.translate[i], db.translate[i], pf)),
        scale: std::array::from_fn(|i| lerp64(da.scale[i], db.scale[i], pf)),
        skew: std::array::from_fn(|i| lerp64(da.skew[i], db.skew[i], pf)),
        perspective: std::array::from_fn(|i| lerp64(da.perspective[i], db.perspective[i], pf)),
        quat: quat_slerp(da.quat, db.quat, pf),
    };
    let m = recompose_3d(&mixed);
    Some(mat4_to_transform_op(m))
}

fn accumulate_matrix3d_pair(a: M4, b: M4) -> Option<TransformOp> {
    let da = decompose_3d(a)?;
    let db = decompose_3d(b)?;
    let acc = Decomposed3d {
        translate: std::array::from_fn(|i| da.translate[i] + db.translate[i]),
        scale: std::array::from_fn(|i| da.scale[i] + db.scale[i] - 1.0),
        skew: std::array::from_fn(|i| da.skew[i] + db.skew[i]),
        perspective: [
            da.perspective[0] + db.perspective[0],
            da.perspective[1] + db.perspective[1],
            da.perspective[2] + db.perspective[2],
            da.perspective[3] + db.perspective[3] - 1.0,
        ],
        quat: quat_mul(da.quat, db.quat),
    };
    let m = recompose_3d(&acc);
    Some(mat4_to_transform_op(m))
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

fn mix_matrix2d_pair(a: [f32; 6], b: [f32; 6], p: f32) -> Option<TransformOp> {
    let da = decompose_2d(a)?;
    let mut db = decompose_2d(b)?;
    let delta = db[4] - da[4];
    if delta.abs() > std::f64::consts::PI {
        db[4] -= delta.signum() * std::f64::consts::TAU;
    }
    let pf = f64::from(p);
    let [x, y, sx, sy, r, k]: [f64; 6] = std::array::from_fn(|i| lerp64(da[i], db[i], pf));
    let (sin, cos) = r.sin_cos();
    Some(TransformOp::Matrix([
        clean_zero(cos * sx), clean_zero(sin * sx),
        clean_zero(sy * (k * cos - sin)), clean_zero(sy * (k * sin + cos)),
        clean_zero(x), clean_zero(y),
    ]))
}

fn accumulate_matrix2d_pair(a: [f32; 6], b: [f32; 6]) -> Option<TransformOp> {
    let da = decompose_2d(a)?;
    let db = decompose_2d(b)?;
    let [tx, ty] = [da[0] + db[0], da[1] + db[1]];
    let [sx, sy] = [da[2] + db[2] - 1.0, da[3] + db[3] - 1.0];
    let r = da[4] + db[4];
    let k = da[5] + db[5];
    let (sin, cos) = r.sin_cos();
    Some(TransformOp::Matrix([
        clean_zero(cos * sx), clean_zero(sin * sx),
        clean_zero(sy * (k * cos - sin)), clean_zero(sy * (k * sin + cos)),
        clean_zero(tx), clean_zero(ty),
    ]))
}

fn is_3d_op(op: &TransformOp) -> bool {
    matches!(op, TransformOp::RotateAxis { .. } | TransformOp::Scale3(..) | TransformOp::TranslateZ(_) | TransformOp::Matrix3d(_))
}

fn ops_match(a: &TransformOp, b: &TransformOp) -> bool {
    use TransformOp::*;
    matches!(
        (a, b),
        (Translate(..), Translate(..))
            | (Scale(..), Scale(..))
            | (Scale3(..), Scale3(..))
            | (Scale(..), Scale3(..))
            | (Scale3(..), Scale(..))
            | (Rotate(_), Rotate(_))
            | (Rotate(_), RotateAxis { .. })
            | (RotateAxis { .. }, Rotate(_))
            | (RotateAxis { .. }, RotateAxis { .. })
            | (Skew(..), Skew(..))
            | (TranslateZ(_), TranslateZ(_))
    )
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

pub(crate) fn transforms_interpolable_3d(a: &[TransformOp], b: &[TransformOp]) -> bool {
    for i in 0..a.len().max(b.len()) {
        // The shorter list is padded with matching identity functions. A
        // padded matrix still needs to decompose, even against an empty list.
        let x = a.get(i).unwrap_or_else(|| &b[i]);
        let y = b.get(i).unwrap_or_else(|| &a[i]);
        if !ops_match(x, y) {
            return transform_invertible_3d(&a[i.min(a.len())..]) && transform_invertible_3d(&b[i.min(b.len())..]);
        }
    }
    true
}

fn mix_rotation_op(a: ([f32; 3], f32), b: ([f32; 3], f32), p: f32) -> TransformOp {
    let Some((axis, angle)) = crate::anim_interp::mix_rotate_f64(Some(a), Some(b), p) else {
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
        t.unwrap_or_else(|| vec!["matrix(1, 0, 0, 1, 0, 0)"; s.transform.len()].join(" "))
    };
    Some(format!("{} {}", slots(ta, a), slots(tb, b)).trim().to_owned())
}

pub(crate) fn mix_transform_list(start: &makepad_web_css::BoxStyle, end: &makepad_web_css::BoxStyle, p: f32) -> Vec<TransformOp> {
    let (a, b) = (&start.transform, &end.transform);
    let (start_persp, end_persp) = (perspective_slots(start), perspective_slots(end));
    if !transforms_interpolable_3d(a, b) {
        return if p < 0.5 { a.to_vec() } else { b.to_vec() };
    }
    if a.is_empty() && b.is_empty() {
        return Vec::new();
    }
    use TransformOp::*;
    let mut out = Vec::with_capacity(a.len().max(b.len()));
    for i in 0..a.len().max(b.len()) {
        let x_id;
        let y_id;
        let left = match a.get(i) { Some(v) => v, None => { x_id = identity_transform_op(&b[i]); &x_id } };
        let right = match b.get(i) { Some(v) => v, None => { y_id = identity_transform_op(&a[i]); &y_id } };
        let perspective = (i >= a.len() || start_persp.get(i) == Some(&true))
            && (i >= b.len() || end_persp.get(i) == Some(&true));
        let op = match (left, right) {
            (Matrix3d(x), Matrix3d(y)) if perspective => {
                let mut m = IDENT4.map(|v| v as f32);
                m[11] = lerp(x[11], y[11], p).clamp(-1.0, 0.0);
                Matrix3d(m)
            }
            (Translate(x, y), Translate(u, v)) => Translate(mix_lp(x, u, p, false), mix_lp(y, v, p, false)),
            (Scale(x, y), Scale(u, v)) => Scale(lerp(*x, *u, p), lerp(*y, *v, p)),
            (Rotate(x), Rotate(y)) => Rotate(lerp(*x, *y, p)),
            (Skew(x, y), Skew(u, v)) => Skew(lerp(*x, *u, p), lerp(*y, *v, p)),
            (TranslateZ(x), TranslateZ(y)) => TranslateZ(lerp(*x, *y, p)),
            (Scale3(x, y, z), Scale3(u, v, w)) => Scale3(lerp(*x, *u, p), lerp(*y, *v, p), lerp(*z, *w, p)),
            (Scale(x, y), Scale3(u, v, w)) => Scale3(lerp(*x, *u, p), lerp(*y, *v, p), lerp(1., *w, p)),
            (Scale3(x, y, z), Scale(u, v)) => Scale3(lerp(*x, *u, p), lerp(*y, *v, p), lerp(*z, 1., p)),
            (RotateAxis { axis, angle }, RotateAxis { axis: to, angle: end }) => {
                mix_rotation_op((*axis, *angle), (*to, *end), p)
            }
            (Rotate(x), RotateAxis { axis, angle }) => mix_rotation_op(([0., 0., 1.], *x), (*axis, *angle), p),
            (RotateAxis { axis, angle }, Rotate(y)) => mix_rotation_op((*axis, *angle), ([0., 0., 1.], *y), p),
            _ => {
                let ta = &a[i.min(a.len())..];
                let tb = &b[i.min(b.len())..];
                let any_3d = ta.iter().any(is_3d_op) || tb.iter().any(is_3d_op);
                let mixed = if any_3d {
                    mix_matrix3d_pair(to_mat4(ta).0, to_mat4(tb).0, p)
                } else {
                    let origin = TransformOrigin::default();
                    let ma = resolve_transform_matrix(ta, &origin, Rect::ZERO).unwrap_or([1., 0., 0., 1., 0., 0.]);
                    let mb = resolve_transform_matrix(tb, &origin, Rect::ZERO).unwrap_or([1., 0., 0., 1., 0., 0.]);
                    mix_matrix2d_pair(ma, mb, p)
                };
                match mixed {
                    Some(op) => { out.push(op); break; }
                    None => return if p < 0.5 { a.to_vec() } else { b.to_vec() },
                }
            }
        };
        out.push(op);
    }
    out
}

pub(crate) fn compose_transforms_3d(
    a: &[TransformOp],
    b: &[TransformOp],
    op: CompositeOp,
    add_lp: fn(&makepad_web_css::LengthPercentage, &makepad_web_css::LengthPercentage, bool) -> makepad_web_css::LengthPercentage,
    compose_rot: fn(Option<([f32; 3], f32)>, Option<([f32; 3], f32)>) -> Option<([f32; 3], f32)>,
) -> Vec<TransformOp> {
    if op != CompositeOp::Accumulate || (a.is_empty() && b.is_empty()) {
        let mut out = a.to_vec();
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
            if let Some((ax, ang)) = compose_rot(Some(ra), Some(rb)) {
                acc.push(if !keep_3d && ax == [0., 0., 1.] { Rotate(ang) } else { RotateAxis { axis: ax, angle: ang } });
            }
        } else {
            let ta = &a[i.min(a.len())..];
            let tb = &b[i.min(b.len())..];
            let any_3d = ta.iter().any(is_3d_op) || tb.iter().any(is_3d_op);
            let res = if any_3d {
                accumulate_matrix3d_pair(to_mat4(ta).0, to_mat4(tb).0)
            } else {
                let origin = TransformOrigin::default();
                let ma = resolve_transform_matrix(ta, &origin, Rect::ZERO).unwrap_or([1., 0., 0., 1., 0., 0.]);
                let mb = resolve_transform_matrix(tb, &origin, Rect::ZERO).unwrap_or([1., 0., 0., 1., 0., 0.]);
                accumulate_matrix2d_pair(ma, mb)
            };
            match res {
                Some(m) => { acc.push(m); return acc; }
                // CSS Transforms 2: accumulation of non-invertible matrices falls back to replace.
                None => return b.to_vec(),
            }
        }
    }
    acc
}

fn rot_of(op: &TransformOp) -> Option<([f32; 3], f32)> {
    match *op {
        TransformOp::Rotate(a) => Some(([0.0, 0.0, 1.0], a)),
        TransformOp::RotateAxis { axis, angle } => Some((axis, angle)),
        _ => None,
    }
}
