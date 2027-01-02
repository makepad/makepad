#![forbid(unsafe_code)]
//! SVG 2 scene resolution utilities:
//! - `SvgBudget` cycle & Billion-Laughs total-node guard across `<use>`, `<clipPath>`, `<mask>`, `<pattern>`, `<filter>`.
//! - Spec-compliant `<use>` instantiation preserving shadow-tree style inheritance.
//! - Memoized `node_local_bbox` / `node_stroke_bbox` / `compose_node_transform` (eliminating O(2^D) blowup).
//! - `svg_intrinsic_size()`, `apply_svg_view_fragment()`, and full `<clipPath>` point hit-testing.

use crate::document::*;
use crate::geometry::{flatten_path, point_in_subpaths, rect_to_path};
use crate::parse::{resolve_unresolved_to_scene, SvgLimits};
use crate::path::{FillRule, PathCmd};
use crate::transform::{eval_transform_ops, eval_transform_ops_4x4, parse_transform, SvgTransformOp, Transform2d, TransformBox};
use crate::values::{parse_svg_view_fragment, viewbox_matrix, LenContext, SvgUnits};
use std::collections::HashMap;

/// Cycle detector + total expanded-node budget shared across `<use>`, `<clipPath>`, `<mask>`,
/// `<pattern>`, and `<filter>` traversal.
#[derive(Clone, Debug)]
pub struct SvgBudget {
    pub max_depth: usize,
    pub max_nodes: usize,
    pub visited_nodes: usize,
    pub active_ids: Vec<String>,
}

impl Default for SvgBudget {
    fn default() -> Self {
        Self {
            max_depth: 32,
            max_nodes: 16_384,
            visited_nodes: 0,
            active_ids: Vec::new(),
        }
    }
}

impl SvgBudget {
    pub fn from_limits(limits: &SvgLimits) -> Self {
        Self {
            max_depth: limits.max_use_depth,
            max_nodes: limits.max_expanded_nodes,
            visited_nodes: 0,
            active_ids: Vec::new(),
        }
    }

    /// Consumes one node visit from the budget; returns `false` if budget exhausted.
    pub fn enter_node(&mut self) -> bool {
        if self.visited_nodes >= self.max_nodes {
            return false;
        }
        self.visited_nodes += 1;
        true
    }

    /// Enters a referenced resource ID (`<use>`, `<clipPath>`, `<mask>`, `<pattern>`, `<filter>`).
    /// Returns `false` if already active (cycle!), depth limit reached, or node budget exhausted.
    pub fn push_ref(&mut self, id: &str) -> bool {
        if self.active_ids.len() >= self.max_depth
            || self.visited_nodes >= self.max_nodes
            || self.active_ids.iter().any(|s| s == id)
        {
            return false;
        }
        self.visited_nodes += 1;
        self.active_ids.push(id.to_owned());
        true
    }

    pub fn pop_ref(&mut self) {
        self.active_ids.pop();
    }

    pub fn is_exhausted(&self) -> bool {
        self.visited_nodes >= self.max_nodes
    }
}

/// Memoization cache eliminating O(2^D) recomputation on nested `transform-box: fill-box/stroke-box`.
/// A node is known by its address, so a cache serves only nodes that all live as long as it does:
/// clear it, or take another, for an instantiated `<use>` subtree.
#[derive(Clone, Debug, Default)]
pub struct BboxCache {
    nodes: HashMap<usize, NodeBoxes, foldhash::fast::RandomState>,
}

/// A node's boxes once worked out (`Some(None)`: it has none).
#[derive(Clone, Debug, Default)]
struct NodeBoxes {
    local: Option<Option<[f32; 4]>>,
    stroke: Option<Option<[f32; 4]>>,
}

impl BboxCache {
    pub fn clear(&mut self) {
        self.nodes.clear();
    }
}

/// Instantiates a single `<use href="#id">` target with spec-compliant style inheritance from `host_style`.
pub fn instantiate_use(
    doc: &SvgDocument,
    href: &str,
    host_style: &SvgStyle,
    basis: (f32, f32),
    budget: &mut SvgBudget,
) -> Option<Vec<SvgSceneNode>> {
    if !budget.push_ref(href) {
        return None;
    }
    let mut result = instantiate_use_inner(doc, href, host_style, basis, budget);
    if let (Some(nodes), Some(time)) = (&mut result, doc.sample_time) {
        crate::animate::sample_nodes(nodes, time);
    }
    budget.pop_ref();
    result
}

