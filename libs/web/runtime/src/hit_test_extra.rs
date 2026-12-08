//! Enhanced CSSOM View `elementFromPoint` / `elementsFromPoint` hit-testing:
//! - Rounded `border-radius` corner hit-testing (CSS Backgrounds 3 §5.3)
//! - `overflow: clip` with `overflow-clip-margin`
//! - CSS `clip-path` basic shapes and SVG `<clipPath>` `url(#id)` (including nested & `transform`)
//! - 3D transforms, `perspective`, `transform-style: preserve-3d`, and `backface-visibility: hidden`
//! - Block-in-inline margin/negative-z-index and `elementsFromPoint` ancestor preservation
#![forbid(unsafe_code)]

use crate::cssom_js::top_rules;
use crate::js_host::WebHost;
use crate::selector_query::{parse_query_selector, QueryList};
use crate::tree_build::{dom_node, layout_id};
use makepad_web_css::{
    parse_declaration_list, parse_inline_style, resolve_transform_matrix, resolve_transform_matrix3d,
    BackgroundPosition, BoxStyle, ClipPath, Display, Overflow, PointerEvents, Position,
    ShapeRadius, TransformOp, TransformOrigin, Visibility,
};
use makepad_web_dom::{Dom, Namespace, NodeId};
use makepad_web_layout::{LineItem, PaintNode, PaintableTree};
use makepad_web_paint::hit_test;
use makepad_web_types::{Point, Rect};
use std::collections::HashMap;

type M4 = [f64; 16];

const IDENT4: M4 = [
    1., 0., 0., 0.,
    0., 1., 0., 0.,
    0., 0., 1., 0.,
    0., 0., 0., 1.,
];

#[derive(Default, Clone)]
struct ExtraHitProps {
    perspective: Option<f64>,
    preserve_3d: bool,
    overflow_clip_margin: f32,
    clip_path_url: Option<String>,
}

