#![forbid(unsafe_code)]
//! SVG 2 presentation & CSS style application.
//! Handles inheritance properly (non-inherited `opacity`, `filter`, `clip-path`, `mask`,
//! `transform-*`), preserves inherited values on invalid tokens or `inherit`, and parses
//! full SVG 2 paint/stroke/font/mask/filter properties.

use crate::color::{parse_color_with_current, parse_css_color, CssColor};
use crate::document::{
    DominantBaseline, PaintLayer, PaintOrder, SvgMaskRef, SvgPaint, SvgStyle, TextAnchor,
};
use crate::filter::{parse_backdrop_filter_list, parse_filter_list};
use crate::path::{FillRule, LineCap, LineJoin};
use crate::transform::{
    parse_rotate_prop, parse_scale_prop, parse_transform_box, parse_transform_origin,
    parse_translate_prop, TransformBox,
};
use crate::values::{
    parse_alpha, parse_clip_path_spec, parse_f32, parse_len, parse_paint_spec, parse_url_ref,
    LenContext, SvgLen,
};
use std::collections::HashMap;

/// Applies cascaded property map onto a child style derived from `parent_style`.
pub fn apply_props_to_style(
    parent_style: &SvgStyle,
    props: &HashMap<String, String>,
    is_root: bool,
) -> SvgStyle {
    let mut style = parent_style.clone();

    // Non-inherited properties reset on every element per SVG 2 / CSS spec:
    style.opacity = 1.0;
    style.non_scaling_stroke = false;
    style.filter = None;
    style.filter_steps.clear();
    style.backdrop_filter_steps.clear();
    style.clip_path = None;
    style.mask = None;
    style.transform_origin = None;
    style.transform_box = TransformBox::ViewBox;
    style.parent_perspective = parent_style.perspective.map(|d| (d, parent_style.perspective_origin.0, parent_style.perspective_origin.1));
    style.perspective = None;
    style.perspective_origin = (SvgLen::Pct(50.0), SvgLen::Pct(50.0));
    style.translate = None;
    style.rotate = None;
    style.scale = None;
    if !is_root {
        style.display_none = false;
    }

    // `color` first so `currentColor` inside `filter`/`drop-shadow` sees this element's color.
    if let Some(v) = props.get("color") {
        match parse_css_color(v) {
            Some(CssColor::Rgba(r, g, b, a)) => style.color = (r, g, b, a),
            Some(CssColor::Inherit) | Some(CssColor::CurrentColor) | None => {}
        }
    }

    if let Some(v) = props.get("fill") {
        if let Some(spec) = parse_paint_spec(v) {
            let (legacy, fb) = spec.to_legacy();
            style.fill = Some(legacy);
            style.fill_fallback = fb;
        }
    }
    if let Some(v) = props.get("fill-opacity").and_then(|s| parse_alpha(s)) {
        style.fill_opacity = v;
    }
    if let Some(v) = props.get("fill-rule") {
        if let Some(r) = parse_fill_rule(v) {
            style.fill_rule = r;
        }
    }
    if let Some(v) = props.get("clip-rule") {
        if let Some(r) = parse_fill_rule(v) {
            style.clip_rule = r;
        }
    }

    if let Some(v) = props.get("stroke") {
        if let Some(spec) = parse_paint_spec(v) {
            let (legacy, fb) = spec.to_legacy();
            style.stroke = Some(legacy);
            style.stroke_fallback = fb;
        }
    }
    if let Some(v) = props.get("stroke-opacity").and_then(|s| parse_alpha(s)) {
        style.stroke_opacity = v;
    }
    if let Some(v) = props.get("stroke-width").and_then(|s| parse_len(s)) {
        let px = v.resolve_ctx(LenContext { basis: 100.0, font_size: style.font_size, root_font_size: 16.0 });
        if px >= 0.0 {
            style.stroke_width_len = v;
            style.stroke_width = px;
        }
    }
    if let Some(v) = props.get("stroke-linecap") {
        if let Some(cap) = parse_linecap(v) {
            style.stroke_linecap = cap;
        }
    }
    if let Some(v) = props.get("stroke-linejoin") {
        if let Some(join) = parse_linejoin(v) {
            style.stroke_linejoin = join;
        }
    }
    if let Some(m) = props.get("stroke-miterlimit").and_then(|s| parse_f32(s)).filter(|m| *m >= 1.0) {
        style.stroke_miterlimit = m;
    }
    if let Some(v) = props.get("stroke-dasharray") {
        let vt = v.trim();
        if vt.eq_ignore_ascii_case("none") {
            style.stroke_dasharray = None;
            style.stroke_dasharray_lens.clear();
        } else if !vt.eq_ignore_ascii_case("inherit") {
            let lens: Vec<SvgLen> = vt
                .split(|c: char| c == ',' || c.is_ascii_whitespace())
                .filter(|s| !s.is_empty())
                .filter_map(parse_len)
                .collect();
            if !lens.is_empty() {
                let f32s: Vec<f32> = lens.iter().map(|l| l.resolve(100.0).max(0.0)).collect();
                style.stroke_dasharray = Some(f32s);
                style.stroke_dasharray_lens = lens;
            }
        }
    }
    if let Some(v) = props.get("stroke-dashoffset").and_then(|s| parse_len(s)) {
        style.stroke_dashoffset_len = v;
        style.stroke_dashoffset = v.resolve(100.0);
    }
    if let Some(v) = props.get("vector-effect") {
        style.non_scaling_stroke = v.trim().eq_ignore_ascii_case("non-scaling-stroke");
    }

    if let Some(v) = props.get("opacity").and_then(|s| parse_alpha(s)) {
        style.opacity = v;
    }
    if let Some(v) = props.get("display") {
        if v.trim().eq_ignore_ascii_case("none") {
            style.display_none = true;
        }
    }
    if let Some(v) = props.get("visibility") {
        match v.trim().to_ascii_lowercase().as_str() {
            "hidden" | "collapse" => style.visible = false,
            "visible" => style.visible = true,
            _ => {}
        }
    }

    if let Some(v) = props.get("data-shader-id").and_then(|s| parse_f32(s)) {
        style.shader_id = v;
    }
    if let Some(v) = props.get("clip-path") {
        style.clip_path = parse_clip_path_spec(v);
    }
    style.mask = parse_mask_ref(props);

    if let Some(v) = props.get("font") {
        apply_font_shorthand(v, &mut style);
    }
    if let Some(v) = props.get("font-size").and_then(|s| parse_len(s)) {
        let px = v.resolve_ctx(LenContext {
            basis: style.font_size,
            font_size: style.font_size,
            root_font_size: 16.0,
        });
        if px > 0.0 {
            style.font_size = px;
        }
    }
    if let Some(v) = props.get("font-family") {
        style.font_families = v
            .split(',')
            .map(|f| f.trim().trim_matches(|c| c == '"' || c == '\'').to_owned())
            .filter(|f| !f.is_empty())
            .collect();
    }
    if let Some(v) = props.get("text-anchor") {
        style.text_anchor = match v.trim().to_ascii_lowercase().as_str() {
            "middle" => TextAnchor::Middle,
            "end" => TextAnchor::End,
            _ => TextAnchor::Start,
        };
    }
    if let Some(v) = props.get("dominant-baseline") {
        style.dominant_baseline = match v.trim().to_ascii_lowercase().as_str() {
            "alphabetic" => DominantBaseline::Alphabetic,
            "central" => DominantBaseline::Central,
            "middle" => DominantBaseline::Middle,
            "hanging" => DominantBaseline::Hanging,
            "text-top" => DominantBaseline::TextTop,
            "text-bottom" => DominantBaseline::TextBottom,
            "ideographic" => DominantBaseline::Ideographic,
            "mathematical" => DominantBaseline::Mathematical,
            _ => DominantBaseline::Auto,
        };
    }
    if let Some(v) = props.get("paint-order") {
        style.paint_order = parse_paint_order(v);
    }

    if let Some(v) = props.get("transform-origin") {
        style.transform_origin = parse_transform_origin(v);
    }
    if let Some(v) = props.get("perspective") {
        style.perspective = crate::transform_3d::parse_perspective_prop(v);
    }
    if let Some(origin) = props.get("perspective-origin").and_then(|v| parse_transform_origin(v)) {
        style.perspective_origin = origin;
    }
    if let Some(v) = props.get("transform-box") {
        style.transform_box = parse_transform_box(v);
    }
    if let Some(v) = props.get("translate") {
        style.translate = parse_translate_prop(v);
    }
    if let Some(v) = props.get("rotate") {
        style.rotate = parse_rotate_prop(v);
    }
    if let Some(v) = props.get("scale") {
        style.scale = parse_scale_prop(v);
    }

    if let Some(v) = props.get("filter") {
        style.filter = parse_url_ref(v);
        style.filter_steps = parse_filter_list(v, style.color);
    }
    if let Some(v) = props.get("backdrop-filter") {
        style.backdrop_filter_steps = parse_backdrop_filter_list(v, style.color);
    }

    if let Some(v) = props.get("marker") {
        let id = parse_url_ref(v);
        style.marker_start = id.clone();
        style.marker_mid = id.clone();
        style.marker_end = id;
    }
    if let Some(v) = props.get("marker-start") {
        style.marker_start = parse_url_ref(v);
    }
    if let Some(v) = props.get("marker-mid") {
        style.marker_mid = parse_url_ref(v);
    }
    if let Some(v) = props.get("marker-end") {
        style.marker_end = parse_url_ref(v);
    }

    style
}

