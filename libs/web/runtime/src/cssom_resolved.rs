#![forbid(unsafe_code)]
//! Resolved values for `getComputedStyle` (CSSOM §9): the on-demand cascade
//! of unstyled elements, pseudo-element styles and the layout-dependent
//! resolved-value dispatch, split from `cssom_js.rs`.

use super::node_of;
use crate::dom_adapter::DomElement;
use crate::js_host::{with_host, HostClass, WebHost};
use crate::tree_build::layout_id;
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_css::{
    parse_inline_style, serialize_computed_property_with_grid_range, BoxSizing, ComputedStyle, Display, Position, PseudoElement,
    PropId, StyleEngine,
};
use makepad_web_layout::{PaintContent, PaintNode};
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_types::{Rect, Size};
use std::ops::Range;

/// The style of an element, cascaded on demand when the style pass skipped
/// it (inside `display: none`), from its nearest styled ancestor down.
pub(crate) fn element_style(h: &WebHost, n: NodeId) -> Option<ComputedStyle> {
    if let Some(s) = h.styles.elements.get(&n) {
        return Some(s.clone());
    }
    let dom = &h.page.dom;
    dom.element_data(n)?;
    let mut chain = vec![n];
    let mut style = None;
    for a in dom.ancestors(n) {
        if dom.element_data(a).is_none() {
            break;
        }
        if let Some(s) = h.styles.elements.get(&a) {
            style = Some(s.clone());
            break;
        }
        chain.push(a);
    }
    // The top of a shadow tree inherits from its host.
    let root = dom.subtree_root(n);
    if let Some(host) = dom.shadow_host(root).filter(|_| style.is_none() && dom.parent(chain[chain.len() - 1]) == Some(root)) {
        style = element_style(h, host);
    }
    let vp = h.media_ctx();
    with_engine(h, n, |engine| {
        for &node in chain.iter().rev() {
            let inline = dom.element_data(node).and_then(|e| e.attr("style")).map(parse_inline_style).unwrap_or_default();
            style = Some(engine.compute_style(DomElement::new(dom, node).with_top_layer(h.media.top_layer_set()), style.as_ref(), &inline, vp));
        }
    });
    style
}

/// Runs `f` with the engine `n` is matched in: its shadow tree's (a bare
/// user-agent one for a tree without), never the document's for an element
/// in a shadow tree, as the style pass picks it.
pub(crate) fn with_engine<R>(h: &WebHost, n: NodeId, f: impl FnOnce(&StyleEngine) -> R) -> R {
    let _lang = h.page.lang_scope();
    let root = h.page.dom.subtree_root(n);
    if h.page.dom.shadow_host(root).is_none() { return f(&h.engine); }
    match h.shadow.shadow_engines.get(&root) { Some(engine) => f(engine), None => f(&StyleEngine::new()) }
}

