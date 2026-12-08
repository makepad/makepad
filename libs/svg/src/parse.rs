#![forbid(unsafe_code)]
//! Zero-dependency, iterative SVG 2 parser building unified `SvgDocument` trees.
//! - Uses `crate::xml::parse_xml_arena` and `crate::css` (no `makepad-html` / `makepad-live-id`).
//! - Hoists `<defs>` and `id="..."` targets from ANY nesting depth via `crate::parse_defs`.
//! - Folds `<g>` nesting beyond `MAX_GROUP_DEPTH` iteratively (zero recursion, safe on 1 MiB stack).

use crate::css::{collect_element_props, collect_style_rules, CssRule};
use crate::document::*;
pub(crate) use crate::parse_defs::resolve_unresolved_to_scene;
use crate::parse_defs::{build_unresolved_subtree, collect_child_animations, hoist_all_defs};
use crate::style::{apply_props_to_style, parse_css_bg_color};
use crate::transform::{eval_transform_ops, parse_transform, parse_transform_ops, SvgTransformOp};
use crate::values::{
    parse_len, parse_preserve_aspect_ratio, parse_viewbox, viewbox_matrix, LenContext,
    PreserveAspectRatio, SvgLen,
};
use crate::xml::{parse_xml_arena, XmlArena, MAX_XML_DEPTH, MAX_XML_NODES};
use std::collections::HashMap;
use std::fmt;

/// Groups nest at most this deep in the tree; deeper groups fold into the group at this depth.
pub const MAX_GROUP_DEPTH: usize = 128;

/// Hard security/DoS limits for parsing, resolving, and tessellating untrusted SVGs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SvgLimits {
    pub max_xml_depth: usize,
    pub max_xml_nodes: usize,
    pub max_use_depth: usize,
    pub max_expanded_nodes: usize,
    pub max_path_vertices: usize,
}

impl Default for SvgLimits {
    fn default() -> Self {
        Self {
            max_xml_depth: MAX_XML_DEPTH,
            max_xml_nodes: MAX_XML_NODES,
            max_use_depth: 32,
            max_expanded_nodes: 16_384,
            max_path_vertices: 262_144,
        }
    }
}

/// Options controlling SVG parsing behavior and DoS limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SvgParseOptions {
    /// Spec default is `true` (black). Legacy Makepad UI compat wrapper passes `false` (white).
    pub default_fill_black: bool,
    pub limits: SvgLimits,
}

impl Default for SvgParseOptions {
    fn default() -> Self {
        Self { default_fill_black: true, limits: SvgLimits::default() }
    }
}

impl SvgParseOptions {
    /// Web/SVG 2 spec-conforming options (`default_fill_black: true`).
    pub fn web() -> Self {
        Self::default()
    }

    /// Backwards-compatible Makepad UI options (`default_fill_black: false`).
    pub fn compat() -> Self {
        Self { default_fill_black: false, limits: SvgLimits::default() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SvgError {
    EmptyInput,
    NoSvgRoot,
    NodeLimitExceeded { limit: usize },
}

impl fmt::Display for SvgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SvgError::EmptyInput => write!(f, "empty SVG input"),
            SvgError::NoSvgRoot => write!(f, "no <svg> root element found"),
            SvgError::NodeLimitExceeded { limit } => write!(f, "SVG exceeded max XML node limit ({limit})"),
        }
    }
}

impl std::error::Error for SvgError {}

/// What the parse folded away when groups nested past `MAX_GROUP_DEPTH`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SvgCollapse {
    pub deepest: usize,
    pub groups: usize,
    pub animations_dropped: usize,
}

