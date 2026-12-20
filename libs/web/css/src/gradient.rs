//! Gradients (CSS Images 3 §3 and 4 §3): linear, radial and conic parsing,
//! colour interpolation and the resolution of one period of stops.
#![forbid(unsafe_code)]

use crate::color_mix::InterpMethod;
use crate::bg_parse::{parse_position, BackgroundPosition};
use crate::shorthand::{ident_in, kw};
use crate::tokenizer::Token;
use crate::values::*;
use makepad_web_types::{Color, GradientFill, GradientKind, GradientStop, Point, Size};

/// One colour stop as written; positions resolve against the gradient line.
#[derive(Clone, Debug, PartialEq)]
pub struct GradientStopSpec {
    pub color: Color,
    /// Explicit position (px or %), or `None` to auto-distribute. A conic
    /// stop's angle is stored as a percentage of a turn.
    pub pos: Option<LengthPercentage>,
    /// Optional colour interpolation hint between this stop and the next.
    pub hint: Option<LengthPercentage>,
}

/// The size of a radial gradient's ending shape.
#[derive(Clone, Debug, PartialEq)]
pub enum RadialExtent {
    ClosestSide,
    FarthestSide,
    ClosestCorner,
    FarthestCorner,
    Circle(f32),
    Ellipse(LengthPercentage, LengthPercentage),
}

/// The corner a `linear-gradient(to <corner>, ...)` points at. Its angle depends
/// on the box: the 50% line runs through the two other corners (Images 3 §3.1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinearCorner {
    TopRight,
    BottomRight,
    BottomLeft,
    TopLeft,
}

impl LinearCorner {
    /// The gradient angle in a `w` by `h` box, in degrees clockwise from up.
    pub fn angle_deg(self, w: f32, h: f32) -> f32 {
        let theta = if w > 0.0 && h > 0.0 { h.atan2(w).to_degrees() } else { 45.0 };
        match self {
            LinearCorner::TopRight => theta,
            LinearCorner::BottomRight => 180.0 - theta,
            LinearCorner::BottomLeft => 180.0 + theta,
            LinearCorner::TopLeft => 360.0 - theta,
        }
    }