/// Compatibility helper: parses an SVG paint string into legacy `SvgPaint`.
pub fn parse_svg_paint(s: &str) -> Option<SvgPaint> {
    parse_paint_spec(s).map(|spec| spec.to_legacy().0)
}

fn parse_linecap(s: &str) -> Option<LineCap> {
    match s.trim().to_ascii_lowercase().as_str() {
        "butt" => Some(LineCap::Butt),
        "round" => Some(LineCap::Round),
        "square" => Some(LineCap::Square),
        _ => None,
    }
}

fn parse_linejoin(s: &str) -> Option<LineJoin> {
    match s.trim().to_ascii_lowercase().as_str() {
        "miter" | "miter-clip" | "arcs" => Some(LineJoin::Miter),
        "round" => Some(LineJoin::Round),
        "bevel" => Some(LineJoin::Bevel),
        _ => None,
    }
}

fn parse_fill_rule(s: &str) -> Option<FillRule> {
    match s.trim().to_ascii_lowercase().as_str() {
        "evenodd" => Some(FillRule::EvenOdd),
        "nonzero" => Some(FillRule::NonZero),
        _ => None,
    }
}

fn apply_font_shorthand(v: &str, style: &mut SvgStyle) {
    let parts: Vec<&str> = v.split_ascii_whitespace().collect();
    for (idx, tok) in parts.iter().enumerate() {
        let size_tok = tok.split('/').next().unwrap_or(tok);
        if let Some(SvgLen::Px(px)) = parse_len(size_tok) {
            if px > 0.0 {
                style.font_size = px;
                if idx + 1 < parts.len() {
                    style.font_families = parts[idx + 1..]
                        .join(" ")
                        .split(',')
                        .map(|f| f.trim().trim_matches(|c| c == '"' || c == '\'').to_owned())
                        .filter(|f| !f.is_empty())
                        .collect();
                }
                break;
            }
        }
    }
}

