#![forbid(unsafe_code)]
//! Resolved values for `getComputedStyle` (CSSOM §9): the on-demand cascade
//! of unstyled elements, pseudo-element styles and the layout-dependent
//! resolved-value dispatch, split from `cssom_js.rs`.

use super::node_of;
use crate::dom_adapter::DomElement;
use crate::js_host::{host_parts, HostClass, WebHost};
use crate::tree_build::layout_id;
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use crate::paint_worklet_css::parse_inline_style;
use makepad_web_css::writing_mode::{side_index, BOTTOM, RIGHT, TOP};
use makepad_web_css::{
    ContainerEntry, ContainerScope, ContainerType, TreeCountCtx,
    computed_longhand_names, serialize_computed_property_with_grid_range, BoxSizing, ComputedStyle, Display, GridLine, Position, PseudoElement,
    PropId, StyleEngine,
};
use makepad_web_layout::{PaintContent, PaintNode, PaintableTree};
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_types::{Rect, Size};
use std::sync::Arc;
use std::ops::Range;

/// The properties a resolved declaration enumerates (CSSOM `getComputedStyle()`): every
/// longhand, the logical ones included, in code point order with the prefixed ones last.
pub(crate) fn computed_names() -> &'static [&'static str] {
    static NAMES: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names = computed_longhand_names().to_vec();
        names.extend((0..).map_while(super::property_row).map(|p| p.1)
            .filter(|name| super::LogicalProp::from_name(name).is_some()));
        names.sort_unstable_by_key(|n| (n.starts_with('-'), *n));
        names.dedup();
        names
    })
}

/// The style of an element, cascaded on demand when the style pass skipped
/// it (inside `display: none`), from its nearest styled ancestor down.
pub(crate) fn element_style(h: &WebHost, n: NodeId) -> Option<ComputedStyle> {
    if let Some(s) = h.styles.elements.get(&n) {
        return Some(s.clone());
    }
    let dom = &h.page.dom;
    dom.element_data(n)?;
    let need_tree = h.engine.has_dynamic_container_queries();
    // What is not rendered still answers as the nearest query container, with no size.
    let container = |node: NodeId, s: &ComputedStyle| (s.box_style.is_query_container() || !s.box_style.fx.container_names.is_empty())
        .then(|| ContainerEntry::new(s, None, need_tree.then(|| TreeCountCtx::for_element(DomElement::scoped(dom, node)))));
    let (chain, parent) = h.styles.unstyled_chain(dom, n);
    let hidden = parent.filter(|(_, s)| s.box_style.display == Display::None)
        .and_then(|(a, s)| container(a, s));
    let mut style = parent.map(|(_, s)| s.clone());
    let mut containers = crate::tree_build::container_ancestors_for(h, chain[chain.len() - 1]);
    containers.extend(hidden);
    // The top of a shadow tree inherits from its host.
    let root = dom.subtree_root(n);
    if let Some(host) = dom.shadow_host(root).filter(|_| style.is_none() && dom.parent(chain[chain.len() - 1]) == Some(root)) {
        style = element_style(h, host);
    }
    let vp = h.media_ctx();
    let top_layer = h.media.top_layer_set();
    let trees = crate::style_parallel::ShadowTrees { dom, doc_engine: &h.engine, shadow: &h.shadow, top_layer };
    with_engine(h, n, |engine| {
        for &node in chain.iter().rev() {
            let inline = dom.element_data(node).and_then(|e| e.attr("style")).map(parse_inline_style).unwrap_or_default();
            let el = DomElement::scoped(dom, node).with_top_layer(top_layer);
            let s = trees.with_context(node, |ctx, _| engine.compute_style_scoped_cq(el, style.as_ref(), &inline, vp,
                h.page.table_hints.as_ref().map(|t| &t.rules), ctx(), ContainerScope { ancestors: &containers }));
            containers.extend(container(node, &s));
            style = Some(s);
        }
    });
    style
}

