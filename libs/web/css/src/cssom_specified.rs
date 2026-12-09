//! CSSOM specified-value canonical serialization for `CSSStyleDeclaration`
//! (`get_inline_property`). Handles canonical unit/keyword/order normalization
//! across sizing, inset/margin/padding, display, flex, overflow, backgrounds,
//! images, masking, transforms, grid, text, and filter-effects properties.
#![forbid(unsafe_code)]

use crate::calc_serialize::{canonicalize_math_in_tokens, serialize_math_fn};
use crate::color_serialize::serialize_specified_color;
use crate::cssom::css_escape;
use crate::cssom_serialize::sides;
use crate::shorthand::{ident_in, trim};
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_function, comp_ident, split_commas, split_components};

/// Canonical specified-value serialization for property `canon` (already lowercased
/// and aliased via `canonical_property`), returning `None` to fall back to raw token serialization.
pub(crate) fn serialize_specified_property(canon: &str, toks: &[Token]) -> Option<String> {
    if toks.is_empty() {
        return None;
    }
    if let Some(w) = comp_ident(toks) {
        let lower = w.to_ascii_lowercase();
        if matches!(lower.as_str(), "inherit" | "initial" | "unset" | "revert" | "revert-layer" | "revert-rule") {
            return Some(lower);
        }
    }
    if crate::attr::contains_subst(toks) {
        return None;
    }
    if matches!(trim(toks).first(), Some(Token::Function(n)) if n.eq_ignore_ascii_case("calc-size")) {
        let id = crate::prop_id::PropId::from_name(canon)?;
        return crate::sizing_ext::CalcSizeExpr::serialize(id, toks, None);
    }
    match canon {
        "color" | "background-color" | "border-top-color" | "border-right-color"
        | "border-bottom-color" | "border-left-color" | "outline-color"
        | "text-decoration-color" | "caret-color" | "accent-color" => {
            serialize_specified_color(toks)
        }
        "opacity" => ser_num_or_pct_as_num(toks),
        "display" => crate::layout_props::canonical_display_css(toks).map(str::to_owned),
        "flex-grow" | "flex-shrink" => ser_number(toks),
        "flex" => ser_flex(toks),
        "flex-wrap" => ser_flex_wrap(toks),
        "flex-flow" => ser_flex_flow(toks),
        "overflow" | "overflow-inline" | "overflow-block" => ser_overflow(toks),
        "aspect-ratio" => ser_aspect_ratio(toks),
        "width" | "height" | "min-width" | "min-height" | "max-width" | "max-height"
        | "top" | "right" | "bottom" | "left"
        | "margin-top" | "margin-right" | "margin-bottom" | "margin-left"
        | "padding-top" | "padding-right" | "padding-bottom" | "padding-left"
        | "letter-spacing" | "word-spacing" | "flex-basis"
        | "outline-width" | "outline-offset" | "row-gap" | "column-gap"
        | "border-top-width" | "border-right-width" | "border-bottom-width" | "border-left-width"
        | "text-decoration-thickness" | "text-underline-offset" => ser_single_lp_or_kw(toks),
        "inset" | "margin" | "padding" => ser_four_sides(toks),
        "inset-inline" | "inset-block" | "margin-inline" | "margin-block"
        | "padding-inline" | "padding-block" | "gap" | "border-spacing"
        | "size" | "min-size" | "max-size" => ser_two_sides(toks),
        "background-repeat" | "mask-repeat" => ser_repeat_list(toks),
        "background-size" | "mask-size" => ser_bg_size_list(toks),
        "background-position" => ser_position_list(toks, true),
        "background-position-x" | "background-position-y" => crate::cssom_specified_fx::ser_position_axis(toks),
        "mask-position" => ser_position_list(toks, false),
        "object-position" => ser_position(&split_components(toks), false),
        "background-clip" => ser_bg_clip(toks),
        "object-fit" => ser_object_fit(toks),
        "box-shadow" => ser_box_shadow(toks),
        "translate" => ser_translate(toks),
        "rotate" => ser_rotate(toks),
        "scale" => ser_scale(toks),
        "transform-origin" => ser_transform_origin(toks),
        "transform" => ser_transform_list(toks),
        "filter" | "backdrop-filter" => ser_filter_list(toks),
        "grid-auto-flow" => ser_grid_auto_flow(toks),
        "grid-column-start" | "grid-column-end" | "grid-row-start" | "grid-row-end" => ser_grid_line(toks),
        "grid-column" | "grid-row" => ser_grid_pair(toks),
        "grid-area" => ser_grid_area(toks),
        "grid-template-areas" => ser_grid_template_areas(toks),
        "grid-template-columns" | "grid-template-rows" | "grid-auto-columns" | "grid-auto-rows" => {
            ser_grid_template_tracks(toks)
        }
        "grid-template" | "grid" | "grid-lanes" => crate::grid_shorthand::serialize_grid_shorthand(canon, toks),
        "align-content" | "justify-content" | "align-items" | "justify-items"
        | "align-self" | "justify-self" | "place-content" | "place-items" | "place-self" => {
            crate::align::serialize_specified_align(canon, toks)
        }
        "text-overflow" => {
            let (kind, string, pair) = crate::text_props::text_overflow(toks)?;
            pair.or_else(|| string.map(|s| serialize(&[Token::String(s)])))
                .or_else(|| Some(if kind == crate::TextOverflow::Clip { "clip" } else { "ellipsis" }.to_owned()))
        }
        "text-indent" => ser_text_indent(toks),
        "line-clamp" => crate::overflow_props::serialize_specified_line_clamp(toks),
        "text-transform" => ser_text_transform(toks),
        "background-image" | "mask-image" => crate::cssom_specified_fx::ser_image_list(toks),
        "clip-path" => crate::cssom_specified_fx::ser_clip_path(toks),
        other => crate::extra_props::serialize_specified_extra(other, toks),
    }
}

