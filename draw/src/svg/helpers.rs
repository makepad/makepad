//! Shared SVG 2 scene traversal, bounds, transform, and shape-to-path helpers used by both
//! the GPU vector renderer (`draw/src/svg/render.rs`) and the Slug glyph renderer
//! (`draw/src/shader/draw_svg_glyph.rs`).

use crate::makepad_platform::{dvec2, DVec2};
use crate::turtle::{Size, Walk};
use makepad_svg::animate::{
    eval_color_animation, eval_float_animation, eval_path_animation, eval_prepared_path_animation,
    eval_transform_animation,
};
use makepad_svg::document::*;
use makepad_svg::geometry::{ellipse_to_path, rect_to_path, Polyline};
use makepad_svg::path::{PathCmd, VectorPath};
use makepad_svg::resolve::{compose_node_transform, instantiate_use, BboxCache, SvgBudget};
use makepad_svg::values::{viewbox_matrix, LenContext, SvgLen};
use std::borrow::Cow;

/// One resolved leaf shape visited during SVG 2 scene traversal.
pub struct ResolvedLeaf<'a> {
    pub path: Cow<'a, VectorPath>,
    pub local_bbox: [f32; 4],
    pub style: SvgStyle,
    /// Accumulated ancestor group/<use> opacity (multiplied with `style.opacity`).
    pub parent_opacity: f32,
    /// Effective `currentColor` inherited from `<use>` hosts or element style.
    pub current_color: (f32, f32, f32, f32),
    /// Transform mapping leaf local coordinates into content/target coordinates.
    pub transform: Transform2d,
    /// Active viewport `(width, height)` for `%` lengths and `userSpaceOnUse` gradients.
    pub basis: (f32, f32),
}

/// Returns the viewport `(width, height)` used to resolve `%` lengths at the document root.
pub fn doc_viewport_basis(doc: &SvgDocument) -> (f32, f32) {
    doc.viewbox
        .as_ref()
        .filter(|v| v.width > 0.0 && v.height > 0.0)
        .map_or_else(|| doc.logical_size(), |v| (v.width, v.height))
}

/// Computes the root content-space transform honoring `viewBox`, `preserveAspectRatio`,
/// `#svgView(transform(...))`, and target offset.
pub fn doc_base_transform(
    doc: &SvgDocument,
    offset_x: f32,
    offset_y: f32,
    target_w: f32,
    target_h: f32,
) -> Transform2d {
    let offset = Transform2d::translate(offset_x, offset_y);
    let vb_xf = if let Some(ref vb) = doc.viewbox {
        viewbox_matrix(vb, target_w, target_h, doc.preserve_aspect_ratio)
    } else {
        Transform2d::identity()
    };
    doc.root_transform.then(&vb_xf).then(&offset)
}

/// Computes `(content_bounds, content_size)` at 1:1 logical size, honoring `preserveAspectRatio`,
/// `root_transform`, and budget-guarded `<use>` expansion. Shared by `DrawSvg` and `DrawSvgGlyph`.
pub fn compute_doc_bounds(doc: &SvgDocument) -> ((f32, f32, f32, f32), DVec2) {
    let (lw, lh) = doc.logical_size();
    let base_xf = doc_base_transform(doc, 0.0, 0.0, lw, lh);
    if let Some((min_x, min_y, max_x, max_y)) = doc.compute_bounds_with_transform(&base_xf) {
        let w = (max_x - min_x).max(0.0);
        let h = (max_y - min_y).max(0.0);
        ((min_x, min_y, max_x, max_y), dvec2(w as f64, h as f64))
    } else {
        ((0.0, 0.0, lw, lh), dvec2(lw as f64, lh as f64))
    }
}

