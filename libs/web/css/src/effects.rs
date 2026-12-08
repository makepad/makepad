//! `clip-path` basic shapes (CSS Shapes 1 §3, CSS Masking 1 §5.1) and the
//! `filter` / `backdrop-filter` function lists (Filter Effects 1 §5):
//! their computed-value types and parsers. The reference box of a shape is
//! always the border box.

use crate::bg_parse::{parse_position, BackgroundPosition};
use crate::shorthand::{ident_in, single, Builder};
use crate::style::{Edges, PropId};
use crate::tokenizer::Token;
use crate::values::{
    comp_function, comp_ident, parse_angle, parse_color, parse_length, parse_length_percentage, parse_number,
    split_commas, split_components, LengthCtx, LengthPercentage,
};
use makepad_web_types::Color;

/// `<shape-radius>` of `circle()` and `ellipse()`.
#[derive(Clone, Debug, PartialEq)]
pub enum ShapeRadius {
    ClosestSide,
    FarthestSide,
    /// A percentage of a circle's radius is of `sqrt(w² + h²) / sqrt(2)`;
    /// of an ellipse's radius, of the reference box's size on that axis.
    Length(LengthPercentage),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum ClipPath {
    #[default]
    None,
    /// `edges` are inward offsets from the reference box; `radii` are
    /// top-left, top-right, bottom-right, bottom-left.
    Inset { edges: Edges<LengthPercentage>, radii: [LengthPercentage; 4] },
    Circle { r: ShapeRadius, at: BackgroundPosition },
    Ellipse { rx: ShapeRadius, ry: ShapeRadius, at: BackgroundPosition },
    Polygon { even_odd: bool, points: Vec<(LengthPercentage, LengthPercentage)> },
}

/// CSS 2 `clip`: `auto | rect(<top>, <right>, <bottom>, <left>)`, each edge a length or
/// `auto`, separated by commas or by spaces (CSS 2.1 §11.1.2). `Some(None)` is `auto`.
pub(crate) fn parse_clip(v: &[Token], ctx: &LengthCtx) -> Option<Option<[Option<f32>; 4]>> {
    if ident_in(v, &["auto"]) {
        return Some(None);
    }
    let (name, args) = comp_function(single(v)?)?;
    if !name.eq_ignore_ascii_case("rect") {
        return None;
    }
    let commas = split_commas(args);
    let edges: Vec<&[Token]> = match commas.len() {
        1 => split_components(args),
        _ => commas.into_iter().map(crate::shorthand::trim).collect(),
    };
    let [top, right, bottom, left] = edges.as_slice() else { return None };
    let edge = |c: &[Token]| if ident_in(c, &["auto"]) { Some(None) } else { parse_length(single(c)?, ctx).map(Some) };
    Some(Some([edge(top)?, edge(right)?, edge(bottom)?, edge(left)?]))
}

/// One `<filter-function>`. Amounts are numbers (`50%` is `0.5`);
/// `grayscale`, `invert`, `opacity` and `sepia` are clamped to `0..=1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Filter {
    /// Standard deviation in pixels.
    Blur(f32),
    Brightness(f32),
    Contrast(f32),
    Grayscale(f32),
    Invert(f32),
    Opacity(f32),
    Saturate(f32),
    Sepia(f32),
    /// Degrees.
    HueRotate(f32),
    DropShadow { x: f32, y: f32, blur: f32, color: Color },
}

fn negative(lp: &LengthPercentage) -> bool {
    matches!(lp, LengthPercentage::Px(v) | LengthPercentage::Percent(v) if *v < 0.0)
}

fn shape_radius(c: &[Token], ctx: &LengthCtx) -> Option<ShapeRadius> {
    if ident_in(c, &["closest-side"]) {
        return Some(ShapeRadius::ClosestSide);
    }
    if ident_in(c, &["farthest-side"]) {
        return Some(ShapeRadius::FarthestSide);
    }
    let lp = parse_length_percentage(c, ctx)?;
    (!negative(&lp)).then_some(ShapeRadius::Length(lp))
}

/// One to four values in the `margin` order: all; vertical, horizontal;
/// top, horizontal, bottom; top, right, bottom, left.
fn four<T: Clone>(v: &[T]) -> Option<[T; 4]> {
    Some(match v {
        [a] => [a.clone(), a.clone(), a.clone(), a.clone()],
        [a, b] => [a.clone(), b.clone(), a.clone(), b.clone()],
        [a, b, c] => [a.clone(), b.clone(), c.clone(), b.clone()],
        [a, b, c, d] => [a.clone(), b.clone(), c.clone(), d.clone()],
        _ => return None,
    })
}

