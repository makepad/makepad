//! CSSOM specified-value canonical serialization for `CSSStyleDeclaration`
//! (`get_inline_property`). Handles canonical unit/keyword/order normalization
//! across sizing, inset/margin/padding, display, flex, overflow, backgrounds,
//! images, masking, transforms, grid, text, and filter-effects properties.
#![forbid(unsafe_code)]

use crate::calc::clean_f64;
use crate::calc_serialize::{canonicalize_math_in_tokens, serialize_math_fn};
use crate::color_serialize::serialize_specified_color;
use crate::cssom::css_escape;
use crate::cssom_serialize::sides;
use crate::shorthand::{ident_in, keyword_pair, trim};
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_function, comp_ident, comma_items, split_commas, components, split_components};

fn ser_container_names(toks: &[Token]) -> Option<String> {
    components(trim(toks)).map(|c| comp_ident(c).map(|name| {
        if name.eq_ignore_ascii_case("none") { "none".to_owned() } else { css_escape(name) }
    })).collect::<Option<Vec<_>>>().map(|names| names.join(" "))
}

/// Canonical specified-value serialization for property `canon` (already lowercased
/// and aliased via `canonical_property`), returning `None` to fall back to raw token serialization.
pub(crate) fn serialize_specified_property(canon: &str, toks: &[Token]) -> Option<String> {
    if toks.is_empty() {
        return None;
    }
    if let Some(keyword) = comp_ident(toks).and_then(crate::prepared_fast::CssWideKeyword::from_word) {
        return Some(keyword.name().to_owned());
    }
    if crate::attr::contains_subst(toks) {
        return None;
    }
    if matches!(trim(toks).first(), Some(Token::Function(n)) if n.eq_ignore_ascii_case("calc-size")) {
        let id = crate::prop_id::PropId::from_name(canon)?;
        return crate::sizing_ext::CalcSizeExpr::serialize(id, toks, None);
    }
    match canon {
        "vertical-align" => {
            let parts = crate::svg_props::vertical_align(toks, &Default::default())?;
            Some(crate::svg_props::format_vertical(parts.each_ref().map(|p| p.spec.as_str())))
        }
        "cursor" => crate::cascade_text::cursor(toks, &Default::default(), None).map(|(_, text)| text),
        "caret-color" => components(toks).map(|one| {
            if ident_in(one, &["auto"]) { Some("auto".to_owned()) } else { serialize_specified_color(one) }
        }).collect::<Option<Vec<_>>>().map(|v| v.join(" ")),
        "outline-color" if ident_in(toks, &["auto"]) => Some("auto".into()),
        "color" | "background-color" | "border-top-color" | "border-right-color"
        | "border-bottom-color" | "border-left-color" | "outline-color"
        | "text-decoration-color" | "accent-color" => {
            serialize_specified_color(toks)
        }
        "opacity" => ser_num_or_pct_as_num(toks),
        "animation-delay" | "transition-delay" => canonicalize_math_in_tokens(toks),
        "animation-name" | "animation-timing-function" | "transition-timing-function" => crate::anim::specified_list(canon, toks),
        "container-name" => ser_container_names(toks),
        "container-type" => ser_container_type(toks),
        // `container: <'container-name'> [ / <'container-type'> ]?`; `normal` is left out.
        "container" => {
            let mut parts = toks.split(|t| *t == Token::Delim('/'));
            let names = ser_container_names(parts.next()?)?;
            match parts.next().and_then(|kind| ser_container_type(trim(kind))) {
                Some(kind) if kind != "normal" => Some(format!("{names} / {kind}")),
                _ => Some(names),
            }
        }
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" | "border-inline"
        | "border-block" | "outline" => ser_border_side(toks),
        "border-color" | "border-block-color" | "border-inline-color" => ser_sides(toks, 4, serialize_specified_color),
        "font-family" => crate::fonts_props::serialize_family_list(toks),
        "color-scheme" => crate::ColorScheme::specified(toks),
        "list-style-type" => crate::counters::parse_style_type(toks, &Default::default()).map(|(_, css)| css),
        "counter-increment" => crate::counters::serialize_specified_counters(toks, 1),
        "counter-reset" | "counter-set" => crate::counters::serialize_specified_counters(toks, 0),
        "font-style" => crate::fonts_props::serialize_style(toks),
        "text-decoration-line" => crate::text_props::ser_decoration_line(toks),
        "text-decoration" => crate::text_props::ser_text_decoration(toks),
        "display" => crate::layout_props::canonical_display_css(toks).map(str::to_owned)
            .or_else(|| crate::layout_props::custom_display(toks).map(|(d, name)| crate::layout_props::layout_css(d, name))),
        "flex-grow" | "flex-shrink" => ser_number(toks),
        "flex" => ser_flex(toks),
        "flex-wrap" => {
            let (mode, extra) = crate::extra_props::parse_flex_wrap(&split_components(toks))?;
            Some(crate::extra_props::flex_wrap_css(mode, extra).to_owned())
        }
        "flex-flow" => {
            let (direction, wrap) = crate::extra_props::flex_flow(&split_components(toks))?;
            Some(crate::extra_props::format_flex_flow(direction, wrap))
        }
        "overflow" | "overflow-inline" | "overflow-block" => ser_sides(toks, 2, |c| comp_ident(c).map(str::to_ascii_lowercase)),
        "aspect-ratio" => ser_aspect_ratio(toks),
        "width" | "height" | "min-width" | "min-height" | "max-width" | "max-height"
        | "top" | "right" | "bottom" | "left"
        | "margin-top" | "margin-right" | "margin-bottom" | "margin-left"
        | "padding-top" | "padding-right" | "padding-bottom" | "padding-left"
        | "letter-spacing" | "word-spacing" | "flex-basis"
        | "outline-width" | "outline-offset" | "row-gap" | "column-gap"
        | "border-top-width" | "border-right-width" | "border-bottom-width" | "border-left-width"
        | "text-decoration-thickness" | "text-underline-offset" => ser_single_lp_or_kw(toks),
        "inset" | "margin" | "padding" | "scroll-margin" | "scroll-padding" => ser_sides(toks, 4, ser_single_lp_or_kw),
        "border-inline-width" | "border-block-width" | "border-inline-style" | "border-block-style"
        | "inset-inline" | "inset-block" | "margin-inline" | "margin-block"
        | "scroll-margin-inline" | "scroll-margin-block" | "scroll-padding-inline" | "scroll-padding-block" | "overscroll-behavior"
        | "padding-inline" | "padding-block" | "gap" | "border-spacing"
        | "size" | "min-size" | "max-size" => ser_sides(toks, 2, ser_single_lp_or_kw),
        "background-repeat" | "mask-repeat" => ser_repeat_list(toks),
        "background-size" | "mask-size" => ser_bg_size_list(toks),
        "background-position" => ser_position_list(toks, true),
        "background-position-x" | "background-position-y" => crate::cssom_specified_fx::ser_position_axis(toks),
        "mask-position" => ser_position_list(toks, false),
        "object-position" => ser_position(&split_components(toks), false),
        "background-clip" => ser_bg_clip(toks),
        "object-fit" => ser_object_fit(toks),
        "box-shadow" | "text-shadow" => {
            if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
            Some(comma_items(toks).map(|layer| shadow_layer(layer, true)).collect::<Vec<_>>().join(", "))
        }
        "translate" | "scale" => ser_transform_axes(canon, toks),
        "rotate" => ser_rotate(toks),
        "transform-origin" => ser_transform_origin(toks),
        "transform" => ser_transform_list(toks, None),
        "filter" | "backdrop-filter" => ser_filter_list(toks),
        "grid-auto-flow" => ser_grid_auto_flow(toks),
        "grid-column-start" | "grid-column-end" | "grid-row-start" | "grid-row-end" => Some(SpecifiedLine::parse(toks)?.text()),
        "grid-column" | "grid-row" | "grid-area" => ser_grid_placement(toks, canon == "grid-area"),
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
            let (kind, string, pair) = crate::text_props::text_overflow(toks, None)?;
            pair.or_else(|| string.as_deref().map(crate::tokenizer::quoted_string))
                .or_else(|| Some(if kind == crate::TextOverflow::Clip { "clip" } else { "ellipsis" }.to_owned()))
        }
        "text-indent" => ser_text_indent(toks),
        "line-clamp" => crate::overflow_props::serialize_specified_line_clamp(toks),
        "text-transform" => ser_text_transform(toks),
        "background-image" | "mask-image" | "list-style-image" => crate::cssom_specified_fx::ser_image_list(toks),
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
        fmt_f32(vf)
    } else {
        format!("{v}")
    }
}