pub(crate) fn fmt_f64(v: f64) -> String {
    if v.is_nan() { return "NaN".to_owned(); }
    if v == f64::INFINITY { return "infinity".to_owned(); }
    if v == f64::NEG_INFINITY { return "-infinity".to_owned(); }
    if v == 0.0 { return "0".to_owned(); }
    let vf = v as f32;
    if vf.is_finite() && (v.abs() >= 1e-6 && v.abs() <= 1e15) {
        if vf == 0.0 { "0".to_owned() } else { format!("{vf}") }
    } else {
        format!("{v}")
    }
}

fn fmt_f32(v: f32) -> String {
    if v == 0.0 { "0".to_owned() } else { format!("{v}") }
}

fn clean_f64(v: f32) -> f64 {
    if v.is_finite() { format!("{v}").parse::<f64>().unwrap_or(f64::from(v)) } else { f64::from(v) }
}

fn ser_number(c: &[Token]) -> Option<String> {
    if let Some(s) = serialize_math_fn(c) { return Some(s); }
    match c {
        [Token::Number { value, .. }] => Some(fmt_f32(*value)),
        _ => None,
    }
}

fn ser_num_or_pct_as_num(c: &[Token]) -> Option<String> {
    if matches!(c.first(), Some(Token::Function(_))) {
        // `opacity` percentages always resolve against a strictly positive reference (1), so
        // pure-percentage `min()`/`max()`/`clamp()` simplify to `calc(<pct>)`.
        if let Some(crate::calc::CalcVal::Node(n, crate::calc::CalcUnit::Percent, _)) =
            crate::calc::parse_calc(c, &crate::values::LengthCtx::default())
        {
            return Some(format!("calc({}%)", fmt_f64(f64::from(n.resolve(100.0)))));
        }
        if let Some(s) = serialize_math_fn(c) {
            return Some(s);
        }
    }
    match c {
        [Token::Number { value, .. }] => Some(fmt_f32(*value)),
        [Token::Percentage(p)] => Some(fmt_f64(clean_f64(*p) / 100.0)),
        _ => None,
    }
}

pub(crate) fn ser_lp(c: &[Token]) -> Option<String> {
    if let Some(s) = serialize_math_fn(c) { return Some(s); }
    match c {
        [Token::Number { value, .. }] if *value == 0.0 => Some("0px".to_owned()),
        [Token::Dimension { value, unit, .. }] => Some(format!("{}{}", fmt_f32(*value), unit.to_ascii_lowercase())),
        [Token::Percentage(p)] => Some(format!("{}%", fmt_f32(*p))),
        _ => None,
    }
}

pub(crate) fn ser_single_lp_or_kw(toks: &[Token]) -> Option<String> {
    let comps = split_components(toks);
    let [one] = comps.as_slice() else { return None };
    if let Some(s) = ser_lp(one) { return Some(s); }
    if let Some(w) = comp_ident(one) { return Some(w.to_ascii_lowercase()); }
    if let Some((name, args)) = comp_function(one) {
        if name.eq_ignore_ascii_case("fit-content") || name.eq_ignore_ascii_case("stretch") {
            let inner = ser_lp(trim(args))?;
            return Some(format!("{}({inner})", name.to_ascii_lowercase()));
        }
    }
    None
}

fn ser_four_sides(toks: &[Token]) -> Option<String> {
    let comps = split_components(toks);
    let vals: Vec<String> = comps.iter().map(|c| ser_single_lp_or_kw(c)).collect::<Option<_>>()?;
    let [t, r, b, l] = match vals.as_slice() {
        [a] => [a.clone(), a.clone(), a.clone(), a.clone()],
        [a, b] => [a.clone(), b.clone(), a.clone(), b.clone()],
        [a, b, c] => [a.clone(), b.clone(), c.clone(), b.clone()],
        [a, b, c, d] => [a.clone(), b.clone(), c.clone(), d.clone()],
        _ => return None,
    };
    Some(sides([t, r, b, l]))
}