fn instantiate_use_inner(
    doc: &SvgDocument,
    href: &str,
    host_style: &SvgStyle,
    basis: (f32, f32),
    budget: &mut SvgBudget,
) -> Option<Vec<SvgSceneNode>> {
    if let Some(sym) = doc.defs.symbols.get(href) {
        let mut out = Vec::new();
        for u in &sym.unresolved {
            if !budget.enter_node() {
                break;
            }
            if let Some(node) = resolve_unresolved_to_scene(u, host_style, basis, budget.max_depth) {
                out.push(node);
            }
        }
        Some(out)
    } else if let Some(def) = doc.defs.nodes_by_id.get(href) {
        resolve_unresolved_to_scene(&def.unresolved, host_style, basis, budget.max_depth).map(|n| vec![n])
    } else {
        None
    }
}

/// Visits every expanded leaf/group in `nodes`, recursively resolving `<use>` elements
/// strictly within `budget` (preventing both cycles and Billion-Laughs amplification).
pub fn walk_expanded_scene(
    doc: &SvgDocument,
    nodes: &[SvgSceneNode],
    parent_xf: &Transform2d,
    basis: (f32, f32),
    budget: &mut SvgBudget,
    visitor: &mut impl FnMut(&SvgSceneNode, &Transform2d),
) {
    for node in nodes {
        if !budget.enter_node() {
            return;
        }
        let xf = node.transform.then(parent_xf);
        match &node.kind {
            SvgSceneKind::Group(children) => {
                walk_expanded_scene(doc, children, &xf, basis, budget, visitor);
            }
            SvgSceneKind::NestedSvg { x, y, width, height, viewbox, preserve_aspect_ratio, children, .. } => {
                let rw = width.map_or(basis.0, |l| l.resolve(basis.0));
                let rh = height.map_or(basis.1, |l| l.resolve(basis.1));
                let mut inner_xf = Transform2d::translate(x.resolve(basis.0), y.resolve(basis.1)).then(&xf);
                let child_basis = if let Some(ref vb) = viewbox {
                    inner_xf = viewbox_matrix(vb, rw, rh, *preserve_aspect_ratio).then(&inner_xf);
                    (vb.width, vb.height)
                } else {
                    (rw, rh)
                };
                walk_expanded_scene(doc, children, &inner_xf, child_basis, budget, visitor);
            }
            SvgSceneKind::Use { href, x, y, width, height } => {
                if !budget.push_ref(href) {
                    continue;
                }
                let mut use_xf = Transform2d::translate(x.resolve(basis.0), y.resolve(basis.1)).then(&xf);
                if let Some(sym) = doc.defs.symbols.get(href) {
                    if let Some(ref vb) = sym.viewbox {
                        let w = width.map_or(vb.width, |l| l.resolve(basis.0));
                        let h = height.map_or(vb.height, |l| l.resolve(basis.1));
                        use_xf = viewbox_matrix(vb, w, h, sym.preserve_aspect_ratio).then(&use_xf);
                    }
                    let mut instantiated = Vec::new();
                    for u in &sym.unresolved {
                        if let Some(n) = resolve_unresolved_to_scene(u, &node.style, basis, budget.max_depth) {
                            instantiated.push(n);
                        }
                    }
                    walk_expanded_scene(doc, &instantiated, &use_xf, basis, budget, visitor);
                } else if let Some(def) = doc.defs.nodes_by_id.get(href) {
                    if let Some(inst) = resolve_unresolved_to_scene(&def.unresolved, &node.style, basis, budget.max_depth) {
                        walk_expanded_scene(doc, &[inst], &use_xf, basis, budget, visitor);
                    }
                }
                budget.pop_ref();
            }
            _ => visitor(node, &xf),
        }
    }
}