    /// The direction as `getComputedStyle` writes it, horizontal keyword first.
    pub fn css(self) -> &'static str {
        match self {
            LinearCorner::TopRight => "to right top",
            LinearCorner::BottomRight => "to right bottom",
            LinearCorner::BottomLeft => "to left bottom",
            LinearCorner::TopLeft => "to left top",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum GradientShape {
    /// As in CSS: 0 points up, 90 right, 180 down.
    Linear { angle_deg: f32 },
    /// `to <corner>`: the angle follows the box's aspect ratio.
    LinearCorner(LinearCorner),
    Radial { circle: bool, extent: RadialExtent, center: BackgroundPosition },
    Conic { from_deg: f32, center: BackgroundPosition },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Gradient {
    pub shape: GradientShape,
    pub repeating: bool,
    pub stops: Vec<GradientStopSpec>,
}

fn mix(a: Color, b: Color, t: f32) -> Color {
    // Premultiplied interpolation (Images 3 §3.5.4), so a stop with zero
    // alpha does not tint its neighbour.
    let (aa, ba) = (a.a as f32 / 255.0, b.a as f32 / 255.0);
    let alpha = aa + (ba - aa) * t;
    let ch = |x: u8, y: u8| {
        if alpha <= 0.0 {
            return 0;
        }
        let v = (x as f32 * aa + (y as f32 * ba - x as f32 * aa) * t) / alpha;
        v.round().clamp(0.0, 255.0) as u8
    };
    Color::rgba(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b), (alpha * 255.0).round().clamp(0.0, 255.0) as u8)
}

fn color_at(stops: &[GradientStop], t: f32) -> Color {
    let Some(first) = stops.first() else { return Color::TRANSPARENT };
    if t <= first.offset {
        return first.color;
    }
    for w in stops.windows(2) {
        if t <= w[1].offset {
            let span = w[1].offset - w[0].offset;
            let k = if span > 0.0 { (t - w[0].offset) / span } else { 1.0 };
            return mix(w[0].color, w[1].color, k);
        }
    }
    stops[stops.len() - 1].color
}

/// The radii of a radial gradient's ending shape around `c` in a `w` by `h`
/// tile (Images 3 §3.2.1): side keywords use the side distances, a circle to
/// a corner the distance to it, an ellipse to a corner the matching side
/// radii times sqrt(2).
fn radial_radii(circle: bool, extent: &RadialExtent, c: Point, w: f32, h: f32) -> Size {
    use std::f32::consts::SQRT_2;
    let (left, right, top, bottom) = (c.x.abs(), (w - c.x).abs(), c.y.abs(), (h - c.y).abs());
    let (near, far) = (Size::new(left.min(right), top.min(bottom)), Size::new(left.max(right), top.max(bottom)));
    let both = |r: f32| Size::new(r, r);
    match (extent, circle) {
        (RadialExtent::ClosestSide, true) => both(near.width.min(near.height)),
        (RadialExtent::ClosestSide, false) => near,
        (RadialExtent::FarthestSide, true) => both(far.width.max(far.height)),
        (RadialExtent::FarthestSide, false) => far,
        (RadialExtent::ClosestCorner, true) => both(near.width.hypot(near.height)),
        (RadialExtent::ClosestCorner, false) => Size::new(near.width * SQRT_2, near.height * SQRT_2),
        (RadialExtent::FarthestCorner, true) => both(far.width.hypot(far.height)),
        (RadialExtent::FarthestCorner, false) => Size::new(far.width * SQRT_2, far.height * SQRT_2),
        (RadialExtent::Circle(r), _) => both(r.max(0.0)),
        (RadialExtent::Ellipse(rx, ry), _) => Size::new(rx.resolve(w).max(0.0), ry.resolve(h).max(0.0)),
    }
}

impl Gradient {
    /// The geometry and the stops of ONE period for a tile of the given
    /// size: positions fixed up (Images 3 §3.5.3) into units of `t` and
    /// hints expanded into sampled stops. A repeating gradient keeps its one
    /// period; the rasterizer wraps `t` over it, so its cost does not grow
    /// with the number of periods a box shows.
    pub fn resolve(&self, tile: Size) -> GradientFill {
        let (w, h) = (tile.width, tile.height);
        let linear = |angle_deg: f32| {
            // Cardinal directions must not move a hard stop off a line boundary.
            let len = match angle_deg.rem_euclid(180.) {
                0. => h,
                90. => w,
                _ => {
                    let a = angle_deg.to_radians();
                    (w * a.sin()).abs() + (h * a.cos()).abs()
                }
            };
            (GradientKind::Linear { angle_deg }, len)
        };
        let (kind, line_len) = match &self.shape {
            GradientShape::Linear { angle_deg } => linear(*angle_deg),
            GradientShape::LinearCorner(corner) => linear(corner.angle_deg(w, h)),
            GradientShape::Radial { circle, extent, center } => {
                let c = Point::new(center.x.resolve(w), center.y.resolve(h));
                let radii = radial_radii(*circle, extent, c, w, h);
                (GradientKind::Radial { center: c, radii }, radii.width)
            }
            GradientShape::Conic { from_deg, center } => {
                let c = Point::new(center.x.resolve(w), center.y.resolve(h));
                (GradientKind::Conic { center: c, from_deg: *from_deg }, 360.0)
            }
        };
        let frac = |lp: &LengthPercentage| if line_len > 0.0 { lp.resolve(line_len) / line_len } else { lp.resolve(0.0) };
        let n = self.stops.len();
        let mut pos: Vec<Option<f32>> = self.stops.iter().map(|s| s.pos.as_ref().map(frac)).collect();
        if n == 0 {
            return GradientFill { kind, stops: Vec::new(), repeating: false };
        }
        if n == 1 {
            let c = self.stops[0].color;
            let stops = vec![GradientStop { offset: 0.0, color: c }, GradientStop { offset: 1.0, color: c }];
            return GradientFill { kind, stops, repeating: false };
        }
        if pos[0].is_none() {
            pos[0] = Some(0.0);
        }
        if pos[n - 1].is_none() {
            pos[n - 1] = Some(1.0);
        }
        let mut max = f32::NEG_INFINITY;
        for p in pos.iter_mut().flatten() {
            max = max.max(*p);
            *p = max;
        }
        let mut i = 1;
        while i < n {
            if pos[i].is_none() {
                let j = (i..n).find(|&j| pos[j].is_some()).unwrap_or(n - 1);
                let (from, to) = (pos[i - 1].unwrap_or(0.0), pos[j].unwrap_or(1.0));
                for (k, slot) in pos.iter_mut().enumerate().take(j).skip(i) {
                    *slot = Some(from + (to - from) * (k - i + 1) as f32 / (j - i + 1) as f32);
                }
                i = j;
            }
            i += 1;
        }
        let mut out: Vec<GradientStop> = Vec::with_capacity(n);
        for (k, s) in self.stops.iter().enumerate() {
            let p = pos[k].unwrap_or(0.0);
            out.push(GradientStop { offset: p, color: s.color });
            let (Some(h), Some(next)) = (s.hint.as_ref(), self.stops.get(k + 1)) else { continue };
            let next_p = pos[k + 1].unwrap_or(p);
            let span = next_p - p;
            if span <= 0.0 {
                continue;
            }
            let hh = ((frac(h) - p) / span).clamp(0.0, 1.0);
            // A hint on either stop is a hard step to the other colour.
            if hh <= 0.0 || hh >= 1.0 {
                let (at, color) = if hh <= 0.0 { (p, next.color) } else { (next_p, s.color) };
                out.push(GradientStop { offset: at, color });
                continue;
            }
            // The hint is where the colours are half mixed: the mix ratio
            // follows `t^(ln 0.5 / ln hh)` (Images 4 §3.5.4).
            for step in 1..8 {
                let t = step as f32 / 8.0;
                let w = t.powf(0.5f32.ln() / hh.ln());
                out.push(GradientStop { offset: p + span * t, color: mix(s.color, next.color, w) });
            }
        }
        let (first, last) = (out[0].offset, out[out.len() - 1].offset);
        if self.repeating && last - first <= 0.0 {
            // A zero-length period paints the gradient's average colour (Images 3 §3.6).
            let c = color_at(&out, (first + last) * 0.5);
            let stops = vec![GradientStop { offset: 0.0, color: c }, GradientStop { offset: 1.0, color: c }];
            return GradientFill { kind, stops, repeating: false };
        }
        GradientFill { kind, stops: out, repeating: self.repeating }
    }
}

struct RawStop {
    color: crate::color_rcs::ParsedColor,
    pos: Option<LengthPercentage>,
    hint: Option<LengthPercentage>,
}

/// A stop can have two positions. A lone position is a hint between stops.
pub(crate) enum Stop<C, P> {
    Color(C, Option<P>, Option<P>),
    Hint(P),
}

pub(crate) fn visit_stops<C, P>(
    parts: &[&[Token]],
    mut color: impl FnMut(&[Token]) -> Option<C>,
    pos: impl Fn(&[Token]) -> Option<P>,
    mut visit: impl FnMut(Stop<C, P>),
) -> Option<()> {
    let mut after_color = false;
    for part in parts {
        let mut comps = components(part);
        let first = comps.next()?;
        let second = comps.next();
        if second.is_none() {
            if let Some(hint) = pos(first) {
                if !after_color { return None; }
                visit(Stop::Hint(hint));
                after_color = false;
                continue;
            }
        }
        let third = comps.next();
        if comps.next().is_some() { return None; }
        let color = color(first)?;
        let position = |tok: Option<&[Token]>| match tok {
            Some(tok) => Some(Some(pos(tok)?)),
            None => Some(None),
        };
        visit(Stop::Color(color, position(second)?, position(third)?));
        after_color = true;
    }
    after_color.then_some(())
}

/// Strips an optional color interpolation method from a gradient prelude.
/// Reject a malformed or duplicate "in" clause.
pub(crate) fn strip_interp(first: &[Token]) -> Option<(Vec<&[Token]>, Option<InterpMethod>)> {
    let mut comps = split_components(first);
    let Some(pos) = comps.iter().position(|c| ident_in(c, &["in"])) else {
        return Some((comps, None));
    };
    let (method, len) = InterpMethod::parse(&comps[pos + 1..])?;
    comps.drain(pos..=pos + len);
    if comps.iter().any(|c| ident_in(c, &["in"])) {
        return None;
    }
    Some((comps, Some(method)))
}

/// Angles keep their authored unit for specified values. Only a corner needs
/// the gradient box to resolve its direction.
pub(crate) enum LinearDirection<'a> {
    Angle(&'a [Token], f32),
    Side(&'static str, f32),
    Corner(LinearCorner),
}

pub(crate) fn linear_direction<'a>(
    rest: &[&'a [Token]],
    interp: Option<InterpMethod>,
    parts: usize,
    ctx: &LengthCtx,
) -> Option<(LinearDirection<'a>, usize)> {
    use LinearDirection::*;
    if let [a] = rest {
        if let Some(deg) = parse_angle_ctx(a, ctx).filter(|_| !matches!(a, [Token::Number { .. }]) || parts > 1) {
            return Some((Angle(a, deg), 1));
        }
    } else if rest.first().is_some_and(|c| ident_in(c, &["to"])) {
        let (mut right, mut bottom) = (None, None);
        for c in &rest[1..] {
            if let Some(x) = kw(c, &[("left", false), ("right", true)]) {
                if right.replace(x).is_some() { return None; }
            } else {
                let y = kw(c, &[("top", false), ("bottom", true)])?;
                if bottom.replace(y).is_some() { return None; }
            }
        }
        let side = match (right, bottom) {
            (Some(false), None) => Side("to left", 270.0),
            (Some(true), None) => Side("to right", 90.0),
            (None, Some(false)) => Side("to top", 0.0),
            (None, Some(true)) => Side("", 180.0),
            (Some(false), Some(false)) => Corner(LinearCorner::TopLeft),
            (Some(true), Some(false)) => Corner(LinearCorner::TopRight),
            (Some(false), Some(true)) => Corner(LinearCorner::BottomLeft),
            (Some(true), Some(true)) => Corner(LinearCorner::BottomRight),
            (None, None) => return None,
        };
        return Some((side, 1));
    }
    if interp.is_some() && !rest.is_empty() { return None; }
    Some((Side("", 180.0), usize::from(interp.is_some())))
}

const CENTER: BackgroundPosition = BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) };

type Components<'a> = &'a [&'a [Token]];

/// Radial and conic gradients have an optional center after the size or angle.
/// A missing prelude leaves the entire first comma item for the color stops.
pub(crate) fn centered_prelude<'a>(
    rest: Components<'a>,
    conic: bool,
    interp: Option<InterpMethod>,
    cc: ColorCtx,
) -> Option<(Components<'a>, Option<Components<'a>>, usize)> {
    if interp.is_none() {
        let starts_color = if conic {
            !rest.first().is_some_and(|c| ident_in(c, &["from", "at"]))
        } else {
            rest.first().is_some_and(|c| crate::color_rcs::parse_parsed_color(c, cc).is_some())
        };
        if starts_color { return Some((&[], None, 0)); }
        if rest.is_empty() { return None; }
    }
    match rest.iter().position(|c| ident_in(c, &["at"])) {
        Some(i) => Some((&rest[..i], Some(&rest[i + 1..]), 1)),
        None => Some((rest, None, 1)),
    }
}

pub(crate) fn conic_angle<'a>(config: &[&'a [Token]], ctx: &LengthCtx) -> Option<Option<(&'a [Token], f32)>> {
    match config {
        [] => Some(None),
        [from, angle] if ident_in(from, &["from"]) => Some(Some((angle, parse_angle_ctx(angle, ctx)?))),
        _ => None,
    }
}

