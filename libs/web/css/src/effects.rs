#![forbid(unsafe_code)]
//! `clip-path` basic shapes (CSS Shapes 1 §3, CSS Masking 1 §5.1) and the
//! `filter` / `backdrop-filter` function lists (Filter Effects 1 §5):
//! their computed-value types and parsers. The reference box of a shape is
//! always the border box.

use crate::bg_parse::{parse_position, BackgroundPosition};
use crate::shorthand::{ident_in, single, Builder};
use crate::style::{Edges, PropId};
use crate::tokenizer::Token;
use crate::values::{
    comp_function, comp_ident, parse_angle_ctx, parse_color, parse_length, parse_length_percentage,
    split_commas, split_components, LengthCtx, LengthPercentage,
};
use makepad_web_types::Color;

impl crate::ComputedStyle {
    /// Preserve the source color space until interpolation. Two legacy colors
    /// take the regular sRGB path. A modern endpoint selects premultiplied Oklab.
    pub fn mix_modern_color(&mut self, id: PropId, a: &Self, b: &Self, progress: f32) -> bool {
        use crate::color_rcs::{parse_parsed_color, ParsedColor, SerialSpace};
        let css = |s: &Self| match id {
            PropId::Color => s.inherited.ext.as_ref().and_then(|e| e.color_css.as_deref()).map(str::to_owned),
            _ => s.box_style.ext.as_ref().and_then(|e| e.computed_color(id)).map(str::to_owned),
        };
        let (left, right) = (css(a), css(b));
        if left.is_none() && right.is_none() { return false; }
        let mix = |x: ParsedColor, y: ParsedColor| {
            let mixed = crate::color_mix::mix_parsed_in_space(x, y, "oklab", None, f64::from(progress))?;
            let mut ch = mixed.serial_ch;
            ch[0] = ch[0].clamp(0.0, 1.0);
            for (i, v) in ch.iter_mut().enumerate() {
                if mixed.serial_missing[i] { *v = f64::NAN; }
            }
            Some(ParsedColor::from_space(SerialSpace::Oklab, ch, mixed.value.alpha.clamp(0.0, 1.0), false))
        };
        let ctx = crate::ColorCtx { current: self.inherited.color, dark_mode: false };
        if id == PropId::BoxShadow {
            let colors = |css: Option<String>| -> Vec<_> {
                css.map(|s| split_commas(&crate::tokenize(&s)).iter()
                    .map(|c| parse_parsed_color(crate::shorthand::trim(c), ctx)).collect()).unwrap_or_default()
            };
            let (left, right) = (colors(left), colors(right));
            let endpoint = |s: &Self, list: &[Option<ParsedColor>], i: usize| list.get(i).copied().flatten()
                .unwrap_or_else(|| ParsedColor::from_legacy_rgba(s.box_style.box_shadow.get(i)
                    .map_or(Color::TRANSPARENT, |v: &crate::BoxShadow| v.color)));
            let mut serial = Vec::new();
            for (i, shadow) in self.box_style.box_shadow.iter_mut().enumerate() {
                let (x, y) = (endpoint(a, &left, i), endpoint(b, &right, i));
                let color = if x.is_legacy && y.is_legacy { ParsedColor::from_legacy_rgba(shadow.color) }
                    else { let Some(c) = mix(x, y) else { return false }; c };
                shadow.color = color.rgba();
                serial.push(color.serialize_computed());
            }
            self.box_style.ext.get_or_insert_with(Default::default).set_computed_color(id, Some(serial.join(", ")));
            return true;
        }
        let value = |s: &Self, css: Option<String>| {
            let fallback = match id {
                PropId::Color => s.inherited.color,
                PropId::BackgroundColor => s.box_style.background_color,
                PropId::OutlineColor => s.box_style.outline_color,
                PropId::TextDecorationColor => s.box_style.text_decoration_color.unwrap_or(s.inherited.color),
                PropId::BorderTopColor | PropId::BorderRightColor | PropId::BorderBottomColor | PropId::BorderLeftColor =>
                    s.box_style.border_color[id as usize - PropId::BorderTopColor as usize],
                _ => return None,
            };
            Some(css.and_then(|v| parse_parsed_color(&crate::tokenize(&v), ctx))
                .unwrap_or_else(|| ParsedColor::from_legacy_rgba(fallback)))
        };
        let Some(color) = value(a, left).zip(value(b, right)).and_then(|(x, y)| mix(x, y)) else { return false };
        let rgba = color.rgba();
        if id == PropId::Color {
            let inherited = std::sync::Arc::make_mut(&mut self.inherited);
            inherited.color = rgba;
            std::sync::Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).color_css = Some(color.serialize_computed());
        } else {
            match id {
                PropId::BackgroundColor => self.box_style.background_color = rgba,
                PropId::OutlineColor => self.box_style.outline_color = rgba,
                PropId::TextDecorationColor => self.box_style.text_decoration_color = Some(rgba),
                _ => {
                    let i = id as usize - PropId::BorderTopColor as usize;
                    self.box_style.border_color[i] = rgba;
                    self.box_style.border_color_current &= !(1 << i);
                }
            }
            let ext = self.box_style.ext.get_or_insert_with(Default::default);
            ext.set_computed_color(id, Some(color.serialize_computed()));
            ext.set_deferred_color(id, None);
        }
        true
    }
}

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