/// Computes the CSS/SVG `transform` of `node`, resolving `transform-box`, `transform-origin`,
/// and individual `translate`/`rotate`/`scale` properties using memoized bboxes.
pub fn compose_node_transform(
    doc: &SvgDocument,
    node: &SvgSceneNode,
    basis: (f32, f32),
    budget: &mut SvgBudget,
    cache: &mut BboxCache,
) -> Transform2d {
    let st = &node.style;
    let has_ind = st.translate.is_some() || st.rotate.is_some() || st.scale.is_some();
    if node.transform_ops.is_empty() && node.transform.is_identity() && !has_ind {
        return Transform2d::identity();
    }
    let default_box = [0.0, 0.0, basis.0, basis.1];
    let ref_box = match st.transform_box {
        TransformBox::ViewBox => default_box,
        TransformBox::FillBox => node_local_bbox(doc, node, basis, budget, cache).unwrap_or(default_box),
        TransformBox::StrokeBox => node_stroke_bbox(doc, node, basis, budget, cache).unwrap_or(default_box),
    };
    let ref_w = (ref_box[2] - ref_box[0]).max(0.0);
    let ref_h = (ref_box[3] - ref_box[1]).max(0.0);
    let ctx = |b: f32| LenContext { basis: b, font_size: st.font_size, root_font_size: 16.0 };

    let mut m = Transform2d::identity();
    if let Some((tx, ty)) = st.translate {
        m = Transform2d::translate(tx.resolve_ctx(ctx(ref_w)), ty.resolve_ctx(ctx(ref_h))).then(&m);
    }
    if let Some(deg) = st.rotate {
        m = Transform2d::rotate(deg.to_radians()).then(&m);
    }
    if let Some((sx, sy)) = st.scale {
        m = Transform2d::scale(sx, sy).then(&m);
    }
    let has_3d = node.transform_ops.iter().any(|op| matches!(op, SvgTransformOp::Matrix3d(_)));
    let ops_box = [ref_box[0], ref_box[1], ref_w, ref_h];
    if !has_3d && !node.transform_ops.is_empty() {
        let ops_xf = eval_transform_ops(&node.transform_ops, ops_box, ctx(ref_w));
        m = ops_xf.then(&m);
    } else if !has_3d && !node.transform.is_identity() {
        m = node.transform.then(&m);
    }
    let (ox, oy) = match st.transform_origin {
        Some((x, y)) => {
            let rx = x.resolve_ctx(ctx(ref_w));
            let ry = y.resolve_ctx(ctx(ref_h));
            match st.transform_box {
                TransformBox::ViewBox => (rx, ry),
                _ => (ref_box[0] + rx, ref_box[1] + ry),
            }
        }
        None => match st.transform_box {
            TransformBox::ViewBox => (0.0, 0.0),
            _ => (ref_box[0], ref_box[1]),
        },
    };
    if has_3d {
        // CSS Transforms 2 §6: origin, then the parent's perspective about its origin.
        use crate::transform_3d::{flatten, from_2d, mul4, perspective4, translate4};
        let ops4 = eval_transform_ops_4x4(&node.transform_ops, ops_box, ctx(ref_w));
        let local = mul4(&from_2d(&m), &ops4);
        let mut m4 = mul4(&translate4(ox, oy, 0.0), &mul4(&local, &translate4(-ox, -oy, 0.0)));
        if let Some((d, px, py)) = st.parent_perspective {
            let (px, py) = (px.resolve_ctx(ctx(default_box[2])), py.resolve_ctx(ctx(default_box[3])));
            m4 = mul4(&translate4(px, py, 0.0), &mul4(&perspective4(d), &mul4(&translate4(-px, -py, 0.0), &m4)));
        }
        return flatten(&m4, ref_box[0] + ref_w * 0.5, ref_box[1] + ref_h * 0.5).validate_or_identity();
    }
    if ox == 0.0 && oy == 0.0 {
        m.validate_or_identity()
    } else {
        Transform2d::translate(-ox, -oy)
            .then(&m)
            .then(&Transform2d::translate(ox, oy))
            .validate_or_identity()
    }
}