fn ser_two_sides(toks: &[Token]) -> Option<String> {
    let comps = split_components(toks);
    let vals: Vec<String> = comps.iter().map(|c| ser_single_lp_or_kw(c)).collect::<Option<_>>()?;
    match vals.as_slice() {
        [a] => Some(a.clone()),
        [a, b] if a == b => Some(a.clone()),
        [a, b] => Some(format!("{a} {b}")),
        _ => None,
    }
}

fn ser_overflow(toks: &[Token]) -> Option<String> {
    let comps = split_components(toks);
    let vals: Vec<String> = comps.iter().map(|c| comp_ident(c).map(str::to_ascii_lowercase)).collect::<Option<_>>()?;
    match vals.as_slice() {
        [a] => Some(a.clone()),
        [a, b] if a == b => Some(a.clone()),
        [a, b] => Some(format!("{a} {b}")),
        _ => None,
    }
}

fn ser_flex(toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    if !crate::shorthand::expand("flex", toks, &mut out) || out.len() != 3 {
        return None;
    }
    let g = ser_number(trim(&out[0].1))?;
    let s = ser_number(trim(&out[1].1))?;
    let b = ser_single_lp_or_kw(trim(&out[2].1))?;
    Some(format!("{g} {s} {b}"))
}

/// Rebuilds the `flex` shorthand from its 3 declared longhand strings.
pub(crate) fn rebuild_flex(grow: &str, shrink: &str, basis: &str) -> String {
    let g = ser_number(&crate::tokenizer::tokenize(grow)).unwrap_or_else(|| grow.to_owned());
    let s = ser_number(&crate::tokenizer::tokenize(shrink)).unwrap_or_else(|| shrink.to_owned());
    let b = ser_single_lp_or_kw(&crate::tokenizer::tokenize(basis)).unwrap_or_else(|| basis.to_owned());
    format!("{g} {s} {b}")
}

fn ser_flex_wrap(toks: &[Token]) -> Option<String> {
    let (w, ext) = crate::extra_props::parse_flex_wrap(toks)?;
    Some(match ext {
        Some(s) => s.to_owned(),
        None => match w {
            crate::style::FlexWrap::NoWrap => "nowrap".to_owned(),
            crate::style::FlexWrap::Wrap => "wrap".to_owned(),
            crate::style::FlexWrap::WrapReverse => "wrap-reverse".to_owned(),
        },
    })
}

fn ser_flex_flow(toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    if !crate::extra_props::expand_flex_flow(&split_components(toks), &mut out) || out.len() != 2 {
        return None;
    }
    let d = serialize(&out[0].1).trim().to_owned();
    let w = serialize(&out[1].1).trim().to_owned();
    Some(match (d.as_str(), w.as_str()) {
        ("row", "nowrap") => "row".to_owned(),
        ("row", w) => w.to_owned(),
        (d, "nowrap") => d.to_owned(),
        (d, w) => format!("{d} {w}"),
    })
}

fn ser_aspect_ratio(toks: &[Token]) -> Option<String> {
    let comps = split_components(toks);
    if let [a] = comps.as_slice() {
        if ident_in(a, &["auto"]) { return Some("auto".to_owned()); }
    }
    let (has_auto, rest) = if comps.first().is_some_and(|c| ident_in(c, &["auto"])) {
        (true, &comps[1..])
    } else if comps.last().is_some_and(|c| ident_in(c, &["auto"])) {
        (true, &comps[..comps.len() - 1])
    } else {
        (false, comps.as_slice())
    };
    let (w, h) = match rest {
        [a] => (ser_number(a)?, "1".to_owned()),
        [a, [Token::Delim('/')], b] => (ser_number(a)?, ser_number(b)?),
        _ => return None,
    };
    Some(if has_auto { format!("auto {w} / {h}") } else { format!("{w} / {h}") })
}

fn ser_repeat_list(toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    for layer in split_commas(toks) {
        let comps = split_components(layer);
        let words: Vec<String> = comps.iter().map(|c| comp_ident(c).map(str::to_ascii_lowercase)).collect::<Option<_>>()?;
        let s = match words.as_slice() {
            [a] => a.clone(),
            [a, b] if a == "repeat" && b == "no-repeat" => "repeat-x".to_owned(),
            [a, b] if a == "no-repeat" && b == "repeat" => "repeat-y".to_owned(),
            [a, b] if a == b => a.clone(),
            [a, b] => format!("{a} {b}"),
            _ => return None,
        };
        out.push(s);
    }
    Some(out.join(", "))
}