/// Radius values remain in the caller's representation. A single computed
/// radius must be a length, while the serializer can retain a math expression.
pub(crate) enum RadialSize<T> {
    Extent { circle: bool, keyword: RadialExtent },
    Circle(T),
    Ellipse(T, T),
}

pub(crate) fn radial_size<T>(
    config: &[&[Token]],
    ctx: &LengthCtx,
    length: impl Fn(&[Token], LengthPercentage) -> Option<T>,
) -> Option<RadialSize<T>> {
    let (mut circle, mut keyword) = (None, None);
    let (mut x, mut y) = (None, None);
    for c in config {
        let extent = match comp_ident(c).map(str::to_ascii_lowercase).as_deref() {
            Some("closest-side") => Some(RadialExtent::ClosestSide),
            Some("farthest-side") => Some(RadialExtent::FarthestSide),
            Some("closest-corner") => Some(RadialExtent::ClosestCorner),
            Some("farthest-corner") => Some(RadialExtent::FarthestCorner),
            _ => None,
        };
        if let Some(is_circle) = kw(c, &[("circle", true), ("ellipse", false)]).filter(|_| circle.is_none()) {
            circle = Some(is_circle);
        } else if let Some(e) = extent.filter(|_| keyword.is_none() && x.is_none()) {
            keyword = Some(e);
        } else if keyword.is_none() && y.is_none() {
            if crate::values::negative_literal(c) {
                return None;
            }
            let radius = length(c, parse_length_percentage(c, ctx)?)?;
            if x.is_none() {
                x = Some(radius);
            } else {
                y = Some(radius);
            }
        } else {
            return None;
        }
    }
    Some(match (circle, x, y) {
        (shape, None, None) => RadialSize::Extent {
            circle: shape.unwrap_or(false),
            keyword: keyword.unwrap_or(RadialExtent::FarthestCorner),
        },
        (None | Some(true), Some(r), None) => RadialSize::Circle(r),
        (None | Some(false), Some(x), Some(y)) => RadialSize::Ellipse(x, y),
        _ => return None,
    })
}