/// `pseudo`: 0 the element, 1 `::before`, 2 `::after`, 4 `::first-line`, 5 `::first-letter`, 6 `::marker`, 7 `::placeholder`, 8 `::selection`.
pub(crate) fn style_for(h: &WebHost, n: NodeId, pseudo: u64) -> Option<ComputedStyle> {
    if pseudo == 9 {
        return crate::cssom_runtime::backdrop_computed_style(h, n);
    }
    let mut element = element_style(h, n)?;
    if pseudo == 0 {
        // CSS Position 4 §4.3: elements in the top layer with position: sticky compute to absolute.
        if element.box_style.position == Position::Sticky
            && (h.media.modal_dialogs.contains(&n) || h.media.open_popovers.contains(&n))
        {
            element.box_style.position = Position::Absolute;
        }
        return Some(element);
    }
    let which = crate::cssom_extra::pseudo_from_code(pseudo)?;
    let carousel_pe = matches!(which, PseudoElement::ScrollMarkerGroup | PseudoElement::ScrollMarker)
        || which.is_scroll_button();
    if carousel_pe && h.page.traits.carousel {
        if let Some(style) = crate::tree_build::carousel::carousel_pseudo_style(h, n, which) {
            return Some(style);
        }
    }
    if matches!(which, PseudoElement::FirstLine | PseudoElement::FirstLetter)
        && matches!(
            element.box_style.display,
            Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
        )
    {
        return Some(ComputedStyle {
            inherited: element.inherited.clone(),
            box_style: Default::default(),
            custom_properties: element.custom_properties.clone(),
        });
    }
    let cached = match which {
        PseudoElement::Before => h.styles.before.get(&n),
        PseudoElement::After => h.styles.after.get(&n),
        PseudoElement::Marker => h.styles.marker.get(&n),
        _ => None,
    };
    if let Some(s) = cached {
        let mut style = s.clone();
        crate::cssom_extra::adjust_pseudo_display(which, &mut style);
        return Some(style);
    }
    let generated = with_engine(h, n, |e| {
        let el = DomElement::new(&h.page.dom, n).with_top_layer(h.media.top_layer_set());
        if carousel_pe {
            let cq = crate::tree_build::carousel::pseudo_containers(&h.styles, &h.base_styles, &h.page.dom, h.page.doc, n, e.has_dynamic_container_queries());
            e.compute_pseudo_style_scoped_cq(el, which, &element, h.media_ctx(), Default::default(), makepad_web_css::ContainerScope { ancestors: &cq })
        } else {
            e.compute_pseudo_style(el, which, &element, h.media_ctx())
        }
    });
    let mut style = generated.unwrap_or_else(|| ComputedStyle {
        inherited: element.inherited.clone(),
        box_style: Default::default(),
        custom_properties: element.custom_properties.clone(),
    });
    crate::cssom_extra::adjust_pseudo_display(which, &mut style);
    Some(style)
}

/// A `getComputedStyle` value: the id holds the element and, in bits 32 and up,
/// the pseudo-element code (`cssom_extra::pseudo_code`).
pub(crate) fn computed_property(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let lower;
    let key = if key.starts_with("--") { key } else { lower = key.to_ascii_lowercase(); &lower };
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::ComputedStyle)?;
        let (n, pseudo) = (node_of(id), id >> 32);
        h.ensure_layout_for_js();
        if pseudo == 3 {
            return Ok(vm.new_string(""));
        }
        if !h.page.dom.is_connected(h.page.doc, n) {
            if let Some(v) = crate::cssom_extra::iframe_computed_property(h, n, pseudo, key) {
                return Ok(vm.new_string(&v));
            }
            return Ok(vm.new_string(""));
        }
        let Some(style) = style_for(h, n, pseudo) else { return Ok(vm.new_string("")) };
        let layout = if pseudo == 0 && style.box_style.display != Display::Contents {
            h.paint_tree.find(layout_id(n))
        } else { None };
        // CSSOM §4.4: `display: contents` generates no box; margin/padding % resolve as computed values.
        if style.box_style.display == Display::Contents {
            let side = |k: &str| match k { "top" => Some(0), "right" => Some(1), "bottom" => Some(2), "left" => Some(3), _ => None };
            if let Some(s) = key.strip_prefix("margin-").and_then(side) {
                if let makepad_web_css::LengthOrAuto::Length(makepad_web_css::LengthPercentage::Percent(p)) = style.box_style.margin.side(s) {
                    return Ok(vm.new_string(&format!("{p}%")));
                }
            } else if let Some(s) = key.strip_prefix("padding-").and_then(side) {
                if let makepad_web_css::LengthPercentage::Percent(p) = style.box_style.padding.side(s) {
                    return Ok(vm.new_string(&format!("{p}%")));
                }
            }
        }
        let cb = if pseudo == 0
            && style.box_style.position == Position::Sticky
            && matches!(key, "top" | "bottom" | "left" | "right" | "inset")
        {
            h.paint_tree
                .index_of(layout_id(n))
                .map_or(h.viewport, |idx| crate::cssom_runtime::sticky_scroll_cb(&h.paint_tree, idx, h.viewport))
        } else {
            layout
                .and_then(|l| l.parent.map(|p| (l, &h.paint_tree.nodes[p])))
                .map_or(h.viewport, |(l, parent)| grid_item_cb(l, parent))
        };
        let grid = layout.and_then(used_grid);
        if let Some(l) = layout {
            if trimmed_margin(l, key) && is_flex_or_grid_item(h, n, &style, true) {
                return Ok(vm.new_string("0px"));
            }
            let parent = l.parent.map(|p| &h.paint_tree.nodes[p]);
            if let Some(m) = crate::cssom_runtime::used_auto_margin(&style, l, parent, h.viewport, key) {
                return Ok(vm.new_string(&m));
            }
        }
        if let Some(l) = layout.filter(|_| !matches!(style.box_style.display, Display::Inline | Display::Contents)) {
            let pad = match key {
                "padding-top" => Some((l.content_box.y - l.padding_box.y).max(0.0)),
                "padding-right" => Some((l.padding_box.right() - l.content_box.right()).max(0.0)),
                "padding-bottom" => Some((l.padding_box.bottom() - l.content_box.bottom()).max(0.0)),
                "padding-left" => Some((l.content_box.x - l.padding_box.x).max(0.0)),
                _ => None,
            };
            // An absolute padding's used value is its computed value; taking it from the
            // box rects would only add float error.
            let absolute = ["padding-top", "padding-right", "padding-bottom", "padding-left"].iter()
                .position(|k| *k == key)
                .is_some_and(|s| matches!(style.box_style.padding.side(s), makepad_web_css::LengthPercentage::Px(_)));
            if let Some(p) = pad.filter(|_| !absolute) {
                return Ok(vm.new_string(&format_css_px(p)));
            }
        }
        if let Some(v) = layout.and_then(|l| resolved_box_size(&style, l, key)) {
            return Ok(vm.new_string(&v));
        }
        // An SVG element without a CSS box resolves `transform` percentages against its
        // `transform-box` (CSS Transforms 1 §2).
        let svg_box = matches!(key, "transform" | "transform-origin").then(|| svg_reference_box(h, n, &style)).flatten();
        let border_box = svg_box.or(layout.map(|l| l.border_box));
        let mut v = serialize_computed_property_with_grid_range(&style, border_box, layout.map(|l| l.content_box), cb, grid, key);
        if v == "auto" && pseudo == 0 && matches!(key, "min-width" | "min-height" | "min-inline-size" | "min-block-size")
            && !is_flex_or_grid_item(h, n, &style, layout.is_some())
        {
            // CSS Sizing 3 §5.2: `auto` resolves to 0 on a box that is not a flex or grid item.
            v = "0px".into();
        }
        if key == "transform" && (v.starts_with("matrix(") || v.starts_with("matrix3d(")) {
            v = crate::cssom_runtime::format_transform_matrix(&v);
        } else if v.is_empty() && key == "flood-opacity" {
            v = crate::cssom_runtime::computed_flood_opacity(&h.page.dom, n);
        } else if v.contains("url(") || v.contains("src(") {
            v = crate::cssom_runtime::resolve_computed_urls(key, &v, &h.page.base);
        }
        Ok(vm.new_string(&v))
    })
}