fn ser_bg_size_list(toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    for layer in split_commas(toks) {
        let comps = split_components(layer);
        let s = match comps.as_slice() {
            [a] if ident_in(a, &["cover", "contain", "auto"]) => comp_ident(a)?.to_ascii_lowercase(),
            [a] => format!("{} auto", ser_single_lp_or_kw(a)?),
            [a, b] => {
                let sa = ser_single_lp_or_kw(a)?;
                let sb = ser_single_lp_or_kw(b)?;
                if sa == "auto" && sb == "auto" { "auto".to_owned() } else { format!("{sa} {sb}") }
            }
            _ => return None,
        };
        out.push(s);
    }
    Some(out.join(", "))
}

fn ser_bg_clip(toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    for layer in split_commas(toks) {
        let comps = split_components(layer);
        let s = match comps.as_slice() {
            [a] => comp_ident(a)?.to_ascii_lowercase(),
            [a, b] if (ident_in(a, &["border-area"]) && ident_in(b, &["text"]))
                || (ident_in(a, &["text"]) && ident_in(b, &["border-area"])) => "border-area text".to_owned(),
            _ => return None,
        };
        out.push(s);
    }
    Some(out.join(", "))
}

fn ser_object_fit(toks: &[Token]) -> Option<String> {
    let comps = split_components(toks);
    match comps.as_slice() {
        [a] => Some(comp_ident(a)?.to_ascii_lowercase()),
        [a, b] if (ident_in(a, &["contain"]) && ident_in(b, &["scale-down"]))
            || (ident_in(a, &["scale-down"]) && ident_in(b, &["contain"])) => Some("scale-down".to_owned()),
        [a, b] if (ident_in(a, &["cover"]) && ident_in(b, &["scale-down"]))
            || (ident_in(a, &["scale-down"]) && ident_in(b, &["cover"])) => Some("cover scale-down".to_owned()),
        _ => None,
    }
}

fn is_horiz_kw(w: &str) -> bool { matches!(w, "left" | "right" | "x-start" | "x-end") }
fn is_vert_kw(w: &str) -> bool { matches!(w, "top" | "bottom" | "y-start" | "y-end") }
fn is_pos_kw(c: &[Token]) -> Option<String> {
    let w = comp_ident(c)?.to_ascii_lowercase();
    matches!(w.as_str(), "left" | "right" | "top" | "bottom" | "center" | "x-start" | "x-end" | "y-start" | "y-end").then_some(w)
}

/// Canonical `<position>` specified-value serializer (horizontal always before vertical).
pub(crate) fn ser_position(comps: &[&[Token]], three: bool) -> Option<String> {
    match comps {
        [a] => match is_pos_kw(a).as_deref() {
            Some("top") => Some("center top".to_owned()),
            Some("bottom") => Some("center bottom".to_owned()),
            Some("y-start") => Some("center y-start".to_owned()),
            Some("y-end") => Some("center y-end".to_owned()),
            Some("left") => Some("left center".to_owned()),
            Some("right") => Some("right center".to_owned()),
            Some("x-start") => Some("x-start center".to_owned()),
            Some("x-end") => Some("x-end center".to_owned()),
            Some("center") => Some("center center".to_owned()),
            _ => Some(format!("{} center", ser_lp(a)?)),
        },
        [a, b] => match (is_pos_kw(a), is_pos_kw(b)) {
            (Some(ka), Some(kb)) => {
                if is_vert_kw(&ka) || is_horiz_kw(&kb) {
                    Some(format!("{kb} {ka}"))
                } else {
                    Some(format!("{ka} {kb}"))
                }
            }
            (Some(ka), None) => Some(format!("{ka} {}", ser_lp(b)?)),
            (None, Some(kb)) => Some(format!("{} {kb}", ser_lp(a)?)),
            (None, None) => Some(format!("{} {}", ser_lp(a)?, ser_lp(b)?)),
        },
        _ if comps.len() == 4 || (three && comps.len() == 3) => {
            let mut groups: Vec<(String, Option<String>)> = Vec::new();
            let mut i = 0;
            while i < comps.len() {
                let k = is_pos_kw(comps[i])?;
                let off = match comps.get(i + 1) {
                    Some(t) if is_pos_kw(t).is_none() => Some(ser_lp(t)?),
                    _ => None,
                };
                i += 1 + usize::from(off.is_some());
                groups.push((k, off));
            }
            let [(ka, oa), (kb, ob)] = <[_; 2]>::try_from(groups).ok()?;
            let ((hx, ho), (vx, vo)) = if is_vert_kw(&ka) || is_horiz_kw(&kb) {
                ((kb, ob), (ka, oa))
            } else {
                ((ka, oa), (kb, ob))
            };
            let fmt_g = |k: String, o: Option<String>| match o {
                Some(v) => format!("{k} {v}"),
                None => k,
            };
            Some(format!("{} {}", fmt_g(hx, ho), fmt_g(vx, vo)))
        }
        _ => None,
    }
}

