#![forbid(unsafe_code)]
//! Unified SVG 2 + CSS Transforms 2D affine matrix, transform operation list,
//! `transform-box`, `transform-origin`, and individual `translate`/`rotate`/`scale` parsers.

use crate::values::{parse_angle_deg, parse_f32, parse_len, split_ws_parens, LenContext, SvgLen};

/// 2D affine transform matrix:
/// ```text
/// | a  c  e |   | x |   | a*x + c*y + e |
/// | b  d  f | * | y | = | b*x + d*y + f |
/// | 0  0  1 |   | 1 |   |       1       |
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform2d {
    pub a: f32,
    pub c: f32,
    pub e: f32,
    pub b: f32,
    pub d: f32,
    pub f: f32,
}

impl Default for Transform2d {
    fn default() -> Self {
        Self { a: 1.0, c: 0.0, e: 0.0, b: 0.0, d: 1.0, f: 0.0 }
    }
}

impl Transform2d {
    pub fn identity() -> Self {
        Self::default()
    }

    pub fn from_array(m: [f32; 6]) -> Self {
        Self { a: m[0], b: m[1], c: m[2], d: m[3], e: m[4], f: m[5] }
    }

    pub fn to_array(&self) -> [f32; 6] {
        [self.a, self.b, self.c, self.d, self.e, self.f]
    }

    pub fn translate(tx: f32, ty: f32) -> Self {
        Self { a: 1.0, c: 0.0, e: tx, b: 0.0, d: 1.0, f: ty }
    }

    pub fn scale(sx: f32, sy: f32) -> Self {
        Self { a: sx, c: 0.0, e: 0.0, b: 0.0, d: sy, f: 0.0 }
    }

    pub fn rotate(angle_rad: f32) -> Self {
        let (s, c) = angle_rad.sin_cos();
        Self { a: c, c: -s, e: 0.0, b: s, d: c, f: 0.0 }
    }

    pub fn rotate_around(angle_rad: f32, cx: f32, cy: f32) -> Self {
        Self::translate(-cx, -cy)
            .then(&Self::rotate(angle_rad))
            .then(&Self::translate(cx, cy))
    }

    pub fn skew_x(angle_rad: f32) -> Self {
        Self { a: 1.0, c: angle_rad.tan(), e: 0.0, b: 0.0, d: 1.0, f: 0.0 }
    }

    pub fn skew_y(angle_rad: f32) -> Self {
        Self { a: 1.0, c: 0.0, e: 0.0, b: angle_rad.tan(), d: 1.0, f: 0.0 }
    }

    /// Applies `self` first, then `other` (`other * self`).
    pub fn then(&self, other: &Transform2d) -> Transform2d {
        Transform2d {
            a: other.a * self.a + other.c * self.b,
            c: other.a * self.c + other.c * self.d,
            e: other.a * self.e + other.c * self.f + other.e,
            b: other.b * self.a + other.d * self.b,
            d: other.b * self.c + other.d * self.d,
            f: other.b * self.e + other.d * self.f + other.f,
        }
    }

    /// Standard matrix multiplication `self * rhs` (applies `rhs` first, then `self`).
    pub fn pre_mul(&self, rhs: &Transform2d) -> Transform2d {
        rhs.then(self)
    }