/// Parses SVG markup using the provided `SvgParseOptions`.
pub fn parse_svg_with(source: &str, opts: &SvgParseOptions) -> Result<SvgDocument, SvgError> {
    if source.trim().is_empty() {
        return Err(SvgError::EmptyInput);
    }
    let arena = parse_xml_arena(source, opts.limits.max_xml_nodes);
    let Some(root_idx) = arena.root else {
        return Err(SvgError::NoSvgRoot);
    };

    let rules = collect_style_rules(&arena, root_idx);
    let root_el = &arena.nodes[root_idx];
    let mut doc = SvgDocument::default();
    doc.default_fill_black = opts.default_fill_black;
    for node in arena.nodes.iter().filter(|n| n.tag == "style") {
        doc.style_css.push_str(&node.text);
        doc.style_css.push('\n');
    }

    doc.viewbox = root_el.attr("viewbox").and_then(parse_viewbox);
    doc.width_len = root_el.attr("width").and_then(parse_len);
    doc.height_len = root_el.attr("height").and_then(parse_len);
    doc.width = doc.width_len.and_then(abs_svg_len);
    doc.height = doc.height_len.and_then(abs_svg_len);
    if let Some(par) = root_el.attr("preserveaspectratio") {
        doc.preserve_aspect_ratio = parse_preserve_aspect_ratio(par);
    }

    let (root_props, _) = collect_element_props(&arena, root_idx, &rules);
    if let Some(bg) = root_props.get("background-color").or_else(|| root_props.get("background")) {
        doc.root_background = parse_css_bg_color(bg);
    }
    let (ov_x, ov_y) = parse_overflow_visible(&root_props);
    doc.overflow_x_visible = ov_x;
    doc.overflow_y_visible = ov_y;

    let initial_style = if opts.default_fill_black {
        SvgStyle::svg_default()
    } else {
        SvgStyle::default()
    };
    let mut base_style = apply_props_to_style(&initial_style, &root_props, true);
    doc.root_filter = std::mem::take(&mut base_style.filter_steps);
    let root_contents = root_props
        .get("display")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("contents"));

    let basis = doc.viewbox.map_or_else(|| doc.logical_size(), |vb| {
        if vb.width > 0.0 && vb.height > 0.0 { (vb.width, vb.height) } else { doc.logical_size() }
    });

    hoist_all_defs(&arena, root_idx, &rules, &base_style, basis, opts.limits.max_xml_depth, &mut doc);

    let mut notes = SvgCollapse::default();
    if !base_style.display_none && !root_contents {
        build_render_trees(
            &arena,
            &root_el.children,
            &base_style,
            &rules,
            basis,
            &mut doc.root,
            &mut doc.nodes,
            &mut notes,
        );
    }
    if notes.groups > 0 {
        doc.collapse = Some(notes);
    }

    doc.resolve_gradient_hrefs();
    doc.resolve_pattern_hrefs();
    Ok(doc)
}

/// Backwards-compatible SVG parser wrapper (never returns `Err`; defaults unspecified fill
/// to white for existing Makepad UI icons until Slice 3 migrates them).
pub fn parse_svg(svg_str: &str) -> SvgDocument {
    parse_svg_with(svg_str, &SvgParseOptions::compat()).unwrap_or_default()
}

fn abs_svg_len(l: SvgLen) -> Option<f32> {
    match l {
        SvgLen::Px(v) => Some(v),
        SvgLen::Em(e) => Some(e * 16.0),
        SvgLen::Ex(x) => Some(x * 8.0),
        SvgLen::Rem(r) => Some(r * 16.0),
        SvgLen::Pct(_) | SvgLen::Calc { .. } => None,
    }
}

pub(crate) fn parse_overflow_visible(props: &HashMap<String, String>) -> (bool, bool) {
    let (mut vx, mut vy) = (false, false);
    if let Some(ov) = props.get("overflow") {
        let mut toks = ov.split_ascii_whitespace();
        if let Some(first) = toks.next() {
            vx = first.eq_ignore_ascii_case("visible");
            vy = toks.next().map_or(vx, |second| second.eq_ignore_ascii_case("visible"));
        }
    }
    if let Some(ovx) = props.get("overflow-x") {
        vx = ovx.trim().eq_ignore_ascii_case("visible");
    }
    if let Some(ovy) = props.get("overflow-y") {
        vy = ovy.trim().eq_ignore_ascii_case("visible");
    }
    (vx, vy)
}