fn ser_position_list(toks: &[Token], three: bool) -> Option<String> {
    let mut out = Vec::new();
    for layer in split_commas(toks) {
        out.push(ser_position(&split_components(layer), three)?);
    }
    Some(out.join(", "))
}

fn ser_box_shadow(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) {
        return Some("none".to_owned());
    }
    let mut out = Vec::new();
    for layer in split_commas(toks) {
        let mut color: Option<String> = None;
        let mut lengths: Vec<String> = Vec::new();
        let mut inset = false;
        for c in split_components(layer) {
            if ident_in(c, &["inset"]) {
                inset = true;
            } else if let Some(l) = ser_lp(c) {
                lengths.push(l);
            } else {
                color = Some(serialize_specified_color(c).unwrap_or_else(|| serialize(c).trim().to_owned()));
            }
        }
        let mut parts = Vec::with_capacity(6);
        if let Some(col) = color { parts.push(col); }
        parts.extend(lengths);
        if inset { parts.push("inset".to_owned()); }
        out.push(parts.join(" "));
    }
    Some(out.join(", "))
}

fn is_zero_px_str(s: &str) -> bool { s == "0px" }

fn ser_translate(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let comps = split_components(toks);
    let mut vals: Vec<String> = comps.iter().map(|c| ser_lp(c)).collect::<Option<_>>()?;
    if vals.len() == 3 && is_zero_px_str(&vals[2]) { vals.pop(); }
    if vals.len() == 2 && is_zero_px_str(&vals[1]) { vals.pop(); }
    Some(vals.join(" "))
}

fn ser_angle_specified(c: &[Token], negate: bool) -> Option<String> {
    if let Some(s) = serialize_math_fn(c) {
        return Some(if negate { format!("calc(-1 * {s})") } else { s });
    }
    match c {
        [Token::Dimension { value, unit, .. }] => {
            let v = if negate { -*value } else { *value };
            Some(format!("{}{}", fmt_f32(v), unit.to_ascii_lowercase()))
        }
        _ => None,
    }
}

fn ser_rotate(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let mut comps = split_components(toks);
    let is_angle = |c: &[Token]| !matches!(c, [Token::Number { .. }]) && crate::values::parse_angle(c).is_some();
    let at = if comps.first().is_some_and(|c| is_angle(c)) { 0 } else { comps.len().checked_sub(1)? };
    let angle_tok = comps.remove(at);
    match comps.as_slice() {
        [] => ser_angle_specified(angle_tok, false),
        [word] => match comp_ident(word)?.to_ascii_lowercase().as_str() {
            "x" => Some(format!("x {}", ser_angle_specified(angle_tok, false)?)),
            "y" => Some(format!("y {}", ser_angle_specified(angle_tok, false)?)),
            "z" => ser_angle_specified(angle_tok, false),
            _ => None,
        },
        [ax, ay, az] => {
            let ctx = crate::values::LengthCtx::default();
            let (x, y, z) = (crate::calc::parse_number(ax, &ctx)?, crate::calc::parse_number(ay, &ctx)?, crate::calc::parse_number(az, &ctx)?);
            if x == 0.0 && y == 0.0 && z > 0.0 {
                ser_angle_specified(angle_tok, false)
            } else if x == 0.0 && y == 0.0 && z < 0.0 {
                ser_angle_specified(angle_tok, true)
            } else if y == 0.0 && z == 0.0 && x > 0.0 {
                Some(format!("x {}", ser_angle_specified(angle_tok, false)?))
            } else if y == 0.0 && z == 0.0 && x < 0.0 {
                Some(format!("x {}", ser_angle_specified(angle_tok, true)?))
            } else if x == 0.0 && z == 0.0 && y > 0.0 {
                Some(format!("y {}", ser_angle_specified(angle_tok, false)?))
            } else if x == 0.0 && z == 0.0 && y < 0.0 {
                Some(format!("y {}", ser_angle_specified(angle_tok, true)?))
            } else {
                Some(format!("{} {} {} {}", ser_number(ax)?, ser_number(ay)?, ser_number(az)?, ser_angle_specified(angle_tok, false)?))
            }
        }
        _ => None,
    }
}

fn ser_scale(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let comps = split_components(toks);
    let mut vals: Vec<String> = comps.iter().map(|c| ser_num_or_pct_as_num(c)).collect::<Option<_>>()?;
    if vals.len() == 3 && vals[2] == "1" { vals.pop(); }
    if vals.len() == 2 && vals[0] == vals[1] { vals.pop(); }
    Some(vals.join(" "))
}