fn parse_paint_order(s: &str) -> PaintOrder {
    let s = s.trim();
    if s.eq_ignore_ascii_case("normal") {
        return PaintOrder::Normal;
    }
    let mut order = Vec::new();
    for tok in s.split_ascii_whitespace() {
        let layer = match tok.to_ascii_lowercase().as_str() {
            "fill" => PaintLayer::Fill,
            "stroke" => PaintLayer::Stroke,
            "markers" => PaintLayer::Markers,
            _ => return PaintOrder::Normal,
        };
        if !order.contains(&layer) {
            order.push(layer);
        }
    }
    if order.is_empty() {
        return PaintOrder::Normal;
    }
    for def in [PaintLayer::Fill, PaintLayer::Stroke, PaintLayer::Markers] {
        if !order.contains(&def) {
            order.push(def);
        }
    }
    PaintOrder::Custom([order[0], order[1], order[2]])
}

fn parse_mask_ref(props: &HashMap<String, String>) -> Option<SvgMaskRef> {
    let mask_raw = props.get("mask").map(|s| s.trim().to_owned());
    let mask_image = props.get("mask-image").map(|s| s.trim().to_owned());
    let has_any = mask_raw.as_deref().is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"))
        || mask_image.as_deref().is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"));
    if !has_any {
        return None;
    }
    let url_id = mask_image
        .as_deref()
        .and_then(parse_url_ref)
        .or_else(|| mask_raw.as_deref().and_then(parse_url_ref));
    let mut raw_props = Vec::new();
    for key in [
        "mask",
        "mask-image",
        "mask-mode",
        "mask-position",
        "mask-size",
        "mask-repeat",
        "mask-clip",
        "mask-origin",
        "mask-composite",
    ] {
        if let Some(val) = props.get(key) {
            raw_props.push((key.to_owned(), val.clone()));
        }
    }
    Some(SvgMaskRef { url_id, raw_props })
}

pub(crate) fn parse_css_bg_color(val: &str) -> Option<(f32, f32, f32, f32)> {
    let v = val.trim();
    if let Some(c) = parse_color_with_current(v, (0.0, 0.0, 0.0, 1.0)) {
        return Some(c);
    }
    v.split_ascii_whitespace()
        .find_map(|tok| parse_color_with_current(tok, (0.0, 0.0, 0.0, 1.0)))
}