/// The reference box of an SVG element inside an `<svg>` (CSS Transforms 1 §2): `view-box`,
/// the initial `transform-box`, is the nearest SVG viewport; the other boxes are the
/// element's geometry bounds. Only the size matters, percentages being offsets in it.
/// `None` for elements outside SVG content or a geometry this does not size.
fn svg_reference_box(h: &WebHost, n: NodeId, style: &ComputedStyle) -> Option<Rect> {
    let dom = &h.page.dom;
    let el = dom.element_data(n).filter(|e| e.ns == Namespace::Svg)?;
    dom.parent(n).and_then(|p| dom.element_data(p)).filter(|p| p.ns == Namespace::Svg)?;
    let viewport = svg_viewport(h, n);
    let view_box = style.box_style.ext.as_ref().and_then(|e| e.extra(PropId::TransformBox)).is_none();
    let (w, hgt) = if view_box { viewport? } else {
        let len = |name: &str, base: Option<f32>| svg_length(el.attr(name), base);
        let (vw, vh) = (viewport.map(|v| v.0), viewport.map(|v| v.1));
        match el.tag.as_str() {
            "rect" | "image" | "foreignObject" | "use" | "svg" => (len("width", vw)?, len("height", vh)?),
            "circle" => { let r = len("r", vw)?; (2.0 * r, 2.0 * r) }
            "ellipse" => (2.0 * len("rx", vw)?, 2.0 * len("ry", vh)?),
            "line" => {
                let at = |name: &str, base| len(name, base).unwrap_or(0.0);
                ((at("x2", vw) - at("x1", vw)).abs(), (at("y2", vh) - at("y1", vh)).abs())
            }
            _ => return None,
        }
    };
    Some(Rect::new(0.0, 0.0, w, hgt))
}

