//! CSS transforms: the computed function list, the individual `translate`, `rotate` and
//! `scale` properties, their parsers and the affine helpers.
//!
//! A list of 2D functions is composed in `f32`. Lists containing 3D functions
//! accumulate a homogeneous 4×4 matrix in `f64`.
#![forbid(unsafe_code)]

use crate::shorthand::{ident_in, kw, parse_lp, single, trim, Builder};
use crate::style::{BoxStyle, PropId};
use crate::tokenizer::Token;
use crate::values::{comp_function, comp_ident, parse_angle_ctx, parse_length, parse_number, split_commas, split_components, LengthCtx, LengthPercentage};
use makepad_web_types::{Point, Rect};
use std::borrow::Cow;

#[derive(Clone, Debug, PartialEq)]
pub enum TransformOp {
    Translate(LengthPercentage, LengthPercentage),
    Scale(f32, f32),
    Rotate(f32),
    Skew(f32, f32),
    Matrix([f32; 6]),
    /// `rotate3d()`, `rotateX()` and `rotateY()`: the axis as given, the angle in radians.
    RotateAxis { axis: [f32; 3], angle: f32 },
    Scale3(f32, f32, f32),
    TranslateZ(f32),
    /// `matrix3d()` in column-major order.
    Matrix3d([f32; 16]),
}

impl TransformOp {
    fn is_3d(&self) -> bool {
        matches!(self, Self::RotateAxis { .. } | Self::Scale3(..) | Self::TranslateZ(_) | Self::Matrix3d(_))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransformOrigin {
    pub x: LengthPercentage,
    pub y: LengthPercentage,
}

impl Default for TransformOrigin {
    fn default() -> Self {
        Self { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) }
    }
}

/// Compose two CSS matrices, applying the inner matrix to points first.
pub fn mul_affine(outer: [f32; 6], inner: [f32; 6]) -> [f32; 6] {
    let [a, b, c, d, x, y] = outer;
    let [e, f, g, h, u, v] = inner;
    [a * e + c * f, b * e + d * f, a * g + c * h, b * g + d * h, a * u + c * v + x, b * u + d * v + y]
}

pub fn map_point([a, b, c, d, tx, ty]: [f32; 6], p: Point) -> Point {
    Point::new(a * p.x + c * p.y + tx, b * p.x + d * p.y + ty)
}

/// Invert a finite CSS matrix whose determinant clears the hit-test tolerance.
pub fn invert_affine(m: [f32; 6]) -> Option<[f32; 6]> {
    let [a, b, c, d, tx, ty] = m.map(f64::from);
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() <= 1e-6 {
        return None;
    }
    let inverse = [d, -b, -c, a, c * ty - d * tx, b * tx - a * ty].map(|v| (v / det) as f32);
    inverse.iter().all(|n| n.is_finite()).then_some(inverse)
}

/// A 4×4 matrix as rows, applied to column vectors.
type M4 = [[f64; 4]; 4];
const I4: M4 = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.], [0., 0., 0., 1.]];

fn mul4(a: M4, b: M4) -> M4 {
    std::array::from_fn(|r| std::array::from_fn(|c| (0..4).map(|k| a[r][k] * b[k][c]).sum()))
}

fn translate4(x: f64, y: f64, z: f64) -> M4 {
    let mut m = I4;
    (m[0][3], m[1][3], m[2][3]) = (x, y, z);
    m
}

/// A rotation by `angle` about `axis` (CSS Transforms 2 §13.1); the identity for a zero axis.
fn rotate4(axis: [f32; 3], angle: f32) -> M4 {
    let [x, y, z] = axis.map(f64::from);
    let len = (x * x + y * y + z * z).sqrt();
    if len == 0.0 || !len.is_finite() {
        return I4;
    }
    let (x, y, z) = (x / len, y / len, z / len);
    let (s, c) = f64::from(angle).sin_cos();
    let t = 1.0 - c;
    [[c + x * x * t, x * y * t - z * s, x * z * t + y * s, 0.],
        [y * x * t + z * s, c + y * y * t, y * z * t - x * s, 0.],
        [z * x * t - y * s, z * y * t + x * s, c + z * z * t, 0.],
        [0., 0., 0., 1.]]
}