fn mat4_mul(a: M4, b: M4) -> M4 {
    let mut out = [0.0; 16];
    for col in 0..4 {
        for row in 0..4 {
            out[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum();
        }
    }
    out
}

fn mat4_translate(x: f64, y: f64, z: f64) -> M4 {
    [
        1., 0., 0., 0.,
        0., 1., 0., 0.,
        0., 0., 1., 0.,
        x,  y,  z,  1.,
    ]
}

fn mat4_perspective(d: f64) -> M4 {
    [
        1., 0., 0., 0.,
        0., 1., 0., 0.,
        0., 0., 1., -1.0 / d,
        0., 0., 0., 1.,
    ]
}

fn mat4_flatten(m: M4) -> M4 {
    let mut f = m;
    // Project out local Z axis when a flat container prevents 3D extrusion.
    f[8] = 0.0;
    f[9] = 0.0;
    f[10] = 1.0;
    f[11] = 0.0;
    f[2] = 0.0;
    f[6] = 0.0;
    f[14] = 0.0;
    f
}

fn from_2d(m: [f32; 6]) -> M4 {
    let [a, b, c, d, e, f] = m.map(f64::from);
    [
        a, b, 0., 0.,
        c, d, 0., 0.,
        0., 0., 1., 0.,
        e, f, 0., 1.,
    ]
}

/// Solves `project(M * [u, v, 0, 1]^T) == (sx, sy)`.
/// Returns `(u, v, z_ndc, front_facing)` when hit in front of the camera.
fn ray_plane_hit(m: M4, sx: f64, sy: f64) -> Option<(f64, f64, f64, bool)> {
    let a = m[0] - sx * m[3];
    let b = m[4] - sx * m[7];
    let c = m[1] - sy * m[3];
    let d = m[5] - sy * m[7];
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let e = sx * m[15] - m[12];
    let f = sy * m[15] - m[13];
    let u = (e * d - b * f) / det;
    let v = (a * f - e * c) / det;
    let w = m[3] * u + m[7] * v + m[15];
    if !w.is_finite() || w <= 1e-6 {
        return None;
    }
    let z = (m[2] * u + m[6] * v + m[14]) / w;
    Some((u, v, z, det > 0.0))
}

fn is_3d_op(op: &TransformOp) -> bool {
    matches!(
        op,
        TransformOp::RotateAxis { .. } | TransformOp::Scale3(..) | TransformOp::TranslateZ(_) | TransformOp::Matrix3d(_)
    )
}

fn node_local_mat4(node: &PaintNode) -> Option<(M4, bool)> {
    let bs = &node.style.box_style;
    if !bs.has_transform() {
        return None;
    }
    let ops = bs.transform_list();
    if ops.is_empty() {
        return None;
    }
    let oz = f64::from(bs.ext.as_ref().map_or(0.0, |e| e.transform_origin_z));
    let any_3d = ops.iter().any(is_3d_op) || oz != 0.0;
    if any_3d {
        let mut m = if let Some(mat3d) = resolve_transform_matrix3d(&ops, &bs.transform_origin, node.border_box) {
            let mut arr = [0.0; 16];
            for (dst, &src) in arr.iter_mut().zip(&mat3d) { *dst = f64::from(src); }
            arr
        } else {
            let m2 = resolve_transform_matrix(&ops, &bs.transform_origin, node.border_box)?;
            from_2d(m2)
        };
        if oz != 0.0 {
            let ox = f64::from(node.border_box.x + bs.transform_origin.x.resolve(node.border_box.width));
            let oy = f64::from(node.border_box.y + bs.transform_origin.y.resolve(node.border_box.height));
            let base = if let Some(mat3d) = resolve_transform_matrix3d(&ops, &TransformOrigin::default(), Rect::new(0.0, 0.0, node.border_box.width, node.border_box.height)) {
                let mut arr = [0.0; 16];
                for (dst, &src) in arr.iter_mut().zip(&mat3d) { *dst = f64::from(src); }
                arr
            } else {
                from_2d(resolve_transform_matrix(&ops, &TransformOrigin::default(), Rect::new(0.0, 0.0, node.border_box.width, node.border_box.height))?)
            };
            m = mat4_mul(mat4_mul(mat4_translate(ox, oy, oz), base), mat4_translate(-ox, -oy, -oz));
        }
        return Some((m, true));
    }
    let m2 = resolve_transform_matrix(&ops, &bs.transform_origin, node.border_box)?;
    Some((from_2d(m2), false))
}

// ----- Rounded rectangle & clip-path geometry -----

fn resolve_radii(bs: &BoxStyle, r: Rect) -> [f32; 4] {
    let mut rad = [
        bs.border_radius[0].resolve(r.width).max(0.0),
        bs.border_radius[1].resolve(r.width).max(0.0),
        bs.border_radius[2].resolve(r.width).max(0.0),
        bs.border_radius[3].resolve(r.width).max(0.0),
    ];
    let scale = [
        (r.width / (rad[0] + rad[1]).max(1e-6)),
        (r.height / (rad[1] + rad[2]).max(1e-6)),
        (r.width / (rad[2] + rad[3]).max(1e-6)),
        (r.height / (rad[3] + rad[0]).max(1e-6)),
    ]
    .into_iter()
    .fold(1.0f32, f32::min);
    if scale < 1.0 {
        for v in &mut rad {
            *v *= scale;
        }
    }
    rad
}

fn rounded_rect_contains(p: Point, r: Rect, rad: [f32; 4]) -> bool {
    if !r.contains(p) {
        return false;
    }
    if rad.iter().all(|&v| v <= 0.0) {
        return true;
    }
    let corners = [
        (r.x + rad[0], r.y + rad[0], rad[0], p.x < r.x + rad[0] && p.y < r.y + rad[0]),
        (r.right() - rad[1], r.y + rad[1], rad[1], p.x > r.right() - rad[1] && p.y < r.y + rad[1]),
        (r.right() - rad[2], r.bottom() - rad[2], rad[2], p.x > r.right() - rad[2] && p.y > r.bottom() - rad[2]),
        (r.x + rad[3], r.bottom() - rad[3], rad[3], p.x < r.x + rad[3] && p.y > r.bottom() - rad[3]),
    ];
    for (cx, cy, cr, in_corner) in corners {
        if in_corner && cr > 0.0 {
            let (dx, dy) = (p.x - cx, p.y - cy);
            if dx * dx + dy * dy > cr * cr {
                return false;
            }
        }
    }
    true
}

fn point_in_polygon(px: f64, py: f64, pts: &[(f64, f64)], even_odd: bool) -> bool {
    if pts.len() < 3 {
        return false;
    }
    if even_odd {
        let mut inside = false;
        let mut j = pts.len() - 1;
        for i in 0..pts.len() {
            let (xi, yi) = pts[i];
            let (xj, yj) = pts[j];
            if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
                inside = !inside;
            }
            j = i;
        }
        inside
    } else {
        let mut winding = 0i32;
        for i in 0..pts.len() {
            let (x1, y1) = pts[i];
            let (x2, y2) = pts[(i + 1) % pts.len()];
            if y1 <= py {
                if y2 > py && (x2 - x1) * (py - y1) - (px - x1) * (y2 - y1) > 0.0 {
                    winding += 1;
                }
            } else if y2 <= py && (x2 - x1) * (py - y1) - (px - x1) * (y2 - y1) < 0.0 {
                winding -= 1;
            }
        }
        winding != 0
    }
}