/// Returns memoized local bounding box `[min_x, min_y, max_x, max_y]` in `node`'s coordinate space.
pub fn node_local_bbox(
    doc: &SvgDocument,
    node: &SvgSceneNode,
    basis: (f32, f32),
    budget: &mut SvgBudget,
    cache: &mut BboxCache,
) -> Option<[f32; 4]> {
    let key = (node as *const SvgSceneNode) as usize;
    if let Some(cached) = cache.nodes.get(&key).and_then(|b| b.local) {
        return cached;
    }
    if !budget.enter_node() {
        return None;
    }
    let (vw, vh) = basis;
    let diag = vw.hypot(vh) * std::f32::consts::FRAC_1_SQRT_2;
    let ctx = |b: f32| LenContext { basis: b, font_size: node.style.font_size, root_font_size: 16.0 };
    let res = match &node.kind {
        SvgSceneKind::Rect { x, y, width, height, .. } => {
            let (x0, y0) = (x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)));
            let (w, h) = (width.resolve_ctx(ctx(vw)).max(0.0), height.resolve_ctx(ctx(vh)).max(0.0));
            Some([x0, y0, x0 + w, y0 + h])
        }
        SvgSceneKind::Circle { cx, cy, r } => {
            let (cx, cy, r) = (cx.resolve_ctx(ctx(vw)), cy.resolve_ctx(ctx(vh)), r.resolve_ctx(ctx(diag)).max(0.0));
            Some([cx - r, cy - r, cx + r, cy + r])
        }
        SvgSceneKind::Ellipse { cx, cy, rx, ry } => {
            let (cx, cy) = (cx.resolve_ctx(ctx(vw)), cy.resolve_ctx(ctx(vh)));
            let (rx, ry) = (rx.resolve_ctx(ctx(vw)).max(0.0), ry.resolve_ctx(ctx(vh)).max(0.0));
            Some([cx - rx, cy - ry, cx + rx, cy + ry])
        }
        SvgSceneKind::Line { x1, y1, x2, y2 } => {
            let (ax, ay) = (x1.resolve_ctx(ctx(vw)), y1.resolve_ctx(ctx(vh)));
            let (bx, by) = (x2.resolve_ctx(ctx(vw)), y2.resolve_ctx(ctx(vh)));
            Some([ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)])
        }
        SvgSceneKind::Polyline { points } | SvgSceneKind::Polygon { points } => points_bbox_4(points),
        SvgSceneKind::Path { path } => path_bbox_4(path),
        SvgSceneKind::NestedSvg { x, y, width, height, .. } => {
            let (x0, y0) = (x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)));
            let w = width.map_or(vw, |l| l.resolve_ctx(ctx(vw))).max(0.0);
            let h = height.map_or(vh, |l| l.resolve_ctx(ctx(vh))).max(0.0);
            Some([x0, y0, x0 + w, y0 + h])
        }
        SvgSceneKind::Image { x, y, width, height, .. } | SvgSceneKind::ForeignObject { x, y, width, height, .. } => {
            let (x0, y0) = (x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)));
            let (w, h) = (width.resolve_ctx(ctx(vw)).max(0.0), height.resolve_ctx(ctx(vh)).max(0.0));
            Some([x0, y0, x0 + w, y0 + h])
        }
        SvgSceneKind::Text { x, y, text, .. } => {
            let (x0, y0) = (x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)));
            let fs = node.style.font_size.max(1.0);
            let w = text.chars().count() as f32 * fs * 0.6;
            Some([x0, y0 - fs, x0 + w, y0])
        }
        SvgSceneKind::Group(children) => {
            let mut acc: Option<[f32; 4]> = None;
            for c in children {
                if let Some(r) = node_local_bbox(doc, c, basis, budget, cache) {
                    let xf = compose_node_transform(doc, c, basis, budget, cache);
                    let tr = transform_bbox_4(r, &xf);
                    acc = Some(acc.map_or(tr, |a| union_bbox_4(a, tr)));
                }
            }
            acc
        }
        SvgSceneKind::Use { href, x, y, .. } => {
            let (ox, oy) = (x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)));
            let shift = Transform2d::translate(ox, oy);
            let mut acc: Option<[f32; 4]> = None;
            if budget.push_ref(href) {
                if let Some(inst) = instantiate_use_inner(doc, href, &node.style, basis, budget) {
                    // Subtree is freshly allocated (ephemeral addresses), so use a local cache.
                    let mut sub_cache = BboxCache::default();
                    for c in &inst {
                        if let Some(r) = node_local_bbox(doc, c, basis, budget, &mut sub_cache) {
                            let xf = compose_node_transform(doc, c, basis, budget, &mut sub_cache).then(&shift);
                            let tr = transform_bbox_4(r, &xf);
                            acc = Some(acc.map_or(tr, |a| union_bbox_4(a, tr)));
                        }
                    }
                }
                budget.pop_ref();
            }
            acc
        }
    };
    cache.nodes.entry(key).or_default().local = Some(res);
    res
}