pub(crate) fn parse_blend_mode(v: &[Token]) -> Option<makepad_web_types::BlendMode> {
    use makepad_web_types::BlendMode as B;
    let modes = [("normal", B::Normal), ("multiply", B::Multiply), ("screen", B::Screen), ("overlay", B::Overlay),
        ("darken", B::Darken), ("lighten", B::Lighten), ("color-dodge", B::ColorDodge), ("color-burn", B::ColorBurn),
        ("hard-light", B::HardLight), ("soft-light", B::SoftLight), ("difference", B::Difference),
        ("exclusion", B::Exclusion), ("hue", B::Hue), ("saturation", B::Saturation), ("color", B::Color),
        ("luminosity", B::Luminosity)];
    crate::shorthand::kw(v, &modes)
}

fn shape_radius(c: &[Token], ctx: &LengthCtx) -> Option<ShapeRadius> {
    if ident_in(c, &["closest-side"]) {
        return Some(ShapeRadius::ClosestSide);
    }
    if ident_in(c, &["farthest-side"]) {
        return Some(ShapeRadius::FarthestSide);
    }
    if matches!(c, [Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0) {
        return None;
    }
    let lp = parse_length_percentage(c, ctx)?;
    let clamped = match lp {
        LengthPercentage::Px(v) => LengthPercentage::Px(v.max(0.0)),
        LengthPercentage::Percent(v) => LengthPercentage::Percent(v.max(0.0)),
        other => other,
    };
    Some(ShapeRadius::Length(clamped))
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

/// Parse circles and ellipses, retaining corner-based radii for consumers
/// which have the reference box needed to resolve them.
fn radial_shape(name: &str, comps: &[&[Token]], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    let ellipse = name.eq_ignore_ascii_case("ellipse");
    let at = comps.iter().position(|c| ident_in(c, &["at"]));
    let radii = &comps[..at.unwrap_or(comps.len())];
    let max_radii = if ellipse { 2 } else { 1 };
    if radii.len() > max_radii { return None; }
    let pos = match at {
        Some(i) => parse_position(&comps[i + 1..], ctx, false)?,
        None => BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) },
    };
    let corner = |c: &[Token]| ident_in(c, &["closest-corner", "farthest-corner"]);
    if radii.iter().any(|r| corner(r)) {
        let mut parts = Vec::new();
        for r in radii {
            parts.push(if corner(r) {
                comp_ident(r)?.to_ascii_lowercase()
            } else {
                crate::cssom_serialize_fx::shape_radius(&shape_radius(r, ctx)?)
            });
        }
        if ellipse && parts.len() == 1 { parts.push("closest-side".into()); }
        let pos = crate::cssom_serialize_fx::position(&pos);
        return Some((ClipPath::None, Some(format!("{}({} at {pos})", name.to_ascii_lowercase(), parts.join(" ")))));
    }
    let radius = |i| radii.get(i).map_or(Some(ShapeRadius::ClosestSide), |r: &&[Token]| shape_radius(r, ctx));
    let r = radius(0)?;
    let shape = if ellipse {
        ClipPath::Ellipse { rx: r, ry: radius(1)?, at: pos }
    } else {
        ClipPath::Circle { r, at: pos }
    };
    // An omitted position computes to the center but is not serialized.
    let css = at.is_none().then(|| crate::cssom_serialize_fx::basic_shape_css(&shape, true));
    Some((shape, css))
}

