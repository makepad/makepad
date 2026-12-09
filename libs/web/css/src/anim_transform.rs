//! Interpolation of CSS transform lists (CSS Transforms 1 §11, CSS Transforms 2 §10).
#![forbid(unsafe_code)]

use crate::anim_lerp::{length, lerp};
use crate::{resolve_transform_matrix, LengthPercentage, TransformOp, TransformOrigin};
use makepad_web_types::Rect;

pub(crate) fn decompose(m: [f32; 6]) -> Option<[f32; 6]> {
    let [a, b, c, d, tx, ty] = m;
    let mut sx = a.hypot(b);
    let det = a * d - b * c;
    if sx == 0. || !det.is_finite() || det == 0. {
        return None;
    }
    if det < 0. {
        sx = -sx
    }
    Some([tx, ty, sx, det / sx, (b / sx).atan2(a / sx), (a * c + b * d) / det])
}
pub(crate) fn matrix_pair(a: [f32; 6], b: [f32; 6], p: f32) -> Option<TransformOp> {
    let a = decompose(a)?;
    let mut b = decompose(b)?;
    let delta = b[4] - a[4];
    if delta.abs() > std::f32::consts::PI {
        b[4] -= delta.signum() * std::f32::consts::TAU;
    }
    let [x, y, sx, sy, r, k]: [f32; 6] = std::array::from_fn(|i| lerp(a[i], b[i], p));
    let (sin, cos) = r.sin_cos();
    Some(TransformOp::Matrix([cos * sx, sin * sx, sy * (k * cos - sin), sy * (k * sin + cos), x, y]))
}
pub(crate) fn identity(op: &TransformOp) -> TransformOp {
    use TransformOp::*;
    match op {
        Translate(..) => Translate(LengthPercentage::ZERO, LengthPercentage::ZERO),
        Scale(..) => Scale(1., 1.),
        Rotate(_) => Rotate(0.),
        Skew(..) => Skew(0., 0.),
        Matrix(_) => Matrix([1., 0., 0., 1., 0., 0.]),
        RotateAxis { axis, .. } => RotateAxis { axis: *axis, angle: 0. },
        Scale3(..) => Scale3(1., 1., 1.),
        TranslateZ(_) => TranslateZ(0.),
        Matrix3d(_) => Matrix3d(std::array::from_fn(|i| if i % 5 == 0 { 1. } else { 0. })),
    }
}
type Shift = Option<(LengthPercentage, LengthPercentage, f32)>;
/// The `translate` property; `none` is a zero shift.
pub(crate) fn translate(a: &Shift, b: &Shift, p: f32) -> Shift {
    if a.is_none() && b.is_none() {
        return None;
    }
    let zero = (LengthPercentage::ZERO, LengthPercentage::ZERO, 0.);
    let ((x, y, z), (u, v, w)) = (a.as_ref().unwrap_or(&zero), b.as_ref().unwrap_or(&zero));
    Some((length(x, u, p, false), length(y, v, p, false), lerp(*z, *w, p)))
}
type Turn = Option<([f32; 3], f32)>;
/// The `rotate` property; `none` is no turn about the other value's axis.
pub(crate) fn rotate(a: &Turn, b: &Turn, p: f32) -> Turn {
    let none = ([0., 0., 0.], 0.);
    match rotation(a.unwrap_or(none), b.unwrap_or(none), p) {
        _ if a.is_none() && b.is_none() => None,
        TransformOp::RotateAxis { axis, angle } => Some((axis, angle)),
        TransformOp::Rotate(angle) => Some(([0., 0., 1.], angle)),
        _ => unreachable!("a rotation"),
    }
}
/// The `scale` property; `none` is a scale of one.
pub(crate) fn scale(a: &Option<[f32; 3]>, b: &Option<[f32; 3]>, p: f32) -> Option<[f32; 3]> {
    if a.is_none() && b.is_none() {
        return None;
    }
    let (a, b) = (a.unwrap_or([1.; 3]), b.unwrap_or([1.; 3]));
    Some(std::array::from_fn(|i| lerp(a[i], b[i], p)))
}
fn unit(axis: [f32; 3]) -> Option<[f32; 3]> {
    let len = axis.iter().map(|v| v * v).sum::<f32>().sqrt();
    (len > 0. && len.is_finite()).then(|| axis.map(|v| v / len))
}
/// Two rotations: the angle alone when they share an axis (or one does not turn), otherwise a
/// spherical interpolation of their quaternions (CSS Transforms 2 §10.2 and §14.3).
pub(crate) fn rotation(a: ([f32; 3], f32), b: ([f32; 3], f32), p: f32) -> TransformOp {
    let (ua, ub) = (unit(a.0), unit(b.0));
    let same = |x: [f32; 3], y: [f32; 3]| x.iter().zip(y).all(|(x, y)| (x - y).abs() < 1e-6);
    let axis = match (ua, ub) {
        (Some(x), Some(y)) if same(x, y) || b.1 == 0. => Some(x),
        (Some(_), Some(y)) if a.1 == 0. => Some(y),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => Some([0., 0., 1.]),
        _ => None,
    };
    let out = |axis: [f32; 3], angle| if axis == [0., 0., 1.] { TransformOp::Rotate(angle) } else { TransformOp::RotateAxis { axis, angle } };
    if let Some(axis) = axis {
        return out(axis, lerp(a.1, b.1, p));
    }
    let quat = |axis: Option<[f32; 3]>, angle: f32| {
        let [x, y, z] = axis.unwrap_or([0., 0., 1.]);
        let (s, c) = (angle / 2.).sin_cos();
        [x * s, y * s, z * s, c]
    };
    let (qa, qb) = (quat(ua, a.1), quat(ub, b.1));
    let dot = qa.iter().zip(qb).map(|(x, y)| x * y).sum::<f32>().clamp(-1., 1.);
    let q = if dot.abs() == 1. {
        qa
    } else {
        let theta = dot.acos();
        let w = (p * theta).sin() / (1. - dot * dot).sqrt();
        let k = (p * theta).cos() - dot * w;
        std::array::from_fn(|i| qa[i] * k + qb[i] * w)
    };
    let s = (1. - q[3] * q[3]).max(0.).sqrt();
    if s < 1e-6 {
        return TransformOp::Rotate(0.);
    }
    out([q[0] / s, q[1] / s, q[2] / s], 2. * q[3].clamp(-1., 1.).acos())
}
pub(crate) fn transform(a: &[TransformOp], b: &[TransformOp], p: f32) -> Vec<TransformOp> {
    use TransformOp::*;
    let mut result = Vec::new();
    for i in 0..a.len().max(b.len()) {
        let x;
        let y;
        let left = if let Some(op) = a.get(i) {
            op
        } else {
            x = identity(&b[i]);
            &x
        };
        let right = if let Some(op) = b.get(i) {
            op
        } else {
            y = identity(&a[i]);
            &y
        };
        let op = match (left, right) {
            (Translate(x, y), Translate(u, v)) => Translate(length(x, u, p, false), length(y, v, p, false)),
            (Scale(x, y), Scale(u, v)) => Scale(lerp(*x, *u, p), lerp(*y, *v, p)),
            (Rotate(x), Rotate(y)) => Rotate(lerp(*x, *y, p)),
            (Skew(x, y), Skew(u, v)) => Skew(lerp(*x, *u, p), lerp(*y, *v, p)),
            (TranslateZ(x), TranslateZ(y)) => TranslateZ(lerp(*x, *y, p)),
            (Scale3(x, y, z), Scale3(u, v, w)) => Scale3(lerp(*x, *u, p), lerp(*y, *v, p), lerp(*z, *w, p)),
            (Scale(x, y), Scale3(u, v, w)) => Scale3(lerp(*x, *u, p), lerp(*y, *v, p), lerp(1., *w, p)),
            (Scale3(x, y, z), Scale(u, v)) => Scale3(lerp(*x, *u, p), lerp(*y, *v, p), lerp(*z, 1., p)),
            (RotateAxis { axis, angle }, RotateAxis { axis: to, angle: end }) => rotation((*axis, *angle), (*to, *end), p),
            (Rotate(x), RotateAxis { axis, angle }) => rotation(([0., 0., 1.], *x), (*axis, *angle), p),
            (RotateAxis { axis, angle }, Rotate(y)) => rotation((*axis, *angle), ([0., 0., 1.], *y), p),
            _ => {
                let m = |list: &[TransformOp]| {
                    resolve_transform_matrix(list, &TransformOrigin::default(), Rect::new(0., 0., 0., 0.))
                        .unwrap_or([1., 0., 0., 1., 0., 0.])
                };
                let op = matrix_pair(m(&a[i.min(a.len())..]), m(&b[i.min(b.len())..]), p);
                if let Some(op) = op {
                    result.push(op)
                } else {
                    return if p < 0.5 { a.to_vec() } else { b.to_vec() };
                }
                break;
            }
        };
        result.push(op);
    }
    result
}