fn op4(op: &TransformOp, width: f32, height: f32) -> M4 {
    let from2 = |[a, b, c, d, tx, ty]: [f32; 6]| {
        let mut m = I4;
        (m[0][0], m[1][0], m[0][1], m[1][1], m[0][3], m[1][3]) = (a.into(), b.into(), c.into(), d.into(), tx.into(), ty.into());
        m
    };
    match op {
        TransformOp::Translate(x, y) => translate4(x.resolve(width).into(), y.resolve(height).into(), 0.),
        TransformOp::TranslateZ(z) => translate4(0., 0., f64::from(*z)),
        TransformOp::Scale(x, y) => from2([*x, 0., 0., *y, 0., 0.]),
        TransformOp::Scale3(x, y, z) => {
            let mut m = from2([*x, 0., 0., *y, 0., 0.]);
            m[2][2] = f64::from(*z);
            m
        }
        TransformOp::Rotate(angle) => rotate4([0., 0., 1.], *angle),
        TransformOp::RotateAxis { axis, angle } => rotate4(*axis, *angle),
        TransformOp::Skew(x, y) => from2([1., y.tan(), x.tan(), 1., 0., 0.]),
        TransformOp::Matrix(m) => from2(*m),
        TransformOp::Matrix3d(m) => std::array::from_fn(|r| std::array::from_fn(|c| f64::from(m[c * 4 + r]))),
    }
}

/// The list as one 4×4 matrix around the origin of `border_box`.
fn accumulate(ops: &[TransformOp], origin: &TransformOrigin, border_box: Rect) -> M4 {
    let (width, height) = (border_box.width, border_box.height);
    let ox = f64::from(border_box.x + origin.x.resolve(width));
    let oy = f64::from(border_box.y + origin.y.resolve(height));
    let m = ops.iter().fold(translate4(ox, oy, 0.), |m, op| mul4(m, op4(op, width, height)));
    mul4(m, translate4(-ox, -oy, 0.))
}

/// Resolve the reference-box percentages and apply the transform around its
/// document-space origin, preserving the CSS function order.
pub fn resolve_transform_matrix(
    ops: &[TransformOp],
    origin: &TransformOrigin,
    border_box: Rect,
) -> Option<[f32; 6]> {
    if ops.is_empty() {
        return None;
    }
    if ops.iter().any(TransformOp::is_3d) {
        let m = accumulate(ops, origin, border_box);
        // On the element's z=0 plane a constant homogeneous divisor still gives
        // an affine transform (e.g. perspective followed by translateZ).
        let w = m[3][3];
        if m[3][0] != 0.0 || m[3][1] != 0.0 || w <= 0.0 || !w.is_finite() {
            return None;
        }
        let flat = [m[0][0], m[1][0], m[0][1], m[1][1], m[0][3], m[1][3]].map(|v| (v / w) as f32);
        return flat.iter().all(|v| v.is_finite()).then_some(flat);
    }
    let width = border_box.width;
    let height = border_box.height;
    let ox = border_box.x + origin.x.resolve(width);
    let oy = border_box.y + origin.y.resolve(height);
    let translate = |x, y| [1.0, 0.0, 0.0, 1.0, x, y];
    let mut m = translate(ox, oy);
    for op in ops {
        let local = match op {
            TransformOp::Translate(x, y) => translate(x.resolve(width), y.resolve(height)),
            TransformOp::Scale(x, y) => [*x, 0.0, 0.0, *y, 0.0, 0.0],
            TransformOp::Rotate(angle) => {
                let (s, c) = angle.sin_cos();
                [c, s, -s, c, 0.0, 0.0]
            }
            TransformOp::Skew(x, y) => [1.0, y.tan(), x.tan(), 1.0, 0.0, 0.0],
            TransformOp::Matrix(m) => *m,
            _ => unreachable!("3D lists take the 4x4 path"),
        };
        m = mul_affine(m, local);
    }
    m = mul_affine(m, translate(-ox, -oy));
    m.iter().all(|v| v.is_finite()).then_some(m)
}

/// The list as `matrix3d()` would give it (column-major), or `None` for a list of 2D functions.
pub fn resolve_transform_matrix3d(ops: &[TransformOp], origin: &TransformOrigin, border_box: Rect) -> Option<[f32; 16]> {
    if !ops.iter().any(TransformOp::is_3d) {
        return None;
    }
    let m = accumulate(ops, origin, border_box);
    let out: [f32; 16] = std::array::from_fn(|i| m[i % 4][i / 4] as f32);
    out.iter().all(|v| v.is_finite()).then_some(out)
}

impl BoxStyle {
    /// True for a `transform` list or an individual transform property other than `none`.
    pub fn has_transform(&self) -> bool {
        !self.transform.is_empty() || self.translate.is_some() || self.rotate.is_some() || self.scale.is_some()
    }

