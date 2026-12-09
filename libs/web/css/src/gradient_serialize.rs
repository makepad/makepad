#![forbid(unsafe_code)]
//! CSS Images 3 & 4 canonical specified & computed serialization for gradients
//! (`linear-gradient`, `radial-gradient`, `conic-gradient` and their `repeating-`
//! forms) and `cross-fade()`, plus `cross-fade()` parsing.

use crate::bg_parse::{parse_image_inner, parse_position, url_value, BackgroundImage};
use crate::calc::{parse_angle_ctx, parse_angle_percentage, parse_calc, parse_length_percentage, CalcUnit, CalcVal};
use crate::calc_serialize::serialize_math_fn;
use crate::color::ColorCtx;
use crate::color_rcs::{parse_parsed_color, parse_parsed_color_origin, ParsedColor};
use crate::color_serialize::serialize_specified_color;
use crate::cssom_serialize::{format_calc_lp, lp_computed};
use crate::cssom_serialize_fx::position as ser_pos_computed;
use crate::cssom_specified::{ser_lp, ser_position};
use crate::gradient::{strip_interp, Gradient, GradientShape, GradientStopSpec};
use crate::shorthand::ident_in;
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_function, comp_ident, split_commas, split_components, CalcNode, LengthCtx, LengthPercentage};
use makepad_web_types::Color;
use std::sync::Arc;

fn fmt_f32(v: f32) -> String {
    if v == 0.0 { "0".to_owned() } else { format!("{v}") }
}

fn clamp_non_neg_lp(lp: LengthPercentage) -> LengthPercentage {
    match lp {
        LengthPercentage::Px(v) => LengthPercentage::Px(v.max(0.0)),
        LengthPercentage::Percent(v) => LengthPercentage::Percent(v.max(0.0)),
        LengthPercentage::Calc(n) => LengthPercentage::Calc(Arc::new(CalcNode::Max(vec![
            (*n).clone(),
            CalcNode::Value { px: 0.0, percent: 0.0 },
        ]))),
    }
}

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
        let comps = split_components(args);
        if comps.first().is_some_and(|w| comp_ident(w).is_some_and(|s| s.eq_ignore_ascii_case("from"))) {
            return false;
        }
    }
    true
}

fn format_interp(interp: Option<(String, Option<String>)>, all_legacy: bool) -> String {
    let Some((mut space, hue)) = interp else { return String::new() };
    if space == "xyz" {
        space = "xyz-d65".to_owned();
    }
    let hue = hue.filter(|h| h != "shorter");
    let default_space = if all_legacy { "srgb" } else { "oklab" };
    if hue.is_none() && space == default_space {
        return String::new();
    }
    match hue {
        Some(h) => format!("in {space} {h} hue"),
        None => format!("in {space}"),
    }
}

fn canonical_linear_to(sides: &[&[Token]]) -> Option<(String, bool)> {
    let (mut h, mut v) = (None::<&str>, None::<&str>);
    if !(1..=2).contains(&sides.len()) {
        return None;
    }
    for s in sides {
        match comp_ident(s)?.to_ascii_lowercase().as_str() {
            "left" if h.is_none() => h = Some("left"),
            "right" if h.is_none() => h = Some("right"),
            "top" if v.is_none() => v = Some("top"),
            "bottom" if v.is_none() => v = Some("bottom"),
            _ => return None,
        }
    }
    match (h, v) {
        (None, Some("bottom")) => Some((String::new(), false)),
        (None, Some("top")) => Some(("to top".to_owned(), false)),
        (Some(hx), None) => Some((format!("to {hx}"), false)),
        (Some(hx), Some(vy)) => Some((format!("to {hx} {vy}"), true)),
        _ => None,
    }
}

/// A color in a computed image, with whether it is a legacy color: resolved, or,
/// with `keep_current`, as specified with its scheme branch picked when that
/// keeps a `currentcolor`, so the element that reads the image resolves it.
pub(crate) fn image_color(
    tok: &[Token],
    cc: ColorCtx,
    current_origin: Option<ParsedColor>,
    keep_current: bool,
) -> Option<(String, bool)> {
    let pc = parse_parsed_color_origin(tok, cc, current_origin)?;
    let kept = keep_current.then(|| crate::props_ext::picked_current_color(tok, cc.dark_mode)).flatten();
    Some((kept.unwrap_or_else(|| pc.serialize_computed()), pc.is_legacy))
}

