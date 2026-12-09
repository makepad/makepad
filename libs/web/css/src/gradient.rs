//! Gradients (CSS Images 3 §3 and 4 §3): linear, radial and conic parsing,
//! colour interpolation and the resolution of one period of stops.
#![forbid(unsafe_code)]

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
            let a = angle_deg.to_radians();
            (GradientKind::Linear { angle_deg }, (w * a.sin()).abs() + (h * a.cos()).abs())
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

/// A `<color-stop-list>`: a stop has 0, 1 or 2 positions; a lone position
/// between stops is a hint. `pos` reads one position.
fn parse_stops(parts: &[&[Token]], cc: ColorCtx, pos: &dyn Fn(&[Token]) -> Option<LengthPercentage>) -> Option<Vec<RawStop>> {
    let mut stops: Vec<RawStop> = Vec::new();
    let mut pending_hint = false;
    for part in parts {
        let comps = split_components(part);
        if let [h] = comps.as_slice() {
            if let Some(lp) = pos(h) {
                // A hint sits between two colour stops, never two in a row.
                let last = stops.last_mut()?;
                if pending_hint || last.hint.is_some() {
                    return None;
                }
                last.hint = Some(lp);
                pending_hint = true;
                continue;
            }
        }
        let (color, positions) = match comps.as_slice() {
            [c, rest @ ..] if rest.len() <= 2 => (crate::color_rcs::parse_parsed_color(c, cc)?, rest),
            _ => return None,
        };
        let mut lps = Vec::new();
        for p in positions {
            lps.push(pos(p)?);
        }
        pending_hint = false;
        if lps.is_empty() {
            stops.push(RawStop { color, pos: None, hint: None });
        }
        for lp in lps {
            stops.push(RawStop { color, pos: Some(lp), hint: None });
        }
    }
    (!stops.is_empty() && !pending_hint).then_some(stops)
}

pub(crate) type InterpMethod = (String, Option<String>);

/// Strips an optional CSS Color 4 `<color-interpolation-method>` (`in <space> [<hue-method> hue]`)
/// from a gradient prelude. Returns `None` if an `in` clause is malformed or duplicated; otherwise
/// returns `(remaining_components, optional_interpolation_method)`.
pub(crate) fn strip_interp<'a>(comps: &[&'a [Token]]) -> Option<(Vec<&'a [Token]>, Option<InterpMethod>)> {
    const RECT: &[&str] = &[
        "srgb", "srgb-linear", "display-p3", "display-p3-linear", "a98-rgb", "prophoto-rgb", "rec2020",
        "lab", "oklab", "xyz", "xyz-d50", "xyz-d65",
    ];
    const POLAR: &[&str] = &["hsl", "hwb", "lch", "oklch"];
    const HUE: &[&str] = &["shorter", "longer", "increasing", "decreasing"];
    let Some(pos) = comps.iter().position(|c| ident_in(c, &["in"])) else {
        return Some((comps.to_vec(), None));
    };
    let space = comp_ident(comps.get(pos + 1)?)?.to_ascii_lowercase();
    let mut end = pos + 2;
    let mut hue = None;
    if POLAR.contains(&space.as_str()) {
        if let Some(h) = comps.get(end).and_then(|c| comp_ident(c)).map(str::to_ascii_lowercase).filter(|w| HUE.contains(&w.as_str())) {
            if !comps.get(end + 1).is_some_and(|c| ident_in(c, &["hue"])) {
                return None;
            }
            hue = Some(h);
            end += 2;
        }
    } else if !RECT.contains(&space.as_str()) {
        return None;
    }
    let mut rest = Vec::with_capacity(comps.len() - (end - pos));
    rest.extend_from_slice(&comps[..pos]);
    rest.extend_from_slice(&comps[end..]);
    if rest.iter().any(|c| ident_in(c, &["in"])) {
        return None;
    }
    Some((rest, Some((space, hue))))
}