/// Runs `f` with the engine `n` is matched in: its shadow tree's (a bare
/// user-agent one for a tree without), never the document's for an element
/// in a shadow tree, as the style pass picks it.
pub(crate) fn with_engine<R>(h: &WebHost, n: NodeId, f: impl FnOnce(&StyleEngine) -> R) -> R {
    let root = h.page.dom.subtree_root(n);
    if h.page.dom.shadow_host(root).is_none() { return f(&h.engine); }
    match h.shadow.shadow_engines.get(&root) { Some(engine) => f(engine), None => f(crate::style_parallel::ua_engine()) }
}

/// Enumeration needs no box-style adjustments, so share the cached element's map.
pub(super) fn custom_properties(h: &WebHost, n: NodeId, pseudo: u64) -> Option<Arc<makepad_web_css::CustomProperties>> {
    if pseudo == 0 {
        if let Some(style) = h.styles.elements.get(&n) {
            return Some(style.custom_properties.clone());
        }
    }
    style_for(h, n, pseudo).map(|s| s.custom_properties)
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
    if let Some(kind) = h.highlight_of_code(pseudo) { return crate::highlight_css::computed_style(h, n, &kind); }
    let which = crate::cssom_extra::pseudo_from_code(pseudo)?;
    let carousel_pe = matches!(which, PseudoElement::ScrollMarkerGroup | PseudoElement::ScrollMarker)
        || which.is_scroll_button();
    if carousel_pe && h.page.traits.carousel {
        if let Some(style) = crate::tree_build::carousel::carousel_pseudo_style(h, n, which) {
            return Some(style);
        }
        // A `::scroll-marker` inherits from the group it is in, and has no style without one.
        let grouped = |a| h.styles.elements.get(&a).is_some_and(|s| s.box_style.scroll_marker_group().0 != makepad_web_css::ScrollMarkerGroupPos::None);
        if which == PseudoElement::ScrollMarker && !crate::shadow_js::flat_ancestors(&h.page.dom, n).any(grouped) {
            return None;
        }
    }
    let generated = h.styles.cached_pseudo(n, which).cloned().or_else(|| pseudo_style(h, n, which, &element));
    let generated = generated.or_else(|| (which == PseudoElement::Marker
        && element.box_style.display == makepad_web_css::Display::ListItem).then(|| with_engine(h, n, |e| {
            let el = DomElement::new(&h.page.dom, n).with_top_layer(h.media.top_layer_set());
            e.compute_list_marker_style(el, &element, h.media_ctx())
        })).flatten());
    let mut style = generated.unwrap_or_else(|| {
        let mut style = crate::cssom_extra::inherited_pseudo(&element);
        // Without a rule it is still an item of its element's flex or grid container.
        if matches!(which, PseudoElement::Before | PseudoElement::After)
            && matches!(element.box_style.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
        {
            style.box_style.display = style.box_style.display.blockify();
        }
        style
    });
    crate::cssom_extra::adjust_pseudo_display(which, &mut style);
    Some(style)
}

/// The cascade of `n`'s pseudo-element `which`, with the rules other trees reach it by and
/// the query containers around it, `n` itself included.
pub(crate) fn pseudo_style(h: &WebHost, n: NodeId, which: PseudoElement, element: &ComputedStyle) -> Option<ComputedStyle> {
    named_pseudo_style(h, n, which, None, element)
}

/// [`pseudo_style`] of `::highlight(name)` where `which` carries one.
pub(crate) fn named_pseudo_style(h: &WebHost, n: NodeId, which: PseudoElement, name: Option<&str>, element: &ComputedStyle) -> Option<ComputedStyle> {
    let dom = &h.page.dom;
    let top_layer = h.media.top_layer_set();
    let trees = crate::style_parallel::ShadowTrees { dom, doc_engine: &h.engine, shadow: &h.shadow, top_layer };
    with_engine(h, n, |e| trees.with_context(n, |ctx, _| {
        let need_tree = e.has_dynamic_container_queries();
        let mut containers = crate::tree_build::carousel::pseudo_containers(&h.styles, &h.base_styles, dom, h.page.doc, n, need_tree);
        let el = DomElement::scoped(dom, n).with_top_layer(top_layer);
        if Some(n) != dom.document_element(h.page.doc) {
            if let Some(container) = h.styles.containers.get(&n) {
                let own = element_style(h, n);
                let mut entry = container.entry(own.as_ref().unwrap_or(element), need_tree.then(|| TreeCountCtx::for_element(el)));
                // A scroll marker group or scroll button is no child of its scroll container's box.
                if which == PseudoElement::ScrollMarkerGroup || which.is_scroll_button() { entry.kind = ContainerType::Normal; }
                containers.push(entry);
            }
        }
        let (vp, containers) = (h.media_ctx(), ContainerScope { ancestors: &containers });
        match name {
            Some(name) => crate::highlight_css::named_style(e, el, name, element, vp, &ctx(), containers),
            None => e.compute_pseudo_style_scoped_cq(el, which, element, vp, ctx(), containers),
        }
    }))
}

/// CSSOM resolved values that read a box, containing block or used tracks.
/// Include logical and prefixed names resolved by the CSS serializer, and
/// shorthands that serialize one of these values.
fn needs_geometry(key: &str) -> bool {
    let key = if key.starts_with('-') {
        ["-webkit-", "-moz-", "-ms-", "-o-"].into_iter().find_map(|p| key.strip_prefix(p)).unwrap_or(key)
    } else { key };
    matches!(key,
        "width" | "height" | "inline-size" | "block-size"
        | "min-width" | "min-height" | "min-inline-size" | "min-block-size"
        | "max-width" | "max-height" | "max-inline-size" | "max-block-size"
        | "top" | "right" | "bottom" | "left" | "margin" | "padding" | "inset"
        | "font" | "line-height" | "transform" | "transform-origin" | "perspective-origin"
        | "gap" | "row-gap" | "column-gap" | "grid-gap" | "grid-row-gap" | "grid-column-gap"
        | "grid" | "grid-template" | "grid-lanes"
    ) || key.starts_with("margin-") || key.starts_with("padding-")
        || key.starts_with("inset-") || key.starts_with("grid-template-")
}

/// A `getComputedStyle` value: the id holds the element and, in bits 32 and up,
/// the pseudo-element code (`cssom_extra::pseudo_code`).
pub(crate) fn computed_property(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let lower;
    let key = if key.starts_with("--") { key } else { lower = key.to_ascii_lowercase(); &lower };
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::ComputedStyle)?;
    let (n, pseudo) = (node_of(id), id >> 32);
    let highlight = h.highlight_of_code(pseudo);
    if highlight.is_none() && pseudo >= crate::view_transitions_paint::PSEUDO_CODES {
        return Ok(vm.new_string(&h.vt_computed(n, pseudo, key).unwrap_or_default()));
    }
    let root = h.page.dom.composed_root(n);
    // CSSOM §9: nothing resolves outside the flat tree of a rendered document, which no flush changes.
    let in_document = root == h.page.doc || h.frames.by_doc.contains_key(&root);
    if highlight.is_none() && !in_document {
        return Ok(vm.new_string(""));
    }
    // A used value is the computed one where layout gives no box. An SVG element resolves
    // `transform` against its viewport's box.
    let geometry = needs_geometry(key) && !(pseudo == 0 && root == h.page.doc
        && h.page.dom.element_data(n).is_some_and(|e| e.ns != Namespace::Svg) && h.lays_out_no_box(n));
    // A child document's viewport comes from its embedding box. Container
    // queries and carousel pseudos can also change style after layout.
    if geometry || root != h.page.doc {
        h.ensure_layout_for_js();
    } else {
        h.prepare_style_only();
        // Size and anchored queries resolve against flat-tree ancestors,
        // including the originating element for a pseudo. A container in
        // another branch cannot affect this computed value.
        let containers = &h.styles.containers;
        let queried = !containers.is_empty() && ((pseudo != 0 && containers.contains_key(&n))
            || crate::shadow_js::flat_ancestors(&h.page.dom, n).any(|a| containers.contains_key(&a)));
        if queried || (pseudo != 0 && h.page.traits.carousel) {
            h.ensure_layout_for_js();
        } else if !h.styles.elements.is_empty() {
            // The observed style can start a transition on the next change,
            // even if script has not requested the first layout yet.
            h.has_rendered_once = true;
        }
    }
    if pseudo == 3 || (in_document && !super::is_rendered_tree(h, n)) {
        return Ok(vm.new_string(""));
    }
    if let Some(kind) = highlight {
        return Ok(vm.new_string(&h.highlight_value(n, &kind, key).unwrap_or_default()));
    }
    if root != h.page.doc {
        if let Some(v) = crate::cssom_extra::iframe_computed_property(h, n, pseudo, key) {
            return Ok(vm.new_string(&v));
        }
        return Ok(vm.new_string(""));
    }
    let Some(mut style) = style_for(h, n, pseudo) else { return Ok(vm.new_string("")) };
    let layout = if geometry && style.box_style.display != Display::Contents {
        laid_out_box(h, n, pseudo)
    } else { None };
    if let Some(l) = layout {
        crate::anchor_used::take_chosen(&mut style, l);
        crate::anchor_used::zero_aligned_autos(&mut style, l);
    }
    // CSSOM §4.4: `display: contents` generates no box; margin/padding % resolve as computed values.
    if style.box_style.display == Display::Contents {
        if let Some(s) = key.strip_prefix("margin-").and_then(side_index) {
            if let makepad_web_css::LengthOrAuto::Length(makepad_web_css::LengthPercentage::Percent(p)) = style.box_style.margin.side(s) {
                return Ok(vm.new_string(&format!("{p}%")));
            }
        } else if let Some(s) = key.strip_prefix("padding-").and_then(side_index) {
            if let makepad_web_css::LengthPercentage::Percent(p) = style.box_style.padding.side(s) {
                return Ok(vm.new_string(&format!("{p}%")));
            }
        }
    }
    if let Some(v) = layout.and_then(|l| resolved_inset(&h.paint_tree, l, &style, h.viewport, key)) {
        return Ok(vm.new_string(&v));
    }
    let cb = if pseudo == 0
        && style.box_style.position == Position::Sticky
        && matches!(key, "top" | "bottom" | "left" | "right" | "inset")
    {
        h.paint_tree
            .index_of(layout_id(n))
            .map_or(h.viewport, |idx| crate::cssom_runtime::sticky_scroll_cb(&h.paint_tree, idx, h.viewport))
    } else if let Some(l) = layout.filter(|_| style.is_out_of_flow() && matches!(key, "top" | "bottom" | "left" | "right" | "inset")) {
        let r = abspos_cb(&h.paint_tree, l, &style, h.viewport);
        Size::new(r.width, r.height)
    } else {
        layout
            .and_then(|l| l.parent.map(|p| (l, &h.paint_tree.nodes[p])))
            .map_or(h.viewport, |(l, parent)| grid_item_cb(l, parent))
    };
    let grid = layout.and_then(used_grid);
    if pseudo == 6 && matches!(key, "width" | "height") {
        if let Some(size) = h.paint_tree.find(layout_id(n)).and_then(outside_marker_size) {
            return Ok(vm.new_string(&format_css_px(if key == "width" { size.width } else { size.height })));
        }
    }
    if let Some(l) = layout {
        if pseudo == 0 && trimmed_margin(l, key) && is_flex_or_grid_item(h, n, &style, true) {
            return Ok(vm.new_string("0px"));
        }
        let parent = l.parent.map(|p| &h.paint_tree.nodes[p]);
        if let Some(m) = crate::cssom_runtime::used_auto_margin(&style, l, parent, h.viewport, key) {
            return Ok(vm.new_string(&m));
        }
    }
    if let Some(l) = layout.filter(|_| !matches!(style.box_style.display, Display::Inline | Display::Contents)) {
        // Absolute padding already has its used value. Subtracting box rects adds float error.
        let relative = key.strip_prefix("padding-").and_then(side_index)
            .filter(|&s| !matches!(style.box_style.padding.side(s), makepad_web_css::LengthPercentage::Px(_)));
        if let Some(s) = relative {
            let pad = match s {
                TOP => l.content_box.y - l.padding_box.y,
                RIGHT => l.padding_box.right() - l.content_box.right(),
                BOTTOM => l.padding_box.bottom() - l.content_box.bottom(),
                _ => l.content_box.x - l.padding_box.x,
            };
            return Ok(vm.new_string(&format_css_px(pad.max(0.0))));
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
    v = crate::paint_worklet_css::unspell_computed(v, &style);
    if v == "auto" && pseudo == 0 && matches!(key, "min-width" | "min-height" | "min-inline-size" | "min-block-size")
        && !is_flex_or_grid_item(h, n, &style, layout.is_some())
        && (layout.is_none() || serialize_computed_property_with_grid_range(&style, None, None, cb, None, "aspect-ratio") == "auto")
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
}

/// The box of `n`, or of its `::before` or `::after` (`pseudo` 1 and 2), in the last layout.
fn laid_out_box(h: &WebHost, n: NodeId, pseudo: u64) -> Option<&PaintNode> {
    let id = match pseudo {
        0 => layout_id(n),
        1 | 2 => h.pseudo_boxes.get(&n)?[pseudo as usize - 1].filter(|id| h.owners.get(id) == Some(&n))?,
        _ => return None,
    };
    h.paint_tree.find(id)
}

/// The reference box of an SVG element inside an `<svg>` (CSS Transforms 1 §2): `view-box`,
/// the initial `transform-box`, is the nearest SVG viewport; the other boxes are the
/// element's geometry bounds. Only the size matters, percentages being offsets in it.
/// `None` for elements outside SVG content or a geometry this does not size.
pub(crate) fn svg_reference_box(h: &WebHost, n: NodeId, style: &ComputedStyle) -> Option<Rect> {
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
pub(crate) fn svg_viewport(h: &WebHost, n: NodeId) -> Option<(f32, f32)> {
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
    if let (Some((c, r)), Some((ec, er))) = (l.grid_all_tracks(), l.grid_explicit_range()) {
        return Some((c.as_slice(), r.as_slice(), ec.clone(), er.clone()));
    }
    l.grid_tracks().map(|(c, r)| (c.as_slice(), r.as_slice(), 0..c.len(), 0..r.len()))
}

/// CSS Box 4 §3.2: a flex or grid item's margin that `margin-trim` discarded resolves to
/// zero, `auto` included; a block container's trimmed child keeps its used value, as a
/// collapsed margin does (§3.3). Layout records the trimmed side's original margin, so any
/// non-zero entry marks it; callers check that the box is a flex or grid item.
pub(crate) fn trimmed_margin(l: &PaintNode, key: &str) -> bool {
    key.strip_prefix("margin-").and_then(side_index).is_some_and(|s| l.trimmed_margins().sides()[s] != 0.0)
}

/// The size of the marker beside `item`. It reaches up to the item: the space after a counter
/// is the marker's own.
fn outside_marker_size(item: &PaintNode) -> Option<Size> {
    let marker = item.marker_rect()?;
    let reach = if item.style.inherited.direction == makepad_web_css::Direction::Rtl {
        marker.right() - item.border_box.right()
    } else {
        item.border_box.x - marker.x
    };
    Some(Size::new(reach.max(marker.width), marker.height))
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
    let r = if style.box_style.limits.box_sizing == BoxSizing::BorderBox { layout.border_box } else { layout.content_box };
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
    let Some((cols, rows)) = parent.grid_tracks() else {
        return fallback;
    };
    let col_gap = parent.style.box_style.limits.column_gap.resolve(pr.width).max(0.0);
    let row_gap = parent.style.box_style.limits.row_gap.resolve(pr.height).max(0.0);
    let span = |tracks: &[f32], gap: f32, lo: f32, hi: f32, start: f32, end: f32| {
        track_span(tracks, gap, lo, hi, false, start, end).map(|(a, b)| (b - a).max(0.0))
    };
    let w = span(cols, col_gap, pr.x, pr.right(), l.border_box.x, l.border_box.right()).unwrap_or(pr.width);
    let h = span(rows, row_gap, pr.y, pr.bottom(), l.border_box.y, l.border_box.bottom()).unwrap_or(pr.height);
    Size::new(w, h)
}

/// The edges of the run of grid tracks, laid from `lo` (from `hi` when `reversed`) with
/// `gap` between them, that a box spanning `start..end` occupies. `None` without tracks.
fn track_span(tracks: &[f32], gap: f32, lo: f32, hi: f32, reversed: bool, start: f32, end: f32) -> Option<(f32, f32)> {
    if tracks.is_empty() { return None; }
    let mut ranges = Vec::with_capacity(tracks.len());
    let mut cursor = 0.0;
    for (i, &sz) in tracks.iter().enumerate() {
        if i > 0 { cursor += gap; }
        ranges.push(if reversed { (hi - cursor - sz, hi - cursor) } else { (lo + cursor, lo + cursor + sz) });
        cursor += sz;
    }
    if reversed { ranges.reverse(); }
    let eps = 0.5;
    let first = ranges.iter().position(|&(_, te)| start < te - eps)
        .or_else(|| ranges.iter().position(|&(_, te)| start <= te + eps))
        .unwrap_or(ranges.len() - 1);
    let last = ranges.iter().rposition(|&(ts, _)| end > ts + eps)
        .unwrap_or(first)
        .max(first);
    Some((ranges[first].0, ranges[last].1))
}

/// CSSOM §9: the resolved `auto` `top` / `right` / `bottom` / `left` of a relatively,
/// absolutely or fixed positioned box is its used value: for an absolutely positioned box
/// the distance from its margin box to the containing block's padding edge (CSS Position 3
/// §4), for a relatively positioned one the negated opposite inset, or 0 (§3.4). `None`
/// for a set inset, whose absolutized computed value the serializer gives (also the
/// over-constrained case), and for other boxes. Cost: O(depth) to find the containing block.
fn resolved_inset(tree: &PaintableTree, l: &PaintNode, style: &ComputedStyle, viewport: Size, key: &str) -> Option<String> {
    let s = side_index(key)?;
    let b = &style.box_style;
    if !b.pos.inset.side(s).is_auto() {
        return None;
    }
    match b.position {
        Position::Relative => {
            let cb = grid_item_cb(l, l.parent.map(|p| &tree.nodes[p])?);
            let base = if s % 2 == 0 { cb.height } else { cb.width };
            let v = b.pos.inset.side((s + 2) % 4).resolve(base).map_or(0.0, |o| -o);
            Some(if v == 0.0 { "0px".into() } else { format!("{v}px") })
        }
        Position::Absolute | Position::Fixed => {
            let cb = abspos_cb(tree, l, style, viewport);
            let margin = |s: usize| b.margin.side(s).resolve(cb.width).unwrap_or(0.0);
            let bb = l.border_box;
            Some(format_css_px(match s {
                0 => bb.y - margin(0) - cb.y,
                1 => cb.right() - bb.right() - margin(1),
                2 => cb.bottom() - bb.bottom() - margin(2),
                _ => bb.x - margin(3) - cb.x,
            }))
        }
        _ => None,
    }
}

/// The padding box of the containing block of an absolutely or fixed positioned box (CSS
/// Position 3 §2.1): its nearest ancestor that is positioned (for `absolute`) or that
/// contains both kinds (a transform, filter or containment), an enclosing inline box
/// included, else the initial containing block or the viewport. A grid container narrows
/// it to the box's grid area.
fn abspos_cb(tree: &PaintableTree, l: &PaintNode, style: &ComputedStyle, viewport: Size) -> Rect {
    let fixed = style.box_style.position == Position::Fixed;
    let contains = |n: &PaintNode| (!fixed && n.style.is_positioned()) || n.style.box_style.establishes_abs_cb();
    let mut inline = l.inline_parent_id;
    while let Some(n) = inline.and_then(|id| tree.find(id)) {
        if contains(n) {
            return n.padding_box;
        }
        inline = n.inline_parent_id;
    }
    let mut at = l.parent;
    while let Some(p) = at.filter(|&p| p != 0) {
        let n = &tree.nodes[p];
        if contains(n) {
            return grid_area(n, style, l.border_box).unwrap_or(n.padding_box);
        }
        at = n.parent;
    }
    Rect::new(0.0, 0.0, viewport.width, viewport.height)
}

/// CSS Grid 2 §9.1: an absolutely positioned child of a grid container placed on grid
/// lines has the grid area those lines bound as its containing block; an axis with
/// `auto` placement keeps the padding edges. The area is the run of tracks the laid-out
/// `border_box` sits in.
fn grid_area(grid: &PaintNode, item: &ComputedStyle, border_box: Rect) -> Option<Rect> {
    if !matches!(grid.style.box_style.display, Display::Grid | Display::InlineGrid) {
        return None;
    }
    let (cols, rows) = grid.grid_tracks()?;
    let g = &item.box_style.grid;
    let placed = |a: &GridLine, b: &GridLine| !matches!((a, b), (GridLine::Auto, GridLine::Auto));
    let ws = grid.style.inherited.used_writing_space();
    let edges = ws.logical_to_physical_edges();
    let (c, lim) = (grid.content_box, &grid.style.box_style.limits);
    // (tracks, gap, physical start side, placed) per logical axis.
    let column = (cols.as_slice(), &lim.column_gap, edges[3], placed(&g.grid_column_start, &g.grid_column_end));
    let row = (rows.as_slice(), &lim.row_gap, edges[0], placed(&g.grid_row_start, &g.grid_row_end));
    let (x, y) = if ws.inline_is_y() { (row, column) } else { (column, row) };
    let mut area = grid.padding_box;
    if x.3 {
        if let Some((a, b)) = track_span(x.0, x.1.resolve(c.width).max(0.0), c.x, c.right(), x.2 == 1, border_box.x, border_box.right()) {
            area.x = a;
            area.width = b - a;
        }
    }
    if y.3 {
        if let Some((a, b)) = track_span(y.0, y.1.resolve(c.height).max(0.0), c.y, c.bottom(), y.2 == 2, border_box.y, border_box.bottom()) {
            area.y = a;
            area.height = b - a;
        }
    }
    Some(area)
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::{PageSession, RuntimeEvent};
    use makepad_web_net::MockTransport;
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

    /// Loads `html` into a fresh page and returns what `source` evaluates to.
    pub(crate) fn eval_on(html: &str, source: &str) -> Option<String> {
        let mut page = PageSession::with_transport(Size::new(300., 200.), Default::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            _ => None,
        })
    }

    #[test]
    fn computed_style_defers_geometry_until_a_used_value_is_read() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), Default::default(), MockTransport::default());
        let html = "<!doctype html><style>.on { display:grid; grid-template-columns:1fr 1fr;
            color:red; background-color:blue; cursor:pointer; opacity:.5; text-decoration:underline;
            width:120px; height:40px; margin-left:12px; line-height:20px }</style><div id=box></div>";
        page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
        // Inspect work inside the turn, before the next frame flushes any pending layout.
        let read = |page: &mut PageSession, source: &str| {
            let mut events = Vec::new();
            page.eval_command(1, source, &mut events);
            events.into_iter().find_map(|e| match e {
                RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
                _ => None,
            }).expect(source)
        };
        let before = page.render_work().boxes_laid_out;
        assert_eq!(read(&mut page, "const s = getComputedStyle(box); box.className = 'on';
            [s.color, s.backgroundColor, s.opacity, s.display, s.cursor, s.getPropertyValue('text-decoration-line')].join('|')"),
            "rgb(255, 0, 0)|rgb(0, 0, 255)|0.5|grid|pointer|underline");
        assert_eq!(page.render_work().boxes_laid_out, before);
        assert!(page.host.dirty.layout_pending());
        for (i, (property, expected)) in [
            ("width", "120px"), ("height", "40px"), ("margin-left", "12px"), ("grid-template-columns", "63px 63px"),
            ("line-height", "20px"), ("transform-origin", "65px 20px"), ("perspective-origin", "66px 20px"),
            ("inline-size", "134px"), ("padding-inline-start", "0px"),
        ].into_iter().enumerate() {
            let js = format!("box.style.width = '{}px'; s.getPropertyValue('{property}')", 120 + 2 * i);
            assert_eq!(read(&mut page, &js), expected, "{property}");
            assert!(!page.host.dirty.layout_pending(), "{property} left geometry pending");
        }
    }

    #[test]
    fn computed_color_rechecks_container_size_after_a_resize() {
        let html = "<!doctype html><style>#outer { container-type:inline-size; width:80px }
            @container (min-width:100px) { span { color:red } }</style><div id=outer><span id=child></span></div>";
        assert_eq!(eval_on(html, "outer.style.width='140px'; getComputedStyle(child).color").as_deref(),
            Some("rgb(255, 0, 0)"));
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

    #[test]
    fn get_computed_style_insets_resolve_to_used_values() {
        let html = r#"<!doctype html><style>body { margin: 0 }</style>
            <div style="position: relative; width: 200px; height: 100px; padding: 10px">
              <div id="a" style="position: absolute; bottom: 30px; left: 10%; width: 40px; height: 20px"></div>
              <div id="r" style="position: relative; bottom: 5px"></div>
            </div>"#;
        let source = r#"const c = id => getComputedStyle(document.getElementById(id));
            [c('a').top, c('a').left, c('a').right, c('r').top, c('r').left, c('r').bottom].join('|')"#;
        // An absolutely positioned box resolves against its containing block's padding box,
        // an `auto` side to the used distance; a relative one's `auto` side negates the other.
        assert_eq!(eval_on(html, source).as_deref(), Some("70px|22px|158px|-5px|0px|5px"));
    }

    #[test]
    fn style_sheet_and_media_list_reflect_and_rewrite_media() {
        let html = r#"<!doctype html><style id="s" media="SCREEN" title="T">@media print { p { color: red } }</style>"#;
        let source = r#"const sh = s.sheet, m = sh.cssRules[0].media;
            m.mediaText = 'Screen ,  bad$';
            m.appendMedium('print');
            let missing; try { m.deleteMedium('tv'); } catch (e) { missing = e.name; }
            [sh instanceof StyleSheet, sh.type, sh.title, sh.href === null, sh.media.mediaText, sh.cssRules[0].media.mediaText,
             m.length, m[1], missing, getComputedStyle(document.body, '::before(x)').length].join('|')"#;
        assert_eq!(eval_on(html, source).as_deref(),
            Some("true|text/css|T|true|screen|screen, not all, print|3|not all|NotFoundError|0"));
    }

    #[test]
    fn geometry_utils_map_boxes_between_nodes_and_the_viewport() {
        let html = r#"<!doctype html><style>body { margin: 0 } div { position: absolute }</style>
            <div id="t" style="left: 10px; top: 20px; width: 100px; height: 50px; margin: 5px; border: 2px solid;
                padding: 3px; transform: translate(7px, 0)"></div>
            <div id="u" style="left: 200px; top: 0; width: 10px; height: 10px"></div>
            <div id="h" style="display: none"></div>
            <div id="sc" style="position: static; overflow: auto; height: 50px"><div style="position: relative">
                <p id="c"></p><p id="f" style="position: fixed"></p></div></div>"#;
        let source = r#"const pt = p => `${Math.round(p.x)},${Math.round(p.y)}`;
            let missing; try { u.convertPointFromNode({x: 0, y: 0}, h); } catch (e) { missing = e.name; }
            [pt(t.getBoxQuads({box: 'content'})[0].p1), pt(t.getBoxQuads({box: 'margin'})[0].p1),
             pt(u.convertPointFromNode({x: 0, y: 0}, t, {fromBox: 'content'})), pt(document.getBoxQuads()[0].p3), missing,
             c.scrollParent() === sc, f.scrollParent(), document.body.scrollParent() === document.documentElement].join('|')"#;
        // The content box sits inside the margin, border and padding, moved by the transform;
        // a fixed box whose containing block is the viewport has no scroll parent.
        assert_eq!(eval_on(html, source).as_deref(), Some("27,30|17,20|-173,30|300,200|NotFoundError|true||true"));
    }
}