fn ser_transform_origin(toks: &[Token]) -> Option<String> {
    let mut comps = split_components(toks);
    let z = if comps.len() == 3 { Some(ser_lp(comps.pop()?)?) } else { None };
    let xy = ser_position(&comps, false)?;
    Some(match z {
        Some(zv) if zv != "0px" => format!("{xy} {zv}"),
        _ => xy,
    })
}

fn ser_transform_list(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let mut out = Vec::new();
    for c in split_components(toks) {
        let (name, args) = comp_function(c)?;
        let lname = name.to_ascii_lowercase();
        let parts = split_commas(args);
        let ser_parts: Vec<String> = match lname.as_str() {
            "scale" | "scalex" | "scaley" | "scalez" | "scale3d" => {
                let mut v: Vec<String> = parts.iter().map(|p| ser_num_or_pct_as_num(trim(p))).collect::<Option<_>>()?;
                if lname == "scale" && v.len() == 2 && v[0] == v[1] { v.pop(); }
                v
            }
            "translate" | "translatex" | "translatey" | "translatez" | "translate3d" => {
                let mut v: Vec<String> = parts.iter().map(|p| ser_lp(trim(p))).collect::<Option<_>>()?;
                if lname == "translate" && v.len() == 2 && is_zero_px_str(&v[1]) { v.pop(); }
                v
            }
            "rotate" | "rotatex" | "rotatey" | "rotatez" => {
                parts.iter().map(|p| {
                    let t = trim(p);
                    if matches!(t, [Token::Number { value, .. }] if *value == 0.0) {
                        Some("0deg".to_owned())
                    } else {
                        ser_angle_specified(t, false)
                    }
                }).collect::<Option<_>>()?
            }
            "skew" | "skewx" | "skewy" => {
                let mut v: Vec<String> = parts.iter().map(|p| {
                    let t = trim(p);
                    if matches!(t, [Token::Number { value, .. }] if *value == 0.0) {
                        Some("0deg".to_owned())
                    } else {
                        ser_angle_specified(t, false)
                    }
                }).collect::<Option<_>>()?;
                if lname == "skew" && v.len() == 2 && v[1] == "0deg" { v.pop(); }
                v
            }
            "rotate3d" => {
                if parts.len() != 4 { return None; }
                let mut v = Vec::with_capacity(4);
                for p in &parts[..3] { v.push(ser_number(trim(p))?); }
                let a = trim(parts[3]);
                v.push(if matches!(a, [Token::Number { value, .. }] if *value == 0.0) { "0deg".to_owned() } else { ser_angle_specified(a, false)? });
                v
            }
            "perspective" => {
                let [one] = parts.as_slice() else { return None };
                let one = trim(one);
                vec![if ident_in(one, &["none"]) { "none".into() } else { ser_lp(one)? }]
            }
            "matrix" | "matrix3d" => parts.iter().map(|p| ser_number(trim(p))).collect::<Option<_>>()?,
            _ => return None,
        };
        let canon_name = match lname.as_str() {
            "translatex" => "translateX",
            "translatey" => "translateY",
            "translatez" => "translateZ",
            "rotatex" => "rotateX",
            "rotatey" => "rotateY",
            "rotatez" => "rotateZ",
            other => other,
        };
        out.push(format!("{canon_name}({})", ser_parts.join(", ")));
    }
    Some(out.join(" "))
}

fn ser_filter_list(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let mut out = Vec::new();
    for c in split_components(toks) {
        if let Some(url) = crate::bg_parse::url_value(c) {
            out.push(format!("url(\"{url}\")"));
            continue;
        }
        let (name, args) = comp_function(c)?;
        let lname = name.to_ascii_lowercase();
        let comps = split_components(args);
        let s = match lname.as_str() {
            "blur" => match comps.as_slice() {
                [] => "blur()".to_owned(),
                [a] => format!("blur({})", ser_lp(a)?),
                _ => return None,
            },
            "hue-rotate" => match comps.as_slice() {
                [] => "hue-rotate()".to_owned(),
                [a] => {
                    let ang = if matches!(*a, [Token::Number { value, .. }] if *value == 0.0) {
                        "0deg".to_owned()
                    } else {
                        ser_angle_specified(a, false)?
                    };
                    format!("hue-rotate({ang})")
                }
                _ => return None,
            },
            "drop-shadow" => {
                let mut col: Option<String> = None;
                let mut lens: Vec<String> = Vec::new();
                for a in &comps {
                    if let Some(l) = ser_lp(a) {
                        lens.push(l);
                    } else {
                        col = Some(serialize_specified_color(a).unwrap_or_else(|| serialize(a).trim().to_owned()));
                    }
                }
                let mut parts = Vec::new();
                if let Some(c_str) = col { parts.push(c_str); }
                parts.extend(lens);
                format!("drop-shadow({})", parts.join(" "))
            }
            "brightness" | "contrast" | "grayscale" | "invert" | "opacity" | "saturate" | "sepia" => match comps.as_slice() {
                [] => format!("{lname}()"),
                [a] => {
                    let clamp_unit = matches!(lname.as_str(), "grayscale" | "invert" | "opacity" | "sepia");
                    let arg = if let Some(s) = serialize_math_fn(a) {
                        s
                    } else if let [Token::Percentage(p)] = *a {
                        let v = if clamp_unit { p.min(100.0) } else { *p };
                        format!("{}%", fmt_f32(v))
                    } else if let [Token::Number { value, .. }] = *a {
                        let v = if clamp_unit { value.min(1.0) } else { *value };
                        fmt_f32(v)
                    } else {
                        return None;
                    };
                    format!("{lname}({arg})")
                }
                _ => return None,
            },
            _ => return None,
        };
        out.push(s);
    }
    Some(out.join(" "))
}