    pub fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        (self.a * x + self.c * y + self.e, self.b * x + self.d * y + self.f)
    }

    pub fn scale_factor(&self) -> f32 {
        ((self.a * self.a + self.b * self.b).sqrt() + (self.c * self.c + self.d * self.d).sqrt())
            * 0.5
    }

    pub fn is_finite(&self) -> bool {
        self.a.is_finite()
            && self.b.is_finite()
            && self.c.is_finite()
            && self.d.is_finite()
            && self.e.is_finite()
            && self.f.is_finite()
    }

    pub fn is_identity(&self) -> bool {
        self.a == 1.0 && self.b == 0.0 && self.c == 0.0 && self.d == 1.0 && self.e == 0.0 && self.f == 0.0
    }

    pub fn determinant(&self) -> f32 {
        self.a * self.d - self.b * self.c
    }

    pub fn validate_or_identity(self) -> Self {
        if self.is_finite() { self } else { Self::identity() }
    }

    /// Returns the inverse transform, or `None` if singular or non-finite.
    pub fn invert(&self) -> Option<Transform2d> {
        if !self.is_finite() {
            return None;
        }
        let det = f64::from(self.a) * f64::from(self.d) - f64::from(self.b) * f64::from(self.c);
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        let id = 1.0 / det;
        let inv = Transform2d {
            a: (f64::from(self.d) * id) as f32,
            b: (-f64::from(self.b) * id) as f32,
            c: (-f64::from(self.c) * id) as f32,
            d: (f64::from(self.a) * id) as f32,
            e: ((f64::from(self.c) * f64::from(self.f) - f64::from(self.d) * f64::from(self.e)) * id) as f32,
            f: ((f64::from(self.b) * f64::from(self.e) - f64::from(self.a) * f64::from(self.f)) * id) as f32,
        };
        inv.is_finite().then_some(inv)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TransformBox {
    #[default]
    ViewBox,
    FillBox,
    StrokeBox,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SvgTransformOp {
    Matrix([f32; 6]),
    Translate(SvgLen, SvgLen),
    Scale(f32, f32),
    Rotate(f32),
    RotateAround(f32, f32, f32),
    SkewX(f32),
    SkewY(f32),
    /// A CSS 3D transform function as its column-major 4x4 matrix (see `transform_3d`).
    Matrix3d([f32; 16]),
}

/// Parses CSS `transform-box`.
pub fn parse_transform_box(s: &str) -> TransformBox {
    match s.trim().to_ascii_lowercase().as_str() {
        "fill-box" | "content-box" => TransformBox::FillBox,
        "stroke-box" | "border-box" => TransformBox::StrokeBox,
        _ => TransformBox::ViewBox,
    }
}

/// Parses CSS `transform-origin`.
pub fn parse_transform_origin(s: &str) -> Option<(SvgLen, SvgLen)> {
    let toks = split_ws_parens(s);
    let kw_h = |t: &str| match t.to_ascii_lowercase().as_str() {
        "left" => Some(SvgLen::Pct(0.0)),
        "center" => Some(SvgLen::Pct(50.0)),
        "right" => Some(SvgLen::Pct(100.0)),
        _ => None,
    };
    let kw_v = |t: &str| match t.to_ascii_lowercase().as_str() {
        "top" => Some(SvgLen::Pct(0.0)),
        "center" => Some(SvgLen::Pct(50.0)),
        "bottom" => Some(SvgLen::Pct(100.0)),
        _ => None,
    };
    if toks.len() == 3 {
        match parse_len(toks[2])? {
            SvgLen::Px(_) => {}
            _ => return None,
        }
    } else if toks.is_empty() || toks.len() > 3 {
        return None;
    }
    if toks.len() == 1 {
        let one = toks[0];
        if let Some(y) = kw_v(one) {
            return Some((SvgLen::Pct(50.0), y));
        }
        return Some((kw_h(one).or_else(|| parse_len(one))?, SvgLen::Pct(50.0)));
    }
    let (a, b) = (toks[0], toks[1]);
    if let (Some(x), Some(y)) = (kw_h(a).or_else(|| parse_len(a)), kw_v(b).or_else(|| parse_len(b))) {
        return Some((x, y));
    }
    Some((kw_h(b)?, kw_v(a)?))
}

/// Parses CSS individual `translate` property.
pub fn parse_translate_prop(s: &str) -> Option<(SvgLen, SvgLen)> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("none") {
        return None;
    }
    let toks = split_ws_parens(s);
    let x = parse_len(toks.first()?)?;
    let y = toks.get(1).and_then(|t| parse_len(t)).unwrap_or(SvgLen::Px(0.0));
    Some((x, y))
}

/// Parses CSS individual `scale` property.
pub fn parse_scale_prop(s: &str) -> Option<(f32, f32)> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("none") {
        return None;
    }
    let toks: Vec<&str> = s.split_ascii_whitespace().collect();
    let num = |t: &str| {
        if let Some(p) = t.strip_suffix('%') { parse_f32(p).map(|v| v * 0.01) } else { parse_f32(t) }
    };
    let sx = num(toks.first()?)?;
    let sy = toks.get(1).and_then(|t| num(t)).unwrap_or(sx);
    Some((sx, sy))
}