/// The size of the SVG viewport `n` is in: its nearest `<svg>` ancestor's `viewBox`, else that
/// element's size (its CSS box for an outermost `<svg>`, its `width` / `height`, 100% by
/// default, for a nested one).
fn svg_viewport(h: &WebHost, n: NodeId) -> Option<(f32, f32)> {
    let dom = &h.page.dom;
    let mut at = dom.parent(n);
    while let Some(a) = at {
        let e = dom.element_data(a).filter(|e| e.ns == Namespace::Svg)?;
        if e.tag == "svg" {
            let vb: Vec<f32> = e.attr("viewBox").unwrap_or("").split(|c: char| c == ',' || c.is_ascii_whitespace())
                .filter(|s| !s.is_empty()).map_while(|s| s.parse().ok()).collect();
            if let [_, _, w, hgt] = vb[..] {
                return (w > 0.0 && hgt > 0.0).then_some((w, hgt));
            }
            if let Some(l) = h.paint_tree.find(layout_id(a)) {
                return Some((l.content_box.width, l.content_box.height));
            }
            let outer = svg_viewport(h, a);
            let side = |name: &str, base: Option<f32>| svg_length(Some(e.attr(name).unwrap_or("100%")), base);
            return Some((side("width", outer.map(|o| o.0))?, side("height", outer.map(|o| o.1))?));
        }
        at = dom.parent(a);
    }
    None
}

/// An SVG length attribute in px: a number, `px`, or a percentage of `base`.
fn svg_length(v: Option<&str>, base: Option<f32>) -> Option<f32> {
    let v = v?.trim();
    if let Some(p) = v.strip_suffix('%') {
        return Some(p.trim().parse::<f32>().ok()? / 100.0 * base?);
    }
    v.strip_suffix("px").unwrap_or(v).trim().parse().ok().filter(|x: &f32| x.is_finite())
}

/// Whether `n` is a flex or grid item: it has a box, is in flow, and its nearest ancestor
/// with a box (`display: contents` ones are skipped) is a flex or grid container.
fn is_flex_or_grid_item(h: &WebHost, n: NodeId, style: &ComputedStyle, has_box: bool) -> bool {
    if !has_box || matches!(style.box_style.position, Position::Absolute | Position::Fixed) {
        return false;
    }
    let dom = &h.page.dom;
    let mut p = dom.parent(n);
    while let Some(node) = p.filter(|&p| dom.element_data(p).is_some()) {
        let Some(parent) = element_style(h, node) else { return false };
        if parent.box_style.display != Display::Contents {
            return matches!(parent.box_style.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid);
        }
        p = dom.parent(node);
    }
    false
}

/// The used grid of a grid container for the resolved `grid-template-*` values: every
/// track, implicit ones included, and the explicit ranges among them (CSS Grid 2 §7.2.6).
/// A box laid out without the full track list exposes its explicit tracks alone.
pub(crate) fn used_grid(l: &PaintNode) -> Option<(&[f32], &[f32], Range<usize>, Range<usize>)> {
    if let (Some((c, r)), Some((ec, er))) = (l.grid_all_tracks.as_ref(), l.grid_explicit_range.as_ref()) {
        return Some((c.as_slice(), r.as_slice(), ec.clone(), er.clone()));
    }
    l.grid_tracks.as_ref().map(|(c, r)| (c.as_slice(), r.as_slice(), 0..c.len(), 0..r.len()))
}

/// CSS Box 4 §3.2: a flex or grid item's margin that `margin-trim` discarded resolves to
/// zero, `auto` included; a block container's trimmed child keeps its used value, as a
/// collapsed margin does (§3.3). Layout records the trimmed side's original margin, so any
/// non-zero entry marks it; callers check that the box is a flex or grid item.
pub(crate) fn trimmed_margin(l: &PaintNode, key: &str) -> bool {
    let t = &l.trimmed_margins;
    match key {
        "margin-top" => t.top != 0.0,
        "margin-right" => t.right != 0.0,
        "margin-bottom" => t.bottom != 0.0,
        "margin-left" => t.left != 0.0,
        _ => false,
    }
}