fn ser_grid_auto_flow(toks: &[Token]) -> Option<String> {
    let mut col = false;
    let mut dense = false;
    for c in split_components(toks) {
        match comp_ident(c)?.to_ascii_lowercase().as_str() {
            "row" => col = false,
            "column" => col = true,
            "dense" => dense = true,
            _ => return None,
        }
    }
    Some(match (col, dense) {
        (false, false) => "row",
        (true, false) => "column",
        (false, true) => "dense",
        (true, true) => "column dense",
    }.to_owned())
}

fn parse_grid_line_spec(toks: &[Token]) -> Option<(bool, Option<String>, Option<String>)> {
    if ident_in(toks, &["auto"]) {
        return Some((false, None, None));
    }
    let mut span = false;
    let mut num: Option<String> = None;
    let mut name: Option<String> = None;
    for c in split_components(toks) {
        if ident_in(c, &["span"]) {
            span = true;
        } else if let Some(n) = ser_number(c) {
            num = Some(n);
        } else if let Some(w) = comp_ident(c) {
            name = Some(css_escape(w));
        } else {
            return None;
        }
    }
    Some((span, num, name))
}

fn fmt_grid_line_spec(span: bool, num: Option<&str>, name: Option<&str>) -> String {
    match (span, num, name) {
        (false, None, None) => "auto".to_owned(),
        (false, Some(n), None) => n.to_owned(),
        (false, None, Some(id)) => id.to_owned(),
        (false, Some(n), Some(id)) => format!("{n} {id}"),
        (true, Some("1") | None, Some(id)) => format!("span {id}"),
        (true, Some(n), None) => format!("span {n}"),
        (true, Some(n), Some(id)) => format!("span {n} {id}"),
        (true, None, None) => "span 1".to_owned(),
    }
}

fn ser_grid_line(toks: &[Token]) -> Option<String> {
    let (span, num, name) = parse_grid_line_spec(toks)?;
    Some(fmt_grid_line_spec(span, num.as_deref(), name.as_deref()))
}

fn grid_spec_is_bare_ident(t: &(bool, Option<String>, Option<String>)) -> bool {
    !t.0 && t.1.is_none() && t.2.is_some()
}

fn ser_grid_pair(toks: &[Token]) -> Option<String> {
    let parts: Vec<&[Token]> = toks.split(|t| *t == Token::Delim('/')).map(trim).collect();
    let s0 = parse_grid_line_spec(parts.first()?)?;
    let s1 = match parts.get(1) {
        Some(p) => parse_grid_line_spec(p)?,
        None => if grid_spec_is_bare_ident(&s0) { s0.clone() } else { (false, None, None) },
    };
    let a = fmt_grid_line_spec(s0.0, s0.1.as_deref(), s0.2.as_deref());
    let b = fmt_grid_line_spec(s1.0, s1.1.as_deref(), s1.2.as_deref());
    let redundant = if grid_spec_is_bare_ident(&s0) { s1 == s0 } else { b == "auto" };
    Some(if redundant { a } else { format!("{a} / {b}") })
}