/// Parses CSS individual `rotate` property (degrees).
pub fn parse_rotate_prop(s: &str) -> Option<f32> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("none") {
        return None;
    }
    parse_angle_deg(s.split_ascii_whitespace().last()?)
}

/// Strictly parses an SVG `transform` attribute (`css_mode = false`) or CSS `transform`
/// (`css_mode = true`) into unresolved ops so percentages resolve against `transform-box`.
pub fn parse_transform_ops(s: &str, css_mode: bool) -> Option<Vec<SvgTransformOp>> {
    let mut rest = s.trim();
    if rest.is_empty() {
        return Some(Vec::new());
    }
    if css_mode && rest.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let mut ops = Vec::new();
    while !rest.is_empty() {
        if !ops.is_empty() && !css_mode {
            if let Some(r) = rest.strip_prefix(',') {
                rest = r.trim_start();
                if rest.is_empty() {
                    return None;
                }
            }
        }
        let open = rest.find('(')?;
        let raw_name = rest[..open].trim();
        if raw_name.is_empty() || raw_name.contains(|c: char| !c.is_ascii_alphanumeric()) {
            return None;
        }
        let name = raw_name.to_ascii_lowercase();
        let after = &rest[open + 1..];
        let mut depth = 1usize;
        let mut close = None;
        for (idx, b) in after.bytes().enumerate() {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let close = close?;
        let arg_str = &after[..close];
        ops.push(parse_transform_fn(&name, arg_str, css_mode)?);
        rest = after[close + 1..].trim_start();
    }
    (!ops.is_empty()).then_some(ops)
}

fn split_strict_args(s: &str, css_mode: bool) -> Option<Vec<&str>> {
    let s = s.trim();
    if s.is_empty() || s.starts_with(',') || s.ends_with(',') {
        return None;
    }
    let mut out = Vec::new();
    let mut prev_comma = false;
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
        if i >= b.len() { break; }
        if b[i] == b',' {
            if prev_comma || out.is_empty() { return None; }
            prev_comma = true;
            i += 1;
            continue;
        }
        if css_mode && !out.is_empty() && !prev_comma {
            return None;
        }
        prev_comma = false;
        let start = i;
        let mut depth = 0usize;
        while i < b.len() {
            match b[i] {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => break,
                c if c.is_ascii_whitespace() && depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        out.push(&s[start..i]);
    }
    (!prev_comma && !out.is_empty()).then_some(out)
}

fn parse_css_len_pct(tok: &str) -> Option<SvgLen> {
    if let Some(v) = parse_f32(tok) {
        return (v == 0.0).then_some(SvgLen::Px(0.0));
    }
    parse_len(tok)
}

fn parse_css_angle(tok: &str) -> Option<f32> {
    if let Some(v) = parse_f32(tok) {
        return (v == 0.0).then_some(0.0);
    }
    let low = tok.trim().to_ascii_lowercase();
    if low.ends_with("deg") || low.ends_with("rad") || low.ends_with("grad") || low.ends_with("turn") {
        parse_angle_deg(&low)
    } else {
        None
    }
}

fn parse_scale_num(tok: &str, css_mode: bool) -> Option<f32> {
    if css_mode {
        if let Some(p) = tok.strip_suffix('%') {
            return parse_f32(p).map(|v| v * 0.01);
        }
    }
    parse_f32(tok)
}

fn parse_transform_fn(name: &str, arg_str: &str, css_mode: bool) -> Option<SvgTransformOp> {
    let args = split_strict_args(arg_str, css_mode)?;
    let num = |t: &str| parse_f32(t);
    let len = |t: &str| if css_mode { parse_css_len_pct(t) } else { parse_f32(t).map(SvgLen::Px) };
    let ang = |t: &str| if css_mode { parse_css_angle(t) } else { parse_f32(t) };
    Some(match name {
        "matrix" if args.len() == 6 => SvgTransformOp::Matrix([
            num(args[0])?, num(args[1])?, num(args[2])?, num(args[3])?, num(args[4])?, num(args[5])?,
        ]),
        "translate" => match args.as_slice() {
            [x] => SvgTransformOp::Translate(len(x)?, SvgLen::Px(0.0)),
            [x, y] => SvgTransformOp::Translate(len(x)?, len(y)?),
            _ => return None,
        },
        "translatex" if css_mode && args.len() == 1 => SvgTransformOp::Translate(len(args[0])?, SvgLen::Px(0.0)),
        "translatey" if css_mode && args.len() == 1 => SvgTransformOp::Translate(SvgLen::Px(0.0), len(args[0])?),
        "translate3d" if css_mode && args.len() == 3 => match parse_css_len_pct(args[2])? {
            SvgLen::Px(z) if z == 0.0 => SvgTransformOp::Translate(len(args[0])?, len(args[1])?),
            SvgLen::Px(_) => SvgTransformOp::Matrix3d(crate::transform_3d::parse_3d_fn(name, &args)?),
            _ => return None,
        },
        "scale" => match args.as_slice() {
            [x] => {
                let sx = parse_scale_num(x, css_mode)?;
                SvgTransformOp::Scale(sx, sx)
            }
            [x, y] => SvgTransformOp::Scale(parse_scale_num(x, css_mode)?, parse_scale_num(y, css_mode)?),
            _ => return None,
        },
        "scalex" if css_mode && args.len() == 1 => SvgTransformOp::Scale(parse_scale_num(args[0], true)?, 1.0),
        "scaley" if css_mode && args.len() == 1 => SvgTransformOp::Scale(1.0, parse_scale_num(args[0], true)?),
        "rotate" => match args.as_slice() {
            [a] => SvgTransformOp::Rotate(ang(a)?),
            [a, cx, cy] if !css_mode => SvgTransformOp::RotateAround(ang(a)?, num(cx)?, num(cy)?),
            _ => return None,
        },
        "rotatez" if css_mode && args.len() == 1 => SvgTransformOp::Rotate(ang(args[0])?),
        "skewx" if args.len() == 1 => SvgTransformOp::SkewX(ang(args[0])?),
        "skewy" if args.len() == 1 => SvgTransformOp::SkewY(ang(args[0])?),
        "skew" if css_mode => match args.as_slice() {
            [ax] => SvgTransformOp::SkewX(ang(ax)?),
            [ax, ay] => SvgTransformOp::Matrix([
                1.0,
                ang(ay)?.to_radians().tan(),
                ang(ax)?.to_radians().tan(),
                1.0,
                0.0,
                0.0,
            ]),
            _ => return None,
        },
        _ if css_mode => SvgTransformOp::Matrix3d(crate::transform_3d::parse_3d_fn(name, &args)?),
        _ => return None,
    })
}

/// The 4x4 matrix of an operation list with 3D functions, evaluated like `eval_transform_ops`.
pub fn eval_transform_ops_4x4(ops: &[SvgTransformOp], ref_box: [f32; 4], len_ctx: LenContext) -> crate::transform_3d::Mat4 {
    use crate::transform_3d::{from_2d, mul4, IDENTITY4};
    ops.iter().fold(IDENTITY4, |m, op| match op {
        SvgTransformOp::Matrix3d(step) if step.iter().all(|v| v.is_finite()) => mul4(&m, step),
        SvgTransformOp::Matrix3d(_) => m,
        op => mul4(&m, &from_2d(&eval_transform_ops(std::slice::from_ref(op), ref_box, len_ctx))),
    })
}

/// Evaluates an unresolved transform operation list against `ref_box = [x, y, width, height]`.
/// A list with 3D functions gives the 2D map of its plane near the box centre.
pub fn eval_transform_ops(ops: &[SvgTransformOp], ref_box: [f32; 4], len_ctx: LenContext) -> Transform2d {
    if ops.iter().any(|op| matches!(op, SvgTransformOp::Matrix3d(_))) {
        let m = eval_transform_ops_4x4(ops, ref_box, len_ctx);
        return crate::transform_3d::flatten(&m, ref_box[0] + ref_box[2] * 0.5, ref_box[1] + ref_box[3] * 0.5).validate_or_identity();
    }
    let mut m = Transform2d::identity();
    for &op in ops {
        let step = match op {
            SvgTransformOp::Matrix3d(_) => continue,
            SvgTransformOp::Matrix(mat) => Transform2d::from_array(mat),
            SvgTransformOp::Translate(tx, ty) => Transform2d::translate(
                tx.resolve_ctx(LenContext { basis: ref_box[2], ..len_ctx }),
                ty.resolve_ctx(LenContext { basis: ref_box[3], ..len_ctx }),
            ),
            SvgTransformOp::Scale(sx, sy) => Transform2d::scale(sx, sy),
            SvgTransformOp::Rotate(deg) => Transform2d::rotate(deg.to_radians()),
            SvgTransformOp::RotateAround(deg, cx, cy) => Transform2d::rotate_around(deg.to_radians(), cx, cy),
            SvgTransformOp::SkewX(deg) => Transform2d::skew_x(deg.to_radians()),
            SvgTransformOp::SkewY(deg) => Transform2d::skew_y(deg.to_radians()),
        };
        if step.is_finite() {
            m = step.then(&m);
        }
    }
    m.validate_or_identity()
}

/// Parses an SVG `transform` attribute into a finite `Transform2d` (compat entry point).
pub fn parse_transform(s: &str) -> Transform2d {
    if let Some(ops) = parse_transform_ops(s, false) {
        return eval_transform_ops(&ops, [0.0; 4], LenContext::default());
    }
    if let Some(ops) = parse_transform_ops(s, true) {
        return eval_transform_ops(&ops, [0.0; 4], LenContext::default());
    }
    // Lenient fallback for malformed trailing content: parse valid prefix ops.
    let mut result = Transform2d::identity();
    let mut rest = s.trim();
    while let Some(open) = rest.find('(') {
        let Some(close) = rest[open + 1..].find(')') else { break };
        let name = rest[..open].trim().trim_start_matches(',').trim().to_ascii_lowercase();
        let arg_str = &rest[open + 1..open + 1 + close];
        if let Some(op) = parse_transform_fn(&name, arg_str, false) {
            let step = eval_transform_ops(&[op], [0.0; 4], LenContext::default());
            result = step.then(&result);
        }
        rest = rest[open + 1 + close + 1..].trim_start();
    }
    result.validate_or_identity()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_its_pivot_and_composes_with_parent_translation() {
        let rotation = parse_transform("rotate(90 32 32)");
        let (x, y) = rotation.apply(32.0, 32.0);
        assert!((x - 32.0).abs() < 0.0001 && (y - 32.0).abs() < 0.0001);
        let (x, y) = rotation.apply(32.0, 21.0);
        assert!((x - 43.0).abs() < 0.0001 && (y - 32.0).abs() < 0.0001);
        let (x, y) = parse_transform("translate(8 4) rotate(90 32 32)").apply(32.0, 21.0);
        assert!((x - 51.0).abs() < 0.0001 && (y - 36.0).abs() < 0.0001);
    }

    #[test]
    fn invert_and_non_finite_rejection() {
        let t = parse_transform("translate(10, 20) rotate(30) scale(2, 3) skewX(15)");
        let inv = t.invert().expect("invertible");
        let (x, y) = t.apply(7.0, -4.0);
        let (rx, ry) = inv.apply(x, y);
        assert!((rx - 7.0).abs() < 1e-4 && (ry + 4.0).abs() < 1e-4);
        assert!(Transform2d::scale(0.0, 1.0).invert().is_none());
        assert_eq!(parse_transform("translate(NaN, 1e999)"), Transform2d::identity());
    }
}
