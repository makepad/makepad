#![forbid(unsafe_code)]
//! Defs hoisting and unresolved-node resolution helpers for `crate::parse`.
//! Hoists gradients, filters, clipPaths, masks, patterns, symbols, views, and `id="..."`
//! nodes from ANY nesting depth, storing unresolved style properties for spec-compliant `<use>`.

use crate::animate::{parse_animate_node, parse_animate_transform_node, PreparedPathAnim};
use crate::css::{collect_element_props, CssRule};
use crate::document::*;
use crate::filter::parse_filter_def;
use crate::gradient::parse_gradient_node;
use crate::parse::{
    build_render_trees, parse_overflow_visible, resolve_transform_from_props, SvgCollapse,
};
use crate::path::VectorPath;
use crate::path_data::parse_path_data;
use crate::style::apply_props_to_style;
use crate::transform::parse_transform;
use crate::values::{
    parse_len, parse_points, parse_preserve_aspect_ratio, parse_units, parse_url_ref,
    parse_viewbox, SvgLen, SvgUnits,
};
use crate::xml::XmlArena;

pub(crate) fn collect_child_animations(
    arena: &XmlArena,
    idx: usize,
) -> (Vec<SvgAnimate>, Vec<SvgAnimateTransform>) {
    let mut anims = Vec::new();
    let mut atfs = Vec::new();
    for &cid in &arena.nodes[idx].children {
        let ch = &arena.nodes[cid];
        match ch.tag.as_str() {
            "animate" => anims.push(parse_animate_node(ch)),
            "animatetransform" => atfs.push(parse_animate_transform_node(ch)),
            _ => {}
        }
    }
    (anims, atfs)
}

pub(crate) fn build_unresolved_subtree(
    arena: &XmlArena,
    root_idx: usize,
    rules: &[CssRule],
    max_depth: usize,
) -> UnresolvedNode {
    struct Frame {
        idx: usize,
        depth: usize,
        next_child: usize,
        node: UnresolvedNode,
    }
    let make_node = |idx: usize| -> UnresolvedNode {
        let el = &arena.nodes[idx];
        let (own_props, css_transform) = collect_element_props(arena, idx, rules);
        let (animations, animate_transforms) = collect_child_animations(arena, idx);
        UnresolvedNode {
            tag: el.tag.clone(),
            id: el.attr("id").map(str::to_owned),
            attrs: el.attrs.clone(),
            own_props,
            css_transform,
            text: el.text.clone(),
            markup: el.raw_markup.clone(),
            children: Vec::new(),
            animations,
            animate_transforms,
        }
    };
    let mut stack = vec![Frame { idx: root_idx, depth: 0, next_child: 0, node: make_node(root_idx) }];
    while let Some(top) = stack.last_mut() {
        let children = &arena.nodes[top.idx].children;
        if top.depth < max_depth && top.next_child < children.len() {
            let cid = children[top.next_child];
            top.next_child += 1;
            let ctag = arena.nodes[cid].tag.as_str();
            if matches!(ctag, "animate" | "animatetransform" | "style" | "title" | "desc" | "metadata") {
                continue;
            }
            let next_depth = top.depth + 1;
            stack.push(Frame { idx: cid, depth: next_depth, next_child: 0, node: make_node(cid) });
        } else if let Some(done) = stack.pop() {
            if let Some(parent) = stack.last_mut() {
                parent.node.children.push(done.node);
            } else {
                return done.node;
            }
        }
    }
    UnresolvedNode::default()
}

