#![forbid(unsafe_code)]
//! CSS Images 3 & 4 canonical specified & computed serialization for gradients
//! (`linear-gradient`, `radial-gradient`, `conic-gradient` and their `repeating-`
//! forms) and `cross-fade()`, plus `cross-fade()` parsing.

use crate::bg_parse::{parse_image_inner, parse_position, BackgroundImage};
use crate::calc::{parse_angle_percentage, parse_length_percentage, parse_percentage};
use crate::calc_serialize::serialize_math_fn;
use crate::color::ColorCtx;
use crate::color_rcs::parse_parsed_color;
use crate::color_serialize::serialize_specified_color;
use crate::cssom_serialize::{format_calc_lp, lp_computed};
use crate::cssom_serialize_fx::position as ser_pos_computed;
use crate::cssom_specified::{fmt_f32, ser_lp, ser_position};
use crate::gradient::{
    centered_prelude, conic_angle, linear_direction, radial_size, strip_interp, visit_stops,
    LinearDirection, RadialExtent, RadialSize, Stop,
};
use crate::shorthand::ident_in;
use crate::tokenizer::Token;
use crate::values::{comp_function, components, comma_items, split_commas, LengthCtx, LengthPercentage};
use makepad_web_types::Color;

fn ser_angle_spec(c: &[Token]) -> Option<String> {
    if let Some(s) = serialize_math_fn(c) {
        return Some(s);
    }
    match c {
        [Token::Number { value, .. }] if *value == 0.0 => Some("0deg".to_owned()),
        [Token::Dimension { value, unit, .. }] if matches!(unit.to_ascii_lowercase().as_str(), "deg" | "rad" | "grad" | "turn") => {
            Some(format!("{}{}", fmt_f32(*value), unit.to_ascii_lowercase()))
        }
        _ => None,
    }
}

fn ser_conic_pos_spec(c: &[Token]) -> Option<String> {
    if let Some(s) = serialize_math_fn(c) {
        return Some(s);
    }
    match c {
        [Token::Percentage(p)] => Some(format!("{}%", fmt_f32(*p))),
        other => ser_angle_spec(other),
    }
}

fn ser_conic_pos_computed(c: &[Token], ctx: &LengthCtx) -> Option<String> {
    match parse_angle_percentage(c, ctx)? {
        LengthPercentage::Px(deg) => Some(format!("{}deg", fmt_f32(deg))),
        LengthPercentage::Percent(p) => Some(format!("{}%", fmt_f32(p))),
        LengthPercentage::Calc(n) => Some(format_calc_lp(&n).replace("px", "deg")),
    }
}

fn is_legacy_color_tokens(tok: &[Token]) -> bool {
    let cc = ColorCtx { current: Color::BLACK, dark_mode: false };
    if let Some(pc) = parse_parsed_color(tok, cc) {
        return pc.is_legacy;
    }
    if let Some((name, args)) = comp_function(tok) {
        let ln = name.to_ascii_lowercase();
        if matches!(ln.as_str(), "color" | "lab" | "lch" | "oklab" | "oklch" | "color-mix" | "alpha") {
            return false;
        }
        if components(args).next().is_some_and(|c| ident_in(c, &["from"])) {
            return false;
        }
    }
    true
}

/// A color in a computed image, with whether it is a legacy color: resolved, or,
/// with `keep_current`, as specified with its scheme branch picked when that
/// keeps a `currentcolor`, so the element that reads the image resolves it.
pub(crate) fn image_color(
    tok: &[Token],
    cc: ColorCtx,
    keep_current: bool,
) -> Option<(String, bool)> {
    let pc = parse_parsed_color(tok, cc)?;
    let kept = keep_current.then(|| crate::props_ext::picked_current_color(tok, cc.dark_mode)).flatten();
    Some((kept.unwrap_or_else(|| pc.serialize_computed()), pc.is_legacy))
}