fn lerp_lp(a: &LengthPercentage, b: &LengthPercentage, t: f32) -> LengthPercentage {
    match (a, b) {
        (LengthPercentage::Px(x), LengthPercentage::Px(y)) => LengthPercentage::Px(x + (y - x) * t),
        (LengthPercentage::Percent(x), LengthPercentage::Percent(y)) => LengthPercentage::Percent(x + (y - x) * t),
        _ => {
            let to_node = |lp: &LengthPercentage| match lp {
                LengthPercentage::Px(px) => CalcNode::Value { px: *px, percent: 0.0 },
                LengthPercentage::Percent(percent) => CalcNode::Value { px: 0.0, percent: *percent },
                LengthPercentage::Calc(n) => (**n).clone(),
            };
            LengthPercentage::Calc(std::sync::Arc::new(CalcNode::Sum(vec![
                CalcNode::Scale(Box::new(to_node(a)), 1.0 - t),
                CalcNode::Scale(Box::new(to_node(b)), t),
            ])))
        }
    }
}

/// Samples intermediate stops in a non-sRGB interpolation space so the
/// premultiplied-sRGB rasterizer renders polar hue paths and perceptual spaces accurately.
fn sample_interp_stops(stops: Vec<RawStop>, method: InterpMethod) -> Vec<GradientStopSpec> {
    // A missing (`none`) component takes the neighbouring stop's value, on each side
    // separately (CSS Color 4 §12.2), so such a stop can differ left and right of itself.
    let missing = |c: &crate::color_rcs::ParsedColor| {
        c.value.alpha.is_nan() || c.value.channels.iter().any(|v| v.is_nan()) || c.serial_missing.contains(&true)
    };
    if stops.len() < 2 || (method.is_srgb() && !stops.iter().any(|s| missing(&s.color))) {
        return stops.into_iter().map(|s| GradientStopSpec { color: s.color.rgba(), pos: s.pos, hint: s.hint }).collect();
    }
    let base_steps: usize = if method.is_polar() { 128 } else { 32 };
    let mut filled = stops;
    let n = filled.len();
    if filled[0].pos.is_none() {
        filled[0].pos = Some(LengthPercentage::Percent(0.0));
    }
    if filled[n - 1].pos.is_none() {
        filled[n - 1].pos = Some(LengthPercentage::Percent(100.0));
    }
    let mut i = 1;
    while i < n {
        if filled[i].pos.is_none() {
            let j = (i..n).find(|&k| filled[k].pos.is_some()).unwrap_or(n - 1);
            let a = filled[i - 1].pos.clone().unwrap();
            let b = filled[j].pos.clone().unwrap();
            for k in i..j {
                let t = (k - i + 1) as f32 / (j - i + 1) as f32;
                filled[k].pos = Some(lerp_lp(&a, &b, t));
            }
            i = j;
        }
        i += 1;
    }
    let mut out = Vec::with_capacity(n * base_steps);
    for k in 0..n - 1 {
        let a = &filled[k];
        let b = &filled[k + 1];
        let (missing_a, missing_b) = (missing(&a.color), missing(&b.color));
        let sample = !method.is_srgb() && a.hint.is_none();
        if !sample && !missing_a && !missing_b {
            out.push(GradientStopSpec { color: a.color.rgba(), pos: a.pos.clone(), hint: a.hint.clone() });
            continue;
        }
        let pair = method.pair(a.color, b.color);
        let start = if missing_a { pair.sample(0.0) } else { a.color };
        out.push(GradientStopSpec { color: start.rgba(), pos: a.pos.clone(), hint: a.hint.clone() });
        if let (true, Some(pa), Some(pb)) = (sample, &a.pos, &b.pos) {
            let steps = if pair.long_arc() { 256 } else { base_steps };
            for step in 1..steps {
                let t = step as f64 / steps as f64;
                let pos = Some(lerp_lp(pa, pb, t as f32));
                out.push(GradientStopSpec { color: pair.sample(t).rgba(), pos, hint: None });
            }
        }
        if missing_b {
            out.push(GradientStopSpec { color: pair.sample(1.0).rgba(), pos: b.pos.clone(), hint: None });
        }
    }
    let last = filled.pop().unwrap();
    if !missing(&last.color) {
        out.push(GradientStopSpec { color: last.color.rgba(), pos: last.pos, hint: last.hint });
    }
    out
}