fn inset_ext(comps: &[&[Token]], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    let round = comps.iter().position(|c| ident_in(c, &["round"]));
    let (offsets, radii_toks) = match round {
        Some(i) => (&comps[..i], Some(&comps[i + 1..])),
        None => (comps, None),
    };
    let lps = |list: &[&[Token]]| list.iter().map(|c| parse_length_percentage(c, ctx)).collect::<Option<Vec<_>>>();
    let [top, right, bottom, left] = four(&lps(offsets)?)?;
    let (radii, v_radii) = match radii_toks {
        Some(rt) => crate::clip_shape::parse_round_radii(rt, ctx)?,
        None => (Default::default(), None),
    };
    let edges = Edges { top, right, bottom, left };
    let css = v_radii.as_ref().and_then(|vr| {
        let r_str = crate::clip_shape::format_round_computed(&radii, Some(vr))?;
        let off_s = crate::cssom_serialize::sides(std::array::from_fn(|s| crate::cssom_serialize::lp_computed(edges.side(s))));
        Some(format!("inset({off_s} round {r_str})"))
    });
    Some((ClipPath::Inset { edges, radii }, css))
}

fn sub_from_100_pct(a: &LengthPercentage, b: Option<&LengthPercentage>) -> LengthPercentage {
    let split = |lp: &LengthPercentage| -> Option<(f32, f32)> {
        match lp {
            LengthPercentage::Px(px) => Some((*px, 0.0)),
            LengthPercentage::Percent(p) => Some((0.0, *p)),
            LengthPercentage::Calc(n) => match &**n {
                crate::values::CalcNode::Value { px, percent } => Some((*px, *percent)),
                _ => None,
            },
        }
    };
    if let Some((ax, ap)) = split(a) {
        let (bx, bp) = match b {
            Some(bv) => match split(bv) {
                Some(pair) => pair,
                None => return LengthPercentage::Percent(0.0),
            },
            None => (0.0, 0.0),
        };
        let px = -(ax + bx);
        let pct = 100.0 - ap - bp;
        if px == 0.0 {
            return LengthPercentage::Percent(pct);
        }
        return LengthPercentage::Calc(std::sync::Arc::new(crate::values::CalcNode::Value { px, percent: pct }));
    }
    LengthPercentage::Percent(0.0)
}

fn parse_optional_round(comps: &[&[Token]], ctx: &LengthCtx) -> Option<([LengthPercentage; 4], Option<[LengthPercentage; 4]>, usize)> {
    let round = comps.iter().position(|c| ident_in(c, &["round"]));
    let Some(i) = round else { return Some((Default::default(), None, comps.len())); };
    let (h, v) = crate::clip_shape::parse_round_radii(&comps[i + 1..], ctx)?;
    Some((h, v, i))
}