/// Context carried through nested images. Specified values keep their units,
/// computed values resolve lengths and optionally defer currentcolor.
pub(crate) struct ImageCss {
    ctx: LengthCtx,
    cc: ColorCtx,
    computed: bool,
    keep_current: bool,
}

impl ImageCss {
    pub(crate) fn specified() -> Self {
        let cc = ColorCtx { current: Color::BLACK, dark_mode: false };
        Self { ctx: LengthCtx::default(), cc, computed: false, keep_current: false }
    }

    pub(crate) fn computed(ctx: &LengthCtx, cc: ColorCtx, keep_current: bool) -> Self {
        Self { ctx: *ctx, cc, computed: true, keep_current }
    }

    pub(crate) fn handles(name: &str) -> bool {
        matches!(name, "cross-fade" | "image-set" | "-webkit-image-set" | "image") || name.ends_with("-gradient")
    }

    pub(crate) fn function(&self, name: &str, args: &[Token], depth: usize) -> Option<String> {
        match name {
            "image-set" | "-webkit-image-set" => {
                crate::extra_props::serialize_image_set(args, &self.ctx, self.cc, self.computed, self.keep_current)
            }
            "image" if self.computed => {
                crate::extra_props::serialize_image_fn_computed(args, &self.ctx, self.cc, self.keep_current)
            }
            "image" => Some(crate::cssom_specified_fx::ser_image_fn(args)),
            "cross-fade" => serialize_cross_fade(args, self, depth),
            _ => serialize_gradient(name, args, self),
        }
    }
}

fn serialize_gradient(lname: &str, args: &[Token], css: &ImageCss) -> Option<String> {
    let ImageCss { ref ctx, cc, computed, keep_current } = *css;
    let kind = lname.strip_prefix("repeating-").unwrap_or(lname);
    if !matches!(kind, "linear-gradient" | "radial-gradient" | "conic-gradient") {
        return None;
    }
    let parts = split_commas(args);
    let (rest, interp) = strip_interp(parts.first()?)?;
    let conic = kind == "conic-gradient";
    let (prelude_shape, start) = if kind == "linear-gradient" {
        let (direction, start) = linear_direction(&rest, interp, parts.len(), ctx)?;
        let text = match direction {
            LinearDirection::Corner(corner) => corner.css().to_owned(),
            LinearDirection::Side(keyword, _) if !computed => keyword.to_owned(),
            LinearDirection::Angle(token, _) if !computed => ser_angle_spec(token)?,
            LinearDirection::Side(_, deg) | LinearDirection::Angle(_, deg) => {
                if (deg - 180.0).abs() < 1e-6 { String::new() } else { format!("{}deg", fmt_f32(deg)) }
            }
        };
        (text, start)
    } else {
        let (config, position, start) = centered_prelude(&rest, conic, interp, cc)?;
        let mut shape = if conic {
            match conic_angle(config, ctx)? {
                None => String::new(),
                Some((_, deg)) if computed && deg == 0.0 => String::new(),
                Some((_, deg)) if computed => format!("from {}deg", crate::cssom_serialize::num(deg)),
                Some((token, _)) => {
                    let s = ser_angle_spec(token)?;
                    if s == "0deg" { String::new() } else { format!("from {s}") }
                }
            }
        } else {
            let size = radial_size(config, ctx, |token, lp| {
                if computed { Some(lp_computed(&crate::cascade::non_negative(lp))) } else { ser_lp(token) }
            })?;
            match size {
                RadialSize::Extent { circle, keyword } => {
                    let mut text = if circle { "circle".to_owned() } else { String::new() };
                    if keyword != RadialExtent::FarthestCorner {
                        if circle { text.push(' '); }
                        text.push_str(&crate::cssom_serialize::keyword(keyword));
                    }
                    text
                }
                RadialSize::Circle(r) => r,
                RadialSize::Ellipse(rx, ry) => format!("{rx} {ry}"),
            }
        };
        if let Some(pos) = position {
            let (text, center) = if computed {
                (ser_pos_computed(&parse_position(pos, ctx, false)?), "50% 50%")
            } else {
                (ser_position(pos, false)?, "center center")
            };
            if text != center {
                if !shape.is_empty() { shape.push(' '); }
                shape.push_str("at ");
                shape.push_str(&text);
            }
        }
        (shape, start)
    };

    let ser_pos = |tok: &[Token]| -> Option<String> {
        if computed {
            if conic { ser_conic_pos_computed(tok, ctx) } else { Some(lp_computed(&parse_length_percentage(tok, ctx)?)) }
        } else if conic {
            ser_conic_pos_spec(tok)
        } else {
            ser_lp(tok)
        }
    };

    let mut all_legacy = true;
    let color = |tok: &[Token]| {
        if computed {
            let (color, legacy) = image_color(tok, cc, keep_current)?;
            all_legacy &= legacy;
            Some(color)
        } else {
            all_legacy &= is_legacy_color_tokens(tok);
            serialize_specified_color(tok)
        }
    };
    let mut out_stops = Vec::with_capacity(parts.len() - start);
    visit_stops(&parts[start..], color, ser_pos, |stop| {
        out_stops.push(match stop {
            Stop::Hint(value) => value,
            Stop::Color(mut color, first, second) => {
                for pos in first.into_iter().chain(second) {
                    color.push(' ');
                    color.push_str(&pos);
                }
                color
            }
        });
    })?;
    let default_space = if all_legacy { "srgb" } else { "oklab" };
    let interp_part = interp.map(|m| m.css(default_space)).unwrap_or_default();
    let prelude = [prelude_shape, interp_part].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    if prelude.is_empty() {
        Some(format!("{lname}({})", out_stops.join(", ")))
    } else {
        Some(format!("{lname}({prelude}, {})", out_stops.join(", ")))
    }
}

