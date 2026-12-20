#![forbid(unsafe_code)]
//! SVG geometry, fill and stroke longhands (SVG 2 §13, CSS Fill and Stroke 3) and the
//! baseline properties of CSS Inline 3, declared in a `props_ext` table. They parse,
//! cascade and serialize here; SVG painting reads its declarations on its own path.

use crate::cssom_serialize::{lp_computed, num, px};
use crate::cssom_specified::ser_lp;
use crate::prop_id::PropId as P;
use crate::props_ext::{keywords, one_of, same, words, Comps, Def, Val};
use crate::tokenizer::{serialize, Token};
use crate::values::{comma_items, split_components, LengthCtx};
use crate::{BoxStyle, VerticalAlign};

fn baseline(c: &Comps<'_>, initial: &str) -> Option<String> {
    const SHARED: &[&str] = &[
        "text-bottom", "alphabetic", "ideographic", "middle", "central", "mathematical", "hanging", "text-top",
    ];
    one_of(c, &[initial]).or_else(|| one_of(c, SHARED))
}

pub(crate) static DEFS: &[Def] = &[
    Def::new(P::D, "none", path_data),
    Def::new(P::ColorInterpolation, "srgb", keywords!("auto", "srgb", "linearrgb")),
    Def::new(P::X, "0px", |c, ctx| lp(c, ctx, false)),
    Def::new(P::Y, "0px", |c, ctx| lp(c, ctx, false)),
    Def::new(P::Cx, "0px", |c, ctx| lp(c, ctx, false)),
    Def::new(P::Cy, "0px", |c, ctx| lp(c, ctx, false)),
    Def::new(P::R, "0px", |c, ctx| lp(c, ctx, true)),
    Def::new(P::Rx, "auto", auto_or_radius),
    Def::new(P::Ry, "auto", auto_or_radius),
    Def::new(P::TextDecorationFill, "match-text", decoration_paint),
    Def::new(P::TextDecorationStroke, "match-text", decoration_paint),
    Def::new(P::Fill, "rgb(0, 0, 0)", paint),
    Def::new(P::Stroke, "none", paint),
    Def::new(P::FillColor, "rgb(0, 0, 0)", crate::props_ext::color_or_current),
    Def::new(P::StrokeColor, "rgba(0, 0, 0, 0)", crate::props_ext::color_or_current),
    Def::new(P::FillRule, "nonzero", keywords!("nonzero", "evenodd")),
    Def::new(P::FillOpacity, "1", opacity),
    Def::new(P::StrokeOpacity, "1", opacity),
    Def::new(P::FloodOpacity, "1", crate::shapes_props::alpha_value),
    Def::new(P::StopOpacity, "1", opacity),
    Def::new(P::StrokeWidth, "1px", |c, ctx| stroke_length(c, ctx, true)),
    Def::new(P::StrokeDashoffset, "0px", |c, ctx| stroke_length(c, ctx, false)),
    Def::new(P::StrokeDasharray, "none", dasharray),
    Def::new(P::StrokeLinecap, "butt", keywords!("butt", "round", "square")),
    Def::new(P::StrokeLinejoin, "miter", keywords!("miter", "miter-clip", "round", "bevel", "arcs")),
    Def::new(P::StrokeMiterlimit, "4", miterlimit),
    Def::new(P::PaintOrder, "normal", paint_order),
    Def::new(P::MarkerStart, "none", marker),
    Def::new(P::MarkerMid, "none", marker),
    Def::new(P::MarkerEnd, "none", marker),
    Def::new(P::TextAnchor, "start", keywords!("start", "middle", "end")),
    Def::new(P::DominantBaseline, "auto", |c, _| same(baseline(c, "auto")?)),
    Def::new(P::AlignmentBaseline, "baseline", |c, _| same(baseline(c, "baseline")?)),
    Def::new(P::BaselineSource, "auto", keywords!("auto", "first", "last")),
    Def::new(P::BaselineShift, "0px", baseline_shift),
    Def::new(P::ShapeRendering, "auto", keywords!("auto", "optimizespeed", "crispedges", "geometricprecision")),
    Def::new(P::VectorEffect, "none", keywords!("none", "non-scaling-stroke", "non-scaling-size", "non-rotation", "fixed-position")),
    Def::new(P::StopColor, "rgb(0, 0, 0)", crate::props_ext::color_or_current),
];