/// Resolves an `UnresolvedNode` into an `SvgSceneNode` under `parent_style` (shared with `resolve.rs` for `<use>`).
pub(crate) fn resolve_unresolved_to_scene(
    unres: &UnresolvedNode,
    parent_style: &SvgStyle,
    basis: (f32, f32),
    max_depth: usize,
) -> Option<SvgSceneNode> {
    if max_depth == 0 {
        return None;
    }
    let is_contents = unres
        .own_props
        .get("display")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("contents"));
    let mut style = apply_props_to_style(parent_style, &unres.own_props, false);
    let (mut transform, mut transform_ops) = resolve_transform_from_props(
        unres.attr("transform"),
        unres.css_transform.as_deref(),
        basis,
        style.font_size,
    );
    if is_contents {
        if matches!(unres.tag.as_str(), "g" | "a" | "switch" | "svg" | "use") {
            style.opacity = 1.0;
            style.clip_path = None;
            style.mask = None;
            style.filter = None;
            style.filter_steps.clear();
            style.backdrop_filter_steps.clear();
            transform = Transform2d::identity();
            transform_ops.clear();
        } else {
            style.display_none = true;
        }
    }

    let prepared_path_anims: Vec<PreparedPathAnim> = unres
        .animations
        .iter()
        .filter_map(PreparedPathAnim::from_animate)
        .collect();

    let kind = match unres.tag.as_str() {
        "g" | "a" | "switch" | "symbol" => {
            let children = unres
                .children
                .iter()
                .filter_map(|c| resolve_unresolved_to_scene(c, &style, basis, max_depth - 1))
                .filter(|c| !c.style.display_none)
                .collect();
            SvgSceneKind::Group(children)
        }
        "svg" => {
            let children: Vec<SvgSceneNode> = unres
                .children
                .iter()
                .filter_map(|c| resolve_unresolved_to_scene(c, &style, basis, max_depth - 1))
                .filter(|c| !c.style.display_none)
                .collect();
            if is_contents {
                SvgSceneKind::Group(children)
            } else {
                let (ov_x, ov_y) = parse_overflow_visible(&unres.own_props);
                SvgSceneKind::NestedSvg {
                    x: unres.attr("x").and_then(parse_len).unwrap_or(SvgLen::Px(0.0)),
                    y: unres.attr("y").and_then(parse_len).unwrap_or(SvgLen::Px(0.0)),
                    width: unres.attr("width").and_then(parse_len),
                    height: unres.attr("height").and_then(parse_len),
                    viewbox: unres.attr("viewbox").and_then(parse_viewbox),
                    preserve_aspect_ratio: unres
                        .attr("preserveaspectratio")
                        .map(parse_preserve_aspect_ratio)
                        .unwrap_or_default(),
                    overflow_x_visible: ov_x,
                    overflow_y_visible: ov_y,
                    children,
                }
            }
        }
        "path" => {
            let mut path = VectorPath::new();
            if let Some(d) = unres.attr("d") {
                parse_path_data(d, &mut path);
            }
            path.set_fill_rule(style.fill_rule);
            SvgSceneKind::Path { path }
        }
        "rect" => SvgSceneKind::Rect {
            x: unres.own_props.get("x").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            y: unres.own_props.get("y").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            width: unres.own_props.get("width").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            height: unres.own_props.get("height").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            rx: unres.own_props.get("rx").and_then(|s| parse_len(s)),
            ry: unres.own_props.get("ry").and_then(|s| parse_len(s)),
        },
        "circle" => SvgSceneKind::Circle {
            cx: unres.own_props.get("cx").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            cy: unres.own_props.get("cy").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            r: unres.own_props.get("r").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
        },
        "ellipse" => SvgSceneKind::Ellipse {
            cx: unres.own_props.get("cx").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            cy: unres.own_props.get("cy").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            rx: unres.own_props.get("rx").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            ry: unres.own_props.get("ry").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
        },
        "line" => SvgSceneKind::Line {
            x1: unres.own_props.get("x1").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            y1: unres.own_props.get("y1").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            x2: unres.own_props.get("x2").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            y2: unres.own_props.get("y2").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
        },
        "polyline" => SvgSceneKind::Polyline {
            points: unres.attr("points").map(parse_points).unwrap_or_default(),
        },
        "polygon" => SvgSceneKind::Polygon {
            points: unres.attr("points").map(parse_points).unwrap_or_default(),
        },
        "use" => {
            let href = unres.attr("href").unwrap_or("").trim().trim_start_matches('#').to_owned();
            SvgSceneKind::Use {
                href,
                x: unres.attr("x").and_then(parse_len).unwrap_or(SvgLen::Px(0.0)),
                y: unres.attr("y").and_then(parse_len).unwrap_or(SvgLen::Px(0.0)),
                width: unres.attr("width").and_then(parse_len),
                height: unres.attr("height").and_then(parse_len),
            }
        }
        "text" => {
            let mut text = String::new();
            let mut spans = Vec::new();
            collect_unresolved_text(unres, &style, &mut text, &mut spans);
            let collapsed = text.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
            SvgSceneKind::Text {
                x: unres.own_props.get("x").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
                y: unres.own_props.get("y").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
                dx: unres.own_props.get("dx").and_then(|s| parse_len(s)),
                dy: unres.own_props.get("dy").and_then(|s| parse_len(s)),
                text: collapsed,
                spans,
            }
        }
        "image" => SvgSceneKind::Image {
            href: unres.attr("href").unwrap_or("").trim().to_owned(),
            x: unres.own_props.get("x").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            y: unres.own_props.get("y").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            width: unres.own_props.get("width").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            height: unres.own_props.get("height").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            preserve_aspect_ratio: unres
                .attr("preserveaspectratio")
                .map(parse_preserve_aspect_ratio)
                .unwrap_or_default(),
        },
        "foreignobject" => SvgSceneKind::ForeignObject {
            x: unres.own_props.get("x").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            y: unres.own_props.get("y").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            width: unres.own_props.get("width").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            height: unres.own_props.get("height").and_then(|s| parse_len(s)).unwrap_or(SvgLen::Px(0.0)),
            markup: unres.markup.clone(),
            overflow_visible: unres.own_props.get("overflow")
                .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "visible" | "auto")),
        },
        _ => return None,
    };

    Some(SvgSceneNode {
        id: unres.id.clone(),
        style,
        transform,
        transform_ops,
        kind,
        animations: unres.animations.clone(),
        animate_transforms: unres.animate_transforms.clone(),
        prepared_path_anims,
    })
}