fn serialize_gradient_impl(
    lname: &str,
    args: &[Token],
    ctx: &LengthCtx,
    cc: ColorCtx,
    current_origin: Option<ParsedColor>,
    computed: bool,
    keep_current: bool,
) -> Option<String> {
    let kind = lname.strip_prefix("repeating-").unwrap_or(lname);
    if !matches!(kind, "linear-gradient" | "radial-gradient" | "conic-gradient") {
        return None;
    }
    let parts = split_commas(args);
    let first = split_components(*parts.first()?);
    let (rest, interp) = strip_interp(&first)?;
    let had_interp = interp.is_some();

    let (prelude_shape, start) = match kind {
        "linear-gradient" => {
            if let [a] = rest.as_slice() {
                let is_ang = parse_angle_ctx(a, ctx).filter(|_| !matches!(a, [Token::Number { .. }]) || parts.len() > 1);
                if let Some(deg) = is_ang {
                    let s = if computed {
                        if (deg - 180.0).abs() < 1e-6 { String::new() } else { format!("{}deg", fmt_f32(deg)) }
                    } else {
                        ser_angle_spec(a)?
                    };
                    (s, 1)
                } else if had_interp {
                    return None;
                } else {
                    (String::new(), 0)
                }
            } else if rest.first().is_some_and(|c| ident_in(c, &["to"])) {
                let (to_s, is_corner) = canonical_linear_to(&rest[1..])?;
                let s = if computed && !is_corner {
                    match to_s.as_str() {
                        "" => String::new(),
                        "to top" => "0deg".to_owned(),
                        "to right" => "90deg".to_owned(),
                        "to left" => "270deg".to_owned(),
                        other => other.to_owned(),
                    }
                } else {
                    to_s
                };
                (s, 1)
            } else if had_interp {
                if !rest.is_empty() { return None; }
                (String::new(), 1)
            } else {
                (String::new(), 0)
            }
        }
        "radial-gradient" => {
            let starts_color = !had_interp && rest.first().is_some_and(|c| parse_parsed_color_origin(c, cc, current_origin).is_some());
            if starts_color {
                (String::new(), 0)
            } else if had_interp && rest.is_empty() {
                (String::new(), 1)
            } else {
                let at_idx = rest.iter().position(|c| ident_in(c, &["at"]));
                let (cfg, pos_comps) = match at_idx {
                    Some(i) => (&rest[..i], Some(&rest[i + 1..])),
                    None => (rest.as_slice(), None),
                };
                let (mut circle, mut ext_kw, mut lengths) = (None::<bool>, None::<&'static str>, Vec::new());
                for c in cfg {
                    let w = comp_ident(c).map(str::to_ascii_lowercase);
                    match w.as_deref() {
                        Some("circle") if circle.is_none() => circle = Some(true),
                        Some("ellipse") if circle.is_none() => circle = Some(false),
                        Some("closest-side") if ext_kw.is_none() && lengths.is_empty() => ext_kw = Some("closest-side"),
                        Some("farthest-side") if ext_kw.is_none() && lengths.is_empty() => ext_kw = Some("farthest-side"),
                        Some("closest-corner") if ext_kw.is_none() && lengths.is_empty() => ext_kw = Some("closest-corner"),
                        Some("farthest-corner") if ext_kw.is_none() && lengths.is_empty() => ext_kw = Some("farthest-corner"),
                        _ if ext_kw.is_none() => {
                            if matches!(c, [Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0) {
                                return None;
                            }
                            let lp = parse_length_percentage(c, ctx)?;
                            let s = if computed { lp_computed(&clamp_non_neg_lp(lp)) } else { ser_lp(c)? };
                            lengths.push(s);
                        }
                        _ => return None,
                    }
                }
                if cfg.is_empty() && pos_comps.is_none() {
                    return None;
                }
                let shape_part = match (circle, lengths.as_slice()) {
                    (Some(true), []) => match ext_kw {
                        None | Some("farthest-corner") => "circle".to_owned(),
                        Some(k) => format!("circle {k}"),
                    },
                    (None | Some(false), []) => match ext_kw {
                        None | Some("farthest-corner") => String::new(),
                        Some(k) => k.to_owned(),
                    },
                    (None | Some(true), [r]) => r.clone(),
                    (None | Some(false), [rx, ry]) => format!("{rx} {ry}"),
                    _ => return None,
                };
                let pos_part = if let Some(pc) = pos_comps {
                    if computed {
                        let p = parse_position(pc, ctx, false)?;
                        let ps = ser_pos_computed(&p);
                        if ps == "50% 50%" { String::new() } else { format!("at {ps}") }
                    } else {
                        let ps = ser_position(pc, false)?;
                        if ps == "center center" { String::new() } else { format!("at {ps}") }
                    }
                } else {
                    String::new()
                };
                let joined = [shape_part, pos_part].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
                (joined, 1)
            }
        }
        "conic-gradient" => {
            let starts_prelude = rest.first().is_some_and(|c| ident_in(c, &["from", "at"]));
            if !had_interp && !starts_prelude {
                (String::new(), 0)
            } else if had_interp && rest.is_empty() {
                (String::new(), 1)
            } else {
                let at_idx = rest.iter().position(|c| ident_in(c, &["at"]));
                let (cfg, pos_comps) = match at_idx {
                    Some(i) => (&rest[..i], Some(&rest[i + 1..])),
                    None => (rest.as_slice(), None),
                };
                let from_part = match cfg {
                    [] => String::new(),
                    [from_kw, ang] if ident_in(from_kw, &["from"]) => {
                        let deg = parse_angle_ctx(ang, ctx)?;
                        if computed {
                            if deg == 0.0 { String::new() } else { format!("from {}deg", fmt_f32(deg)) }
                        } else {
                            let s = ser_angle_spec(ang)?;
                            if s == "0deg" { String::new() } else { format!("from {s}") }
                        }
                    }
                    _ => return None,
                };
                let pos_part = if let Some(pc) = pos_comps {
                    if computed {
                        let p = parse_position(pc, ctx, false)?;
                        let ps = ser_pos_computed(&p);
                        if ps == "50% 50%" { String::new() } else { format!("at {ps}") }
                    } else {
                        let ps = ser_position(pc, false)?;
                        if ps == "center center" { String::new() } else { format!("at {ps}") }
                    }
                } else {
                    String::new()
                };
                let joined = [from_part, pos_part].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
                (joined, 1)
            }
        }
        _ => return None,
    };

    let conic = kind == "conic-gradient";
    let stop_parts = parts.get(start..)?;
    if stop_parts.is_empty() {
        return None;
    }
    let mut out_stops = Vec::with_capacity(stop_parts.len());
    let mut all_legacy = true;
    let mut pending_hint = false;
    let mut has_stop = false;
    let ser_pos = |tok: &[Token]| -> Option<String> {
        if computed {
            if conic { ser_conic_pos_computed(tok, ctx) } else { Some(lp_computed(&parse_length_percentage(tok, ctx)?)) }
        } else if conic {
            ser_conic_pos_spec(tok)
        } else {
            ser_lp(tok)
        }
    };

    for part in stop_parts {
        let comps = split_components(part);
        if let [h] = comps.as_slice() {
            if let Some(hs) = ser_pos(h) {
                if !has_stop || pending_hint {
                    return None;
                }
                pending_hint = true;
                out_stops.push(hs);
                continue;
            }
        }
        let [col_tok, pos_toks @ ..] = comps.as_slice() else { return None };
        if pos_toks.len() > 2 {
            return None;
        }
        let col_s = if computed {
            let (color, legacy) = image_color(col_tok, cc, current_origin, keep_current)?;
            all_legacy &= legacy;
            color
        } else {
            all_legacy &= is_legacy_color_tokens(col_tok);
            serialize_specified_color(col_tok)?
        };
        let mut item = col_s;
        for p in pos_toks {
            item.push(' ');
            item.push_str(&ser_pos(p)?);
        }
        pending_hint = false;
        has_stop = true;
        out_stops.push(item);
    }
    if !has_stop || pending_hint {
        return None;
    }
    let interp_part = format_interp(interp, all_legacy);
    let prelude = [prelude_shape, interp_part].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    if prelude.is_empty() {
        Some(format!("{lname}({})", out_stops.join(", ")))
    } else {
        Some(format!("{lname}({prelude}, {})", out_stops.join(", ")))
    }
}

pub(crate) fn serialize_gradient_specified(lname: &str, args: &[Token]) -> Option<String> {
    serialize_gradient_impl(
        lname,
        args,
        &LengthCtx::default(),
        ColorCtx { current: Color::BLACK, dark_mode: false },
        None,
        false,
        false,
    )
}

pub(crate) fn serialize_gradient_computed(
    lname: &str,
    args: &[Token],
    ctx: &LengthCtx,
    cc: ColorCtx,
    current_origin: Option<ParsedColor>,
    keep_current: bool,
) -> Option<String> {
    serialize_gradient_impl(lname, args, ctx, cc, current_origin, true, keep_current)
}

/// Parses a `cross-fade()` percentage: literal `<percentage [0,100]>` or pure-percentage math function.
fn parse_cf_pct(tok: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match tok {
        [Token::Percentage(p)] => (0.0..=100.0).contains(p).then_some(*p),
        [Token::Function(_), ..] => match parse_calc(tok, ctx)? {
            CalcVal::Lin { pct, unit: CalcUnit::Percent, .. } => Some(pct.clamp(0.0, 100.0)),
            CalcVal::Node(n, CalcUnit::Percent, _) => Some(n.resolve(100.0).clamp(0.0, 100.0)),
            _ => None,
        },
        _ => None,
    }
}

fn ser_cf_pct(tok: &[Token], ctx: &LengthCtx, computed: bool) -> Option<String> {
    let v = parse_cf_pct(tok, ctx)?;
    if computed {
        Some(format!("{}%", fmt_f32(v)))
    } else if let [Token::Percentage(p)] = tok {
        Some(format!("{}%", fmt_f32(*p)))
    } else {
        serialize_math_fn(tok)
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

pub(crate) fn parse_cross_fade(
    args: &[Token],
    ctx: &LengthCtx,
    cc: ColorCtx,
    allow_set: bool,
    depth: usize,
) -> Option<CrossFade> {
    if depth >= MAX_CF_DEPTH { return None; }
    let mut items = Vec::new();
    for part in split_commas(args) {
        let comps = split_components(part);
        let (image, pct) = match comps.as_slice() {
            [image] => (*image, None),
            [a, b] => match parse_cf_pct(a, ctx) {
                Some(pct) => (*b, Some(pct)),
                None => (*a, Some(parse_cf_pct(b, ctx)?)),
            },
            _ => return None,
        };
        let source = if let Some((_, inner)) = comp_function(image).filter(|(n, _)| n.eq_ignore_ascii_case("cross-fade")) {
            CrossFadeSource::Nested(Box::new(parse_cross_fade(inner, ctx, cc, allow_set, depth + 1)?))
        } else if let Some(image) = parse_image_inner(image, ctx, cc, false, allow_set) {
            CrossFadeSource::Image(image)
        } else {
            let color = parse_parsed_color(image, cc)?.rgba();
            CrossFadeSource::Image(BackgroundImage::Gradient(Gradient {
                shape: GradientShape::Linear { angle_deg: 180.0 },
                repeating: false,
                stops: vec![GradientStopSpec { color, pos: None, hint: None }],
            }))
        };
        items.push(CrossFadeItem { pct, source });
    }
    (!items.is_empty()).then_some(CrossFade { items })
}

/// Canonical specified or computed CSSOM serialization of `cross-fade(<cf-image>#)`.
pub(crate) fn serialize_cross_fade(
    args: &[Token],
    ctx: &LengthCtx,
    cc: ColorCtx,
    current_origin: Option<ParsedColor>,
    computed: bool,
    keep_current: bool,
) -> Option<String> {
    serialize_cross_fade_depth(args, ctx, cc, current_origin, computed, keep_current, 0)
}

fn serialize_cross_fade_depth(
    args: &[Token],
    ctx: &LengthCtx,
    cc: ColorCtx,
    current_origin: Option<ParsedColor>,
    computed: bool,
    keep_current: bool,
    depth: usize,
) -> Option<String> {
    if depth >= MAX_CF_DEPTH {
        return None;
    }
    let parts = split_commas(args);
    if parts.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        let comps = split_components(part);
        let (item_tok, pct_s) = match comps.as_slice() {
            [a] => (*a, None),
            [a, b] => {
                if let Some(ps) = ser_cf_pct(a, ctx, computed) {
                    (*b, Some(ps))
                } else if let Some(ps) = ser_cf_pct(b, ctx, computed) {
                    (*a, Some(ps))
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        let item_s = serialize_cf_item(item_tok, ctx, cc, current_origin, computed, keep_current, depth + 1)?;
        out.push(match pct_s {
            Some(ps) => format!("{item_s} {ps}"),
            None => item_s,
        });
    }
    Some(format!("cross-fade({})", out.join(", ")))
}

fn serialize_cf_item(
    tok: &[Token],
    ctx: &LengthCtx,
    cc: ColorCtx,
    current_origin: Option<ParsedColor>,
    computed: bool,
    keep_current: bool,
    depth: usize,
) -> Option<String> {
    if let Some(u) = url_value(tok) {
        return Some(format!("url({})", serialize(&[Token::String(u.to_owned())])));
    }
    if let Some((name, fargs)) = comp_function(tok) {
        let ln = name.to_ascii_lowercase();
        if ln == "cross-fade" {
            return serialize_cross_fade_depth(fargs, ctx, cc, current_origin, computed, keep_current, depth);
        }
        if ln.ends_with("-gradient") {
            return serialize_gradient_impl(&ln, fargs, ctx, cc, current_origin, computed, keep_current);
        }
        if matches!(ln.as_str(), "image-set" | "-webkit-image-set") {
            return crate::extra_props::serialize_image_set(fargs, ctx, cc, computed, keep_current);
        }
        if ln == "image" {
            return if computed {
                crate::extra_props::serialize_image_fn_computed(fargs, ctx, cc, keep_current)
            } else {
                crate::cssom_specified_fx::ser_image_list(tok)
            };
        }
    }
    if computed {
        if let Some((color, _)) = image_color(tok, cc, current_origin, keep_current) {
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