    /// The functions that transform the box: `translate`, `rotate`, `scale`, then the
    /// `transform` list (CSS Transforms 2 §6). Borrowed when no individual property is set.
    pub fn transform_list(&self) -> Cow<'_, [TransformOp]> {
        if self.translate.is_none() && self.rotate.is_none() && self.scale.is_none() {
            return Cow::Borrowed(&self.transform);
        }
        let mut ops = Vec::with_capacity(self.transform.len() + 4);
        if let Some((x, y, z)) = &self.translate {
            ops.push(TransformOp::Translate(x.clone(), y.clone()));
            if *z != 0.0 { ops.push(TransformOp::TranslateZ(*z)); }
        }
        match self.rotate {
            Some(([x, y, z], angle)) if x == 0.0 && y == 0.0 && z > 0.0 => ops.push(TransformOp::Rotate(angle)),
            Some((axis, angle)) => ops.push(TransformOp::RotateAxis { axis, angle }),
            None => {}
        }
        match self.scale {
            Some([x, y, z]) if z == 1.0 => ops.push(TransformOp::Scale(x, y)),
            Some([x, y, z]) => ops.push(TransformOp::Scale3(x, y, z)),
            None => {}
        }
        ops.extend(self.transform.iter().cloned());
        Cow::Owned(ops)
    }

    /// The box's transform as a 2D affine map, or `None` without one.
    pub fn transform_matrix(&self, border_box: Rect) -> Option<[f32; 6]> {
        if !self.has_transform() {
            return None;
        }
        resolve_transform_matrix(&self.transform_list(), &self.transform_origin, border_box)
    }

    /// True when `backface-visibility: hidden` hides the box: its transform turns its back to
    /// the viewer, which is a negative third-row, third-column component (Transforms 2 §9).
    pub fn backface_culled(&self, border_box: Rect) -> bool {
        if !self.backface_hidden || !self.has_transform() {
            return false;
        }
        let ops = self.transform_list();
        ops.iter().any(TransformOp::is_3d) && accumulate(&ops, &self.transform_origin, border_box)[2][2] < 0.0
    }

    /// True when `will-change` names a property whose non-initial value makes a stacking
    /// context (Will Change 1 §3); `containing_block` asks the same for a containing block.
    pub fn will_change(&self, containing_block: bool) -> bool {
        const BOTH: [&str; 7] = ["transform", "translate", "rotate", "scale", "perspective", "filter", "backdrop-filter"];
        const STACKING: [&str; 6] = ["opacity", "clip-path", "isolation", "mix-blend-mode", "mask", "mask-image"];
        self.will_change.iter().any(|name| {
            let name = name.strip_prefix("-webkit-").unwrap_or(name);
            BOTH.contains(&name) || (!containing_block && STACKING.contains(&name))
        })
    }
}