/// The longhands of the `marker` shorthand.
pub(crate) const MARKERS: [P; 3] = [P::MarkerStart, P::MarkerMid, P::MarkerEnd];

/// `<length-percentage>`, `[0,∞]` when `non_negative` (a literal below zero is invalid, a
/// `calc()` clamps); the computed value has absolute lengths.
fn lp(c: &Comps<'_>, ctx: &LengthCtx, non_negative: bool) -> Option<Val> {
    if non_negative {
        return crate::shapes_props::non_negative_lp(c, ctx);
    }
    let [one] = c else { return None };
    let v = crate::calc::parse_length_percentage(one, ctx)?;
    Some(Val { spec: ser_lp(one)?, comp: lp_computed(&v) })
}

/// SVG path data has no fill-rule argument. Keep relative commands in
/// specified style and resolve them for computed geometry.
fn path_data(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(none) = one_of(c, &["none"]) { return same(none); }
    let [path] = c else { return None };
    let (name, args) = crate::values::comp_function(path)?;
    if !name.eq_ignore_ascii_case("path") || !matches!(crate::shorthand::trim(args), [Token::String(_)]) {
        return None;
    }
    Some(Val {
        spec: crate::clip_shape::parse_path_fn(args, false)?,
        comp: crate::clip_shape::parse_path_fn(args, true)?,
    })
}

fn auto_or_radius(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    one_of(c, &["auto"]).map_or_else(|| lp(c, ctx, true), same)
}

/// `<length-percentage> | <number>`: a number is a length in user units (px).
fn stroke_length(c: &Comps<'_>, ctx: &LengthCtx, non_negative: bool) -> Option<Val> {
    let [one] = c else { return None };
    let literal = !matches!(one, [Token::Function(_), ..]);
    if let Some(n) = crate::calc::parse_number(one, ctx) {
        if non_negative && literal && n < 0.0 {
            return None;
        }
        let spec = if literal { num(n) } else { crate::calc_serialize::serialize_math_fn(one)? };
        return Some(Val { spec, comp: px(if non_negative { n.max(0.0) } else { n }) });
    }
    lp(c, ctx, non_negative)
}

/// `none | [<length-percentage [0,∞]> | <number [0,∞]>]+#`, written with commas.
fn dasharray(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["none"]) {
        return same(w);
    }
    let toks = c.join(&Token::Whitespace);
    let (mut spec, mut comp) = (Vec::new(), Vec::new());
    for list in comma_items(&toks) {
        let items = split_components(list);
        (!items.is_empty()).then_some(())?;
        for item in items {
            let v = stroke_length(&[item], ctx, true)?;
            spec.push(v.spec);
            comp.push(v.comp);
        }
    }
    Some(Val { spec: spec.join(", "), comp: comp.join(", ") })
}

/// `<number [1,∞]>`.
fn miterlimit(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    let n = crate::calc::parse_number(one, ctx)?;
    let literal = !matches!(one, [Token::Function(_), ..]);
    if literal && n < 1.0 {
        return None;
    }
    let spec = if literal { num(n) } else { crate::calc_serialize::serialize_math_fn(one)? };
    Some(Val { spec, comp: num(n.max(1.0)) })
}

/// SVG paint opacity percentages retain their unit until computed value time.
fn opacity(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let mut value = crate::shapes_props::alpha_value(c, ctx)?;
    if matches!(c[0], [Token::Percentage(_)]) {
        value.spec = serialize(c[0]);
    }
    Some(value)
}

/// `normal | [fill || stroke || markers]`. Omitted layers are appended when painting.
fn paint_order(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let ws = words(c)?;
    if ws == ["normal"] {
        return same("normal".into());
    }
    if ws.is_empty() || ws.iter().enumerate().any(|(i, w)| {
        !matches!(w.as_str(), "fill" | "stroke" | "markers") || ws[..i].contains(w)
    }) {
        return None;
    }
    same(ws.join(" "))
}

/// `none | <url>`.
fn marker(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["none"]) {
        return same(w);
    }
    let [one] = c else { return None };
    same(crate::url_mod::plain_url_css(one)?)
}

fn decoration_paint(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    one_of(c, &["match-text"]).map_or_else(|| paint(c, ctx), same)
}