/// Returns memoized stroke bounding box `[min_x, min_y, max_x, max_y]`.
pub fn node_stroke_bbox(
    doc: &SvgDocument,
    node: &SvgSceneNode,
    basis: (f32, f32),
    budget: &mut SvgBudget,
    cache: &mut BboxCache,
) -> Option<[f32; 4]> {
    let key = (node as *const SvgSceneNode) as usize;
    if let Some(cached) = cache.nodes.get(&key).and_then(|b| b.stroke) {
        return cached;
    }
    let res = if let SvgSceneKind::Group(children) = &node.kind {
        let mut acc: Option<[f32; 4]> = None;
        for c in children {
            if let Some(r) = node_stroke_bbox(doc, c, basis, budget, cache) {
                let xf = compose_node_transform(doc, c, basis, budget, cache);
                let tr = transform_bbox_4(r, &xf);
                acc = Some(acc.map_or(tr, |a| union_bbox_4(a, tr)));
            }
        }
        acc
    } else {
        node_local_bbox(doc, node, basis, budget, cache).map(|b| {
            if matches!(node.style.stroke, None | Some(SvgPaint::None)) || node.style.non_scaling_stroke {
                return b;
            }
            let diag = basis.0.hypot(basis.1) * std::f32::consts::FRAC_1_SQRT_2;
            let hw = node.style.stroke_width_len.resolve(diag).max(0.0) * 0.5;
            [b[0] - hw, b[1] - hw, b[2] + hw, b[3] + hw]
        })
    };
    cache.nodes.entry(key).or_default().stroke = Some(res);
    res
}

/// Computes overall document geometry bounds `(min_x, min_y, max_x, max_y)`, resolving `<use>`
/// with `SvgBudget` and transforming all 4 corners of bounding boxes accurately under rotation.
pub fn document_bounds(doc: &SvgDocument, base_xf: &Transform2d) -> Option<(f32, f32, f32, f32)> {
    let mut budget = SvgBudget::default();
    let mut acc: Option<[f32; 4]> = None;
    if !doc.nodes.is_empty() {
        let basis = doc.viewbox.map_or_else(|| doc.logical_size(), |v| (v.width, v.height));
        let mut cache = BboxCache::default();
        walk_expanded_scene(doc, &doc.nodes, base_xf, basis, &mut budget, &mut |node, xf| {
            // the walk frees each `<use>`'s instance, and the next one may take its address
            cache.clear();
            let mut local_budget = SvgBudget { max_nodes: 256, ..SvgBudget::default() };
            if let Some(b) = node_local_bbox(doc, node, basis, &mut local_budget, &mut cache) {
                let tr = transform_bbox_4(b, xf);
                if tr.iter().all(|v| v.is_finite()) {
                    acc = Some(acc.map_or(tr, |a| union_bbox_4(a, tr)));
                }
            }
        });
    } else if !doc.root.is_empty() {
        bounds_legacy_nodes(doc, &doc.root, base_xf, &mut budget, &mut acc);
    }
    acc.map(|b| (b[0], b[1], b[2], b[3]))
}