/// `[<angle> | to <side-or-corner>] || <color-interpolation-method> , <color-stop-list>`.
fn parse_linear(parts: &[&[Token]], ctx: &LengthCtx) -> Option<(GradientShape, usize, Option<InterpMethod>)> {
    let first = split_components(parts.first()?);
    let (rest, interp) = strip_interp(&first)?;
    let had_interp = interp.is_some();
    let mut angle_deg = 180.0;
    let mut start = usize::from(had_interp);
    if let [a] = rest.as_slice() {
        if let Some(deg) = parse_angle_ctx(a, ctx).filter(|_| !matches!(a, [Token::Number { .. }]) || parts.len() > 1) {
            angle_deg = deg;
            start = 1;
        } else if had_interp {
            return None;
        }
    } else if rest.first().is_some_and(|c| ident_in(c, &["to"])) {
        let (mut x, mut y) = (0.0f32, 0.0f32);
        if !(2..=3).contains(&rest.len()) {
            return None;
        }
        for c in &rest[1..] {
            match comp_ident(c)?.to_ascii_lowercase().as_str() {
                "left" if x == 0.0 => x = -1.0,
                "right" if x == 0.0 => x = 1.0,
                "top" if y == 0.0 => y = 1.0,
                "bottom" if y == 0.0 => y = -1.0,
                _ => return None,
            }
        }
        let corner = match (x > 0.0, x < 0.0, y > 0.0, y < 0.0) {
            (true, _, true, _) => Some(LinearCorner::TopRight),
            (true, _, _, true) => Some(LinearCorner::BottomRight),
            (_, true, _, true) => Some(LinearCorner::BottomLeft),
            (_, true, true, _) => Some(LinearCorner::TopLeft),
            _ => None,
        };
        if let Some(corner) = corner {
            return Some((GradientShape::LinearCorner(corner), 1, interp));
        }
        angle_deg = x.atan2(y).to_degrees().rem_euclid(360.0);
        start = 1;
    } else if had_interp && !rest.is_empty() {
        return None;
    }
    Some((GradientShape::Linear { angle_deg }, start, interp))
}

const CENTER: BackgroundPosition = BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) };

/// The components before an `at` keyword and the `<position>` after it.
fn split_at<'a, 'b>(comps: &'b [&'a [Token]], ctx: &LengthCtx) -> Option<(&'b [&'a [Token]], BackgroundPosition)> {
    match comps.iter().position(|c| ident_in(c, &["at"])) {
        Some(i) => Some((&comps[..i], parse_position(&comps[i + 1..], ctx, false)?)),
        None => Some((comps, CENTER)),
    }
}

/// `[<ending-shape> || <size>]? [at <position>]? || <color-interpolation-method> ,` before the stops.
fn parse_radial(parts: &[&[Token]], ctx: &LengthCtx, cc: ColorCtx) -> Option<(GradientShape, usize, Option<InterpMethod>)> {
    let first = split_components(parts.first()?);
    let default = GradientShape::Radial { circle: false, extent: RadialExtent::FarthestCorner, center: CENTER };
    let (rest, interp) = strip_interp(&first)?;
    let had_interp = interp.is_some();
    if !had_interp && rest.first().is_some_and(|c| parse_color_ctx(c, cc).is_some()) {
        return Some((default, 0, None));
    }
    if had_interp && rest.is_empty() {
        return Some((default, 1, interp));
    }
    let (config, center) = split_at(&rest, ctx)?;
    let (mut circle, mut keyword, mut lengths) = (None, None, Vec::new());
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
        } else if let Some(e) = extent.filter(|_| keyword.is_none() && lengths.is_empty()) {
            keyword = Some(e);
        } else if keyword.is_none() {
            if matches!(c, [Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0) {
                return None;
            }
            let lp = parse_length_percentage(c, ctx)?;
            let lp = match lp {
                LengthPercentage::Px(v) => LengthPercentage::Px(v.max(0.0)),
                LengthPercentage::Percent(v) => LengthPercentage::Percent(v.max(0.0)),
                LengthPercentage::Calc(n) => LengthPercentage::Calc(std::sync::Arc::new(CalcNode::Max(vec![
                    (*n).clone(),
                    CalcNode::Value { px: 0.0, percent: 0.0 },
                ]))),
            };
            lengths.push(lp);
        } else {
            return None;
        }
    }
    if config.is_empty() && !rest.iter().any(|c| ident_in(c, &["at"])) {
        return None;
    }
    let (circle, extent) = match (circle, lengths.as_slice()) {
        (c, []) => (c.unwrap_or(false), keyword.unwrap_or(RadialExtent::FarthestCorner)),
        (None | Some(true), [LengthPercentage::Px(r)]) => (true, RadialExtent::Circle(*r)),
        (None | Some(false), [rx, ry]) => (false, RadialExtent::Ellipse(rx.clone(), ry.clone())),
        _ => return None,
    };
    Some((GradientShape::Radial { circle, extent, center }, 1, interp))
}