fn xywh_ext(comps: &[&[Token]], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    let (radii, v_radii, end) = parse_optional_round(comps, ctx)?;
    let [x, y, w, h] = comps[..end] else { return None };
    if matches!(w, [Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0)
        || matches!(h, [Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0)
    {
        return None;
    }
    let x = parse_length_percentage(x, ctx)?;
    let y = parse_length_percentage(y, ctx)?;
    let w = parse_length_percentage(w, ctx)?;
    let h = parse_length_percentage(h, ctx)?;
    let clamp_nn = |lp: LengthPercentage| match lp {
        LengthPercentage::Px(v) => LengthPercentage::Px(v.max(0.0)),
        LengthPercentage::Percent(v) => LengthPercentage::Percent(v.max(0.0)),
        other => other,
    };
    let (w, h) = (clamp_nn(w), clamp_nn(h));
    let right = sub_from_100_pct(&x, Some(&w));
    let bottom = sub_from_100_pct(&y, Some(&h));
    let edges = Edges { top: y, right, bottom, left: x };
    let css = v_radii.as_ref().and_then(|vr| {
        let r_str = crate::clip_shape::format_round_computed(&radii, Some(vr))?;
        let off_s = crate::cssom_serialize::sides(std::array::from_fn(|s| crate::cssom_serialize::lp_computed(edges.side(s))));
        Some(format!("inset({off_s} round {r_str})"))
    });
    Some((ClipPath::Inset { edges, radii }, css))
}

fn rect_shape_ext(comps: &[&[Token]], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    let (radii, v_radii, end) = parse_optional_round(comps, ctx)?;
    let [t, r, b, l] = comps[..end] else { return None };
    let edge = |c: &[Token]| {
        if ident_in(c, &["auto"]) { Some(None) } else { parse_length_percentage(c, ctx).map(Some) }
    };
    let top = edge(t)?.unwrap_or(LengthPercentage::Percent(0.0));
    let right = match edge(r)? {
        Some(v) => sub_from_100_pct(&v, None),
        None => LengthPercentage::Percent(0.0),
    };
    let bottom = match edge(b)? {
        Some(v) => sub_from_100_pct(&v, None),
        None => LengthPercentage::Percent(0.0),
    };
    let left = edge(l)?.unwrap_or(LengthPercentage::Percent(0.0));
    let edges = Edges { top, right, bottom, left };
    let css = v_radii.as_ref().and_then(|vr| {
        let r_str = crate::clip_shape::format_round_computed(&radii, Some(vr))?;
        let off_s = crate::cssom_serialize::sides(std::array::from_fn(|s| crate::cssom_serialize::lp_computed(edges.side(s))));
        Some(format!("inset({off_s} round {r_str})"))
    });
    Some((ClipPath::Inset { edges, radii }, css))
}

fn polygon_ext(args: &[Token], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    let mut parts = split_commas(args);
    let head = split_components(parts[0]);
    let mut even_odd = false;
    let mut round_lp: Option<LengthPercentage> = None;
    let mut consumed_head = false;
    match head.as_slice() {
        [w] if ident_in(w, &["nonzero", "evenodd"]) => {
            even_odd = ident_in(w, &["evenodd"]);
            consumed_head = true;
        }
        [kw_r, len] if ident_in(kw_r, &["round"]) => {
            if matches!(len, [Token::Dimension { value, .. }] if *value < 0.0) {
                return None;
            }
            round_lp = Some(LengthPercentage::Px(parse_length(len, ctx)?.max(0.0)));
            consumed_head = true;
        }
        [w, kw_r, len] if ident_in(w, &["nonzero", "evenodd"]) && ident_in(kw_r, &["round"]) => {
            if matches!(len, [Token::Dimension { value, .. }] if *value < 0.0) {
                return None;
            }
            even_odd = ident_in(w, &["evenodd"]);
            round_lp = Some(LengthPercentage::Px(parse_length(len, ctx)?.max(0.0)));
            consumed_head = true;
        }
        _ => {}
    }
    if consumed_head {
        parts.remove(0);
    }
    let mut points = Vec::with_capacity(parts.len());
    for p in parts {
        let [x, y] = split_components(p)[..] else { return None };
        points.push((parse_length_percentage(x, ctx)?, parse_length_percentage(y, ctx)?));
    }
    if points.is_empty() {
        return None;
    }
    let css = round_lp.and_then(|r| {
        if r == LengthPercentage::Px(0.0) || r == LengthPercentage::Percent(0.0) {
            return None;
        }
        let rule = if even_odd { "evenodd " } else { "" };
        let pts = points
            .iter()
            .map(|(x, y)| format!("{} {}", crate::cssom_serialize::lp_computed(x), crate::cssom_serialize::lp_computed(y)))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!("polygon({rule}round {}, {pts})", crate::cssom_serialize::lp_computed(&r)))
    });
    Some((ClipPath::Polygon { even_odd, points }, css))
}

/// `none | <clip-source> | [ <basic-shape> || <geometry-box> ]`.
pub(crate) fn parse_clip_path_ext(v: &[Token], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    if ident_in(v, &["none"]) {
        return Some((ClipPath::None, None));
    }
    let comps = split_components(v);
    if let [one] = comps.as_slice() {
        if let Some(u) = crate::bg_parse::url_value(one) {
            let quoted = crate::tokenizer::serialize(&[Token::String(u.to_owned())]);
            return Some((ClipPath::None, Some(format!("url({quoted})"))));
        }
        if let Some(gb) = crate::clip_shape::geometry_box_kw(one) {
            return Some((ClipPath::None, Some(gb.to_owned())));
        }
    }
    let (shape, gbox) = match comps.as_slice() {
        [s] => (*s, None),
        [s, b] if crate::clip_shape::geometry_box_kw(b).is_some() => (*s, crate::clip_shape::geometry_box_kw(b)),
        [b, s] if crate::clip_shape::geometry_box_kw(b).is_some() => (*s, crate::clip_shape::geometry_box_kw(b)),
        _ => return None,
    };
    let (name, args) = comp_function(shape)?;
    let inner = split_components(args);
    let (cp, mut css) = match name.to_ascii_lowercase().as_str() {
        "inset" => inset_ext(&inner, ctx)?,
        "xywh" => xywh_ext(&inner, ctx)?,
        "rect" => rect_shape_ext(&inner, ctx)?,
        "circle" | "ellipse" => radial_shape(name, &inner, ctx)?,
        "polygon" => polygon_ext(args, ctx)?,
        "path" => (ClipPath::None, Some(crate::clip_shape::parse_path_fn(args)?)),
        "shape" => (ClipPath::None, Some(crate::clip_shape::parse_shape_fn(args, ctx, true)?)),
        _ => return None,
    };
    if let Some(gb) = gbox {
        if gb != "border-box" {
            let base = css.unwrap_or_else(|| crate::cssom_serialize_fx::clip_path(&cp));
            css = Some(format!("{base} {gb}"));
        }
    }
    Some((cp, css))
}

/// `<number> | <percentage>`, defaulting to 1 when omitted; literal negative is invalid, calc() clamps to 0.
fn amount(args: &[&[Token]], ctx: &LengthCtx) -> Option<f32> {
    let v = match args {
        [] => return Some(1.0),
        [c] => {
            if matches!(c, [Token::Number { value, .. } | Token::Percentage(value)] if *value < 0.0) {
                return None;
            }
            crate::calc::parse_number_or_percentage(c, ctx)?
        }
        _ => return None,
    };
    Some(if v.is_nan() { 0.0 } else { v.max(0.0) })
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

/// `none | [<filter-function> | <url>]+`; returns `(paint_filters, optional_css_with_url)`.
pub(crate) fn parse_filters_ext(v: &[Token], ctx: &LengthCtx, current: Color) -> Option<(Vec<Filter>, Option<String>)> {
    if ident_in(v, &["none"]) {
        return Some((Vec::new(), None));
    }
    let mut out = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let mut has_url = false;
    for c in split_components(v) {
        if let Some(request) = crate::url_mod::parse_url_request(c) {
            has_url = true;
            parts.push(request.css());
            continue;
        }
        let (name, args) = comp_function(c)?;
        let args = split_components(args);
        let unit = |v: f32| v.min(1.0);
        let f = match name.to_ascii_lowercase().as_str() {
            "blur" => match args.as_slice() {
                [] => Filter::Blur(0.0),
                [l] => {
                    if matches!(l, [Token::Dimension { value, .. }] if *value < 0.0) { return None; }
                    Filter::Blur(parse_length(l, ctx)?.max(0.0))
                }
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
                [a] => Filter::HueRotate(parse_angle_ctx(a, ctx)?),
                _ => return None,
            },
            "drop-shadow" => drop_shadow(&args, ctx, current)?,
            _ => return None,
        };
        parts.push(crate::cssom_serialize::format_filter(&f));
        out.push(f);
    }
    (!parts.is_empty()).then(|| (out, has_url.then(|| parts.join(" "))))
}

impl Builder<'_> {
    pub(crate) fn apply_effects(&mut self, id: PropId, v: &[Token]) -> bool {
        let ctx = self.ctx;
        match id {
            PropId::ClipPath => {
                let Some((c, css)) = parse_clip_path_ext(v, &ctx) else { return false };
                self.bx.clip_path = c;
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(PropId::ClipPath, css);
                }
            }
            PropId::Filter | PropId::BackdropFilter => {
                let Some((f, css)) = parse_filters_ext(v, &ctx, self.inherited.color) else { return false };
                let has_ds = v.iter().any(|t| matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("drop-shadow")));
                let defer = has_ds && (crate::color_rcs::contains_currentcolor(v) || f.iter().any(|x| matches!(x, Filter::DropShadow { .. })));
                if id == PropId::Filter {
                    self.bx.filter = f;
                    if css.is_some() || defer || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.filter_css = css;
                        ext.set_deferred_color(id, defer.then(|| std::sync::Arc::from(v)));
                    }
                } else {
                    self.bx.backdrop_filter = f;
                    if css.is_some() || defer || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.backdrop_filter_css = css;
                        ext.set_deferred_color(id, defer.then(|| std::sync::Arc::from(v)));
                    }
                }
            }
            PropId::MixBlendMode => {
                let Some(mode) = parse_blend_mode(v) else { return false };
                self.bx.mix_blend_mode = mode;
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn copy_effects(&mut self, id: PropId, sb: &crate::style::BoxStyle, inherit: bool) {
        match id {
            PropId::ClipPath => {
                self.bx.clip_path = sb.clip_path.clone();
                let css = sb.ext.as_ref().and_then(|e| e.extra(PropId::ClipPath)).map(str::to_owned);
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(PropId::ClipPath, css);
                }
            }
            PropId::Filter | PropId::BackdropFilter => {
                if inherit {
                    if let Some(toks) = sb.ext.as_ref().and_then(|e| e.deferred_color(id)).cloned() {
                        if self.apply_effects(id, &toks) {
                            return;
                        }
                    }
                }
                if id == PropId::Filter {
                    self.bx.filter = sb.filter.clone();
                    let css = sb.ext.as_ref().and_then(|e| e.filter_css.clone());
                    if css.is_some() || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.filter_css = css;
                        ext.set_deferred_color(id, None);
                    }
                } else {
                    self.bx.backdrop_filter = sb.backdrop_filter.clone();
                    let css = sb.ext.as_ref().and_then(|e| e.backdrop_filter_css.clone());
                    if css.is_some() || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.backdrop_filter_css = css;
                        ext.set_deferred_color(id, None);
                    }
                }
            }
            _ => {}
        }
    }
}

/// True for a custom identifier that is no CSS-wide keyword and none of `reserved`.
pub(crate) fn custom_ident<'a>(c: &'a [Token], reserved: &[&str]) -> Option<&'a str> {
    let word = comp_ident(c)?;
    let taken = ["initial", "inherit", "unset", "revert", "revert-layer", "default"];
    (!taken.iter().chain(reserved).any(|k| word.eq_ignore_ascii_case(k))).then_some(word)
}