fn collect_unresolved_text(
    node: &UnresolvedNode,
    parent_style: &SvgStyle,
    full_text: &mut String,
    spans: &mut Vec<SvgTextSpan>,
) {
    if !node.text.is_empty() {
        full_text.push_str(&node.text);
        spans.push(SvgTextSpan {
            text: node.text.clone(),
            x: None, y: None, dx: None, dy: None,
            style: parent_style.clone(),
        });
    }
    for ch in &node.children {
        if matches!(ch.tag.as_str(), "tspan" | "a" | "textpath") {
            let st = apply_props_to_style(parent_style, &ch.own_props, false);
            if !ch.text.is_empty() {
                full_text.push_str(&ch.text);
                spans.push(SvgTextSpan {
                    text: ch.text.clone(),
                    x: ch.own_props.get("x").and_then(|s| parse_len(s)),
                    y: ch.own_props.get("y").and_then(|s| parse_len(s)),
                    dx: ch.own_props.get("dx").and_then(|s| parse_len(s)),
                    dy: ch.own_props.get("dy").and_then(|s| parse_len(s)),
                    style: st.clone(),
                });
            }
            for grand in &ch.children {
                if matches!(grand.tag.as_str(), "tspan" | "a" | "textpath") {
                    collect_unresolved_text(grand, &st, full_text, spans);
                }
            }
        }
    }
}

fn is_renderable_tag(tag: &str) -> bool {
    matches!(
        tag,
        "g" | "a" | "switch" | "svg" | "path" | "rect" | "circle" | "ellipse" | "line"
            | "polyline" | "polygon" | "use" | "text" | "image" | "foreignobject"
    )
}