/// CSSOM §9.1: `width`/`height` resolve to the used size of every box but a
/// non-replaced inline. The serializer covers block-level boxes; this covers an
/// inline replaced element (`<img>`, `<svg>`, `<canvas>`, `<video>`, `<iframe>`).
/// Cost: O(1).
pub(crate) fn resolved_box_size(style: &ComputedStyle, layout: &PaintNode, key: &str) -> Option<String> {
    if !matches!(key, "width" | "height") || style.box_style.display != Display::Inline {
        return None;
    }
    if matches!(layout.content, PaintContent::Box | PaintContent::Inline) {
        return None;
    }
    let r = if style.box_style.box_sizing == BoxSizing::BorderBox { layout.border_box } else { layout.content_box };
    Some(format_css_px(if key == "width" { r.width } else { r.height }))
}

pub(crate) fn format_css_px(v: f32) -> String {
    let v = if v.abs() < 1e-4 { 0.0 } else { v };
    if (v - v.round()).abs() < 1e-4 {
        format!("{}px", v.round() as i64)
    } else {
        let s = format!("{v:.6}");
        format!("{}px", s.trim_end_matches('0').trim_end_matches('.'))
    }
}

pub(crate) fn grid_item_cb(l: &makepad_web_layout::PaintNode, parent: &makepad_web_layout::PaintNode) -> Size {
    let pr = parent.content_box;
    let fallback = Size::new(pr.width, pr.height);
    if matches!(l.style.box_style.position, Position::Absolute | Position::Fixed) {
        return fallback;
    }
    let Some((cols, rows)) = parent.grid_tracks.as_ref() else {
        return fallback;
    };
    let col_gap = parent.style.box_style.column_gap.resolve(pr.width).max(0.0);
    let row_gap = parent.style.box_style.row_gap.resolve(pr.height).max(0.0);
    let area_axis = |tracks: &[f32], gap: f32, origin: f32, start: f32, end: f32| -> Option<f32> {
        if tracks.is_empty() { return None; }
        let mut ranges = Vec::with_capacity(tracks.len());
        let mut cursor = origin;
        for (i, &sz) in tracks.iter().enumerate() {
            if i > 0 { cursor += gap; }
            ranges.push((cursor, cursor + sz));
            cursor += sz;
        }
        let eps = 0.5;
        let first = ranges.iter().position(|&(_, te)| start < te - eps)
            .or_else(|| ranges.iter().position(|&(_, te)| start <= te + eps))
            .unwrap_or(ranges.len() - 1);
        let last = ranges.iter().rposition(|&(ts, _)| end > ts + eps)
            .unwrap_or(first)
            .max(first);
        Some((ranges[last].1 - ranges[first].0).max(0.0))
    };
    let w = area_axis(cols, col_gap, pr.x, l.border_box.x, l.border_box.right()).unwrap_or(pr.width);
    let h = area_axis(rows, row_gap, pr.y, l.border_box.y, l.border_box.bottom()).unwrap_or(pr.height);
    Size::new(w, h)
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeEvent};
    use makepad_web_net::MockTransport;
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

    /// Loads `html` into a fresh page and returns what `source` evaluates to.
    fn eval_on(html: &str, source: &str) -> Option<String> {
        let mut page = PageSession::with_transport(Size::new(300., 200.), Default::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            _ => None,
        })
    }

    #[test]
    fn get_computed_style_inline_replaced_returns_used_px() {
        let html = r#"<!doctype html><canvas id="c" width="40" height="25"></canvas>
            <canvas id="b" width="40" height="25" style="box-sizing: border-box; padding: 5px"></canvas>
            <span id="s">text</span><div id="d" style="width: 12px; padding-top: 7px"></div>"#;
        let source = r#"const w = (id, p) => getComputedStyle(document.getElementById(id))[p];
            [w('c', 'width'), w('c', 'height'), w('b', 'width'), w('s', 'width'), w('d', 'width'),
             w('d', 'paddingTop')].join('|')"#;
        // An inline replaced box reports its used size (border-box when box-sizing says so);
        // a non-replaced inline keeps the computed `auto`.
        assert_eq!(eval_on(html, source).as_deref(), Some("40px|25px|50px|auto|12px|7px"));
    }
}