fn ser_grid_area(toks: &[Token]) -> Option<String> {
    let parts: Vec<&[Token]> = toks.split(|t| *t == Token::Delim('/')).map(trim).collect();
    if parts.is_empty() || parts.len() > 4 { return None; }
    let mut vals: Vec<(bool, Option<String>, Option<String>)> = Vec::with_capacity(4);
    for i in 0..4 {
        if let Some(p) = parts.get(i) {
            vals.push(parse_grid_line_spec(p)?);
        } else {
            let src = &vals[if i == 3 { 1 } else { 0 }];
            vals.push(if grid_spec_is_bare_ident(src) { src.clone() } else { (false, None, None) });
        }
    }
    let is_def = |from: &(bool, Option<String>, Option<String>), target: &(bool, Option<String>, Option<String>)| {
        if grid_spec_is_bare_ident(from) { target == from } else { !target.0 && target.1.is_none() && target.2.is_none() }
    };
    let mut n = 4usize;
    if is_def(&vals[1], &vals[3]) { n = 3; }
    if n == 3 && is_def(&vals[0], &vals[2]) { n = 2; }
    if n == 2 && is_def(&vals[0], &vals[1]) { n = 1; }
    Some(vals[..n].iter().map(|v| fmt_grid_line_spec(v.0, v.1.as_deref(), v.2.as_deref())).collect::<Vec<_>>().join(" / "))
}

fn ser_grid_template_areas(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let mut rows = Vec::new();
    for c in split_components(toks) {
        let [Token::String(row)] = c else { return None };
        let cells: Vec<&str> = row.split_ascii_whitespace()
            .map(|cell| if cell.bytes().all(|b| b == b'.') { "." } else { cell })
            .collect();
        rows.push(format!("\"{}\"", cells.join(" ")));
    }
    Some(rows.join(" "))
}

fn ser_grid_template_tracks(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    if let Some(sub) = crate::grid_shorthand::parse_subgrid_template(toks) {
        return Some(sub);
    }
    let strip_empty_brackets = |slice: &[Token]| -> String {
        let mut out = Vec::new();
        for c in split_components(slice) {
            if let [Token::LeftBracket, inner @ .., Token::RightBracket] = c {
                if trim(inner).is_empty() { continue; }
                let names: Vec<String> = split_components(inner).iter().map(|t| serialize(t).trim().to_owned()).collect();
                out.push(format!("[{}]", names.join(" ")));
            } else if let Some((fn_name, args)) = comp_function(c) {
                if fn_name.eq_ignore_ascii_case("repeat") {
                    let parts = split_commas(args);
                    if let [cnt, pat] = parts.as_slice() {
                        let cnt_s = serialize(trim(cnt)).trim().to_ascii_lowercase();
                        let pat_s = strip_empty_brackets_inner(trim(pat));
                        out.push(format!("repeat({cnt_s}, {pat_s})"));
                        continue;
                    }
                }
                out.push(canonicalize_math_in_tokens(c).unwrap_or_else(|| serialize(c)).trim().to_owned());
            } else {
                out.push(ser_lp(c).unwrap_or_else(|| serialize(c).trim().to_owned()));
            }
        }
        out.join(" ")
    };
    Some(strip_empty_brackets(toks))
}

pub(crate) fn ser_grid_track_item(c: &[Token]) -> String {
    ser_lp(c).unwrap_or_else(|| canonicalize_math_in_tokens(c).unwrap_or_else(|| serialize(c)).trim().to_owned())
}

fn strip_empty_brackets_inner(slice: &[Token]) -> String {
    let mut out = Vec::new();
    for c in split_components(slice) {
        if let [Token::LeftBracket, inner @ .., Token::RightBracket] = c {
            if trim(inner).is_empty() { continue; }
            let names: Vec<String> = split_components(inner).iter().map(|t| serialize(t).trim().to_owned()).collect();
            out.push(format!("[{}]", names.join(" ")));
        } else {
            out.push(ser_lp(c).unwrap_or_else(|| canonicalize_math_in_tokens(c).unwrap_or_else(|| serialize(c)).trim().to_owned()));
        }
    }
    out.join(" ")
}

fn ser_text_indent(toks: &[Token]) -> Option<String> {
    let (mut lp, mut hanging, mut each_line) = (None, false, false);
    for c in split_components(toks) {
        if ident_in(c, &["hanging"]) { hanging = true; }
        else if ident_in(c, &["each-line"]) { each_line = true; }
        else { lp = Some(ser_lp(c)?); }
    }
    let mut out = lp?;
    if hanging { out.push_str(" hanging"); }
    if each_line { out.push_str(" each-line"); }
    Some(out)
}

fn ser_text_transform(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    if ident_in(toks, &["math-auto"]) { return Some("math-auto".to_owned()); }
    let (mut case, mut fw, mut kana) = (None, false, false);
    for c in split_components(toks) {
        match comp_ident(c)?.to_ascii_lowercase().as_str() {
            "uppercase" => case = Some("uppercase"),
            "lowercase" => case = Some("lowercase"),
            "capitalize" => case = Some("capitalize"),
            "full-width" => fw = true,
            "full-size-kana" => kana = true,
            _ => return None,
        }
    }
    let mut parts = Vec::new();
    if let Some(c) = case { parts.push(c); }
    if fw { parts.push("full-width"); }
    if kana { parts.push("full-size-kana"); }
    Some(parts.join(" "))
}