pub(crate) fn fmt_f32(v: f32) -> String {
    if v == 0.0 { "0".to_owned() } else { format!("{v}") }
}

fn ser_number(c: &[Token]) -> Option<String> {
    if let Some(s) = serialize_math_fn(c) { return Some(s); }
    match c {
        [Token::Number { value, .. }] => Some(fmt_f32(*value)),
        _ => None,
    }
}

pub(crate) fn ser_num_or_pct_as_num(c: &[Token]) -> Option<String> {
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
    if let Some(s) = crate::anchor_fn::canonical_call(c) { return Some(s); }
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

fn ser_sides(toks: &[Token], max: usize, ser: impl Fn(&[Token]) -> Option<String>) -> Option<String> {
    let values = components(toks).map(ser).collect::<Option<Vec<_>>>()?;
    if values.len() > max { return None; }
    Some(sides(crate::shorthand::expand_quad(&values)?))
}

/// A `border` or `border-<side>` value in canonical order, width then style then color, with
/// the initial ones left out.
fn ser_border_side(toks: &[Token]) -> Option<String> {
    let (mut width, mut style, mut color) = (None, None, None);
    for c in components(toks) {
        let word = comp_ident(c).map(str::to_ascii_lowercase);
        let (slot, text) = match word.as_deref() {
            Some("auto") if style.is_some() => (&mut color, word?),
            Some(keyword) if keyword == "auto" || crate::prepared_fast::line_style(c, false).is_some() => {
                if style.as_deref() == Some("auto") && color.is_none() {
                    color = style.take();
                }
                (&mut style, word?)
            }
            Some("thin" | "medium" | "thick" | "hairline") => (&mut width, word?),
            _ if crate::calc::parse_length(c, &crate::values::LengthCtx::default()).is_some() => {
                (&mut width, ser_single_lp_or_kw(c)?)
            }
            _ => (&mut color, serialize_specified_color(c)?),
        };
        slot.replace(text).is_none().then_some(())?;
    }
    format_border_side(width.as_deref(), style.as_deref(), color.as_deref())
}

pub(crate) fn format_border_side(width: Option<&str>, style: Option<&str>, color: Option<&str>) -> Option<String> {
    let parts: Vec<&str> = [(width, "medium"), (style, "none"), (color, "currentcolor")].into_iter()
        .filter_map(|(v, initial)| v.filter(|v| *v != initial))
        .collect();
    Some(if !parts.is_empty() {
        parts.join(" ")
    } else {
        width.or(style).or(color)?.to_owned()
    })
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
    for layer in comma_items(toks) {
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
    for layer in comma_items(toks) {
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
    for layer in comma_items(toks) {
        let comps = split_components(layer);
        let s = match comps.as_slice() {
            [a] => comp_ident(a)?.to_ascii_lowercase(),
            pair if keyword_pair(pair, "border-area", "text") => "border-area text".to_owned(),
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
        pair if keyword_pair(pair, "contain", "scale-down") => Some("scale-down".to_owned()),
        pair if keyword_pair(pair, "cover", "scale-down") => Some("cover scale-down".to_owned()),
        _ => None,
    }
}

/// Canonical position, horizontal first with omitted axes centered.
pub(crate) fn ser_position(comps: &[&[Token]], three: bool) -> Option<String> {
    use crate::bg_parse::{position_axes, LTR};
    let [x, y] = position_axes(comps, three, LTR)?;
    let axis = |c: &[&[Token]]| {
        if c.is_empty() { Some("center".to_owned()) } else { crate::cssom_specified_fx::position_axis(c) }
    };
    Some(format!("{} {}", axis(x.components)?, axis(y.components)?))
}

fn ser_position_list(toks: &[Token], three: bool) -> Option<String> {
    let mut out = Vec::new();
    for layer in comma_items(toks) {
        out.push(ser_position(&split_components(layer), three)?);
    }
    Some(out.join(", "))
}

fn shadow_layer(tokens: &[Token], allow_inset: bool) -> String {
    let mut color = None;
    let mut parts = Vec::new();
    let mut inset = false;
    for c in components(tokens) {
        if allow_inset && ident_in(c, &["inset"]) {
            inset = true;
        } else if let Some(length) = ser_lp(c) {
            parts.push(length);
        } else {
            color = Some(serialize_specified_color(c).unwrap_or_else(|| serialize(c).trim().to_owned()));
        }
    }
    if let Some(color) = color { parts.insert(0, color); }
    if inset { parts.push("inset".to_owned()); }
    parts.join(" ")
}

/// Individual transforms and two-axis functions omit the same defaults.
fn shorten_transform(name: &str, values: &mut Vec<String>) {
    let [x, y] = values.as_slice() else { return };
    let omit_y = match name {
        "scale" => x == y,
        "translate" => y == "0px",
        "skew" => y == "0deg",
        _ => false,
    };
    if omit_y { values.pop(); }
}

fn ser_transform_axes(name: &str, toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let (parse, initial_z): (fn(&[Token]) -> Option<String>, &str) = match name {
        "scale" => (ser_num_or_pct_as_num, "1"),
        _ => (ser_lp, "0px"),
    };
    let mut values: Vec<_> = components(toks).map(parse).collect::<Option<_>>()?;
    if values.len() == 3 && values[2] == initial_z { values.pop(); }
    shorten_transform(name, &mut values);
    Some(values.join(" "))
}

pub(crate) fn ser_angle_specified(c: &[Token], negate: bool) -> Option<String> {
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
    let ctx = crate::LengthCtx::default();
    let mut parts = split_components(toks);
    let angle = crate::transform::rotation_angle(&mut parts, &ctx)?;
    let axis = crate::transform::rotation_axis(&parts, &ctx)?;
    if let Some((prefix, negate)) = crate::transform::rotation_prefix(axis) {
        return Some(format!("{prefix}{}", ser_angle_specified(angle, negate)?));
    }
    let [x, y, z] = parts.as_slice() else { return None };
    Some(format!("{} {} {} {}", ser_number(x)?, ser_number(y)?, ser_number(z)?, ser_angle_specified(angle, false)?))
}

fn transform_angle(t: &[Token], ctx: Option<&crate::LengthCtx>) -> Option<String> {
    if matches!(t, [Token::Number { value, .. }] if *value == 0.0) { return Some("0deg".into()); }
    match ctx {
        Some(ctx) => crate::calc::parse_angle_ctx(t, ctx).map(|a| format!("{}deg", crate::cssom_serialize::num(a))),
        None => ser_angle_specified(t, false),
    }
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

/// Registered transforms compute each argument while retaining the function list.
pub(crate) fn ser_transform_list(toks: &[Token], ctx: Option<&crate::values::LengthCtx>) -> Option<String> {
    use crate::cssom_serialize::{lp_computed, num};
    let scalar = |t: &[Token]| match ctx {
        Some(ctx) => crate::calc::parse_number(t, ctx).map(num),
        None => ser_number(t),
    };
    let scale = |t: &[Token]| match ctx {
        Some(ctx) => crate::calc::parse_number_or_percentage(t, ctx).map(num),
        None => ser_num_or_pct_as_num(t),
    };
    let length = |t: &[Token]| match ctx {
        Some(ctx) => crate::calc::parse_length_percentage(t, ctx).map(|lp| lp_computed(&lp)),
        None => ser_lp(t),
    };
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let mut out = Vec::new();
    for c in components(toks) {
        let (name, args) = comp_function(c)?;
        let lname = name.to_ascii_lowercase();
        let mut parts = comma_items(args).map(trim);
        let mut values: Vec<String> = match lname.as_str() {
            "scale" | "scalex" | "scaley" | "scalez" | "scale3d" => parts.map(scale).collect::<Option<_>>()?,
            "translate" | "translatex" | "translatey" | "translatez" | "translate3d" => {
                parts.map(length).collect::<Option<_>>()?
            }
            "rotate" | "rotatex" | "rotatey" | "rotatez" | "skew" | "skewx" | "skewy" => {
                parts.map(|p| transform_angle(p, ctx)).collect::<Option<_>>()?
            }
            "rotate3d" => {
                let (x, y, z, angle) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
                if parts.next().is_some() { return None; }
                vec![scalar(x)?, scalar(y)?, scalar(z)?, transform_angle(angle, ctx)?]
            }
            "perspective" => {
                let one = parts.next()?;
                if parts.next().is_some() { return None; }
                vec![if ident_in(one, &["none"]) { "none".into() } else { length(one)? }]
            }
            "matrix" | "matrix3d" => parts.map(scalar).collect::<Option<_>>()?,
            _ => return None,
        };
        shorten_transform(&lname, &mut values);
        let canon_name = match lname.as_str() {
            "translatex" => "translateX",
            "translatey" => "translateY",
            "translatez" => "translateZ",
            "rotatex" => "rotateX",
            "rotatey" => "rotateY",
            "rotatez" => "rotateZ",
            other => other,
        };
        out.push(format!("{canon_name}({})", values.join(", ")));
    }
    Some(out.join(" "))
}

fn ser_filter_list(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let mut out = Vec::new();
    for c in components(toks) {
        if let Some(url) = crate::url_mod::url_value(c) {
            out.push(format!("url(\"{url}\")"));
            continue;
        }
        let (name, args) = comp_function(c)?;
        let lname = name.to_ascii_lowercase();
        let arg = match lname.as_str() {
            "drop-shadow" => shadow_layer(args, false),
            "blur" | "hue-rotate" | "brightness" | "contrast" | "grayscale" | "invert" | "opacity" | "saturate" | "sepia" => {
                let mut parts = components(args);
                let first = parts.next();
                if parts.next().is_some() { return None; }
                match first {
                    None => String::new(),
                    Some(a) if lname == "blur" => ser_lp(a)?,
                    Some(a) if lname == "hue-rotate" => transform_angle(a, None)?,
                    Some(a) => {
                        let clamp = matches!(lname.as_str(), "grayscale" | "invert" | "opacity" | "sepia");
                        if let Some(s) = serialize_math_fn(a) {
                            s
                        } else if let [Token::Percentage(p)] = a {
                            format!("{}%", fmt_f32(if clamp { p.min(100.0) } else { *p }))
                        } else if let [Token::Number { value, .. }] = a {
                            fmt_f32(if clamp { value.min(1.0) } else { *value })
                        } else {
                            return None;
                        }
                    }
                }
            }
            _ => return None,
        };
        out.push(format!("{lname}({arg})"));
    }
    Some(out.join(" "))
}

fn ser_grid_auto_flow(toks: &[Token]) -> Option<String> {
    let mut col = false;
    let mut dense = false;
    for c in components(toks) {
        let word = comp_ident(c)?;
        if word.eq_ignore_ascii_case("row") {
            col = false;
        } else if word.eq_ignore_ascii_case("column") {
            col = true;
        } else if word.eq_ignore_ascii_case("dense") {
            dense = true;
        } else {
            return None;
        }
    }
    Some(crate::layout_props::GridAutoFlow::from_flags(col, dense).css().to_owned())
}

#[derive(Default, PartialEq)]
struct SpecifiedLine {
    span: bool,
    number: Option<String>,
    name: Option<String>,
}

impl SpecifiedLine {
    fn parse(toks: &[Token]) -> Option<Self> {
        let mut line = Self::default();
        if ident_in(toks, &["auto"]) { return Some(line); }
        for c in components(toks) {
            if ident_in(c, &["span"]) {
                line.span = true;
            } else if let Some(number) = ser_number(c) {
                line.number = Some(number);
            } else {
                line.name = Some(css_escape(comp_ident(c)?));
            }
        }
        Some(line)
    }

    fn is_bare_name(&self) -> bool {
        !self.span && self.number.is_none() && self.name.is_some()
    }

    fn text(&self) -> String {
        match (self.span, self.number.as_deref(), self.name.as_deref()) {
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
}

fn ser_grid_placement(toks: &[Token], area: bool) -> Option<String> {
    let mut lines: [SpecifiedLine; 4] = Default::default();
    let mut n = 0;
    for part in toks.split(|t| *t == Token::Delim('/')) {
        if !area && n == 2 { break; }
        *lines.get_mut(n)? = SpecifiedLine::parse(trim(part))?;
        n += 1;
    }
    let lines = &lines.each_ref()[..n];
    Some(crate::cssom_serialize::grid_placement(lines, SpecifiedLine::is_bare_name, SpecifiedLine::text))
}

fn ser_grid_template_areas(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) { return Some("none".to_owned()); }
    let mut rows = Vec::new();
    for c in components(toks) {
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
    Some(track_list(toks, true))
}

pub(crate) fn grid_line_names(inner: &[Token]) -> Option<String> {
    let names: Vec<_> = components(inner).map(|token| serialize(token).trim().to_owned()).collect();
    (!names.is_empty()).then(|| format!("[{}]", names.join(" ")))
}

/// Omit empty line names both at top level and in a `repeat` pattern.
fn track_list(tokens: &[Token], outer: bool) -> String {
    let mut out = Vec::new();
    for c in components(tokens) {
        if let [Token::LeftBracket, inner @ .., Token::RightBracket] = c {
            out.extend(grid_line_names(inner));
        } else if !outer {
            out.push(ser_grid_track_item(c));
        } else if let Some((name, args)) = comp_function(c) {
            if name.eq_ignore_ascii_case("repeat") {
                if let [count, pattern] = split_commas(args).as_slice() {
                    let count = serialize(trim(count)).trim().to_ascii_lowercase();
                    let pattern = track_list(trim(pattern), false);
                    out.push(format!("repeat({count}, {pattern})"));
                    continue;
                }
            }
            out.push(canonicalize_math_in_tokens(c).unwrap_or_else(|| serialize(c)).trim().to_owned());
        } else {
            out.push(ser_lp(c).unwrap_or_else(|| serialize(c).trim().to_owned()));
        }
    }
    out.join(" ")
}

pub(crate) fn ser_grid_track_item(c: &[Token]) -> String {
    ser_lp(c).unwrap_or_else(|| canonicalize_math_in_tokens(c).unwrap_or_else(|| serialize(c)).trim().to_owned())
}

fn ser_text_indent(toks: &[Token]) -> Option<String> {
    let (mut lp, mut hanging, mut each_line) = (None, false, false);
    for c in components(toks) {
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
    for c in components(toks) {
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

fn ser_container_type(toks: &[Token]) -> Option<String> {
    let (size, scroll_state, anchored) = crate::container::parse_container_type(toks)?;
    Some(crate::container::serialize_container_type(size, scroll_state, anchored))
}