/// SVG 2 `<paint>`: `none | context-fill | context-stroke | <color> | <url> [none | <color>]?`.
fn paint(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["none", "context-fill", "context-stroke"]) {
        return same(w);
    }
    let [first, rest @ ..] = c else { return None };
    let Some(url) = crate::url_mod::plain_url_css(first) else {
        return if rest.is_empty() { crate::props_ext::color_or_current(c, ctx) } else { None };
    };
    match rest {
        [] => same(url),
        [fallback] if crate::shorthand::ident_in(fallback, &["none"]) => same(format!("{url} none")),
        [_] => {
            let fallback = crate::props_ext::color_or_current(rest, ctx)?;
            Some(Val { spec: format!("{url} {}", fallback.spec), comp: format!("{url} {}", fallback.comp) })
        }
        _ => None,
    }
}

/// `<length-percentage> | sub | super | top | center | bottom`.
fn baseline_shift(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    one_of(c, &["sub", "super", "top", "center", "bottom"]).map_or_else(|| lp(c, ctx, false), same)
}

pub(crate) const VERTICAL: [P; 3] = [P::BaselineSource, P::AlignmentBaseline, P::BaselineShift];

/// CSS Inline 3 §4: [ first | last ] || <alignment-baseline> || <baseline-shift>.
pub(crate) fn vertical_align(tokens: &[Token], ctx: &LengthCtx) -> Option<[Val; 3]> {
    let c = split_components(tokens);
    if !(1..=3).contains(&c.len()) { return None }
    let (mut source, mut align, mut shift) = (None, None, None);
    for token in c {
        let part = &[token];
        if let Some(word) = one_of(part, &["first", "last"]) {
            source.replace(word).is_none().then_some(())?;
        } else if let Some(word) = baseline(part, "baseline") {
            align.replace(word).is_none().then_some(())?;
        } else {
            shift.replace(baseline_shift(part, ctx)?).is_none().then_some(())?;
        }
    }
    Some([same(source.unwrap_or_else(|| "auto".into()))?, same(align.unwrap_or_else(|| "baseline".into()))?,
        shift.or_else(|| same("0px".into()))?])
}

pub(crate) fn format_vertical([source, align, shift]: [&str; 3]) -> String {
    let mut parts = Vec::new();
    if source != "auto" { parts.push(source); }
    if align != "baseline" { parts.push(align); }
    if shift != "0px" { parts.push(shift); }
    if parts.is_empty() { "baseline".into() } else { parts.join(" ") }
}

pub(crate) fn set_vertical(b: &mut BoxStyle, typed: VerticalAlign, rest: [Option<String>; 3]) {
    if b.misc.vertical_align != typed { b.misc_mut().vertical_align = typed; }
    for (id, value) in VERTICAL.into_iter().zip(rest) {
        b.set_extra(id, value);
    }
}

/// Keep CSS2's single-value form in the compact field used by layout and animation.
/// A compound value can carry a separate shift and source alongside the alignment.
pub(crate) fn apply_vertical(b: &mut BoxStyle, v: &[Token], ctx: &LengthCtx, line_height: f32) -> bool {
    use VerticalAlign as V;
    let keywords = [("baseline", V::Baseline), ("middle", V::Middle), ("text-top", V::TextTop),
        ("text-bottom", V::TextBottom), ("sub", V::Sub), ("super", V::Super), ("top", V::Top), ("bottom", V::Bottom)];
    let single = crate::shorthand::kw(v, &keywords).or_else(|| {
        let px = crate::shorthand::parse_lp(v, ctx)?.resolve(line_height);
        Some(if px == 0.0 { V::Baseline } else { V::Length(px) })
    });
    if let Some(typed) = single {
        set_vertical(b, typed, [None, None, None]);
        return true;
    }
    let Some(parts) = vertical_align(v, ctx) else { return false };
    let [source, align, shift] = parts.map(|part| part.comp);
    let typed = keywords.iter().find(|(k, _)| *k == align).map_or(V::Baseline, |(_, v)| *v);
    let source = (source != "auto").then_some(source);
    let align = (typed == V::Baseline && align != "baseline").then_some(align);
    let shift = (shift != "0px").then_some(shift);
    set_vertical(b, typed, [source, align, shift]);
    true
}

