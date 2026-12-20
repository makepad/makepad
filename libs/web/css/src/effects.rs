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
    split_commas, components, split_components, LengthCtx, LengthPercentage,
};
use makepad_web_types::Color;

impl crate::ComputedStyle {
    /// Preserve the source color space until interpolation. Two legacy colors
    /// take the regular sRGB path. A modern endpoint selects premultiplied Oklab.
    pub fn mix_modern_color(&mut self, id: PropId, a: &Self, b: &Self, progress: f32) -> bool {
        use crate::color_rcs::{parse_parsed_color, ParsedColor, SerialSpace};
        let (left, right) = (a.color_css(id), b.color_css(id));
        if left.is_none() && right.is_none() { return false; }
        let mix = |x: ParsedColor, y: ParsedColor| {
            let mixed = crate::color_mix::InterpMethod::OKLAB.pair(x, y).sample(f64::from(progress));
            let mut ch = mixed.serial_ch;
            ch[0] = ch[0].clamp(0.0, 1.0);
            for (i, v) in ch.iter_mut().enumerate() {
                if mixed.serial_missing[i] { *v = f64::NAN; }
            }
            ParsedColor::from_space(SerialSpace::Oklab, ch, mixed.value.alpha.clamp(0.0, 1.0), false)
        };
        let ctx = crate::ColorCtx { current: self.inherited.color, dark_mode: false };
        if id == PropId::BoxShadow {
            let colors = |css: Option<&str>| -> Vec<_> {
                css.map(|s| crate::values::comma_items(&crate::tokenize(s))
                    .map(|c| parse_parsed_color(crate::shorthand::trim(c), ctx)).collect()).unwrap_or_default()
            };
            let (left, right) = (colors(left), colors(right));
            let endpoint = |s: &Self, list: &[Option<ParsedColor>], i: usize| list.get(i).copied().flatten()
                .unwrap_or_else(|| ParsedColor::from_legacy_rgba(s.box_style.paint.box_shadow.get(i)
                    .map_or(Color::TRANSPARENT, |v: &crate::BoxShadow| v.color)));
            let mut serial = Vec::new();
            for (i, shadow) in self.box_style.paint_mut().box_shadow.iter_mut().enumerate() {
                let (x, y) = (endpoint(a, &left, i), endpoint(b, &right, i));
                let color = if x.is_legacy && y.is_legacy { ParsedColor::from_legacy_rgba(shadow.color) } else { mix(x, y) };
                shadow.color = color.rgba();
                serial.push(color.serialize_computed());
            }
            self.box_style.ext.get_or_insert_with(Default::default).set_computed_color(id, Some(serial.join(", ")));
            return true;
        }
        let value = |s: &Self, css: Option<&str>| {
            let fallback = match id {
                PropId::Color => s.inherited.color,
                PropId::BackgroundColor => s.box_style.paint.background_color,
                PropId::OutlineColor => s.box_style.paint.outline_color,
                PropId::TextDecorationColor => s.box_style.paint.text_decoration_color.unwrap_or(s.inherited.color),
                PropId::BorderTopColor | PropId::BorderRightColor | PropId::BorderBottomColor | PropId::BorderLeftColor =>
                    s.box_style.paint.border_color[id as usize - PropId::BorderTopColor as usize],
                _ => return None,
            };
            Some(css.and_then(|v| parse_parsed_color(&crate::tokenize(v), ctx))
                .unwrap_or_else(|| ParsedColor::from_legacy_rgba(fallback)))
        };
        let Some((x, y)) = value(a, left).zip(value(b, right)) else { return false };
        let color = mix(x, y);
        let rgba = color.rgba();
        if id == PropId::Color {
            let inherited = std::sync::Arc::make_mut(&mut self.inherited);
            inherited.color = rgba;
            std::sync::Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).color_css = Some(color.serialize_computed());
        } else {
            match id {
                PropId::BackgroundColor => self.box_style.paint_mut().background_color = rgba,
                PropId::OutlineColor => {
                    let paint = self.box_style.paint_mut();
                    (paint.outline_color, paint.outline_color_current) = (rgba, false);
                }
                PropId::TextDecorationColor => self.box_style.paint_mut().text_decoration_color = Some(rgba),
                _ => {
                    let i = id as usize - PropId::BorderTopColor as usize;
                    self.box_style.paint_mut().border_color[i] = rgba;
                    self.box_style.paint_mut().border_color_current &= !(1 << i);
                }
            }
            self.box_style.set_color_metadata(id, Some(color.serialize_computed()), None);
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
    if crate::values::negative_literal(c) {
        return None;
    }
    Some(ShapeRadius::Length(parse_length_percentage(c, ctx)?.clamp_resolved()))
}

/// Parse circles and ellipses, retaining corner-based radii for consumers
/// which have the reference box needed to resolve them.
fn radial_shape(name: &str, comps: &[&[Token]], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    let ellipse = name.eq_ignore_ascii_case("ellipse");
    let at = comps.iter().position(|c| ident_in(c, &["at"]));
    let radii = &comps[..at.unwrap_or(comps.len())];
    let max_radii = if ellipse { 2 } else { 1 };
    if radii.len() > max_radii { return None; }
    // `ellipse()` takes both radii or neither.
    if ellipse && radii.len() == 1 && !ident_in(radii[0], &["closest-corner", "farthest-corner"]) { return None; }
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
        if at.is_some() {
            parts.push(format!("at {}", crate::cssom_serialize_fx::position(&pos)));
        }
        return Some((ClipPath::None, Some(format!("{}({})", name.to_ascii_lowercase(), parts.join(" ")))));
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

struct Inset {
    edges: Edges<LengthPercentage>,
    radii: [LengthPercentage; 4],
    vertical: Option<[LengthPercentage; 4]>,
}

impl Inset {
    fn parse(comps: &[&[Token]], ctx: &LengthCtx) -> Option<Self> {
        let (radii, vertical, end) = parse_optional_round(comps, ctx)?;
        let offsets = comps[..end].iter().map(|c| parse_length_percentage(c, ctx)).collect::<Option<Vec<_>>>()?;
        let [top, right, bottom, left] = crate::shorthand::expand_quad(offsets)?;
        Some(Self { edges: Edges { top, right, bottom, left }, radii, vertical })
    }

    fn computed(&self) -> String {
        let offsets = crate::cssom_serialize::sides(std::array::from_fn(|s| crate::cssom_serialize_fx::coordinate(self.edges.side(s))));
        match crate::clip_shape::format_round_computed(&self.radii, self.vertical.as_ref()) {
            Some(round) => format!("inset({offsets} round {round})"),
            None => format!("inset({offsets})"),
        }
    }

    fn into_clip(self) -> (ClipPath, Option<String>) {
        let css = self.vertical.is_some().then(|| self.computed());
        (ClipPath::Inset { edges: self.edges, radii: self.radii }, css)
    }
}

impl crate::BoxStyle {
    /// Resolve a computed inset shape relative to its chosen shape box.
    /// Percentages on the offsets use the original box, radii use the inset box.
    pub fn shape_inset(&self, width: f32, height: f32) -> Option<([f32; 4], [[f32; 2]; 4])> {
        let css = self.ext.as_ref()?.extra(PropId::ShapeOutside)?;
        Self::inset_geometry(css, width, height)
    }

    /// Resolve a computed inset used for wrapping or a motion path.
    pub fn inset_geometry(css: &str, width: f32, height: f32) -> Option<([f32; 4], [[f32; 2]; 4])> {
        let tokens = crate::tokenize(css);
        let parts = split_components(&tokens);
        let (name, args) = comp_function(parts.first()?)?;
        if name != "inset" { return None; }
        let shape = Inset::parse(&split_components(args), &LengthCtx::default())?;
        let edges = std::array::from_fn(|i| shape.edges.side(i).resolve(if i % 2 == 0 { height } else { width }));
        let w = width - edges[1] - edges[3];
        let h = height - edges[0] - edges[2];
        if w <= 0.0 || h <= 0.0 { return Some((edges, [[0.0; 2]; 4])); }
        let r = makepad_web_types::Rect::new(0.0, 0.0, w, h);
        Some((edges, Self::resolve_radii(&shape.radii, shape.vertical.as_ref().unwrap_or(&shape.radii), r)))
    }
}

/// Expand the shorthand independently at both endpoints before mixing sides and radii.
pub(crate) fn mix_inset(a: &[Token], b: &[Token], p: f32) -> Option<String> {
    let parse = |v| Inset::parse(&split_components(v), &LengthCtx::default());
    let (a, b) = (parse(a)?, parse(b)?);
    let edge = |i| crate::anim_lerp::length(a.edges.side(i), b.edges.side(i), p, false);
    let edges = Edges { top: edge(0), right: edge(1), bottom: edge(2), left: edge(3) };
    let radii = std::array::from_fn(|i| crate::anim_lerp::length(&a.radii[i], &b.radii[i], p, true));
    let vertical = match (&a.vertical, &b.vertical) {
        (None, None) => None,
        (x, y) => Some(std::array::from_fn(|i| {
            crate::anim_lerp::length(&x.as_ref().unwrap_or(&a.radii)[i], &y.as_ref().unwrap_or(&b.radii)[i], p, true)
        })),
    };
    Some(Inset { edges, radii, vertical }.computed())
}

fn sub_from_100_pct(a: &LengthPercentage, b: Option<&LengthPercentage>) -> LengthPercentage {
    match a.remaining_parts(b.unwrap_or(&LengthPercentage::ZERO)) {
        None => LengthPercentage::Percent(0.0),
        Some((px, percent)) if px == 0.0 => LengthPercentage::Percent(percent),
        Some((px, percent)) => LengthPercentage::Calc(std::sync::Arc::new(crate::values::CalcNode::Value { px, percent })),
    }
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
    if crate::values::negative_literal(w) || crate::values::negative_literal(h) {
        return None;
    }
    let x = parse_length_percentage(x, ctx)?;
    let y = parse_length_percentage(y, ctx)?;
    let w = parse_length_percentage(w, ctx)?.clamp_resolved();
    let h = parse_length_percentage(h, ctx)?.clamp_resolved();
    let right = sub_from_100_pct(&x, Some(&w));
    let bottom = sub_from_100_pct(&y, Some(&h));
    let edges = Edges { top: y, right, bottom, left: x };
    Some(Inset { edges, radii, vertical: v_radii }.into_clip())
}

fn rect_shape_ext(comps: &[&[Token]], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    let (radii, v_radii, end) = parse_optional_round(comps, ctx)?;
    let [top, right, bottom, left] = comps[..end] else { return None };
    let edge = |c: &[Token], far: bool| {
        if ident_in(c, &["auto"]) { return Some(LengthPercentage::Percent(0.0)); }
        let length = parse_length_percentage(c, ctx)?;
        Some(if far { sub_from_100_pct(&length, None) } else { length })
    };
    let edges = Edges {
        top: edge(top, false)?,
        right: edge(right, true)?,
        bottom: edge(bottom, true)?,
        left: edge(left, false)?,
    };
    Some(Inset { edges, radii, vertical: v_radii }.into_clip())
}

fn polygon_ext(args: &[Token], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    let (even_odd, radius, parts) = crate::clip_shape::polygon_parts(args);
    let round_lp = if let Some(len) = radius {
        if matches!(len, [Token::Dimension { value, .. }] if *value < 0.0) { return None; }
        let px = parse_length(len, ctx)?.max(0.0);
        (px != 0.0).then_some(LengthPercentage::Px(px))
    } else { None };
    if parts.is_empty() { return None; }
    let mut points = Vec::with_capacity(parts.len());
    for p in parts {
        let (x, y) = crate::clip_shape::polygon_point(p)?;
        points.push((parse_length_percentage(x, ctx)?, parse_length_percentage(y, ctx)?));
    }
    let css = round_lp.map(|r| {
        let rule = if even_odd { "evenodd " } else { "" };
        let pts = points
            .iter()
            .map(|(x, y)| format!("{} {}", crate::cssom_serialize::lp_computed(x), crate::cssom_serialize::lp_computed(y)))
            .collect::<Vec<_>>()
            .join(", ");
        format!("polygon({rule}round {}, {pts})", crate::cssom_serialize::lp_computed(&r))
    });
    Some((ClipPath::Polygon { even_odd, points }, css))
}

/// `none | <clip-source> | [ <basic-shape> || <geometry-box> ]`.
pub(crate) fn parse_clip_path_ext(v: &[Token], ctx: &LengthCtx) -> Option<(ClipPath, Option<String>)> {
    use crate::clip_shape::ClipSource;
    let (name, args, reference_box) = match crate::clip_shape::clip_source(v)? {
        ClipSource::None => return Some((ClipPath::None, None)),
        ClipSource::Reference(css) => return Some((ClipPath::None, Some(css))),
        ClipSource::Shape { name, args, reference_box } => (name, args, reference_box),
    };
    let (cp, mut css) = match name.to_ascii_lowercase().as_str() {
        "inset" => Inset::parse(&split_components(args), ctx)?.into_clip(),
        "xywh" => xywh_ext(&split_components(args), ctx)?,
        "rect" => rect_shape_ext(&split_components(args), ctx)?,
        "circle" | "ellipse" => radial_shape(name, &split_components(args), ctx)?,
        "polygon" => polygon_ext(args, ctx)?,
        "path" => (ClipPath::None, Some(crate::clip_shape::parse_path_fn(args, false)?)),
        "shape" => (ClipPath::None, Some(crate::clip_shape::parse_shape_fn(args, ctx, true)?)),
        _ => return None,
    };
    if let Some(gb) = reference_box {
        let base = css.unwrap_or_else(|| crate::cssom_serialize_fx::clip_path(&cp));
        css = Some(format!("{base} {gb}"));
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
    // Keep a CSS string only when a URL cannot be represented by the
    // typed filter list. Ordinary filters need no serialization here.
    let mut css: Option<Vec<String>> = None;
    for c in components(v) {
        if let Some(request) = crate::url_mod::parse_url_request(c) {
            let parts = css.get_or_insert_with(|| out.iter().map(crate::cssom_serialize::format_filter).collect());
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
        if let Some(parts) = &mut css { parts.push(crate::cssom_serialize::format_filter(&f)); }
        out.push(f);
    }
    (!out.is_empty() || css.is_some()).then(|| (out, css.map(|parts| parts.join(" "))))
}

impl Builder<'_> {
    pub(crate) fn apply_effects(&mut self, id: PropId, v: &[Token]) -> bool {
        let ctx = self.ctx;
        match id {
            PropId::ClipPath => {
                let Some((c, css)) = parse_clip_path_ext(v, &ctx) else { return false };
                self.bx.fx_mut().clip_path = c;
                if css.is_some() || self.bx.ext.is_some() {
                    self.bx.ext.get_or_insert_with(Default::default).set_extra(PropId::ClipPath, css);
                }
            }
            PropId::Filter | PropId::BackdropFilter => {
                let Some((f, css)) = parse_filters_ext(v, &ctx, self.inherited.color) else { return false };
                let has_ds = v.iter().any(|t| matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("drop-shadow")));
                let defer = has_ds && (crate::color_rcs::contains_currentcolor(v) || f.iter().any(|x| matches!(x, Filter::DropShadow { .. })));
                if id == PropId::Filter {
                    self.bx.fx_mut().filter = f;
                    if css.is_some() || defer || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.filter_css = css;
                        ext.set_deferred_color(id, defer.then(|| std::sync::Arc::from(v)));
                    }
                } else {
                    self.bx.fx_mut().backdrop_filter = f;
                    if css.is_some() || defer || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.backdrop_filter_css = css;
                        ext.set_deferred_color(id, defer.then(|| std::sync::Arc::from(v)));
                    }
                }
            }
            PropId::MixBlendMode => {
                let Some(mode) = parse_blend_mode(v) else { return false };
                self.bx.fx_mut().mix_blend_mode = mode;
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn copy_effects(&mut self, id: PropId, sb: &crate::style::BoxStyle, inherit: bool) {
        match id {
            PropId::ClipPath => {
                self.bx.fx_mut().clip_path = sb.fx.clip_path.clone();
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
                    self.bx.fx_mut().filter = sb.fx.filter.clone();
                    let css = sb.ext.as_ref().and_then(|e| e.filter_css.clone());
                    if css.is_some() || self.bx.ext.is_some() {
                        let ext = self.bx.ext.get_or_insert_with(Default::default);
                        ext.filter_css = css;
                        ext.set_deferred_color(id, None);
                    }
                } else {
                    self.bx.fx_mut().backdrop_filter = sb.fx.backdrop_filter.clone();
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
    (!crate::shorthand::is_css_wide(word) && !word.eq_ignore_ascii_case("default")
        && !reserved.iter().any(|k| word.eq_ignore_ascii_case(k))).then_some(word)
}