/// Parses a `cross-fade()` percentage: literal `<percentage [0,100]>` or pure-percentage math function.
fn parse_cf_pct(tok: &[Token], ctx: &LengthCtx) -> Option<f32> {
    let value = parse_percentage(tok, ctx)?;
    if matches!(tok, [Token::Percentage(_)]) {
        (0.0..=100.0).contains(&value).then_some(value)
    } else {
        Some(value.clamp(0.0, 100.0))
    }
}

const MAX_CF_DEPTH: usize = 8;

/// A computed image or a recursively nested image blend.
#[derive(Clone, Debug, PartialEq)]
pub enum CrossFadeSource {
    Image(BackgroundImage),
    Nested(Box<CrossFade>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CrossFadeItem {
    /// Computed percentage before weight normalization. Omission is significant.
    pub pct: Option<f32>,
    pub source: CrossFadeSource,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CrossFade {
    pub items: Vec<CrossFadeItem>,
}

impl CrossFade {
    pub(crate) fn fallback(&self) -> &BackgroundImage {
        match &self.items[0].source {
            CrossFadeSource::Image(image) => image,
            CrossFadeSource::Nested(blend) => blend.fallback(),
        }
    }
}

/// A cross-fade item can have one weight before or after its image.
fn cross_fade_items<T, W>(
    args: &[Token],
    depth: usize,
    percentage: impl Fn(&[Token]) -> Option<W>,
    item: impl Fn(&[Token], Option<W>) -> Option<T>,
) -> Option<Vec<T>> {
    if depth >= MAX_CF_DEPTH { return None; }
    comma_items(args).map(|part| {
        let mut comps = components(part);
        let first = comps.next()?;
        let Some(second) = comps.next() else { return item(first, None) };
        if comps.next().is_some() { return None; }
        match percentage(first) {
            Some(pct) => item(second, Some(pct)),
            None => item(first, Some(percentage(second)?)),
        }
    }).collect()
}

pub(crate) fn parse_cross_fade(
    args: &[Token],
    ctx: &LengthCtx,
    cc: ColorCtx,
    allow_set: bool,
    depth: usize,
) -> Option<CrossFade> {
    let items = cross_fade_items(args, depth, |p| parse_cf_pct(p, ctx), |image, pct| {
        let source = if let Some((_, inner)) = comp_function(image).filter(|(n, _)| n.eq_ignore_ascii_case("cross-fade")) {
            CrossFadeSource::Nested(Box::new(parse_cross_fade(inner, ctx, cc, allow_set, depth + 1)?))
        } else if let Some(image) = parse_image_inner(image, ctx, cc, false, allow_set) {
            CrossFadeSource::Image(image)
        } else {
            let color = parse_parsed_color(image, cc)?.rgba();
            CrossFadeSource::Image(crate::bg_parse::solid_image(color))
        };
        Some(CrossFadeItem { pct, source })
    })?;
    Some(CrossFade { items })
}

/// Canonical specified or computed serialization of an image blend.
fn serialize_cross_fade(args: &[Token], css: &ImageCss, depth: usize) -> Option<String> {
    let percentage = |tok: &[Token]| {
        let value = parse_cf_pct(tok, &css.ctx)?;
        if css.computed || matches!(tok, [Token::Percentage(_)]) {
            Some(format!("{}%", fmt_f32(value)))
        } else {
            serialize_math_fn(tok)
        }
    };
    let items = cross_fade_items(args, depth, percentage, |tok, pct| {
        let mut text = serialize_cf_item(tok, css, depth + 1)?;
        if let Some(p) = pct {
            text.push(' ');
            text.push_str(&p);
        }
        Some(text)
    })?;
    Some(format!("cross-fade({})", items.join(", ")))
}

fn serialize_cf_item(tok: &[Token], css: &ImageCss, depth: usize) -> Option<String> {
    let ImageCss { ref ctx, cc, computed, keep_current } = *css;
    if let Some(url) = crate::url_mod::plain_url_css(tok) {
        return Some(url);
    }
    if let Some((name, fargs)) = comp_function(tok) {
        let ln = name.to_ascii_lowercase();
        if ImageCss::handles(&ln) {
            return css.function(&ln, fargs, depth);
        }
    }
    if computed {
        if let Some((color, _)) = image_color(tok, cc, keep_current) {
            return Some(color);
        }
        // An image-valued `light-dark()` or `filter()` keeps `currentcolor` stops for the reader.
        if comp_function(tok).is_some_and(|(n, _)| n.eq_ignore_ascii_case("light-dark") || n.eq_ignore_ascii_case("filter")) {
            return crate::extra_props::serialize_image_layer_computed(tok, ctx, cc, false, keep_current);
        }
        let img = parse_image_inner(tok, ctx, cc, false, true)?;
        Some(crate::cssom_serialize::image(&img))
    } else if let Some(c) = serialize_specified_color(tok) {
        Some(c)
    } else {
        crate::cssom_specified_fx::ser_image_list(tok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::tokenize;

    #[test]
    fn cross_fade_weights_nested_images_and_errors() {
        let css = ImageCss::specified();
        let args = tokenize("20% red, image(blue) 10%, cross-fade(white, black)");
        let blend = parse_cross_fade(&args, &css.ctx, css.cc, true, 0).unwrap();
        assert_eq!(blend.items[0].pct, Some(20.0));
        assert_eq!(blend.items[1].pct, Some(10.0));
        assert_eq!(blend.items[2].pct, None);
        assert!(matches!(blend.items[2].source, CrossFadeSource::Nested(_)));
        assert_eq!(css.function("cross-fade", &args, 0).unwrap(),
            "cross-fade(red 20%, image(blue) 10%, cross-fade(white, black))");
        for invalid in ["", "101% red", "red 10% 20%", "red, ", "white, cross-fade()"] {
            let args = tokenize(invalid);
            assert!(parse_cross_fade(&args, &css.ctx, css.cc, true, 0).is_none());
            assert!(css.function("cross-fade", &args, 0).is_none());
        }
    }
}