pub(crate) fn vertical_component(b: &BoxStyle, id: P) -> String {
    use VerticalAlign as V;
    if let Some(value) = b.ext.as_ref().and_then(|e| e.extra(id)) {
        return value.to_owned();
    }
    match (id, b.misc.vertical_align) {
        (P::AlignmentBaseline, v @ (V::Middle | V::TextTop | V::TextBottom))
        | (P::BaselineShift, v @ (V::Top | V::Bottom | V::Sub | V::Super)) => crate::cssom_serialize::keyword(v),
        (P::BaselineShift, V::Length(value)) => px(value),
        _ => crate::props_ext::def(id).unwrap().initial.to_owned(),
    }
}

/// A longhand replaces only its corresponding compact component.
pub(crate) fn override_vertical(b: &mut BoxStyle, id: P) {
    use VerticalAlign as V;
    if matches!((id, b.misc.vertical_align),
        (P::AlignmentBaseline, V::Middle | V::TextTop | V::TextBottom)
        | (P::BaselineShift, V::Top | V::Bottom | V::Sub | V::Super | V::Length(_)))
    {
        b.misc_mut().vertical_align = V::Baseline;
    }
}

/// Expands `marker`: one value for all three markers.
pub(crate) fn expand_marker(comps: &[&[Token]], out: &mut Vec<(P, Vec<Token>)>) -> bool {
    let [one] = comps else { return false };
    out.extend(MARKERS.map(|id| (id, one.to_vec())));
    true
}

/// `marker` from its longhands: their shared value, or nothing when they differ.
pub(crate) fn format_marker(values: [&str; 3]) -> Option<String> {
    (values[0] == values[1] && values[1] == values[2]).then(|| values[0].to_owned())
}

#[cfg(test)]
mod tests {
    use crate::props_ext::{def, parse};
    use crate::tokenizer::tokenize;
    use crate::values::LengthCtx;
    use crate::PropId as P;

    #[test]
    fn path_data_and_svg_hit_modes_keep_their_computed_values() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str, parent| engine.compute_style(El("path"), parent, &crate::parse_inline_style(css), Default::default());
        let a = style("d:path('M1 2 l3 4');pointer-events:visibleFill;color-interpolation:linearRGB", None);
        assert_eq!(read(&a, "d"), r#"path("M 1 2 L 4 6")"#);
        let b = style("", Some(&a));
        assert_eq!(read(&b, "d"), "none");
        assert_eq!(read(&b, "pointer-events"), "visiblefill");
        assert_eq!(read(&b, "color-interpolation"), "linearrgb");
        assert!(crate::validate_declaration("d", "path(evenodd, 'M1 2')").is_none());
    }