fn bounds_legacy_nodes(
    doc: &SvgDocument,
    nodes: &[SvgNode],
    parent_xf: &Transform2d,
    budget: &mut SvgBudget,
    acc: &mut Option<[f32; 4]>,
) {
    for node in nodes {
        if !budget.enter_node() {
            return;
        }
        match node {
            SvgNode::Group(g) => {
                let xf = g.transform.then(parent_xf);
                bounds_legacy_nodes(doc, &g.children, &xf, budget, acc);
            }
            SvgNode::Path(p) => {
                let xf = p.transform.then(parent_xf);
                if let Some(b) = path_bbox_4(&p.path) {
                    let tr = transform_bbox_4(b, &xf);
                    *acc = Some(acc.map_or(tr, |a| union_bbox_4(a, tr)));
                }
            }
            SvgNode::Rect(r) => {
                let xf = r.transform.then(parent_xf);
                let tr = transform_bbox_4([r.x, r.y, r.x + r.width, r.y + r.height], &xf);
                *acc = Some(acc.map_or(tr, |a| union_bbox_4(a, tr)));
            }
            SvgNode::Circle(c) => {
                let xf = c.transform.then(parent_xf);
                let tr = transform_bbox_4([c.cx - c.r, c.cy - c.r, c.cx + c.r, c.cy + c.r], &xf);
                *acc = Some(acc.map_or(tr, |a| union_bbox_4(a, tr)));
            }
            SvgNode::Ellipse(e) => {
                let xf = e.transform.then(parent_xf);
                let tr = transform_bbox_4([e.cx - e.rx, e.cy - e.ry, e.cx + e.rx, e.cy + e.ry], &xf);
                *acc = Some(acc.map_or(tr, |a| union_bbox_4(a, tr)));
            }
            SvgNode::Line(l) => {
                let xf = l.transform.then(parent_xf);
                let (x1, y1) = xf.apply(l.x1, l.y1);
                let (x2, y2) = xf.apply(l.x2, l.y2);
                let tr = [x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2)];
                *acc = Some(acc.map_or(tr, |a| union_bbox_4(a, tr)));
            }
            SvgNode::Polyline(p) => {
                let xf = p.transform.then(parent_xf);
                if let Some(b) = points_bbox_xf(&p.points, &xf) {
                    *acc = Some(acc.map_or(b, |a| union_bbox_4(a, b)));
                }
            }
            SvgNode::Polygon(p) => {
                let xf = p.transform.then(parent_xf);
                if let Some(b) = points_bbox_xf(&p.points, &xf) {
                    *acc = Some(acc.map_or(b, |a| union_bbox_4(a, b)));
                }
            }
            SvgNode::Use(u) => {
                if !budget.push_ref(&u.href) {
                    continue;
                }
                let mut xf = Transform2d::translate(u.x, u.y).then(&u.transform).then(parent_xf);
                if let Some(sym) = doc.defs.symbols.get(&u.href) {
                    if let Some(ref vb) = sym.viewbox {
                        let w = u.width.unwrap_or(vb.width);
                        let h = u.height.unwrap_or(vb.height);
                        xf = viewbox_matrix(vb, w, h, sym.preserve_aspect_ratio).then(&xf);
                    }
                    bounds_legacy_nodes(doc, &sym.children, &xf, budget, acc);
                }
                budget.pop_ref();
            }
        }
    }
}

/// Intrinsic sizing metadata extracted from an `SvgDocument` per CSS Images 3 & SVG 2.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SvgIntrinsicSize {
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub aspect_ratio: Option<f32>,
    pub viewbox: Option<ViewBox>,
}

pub fn svg_intrinsic_size(doc: &SvgDocument) -> SvgIntrinsicSize {
    let abs_w = doc.width_len.and_then(|l| l.as_abs_px()).filter(|&v| v >= 0.0).or(doc.width);
    let abs_h = doc.height_len.and_then(|l| l.as_abs_px()).filter(|&v| v >= 0.0).or(doc.height);
    let vb = doc.viewbox.filter(|v| v.width > 0.0 && v.height > 0.0);
    let ratio = match (abs_w, abs_h, vb) {
        (Some(w), Some(h), _) if w > 0.0 && h > 0.0 => Some(w / h),
        (_, _, Some(v)) => Some(v.width / v.height),
        _ => None,
    };
    SvgIntrinsicSize { width: abs_w, height: abs_h, aspect_ratio: ratio, viewbox: vb }
}

/// Applies an SVG 2 §15.3.2 URI fragment (`#viewId` matching `<view id="viewId">` or
/// `#svgView(viewBox(...);preserveAspectRatio(...);transform(...))`) directly to `doc`.
pub fn apply_svg_view_fragment(doc: &mut SvgDocument, fragment: &str) -> bool {
    let frag = fragment.trim().strip_prefix('#').unwrap_or(fragment.trim());
    if frag.is_empty() {
        return false;
    }
    if let Some(spec) = parse_svg_view_fragment(frag) {
        if let Some(vb) = spec.viewbox {
            doc.viewbox = Some(vb);
        }
        if let Some(par) = spec.preserve_aspect_ratio {
            doc.preserve_aspect_ratio = par;
        }
        if let Some(ref tf) = spec.transform {
            doc.root_transform = parse_transform(tf);
        }
        return true;
    }
    if let Some(view) = doc.views.get(frag).cloned() {
        if let Some(vb) = view.viewbox {
            doc.viewbox = Some(vb);
        }
        if let Some(par) = view.preserve_aspect_ratio {
            doc.preserve_aspect_ratio = par;
        }
        return true;
    }
    false
}