fn resolve_pos(pos: &BackgroundPosition, r: Rect) -> (f64, f64) {
    (f64::from(r.x + pos.x.resolve(r.width)), f64::from(r.y + pos.y.resolve(r.height)))
}

fn resolve_radius(rad: &ShapeRadius, cx: f64, cy: f64, r: Rect, axis: Option<bool>) -> f64 {
    let dx1 = (cx - f64::from(r.x)).abs();
    let dx2 = (f64::from(r.right()) - cx).abs();
    let dy1 = (cy - f64::from(r.y)).abs();
    let dy2 = (f64::from(r.bottom()) - cy).abs();
    match rad {
        ShapeRadius::Length(lp) => {
            let basis = match axis {
                Some(true) => r.width,
                Some(false) => r.height,
                None => ((r.width * r.width + r.height * r.height) / 2.0).sqrt(),
            };
            f64::from(lp.resolve(basis)).max(0.0)
        }
        ShapeRadius::ClosestSide => match axis {
            Some(true) => dx1.min(dx2),
            Some(false) => dy1.min(dy2),
            None => dx1.min(dx2).min(dy1.min(dy2)),
        },
        ShapeRadius::FarthestSide => match axis {
            Some(true) => dx1.max(dx2),
            Some(false) => dy1.max(dy2),
            None => dx1.max(dx2).max(dy1.max(dy2)),
        },
    }
}

fn clip_path_contains(cp: &ClipPath, p: Point, r: Rect) -> bool {
    match cp {
        ClipPath::None => true,
        ClipPath::Inset { edges, radii } => {
            let t = edges.top.resolve(r.height);
            let ri = edges.right.resolve(r.width);
            let b = edges.bottom.resolve(r.height);
            let l = edges.left.resolve(r.width);
            let ir = Rect::new(r.x + l, r.y + t, (r.width - l - ri).max(0.0), (r.height - t - b).max(0.0));
            let rad = std::array::from_fn(|i| radii[i].resolve(ir.width).max(0.0));
            rounded_rect_contains(p, ir, rad)
        }
        ClipPath::Circle { r: rad, at } => {
            let (cx, cy) = resolve_pos(at, r);
            let rr = resolve_radius(rad, cx, cy, r, None);
            let (dx, dy) = (f64::from(p.x) - cx, f64::from(p.y) - cy);
            dx * dx + dy * dy <= rr * rr
        }
        ClipPath::Ellipse { rx, ry, at } => {
            let (cx, cy) = resolve_pos(at, r);
            let rxf = resolve_radius(rx, cx, cy, r, Some(true));
            let ryf = resolve_radius(ry, cx, cy, r, Some(false));
            if rxf <= 0.0 || ryf <= 0.0 {
                return false;
            }
            let (dx, dy) = ((f64::from(p.x) - cx) / rxf, (f64::from(p.y) - cy) / ryf);
            dx * dx + dy * dy <= 1.0
        }
        ClipPath::Polygon { even_odd, points } => {
            let pts: Vec<(f64, f64)> = points
                .iter()
                .map(|(x, y)| (f64::from(r.x + x.resolve(r.width)), f64::from(r.y + y.resolve(r.height))))
                .collect();
            point_in_polygon(f64::from(p.x), f64::from(p.y), &pts, *even_odd)
        }
    }
}