    #[test]
    fn text_decoration_paints_reset_and_stroke_shorthand_inherits() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str, parent| engine.compute_style(El("text"), parent, &crate::parse_inline_style(css), Default::default());
        let parent = style("text-decoration-fill: url(#a) red; text-decoration-stroke: context-fill; -webkit-text-stroke: blue 2px", None);
        assert_eq!(read(&parent, "text-decoration-fill"), "url(\"#a\") rgb(255, 0, 0)");
        assert_eq!(read(&parent, "text-decoration-stroke"), "context-fill");
        let child = style("", Some(&parent));
        assert_eq!(read(&child, "text-decoration-stroke"), "match-text");
        assert_eq!(read(&child, "text-decoration-fill"), "match-text");
        assert_eq!(read(&child, "-webkit-text-stroke"), "2px rgb(0, 0, 255)");
        let reset = style("color: red; -webkit-text-stroke: 3px", Some(&parent));
        assert_eq!(read(&reset, "-webkit-text-stroke"), "3px rgb(255, 0, 0)");
        assert!(crate::validate_declaration("-webkit-text-stroke", "2px 3px").is_none());
        assert!(crate::validate_declaration("text-decoration-fill", "none red").is_none());
    }

    #[test]
    fn vertical_align_orders_omits_and_resets_components() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str, parent| engine.compute_style(El("div"), parent, &crate::parse_inline_style(css), Default::default());
        for (input, expected) in [("0", "baseline"), ("0px baseline", "baseline"), ("middle 0", "middle"),
            ("super middle first", "first middle super"), ("1em last", "last 1em"), ("text-top first 10%", "first text-top 10%")]
        {
            assert_eq!(crate::get_inline_property(&format!("vertical-align:{input}"), "vertical-align"), expected);
        }
        for invalid in ["auto", "first last", "super 10px", "baseline middle", "last, bottom", "sub inherit"] {
            assert_eq!(crate::validate_declaration("vertical-align", invalid), None, "{invalid}");
        }
        let css = "font-size:20px;vertical-align:1em central first";
        assert_eq!(crate::get_inline_property(css, "baseline-shift"), "1em");
        assert_eq!(crate::get_inline_property(css, "baseline-source"), "first");
        assert_eq!(crate::get_inline_property("vertical-align:first sub;alignment-baseline:middle", "vertical-align"), "first middle sub");
        assert_eq!(crate::declared_longhands("vertical-align:sub"), ["baseline-source", "alignment-baseline", "baseline-shift"]);
        let first = style(css, None);
        assert_eq!(read(&first, "vertical-align"), "first central 20px");
        assert_eq!(read(&first, "alignment-baseline"), "central");
        assert_eq!(read(&first, "baseline-shift"), "20px");
        assert_eq!(read(&style("vertical-align:inherit", Some(&first)), "vertical-align"), "first central 20px");
        assert_eq!(read(&style("vertical-align:last middle sub;alignment-baseline:initial", None), "vertical-align"), "last sub");
        assert_eq!(read(&style("vertical-align:super;baseline-shift:5px", None), "vertical-align"), "5px");
        assert_eq!(read(&style("baseline-source:first;alignment-baseline:central;vertical-align:0", None), "vertical-align"), "baseline");
        let percent = style("font-size:20px;vertical-align:middle calc(10% + 1em)", None);
        assert_eq!(read(&percent, "baseline-shift"), "calc(10% + 20px)");
        assert_eq!(read(&style("vertical-align:inherit", Some(&percent)), "vertical-align"), "middle calc(10% + 20px)");
        assert_eq!(read(&style("line-height:calc(1px - 1em)", None), "line-height"), "0px");
        assert_eq!(read(&style("line-height:2;line-height:-3", None), "line-height"), "32px");
    }

    #[test]
    fn svg_longhands_parse_and_compute() {
        let ctx = LengthCtx { font_size: 16.0, ..LengthCtx::default() };
        let val = |id: P, v: &str| parse(def(id).expect("svg longhand"), &tokenize(v), &ctx).map(|v| (v.spec, v.comp));
        let ok = |id: P, v: &str, spec: &str, comp: &str| assert_eq!(val(id, v), Some((spec.into(), comp.into())), "{id:?}: {v}");
        ok(P::StrokeWidth, "10", "10", "10px");
        ok(P::StrokeWidth, "calc(-5px)", "calc(-5px)", "0px");
        ok(P::StrokeDashoffset, "-3", "-3", "-3px");
        ok(P::StrokeDasharray, "5% 1em, 2", "5%, 1em, 2", "5%, 16px, 2px");
        ok(P::FloodOpacity, "50%", "0.5", "0.5");
        ok(P::FloodOpacity, "210%", "2.1", "1");
        for id in [P::FillOpacity, P::StrokeOpacity, P::StopOpacity] {
            ok(id, "50%", "50%", "0.5");
            ok(id, "210%", "210%", "1");
        }
        ok(P::PaintOrder, "stroke", "stroke", "stroke");
        ok(P::PaintOrder, "fill", "fill", "fill");
        ok(P::PaintOrder, "fill stroke", "fill stroke", "fill stroke");
        ok(P::PaintOrder, "markers stroke", "markers stroke", "markers stroke");
        ok(P::Rx, "auto", "auto", "auto");
        ok(P::Cx, "2em", "2em", "32px");
        ok(P::BaselineShift, "super", "super", "super");
        ok(P::MarkerStart, "url(#m)", "url(\"#m\")", "url(\"#m\")");
        for (id, bad) in [(P::StrokeWidth, "-1px"), (P::R, "-1px"), (P::StrokeMiterlimit, "0.5"), (P::PaintOrder, "fill fill"),
            (P::StrokeDasharray, "1px,"), (P::StrokeLinejoin, "square"), (P::BaselineShift, "auto")] {
            assert!(val(id, bad).is_none(), "{id:?}: {bad} must be invalid");
        }
        assert_eq!(super::format_marker(["none", "none", "none"]).as_deref(), Some("none"));
        assert_eq!(super::format_marker(["none", "url(\"#a\")", "none"]), None);
    }
}