/// `[from <angle>]? [at <position>]? || <color-interpolation-method> ,` before the stops.
fn parse_conic(parts: &[&[Token]], ctx: &LengthCtx) -> Option<(GradientShape, usize, Option<InterpMethod>)> {
    let first = split_components(parts.first()?);
    let (rest, interp) = strip_interp(&first)?;
    let had_interp = interp.is_some();
    let starts = |w: &str| rest.first().is_some_and(|c| ident_in(c, &[w]));
    if !had_interp && !starts("from") && !starts("at") {
        return Some((GradientShape::Conic { from_deg: 0.0, center: CENTER }, 0, None));
    }
    if had_interp && rest.is_empty() {
        return Some((GradientShape::Conic { from_deg: 0.0, center: CENTER }, 1, interp));
    }
    let (config, center) = split_at(&rest, ctx)?;
    let from_deg = match config {
        [] => 0.0,
        [from, angle] if ident_in(from, &["from"]) => parse_angle_ctx(angle, ctx)?,
        _ => return None,
    };
    Some((GradientShape::Conic { from_deg, center }, 1, interp))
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
fn sample_interp_stops(stops: Vec<RawStop>, space: &str, hue: Option<&str>) -> Vec<GradientStopSpec> {
    if stops.len() < 2 || space == "srgb" {
        return stops.into_iter().map(|s| GradientStopSpec { color: s.color.rgba(), pos: s.pos, hint: s.hint }).collect();
    }
    let base_steps: usize = if matches!(space, "hsl" | "hwb" | "lch" | "oklch") { 128 } else { 32 };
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
        out.push(GradientStopSpec { color: a.color.rgba(), pos: a.pos.clone(), hint: None });
        if let (Some(pa), Some(pb)) = (&a.pos, &b.pos) {
            if a.hint.is_none() {
                let steps = if crate::color_rcs::polar_arc_gt_180(a.color, b.color, space, hue) { 256 } else { base_steps };
                for step in 1..steps {
                    let t = step as f64 / steps as f64;
                    if let Some(c) = crate::color_rcs::mix_parsed_in_space(a.color, b.color, space, hue, t) {
                        out.push(GradientStopSpec { color: c.rgba(), pos: Some(lerp_lp(pa, pb, t as f32)), hint: None });
                    }
                }
            }
        }
    }
    let last = filled.pop().unwrap();
    out.push(GradientStopSpec { color: last.color.rgba(), pos: last.pos, hint: last.hint });
    out
}

/// A stop position of a conic gradient, as a percentage of a turn.
fn conic_pos(c: &[Token], ctx: &LengthCtx) -> Option<LengthPercentage> {
    crate::calc::parse_angle_percentage(c, ctx)
}

/// A gradient function by name (`linear-gradient`, `repeating-conic-gradient`, ...).
pub(crate) fn parse_gradient(name: &str, args: &[Token], ctx: &LengthCtx, cc: ColorCtx) -> Option<Gradient> {
    let lower = name.to_ascii_lowercase();
    let (repeating, kind) = match lower.strip_prefix("repeating-") {
        Some(rest) => (true, rest),
        None => (false, lower.as_str()),
    };
    let parts = split_commas(args);
    let length_pos = |c: &[Token]| parse_length_percentage(c, ctx);
    let conic_p = |c: &[Token]| conic_pos(c, ctx);
    let (shape, start, interp) = match kind {
        "linear-gradient" => parse_linear(&parts, ctx)?,
        "radial-gradient" => parse_radial(&parts, ctx, cc)?,
        "conic-gradient" => parse_conic(&parts, ctx)?,
        _ => return None,
    };
    let stops = if kind == "conic-gradient" {
        parse_stops(&parts[start..], cc, &conic_p)?
    } else {
        parse_stops(&parts[start..], cc, &length_pos)?
    };
    // CSS Images 4 §3.1: when no `<color-interpolation-method>` is specified and any stop
    // is a non-legacy color (e.g. `oklab()`, `color()`, relative color, `color-mix()`),
    // interpolation defaults to `oklab`.
    let default_oklab = interp.is_none() && stops.iter().any(|s| !s.color.is_legacy);
    let stops = match interp {
        Some((ref space, ref hue)) => sample_interp_stops(stops, space, hue.as_deref()),
        None if default_oklab => sample_interp_stops(stops, "oklab", None),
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
    fn linear_gradient_corner_direction_preserves_non_square_geometry() {
        let engine = StyleEngine::new();
        let gradient = |css: &str| {
            let s = engine.compute_style(El("div"), None, &parse_inline_style(css), Default::default());
            let BackgroundImage::Gradient(g) = s.box_style.background_images[0].clone() else { panic!("{css} is a gradient") };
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
