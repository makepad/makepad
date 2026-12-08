//! Gradients (CSS Images 3 §3 and 4 §3): linear, radial and conic parsing,
//! colour interpolation and the resolution of one period of stops.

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

#[derive(Clone, Debug, PartialEq)]
pub enum GradientShape {
    /// As in CSS: 0 points up, 90 right, 180 down.
    Linear { angle_deg: f32 },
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
        let (kind, line_len) = match &self.shape {
            GradientShape::Linear { angle_deg } => {
                let a = angle_deg.to_radians();
                (GradientKind::Linear { angle_deg: *angle_deg }, (w * a.sin()).abs() + (h * a.cos()).abs())
            }
            GradientShape::Radial { circle, extent, center } => {
                let c = Point::new(center.x.resolve(w), center.y.resolve(h));
                let radii = radial_radii(*circle, extent, c, w, h);
                (GradientKind::Radial { center: c, radii }, radii.width)
            }
            GradientShape::Conic { from_deg, center } => {
                let c = Point::new(center.x.resolve(w), center.y.resolve(h));
                (GradientKind::Conic { center: c, from_deg: *from_deg }, 1.0)
            }
        };
        let frac = |lp: &LengthPercentage| if line_len > 0.0 { lp.resolve(line_len) / line_len } else { lp.resolve(0.0) };
        let n = self.stops.len();
        let mut pos: Vec<Option<f32>> = self.stops.iter().map(|s| s.pos.as_ref().map(frac)).collect();
        if n == 0 {
            return GradientFill { kind, stops: Vec::new(), repeating: false };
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

/// A `<color-stop-list>`: a stop has 0, 1 or 2 positions; a lone position
/// between stops is a hint. `pos` reads one position.
fn parse_stops(parts: &[&[Token]], cc: ColorCtx, pos: &dyn Fn(&[Token]) -> Option<LengthPercentage>) -> Option<Vec<GradientStopSpec>> {
    let mut stops: Vec<GradientStopSpec> = Vec::new();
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
            [c, rest @ ..] if rest.len() <= 2 => (parse_color_ctx(c, cc)?, rest),
            _ => return None,
        };
        let mut lps = Vec::new();
        for p in positions {
            lps.push(pos(p)?);
        }
        pending_hint = false;
        if lps.is_empty() {
            stops.push(GradientStopSpec { color, pos: None, hint: None });
        }
        for lp in lps {
            stops.push(GradientStopSpec { color, pos: Some(lp), hint: None });
        }
    }
    (stops.len() >= 2 && !pending_hint).then_some(stops)
}

/// `[<angle> | to <side-or-corner>]? , <color-stop-list>`.
fn parse_linear(parts: &[&[Token]]) -> Option<(GradientShape, usize)> {
    let first = split_components(parts.first()?);
    let mut angle_deg = 180.0;
    let mut start = 0;
    if let [a] = first.as_slice() {
        if let Some(deg) = parse_angle(a).filter(|_| !matches!(a, [Token::Number { .. }]) || parts.len() > 1) {
            angle_deg = deg;
            start = 1;
        }
    }
    if start == 0 && first.first().is_some_and(|c| ident_in(c, &["to"])) {
        let (mut x, mut y) = (0.0f32, 0.0f32);
        if !(2..=3).contains(&first.len()) {
            return None;
        }
        for c in &first[1..] {
            match comp_ident(c)?.to_ascii_lowercase().as_str() {
                "left" if x == 0.0 => x = -1.0,
                "right" if x == 0.0 => x = 1.0,
                "top" if y == 0.0 => y = 1.0,
                "bottom" if y == 0.0 => y = -1.0,
                _ => return None,
            }
        }
        angle_deg = x.atan2(y).to_degrees().rem_euclid(360.0);
        start = 1;
    }
    Some((GradientShape::Linear { angle_deg }, start))
}

const CENTER: BackgroundPosition = BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) };

/// The components before an `at` keyword and the `<position>` after it.
fn split_at<'a, 'b>(comps: &'b [&'a [Token]], ctx: &LengthCtx) -> Option<(&'b [&'a [Token]], BackgroundPosition)> {
    match comps.iter().position(|c| ident_in(c, &["at"])) {
        Some(i) => Some((&comps[..i], parse_position(&comps[i + 1..], ctx, false)?)),
        None => Some((comps, CENTER)),
    }
}

/// `[<ending-shape> || <size>]? [at <position>]? ,` before the stops. The
/// first part is the stop list's when it starts with a colour.
fn parse_radial(parts: &[&[Token]], ctx: &LengthCtx, cc: ColorCtx) -> Option<(GradientShape, usize)> {
    let first = split_components(parts.first()?);
    let default = GradientShape::Radial { circle: false, extent: RadialExtent::FarthestCorner, center: CENTER };
    if first.first().is_some_and(|c| parse_color_ctx(c, cc).is_some()) {
        return Some((default, 0));
    }
    let (config, center) = split_at(&first, ctx)?;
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
            let lp = parse_length_percentage(c, ctx)?;
            if matches!(lp, LengthPercentage::Px(v) | LengthPercentage::Percent(v) if v < 0.0) {
                return None;
            }
            lengths.push(lp);
        } else {
            return None;
        }
    }
    if config.is_empty() && !first.iter().any(|c| ident_in(c, &["at"])) {
        return None;
    }
    let (circle, extent) = match (circle, lengths.as_slice()) {
        (c, []) => (c.unwrap_or(false), keyword.unwrap_or(RadialExtent::FarthestCorner)),
        (None | Some(true), [LengthPercentage::Px(r)]) => (true, RadialExtent::Circle(*r)),
        (None | Some(false), [rx, ry]) => (false, RadialExtent::Ellipse(rx.clone(), ry.clone())),
        _ => return None,
    };
    Some((GradientShape::Radial { circle, extent, center }, 1))
}

/// `[from <angle>]? [at <position>]? ,` before the stops.
fn parse_conic(parts: &[&[Token]], ctx: &LengthCtx) -> Option<(GradientShape, usize)> {
    let first = split_components(parts.first()?);
    let starts = |w: &str| first.first().is_some_and(|c| ident_in(c, &[w]));
    if !starts("from") && !starts("at") {
        return Some((GradientShape::Conic { from_deg: 0.0, center: CENTER }, 0));
    }
    let (config, center) = split_at(&first, ctx)?;
    let from_deg = match config {
        [] => 0.0,
        [from, angle] if ident_in(from, &["from"]) => parse_angle(angle)?,
        _ => return None,
    };
    Some((GradientShape::Conic { from_deg, center }, 1))
}

/// A stop position of a conic gradient, as a percentage of a turn.
fn conic_pos(c: &[Token]) -> Option<LengthPercentage> {
    match c {
        [Token::Percentage(p)] => Some(LengthPercentage::Percent(*p)),
        _ => parse_angle(c).map(|deg| LengthPercentage::Percent(deg / 3.6)),
    }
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
    let (shape, start) = match kind {
        "linear-gradient" => parse_linear(&parts)?,
        "radial-gradient" => parse_radial(&parts, ctx, cc)?,
        "conic-gradient" => parse_conic(&parts, ctx)?,
        _ => return None,
    };
    let stops = if kind == "conic-gradient" {
        parse_stops(&parts[start..], cc, &conic_pos)?
    } else {
        parse_stops(&parts[start..], cc, &length_pos)?
    };
    Some(Gradient { shape, repeating, stops })
}