/// Shared `Walk` resolution for `DrawSvg` and `DrawSvgGlyph`.
pub fn resolve_svg_walk(
    walk: Walk,
    content_size: DVec2,
    scale: f64,
    preserve_aspect: bool,
) -> Walk {
    let sw = content_size.x * scale;
    let sh = content_size.y * scale;
    if sw <= 0.0 || sh <= 0.0 {
        return walk;
    }
    if preserve_aspect {
        let aspect = sw / sh;
        match (walk.width, walk.height) {
            (Size::Fit { .. }, Size::Fit { .. }) => Walk {
                width: Size::Fixed(sw),
                height: Size::Fixed(sh),
                ..walk
            },
            (Size::Fixed(w), Size::Fit { .. }) => Walk {
                width: Size::Fixed(w),
                height: Size::Fixed(w / aspect),
                ..walk
            },
            (Size::Fit { .. }, Size::Fixed(h)) => Walk {
                width: Size::Fixed(h * aspect),
                height: Size::Fixed(h),
                ..walk
            },
            _ => walk,
        }
    } else {
        Walk {
            width: match walk.width {
                Size::Fit { .. } => Size::Fixed(sw),
                other => other,
            },
            height: match walk.height {
                Size::Fit { .. } => Size::Fixed(sh),
                other => other,
            },
            ..walk
        }
    }
}

/// Returns `true` when `xf` has non-uniform axis scaling or shear (so strokes must be
/// expanded in local space rather than stroked with an isotropic scalar width).
pub fn is_transform_anisotropic(xf: &Transform2d) -> bool {
    let lu2 = xf.a * xf.a + xf.b * xf.b;
    let lv2 = xf.c * xf.c + xf.d * xf.d;
    let max_l2 = lu2.max(lv2);
    if !(max_l2.is_finite() && max_l2 > 1e-12) {
        return false;
    }
    let diff = (lu2 - lv2).abs();
    let dot = (xf.a * xf.c + xf.b * xf.d).abs();
    diff > 1e-3 * max_l2 || dot > 1e-3 * (lu2 * lv2).sqrt().max(1e-6)
}

/// Resolves SVG 2 `<rect>` `(rx, ry)` radii (preserving distinct radii and single-axis fallback).
pub fn resolve_rect_radii(
    rx: Option<SvgLen>,
    ry: Option<SvgLen>,
    w: f32,
    h: f32,
    ctx_w: LenContext,
    ctx_h: LenContext,
) -> (f32, f32) {
    let (rx_v, ry_v) = match (rx, ry) {
        (Some(a), Some(b)) => (a.resolve_ctx(ctx_w).max(0.0), b.resolve_ctx(ctx_h).max(0.0)),
        (Some(a), None) => {
            let v = a.resolve_ctx(ctx_w).max(0.0);
            (v, v)
        }
        (None, Some(b)) => {
            let v = b.resolve_ctx(ctx_h).max(0.0);
            (v, v)
        }
        (None, None) => (0.0, 0.0),
    };
    (rx_v.min(w * 0.5), ry_v.min(h * 0.5))
}

/// Copies `src` into `dst`, applying `xf` to every coordinate and preserving `src.fill_rule`.
pub fn transform_path_into(src: &VectorPath, xf: &Transform2d, dst: &mut VectorPath) {
    dst.clear();
    dst.fill_rule = src.fill_rule;
    for cmd in &src.cmds {
        match *cmd {
            PathCmd::MoveTo(x, y) => {
                let (tx, ty) = xf.apply(x, y);
                dst.move_to(tx, ty);
            }
            PathCmd::LineTo(x, y) => {
                let (tx, ty) = xf.apply(x, y);
                dst.line_to(tx, ty);
            }
            PathCmd::BezierTo(cx1, cy1, cx2, cy2, x, y) => {
                let (tcx1, tcy1) = xf.apply(cx1, cy1);
                let (tcx2, tcy2) = xf.apply(cx2, cy2);
                let (tx, ty) = xf.apply(x, y);
                dst.bezier_to(tcx1, tcy1, tcx2, tcy2, tx, ty);
            }
            PathCmd::Close => dst.close(),
            PathCmd::Winding(w) => dst.winding(w),
        }
    }
}

/// Appends flattened `Polyline`s into `dst`, optionally transforming every vertex by `xf`.
pub fn polylines_to_path(polys: &[Polyline], xf: Option<&Transform2d>, dst: &mut VectorPath) {
    for poly in polys {
        if poly.pts.is_empty() {
            continue;
        }
        let apply = |p: [f32; 2]| match xf {
            Some(m) => m.apply(p[0], p[1]),
            None => (p[0], p[1]),
        };
        let (x0, y0) = apply(poly.pts[0]);
        dst.move_to(x0, y0);
        for &p in &poly.pts[1..] {
            let (tx, ty) = apply(p);
            dst.line_to(tx, ty);
        }
        if poly.closed {
            dst.close();
        }
    }
}