/// A gradient function by name (`linear-gradient`, `repeating-conic-gradient`, ...).
pub(crate) fn parse_gradient(name: &str, args: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<Gradient> {
    let lower = name.to_ascii_lowercase();
    let (repeating, kind) = match lower.strip_prefix("repeating-") {
        Some(rest) => (true, rest),
        None => (false, lower.as_str()),
    };
    let parts = split_commas(args);
    let (rest, interp) = strip_interp(parts.first()?)?;
    let conic = kind == "conic-gradient";
    let (shape, start) = match kind {
        "linear-gradient" => {
            let (direction, start) = linear_direction(&rest, interp, parts.len(), ctx)?;
            let shape = match direction {
                LinearDirection::Angle(_, angle_deg) | LinearDirection::Side(_, angle_deg) => {
                    GradientShape::Linear { angle_deg }
                }
                LinearDirection::Corner(corner) => GradientShape::LinearCorner(corner),
            };
            (shape, start)
        }
        "radial-gradient" | "conic-gradient" => {
            let (config, position, start) = centered_prelude(&rest, conic, interp, cc)?;
            let center = match position {
                Some(pos) => parse_position(pos, ctx, false)?,
                None => CENTER,
            };
            let shape = if conic {
                let from_deg = conic_angle(config, ctx)?.map_or(0.0, |(_, degrees)| degrees);
                GradientShape::Conic { from_deg, center }
            } else {
                let size = radial_size(config, ctx, |_, lp| Some(crate::cascade::non_negative(lp)))?;
                let (circle, extent) = match size {
                    RadialSize::Extent { circle, keyword } => (circle, keyword),
                    RadialSize::Circle(LengthPercentage::Px(r)) => (true, RadialExtent::Circle(r)),
                    RadialSize::Circle(_) => return None,
                    RadialSize::Ellipse(x, y) => (false, RadialExtent::Ellipse(x, y)),
                };
                GradientShape::Radial { circle, extent, center }
            };
            (shape, start)
        }
        _ => return None,
    };
    let mut stops = Vec::new();
    let position = |c: &[Token]| {
        if conic { crate::calc::parse_angle_percentage(c, ctx) } else { parse_length_percentage(c, ctx) }
    };
    let color = |c: &[Token]| crate::color_rcs::parse_parsed_color(c, cc);
    visit_stops(&parts[start..], color, position, |stop| match stop {
        Stop::Color(color, pos, second) => {
            stops.push(RawStop { color, pos, hint: None });
            if second.is_some() {
                stops.push(RawStop { color, pos: second, hint: None });
            }
        }
        Stop::Hint(hint) => stops.last_mut().expect("hint follows a color stop").hint = Some(hint),
    })?;
    // CSS Images 4 §3.1: when no `<color-interpolation-method>` is specified and any stop
    // is a non-legacy color (e.g. `oklab()`, `color()`, relative color, `color-mix()`),
    // interpolation defaults to `oklab`.
    let default_oklab = interp.is_none() && stops.iter().any(|s| !s.color.is_legacy);
    let stops = match interp {
        Some(method) => sample_interp_stops(stops, method),
        None if default_oklab => sample_interp_stops(stops, InterpMethod::OKLAB),
        None => stops.into_iter().map(|s| GradientStopSpec { color: s.color.rgba(), pos: s.pos, hint: s.hint }).collect(),
    };
    Some(Gradient { shape, repeating, stops })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ua::tests::{read, El};
    use crate::{parse_inline_style, BackgroundImage, StyleEngine};

    #[test]
    fn gradient_stop_lists_agree_for_rendering_and_serialization() {
        let css = crate::gradient_serialize::ImageCss::specified();
        use crate::tokenizer::tokenize;
        let cc = ColorCtx { current: Color::BLACK, dark_mode: false };
        let args = tokenize("to top right, red 10% 20%, 55%, blue");
        let g = parse_gradient("linear-gradient", &args, &LengthCtx::default(), cc).unwrap();
        assert_eq!(g.shape, GradientShape::LinearCorner(LinearCorner::TopRight));
        assert_eq!(g.stops.len(), 3);
        assert_eq!(g.stops[0].pos, Some(LengthPercentage::Percent(10.0)));
        assert_eq!(g.stops[1].hint, Some(LengthPercentage::Percent(55.0)));
        assert_eq!(css.function("linear-gradient", &args, 0).unwrap(),
            "linear-gradient(to right top, red 10% 20%, 55%, blue)");
        for (name, args) in [
            ("linear-gradient", "10%, red"),
            ("linear-gradient", "red, 20%, 30%, blue"),
            ("conic-gradient", "red, 30deg"),
            ("radial-gradient", "circle 10px 20px, red, blue"),
            ("radial-gradient", "ellipse -1px 5%, red, blue"),
        ] {
            let tokens = tokenize(args);
            assert!(parse_gradient(name, &tokens, &LengthCtx::default(), cc).is_none());
            assert!(css.function(name, &tokens, 0).is_none());
        }
    }

    #[test]
    fn gradient_and_color_mix_share_interpolation_and_hue_paths() {
        let parse = |method: &str| {
            let args = crate::tokenizer::tokenize(&format!("in {method}, red, blue"));
            let cc = ColorCtx { current: Color::BLACK, dark_mode: false };
            parse_gradient("linear-gradient", &args, &LengthCtx::default(), cc)
        };
        for (method, samples) in [
            ("hsl longer hue", 129), ("oklch longer hue", 257), ("xyz", 33), ("display-p3", 33),
        ] {
            let gradient = parse(method).unwrap();
            let css = format!("color-mix(in {method}, 50% red, blue)");
            assert_eq!(gradient.stops.len(), samples, "{method}");
            assert_eq!(gradient.stops[samples / 2].color, crate::color::parse_color_str(&css).unwrap(), "{method}");
        }
        assert!(parse("srgb longer hue").is_none());
        assert!(parse("hsl decreasing").is_none());
    }

    #[test]
    fn linear_gradient_corner_direction_preserves_non_square_geometry() {
        let engine = StyleEngine::new();
        let gradient = |css: &str| {
            let s = engine.compute_style(El("div"), None, &parse_inline_style(css), Default::default());
            let BackgroundImage::Gradient(g) = s.box_style.paint.background_images[0].clone() else { panic!("{css} is a gradient") };
            (g, read(&s, "background-image"))
        };
        let (g, css) = gradient("background-image: linear-gradient(to top right, red, blue)");
        assert_eq!(g.shape, GradientShape::LinearCorner(LinearCorner::TopRight), "a corner keeps its keyword");
        assert_eq!(css, "linear-gradient(to right top, rgb(255, 0, 0), rgb(0, 0, 255))", "computed value names the corner");
        let angle = |g: &Gradient, w, h| match g.resolve(Size::new(w, h)).kind {
            GradientKind::Linear { angle_deg } => angle_deg,
            other => panic!("linear kind, got {other:?}"),
        };
        assert!((angle(&g, 100.0, 100.0) - 45.0).abs() < 1e-3, "a square box points at 45deg");
        // In a 200x100 box the gradient line is perpendicular to the diagonal from the
        // top-left to the bottom-right corner, so the 50% line runs through both.
        let wide = angle(&g, 200.0, 100.0).to_radians();
        assert!((wide.sin() * 200.0 - wide.cos() * 100.0).abs() < 1e-3, "50% line joins the other corners");
        assert!((angle(&g, 0.0, 100.0) - 45.0).abs() < 1e-3, "an empty box falls back to 45deg");
        let theta = 100f32.atan2(200.0).to_degrees();
        for (corner, expect) in [
            ("to bottom right", 180.0 - theta),
            ("to left bottom", 180.0 + theta),
            ("to top left", 360.0 - theta),
        ] {
            let (g, _) = gradient(&format!("background-image: linear-gradient({corner}, red, blue)"));
            assert!((angle(&g, 200.0, 100.0) - expect).abs() < 1e-3, "{corner} in a wide box");
        }
        let (side, css) = gradient("background-image: linear-gradient(to right, red, blue)");
        assert_eq!(side.shape, GradientShape::Linear { angle_deg: 90.0 }, "a side stays a fixed angle");
        assert_eq!(css, "linear-gradient(90deg, rgb(255, 0, 0), rgb(0, 0, 255))");
    }
}