/// Tests whether `point` (in user coordinates) lies inside `<clipPath id="clip_id">`
/// relative to `target_bbox = [x, y, width, height]`. Supports `<rect>` (including distinct
/// `rx`/`ry`), `<circle>`, `<ellipse>`, `<polygon>`, `<polyline>`, `<path>`, `<use>`,
/// nested `clip-path`, `objectBoundingBox`, and full 2D transforms (`skewX`/`skewY` included).
pub fn hit_test_clip_path(
    doc: &SvgDocument,
    clip_id: &str,
    point: [f32; 2],
    target_bbox: [f32; 4],
    budget: &mut SvgBudget,
) -> bool {
    let Some(cp) = doc.defs.clip_paths.get(clip_id) else {
        return true;
    };
    if !budget.push_ref(clip_id) {
        return false;
    }
    // Nested clip-path on the <clipPath> element itself acts as intersection.
    if let Some(ref nested_id) = cp.clip_path {
        if !hit_test_clip_path(doc, nested_id, point, target_bbox, budget) {
            budget.pop_ref();
            return false;
        }
    }
    let (mut lx, mut ly) = (point[0], point[1]);
    let basis = if cp.units == SvgUnits::ObjectBoundingBox {
        if target_bbox[2] <= 0.0 || target_bbox[3] <= 0.0 {
            budget.pop_ref();
            return false;
        }
        lx = (point[0] - target_bbox[0]) / target_bbox[2];
        ly = (point[1] - target_bbox[1]) / target_bbox[3];
        (1.0, 1.0)
    } else {
        doc.viewbox.map_or_else(|| doc.logical_size(), |v| (v.width, v.height))
    };

    if !cp.transform.is_identity() {
        let Some(inv) = cp.transform.invert() else {
            budget.pop_ref();
            return false;
        };
        (lx, ly) = inv.apply(lx, ly);
    }

    let hit = hit_test_clip_children(doc, &cp.children, [lx, ly], basis, budget);
    budget.pop_ref();
    hit
}