pub(crate) fn resolve_transform_from_props(
    attr_tf: Option<&str>,
    css_tf: Option<&str>,
    basis: (f32, f32),
    font_size: f32,
) -> (Transform2d, Vec<SvgTransformOp>) {
    let ops = css_tf
        .and_then(|s| parse_transform_ops(s, true))
        .or_else(|| attr_tf.and_then(|s| parse_transform_ops(s, false)));
    if let Some(ops) = ops {
        let m = eval_transform_ops(
            &ops,
            [0.0, 0.0, basis.0, basis.1],
            LenContext { basis: basis.0, font_size, root_font_size: 16.0 },
        );
        return (m, ops);
    }
    let m = css_tf.or(attr_tf).map(parse_transform).unwrap_or_default();
    (m, Vec::new())
}

fn scene_leaf_to_legacy(node: &SvgSceneNode, basis: (f32, f32)) -> Option<SvgNode> {
    let (vw, vh) = basis;
    let diag = vw.hypot(vh) * std::f32::consts::FRAC_1_SQRT_2;
    let ctx = |b: f32| LenContext { basis: b, font_size: node.style.font_size, root_font_size: 16.0 };
    Some(match &node.kind {
        SvgSceneKind::Path { path } => SvgNode::Path(SvgPath {
            id: node.id.clone(),
            style: node.style.clone(),
            transform: node.transform,
            path: path.clone(),
            animations: node.animations.clone(),
            animate_transforms: node.animate_transforms.clone(),
        }),
        SvgSceneKind::Rect { x, y, width, height, rx, ry } => {
            let w = width.resolve_ctx(ctx(vw)).max(0.0);
            let h = height.resolve_ctx(ctx(vh)).max(0.0);
            let (rx_v, ry_v) = match (rx, ry) {
                (Some(a), Some(b)) => (a.resolve_ctx(ctx(vw)).max(0.0), b.resolve_ctx(ctx(vh)).max(0.0)),
                (Some(a), None) => { let v = a.resolve_ctx(ctx(vw)).max(0.0); (v, v) }
                (None, Some(b)) => { let v = b.resolve_ctx(ctx(vh)).max(0.0); (v, v) }
                (None, None) => (0.0, 0.0),
            };
            SvgNode::Rect(SvgRect {
                id: node.id.clone(),
                style: node.style.clone(),
                transform: node.transform,
                x: x.resolve_ctx(ctx(vw)),
                y: y.resolve_ctx(ctx(vh)),
                width: w,
                height: h,
                rx: rx_v.min(w * 0.5),
                ry: ry_v.min(h * 0.5),
                animations: node.animations.clone(),
                animate_transforms: node.animate_transforms.clone(),
            })
        }
        SvgSceneKind::Circle { cx, cy, r } => SvgNode::Circle(SvgCircle {
            id: node.id.clone(),
            style: node.style.clone(),
            transform: node.transform,
            cx: cx.resolve_ctx(ctx(vw)),
            cy: cy.resolve_ctx(ctx(vh)),
            r: r.resolve_ctx(ctx(diag)).max(0.0),
            animations: node.animations.clone(),
            animate_transforms: node.animate_transforms.clone(),
        }),
        SvgSceneKind::Ellipse { cx, cy, rx, ry } => SvgNode::Ellipse(SvgEllipse {
            id: node.id.clone(),
            style: node.style.clone(),
            transform: node.transform,
            cx: cx.resolve_ctx(ctx(vw)),
            cy: cy.resolve_ctx(ctx(vh)),
            rx: rx.resolve_ctx(ctx(vw)).max(0.0),
            ry: ry.resolve_ctx(ctx(vh)).max(0.0),
            animations: node.animations.clone(),
            animate_transforms: node.animate_transforms.clone(),
        }),
        SvgSceneKind::Line { x1, y1, x2, y2 } => SvgNode::Line(SvgLine {
            id: node.id.clone(),
            style: node.style.clone(),
            transform: node.transform,
            x1: x1.resolve_ctx(ctx(vw)),
            y1: y1.resolve_ctx(ctx(vh)),
            x2: x2.resolve_ctx(ctx(vw)),
            y2: y2.resolve_ctx(ctx(vh)),
            animations: node.animations.clone(),
            animate_transforms: node.animate_transforms.clone(),
        }),
        SvgSceneKind::Polyline { points } => SvgNode::Polyline(SvgPolyline {
            id: node.id.clone(),
            style: node.style.clone(),
            transform: node.transform,
            points: points.clone(),
            animations: node.animations.clone(),
            animate_transforms: node.animate_transforms.clone(),
        }),
        SvgSceneKind::Polygon { points } => SvgNode::Polygon(SvgPolygon {
            id: node.id.clone(),
            style: node.style.clone(),
            transform: node.transform,
            points: points.clone(),
            animations: node.animations.clone(),
            animate_transforms: node.animate_transforms.clone(),
        }),
        SvgSceneKind::Use { href, x, y, width, height } => SvgNode::Use(SvgUse {
            id: node.id.clone(),
            href: href.clone(),
            x: x.resolve_ctx(ctx(vw)),
            y: y.resolve_ctx(ctx(vh)),
            width: width.map(|l| l.resolve_ctx(ctx(vw))),
            height: height.map(|l| l.resolve_ctx(ctx(vh))),
            style: node.style.clone(),
            transform: node.transform,
            animations: node.animations.clone(),
            animate_transforms: node.animate_transforms.clone(),
        }),
        _ => return None,
    })
}