// ----- SVG <clipPath> url(#id) hit-testing (delegated to `makepad_svg`) -----

fn parse_clip_url_id(val: &str) -> Option<String> {
    makepad_svg::values::parse_url_ref(val)
}

fn collect_clip_svg_doc(dom: &Dom, doc: NodeId) -> Option<makepad_svg::SvgDocument> {
    let mut svgs = Vec::new();
    for n in dom.descendants(doc) {
        let Some(el) = dom.element_data(n) else { continue };
        if el.ns == Namespace::Svg && el.tag.eq_ignore_ascii_case("svg") {
            let parent_is_svg = dom
                .parent(n)
                .and_then(|p| dom.element_data(p))
                .is_some_and(|p| p.ns == Namespace::Svg);
            if !parent_is_svg && dom.descendants(n).any(|d| {
                dom.element_data(d).is_some_and(|e| e.ns == Namespace::Svg && e.tag.eq_ignore_ascii_case("clippath"))
            }) {
                svgs.push(n);
            }
        }
    }
    if svgs.is_empty() {
        return None;
    }
    let src = if svgs.len() == 1 {
        dom.serialize_html(svgs[0])
    } else {
        let mut combined = String::from("<svg xmlns=\"http://www.w3.org/2000/svg\">");
        for n in svgs {
            combined.push_str(&dom.serialize_html(n));
        }
        combined.push_str("</svg>");
        combined
    };
    makepad_svg::parse_svg_with(&src, &makepad_svg::SvgParseOptions::web()).ok()
}

fn svg_clip_path_contains(svg_doc: Option<&makepad_svg::SvgDocument>, id: &str, p: Point, r: Rect) -> bool {
    let Some(doc) = svg_doc else { return true };
    let mut budget = makepad_svg::resolve::SvgBudget::default();
    makepad_svg::resolve::hit_test_clip_path(
        doc,
        id,
        [p.x - r.x, p.y - r.y],
        [0.0, 0.0, r.width, r.height],
        &mut budget,
    )
}

// ----- Extra CSS property collection (only when page uses them) -----

fn parse_px(val: &str) -> Option<f64> {
    let v = val.trim().to_ascii_lowercase();
    if v == "0" {
        return Some(0.0);
    }
    v.strip_suffix("px")?.trim().parse::<f64>().ok().filter(|n| n.is_finite())
}

fn apply_extra_decls(decls: &[makepad_web_css::Declaration], dst: &mut ExtraHitProps) {
    for d in decls {
        let val = makepad_web_css::tokenizer::serialize(&d.value);
        let v = val.trim();
        match d.name.to_ascii_lowercase().as_str() {
            "perspective" => {
                if v.eq_ignore_ascii_case("none") {
                    dst.perspective = None;
                } else if let Some(px) = parse_px(v) {
                    if px > 0.0 {
                        dst.perspective = Some(px);
                    }
                }
            }
            "transform-style" => {
                dst.preserve_3d = v.eq_ignore_ascii_case("preserve-3d");
            }
            "overflow-clip-margin" => {
                // Accepts optional box keyword + `<length>`.
                for tok in v.split_ascii_whitespace() {
                    if let Some(px) = parse_px(tok) {
                        dst.overflow_clip_margin = px.max(0.0) as f32;
                    }
                }
            }
            "clip-path" => {
                if v.eq_ignore_ascii_case("none") {
                    dst.clip_path_url = None;
                } else if let Some(id) = parse_clip_url_id(v) {
                    dst.clip_path_url = Some(id);
                }
            }
            _ => {}
        }
    }
}