fn transform_op(v: &[Token], ctx: &LengthCtx, out: &mut Vec<TransformOp>) -> Option<()> {
    let (name, args) = comp_function(v)?;
    let args = split_commas(args);
    let part = |i| args.get(i).copied().map(trim).and_then(single);
    let safe = |n: f32| if n.is_nan() { 0.0 } else { n };
    let number = |i| parse_number(part(i)?, ctx).map(safe);
    let scale_arg = |i| crate::calc::parse_number_or_percentage(part(i)?, ctx).map(safe);
    let length = |i| parse_lp(part(i)?, ctx);
    let depth = |i| parse_length(part(i)?, ctx).map(safe);
    let radians = |i| parse_angle_ctx(part(i)?, ctx).map(|d| safe(d).to_radians());
    let about = |axis, i| Some(TransformOp::RotateAxis { axis, angle: radians(i)? });
    let zero = LengthPercentage::ZERO;
    let op = match (name.to_ascii_lowercase().as_str(), args.len()) {
        ("translate" | "translatex", 1) => TransformOp::Translate(length(0)?, zero),
        ("translatey", 1) => TransformOp::Translate(zero, length(0)?),
        ("translate", 2) => TransformOp::Translate(length(0)?, length(1)?),
        ("translate3d", 3) => {
            let z = depth(2)?;
            out.push(TransformOp::Translate(length(0)?, length(1)?));
            TransformOp::TranslateZ(z)
        }
        ("translatez", 1) => TransformOp::TranslateZ(depth(0)?),
        ("scale", 1) => { let s = scale_arg(0)?; TransformOp::Scale(s, s) }
        ("scale", 2) => TransformOp::Scale(scale_arg(0)?, scale_arg(1)?),
        ("scalex", 1) => TransformOp::Scale(scale_arg(0)?, 1.0),
        ("scaley", 1) => TransformOp::Scale(1.0, scale_arg(0)?),
        ("scale3d", 3) => TransformOp::Scale3(scale_arg(0)?, scale_arg(1)?, scale_arg(2)?),
        ("scalez", 1) => TransformOp::Scale3(1.0, 1.0, scale_arg(0)?),
        ("rotate" | "rotatez", 1) => TransformOp::Rotate(radians(0)?),
        ("rotatex", 1) => about([1.0, 0.0, 0.0], 0)?,
        ("rotatey", 1) => about([0.0, 1.0, 0.0], 0)?,
        ("rotate3d", 4) => about([number(0)?, number(1)?, number(2)?], 3)?,
        ("skew" | "skewx", 1) => TransformOp::Skew(radians(0)?, 0.0),
        ("skewy", 1) => TransformOp::Skew(0.0, radians(0)?),
        ("skew", 2) => TransformOp::Skew(radians(0)?, radians(1)?),
        ("matrix", 6) => TransformOp::Matrix([number(0)?, number(1)?, number(2)?, number(3)?, number(4)?, number(5)?]),
        ("perspective", 1) => {
            let mut matrix = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.];
            if !ident_in(part(0)?, &["none"]) {
                let distance = depth(0)?;
                if distance < 0.0 && !matches!(part(0)?.first(), Some(Token::Function(_))) { return None; }
                matrix[11] = -1.0 / distance.max(1.0);
            }
            TransformOp::Matrix3d(matrix)
        }
        ("matrix3d", 16) => {
            let mut m = [0.0; 16];
            for (i, v) in m.iter_mut().enumerate() { *v = number(i)?; }
            TransformOp::Matrix3d(m)
        }
        _ => return None,
    };
    out.push(op);
    Some(())
}

pub(crate) fn transforms(v: &[Token], ctx: &LengthCtx) -> Option<Vec<TransformOp>> {
    if ident_in(v, &["none"]) {
        return Some(Vec::new());
    }
    let parts = split_components(v);
    if parts.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        transform_op(part, ctx, &mut out)?;
    }
    Some(out)
}

/// `translate: none | <length-percentage> [<length-percentage> <length>?]?`.
fn translate(v: &[Token], ctx: &LengthCtx) -> Option<Option<(LengthPercentage, LengthPercentage, f32)>> {
    if ident_in(v, &["none"]) { return Some(None); }
    let parts = split_components(v);
    let lp = |i: usize| parts.get(i).map_or(Some(LengthPercentage::ZERO), |c| parse_lp(c, ctx));
    let z = parts.get(2).map_or(Some(0.0), |c| parse_length(c, ctx).filter(|z| z.is_finite()))?;
    (1..=3).contains(&parts.len()).then_some(())?;
    Some(Some((lp(0)?, lp(1)?, z)))
}

/// `rotate: none | <angle> | [x | y | z | <number>{3}] && <angle>`, as an axis and radians.
fn rotate(v: &[Token], ctx: &LengthCtx) -> Option<Option<([f32; 3], f32)>> {
    if ident_in(v, &["none"]) { return Some(None); }
    let mut parts = split_components(v);
    // The angle comes first or last. A bare zero is a number, not an angle.
    let is_angle = |c: &[Token]| !matches!(c, [Token::Number { .. }]) && parse_angle_ctx(c, ctx).is_some();
    let at = if parts.first().is_some_and(|c| is_angle(c)) { 0 } else { parts.len().checked_sub(1)? };
    let angle = Some(parts.remove(at)).filter(|c| is_angle(c)).and_then(|c| parse_angle_ctx(c, ctx))?.to_radians();
    let axis = match parts.as_slice() {
        [] => [0.0, 0.0, 1.0],
        [word] => kw(word, &[("x", [1.0, 0.0, 0.0]), ("y", [0.0, 1.0, 0.0]), ("z", [0.0, 0.0, 1.0])])?,
        [x, y, z] => [parse_number(x, ctx)?, parse_number(y, ctx)?, parse_number(z, ctx)?],
        _ => return None,
    };
    (angle.is_finite() && axis.iter().all(|n| n.is_finite())).then_some(Some((axis, angle)))
}