fn hit_test_clip_children(
    doc: &SvgDocument,
    children: &[SvgSceneNode],
    pt: [f32; 2],
    basis: (f32, f32),
    budget: &mut SvgBudget,
) -> bool {
    let (vw, vh) = basis;
    let diag = vw.hypot(vh) * std::f32::consts::FRAC_1_SQRT_2;
    for child in children {
        if !budget.enter_node() {
            return false;
        }
        let (cx, cy) = if child.transform.is_identity() {
            (pt[0], pt[1])
        } else {
            let Some(inv) = child.transform.invert() else { continue };
            inv.apply(pt[0], pt[1])
        };
        let even_odd = matches!(child.style.clip_rule, FillRule::EvenOdd);
        let hit = match &child.kind {
            SvgSceneKind::Rect { x, y, width, height, rx, ry } => {
                let (x0, y0) = (x.resolve(vw), y.resolve(vh));
                let (w, h) = (width.resolve(vw), height.resolve(vh));
                if w <= 0.0 || h <= 0.0 || cx < x0 || cx > x0 + w || cy < y0 || cy > y0 + h {
                    false
                } else {
                    let (rx_v, ry_v) = match (rx, ry) {
                        (Some(a), Some(b)) => (a.resolve(vw).max(0.0).min(w * 0.5), b.resolve(vh).max(0.0).min(h * 0.5)),
                        (Some(a), None) => { let v = a.resolve(vw).max(0.0); (v.min(w * 0.5), v.min(h * 0.5)) }
                        (None, Some(b)) => { let v = b.resolve(vh).max(0.0); (v.min(w * 0.5), v.min(h * 0.5)) }
                        (None, None) => (0.0, 0.0),
                    };
                    if rx_v > 0.0 && ry_v > 0.0 {
                        let p = rect_to_path(x0, y0, w, h, rx_v, ry_v);
                        let subs = flatten_path(&p, 0.25, 16_384);
                        point_in_subpaths(cx, cy, &subs, even_odd)
                    } else {
                        true
                    }
                }
            }
            SvgSceneKind::Circle { cx: ox, cy: oy, r } => {
                let (ox, oy, cr) = (ox.resolve(vw), oy.resolve(vh), r.resolve(diag));
                cr > 0.0 && (cx - ox).powi(2) + (cy - oy).powi(2) <= cr * cr
            }
            SvgSceneKind::Ellipse { cx: ox, cy: oy, rx, ry } => {
                let (ox, oy, rx, ry) = (ox.resolve(vw), oy.resolve(vh), rx.resolve(vw), ry.resolve(vh));
                rx > 0.0 && ry > 0.0 && ((cx - ox) / rx).powi(2) + ((cy - oy) / ry).powi(2) <= 1.0
            }
            SvgSceneKind::Polygon { points } | SvgSceneKind::Polyline { points } => {
                let poly = crate::geometry::Polyline {
                    pts: points.iter().map(|&(x, y)| [x, y]).collect(),
                    closed: true,
                };
                point_in_subpaths(cx, cy, &[poly], even_odd)
            }
            SvgSceneKind::Path { path } => {
                let subs = flatten_path(path, 0.25, 32_768);
                point_in_subpaths(cx, cy, &subs, even_odd)
            }
            SvgSceneKind::Group(kids) => hit_test_clip_children(doc, kids, [cx, cy], basis, budget),
            SvgSceneKind::Use { href, x, y, .. } => {
                let ux = cx - x.resolve(vw);
                let uy = cy - y.resolve(vh);
                if budget.push_ref(href) {
                    let h = if let Some(inst) = instantiate_use_inner(doc, href, &child.style, basis, budget) {
                        hit_test_clip_children(doc, &inst, [ux, uy], basis, budget)
                    } else {
                        false
                    };
                    budget.pop_ref();
                    h
                } else {
                    false
                }
            }
            _ => false,
        };
        if hit {
            return true;
        }
    }
    false
}

fn transform_bbox_4(b: [f32; 4], xf: &Transform2d) -> [f32; 4] {
    let corners = [
        xf.apply(b[0], b[1]),
        xf.apply(b[2], b[1]),
        xf.apply(b[0], b[3]),
        xf.apply(b[2], b[3]),
    ];
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for (x, y) in corners {
        if x.is_finite() && y.is_finite() {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if min_x <= max_x { [min_x, min_y, max_x, max_y] } else { [0.0; 4] }
}

fn union_bbox_4(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn points_bbox_4(pts: &[(f32, f32)]) -> Option<[f32; 4]> {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(x, y) in pts {
        if x.is_finite() && y.is_finite() {
            min_x = min_x.min(x); min_y = min_y.min(y);
            max_x = max_x.max(x); max_y = max_y.max(y);
        }
    }
    (min_x <= max_x).then_some([min_x, min_y, max_x, max_y])
}

fn points_bbox_xf(pts: &[(f32, f32)], xf: &Transform2d) -> Option<[f32; 4]> {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(x, y) in pts {
        let (tx, ty) = xf.apply(x, y);
        if tx.is_finite() && ty.is_finite() {
            min_x = min_x.min(tx); min_y = min_y.min(ty);
            max_x = max_x.max(tx); max_y = max_y.max(ty);
        }
    }
    (min_x <= max_x).then_some([min_x, min_y, max_x, max_y])
}

fn path_bbox_4(path: &crate::path::VectorPath) -> Option<[f32; 4]> {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    let mut add = |x: f32, y: f32| {
        if x.is_finite() && y.is_finite() {
            min_x = min_x.min(x); min_y = min_y.min(y);
            max_x = max_x.max(x); max_y = max_y.max(y);
        }
    };
    for cmd in &path.cmds {
        match *cmd {
            PathCmd::MoveTo(x, y) | PathCmd::LineTo(x, y) => add(x, y),
            PathCmd::BezierTo(a, b, c, d, e, f) => { add(a, b); add(c, d); add(e, f); }
            PathCmd::Close | PathCmd::Winding(_) => {}
        }
    }
    (min_x <= max_x).then_some([min_x, min_y, max_x, max_y])
}