/// Local bounding box `[min_x, min_y, max_x, max_y]` of a `VectorPath`.
pub fn path_local_bbox(path: &VectorPath) -> [f32; 4] {
    let (mut min_x, mut min_y) = (f32::MAX, f32::MAX);
    let (mut max_x, mut max_y) = (f32::MIN, f32::MIN);
    let mut add = |x: f32, y: f32| {
        if x.is_finite() && y.is_finite() {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    };
    for cmd in &path.cmds {
        match *cmd {
            PathCmd::MoveTo(x, y) | PathCmd::LineTo(x, y) => add(x, y),
            PathCmd::BezierTo(cx1, cy1, cx2, cy2, x, y) => {
                add(cx1, cy1);
                add(cx2, cy2);
                add(x, y);
            }
            PathCmd::Close | PathCmd::Winding(_) => {}
        }
    }
    if min_x <= max_x && min_y <= max_y {
        [min_x, min_y, max_x, max_y]
    } else {
        [0.0; 4]
    }
}

fn points_to_path_and_bbox(points: &[(f32, f32)], closed: bool) -> (VectorPath, [f32; 4]) {
    let mut path = VectorPath::new();
    let (mut min_x, mut min_y) = (f32::MAX, f32::MAX);
    let (mut max_x, mut max_y) = (f32::MIN, f32::MIN);
    if let Some(&(x0, y0)) = points.first() {
        path.move_to(x0, y0);
        if x0.is_finite() && y0.is_finite() {
            min_x = x0;
            min_y = y0;
            max_x = x0;
            max_y = y0;
        }
        for &(x, y) in &points[1..] {
            path.line_to(x, y);
            if x.is_finite() && y.is_finite() {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
        if closed {
            path.close();
        }
    }
    let bbox = if min_x <= max_x && min_y <= max_y {
        [min_x, min_y, max_x, max_y]
    } else {
        [0.0; 4]
    };
    (path, bbox)
}

/// Evaluates SMIL style animations (`fill`, `stroke`, `stroke-width`, `opacity`, etc.) at `time`.
pub fn apply_animated_style(style: &SvgStyle, animations: &[SvgAnimate], time: f32) -> SvgStyle {
    let mut s = style.clone();
    for anim in animations {
        match anim.attribute {
            AnimateAttribute::Fill => {
                if let Some(c) = eval_color_animation(anim, time) {
                    s.fill = Some(SvgPaint::Color(c.0, c.1, c.2, c.3));
                }
            }
            AnimateAttribute::Stroke => {
                if let Some(c) = eval_color_animation(anim, time) {
                    s.stroke = Some(SvgPaint::Color(c.0, c.1, c.2, c.3));
                }
            }
            AnimateAttribute::StrokeWidth => {
                if let Some(w) = eval_float_animation(anim, time) {
                    s.stroke_width = w.max(0.0);
                    s.stroke_width_len = SvgLen::Px(w.max(0.0));
                }
            }
            AnimateAttribute::Opacity => {
                if let Some(o) = eval_float_animation(anim, time) {
                    s.opacity = o.clamp(0.0, 1.0);
                }
            }
            AnimateAttribute::FillOpacity => {
                if let Some(o) = eval_float_animation(anim, time) {
                    s.fill_opacity = o.clamp(0.0, 1.0);
                }
            }
            AnimateAttribute::StrokeOpacity => {
                if let Some(o) = eval_float_animation(anim, time) {
                    s.stroke_opacity = o.clamp(0.0, 1.0);
                }
            }
            _ => {}
        }
    }
    s
}

/// Walks the SVG 2 scene tree (`doc.nodes`) — falling back to `doc.root` for hand-constructed
/// legacy documents — enforcing `SvgBudget` cycle/Billion-Laughs limits and invoking `visitor`
/// for every visible leaf shape with its resolved path, bbox, style, transform, and viewport basis.
pub fn walk_svg_scene(
    doc: &SvgDocument,
    base_xf: &Transform2d,
    time: f32,
    budget: &mut SvgBudget,
    visitor: &mut impl FnMut(ResolvedLeaf<'_>),
) {
    let basis = doc_viewport_basis(doc);
    if !doc.nodes.is_empty() {
        let mut bbox_cache = BboxCache::default();
        let legacy_slice = (!doc.root.is_empty()).then_some(doc.root.as_slice());
        walk_scene_nodes(
            doc,
            &doc.nodes,
            legacy_slice,
            base_xf,
            basis,
            1.0,
            None,
            time,
            budget,
            &mut bbox_cache,
            visitor,
        );
    } else if !doc.root.is_empty() {
        walk_legacy_nodes(doc, &doc.root, base_xf, basis, 1.0, None, time, budget, visitor);
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_scene_nodes(
    doc: &SvgDocument,
    nodes: &[SvgSceneNode],
    legacy_siblings: Option<&[SvgNode]>,
    parent_xf: &Transform2d,
    basis: (f32, f32),
    parent_opacity: f32,
    use_color: Option<(f32, f32, f32, f32)>,
    time: f32,
    budget: &mut SvgBudget,
    cache: &mut BboxCache,
    visitor: &mut impl FnMut(ResolvedLeaf<'_>),
) {
    let paired_legacy = legacy_siblings.filter(|leg| leg.len() == nodes.len());
    for (idx, node) in nodes.iter().enumerate() {
        if !budget.enter_node() {
            return;
        }
        if node.style.display_none {
            continue;
        }
        let legacy_match = paired_legacy.map(|leg| &leg[idx]);
        let mut local_xf = compose_node_transform(doc, node, basis, budget, cache);
        for at in &node.animate_transforms {
            if let Some(anim_xf) = eval_transform_animation(at, time) {
                local_xf = anim_xf.then(&local_xf);
            }
        }
        let xf = local_xf.then(parent_xf);

        match &node.kind {
            SvgSceneKind::Group(children) => {
                let style = if node.animations.is_empty() {
                    Cow::Borrowed(&node.style)
                } else {
                    Cow::Owned(apply_animated_style(&node.style, &node.animations, time))
                };
                let eff_opacity = (parent_opacity * style.opacity).clamp(0.0, 1.0);
                let legacy_kids = match legacy_match {
                    Some(SvgNode::Group(g)) => Some(g.children.as_slice()),
                    _ => None,
                };
                walk_scene_nodes(
                    doc,
                    children,
                    legacy_kids,
                    &xf,
                    basis,
                    eff_opacity,
                    use_color,
                    time,
                    budget,
                    cache,
                    visitor,
                );
            }
            SvgSceneKind::NestedSvg {
                x,
                y,
                width,
                height,
                viewbox,
                preserve_aspect_ratio,
                children,
                ..
            } => {
                let style = if node.animations.is_empty() {
                    Cow::Borrowed(&node.style)
                } else {
                    Cow::Owned(apply_animated_style(&node.style, &node.animations, time))
                };
                let ctx_w = LenContext { basis: basis.0, font_size: style.font_size, root_font_size: 16.0 };
                let ctx_h = LenContext { basis: basis.1, font_size: style.font_size, root_font_size: 16.0 };
                let rw = width.map_or(basis.0, |l| l.resolve_ctx(ctx_w));
                let rh = height.map_or(basis.1, |l| l.resolve_ctx(ctx_h));
                if rw <= 0.0 || rh <= 0.0 {
                    continue;
                }
                let mut inner_xf = Transform2d::translate(x.resolve_ctx(ctx_w), y.resolve_ctx(ctx_h)).then(&xf);
                let child_basis = if let Some(ref vb) = viewbox {
                    if vb.width <= 0.0 || vb.height <= 0.0 {
                        continue;
                    }
                    inner_xf = viewbox_matrix(vb, rw, rh, *preserve_aspect_ratio).then(&inner_xf);
                    (vb.width, vb.height)
                } else {
                    (rw, rh)
                };
                let eff_opacity = (parent_opacity * style.opacity).clamp(0.0, 1.0);
                let legacy_kids = match legacy_match {
                    Some(SvgNode::Group(g)) => Some(g.children.as_slice()),
                    _ => None,
                };
                walk_scene_nodes(
                    doc,
                    children,
                    legacy_kids,
                    &inner_xf,
                    child_basis,
                    eff_opacity,
                    use_color,
                    time,
                    budget,
                    cache,
                    visitor,
                );
            }
            SvgSceneKind::Use { href, x, y, width, height } => {
                if href.is_empty()
                    || budget.active_ids.len() >= budget.max_depth
                    || budget.is_exhausted()
                    || budget.active_ids.iter().any(|s| s == href)
                {
                    continue;
                }
                let host_style = if node.animations.is_empty() {
                    node.style.clone()
                } else {
                    apply_animated_style(&node.style, &node.animations, time)
                };
                let ctx_w = LenContext { basis: basis.0, font_size: host_style.font_size, root_font_size: 16.0 };
                let ctx_h = LenContext { basis: basis.1, font_size: host_style.font_size, root_font_size: 16.0 };
                let mut use_xf = Transform2d::translate(x.resolve_ctx(ctx_w), y.resolve_ctx(ctx_h)).then(&xf);
                let mut child_basis = basis;
                if let Some(sym) = doc.defs.symbols.get(href) {
                    if let Some(ref vb) = sym.viewbox {
                        let w = width.map_or(vb.width, |l| l.resolve_ctx(ctx_w));
                        let h = height.map_or(vb.height, |l| l.resolve_ctx(ctx_h));
                        use_xf = viewbox_matrix(vb, w, h, sym.preserve_aspect_ratio).then(&use_xf);
                        if vb.width > 0.0 && vb.height > 0.0 {
                            child_basis = (vb.width, vb.height);
                        }
                    }
                }
                let Some(instantiated) = instantiate_use(doc, href, &host_style, child_basis, budget) else {
                    continue;
                };
                if !budget.push_ref(href) {
                    continue;
                }
                let eff_opacity = (parent_opacity * host_style.opacity).clamp(0.0, 1.0);
                let next_use_color = if host_style.color != (0.0, 0.0, 0.0, 1.0) || use_color.is_some() {
                    Some(host_style.color)
                } else {
                    use_color
                };
                // Instantiated nodes are ephemeral allocations, so use a fresh BboxCache for their subtree.
                let mut sub_cache = BboxCache::default();
                walk_scene_nodes(
                    doc,
                    &instantiated,
                    None,
                    &use_xf,
                    child_basis,
                    eff_opacity,
                    next_use_color,
                    time,
                    budget,
                    &mut sub_cache,
                    visitor,
                );
                budget.pop_ref();
            }
            _ => {
                if !node.style.visible {
                    continue;
                }
                let mut style = if node.animations.is_empty() {
                    node.style.clone()
                } else {
                    apply_animated_style(&node.style, &node.animations, time)
                };
                // Preserve direct leaf fill edits made on `doc.root` by legacy widgets (e.g. `SvgSelect`).
                if let Some(leg_fill) = legacy_leaf_fill(legacy_match) {
                    if *leg_fill != node.style.fill {
                        style.fill = leg_fill.clone();
                    }
                }
                if let Some((path, local_bbox)) = build_scene_leaf_path(node, basis, time) {
                    let current_color = use_color.unwrap_or(style.color);
                    visitor(ResolvedLeaf {
                        path,
                        local_bbox,
                        style,
                        parent_opacity,
                        current_color,
                        transform: xf,
                        basis,
                    });
                }
            }
        }
    }
}

fn legacy_leaf_fill(node: Option<&SvgNode>) -> Option<&Option<SvgPaint>> {
    match node? {
        SvgNode::Path(n) => Some(&n.style.fill),
        SvgNode::Rect(n) => Some(&n.style.fill),
        SvgNode::Circle(n) => Some(&n.style.fill),
        SvgNode::Ellipse(n) => Some(&n.style.fill),
        SvgNode::Line(n) => Some(&n.style.fill),
        SvgNode::Polyline(n) => Some(&n.style.fill),
        SvgNode::Polygon(n) => Some(&n.style.fill),
        _ => None,
    }
}

fn build_scene_leaf_path<'a>(
    node: &'a SvgSceneNode,
    basis: (f32, f32),
    time: f32,
) -> Option<(Cow<'a, VectorPath>, [f32; 4])> {
    let (vw, vh) = basis;
    let diag = vw.hypot(vh) * std::f32::consts::FRAC_1_SQRT_2;
    let ctx = |b: f32| LenContext { basis: b, font_size: node.style.font_size, root_font_size: 16.0 };

    match &node.kind {
        SvgSceneKind::Path { path } => {
            // Use pre-parsed SMIL path-morph keyframes (zero per-frame `d` string parsing).
            if let Some((d_idx, anim)) = node
                .animations
                .iter()
                .filter(|a| matches!(a.attribute, AnimateAttribute::D))
                .enumerate()
                .next()
            {
                let morphed = if let Some(prep) = node.prepared_path_anims.get(d_idx) {
                    eval_prepared_path_animation(prep, anim, time)
                } else {
                    eval_path_animation(anim, time)
                };
                if let Some(p) = morphed {
                    let bbox = path_local_bbox(&p);
                    return Some((Cow::Owned(p), bbox));
                }
            }
            let bbox = path_local_bbox(path);
            Some((Cow::Borrowed(path), bbox))
        }
        SvgSceneKind::Rect { x, y, width, height, rx, ry } => {
            let mut x_v = x.resolve_ctx(ctx(vw));
            let mut y_v = y.resolve_ctx(ctx(vh));
            let mut w_v = width.resolve_ctx(ctx(vw)).max(0.0);
            let mut h_v = height.resolve_ctx(ctx(vh)).max(0.0);
            let (mut rx_v, mut ry_v) = resolve_rect_radii(*rx, *ry, w_v, h_v, ctx(vw), ctx(vh));
            for anim in &node.animations {
                match anim.attribute {
                    AnimateAttribute::X => if let Some(v) = eval_float_animation(anim, time) { x_v = v; },
                    AnimateAttribute::Y => if let Some(v) = eval_float_animation(anim, time) { y_v = v; },
                    AnimateAttribute::Width => if let Some(v) = eval_float_animation(anim, time) { w_v = v.max(0.0); },
                    AnimateAttribute::Height => if let Some(v) = eval_float_animation(anim, time) { h_v = v.max(0.0); },
                    AnimateAttribute::Rx => if let Some(v) = eval_float_animation(anim, time) { rx_v = v.max(0.0); },
                    AnimateAttribute::Ry => if let Some(v) = eval_float_animation(anim, time) { ry_v = v.max(0.0); },
                    _ => {}
                }
            }
            if w_v <= 0.0 || h_v <= 0.0 {
                return None;
            }
            let p = rect_to_path(x_v, y_v, w_v, h_v, rx_v, ry_v);
            Some((Cow::Owned(p), [x_v, y_v, x_v + w_v, y_v + h_v]))
        }
        SvgSceneKind::Circle { cx, cy, r } => {
            let mut cx_v = cx.resolve_ctx(ctx(vw));
            let mut cy_v = cy.resolve_ctx(ctx(vh));
            let mut r_v = r.resolve_ctx(ctx(diag)).max(0.0);
            for anim in &node.animations {
                match anim.attribute {
                    AnimateAttribute::Cx => if let Some(v) = eval_float_animation(anim, time) { cx_v = v; },
                    AnimateAttribute::Cy => if let Some(v) = eval_float_animation(anim, time) { cy_v = v; },
                    AnimateAttribute::R => if let Some(v) = eval_float_animation(anim, time) { r_v = v.max(0.0); },
                    _ => {}
                }
            }
            if r_v <= 0.0 {
                return None;
            }
            let p = ellipse_to_path(cx_v, cy_v, r_v, r_v);
            Some((Cow::Owned(p), [cx_v - r_v, cy_v - r_v, cx_v + r_v, cy_v + r_v]))
        }
        SvgSceneKind::Ellipse { cx, cy, rx, ry } => {
            let mut cx_v = cx.resolve_ctx(ctx(vw));
            let mut cy_v = cy.resolve_ctx(ctx(vh));
            let mut rx_v = rx.resolve_ctx(ctx(vw)).max(0.0);
            let mut ry_v = ry.resolve_ctx(ctx(vh)).max(0.0);
            for anim in &node.animations {
                match anim.attribute {
                    AnimateAttribute::Cx => if let Some(v) = eval_float_animation(anim, time) { cx_v = v; },
                    AnimateAttribute::Cy => if let Some(v) = eval_float_animation(anim, time) { cy_v = v; },
                    AnimateAttribute::Rx => if let Some(v) = eval_float_animation(anim, time) { rx_v = v.max(0.0); },
                    AnimateAttribute::Ry => if let Some(v) = eval_float_animation(anim, time) { ry_v = v.max(0.0); },
                    _ => {}
                }
            }
            if rx_v <= 0.0 || ry_v <= 0.0 {
                return None;
            }
            let p = ellipse_to_path(cx_v, cy_v, rx_v, ry_v);
            Some((Cow::Owned(p), [cx_v - rx_v, cy_v - ry_v, cx_v + rx_v, cy_v + ry_v]))
        }
        SvgSceneKind::Line { x1, y1, x2, y2 } => {
            let (ax, ay) = (x1.resolve_ctx(ctx(vw)), y1.resolve_ctx(ctx(vh)));
            let (bx, by) = (x2.resolve_ctx(ctx(vw)), y2.resolve_ctx(ctx(vh)));
            let mut p = VectorPath::new();
            p.move_to(ax, ay);
            p.line_to(bx, by);
            Some((Cow::Owned(p), [ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)]))
        }
        SvgSceneKind::Polyline { points } => {
            let (p, bbox) = points_to_path_and_bbox(points, false);
            Some((Cow::Owned(p), bbox))
        }
        SvgSceneKind::Polygon { points } => {
            let (p, bbox) = points_to_path_and_bbox(points, true);
            Some((Cow::Owned(p), bbox))
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_legacy_nodes(
    doc: &SvgDocument,
    nodes: &[SvgNode],
    parent_xf: &Transform2d,
    basis: (f32, f32),
    parent_opacity: f32,
    use_color: Option<(f32, f32, f32, f32)>,
    time: f32,
    budget: &mut SvgBudget,
    visitor: &mut impl FnMut(ResolvedLeaf<'_>),
) {
    let compose_at = |base: &Transform2d, anims: &[SvgAnimateTransform]| -> Transform2d {
        let mut local = *base;
        for at in anims {
            if let Some(axf) = eval_transform_animation(at, time) {
                local = axf.then(&local);
            }
        }
        local.then(parent_xf)
    };
    for node in nodes {
        if !budget.enter_node() {
            return;
        }
        match node {
            SvgNode::Group(g) => {
                if g.style.display_none {
                    continue;
                }
                let style = apply_animated_style(&g.style, &g.animations, time);
                let xf = compose_at(&g.transform, &g.animate_transforms);
                let eff_op = (parent_opacity * style.opacity).clamp(0.0, 1.0);
                walk_legacy_nodes(doc, &g.children, &xf, basis, eff_op, use_color, time, budget, visitor);
            }
            SvgNode::Use(u) => {
                if u.href.is_empty() || !budget.push_ref(&u.href) {
                    continue;
                }
                let style = apply_animated_style(&u.style, &u.animations, time);
                let mut local_xf = u.transform;
                for at in &u.animate_transforms {
                    if let Some(axf) = eval_transform_animation(at, time) {
                        local_xf = axf.then(&local_xf);
                    }
                }
                local_xf = Transform2d::translate(u.x, u.y).then(&local_xf);
                let eff_op = (parent_opacity * style.opacity).clamp(0.0, 1.0);
                let next_color = if style.color != (0.0, 0.0, 0.0, 1.0) || use_color.is_some() {
                    Some(style.color)
                } else {
                    use_color
                };
                if let Some(sym) = doc.defs.symbols.get(&u.href) {
                    let mut child_basis = basis;
                    if let Some(ref vb) = sym.viewbox {
                        let w = u.width.unwrap_or(vb.width);
                        let h = u.height.unwrap_or(vb.height);
                        local_xf = viewbox_matrix(vb, w, h, sym.preserve_aspect_ratio).then(&local_xf);
                        if vb.width > 0.0 && vb.height > 0.0 {
                            child_basis = (vb.width, vb.height);
                        }
                    }
                    let xf = local_xf.then(parent_xf);
                    walk_legacy_nodes(doc, &sym.children, &xf, child_basis, eff_op, next_color, time, budget, visitor);
                }
                budget.pop_ref();
            }
            SvgNode::Path(n) => {
                let xf = compose_at(&n.transform, &n.animate_transforms);
                let style = apply_animated_style(&n.style, &n.animations, time);
                let morphed = n
                    .animations
                    .iter()
                    .find(|a| matches!(a.attribute, AnimateAttribute::D))
                    .and_then(|a| eval_path_animation(a, time));
                let path = match morphed {
                    Some(p) => Cow::Owned(p),
                    None => Cow::Borrowed(&n.path),
                };
                let bbox = path_local_bbox(&path);
                let current_color = use_color.unwrap_or(style.color);
                visitor(ResolvedLeaf { path, local_bbox: bbox, style, parent_opacity, current_color, transform: xf, basis });
            }
            SvgNode::Rect(r) => {
                let xf = compose_at(&r.transform, &r.animate_transforms);
                let style = apply_animated_style(&r.style, &r.animations, time);
                let p = rect_to_path(r.x, r.y, r.width, r.height, r.rx, r.ry);
                let bbox = [r.x, r.y, r.x + r.width, r.y + r.height];
                let current_color = use_color.unwrap_or(style.color);
                visitor(ResolvedLeaf { path: Cow::Owned(p), local_bbox: bbox, style, parent_opacity, current_color, transform: xf, basis });
            }
            SvgNode::Circle(c) => {
                let xf = compose_at(&c.transform, &c.animate_transforms);
                let style = apply_animated_style(&c.style, &c.animations, time);
                let (mut cx, mut cy, mut r) = (c.cx, c.cy, c.r);
                for anim in &c.animations {
                    match anim.attribute {
                        AnimateAttribute::Cx => if let Some(v) = eval_float_animation(anim, time) { cx = v; },
                        AnimateAttribute::Cy => if let Some(v) = eval_float_animation(anim, time) { cy = v; },
                        AnimateAttribute::R => if let Some(v) = eval_float_animation(anim, time) { r = v.max(0.0); },
                        _ => {}
                    }
                }
                let p = ellipse_to_path(cx, cy, r, r);
                let bbox = [cx - r, cy - r, cx + r, cy + r];
                let current_color = use_color.unwrap_or(style.color);
                visitor(ResolvedLeaf { path: Cow::Owned(p), local_bbox: bbox, style, parent_opacity, current_color, transform: xf, basis });
            }
            SvgNode::Ellipse(e) => {
                let xf = compose_at(&e.transform, &e.animate_transforms);
                let style = apply_animated_style(&e.style, &e.animations, time);
                let p = ellipse_to_path(e.cx, e.cy, e.rx, e.ry);
                let bbox = [e.cx - e.rx, e.cy - e.ry, e.cx + e.rx, e.cy + e.ry];
                let current_color = use_color.unwrap_or(style.color);
                visitor(ResolvedLeaf { path: Cow::Owned(p), local_bbox: bbox, style, parent_opacity, current_color, transform: xf, basis });
            }
            SvgNode::Line(l) => {
                let xf = compose_at(&l.transform, &l.animate_transforms);
                let style = apply_animated_style(&l.style, &l.animations, time);
                let mut p = VectorPath::new();
                p.move_to(l.x1, l.y1);
                p.line_to(l.x2, l.y2);
                let bbox = [l.x1.min(l.x2), l.y1.min(l.y2), l.x1.max(l.x2), l.y1.max(l.y2)];
                let current_color = use_color.unwrap_or(style.color);
                visitor(ResolvedLeaf { path: Cow::Owned(p), local_bbox: bbox, style, parent_opacity, current_color, transform: xf, basis });
            }
            SvgNode::Polyline(pl) => {
                let xf = compose_at(&pl.transform, &pl.animate_transforms);
                let style = apply_animated_style(&pl.style, &pl.animations, time);
                let (p, bbox) = points_to_path_and_bbox(&pl.points, false);
                let current_color = use_color.unwrap_or(style.color);
                visitor(ResolvedLeaf { path: Cow::Owned(p), local_bbox: bbox, style, parent_opacity, current_color, transform: xf, basis });
            }
            SvgNode::Polygon(pg) => {
                let xf = compose_at(&pg.transform, &pg.animate_transforms);
                let style = apply_animated_style(&pg.style, &pg.animations, time);
                let (p, bbox) = points_to_path_and_bbox(&pg.points, true);
                let current_color = use_color.unwrap_or(style.color);
                visitor(ResolvedLeaf { path: Cow::Owned(p), local_bbox: bbox, style, parent_opacity, current_color, transform: xf, basis });
            }
        }
    }
}