/// `scale: none | [<number> | <percentage>]{1,3}`.
fn scale(v: &[Token], ctx: &LengthCtx) -> Option<Option<[f32; 3]>> {
    if ident_in(v, &["none"]) { return Some(None); }
    let parts = split_components(v);
    let factor = |c: &&[Token]| crate::calc::parse_number_or_percentage(c, ctx).map(|n| if n.is_nan() { 0.0 } else { n.clamp(-f32::MAX, f32::MAX) });
    let f: Vec<f32> = parts.iter().map(factor).collect::<Option<_>>()?;
    Some(Some(match f.as_slice() {
        [x] => [*x, *x, 1.0],
        [x, y] => [*x, *y, 1.0],
        [x, y, z] => [*x, *y, *z],
        _ => return None,
    }))
}

/// `will-change: auto | <animateable-feature>#`, as lowercased names; `auto` is the empty list.
fn will_change(v: &[Token]) -> Option<Vec<String>> {
    if ident_in(v, &["auto"]) { return Some(Vec::new()); }
    const EXCLUDED: [&str; 9] = ["will-change", "none", "all", "auto", "initial", "inherit", "unset", "revert", "default"];
    split_commas(v).into_iter().map(|part| {
        let word = comp_ident(trim(part))?.to_ascii_lowercase();
        (!EXCLUDED.contains(&word.as_str())).then_some(word)
    }).collect()
}

impl Builder<'_> {
    pub(crate) fn apply_transform_property(&mut self, id: PropId, v: &[Token]) -> bool {
        use PropId as P;
        let ctx = &self.ctx;
        macro_rules! assign {
            ($field:ident, $expr:expr) => {{
                let Some(value) = $expr else { return false };
                self.bx.$field = value;
            }};
        }
        match id {
            P::Transform => {
                assign!(transform, transforms(v, ctx));
                let css = if v.iter().any(|t| matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("perspective"))) {
                    crate::cssom_specified::serialize_specified_property("transform", v)
                } else { None };
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(id, css);
                }
            }
            P::TransformOrigin => {
                let Some((origin, z)) = transform_origin_with_z(v, ctx) else { return false };
                self.bx.transform_origin = origin;
                if z != 0.0 || self.bx.ext.as_ref().is_some_and(|e| e.transform_origin_z != 0.0) {
                    self.bx.ext.get_or_insert_with(Default::default).transform_origin_z = z;
                }
            }
            P::Translate => assign!(translate, translate(v, ctx)),
            P::Rotate => assign!(rotate, rotate(v, ctx)),
            P::Scale => assign!(scale, scale(v, ctx)),
            P::BackfaceVisibility => assign!(backface_hidden, kw(v, &[("visible", false), ("hidden", true)])),
            P::WillChange => assign!(will_change, will_change(v)),
            _ => unreachable!("not a transform property"),
        }
        true
    }

    pub(crate) fn copy_transform_property(&mut self, id: PropId, sb: &BoxStyle) {
        use PropId as P;
        match id {
            P::Transform => self.bx.transform = sb.transform.clone(),
            P::TransformOrigin => {
                self.bx.transform_origin = sb.transform_origin.clone();
                let z = sb.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
                if z != 0.0 || self.bx.ext.as_ref().is_some_and(|e| e.transform_origin_z != 0.0) {
                    self.bx.ext.get_or_insert_with(Default::default).transform_origin_z = z;
                }
            }
            P::Translate => self.bx.translate = sb.translate.clone(),
            P::Rotate => self.bx.rotate = sb.rotate,
            P::Scale => self.bx.scale = sb.scale,
            P::BackfaceVisibility => self.bx.backface_hidden = sb.backface_hidden,
            P::WillChange => self.bx.will_change = sb.will_change.clone(),
            _ => unreachable!("not a transform property"),
        }
    }
}

/// The WebKit unitless-length quirk: a bare `<number>` in `-webkit-perspective`
/// and in the `perspective()` function of `-webkit-transform` is a `px` length
/// (CSS Transforms 2, WebKit compatibility). Applied when a declaration is parsed,
/// so the cascade and the CSSOM both see the `px` form.
pub(crate) fn webkit_unitless_px(name: &str, value: &mut [Token]) {
    let px = |t: &mut Token| {
        if let Token::Number { value, is_integer, has_sign } = *t {
            *t = Token::Dimension { value, unit: "px".into(), is_integer, has_sign };
        }
    };
    if name.eq_ignore_ascii_case("-webkit-perspective") {
        let idx: Vec<usize> = (0..value.len()).filter(|&i| value[i] != Token::Whitespace).collect();
        if let [only] = idx[..] { px(&mut value[only]); }
    } else if name.eq_ignore_ascii_case("-webkit-transform") {
        let mut i = 0;
        while i < value.len() {
            if matches!(&value[i], Token::Function(f) if f.eq_ignore_ascii_case("perspective")) {
                let end = crate::tokenizer::block_end(value, i).min(value.len());
                let args: Vec<usize> = (i + 1..end).filter(|&j| value[j] != Token::Whitespace).collect();
                if let [only] = args[..] { px(&mut value[only]); }
                i = end;
            }
            i += 1;
        }
    }
}