/// Iteratively walks `root_children` in `arena`, producing BOTH `out_legacy` (with `<g>` folded
/// at `MAX_GROUP_DEPTH`) and `out_scene` (full SVG 2 scene tree), using O(1) call-stack depth.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_render_trees(
    arena: &XmlArena,
    root_children: &[usize],
    root_style: &SvgStyle,
    rules: &[CssRule],
    root_basis: (f32, f32),
    out_legacy: &mut Vec<SvgNode>,
    out_scene: &mut Vec<SvgSceneNode>,
    notes: &mut SvgCollapse,
) {
    enum ContainerKind {
        Root,
        Group {
            id: Option<String>,
            transform: Transform2d,
            transform_ops: Vec<SvgTransformOp>,
            animations: Vec<SvgAnimate>,
            animate_transforms: Vec<SvgAnimateTransform>,
        },
        NestedSvg {
            id: Option<String>,
            x: SvgLen,
            y: SvgLen,
            width: Option<SvgLen>,
            height: Option<SvgLen>,
            viewbox: Option<ViewBox>,
            preserve_aspect_ratio: PreserveAspectRatio,
            overflow_x_visible: bool,
            overflow_y_visible: bool,
            transform: Transform2d,
            transform_ops: Vec<SvgTransformOp>,
            legacy_xf: Transform2d,
            animations: Vec<SvgAnimate>,
            animate_transforms: Vec<SvgAnimateTransform>,
        },
        Folded {
            folded_xf: Transform2d,
        },
    }

    struct Frame {
        children_ids: Vec<usize>,
        cursor: usize,
        style: SvgStyle,
        basis: (f32, f32),
        group_depth: usize,
        kind: ContainerKind,
        legacy_out: Vec<SvgNode>,
        scene_out: Vec<SvgSceneNode>,
    }

    let mut stack = vec![Frame {
        children_ids: root_children.to_vec(),
        cursor: 0,
        style: root_style.clone(),
        basis: root_basis,
        group_depth: 0,
        kind: ContainerKind::Root,
        legacy_out: Vec::new(),
        scene_out: Vec::new(),
    }];

    while let Some(top) = stack.last_mut() {
        if top.cursor < top.children_ids.len() {
            let cid = top.children_ids[top.cursor];
            top.cursor += 1;
            let el = &arena.nodes[cid];
            let tag = el.tag.as_str();
            if matches!(
                tag,
                "defs" | "lineargradient" | "radialgradient" | "clippath" | "mask" | "pattern"
                    | "symbol" | "filter" | "style" | "title" | "desc" | "metadata" | "view"
                    | "animate" | "animatetransform"
            ) {
                continue;
            }
            let parent_style = top.style.clone();
            let basis = top.basis;
            let cur_depth = top.group_depth;
            let parent_folded_xf = match &top.kind {
                ContainerKind::Folded { folded_xf } => Some(*folded_xf),
                _ => None,
            };

            let (props, css_tf) = collect_element_props(arena, cid, rules);
            let is_contents = props.get("display").is_some_and(|v| v.trim().eq_ignore_ascii_case("contents"));
            let mut style = apply_props_to_style(&parent_style, &props, false);
            let (mut transform, mut transform_ops) =
                resolve_transform_from_props(el.attr("transform"), css_tf.as_deref(), basis, style.font_size);

            if is_contents {
                if matches!(tag, "g" | "a" | "switch" | "svg" | "use") {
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
            if style.display_none {
                continue;
            }

            if matches!(tag, "g" | "a" | "switch") {
                let next_depth = cur_depth + 1;
                notes.deepest = notes.deepest.max(next_depth);
                let (animations, animate_transforms) = collect_child_animations(arena, cid);
                if next_depth > MAX_GROUP_DEPTH {
                    notes.groups += 1;
                    notes.animations_dropped += animations.len() + animate_transforms.len();
                    let folded_xf = match parent_folded_xf {
                        Some(outer) => transform.then(&outer),
                        None => transform,
                    };
                    stack.push(Frame {
                        children_ids: el.children.clone(),
                        cursor: 0,
                        style,
                        basis,
                        group_depth: next_depth,
                        kind: ContainerKind::Folded { folded_xf },
                        legacy_out: Vec::new(),
                        scene_out: Vec::new(),
                    });
                } else {
                    stack.push(Frame {
                        children_ids: el.children.clone(),
                        cursor: 0,
                        style,
                        basis,
                        group_depth: next_depth,
                        kind: ContainerKind::Group {
                            id: el.attr("id").map(str::to_owned),
                            transform,
                            transform_ops,
                            animations,
                            animate_transforms,
                        },
                        legacy_out: Vec::new(),
                        scene_out: Vec::new(),
                    });
                }
                continue;
            }

            if tag == "svg" {
                let next_depth = cur_depth + 1;
                let (animations, animate_transforms) = collect_child_animations(arena, cid);
                if next_depth > MAX_GROUP_DEPTH {
                    notes.groups += 1;
                    notes.animations_dropped += animations.len() + animate_transforms.len();
                    let folded_xf = match parent_folded_xf {
                        Some(outer) => transform.then(&outer),
                        None => transform,
                    };
                    stack.push(Frame {
                        children_ids: el.children.clone(),
                        cursor: 0,
                        style,
                        basis,
                        group_depth: next_depth,
                        kind: ContainerKind::Folded { folded_xf },
                        legacy_out: Vec::new(),
                        scene_out: Vec::new(),
                    });
                } else if is_contents {
                    stack.push(Frame {
                        children_ids: el.children.clone(),
                        cursor: 0,
                        style,
                        basis,
                        group_depth: next_depth,
                        kind: ContainerKind::Group {
                            id: el.attr("id").map(str::to_owned),
                            transform,
                            transform_ops,
                            animations,
                            animate_transforms,
                        },
                        legacy_out: Vec::new(),
                        scene_out: Vec::new(),
                    });
                } else {
                    let x = el.attr("x").and_then(parse_len).unwrap_or(SvgLen::Px(0.0));
                    let y = el.attr("y").and_then(parse_len).unwrap_or(SvgLen::Px(0.0));
                    let width = el.attr("width").and_then(parse_len);
                    let height = el.attr("height").and_then(parse_len);
                    let viewbox = el.attr("viewbox").and_then(parse_viewbox);
                    let par = el.attr("preserveaspectratio").map(parse_preserve_aspect_ratio).unwrap_or_default();
                    let (ov_x, ov_y) = parse_overflow_visible(&props);
                    let rw = width.map_or(basis.0, |l| l.resolve(basis.0));
                    let rh = height.map_or(basis.1, |l| l.resolve(basis.1));
                    let child_basis = viewbox.map_or((rw, rh), |vb| (vb.width, vb.height));
                    let mut legacy_xf = Transform2d::translate(x.resolve(basis.0), y.resolve(basis.1)).then(&transform);
                    if let Some(ref vb) = viewbox {
                        legacy_xf = viewbox_matrix(vb, rw, rh, par).then(&legacy_xf);
                    }
                    stack.push(Frame {
                        children_ids: el.children.clone(),
                        cursor: 0,
                        style,
                        basis: child_basis,
                        group_depth: next_depth,
                        kind: ContainerKind::NestedSvg {
                            id: el.attr("id").map(str::to_owned),
                            x, y, width, height, viewbox,
                            preserve_aspect_ratio: par,
                            overflow_x_visible: ov_x,
                            overflow_y_visible: ov_y,
                            transform,
                            transform_ops,
                            legacy_xf,
                            animations,
                            animate_transforms,
                        },
                        legacy_out: Vec::new(),
                        scene_out: Vec::new(),
                    });
                }
                continue;
            }

            let unres = build_unresolved_subtree(arena, cid, rules, 4);
            if let Some(mut scene_node) = resolve_unresolved_to_scene(&unres, &parent_style, basis, 4) {
                if let Some(folded) = parent_folded_xf {
                    scene_node.transform = scene_node.transform.then(&folded);
                }
                if let Some(legacy_node) = scene_leaf_to_legacy(&scene_node, basis) {
                    top.legacy_out.push(legacy_node);
                }
                top.scene_out.push(scene_node);
            }
        } else if let Some(done) = stack.pop() {
            match done.kind {
                ContainerKind::Root => {
                    *out_legacy = done.legacy_out;
                    *out_scene = done.scene_out;
                    return;
                }
                ContainerKind::Folded { .. } => {
                    if let Some(parent) = stack.last_mut() {
                        parent.legacy_out.extend(done.legacy_out);
                        parent.scene_out.extend(done.scene_out);
                    }
                }
                ContainerKind::Group { id, transform, transform_ops, animations, animate_transforms } => {
                    if let Some(parent) = stack.last_mut() {
                        parent.legacy_out.push(SvgNode::Group(SvgGroup {
                            id: id.clone(),
                            style: done.style.clone(),
                            transform,
                            children: done.legacy_out,
                            animations: animations.clone(),
                            animate_transforms: animate_transforms.clone(),
                        }));
                        parent.scene_out.push(SvgSceneNode {
                            id,
                            style: done.style,
                            transform,
                            transform_ops,
                            kind: SvgSceneKind::Group(done.scene_out),
                            animations,
                            animate_transforms,
                            prepared_path_anims: Vec::new(),
                        });
                    }
                }
                ContainerKind::NestedSvg {
                    id, x, y, width, height, viewbox, preserve_aspect_ratio,
                    overflow_x_visible, overflow_y_visible, transform, transform_ops,
                    legacy_xf, animations, animate_transforms,
                } => {
                    if let Some(parent) = stack.last_mut() {
                        parent.legacy_out.push(SvgNode::Group(SvgGroup {
                            id: id.clone(),
                            style: done.style.clone(),
                            transform: legacy_xf,
                            children: done.legacy_out,
                            animations: animations.clone(),
                            animate_transforms: animate_transforms.clone(),
                        }));
                        parent.scene_out.push(SvgSceneNode {
                            id,
                            style: done.style,
                            transform,
                            transform_ops,
                            kind: SvgSceneKind::NestedSvg {
                                x, y, width, height, viewbox, preserve_aspect_ratio,
                                overflow_x_visible, overflow_y_visible,
                                children: done.scene_out,
                            },
                            animations,
                            animate_transforms,
                            prepared_path_anims: Vec::new(),
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECT: &str = r#"<rect x="0" y="0" width="1" height="1"/>"#;

    fn nested(depth: usize, open: &str, leaf: &str) -> String {
        format!("<svg>{}{}{}</svg>", open.repeat(depth), leaf, "</g>".repeat(depth))
    }

    fn group_depth(doc: &SvgDocument) -> usize {
        let mut deepest = 0;
        let mut stack: Vec<(&SvgNode, usize)> = doc.root.iter().map(|n| (n, 0)).collect();
        while let Some((node, depth)) = stack.pop() {
            if let SvgNode::Group(g) = node {
                deepest = deepest.max(depth + 1);
                stack.extend(g.children.iter().map(|n| (n, depth + 1)));
            }
        }
        deepest
    }

    fn rects(doc: &SvgDocument) -> Vec<(Option<SvgPaint>, (f32, f32))> {
        let mut out = Vec::new();
        let mut stack: Vec<(&SvgNode, Transform2d)> =
            doc.root.iter().rev().map(|n| (n, Transform2d::identity())).collect();
        while let Some((node, parent)) = stack.pop() {
            match node {
                SvgNode::Group(g) => {
                    let xf = g.transform.then(&parent);
                    stack.extend(g.children.iter().rev().map(|n| (n, xf)));
                }
                SvgNode::Rect(r) => {
                    let xf = r.transform.then(&parent);
                    out.push((r.style.fill.clone(), (xf.a * r.x + xf.c * r.y + xf.e, xf.b * r.x + xf.d * r.y + xf.f)));
                }
                _ => {}
            }
        }
        out
    }

    #[test]
    fn deep_groups_fold_into_the_bound() {
        let open = r#"<g transform="translate(1,0)">"#;
        let doc = parse_svg(&nested(200, open, RECT));
        assert_eq!(group_depth(&doc), 128, "200 nested groups fold to the bound");
        let found = rects(&doc);
        assert_eq!(found.len(), 1, "no leaf is lost");
        assert_eq!(found[0].1, (200.0, 0.0), "folded transforms compose into the leaf");
        assert_eq!(
            doc.collapse,
            Some(SvgCollapse { deepest: 200, groups: 72, animations_dropped: 0 }),
            "the fold is counted"
        );

        let doc = parse_svg(&nested(128, open, RECT));
        assert_eq!(group_depth(&doc), 128);
        assert_eq!(rects(&doc)[0].1, (128.0, 0.0), "128 levels are not folded");
        assert_eq!(doc.collapse, None, "nothing folded at the bound");

        let svg = format!(
            "<svg>{}<g fill=\"red\"><rect x=\"1\" width=\"1\" height=\"1\"/></g><g transform=\"translate(0,5)\"><rect x=\"2\" width=\"1\" height=\"1\"/></g>{}</svg>",
            "<g>".repeat(128),
            "</g>".repeat(128)
        );
        let doc = parse_svg(&svg);
        let found = rects(&doc);
        assert_eq!(group_depth(&doc), 128);
        assert!(matches!(found[0].0, Some(SvgPaint::Color(r, _, _, _)) if r == 1.0), "folded fill is inherited: {:?}", found[0].0);
        assert_eq!((found[0].1, found[1].1), ((1.0, 0.0), (2.0, 5.0)), "document order and transforms");

        let svg = format!(
            "<svg>{}<g transform=\"translate(3,0)\"><animateTransform attributeName=\"transform\" type=\"rotate\" from=\"0\" to=\"90\" dur=\"1s\"/>{}</g>{}</svg>",
            "<g>".repeat(128),
            RECT,
            "</g>".repeat(128)
        );
        let doc = parse_svg(&svg);
        assert_eq!(doc.collapse.as_ref().map(|c| c.animations_dropped), Some(1));
        assert_eq!(rects(&doc)[0].1, (3.0, 0.0), "the leaf is at the static position");
        assert!(!doc.has_animations(), "the dropped animation is gone");

        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let doc = parse_svg(&nested(4000, "<g>", RECT));
                assert_eq!(group_depth(&doc), 128);
                let _ = doc.compute_bounds();
                let _ = doc.has_animations();
            })
            .unwrap()
            .join()
            .expect("4000 nested groups parse, read and drop on a 1 MiB stack");
    }
}
