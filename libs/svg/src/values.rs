#![forbid(unsafe_code)]
//! SVG 2 value types & byte-safe parsers: lengths, units, viewBox, preserveAspectRatio,
//! spread methods, paint specs, CSS basic-shape clip-paths, `#svgView(...)`, and durations.

use crate::color::{parse_color, parse_css_color, CssColor};
use crate::document::{SvgPaint, ViewBox};
use crate::transform::{parse_transform_origin, Transform2d, TransformBox};

/// Byte-safe ASCII case-insensitive prefix strip. Guaranteed never to slice inside a UTF-8 char.
pub fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix_ascii: &[u8]) -> Option<&'a str> {
    let b = s.as_bytes();
    if b.len() >= prefix_ascii.len() && b[..prefix_ascii.len()].eq_ignore_ascii_case(prefix_ascii) {
        Some(&s[prefix_ascii.len()..])
    } else {
        None
    }
}

/// Resolution context for font-relative and percentage lengths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LenContext {
    pub basis: f32,
    pub font_size: f32,
    pub root_font_size: f32,
}

impl Default for LenContext {
    fn default() -> Self {
        Self { basis: 0.0, font_size: 16.0, root_font_size: 16.0 }
    }
}

impl LenContext {
    pub fn with_basis(basis: f32) -> Self {
        Self { basis, ..Self::default() }
    }
}

/// SVG/CSS length value supporting absolute, percentage, font-relative, and linear `calc()`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SvgLen {
    Px(f32),
    Pct(f32),
    Em(f32),
    Ex(f32),
    Rem(f32),
    Calc { px: f32, pct: f32, em: f32, ex: f32, rem: f32 },
}

impl Default for SvgLen {
    fn default() -> Self {
        Self::Px(0.0)
    }
}

impl SvgLen {
    pub fn resolve(self, basis: f32) -> f32 {
        self.resolve_ctx(LenContext { basis, ..LenContext::default() })
    }

    pub fn resolve_ctx(self, ctx: LenContext) -> f32 {
        let v = match self {
            SvgLen::Px(v) => v,
            SvgLen::Pct(p) => p * 0.01 * ctx.basis,
            SvgLen::Em(e) => e * ctx.font_size,
            SvgLen::Ex(x) => x * ctx.font_size * 0.5,
            SvgLen::Rem(r) => r * ctx.root_font_size,
            SvgLen::Calc { px, pct, em, ex, rem } => {
                px + pct * 0.01 * ctx.basis + em * ctx.font_size + ex * ctx.font_size * 0.5 + rem * ctx.root_font_size
            }
        };
        if v.is_finite() { v } else { 0.0 }
    }

    pub fn as_abs_px(self) -> Option<f32> {
        match self {
            SvgLen::Px(v) if v.is_finite() => Some(v),
            _ => None,
        }
    }