fn collect_extra_props(h: &WebHost) -> HashMap<NodeId, ExtraHitProps> {
    let dom = &h.page.dom;
    let mut rules: Vec<(QueryList, Vec<makepad_web_css::Declaration>)> = Vec::new();
    for n in dom.descendants(h.page.doc) {
        if dom.element_data(n).is_some_and(|e| e.is_html("style")) {
            let css = crate::scripts::child_text_content(dom, n);
            let lc = css.to_ascii_lowercase();
            if !(lc.contains("perspective") || lc.contains("preserve-3d") || lc.contains("overflow-clip-margin") || lc.contains("clip-path")) {
                continue;
            }
            for r in top_rules(&css) {
                if let Some(body) = r.body {
                    let bl = body.to_ascii_lowercase();
                    if bl.contains("perspective") || bl.contains("preserve-3d") || bl.contains("overflow-clip-margin") || bl.contains("clip-path") {
                        if let Ok(q) = parse_query_selector(&r.prelude) {
                            let decls = parse_declaration_list(&makepad_web_css::tokenize(&body));
                            rules.push((q, decls));
                        }
                    }
                }
            }
        }
    }
    let mut out: HashMap<NodeId, ExtraHitProps> = HashMap::new();
    for n in dom.descendants(h.page.doc) {
        let Some(el) = dom.element_data(n) else { continue };
        let mut props = ExtraHitProps::default();
        let mut touched = false;
        for (q, decls) in &rules {
            if q.matches_node(h, None, h.page.doc, None, n) {
                apply_extra_decls(decls, &mut props);
                touched = true;
            }
        }
        if let Some(st) = el.attr("style") {
            let sl = st.to_ascii_lowercase();
            if sl.contains("perspective") || sl.contains("preserve-3d") || sl.contains("overflow-clip-margin") || sl.contains("clip-path") {
                apply_extra_decls(&parse_inline_style(st), &mut props);
                touched = true;
            }
        }
        if touched && (props.perspective.is_some() || props.preserve_3d || props.overflow_clip_margin > 0.0 || props.clip_path_url.is_some()) {
            out.insert(n, props);
        }
    }
    out
}

fn needs_enhanced(h: &WebHost, extras: &HashMap<NodeId, ExtraHitProps>) -> bool {
    if !extras.is_empty() {
        return true;
    }
    for n in &h.paint_tree.nodes {
        let bs = &n.style.box_style;
        if bs.backface_hidden
            || bs.transform_list().iter().any(is_3d_op)
            || bs.border_radius.iter().any(|r| r.resolve(n.border_box.width) > 0.0)
            || !matches!(bs.clip_path, ClipPath::None)
        {
            return true;
        }
    }
    false
}

// ----- Enhanced 3D + rounded-corner + clip-path + overflow-clip-margin hit-test -----

struct Hit3d {
    dom: NodeId,
    z: f64,
    order: usize,
}

fn hittable(n: &PaintNode) -> bool {
    n.style.inherited.pointer_events != PointerEvents::None && n.style.inherited.visibility == Visibility::Visible
}

fn overflow_clips(bs: &BoxStyle) -> bool {
    matches!(bs.overflow_x, Overflow::Hidden | Overflow::Clip | Overflow::Scroll | Overflow::Auto)
        || matches!(bs.overflow_y, Overflow::Hidden | Overflow::Clip | Overflow::Scroll | Overflow::Auto)
}

fn is_stacking_context(n: &PaintNode, extra: Option<&ExtraHitProps>) -> bool {
    let bs = &n.style.box_style;
    n.parent.is_none()
        || bs.z_index.is_some() && bs.position != Position::Static
        || bs.position == Position::Fixed
        || bs.position == Position::Sticky
        || bs.opacity < 1.0
        || bs.has_transform()
        || !bs.filter.is_empty()
        || !matches!(bs.clip_path, ClipPath::None)
        || extra.is_some_and(|e| e.perspective.is_some() || e.preserve_3d || e.clip_path_url.is_some())
}