#[cfg(test)]
pub(crate) fn transform_origin(v: &[Token], ctx: &LengthCtx) -> Option<TransformOrigin> {
    transform_origin_with_z(v, ctx).map(|(o, _)| o)
}

pub(crate) fn transform_origin_with_z(v: &[Token], ctx: &LengthCtx) -> Option<(TransformOrigin, f32)> {
    let mut parts = split_components(v);
    let mut z = 0.0f32;
    if parts.len() == 3 {
        z = parse_length(parts.pop()?, ctx)?;
    }
    let horiz_kw = |c: &[Token]| kw(c, &[("left", 0.0), ("center", 50.0), ("right", 100.0)]).map(LengthPercentage::Percent);
    let vert_kw = |c: &[Token]| kw(c, &[("top", 0.0), ("center", 50.0), ("bottom", 100.0)]).map(LengthPercentage::Percent);
    let mid = LengthPercentage::Percent(50.0);
    let (x, y) = match parts.as_slice() {
        [one] if ident_in(one, &["top", "bottom"]) => (mid, vert_kw(one)?),
        [one] => (horiz_kw(one).or_else(|| parse_lp(one, ctx))?, mid),
        // CSS Transforms 1 §10: swapped order is ONLY valid when BOTH values are keywords!
        [first, second] if ident_in(first, &["top", "bottom"]) && ident_in(second, &["left", "center", "right"]) => {
            (horiz_kw(second)?, vert_kw(first)?)
        }
        [first, second] if ident_in(first, &["center"]) && ident_in(second, &["left", "right"]) => {
            (horiz_kw(second)?, mid)
        }
        [x, y] => {
            let xv = horiz_kw(x).or_else(|| parse_lp(x, ctx))?;
            let yv = vert_kw(y).or_else(|| parse_lp(y, ctx))?;
            (xv, yv)
        }
        _ => return None,
    };
    Some((TransformOrigin { x, y }, z))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenize;

    #[test]
    fn transform_list_order_origin_and_inverse() {
        let ctx = LengthCtx::default();
        let rect = Rect::new(40.0, 60.0, 80.0, 20.0);
        let pivot = transform_origin(&tokenize("top right"), &ctx).unwrap();
        let ops = transforms(&tokenize("translate(25%, -10px) rotate(0.25turn) scaleX(2)"), &ctx).unwrap();
        let m = resolve_transform_matrix(&ops, &pivot, rect).unwrap();
        // Relative to top right (120, 60), (80, 60) scales to (-80, 0),
        // rotates to (0, -80), then translates by (20, -10).
        let p = Point::new(80.0, 60.0);
        let mapped = map_point(m, p);
        assert!((mapped.x - 140.0).abs() < 0.001 && (mapped.y + 30.0).abs() < 0.001);
        let unmapped = map_point(invert_affine(m).unwrap(), mapped);
        assert!((unmapped.x - p.x).abs() < 0.001 && (unmapped.y - p.y).abs() < 0.001);
        assert!(invert_affine([1.0, 0.0, 0.0, 1e-7, 0.0, 0.0]).is_none());
        assert!(resolve_transform_matrix(&[TransformOp::Scale(f32::NAN, 1.0)], &pivot, rect).is_none());
    }

    fn close(a: [f32; 6], b: [f32; 6]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5)
    }

    fn flat(css: &str) -> [f32; 6] {
        let origin = TransformOrigin { x: LengthPercentage::ZERO, y: LengthPercentage::ZERO };
        let ops = transforms(&tokenize(css), &LengthCtx::default()).unwrap_or_else(|| panic!("{css} parses"));
        resolve_transform_matrix(&ops, &origin, Rect::new(0.0, 0.0, 100.0, 50.0)).unwrap()
    }

    #[test]
    fn three_d_functions_flatten_exactly() {
        // CSS Transforms 2 §13.1: the 4x4 of each function, whose x and y rows are kept.
        assert!((flat("rotateY(60deg)")[0] - 0.5).abs() < 1e-6, "rotateY scales x by its cosine");
        assert!(close(flat("rotateX(60deg) rotateY(60deg)"), [0.5, 0.75, 0.0, 0.5, 0.0, 0.0]));
        assert!(close(flat("rotate3d(0, 0, 1, 90deg)"), flat("rotate(90deg)")));
        assert!(close(flat("rotate3d(0, 0, 0, 90deg)"), [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]), "a zero axis does not rotate");
        assert_eq!(flat("rotateZ(30deg)"), flat("rotate(30deg)"), "rotateZ is the 2D rotation, bit for bit");
        assert!(close(flat("translate3d(10px, 50%, 99px)"), [1.0, 0.0, 0.0, 1.0, 10.0, 25.0]), "z leaves the plane, x and y stay");
        assert!(close(flat("rotateY(90deg) translateZ(10px)"), [0.0, 0.0, 0.0, 1.0, 10.0, 0.0]), "a z shift turned into x");
        assert!(close(flat("scale3d(2, 3, 4) scaleZ(5)"), [2.0, 0.0, 0.0, 3.0, 0.0, 0.0]));
        assert!(close(flat("matrix3d(1,2,0,0, 3,4,0,0, 0,0,1,0, 5,6,7,1)"), [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]));
        let origin = TransformOrigin::default();
        let ops = transforms(&tokenize("rotateY(180deg)"), &LengthCtx::default()).unwrap();
        let m = resolve_transform_matrix(&ops, &origin, Rect::new(0.0, 0.0, 100.0, 50.0)).unwrap();
        assert!(close(m, [-1.0, 0.0, 0.0, 1.0, 100.0, 0.0]), "flipped about the centre of the box");
        let full = resolve_transform_matrix3d(&ops, &origin, Rect::new(0.0, 0.0, 100.0, 50.0)).unwrap();
        assert!((full[10] + 1.0).abs() < 1e-6 && (full[12] - 100.0).abs() < 1e-4, "the third diagonal term faces away");
        assert!(resolve_transform_matrix3d(&[TransformOp::Rotate(1.0)], &origin, Rect::ZERO).is_none());
    }

    #[test]
    fn perspective_identity_and_projective_coefficients() {
        let ctx = LengthCtx::default();
        let matrix = |css: &str| {
            let ops = transforms(&tokenize(css), &ctx).unwrap();
            resolve_transform_matrix3d(&ops, &TransformOrigin::default(), Rect::ZERO).unwrap()
        };
        assert_eq!(flat("matrix3d(1,0,0,0,0,1,0,0,0,0,1,-0.01,0,0,0,1) translateZ(50px)"), [2., 0., 0., 2., 0., 0.]);
        assert_eq!(matrix("perspective(none)")[11], 0.0);
        assert_eq!(matrix("perspective(0px)")[11], -1.0);
        assert_eq!(matrix("perspective(200px)")[11], -0.005);
        assert_eq!(matrix("matrix3d(1,0,0,0.25, 0,1,0,0, 0,0,1,0, 0,0,0,2)")[3], 0.25);
        for css in ["perspective(-1px)", "perspective(10%)", "translate3d(1px, 2px)", "translateZ(10%)", "rotate3d(1, 0, 0)",
            "scale3d(1, 2)", "rotateX(10)", "matrix3d(1,0,0,0, 0,1,0,0, 0,0,1,0)"] {
            assert!(transforms(&tokenize(css), &ctx).is_none(), "{css}");
        }
        // The `perspective` property is parsed and stored for the 3D paint path (CSS Transforms 2 §6).
        assert!(crate::validate_declaration("perspective", "500px").is_some(), "the property parses");
        assert!(crate::validate_declaration("perspective", "-1px").is_none(), "negative lengths are invalid");
        assert!(crate::validate_declaration("transform", "translate3d(0, 0, 0)").is_some());
    }

    #[test]
    fn individual_properties_compose_before_transform() {
        let ctx = LengthCtx::default();
        let style = BoxStyle {
            transform_origin: TransformOrigin { x: LengthPercentage::ZERO, y: LengthPercentage::ZERO },
            translate: translate(&tokenize("10px"), &ctx).unwrap(),
            rotate: rotate(&tokenize("90deg"), &ctx).unwrap(),
            scale: scale(&tokenize("2"), &ctx).unwrap(),
            transform: transforms(&tokenize("translateX(5px)"), &ctx).unwrap(),
            ..Default::default()
        };
        // (1, 0) moves to (6, 0), scales to (12, 0), turns to (0, 12) and shifts to (10, 12).
        let p = map_point(style.transform_matrix(Rect::new(0.0, 0.0, 40.0, 40.0)).unwrap(), Point::new(1.0, 0.0));
        assert!((p.x - 10.0).abs() < 1e-4 && (p.y - 12.0).abs() < 1e-4, "{p:?}");
        assert!(matches!(style.transform_list(), Cow::Owned(list) if list.len() == 4));
        let plain = BoxStyle { transform: style.transform.clone(), ..Default::default() };
        assert!(matches!(plain.transform_list(), Cow::Borrowed(_)), "no copy without an individual property");
        assert!(BoxStyle { translate: translate(&tokenize("0px"), &ctx).unwrap(), ..Default::default() }.has_transform());
        // The grammars (CSS Transforms 2 §5).
        assert_eq!(translate(&tokenize("10px 20% 30px"), &ctx), Some(Some((LengthPercentage::Px(10.0), LengthPercentage::Percent(20.0), 30.0))));
        assert_eq!(rotate(&tokenize("x 90deg"), &ctx).unwrap().unwrap().0, [1.0, 0.0, 0.0]);
        assert_eq!(rotate(&tokenize("0.5turn 1 2 3"), &ctx).unwrap().unwrap().0, [1.0, 2.0, 3.0]);
        assert_eq!(scale(&tokenize("50% 2"), &ctx), Some(Some([0.5, 2.0, 1.0])));
        assert_eq!((translate(&tokenize("none"), &ctx), rotate(&tokenize("none"), &ctx), scale(&tokenize("none"), &ctx)), (Some(None), Some(None), Some(None)));
        for bad in ["10px 20px 30%", "1px 2px 3px 4px", ""] { assert!(translate(&tokenize(bad), &ctx).is_none(), "translate: {bad}"); }
        for bad in ["90", "x", "x y 90deg", "1 2 90deg", "90deg 45deg"] { assert!(rotate(&tokenize(bad), &ctx).is_none(), "rotate: {bad}"); }
        for bad in ["1 2 3 4", "2px", ""] { assert!(scale(&tokenize(bad), &ctx).is_none(), "scale: {bad}"); }
        // Back faces: only a 3D turn shows one; a 2D mirror does not.
        let facing = |css: &str, hidden| BoxStyle { transform: transforms(&tokenize(css), &ctx).unwrap(), backface_hidden: hidden, ..Default::default() }
            .backface_culled(Rect::new(0.0, 0.0, 10.0, 10.0));
        assert!(facing("rotateY(180deg)", true) && facing("rotateX(100deg)", true) && facing("rotate3d(1, 1, 0, 180deg)", true));
        assert!(!facing("rotateY(180deg)", false) && !facing("rotateY(80deg)", true) && !facing("scaleX(-1)", true));
        assert_eq!(will_change(&tokenize("Transform, scroll-position")), Some(vec!["transform".to_string(), "scroll-position".to_string()]));
        assert!(will_change(&tokenize("all")).is_none() && will_change(&tokenize("opacity top")).is_none());
        let wc = |css: &str| BoxStyle { will_change: will_change(&tokenize(css)).unwrap(), ..Default::default() };
        assert!(wc("opacity").will_change(false) && !wc("opacity").will_change(true) && wc("transform").will_change(true));
        assert!(!wc("top, contents").will_change(false) && !wc("auto").will_change(false));
    }

    #[test]
    fn transform_perspective_none_and_webkit_unitless() {
        let ctx = LengthCtx::default();
        let m = |css: &str| resolve_transform_matrix3d(&transforms(&tokenize(css), &ctx).unwrap(),
            &TransformOrigin::default(), Rect::ZERO).unwrap();
        assert_eq!(m("perspective(none)")[11], 0.0, "perspective(none) is the identity");
        assert_eq!(m("perspective(none) translateZ(10px)")[14], 10.0);
        // Legacy `-webkit-` unitless lengths become px; standard properties stay strict.
        let quirk = |name: &str, css: &str| {
            let mut t = tokenize(css);
            webkit_unitless_px(name, &mut t);
            crate::tokenizer::serialize(&t)
        };
        assert_eq!(quirk("-webkit-perspective", "300"), "300px");
        assert_eq!(quirk("-webkit-transform", "perspective(20) rotate(1deg)"), "perspective(20px) rotate(1deg)");
        assert_eq!(quirk("perspective", "300"), "300");
        assert!(crate::validate_declaration("-webkit-perspective", "300").is_some());
        assert!(crate::validate_declaration("perspective", "300").is_none());
    }
}