    fn scale(self, k: f32) -> Self {
        match self {
            SvgLen::Px(v) => SvgLen::Px(v * k),
            SvgLen::Pct(p) => SvgLen::Pct(p * k),
            SvgLen::Em(e) => SvgLen::Em(e * k),
            SvgLen::Ex(x) => SvgLen::Ex(x * k),
            SvgLen::Rem(r) => SvgLen::Rem(r * k),
            SvgLen::Calc { px, pct, em, ex, rem } => SvgLen::Calc {
                px: px * k, pct: pct * k, em: em * k, ex: ex * k, rem: rem * k,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlignAxis {
    Min,
    Mid,
    Max,
}

impl AlignAxis {
    pub fn factor(self) -> f32 {
        match self {
            AlignAxis::Min => 0.0,
            AlignAxis::Mid => 0.5,
            AlignAxis::Max => 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreserveAspectRatio {
    None,
    Align { x: AlignAxis, y: AlignAxis, slice: bool },
}

impl Default for PreserveAspectRatio {
    fn default() -> Self {
        Self::Align { x: AlignAxis::Mid, y: AlignAxis::Mid, slice: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SvgUnits {
    #[default]
    ObjectBoundingBox,
    UserSpaceOnUse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SpreadMethod {
    #[default]
    Pad,
    Reflect,
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PaintFallback {
    None,
    CurrentColor,
    Color(f32, f32, f32, f32),
}

/// Full SVG 2 paint server specification including `url(#id) fallback`.
#[derive(Clone, Debug, PartialEq)]
pub enum PaintSpec {
    None,
    Color(f32, f32, f32, f32),
    CurrentColor,
    Url { id: String, fallback: Option<PaintFallback> },
}

impl PaintSpec {
    pub fn to_legacy(&self) -> (SvgPaint, Option<(f32, f32, f32, f32)>) {
        match self {
            PaintSpec::None => (SvgPaint::None, None),
            PaintSpec::Color(r, g, b, a) => (SvgPaint::Color(*r, *g, *b, *a), None),
            PaintSpec::CurrentColor => (SvgPaint::CurrentColor, None),
            PaintSpec::Url { id, fallback } => {
                let fb = match fallback {
                    Some(PaintFallback::Color(r, g, b, a)) => Some((*r, *g, *b, *a)),
                    _ => None,
                };
                (SvgPaint::GradientRef(id.clone()), fb)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShapeRadius {
    ClosestSide,
    FarthestSide,
    Len(SvgLen),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SvgClipSpec {
    Url(String),
    Shape { shape: SvgBasicShape, box_kind: TransformBox },
}

#[derive(Clone, Debug, PartialEq)]
pub enum SvgBasicShape {
    Inset { edges: [SvgLen; 4], radii: [SvgLen; 4] },
    Circle { r: ShapeRadius, cx: SvgLen, cy: SvgLen },
    Ellipse { rx: ShapeRadius, ry: ShapeRadius, cx: SvgLen, cy: SvgLen },
    Polygon { even_odd: bool, points: Vec<(SvgLen, SvgLen)> },
    /// `path([<fill-rule>,]? <string>)`: SVG path data in the reference box's coordinates.
    Path { even_odd: bool, d: String },
}

/// Parsed `#svgView(...)` URI fragment parameters (SVG 2 §15.3.2).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SvgViewSpec {
    pub viewbox: Option<ViewBox>,
    pub preserve_aspect_ratio: Option<PreserveAspectRatio>,
    pub transform: Option<String>,
}

/// Parses a finite `f32` (rejects `NaN`, `inf`, `-inf`).
pub fn parse_f32(s: &str) -> Option<f32> {
    s.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

pub fn parse_alpha(s: &str) -> Option<f32> {
    let s = s.trim();
    if let Some(p) = s.strip_suffix('%') {
        parse_f32(p).map(|v| (v * 0.01).clamp(0.0, 1.0))
    } else {
        parse_f32(s).map(|v| v.clamp(0.0, 1.0))
    }
}

pub fn parse_units(s: Option<&str>, default: SvgUnits) -> SvgUnits {
    match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("userspaceonuse") => SvgUnits::UserSpaceOnUse,
        Some("objectboundingbox") => SvgUnits::ObjectBoundingBox,
        _ => default,
    }
}

pub fn parse_spread_method(s: &str) -> SpreadMethod {
    match s.trim().to_ascii_lowercase().as_str() {
        "reflect" => SpreadMethod::Reflect,
        "repeat" => SpreadMethod::Repeat,
        _ => SpreadMethod::Pad,
    }
}

pub fn parse_len(s: &str) -> Option<SvgLen> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = strip_ascii_prefix_ci(s, b"calc(") {
        if let Some(inner) = rest.strip_suffix(')') {
            return parse_calc_len(inner, 0);
        }
        return None;
    }
    parse_simple_len(s)
}

fn parse_simple_len(s: &str) -> Option<SvgLen> {
    let s = s.trim();
    if let Some(p) = s.strip_suffix('%') {
        return parse_f32(p).map(SvgLen::Pct);
    }
    let lower = s.to_ascii_lowercase();
    if let Some(n) = lower.strip_suffix("rem") {
        return parse_f32(n).map(SvgLen::Rem);
    }
    if let Some(n) = lower.strip_suffix("em") {
        return parse_f32(n).map(SvgLen::Em);
    }
    if let Some(n) = lower.strip_suffix("ex") {
        return parse_f32(n).map(SvgLen::Ex);
    }
    for &(unit, scale) in &[
        ("px", 1.0f32),
        ("pt", 96.0 / 72.0),
        ("pc", 16.0),
        ("in", 96.0),
        ("cm", 96.0 / 2.54),
        ("mm", 96.0 / 25.4),
        ("q", 96.0 / 101.6),
    ] {
        if let Some(num) = lower.strip_suffix(unit) {
            return parse_f32(num).map(|v| SvgLen::Px(v * scale));
        }
    }
    parse_f32(s).map(SvgLen::Px)
}

fn parse_calc_len(expr: &str, depth: usize) -> Option<SvgLen> {
    if depth > 8 {
        return None;
    }
    let toks = split_ws_parens(expr);
    if toks.is_empty() {
        return None;
    }
    let (mut px, mut pct, mut em, mut ex, mut rem) = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let mut sign = 1.0f32;
    let mut expect_val = true;
    let mut i = 0;
    while i < toks.len() {
        let tok = toks[i];
        if expect_val {
            let mut val = if let Some(inner) = tok.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
                parse_calc_len(inner, depth + 1)?
            } else if let Some(inner) = strip_ascii_prefix_ci(tok, b"calc(").and_then(|t| t.strip_suffix(')')) {
                parse_calc_len(inner, depth + 1)?
            } else {
                parse_simple_len(tok)?
            };
            while i + 2 < toks.len() && (toks[i + 1] == "*" || toks[i + 1] == "/") {
                let rhs = parse_f32(toks[i + 2])?;
                if toks[i + 1] == "*" {
                    val = val.scale(rhs);
                } else {
                    if rhs.abs() <= 1e-12 {
                        return None;
                    }
                    val = val.scale(1.0 / rhs);
                }
                i += 2;
            }
            match val {
                SvgLen::Px(v) => px += sign * v,
                SvgLen::Pct(p) => pct += sign * p,
                SvgLen::Em(e) => em += sign * e,
                SvgLen::Ex(x) => ex += sign * x,
                SvgLen::Rem(r) => rem += sign * r,
                SvgLen::Calc { px: a, pct: b, em: c, ex: d, rem: e } => {
                    px += sign * a; pct += sign * b; em += sign * c; ex += sign * d; rem += sign * e;
                }
            }
            expect_val = false;
        } else {
            sign = match tok {
                "+" => 1.0,
                "-" => -1.0,
                _ => return None,
            };
            expect_val = true;
        }
        i += 1;
    }
    if expect_val || !(px.is_finite() && pct.is_finite() && em.is_finite() && ex.is_finite() && rem.is_finite()) {
        return None;
    }
    Some(SvgLen::Calc { px, pct, em, ex, rem })
}

pub fn split_ws_parens(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let start = i;
        let mut depth = 0usize;
        while i < b.len() {
            match b[i] {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                c if c.is_ascii_whitespace() && depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        out.push(&s[start..i]);
    }
    out
}

pub fn parse_angle_deg(s: &str) -> Option<f32> {
    let lower = s.trim().to_ascii_lowercase();
    if let Some(v) = lower.strip_suffix("deg") {
        return parse_f32(v);
    }
    if let Some(v) = lower.strip_suffix("grad") {
        return parse_f32(v).map(|g| g * 0.9);
    }
    if let Some(v) = lower.strip_suffix("rad") {
        return parse_f32(v).map(f32::to_degrees);
    }
    if let Some(v) = lower.strip_suffix("turn") {
        return parse_f32(v).map(|t| t * 360.0);
    }
    parse_f32(&lower)
}

/// Byte-safe `url(#id)` parser returning `(id, trailing_fallback_text)`.
pub fn parse_url_with_rest(s: &str) -> Option<(String, &str)> {
    let s = s.trim();
    let rest = strip_ascii_prefix_ci(s, b"url(")?;
    let close = rest.find(')')?;
    let inner = rest[..close].trim().trim_matches(|c| c == '"' || c == '\'').trim();
    let id = inner.strip_prefix('#')?;
    if id.is_empty() {
        return None;
    }
    Some((id.to_owned(), rest[close + 1..].trim()))
}

pub fn parse_url_ref(s: &str) -> Option<String> {
    parse_url_with_rest(s).map(|(id, _)| id)
}

pub fn parse_paint_spec(s: &str) -> Option<PaintSpec> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("inherit") {
        return None;
    }
    if s.eq_ignore_ascii_case("none") {
        return Some(PaintSpec::None);
    }
    if s.eq_ignore_ascii_case("currentcolor") {
        return Some(PaintSpec::CurrentColor);
    }
    if let Some((id, rest)) = parse_url_with_rest(s) {
        let fallback = if rest.is_empty() {
            None
        } else if rest.eq_ignore_ascii_case("none") {
            Some(PaintFallback::None)
        } else if rest.eq_ignore_ascii_case("currentcolor") {
            Some(PaintFallback::CurrentColor)
        } else {
            parse_color(rest).map(|(r, g, b, a)| PaintFallback::Color(r, g, b, a))
        };
        return Some(PaintSpec::Url { id, fallback });
    }
    match parse_css_color(s)? {
        CssColor::Rgba(r, g, b, a) => Some(PaintSpec::Color(r, g, b, a)),
        CssColor::CurrentColor => Some(PaintSpec::CurrentColor),
        CssColor::Inherit => None,
    }
}

pub fn parse_viewbox(s: &str) -> Option<ViewBox> {
    let mut vals = [0.0f32; 4];
    let mut n = 0;
    for tok in s.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        if tok.is_empty() {
            continue;
        }
        if n == 4 {
            return None;
        }
        vals[n] = parse_f32(tok)?;
        n += 1;
    }
    if n == 4 {
        Some(ViewBox { x: vals[0], y: vals[1], width: vals[2], height: vals[3] })
    } else {
        None
    }
}

/// Byte-safe `preserveAspectRatio` parser (never panics on multibyte UTF-8).
pub fn parse_preserve_aspect_ratio(s: &str) -> PreserveAspectRatio {
    let mut toks = s.split_ascii_whitespace();
    let mut first = toks.next().unwrap_or("");
    if first.eq_ignore_ascii_case("defer") {
        first = toks.next().unwrap_or("");
    }
    if first.eq_ignore_ascii_case("none") {
        return PreserveAspectRatio::None;
    }
    let slice = toks.next().is_some_and(|t| t.eq_ignore_ascii_case("slice"));
    if !first.is_ascii() || first.len() != 8 {
        return PreserveAspectRatio::default();
    }
    let x = match &first[..4] {
        "xMin" => AlignAxis::Min,
        "xMid" => AlignAxis::Mid,
        "xMax" => AlignAxis::Max,
        _ => return PreserveAspectRatio::default(),
    };
    let y = match &first[4..] {
        "YMin" => AlignAxis::Min,
        "YMid" => AlignAxis::Mid,
        "YMax" => AlignAxis::Max,
        _ => return PreserveAspectRatio::default(),
    };
    PreserveAspectRatio::Align { x, y, slice }
}

/// Computes the exact viewBox-to-viewport transform matrix honoring `PreserveAspectRatio`.
pub fn viewbox_matrix(
    vb: &ViewBox,
    target_w: f32,
    target_h: f32,
    par: PreserveAspectRatio,
) -> Transform2d {
    if !(vb.width > 0.0 && vb.height > 0.0 && target_w.is_finite() && target_h.is_finite()) {
        return Transform2d::identity();
    }
    let sx = target_w / vb.width;
    let sy = target_h / vb.height;
    let (ux, uy, tx, ty) = match par {
        PreserveAspectRatio::None => (sx, sy, -vb.x * sx, -vb.y * sy),
        PreserveAspectRatio::Align { x, y, slice } => {
            let s = if slice { sx.max(sy) } else { sx.min(sy) };
            let tx = (target_w - vb.width * s) * x.factor() - vb.x * s;
            let ty = (target_h - vb.height * s) * y.factor() - vb.y * s;
            (s, s, tx, ty)
        }
    };
    Transform2d { a: ux, c: 0.0, e: tx, b: 0.0, d: uy, f: ty }.validate_or_identity()
}

/// Compatibility helper: returns `(scale_x, scale_y, translate_x, translate_y)` for `xMidYMid meet`.
pub fn viewbox_transform(vb: &ViewBox, target_w: f32, target_h: f32) -> (f32, f32, f32, f32) {
    let m = viewbox_matrix(vb, target_w, target_h, PreserveAspectRatio::default());
    (m.a, m.d, m.e, m.f)
}

/// Parses an SVG `points` attribute using strict SVG number scanning (handles `1-2`, `.5.5`).
pub fn parse_points(s: &str) -> Vec<(f32, f32)> {
    let b = s.as_bytes();
    let mut i = 0usize;
    let mut nums = Vec::new();
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b',') {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let start = i;
        if b[i] == b'+' || b[i] == b'-' {
            i += 1;
        }
        let mut digits = false;
        while i < b.len() && b[i].is_ascii_digit() {
            digits = true;
            i += 1;
        }
        if i < b.len() && b[i] == b'.' {
            i += 1;
            while i < b.len() && b[i].is_ascii_digit() {
                digits = true;
                i += 1;
            }
        }
        if !digits {
            break;
        }
        if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
            let exp_mark = i;
            i += 1;
            if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                i += 1;
            }
            let mut exp_digits = false;
            while i < b.len() && b[i].is_ascii_digit() {
                exp_digits = true;
                i += 1;
            }
            if !exp_digits {
                i = exp_mark;
            }
        }
        match std::str::from_utf8(&b[start..i]).ok().and_then(parse_f32) {
            Some(v) => nums.push(v),
            None => break,
        }
    }
    nums.chunks_exact(2).map(|c| (c[0], c[1])).collect()
}

pub fn parse_clip_path_spec(s: &str) -> Option<SvgClipSpec> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("none") {
        return None;
    }
    if let Some(id) = parse_url_ref(s) {
        return Some(SvgClipSpec::Url(id));
    }
    let lower = s.to_ascii_lowercase();
    let box_kind = if lower.contains("stroke-box") {
        TransformBox::StrokeBox
    } else if lower.contains("view-box") {
        TransformBox::ViewBox
    } else {
        TransformBox::FillBox
    };
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    if close <= open {
        return None;
    }
    let fn_name = s[..open].trim().split_ascii_whitespace().last()?.to_ascii_lowercase();
    let inner = s[open + 1..close].trim();
    let shape = match fn_name.as_str() {
        "circle" => parse_circle_shape(inner)?,
        "ellipse" => parse_ellipse_shape(inner)?,
        "inset" => parse_inset_shape(inner)?,
        "polygon" => parse_polygon_shape(inner)?,
        "path" => parse_path_shape(inner)?,
        _ => return None,
    };
    Some(SvgClipSpec::Shape { shape, box_kind })
}

fn parse_shape_radius(s: &str) -> Option<ShapeRadius> {
    match s.to_ascii_lowercase().as_str() {
        "closest-side" => Some(ShapeRadius::ClosestSide),
        "farthest-side" => Some(ShapeRadius::FarthestSide),
        _ => parse_len(s).map(ShapeRadius::Len),
    }
}

fn split_at_ci(inner: &str) -> (&str, Option<&str>) {
    let lower = inner.to_ascii_lowercase();
    if let Some(pos) = lower.find(" at ") {
        if inner.is_char_boundary(pos) && inner.is_char_boundary(pos + 4) {
            return (inner[..pos].trim(), Some(inner[pos + 4..].trim()));
        }
    }
    (inner.trim(), None)
}

fn parse_circle_shape(inner: &str) -> Option<SvgBasicShape> {
    let (rad_part, at_part) = split_at_ci(inner);
    let r = if rad_part.is_empty() { ShapeRadius::ClosestSide } else { parse_shape_radius(rad_part)? };
    let (cx, cy) = at_part.and_then(parse_transform_origin).unwrap_or((SvgLen::Pct(50.0), SvgLen::Pct(50.0)));
    Some(SvgBasicShape::Circle { r, cx, cy })
}

fn parse_ellipse_shape(inner: &str) -> Option<SvgBasicShape> {
    let (rad_part, at_part) = split_at_ci(inner);
    let toks = split_ws_parens(rad_part);
    let (rx, ry) = match toks.as_slice() {
        [] => (ShapeRadius::ClosestSide, ShapeRadius::ClosestSide),
        [a, b] => (parse_shape_radius(a)?, parse_shape_radius(b)?),
        _ => return None,
    };
    let (cx, cy) = at_part.and_then(parse_transform_origin).unwrap_or((SvgLen::Pct(50.0), SvgLen::Pct(50.0)));
    Some(SvgBasicShape::Ellipse { rx, ry, cx, cy })
}

fn parse_inset_shape(inner: &str) -> Option<SvgBasicShape> {
    let lower = inner.to_ascii_lowercase();
    let (edge_part, round_part) = match lower.find(" round ") {
        Some(pos) if inner.is_char_boundary(pos) && inner.is_char_boundary(pos + 7) => {
            (inner[..pos].trim(), Some(inner[pos + 7..].trim()))
        }
        _ => (inner.trim(), None),
    };
    let quad = |s: &str| -> Option<[SvgLen; 4]> {
        let v: Vec<SvgLen> = split_ws_parens(s).into_iter().filter_map(parse_len).collect();
        match v.as_slice() {
            [a] => Some([*a, *a, *a, *a]),
            [a, b] => Some([*a, *b, *a, *b]),
            [a, b, c] => Some([*a, *b, *c, *b]),
            [a, b, c, d] => Some([*a, *b, *c, *d]),
            _ => None,
        }
    };
    let edges = quad(edge_part)?;
    let radii = round_part.and_then(quad).unwrap_or([SvgLen::Px(0.0); 4]);
    Some(SvgBasicShape::Inset { edges, radii })
}

fn parse_polygon_shape(inner: &str) -> Option<SvgBasicShape> {
    let mut parts: Vec<&str> = inner.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    let mut even_odd = false;
    if let Some(first) = parts.first() {
        let low = first.to_ascii_lowercase();
        if low == "evenodd" {
            even_odd = true;
            parts.remove(0);
        } else if low == "nonzero" {
            parts.remove(0);
        }
    }
    let mut points = Vec::with_capacity(parts.len());
    for p in parts {
        let t = split_ws_parens(p);
        if t.len() != 2 {
            return None;
        }
        points.push((parse_len(t[0])?, parse_len(t[1])?));
    }
    (!points.is_empty()).then_some(SvgBasicShape::Polygon { even_odd, points })
}

/// The arguments of `path()`: an optional fill rule, then the path data as a string.
fn parse_path_shape(inner: &str) -> Option<SvgBasicShape> {
    let (even_odd, data) = match inner.split_once(',') {
        Some((rule, d)) if rule.trim().eq_ignore_ascii_case("evenodd") => (true, d),
        Some((rule, d)) if rule.trim().eq_ignore_ascii_case("nonzero") => (false, d),
        _ => (false, inner),
    };
    let data = data.trim();
    let quoted = data.len() >= 2 && (data.starts_with('"') && data.ends_with('"') || data.starts_with('\'') && data.ends_with('\''));
    quoted.then(|| SvgBasicShape::Path { even_odd, d: data[1..data.len() - 1].to_owned() })
}

/// Parses an `#svgView(...)` URI fragment specification.
pub fn parse_svg_view_fragment(fragment: &str) -> Option<SvgViewSpec> {
    let frag = fragment.trim().strip_prefix('#').unwrap_or(fragment.trim());
    let inner = strip_ascii_prefix_ci(frag, b"svgview(")?.strip_suffix(')')?;
    let mut spec = SvgViewSpec::default();
    let mut any = false;
    for part in inner.split(';') {
        let p = part.trim();
        if let Some(v) = strip_ascii_prefix_ci(p, b"viewbox(").and_then(|s| s.strip_suffix(')')) {
            if let Some(vb) = parse_viewbox(v) {
                spec.viewbox = Some(vb);
                any = true;
            }
        } else if let Some(v) = strip_ascii_prefix_ci(p, b"preserveaspectratio(").and_then(|s| s.strip_suffix(')')) {
            spec.preserve_aspect_ratio = Some(parse_preserve_aspect_ratio(v));
            any = true;
        } else if let Some(v) = strip_ascii_prefix_ci(p, b"transform(").and_then(|s| s.strip_suffix(')')) {
            spec.transform = Some(v.trim().to_owned());
            any = true;
        }
    }
    any.then_some(spec)
}

pub fn parse_duration(s: &str) -> Option<f32> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("indefinite") {
        return Some(f32::INFINITY);
    }
    if let Some(ms) = s.strip_suffix("ms") {
        return parse_f32(ms).map(|v| v / 1000.0);
    }
    if let Some(min) = s.strip_suffix("min") {
        return parse_f32(min).map(|v| v * 60.0);
    }
    if let Some(sec) = s.strip_suffix('s') {
        return parse_f32(sec);
    }
    if let Some(h) = s.strip_suffix('h') {
        return parse_f32(h).map(|v| v * 3600.0);
    }
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        return match parts.len() {
            2 => Some(parse_f32(parts[0])? * 60.0 + parse_f32(parts[1])?),
            3 => Some(parse_f32(parts[0])? * 3600.0 + parse_f32(parts[1])? * 60.0 + parse_f32(parts[2])?),
            _ => None,
        };
    }
    parse_f32(s)
}