/// The radii before and the `<position>` after an `at` keyword.
fn radii_at<'a>(
    comps: &'a [&'a [Token]],
    ctx: &LengthCtx,
) -> Option<(Vec<ShapeRadius>, BackgroundPosition)> {
    let at = comps.iter().position(|c| ident_in(c, &["at"]));
    let (radii, pos) = match at {
        Some(i) => (&comps[..i], Some(&comps[i + 1..])),
        None => (comps, None),
    };
    let radii = radii.iter().map(|c| shape_radius(c, ctx)).collect::<Option<Vec<_>>>()?;
    let center = BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) };
    let pos = match pos {
        Some(p) => parse_position(p, ctx, false)?,
        None => center,
    };
    Some((radii, pos))
}

fn inset(comps: &[&[Token]], ctx: &LengthCtx) -> Option<ClipPath> {
    let round = comps.iter().position(|c| ident_in(c, &["round"]));
    let (offsets, radii) = match round {
        Some(i) => (&comps[..i], &comps[i + 1..]),
        None => (comps, &comps[..0]),
    };
    let lps = |list: &[&[Token]]| list.iter().map(|c| parse_length_percentage(c, ctx)).collect::<Option<Vec<_>>>();
    let [top, right, bottom, left] = four(&lps(offsets)?)?;
    let radii = if round.is_some() {
        // Corner order: top-left, top-right, bottom-right, bottom-left.
        // Elliptical corners (`a / b`) are not representable and are rejected.
        let r = lps(radii)?;
        if r.iter().any(negative) {
            return None;
        }
        four(&r)?
    } else {
        Default::default()
    };
    Some(ClipPath::Inset { edges: Edges { top, right, bottom, left }, radii })
}

fn polygon(args: &[Token], ctx: &LengthCtx) -> Option<ClipPath> {
    let mut parts = split_commas(args);
    let rule = split_components(parts[0]);
    let mut even_odd = false;
    if let [word] = rule.as_slice() {
        if ident_in(word, &["nonzero", "evenodd"]) {
            even_odd = ident_in(word, &["evenodd"]);
            parts.remove(0);
        }
    }
    let mut points = Vec::with_capacity(parts.len());
    for p in parts {
        let [x, y] = split_components(p)[..] else { return None };
        points.push((parse_length_percentage(x, ctx)?, parse_length_percentage(y, ctx)?));
    }
    (!points.is_empty()).then_some(ClipPath::Polygon { even_odd, points })
}

/// `none | <basic-shape> || border-box`. `url()`, `path()` and the other
/// reference boxes are not implemented and are invalid.
pub(crate) fn parse_clip_path(v: &[Token], ctx: &LengthCtx) -> Option<ClipPath> {
    if ident_in(v, &["none"]) {
        return Some(ClipPath::None);
    }
    let comps = split_components(v);
    let shape = match comps.as_slice() {
        [s] => *s,
        [s, b] if ident_in(b, &["border-box"]) => *s,
        [b, s] if ident_in(b, &["border-box"]) => *s,
        _ => return None,
    };
    let (name, args) = comp_function(shape)?;
    let inner = split_components(args);
    match name.to_ascii_lowercase().as_str() {
        "inset" => inset(&inner, ctx),
        "circle" => {
            let (radii, at) = radii_at(&inner, ctx)?;
            let r = match radii.as_slice() {
                [] => ShapeRadius::ClosestSide,
                [r] => r.clone(),
                _ => return None,
            };
            Some(ClipPath::Circle { r, at })
        }
        "ellipse" => {
            let (radii, at) = radii_at(&inner, ctx)?;
            let (rx, ry) = match radii.as_slice() {
                [] => (ShapeRadius::ClosestSide, ShapeRadius::ClosestSide),
                [rx, ry] => (rx.clone(), ry.clone()),
                _ => return None,
            };
            Some(ClipPath::Ellipse { rx, ry, at })
        }
        "polygon" => polygon(args, ctx),
        _ => None,
    }
}

/// `<number> | <percentage>`, defaulting to 1 when omitted; negative is invalid.
fn amount(args: &[&[Token]], ctx: &LengthCtx) -> Option<f32> {
    let v = match args {
        [] => 1.0,
        [[Token::Percentage(p)]] => p / 100.0,
        [c] => parse_number(c, ctx)?,
        _ => return None,
    };
    (v >= 0.0).then_some(v)
}