/// Hoists all `<defs>` resources (gradients, filters, clipPaths, masks, patterns, symbols, views,
/// and all `id="..."` elements) from ANY nesting depth in the arena.
pub(crate) fn hoist_all_defs(
    arena: &XmlArena,
    root_idx: usize,
    rules: &[CssRule],
    base_style: &SvgStyle,
    basis: (f32, f32),
    max_depth: usize,
    doc: &mut SvgDocument,
) {
    let mut stack = Vec::new();
    for &c in arena.nodes[root_idx].children.iter().rev() {
        stack.push(c);
    }
    while let Some(idx) = stack.pop() {
        let el = &arena.nodes[idx];
        for &c in el.children.iter().rev() {
            stack.push(c);
        }
        match el.tag.as_str() {
            "lineargradient" | "radialgradient" => {
                let (id, grad) = parse_gradient_node(arena, idx, rules, base_style.color);
                if let Some(id) = id {
                    doc.defs.gradients.insert(id, grad);
                }
            }
            "filter" => {
                if let Some(id) = el.attr("id") {
                    let fdef = parse_filter_def(arena, idx, rules);
                    if let Some(legacy) = fdef.to_legacy_filter() {
                        doc.defs.filters.insert(id.to_owned(), legacy);
                    }
                    doc.defs.filter_defs.insert(id.to_owned(), fdef);
                }
            }
            "view" => {
                if let Some(id) = el.attr("id") {
                    doc.views.insert(
                        id.to_owned(),
                        SvgView {
                            id: id.to_owned(),
                            viewbox: el.attr("viewbox").and_then(parse_viewbox),
                            preserve_aspect_ratio: el.attr("preserveaspectratio").map(parse_preserve_aspect_ratio),
                        },
                    );
                }
            }
            "clippath" => {
                if let Some(id) = el.attr("id") {
                    let units = parse_units(el.attr("clippathunits"), SvgUnits::UserSpaceOnUse);
                    let (props, css_tf) = collect_element_props(arena, idx, rules);
                    let (transform, _) = resolve_transform_from_props(
                        el.attr("transform"), css_tf.as_deref(), basis, base_style.font_size,
                    );
                    let nested_cp = props.get("clip-path").and_then(|s| parse_url_ref(s));
                    let def_st = SvgStyle::svg_default();
                    let children: Vec<SvgSceneNode> = el
                        .children
                        .iter()
                        .filter_map(|&cid| {
                            let u = build_unresolved_subtree(arena, cid, rules, max_depth.min(32));
                            resolve_unresolved_to_scene(&u, &def_st, basis, max_depth.min(32))
                        })
                        .collect();
                    doc.defs.clip_paths.insert(
                        id.to_owned(),
                        SvgClipPath { id: id.to_owned(), units, transform, clip_path: nested_cp, children },
                    );
                }
            }
            "mask" => {
                if let Some(id) = el.attr("id") {
                    let (props, _) = collect_element_props(arena, idx, rules);
                    let units = parse_units(el.attr("maskunits"), SvgUnits::ObjectBoundingBox);
                    let content_units = parse_units(el.attr("maskcontentunits"), SvgUnits::UserSpaceOnUse);
                    let luminance = !props
                        .get("mask-type")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("alpha"));
                    let st = apply_props_to_style(base_style, &props, false);
                    let children: Vec<SvgSceneNode> = el
                        .children
                        .iter()
                        .filter_map(|&cid| {
                            let u = build_unresolved_subtree(arena, cid, rules, max_depth.min(32));
                            resolve_unresolved_to_scene(&u, &st, basis, max_depth.min(32))
                        })
                        .collect();
                    doc.defs.masks.insert(
                        id.to_owned(),
                        SvgMaskDef {
                            id: id.to_owned(),
                            units,
                            content_units,
                            luminance,
                            x: el.attr("x").and_then(parse_len).unwrap_or(SvgLen::Pct(-10.0)),
                            y: el.attr("y").and_then(parse_len).unwrap_or(SvgLen::Pct(-10.0)),
                            width: el.attr("width").and_then(parse_len).unwrap_or(SvgLen::Pct(120.0)),
                            height: el.attr("height").and_then(parse_len).unwrap_or(SvgLen::Pct(120.0)),
                            children,
                        },
                    );
                }
            }
            "pattern" => {
                if let Some(id) = el.attr("id") {
                    let units_explicit = el.attr("patternunits").map(|s| parse_units(Some(s), SvgUnits::ObjectBoundingBox));
                    let content_units_explicit = el.attr("patterncontentunits").map(|s| parse_units(Some(s), SvgUnits::UserSpaceOnUse));
                    let def_st = SvgStyle::svg_default();
                    let children: Vec<SvgSceneNode> = el
                        .children
                        .iter()
                        .filter_map(|&cid| {
                            let u = build_unresolved_subtree(arena, cid, rules, max_depth.min(32));
                            resolve_unresolved_to_scene(&u, &def_st, basis, max_depth.min(32))
                        })
                        .collect();
                    doc.defs.patterns.insert(
                        id.to_owned(),
                        SvgPattern {
                            id: id.to_owned(),
                            units: units_explicit.unwrap_or(SvgUnits::ObjectBoundingBox),
                            content_units: content_units_explicit.unwrap_or(SvgUnits::UserSpaceOnUse),
                            units_explicit,
                            content_units_explicit,
                            x: el.attr("x").and_then(parse_len),
                            y: el.attr("y").and_then(parse_len),
                            width: el.attr("width").and_then(parse_len),
                            height: el.attr("height").and_then(parse_len),
                            viewbox: el.attr("viewbox").and_then(parse_viewbox),
                            preserve_aspect_ratio: el.attr("preserveaspectratio").map(parse_preserve_aspect_ratio),
                            transform: el.attr("patterntransform").map(parse_transform),
                            href: el.attr("href").and_then(|s| s.trim().strip_prefix('#')).map(str::to_owned),
                            children,
                        },
                    );
                }
            }
            "symbol" => {
                if let Some(id) = el.attr("id") {
                    let viewbox = el.attr("viewbox").and_then(parse_viewbox);
                    let par = el.attr("preserveaspectratio").map(parse_preserve_aspect_ratio).unwrap_or_default();
                    let mut unresolved = Vec::new();
                    let mut scene_children = Vec::new();
                    let mut legacy_children = Vec::new();
                    let mut dummy_notes = SvgCollapse::default();
                    for &cid in &el.children {
                        let u = build_unresolved_subtree(arena, cid, rules, max_depth.min(32));
                        if let Some(sc) = resolve_unresolved_to_scene(&u, base_style, basis, max_depth.min(32)) {
                            scene_children.push(sc);
                        }
                        unresolved.push(u);
                    }
                    let mut tmp_scene = Vec::new();
                    build_render_trees(arena, &el.children, base_style, rules, basis, &mut legacy_children, &mut tmp_scene, &mut dummy_notes);
                    doc.defs.symbols.insert(
                        id.to_owned(),
                        SvgSymbol { id: id.to_owned(), viewbox, children: legacy_children, preserve_aspect_ratio: par, scene_children, unresolved },
                    );
                }
            }
            tag if is_renderable_tag(tag) => {
                if let Some(id) = el.attr("id") {
                    let u = build_unresolved_subtree(arena, idx, rules, max_depth.min(32));
                    if let Some(sc) = resolve_unresolved_to_scene(&u, base_style, basis, max_depth.min(32)) {
                        doc.defs.nodes_by_id.insert(
                            id.to_owned(),
                            SvgDefNode { id: id.to_owned(), unresolved: u, scene: sc },
                        );
                    }
                }
            }
            _ => {}
        }
    }
}