struct WalkCtx<'a> {
    h: &'a WebHost,
    tree: &'a PaintableTree,
    extras: &'a HashMap<NodeId, ExtraHitProps>,
    clip_svg: Option<makepad_svg::SvgDocument>,
    order: usize,
}

impl WalkCtx<'_> {
    fn resolve_dom(&self, mut idx: usize) -> Option<NodeId> {
        loop {
            let n = &self.tree.nodes[idx];
            if let Some(lid) = n.id {
                return dom_node(lid, &self.h.owners);
            }
            idx = n.parent?;
        }
    }

    fn sorted_children(&self, idx: usize) -> Vec<usize> {
        let n = &self.tree.nodes[idx];
        let mut kids: Vec<(i32, usize, usize)> = n
            .children
            .iter()
            .enumerate()
            .map(|(ord, &ci)| {
                let cn = &self.tree.nodes[ci];
                let ce = cn.id.and_then(|lid| dom_node(lid, &self.h.owners)).and_then(|dn| self.extras.get(&dn));
                let z = cn.style.box_style.z_index.filter(|_| cn.style.box_style.position != Position::Static);
                let bucket = match z {
                    Some(v) if v < 0 => v,
                    Some(v) if v > 0 => v + 1,
                    Some(_) => 1,
                    None if is_stacking_context(cn, ce) || cn.style.box_style.position != Position::Static => 1,
                    None => 0,
                };
                (bucket, ord, ci)
            })
            .collect();
        kids.sort_by_key(|&(b, ord, _)| (b, ord));
        kids.into_iter().map(|(_, _, ci)| ci).collect()
    }

    /// Walks `idx`. If `p3d_out` is `Some(buf)`, `idx` participates in an active 3D
    /// rendering context and appends its plane's winning hit(s) with their 3D depth `z`.
    /// Otherwise returns the paint-order winning hit in `idx`'s subtree.
    fn walk(&mut self, idx: usize, sx: f64, sy: f64, parent_m: M4, mut p3d_out: Option<&mut Vec<Hit3d>>) -> Option<NodeId> {
        let n = &self.tree.nodes[idx];
        let dom_n = n.id.and_then(|lid| dom_node(lid, &self.h.owners));
        let extra = dom_n.and_then(|dn| self.extras.get(&dn));

        let mut m = if n.style.box_style.position == Position::Fixed { IDENT4 } else { parent_m };
        if n.style.box_style.position == Position::Sticky {
            let st = self.tree.sticky_offset(idx);
            m = mat4_mul(m, mat4_translate(f64::from(st.x), f64::from(st.y), 0.0));
        }
        if let Some((local_m, _)) = node_local_mat4(n) {
            m = mat4_mul(m, local_m);
        }

        let Some((u, v, z, front)) = ray_plane_hit(m, sx, sy) else {
            return None;
        };
        let local_pt = Point::new(u as f32, v as f32);
        let bs = &n.style.box_style;
        let clip_ok = clip_path_contains(&bs.clip_path, local_pt, n.border_box)
            && extra.and_then(|e| e.clip_path_url.as_deref()).is_none_or(|id| {
                svg_clip_path_contains(self.clip_svg.as_ref(), id, local_pt, n.border_box)
            });
        if !clip_ok {
            return None;
        }

        let rad = resolve_radii(bs, n.border_box);
        let visible_face = !bs.backface_hidden || front;
        let mut self_hit: Option<NodeId> = None;
        if visible_face && rounded_rect_contains(local_pt, n.border_box, rad) && hittable(n) {
            self_hit = self.resolve_dom(idx);
        }
        if visible_face {
            for line in &n.lines {
                for item in &line.items {
                    match item {
                        LineItem::InlineBox { node: in_idx, rect } => {
                            if hittable(&self.tree.nodes[*in_idx]) && rect.contains(local_pt) {
                                if let Some(dn) = self.resolve_dom(*in_idx) { self_hit = Some(dn); }
                            }
                        }
                        LineItem::Text(t) => {
                            if hittable(&self.tree.nodes[t.owner]) && t.rect.contains(local_pt) {
                                if let Some(dn) = self.resolve_dom(t.owner) { self_hit = Some(dn); }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        let mut children_clipped = false;
        if overflow_clips(bs) {
            let margin = if matches!(bs.overflow_x, Overflow::Clip) || matches!(bs.overflow_y, Overflow::Clip) {
                extra.map_or(0.0, |e| e.overflow_clip_margin)
            } else {
                0.0
            };
            let clip_rect = if margin > 0.0 {
                Rect::new(n.padding_box.x - margin, n.padding_box.y - margin, n.padding_box.width + 2.0 * margin, n.padding_box.height + 2.0 * margin)
            } else {
                n.padding_box
            };
            let bw = bs.border_width;
            let c_rad = [
                (rad[0] - bw.left.max(bw.top) + margin).max(0.0),
                (rad[1] - bw.right.max(bw.top) + margin).max(0.0),
                (rad[2] - bw.right.max(bw.bottom) + margin).max(0.0),
                (rad[3] - bw.left.max(bw.bottom) + margin).max(0.0),
            ];
            if !rounded_rect_contains(local_pt, clip_rect, c_rad) {
                children_clipped = true;
            }
        }

        let child_p3d = extra.is_some_and(|e| e.preserve_3d) && !overflow_clips(bs);
        let (child_sx, child_sy, mut child_m) = if child_p3d { (sx, sy, m) } else { (u, v, IDENT4) };
        if n.scroll_offset != Point::ZERO {
            child_m = mat4_mul(child_m, mat4_translate(-f64::from(n.scroll_offset.x), -f64::from(n.scroll_offset.y), 0.0));
        }
        if let Some(d) = extra.and_then(|e| e.perspective) {
            let po = bs.ext.as_ref().and_then(|e| e.perspective_origin.as_ref());
            let (px, py) = match po {
                Some(p) => (f64::from(n.border_box.x + p.x.resolve(n.border_box.width)), f64::from(n.border_box.y + p.y.resolve(n.border_box.height))),
                None => (f64::from(n.border_box.x + n.border_box.width * 0.5), f64::from(n.border_box.y + n.border_box.height * 0.5)),
            };
            child_m = mat4_mul(mat4_mul(mat4_mul(child_m, mat4_translate(px, py, 0.0)), mat4_perspective(d)), mat4_translate(-px, -py, 0.0));
        }
        let _ = mat4_flatten;

        let kids = if children_clipped { Vec::new() } else { self.sorted_children(idx) };
        if child_p3d {
            // Either continue the parent 3D context or start a new one here.
            if let Some(buf) = p3d_out.as_deref_mut() {
                if let Some(dom) = self_hit {
                    self.order += 1;
                    buf.push(Hit3d { dom, z, order: self.order });
                }
                for ci in kids {
                    self.walk(ci, child_sx, child_sy, child_m, Some(buf));
                }
                return None;
            }
            let mut local_3d = Vec::new();
            if let Some(dom) = self_hit {
                self.order += 1;
                local_3d.push(Hit3d { dom, z, order: self.order });
            }
            for ci in kids {
                self.walk(ci, child_sx, child_sy, child_m, Some(&mut local_3d));
            }
            return local_3d
                .into_iter()
                .max_by(|a, b| {
                    if (a.z - b.z).abs() < 1e-4 {
                        a.order.cmp(&b.order)
                    } else {
                        a.z.total_cmp(&b.z).then(a.order.cmp(&b.order))
                    }
                })
                .map(|h| h.dom);
        }

        // Flat container: resolve paint-order winner inside this plane.
        let mut winner = self_hit;
        for ci in kids {
            if let Some(h) = self.walk(ci, child_sx, child_sy, child_m, None) {
                winner = Some(h);
            }
        }
        if let Some(buf) = p3d_out {
            // Flattened participant inside an ancestor 3D context inherits this plane's `z`!
            if let Some(dom) = winner {
                self.order += 1;
                buf.push(Hit3d { dom, z, order: self.order });
            }
            return None;
        }
        winner
    }
}

/// Checks if a point inside a block `hit` falls in the margin area or over a
/// negative-z-index block child of a `Display::Inline` child (CSS 2.1 block-in-inline).
fn block_in_inline_adjust(h: &WebHost, hit: NodeId, pt: Point) -> NodeId {
    let dom = &h.page.dom;
    let doc_pt = Point::new(pt.x + h.paint_tree.viewport_scroll.x, pt.y + h.paint_tree.viewport_scroll.y);
    for child in dom.children(hit) {
        if !h.styles.elements.get(&child).is_some_and(|s| s.box_style.display == Display::Inline) {
            continue;
        }
        if h.styles.elements.get(&child).is_some_and(|s| s.inherited.pointer_events == PointerEvents::None) {
            continue;
        }
        for desc in dom.descendants(child) {
            let Some(pn) = h.paint_tree.find(layout_id(desc)) else { continue };
            if pn.style.box_style.display == Display::Inline {
                continue;
            }
            let bs = &pn.style.box_style;
            let r = pn.border_box;
            let ml = bs.margin.left.resolve(r.width).unwrap_or(0.0);
            let mr = bs.margin.right.resolve(r.width).unwrap_or(0.0);
            let mt = bs.margin.top.resolve(r.width).unwrap_or(0.0);
            let mb = bs.margin.bottom.resolve(r.width).unwrap_or(0.0);
            let margin_rect = Rect::new(r.x - ml, r.y - mt, r.width + ml + mr, r.height + mt + mb);
            if margin_rect.contains(doc_pt) {
                return child;
            }
        }
    }
    hit
}

/// Inserts split inline DOM ancestors (e.g. `<a>` wrapping `<h3>`) into `nodes`
/// for `elementsFromPoint` (CSS 2.1 block-in-inline).
pub(crate) fn insert_block_in_inline_ancestors(h: &WebHost, nodes: &mut Vec<NodeId>) {
    let dom = &h.page.dom;
    let mut out = Vec::with_capacity(nodes.len() + 4);
    for &n in nodes.iter() {
        if !out.contains(&n) {
            out.push(n);
        }
        let mut cur = dom.parent(n);
        while let Some(p) = cur {
            if h.styles.elements.get(&p).is_some_and(|s| {
                s.box_style.display == Display::Inline && s.inherited.pointer_events != PointerEvents::None
            }) {
                if !out.contains(&p) {
                    out.push(p);
                }
                cur = dom.parent(p);
            } else {
                break;
            }
        }
    }
    *nodes = out;
}

pub(crate) fn hit_test_dom(h: &WebHost, pt: Point) -> Option<NodeId> {
    let extras = collect_extra_props(h);
    let raw_hit = if needs_enhanced(h, &extras) {
        if h.paint_tree.nodes.is_empty() {
            return None;
        }
        let root_m = mat4_translate(
            -f64::from(h.paint_tree.viewport_scroll.x),
            -f64::from(h.paint_tree.viewport_scroll.y),
            0.0,
        );
        let clip_svg = extras
            .values()
            .any(|e| e.clip_path_url.is_some())
            .then(|| collect_clip_svg_doc(&h.page.dom, h.page.doc))
            .flatten();
        let mut ctx = WalkCtx {
            h,
            tree: &h.paint_tree,
            extras: &extras,
            clip_svg,
            order: 0,
        };
        ctx.walk(0, f64::from(pt.x), f64::from(pt.y), root_m, None)
    } else {
        hit_test(&h.paint_tree, pt).and_then(|res| dom_node(res.node, &h.owners))
    }?;
    Some(block_in_inline_adjust(h, raw_hit, pt))
}