fn drop_shadow(args: &[&[Token]], ctx: &LengthCtx, current: Color) -> Option<Filter> {
    // `<color>? && <length>{2,3}`: the colour leads or trails the lengths.
    let (color, lengths) = match args {
        [first, rest @ ..] if parse_length(first, ctx).is_none() => (Some(parse_color(first, current)?), rest),
        [rest @ .., last] if parse_length(last, ctx).is_none() => (Some(parse_color(last, current)?), rest),
        all => (None, all),
    };
    let l = lengths.iter().map(|c| parse_length(c, ctx)).collect::<Option<Vec<_>>>()?;
    let (x, y, blur) = match l.as_slice() {
        [x, y] => (*x, *y, 0.0),
        [x, y, blur] if *blur >= 0.0 => (*x, *y, *blur),
        _ => return None,
    };
    Some(Filter::DropShadow { x, y, blur, color: color.unwrap_or(current) })
}

/// `none | <filter-function>+`; `none` is the empty list. `url()` references are invalid.
pub(crate) fn parse_filters(v: &[Token], ctx: &LengthCtx, current: Color) -> Option<Vec<Filter>> {
    if ident_in(v, &["none"]) {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for c in split_components(v) {
        let (name, args) = comp_function(c)?;
        let args = split_components(args);
        let unit = |v: f32| v.min(1.0);
        out.push(match name.to_ascii_lowercase().as_str() {
            "blur" => match args.as_slice() {
                [] => Filter::Blur(0.0),
                [l] => Filter::Blur(parse_length(l, ctx).filter(|l| *l >= 0.0)?),
                _ => return None,
            },
            "brightness" => Filter::Brightness(amount(&args, ctx)?),
            "contrast" => Filter::Contrast(amount(&args, ctx)?),
            "grayscale" => Filter::Grayscale(unit(amount(&args, ctx)?)),
            "invert" => Filter::Invert(unit(amount(&args, ctx)?)),
            "opacity" => Filter::Opacity(unit(amount(&args, ctx)?)),
            "saturate" => Filter::Saturate(amount(&args, ctx)?),
            "sepia" => Filter::Sepia(unit(amount(&args, ctx)?)),
            "hue-rotate" => match args.as_slice() {
                [] => Filter::HueRotate(0.0),
                [a] => Filter::HueRotate(parse_angle(a)?),
                _ => return None,
            },
            "drop-shadow" => drop_shadow(&args, ctx, current)?,
            _ => return None,
        });
    }
    (!out.is_empty()).then_some(out)
}

impl Builder<'_> {
    pub(crate) fn apply_effects(&mut self, id: PropId, v: &[Token]) -> bool {
        let ctx = self.ctx;
        match id {
            PropId::ClipPath => {
                let Some(c) = parse_clip_path(v, &ctx) else { return false };
                self.bx.clip_path = c;
            }
            PropId::Filter | PropId::BackdropFilter => {
                let Some(f) = parse_filters(v, &ctx, self.inherited.color) else { return false };
                if id == PropId::Filter {
                    self.bx.filter = f;
                } else {
                    self.bx.backdrop_filter = f;
                }
            }
            PropId::MixBlendMode => {
                use makepad_web_types::BlendMode as B;
                let modes = [("normal", B::Normal), ("multiply", B::Multiply), ("screen", B::Screen), ("overlay", B::Overlay),
                    ("darken", B::Darken), ("lighten", B::Lighten), ("color-dodge", B::ColorDodge), ("color-burn", B::ColorBurn),
                    ("hard-light", B::HardLight), ("soft-light", B::SoftLight), ("difference", B::Difference),
                    ("exclusion", B::Exclusion), ("hue", B::Hue), ("saturation", B::Saturation), ("color", B::Color),
                    ("luminosity", B::Luminosity)];
                let Some(mode) = crate::shorthand::kw(v, &modes) else { return false };
                self.bx.mix_blend_mode = mode;
            }
            _ => return false,
        }
        true
    }
}

/// True for a custom identifier that is no CSS-wide keyword and none of `reserved`.
pub(crate) fn custom_ident<'a>(c: &'a [Token], reserved: &[&str]) -> Option<&'a str> {
    let word = comp_ident(c)?;
    let taken = ["initial", "inherit", "unset", "revert", "revert-layer", "default"];
    (!taken.iter().chain(reserved).any(|k| word.eq_ignore_ascii_case(k))).then_some(word)
}
