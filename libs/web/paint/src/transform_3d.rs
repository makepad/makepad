//! CSS Transforms 2 in 3D: projective 4×4 transforms, `perspective`, 3D rendering contexts
//! (`transform-style: preserve-3d`) and `backface-visibility`.
//!
//! Every 3D style read goes through [`node_style_3d`]. A box whose transform is projective, or
//! that takes part in a 3D rendering context, paints as a plane: its content is drawn into a local
//! layer, the layer's quad is clipped to the space in front of the viewer (w > 1e-4), the quads of
//! a context are split and ordered by a BSP tree, and each piece is drawn back to front by
//! sampling its layer through the inverse homography of its matrix.
//!
//! Cost: a plane holds one layer of its local bounds at up to 4× resolution; a context of k planes
//! sorts in O(k²) fragments at worst. Boxes without 3D style pay one style check.

use super::{intersect, scale, Clip, Frame, Kind, Layer, Px, Raster, MAX_RASTER_PIXELS};
use makepad_web_css::{resolve_transform_matrix, resolve_transform_matrix3d, BoxStyle, Isolation, Position, TransformOp};
use makepad_web_layout::{PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{polygon_mask, BlendMode, DisplayItem, Point, Rect};

/// Column-major: `m[col * 4 + row]`.
pub(crate) type Mat4 = [f64; 16];
pub(crate) const IDENTITY4: Mat4 = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.];
/// Points closer to the viewer's plane than this `w` are clipped away.
const NEAR_W: f64 = 1e-4;

pub(crate) fn mul4(a: &Mat4, b: &Mat4) -> Mat4 {
    std::array::from_fn(|i| (0..4).map(|k| a[k * 4 + i % 4] * b[(i / 4) * 4 + k]).sum())
}

pub(crate) fn from_affine(m: [f32; 6]) -> Mat4 {
    let [a, b, c, d, e, f] = m.map(f64::from);
    [a, b, 0., 0., c, d, 0., 0., 0., 0., 1., 0., e, f, 0., 1.]
}

fn translate(x: f64, y: f64) -> Mat4 {
    let mut m = IDENTITY4;
    (m[12], m[13]) = (x, y);
    m
}

/// CSS Transforms 2 §6.1: `perspective: d` about `origin`; `d` below 1px is used as 1px.
pub(crate) fn perspective_matrix(d: f32, origin: Point) -> Mat4 {
    let mut p = IDENTITY4;
    p[11] = -1.0 / f64::from(d.max(1.0));
    let (x, y) = (f64::from(origin.x), f64::from(origin.y));
    mul4(&mul4(&translate(x, y), &p), &translate(-x, -y))
}

/// True when the plane z = 0 is mapped with a perspective divide (`w` varies or is not 1 on it).
fn projects_plane(m: &Mat4) -> bool {
    m[3] != 0.0 || m[7] != 0.0 || m[15] != 1.0
}

/// Axis-aligned planes seen at a different scale or from behind snap their
/// projected edges on the final grid. Identity planes share the ordinary fill grid.
fn snap_projected_edges(m: &Mat4) -> bool {
    m[3] == 0.0 && m[7] == 0.0 && m[1] == 0.0 && m[4] == 0.0 && (m[15] != 1.0 || m[0] < 0.0 || m[5] < 0.0)
}

fn det3(m: [[f64; 3]; 3]) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

/// The 3×3 of `m` without `row` and `col`.
fn minor(m: &Mat4, row: usize, col: usize) -> [[f64; 3]; 3] {
    let pick = |i: usize, skip: usize| if i < skip { i } else { i + 1 };
    std::array::from_fn(|r| std::array::from_fn(|c| m[pick(c, col) * 4 + pick(r, row)]))
}

pub(crate) fn det4(m: &Mat4) -> f64 {
    (0..4).map(|c| if c % 2 == 0 { 1.0 } else { -1.0 } * m[c * 4] * det3(minor(m, 0, c))).sum()
}

pub(crate) fn is_singular_4x4(m: &Mat4) -> bool {
    let d = det4(m);
    !d.is_finite() || d.abs() <= 1e-12
}

/// CSS Transforms 2 §9: the back of a plane faces the viewer when `(M⁻¹)₂₂ = det(H) / det(M) < 0`,
/// with `H` the rows and columns {0, 1, 3} of `M`.
pub(crate) fn shows_back(m: &Mat4) -> bool {
    let d = det4(m);
    d.is_finite() && d.abs() > 1e-12 && det3(minor(m, 2, 2)) / d < 0.0
}

/// The homography from a plane's local `(x, y, 1)` to device `(X·w, Y·w, w)`.
fn homography(m: &Mat4) -> [[f64; 3]; 3] {
    minor(m, 2, 2)
}

fn inv3(h: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let d = det3(h);
    if !d.is_finite() || d.abs() <= 1e-18 {
        return None;
    }
    let c = |r: usize, k: usize| {
        let (r0, r1, k0, k1) = ((r + 1) % 3, (r + 2) % 3, (k + 1) % 3, (k + 2) % 3);
        h[r0][k0] * h[r1][k1] - h[r0][k1] * h[r1][k0]
    };
    Some(std::array::from_fn(|r| std::array::from_fn(|k| c(k, r) / d)))
}

fn project(m: &Mat4, x: f64, y: f64) -> [f64; 4] {
    std::array::from_fn(|r| m[r] * x + m[4 + r] * y + m[12 + r])
}

/// The local point of `m`'s plane seen at device point `p`, and its depth there (larger is
/// nearer), when the plane is in front of the viewer at `p`.
pub(crate) fn unproject(m: &Mat4, p: Point) -> Option<(Point, f64)> {
    let inv = inv3(homography(m))?;
    let (x, y) = (f64::from(p.x), f64::from(p.y));
    let h = |r: usize| inv[r][0] * x + inv[r][1] * y + inv[r][2];
    let w = h(2);
    if w <= 1e-12 {
        return None;
    }
    let (u, v) = (h(0) / w, h(1) / w);
    let c = project(m, u, v);
    Some((Point::new(u as f32, v as f32), c[2] / c[3]))
}

/// The 3D style of a box as paint uses it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct NodeStyle3d {
    /// Computed `perspective` in px (`None` is `none`).
    pub perspective: Option<f32>,
    /// `perspective-origin` in document space, against `transform_reference_box`.
    pub perspective_origin: Point,
    /// Used `transform-style: preserve-3d`: specified, and no grouping property flattens it.
    pub preserve_3d: bool,
}

/// Specified `perspective` and `transform-style: preserve-3d`.
fn specified_3d(n: &PaintNode) -> (Option<f32>, bool) {
    #[cfg(test)]
    if let Some(s) = n.id.and_then(test_overrides::get) {
        return s;
    }
    if n.content == PaintContent::Inline {
        return (None, false);
    }
    let bs = &n.style.box_style;
    (bs.perspective(), bs.transform_style_preserve_3d())
}

/// True when the box has `perspective` or `transform-style: preserve-3d`.
pub(crate) fn has_3d_style(n: &PaintNode) -> bool {
    let (perspective, preserve) = specified_3d(n);
    perspective.is_some() || preserve
}

/// CSS Transforms 2 §8: grouping properties force a flat `transform-style`.
fn forces_flat_grouping(bs: &BoxStyle) -> bool {
    bs.is_scroll_container()
        || bs.has_paint_containment()
        || bs.opacity < 1.0
        || super::svg_defs_bridge::has_filter(bs)
        || super::svg_defs_bridge::has_clip(bs)
        || bs.mask().is_some()
        || bs.isolation == Isolation::Isolate
        || bs.mix_blend_mode != BlendMode::Normal
}

/// The single style read for 3D paint and hit testing.
pub(crate) fn node_style_3d(n: &PaintNode) -> NodeStyle3d {
    let (perspective, specified) = specified_3d(n);
    let bs = &n.style.box_style;
    let rb = crate::effects::transform_reference_box(n);
    let perspective_origin = match bs.ext.as_deref().and_then(|e| e.perspective_origin.as_ref()) {
        Some(p) => Point::new(rb.x + p.x.resolve(rb.width), rb.y + p.y.resolve(rb.height)),
        None => Point::new(rb.x + rb.width * 0.5, rb.y + rb.height * 0.5),
    };
    // The scroll transform follows perspective in device space. Express the fixed
    // vanishing point in the scrolling child's coordinate system.
    let scroll = crate::painter_box::effective_scroll_offset(n);
    let perspective_origin = Point::new(perspective_origin.x + scroll.x, perspective_origin.y + scroll.y);
    NodeStyle3d { perspective, perspective_origin, preserve_3d: specified && !forces_flat_grouping(bs) }
}

/// Keep the basis vectors of a principal-axis quarter turn exact. A residual sine
/// of pi otherwise tilts even coplanar cards to opposite sides of the BSP plane.
fn exact_axis_turn(op: &TransformOp) -> Option<TransformOp> {
    let TransformOp::RotateAxis { axis, angle } = op else { return None };
    let k = axis.iter().position(|v| *v != 0.0)?;
    let (a, b) = ((k + 1) % 3, (k + 2) % 3);
    if axis[a] != 0.0 || axis[b] != 0.0 || !angle.is_finite() { return None; }
    let quarter = std::f64::consts::FRAC_PI_2;
    let turns = (f64::from(*angle) / quarter).round();
    if (turns * quarter) as f32 != *angle { return None; }
    let (sin, cos) = [(0., 1.), (1., 0.), (0., -1.), (-1., 0.)][turns.rem_euclid(4.0) as usize];
    let sin = sin * axis[k].signum();
    let mut m = IDENTITY4.map(|v| v as f32);
    (m[a * 4 + a], m[b * 4 + b]) = (cos, cos);
    (m[a * 4 + b], m[b * 4 + a]) = (sin, -sin);
    Some(TransformOp::Matrix3d(m))
}

/// The box's own transform as a 4×4 in document space, honoring `transform-box` and the
/// `transform-origin` z offset.
pub(crate) fn node_transform_4x4(n: &PaintNode) -> Option<Mat4> {
    let bs = &n.style.box_style;
    if n.content == PaintContent::Inline || !bs.has_transform() {
        return None;
    }
    let rb = crate::effects::transform_reference_box(n);
    let oz = bs.ext.as_deref().map_or(0.0, |e| e.transform_origin_z);
    let list = bs.transform_list();
    let mut ops = Vec::with_capacity(list.len() + 2);
    if oz != 0.0 {
        ops.push(TransformOp::TranslateZ(oz));
    }
    ops.extend(list.iter().map(|op| exact_axis_turn(op).unwrap_or_else(|| op.clone())));
    if oz != 0.0 {
        ops.push(TransformOp::TranslateZ(-oz));
    }
    match resolve_transform_matrix3d(&ops, &bs.transform_origin, rb) {
        Some(m) => Some(m.map(f64::from)),
        None => resolve_transform_matrix(&ops, &bs.transform_origin, rb).map(from_affine),
    }
}

fn parent_perspective(tree: &PaintableTree, n: &PaintNode) -> Option<Mat4> {
    let pi = n.parent?;
    let p = &tree.nodes[pi];
    let distance = specified_3d(p).0?;
    is_box_child(tree, pi, n).then(|| perspective_matrix(distance, node_style_3d(p).perspective_origin))
}

/// True when `n`, whose paint parent is box `p`, is also a child of `p` in the box tree: the
/// paint parent of an out-of-flow box is its containing block, and a block inside an inline
/// sits under the inline's block. `perspective` reaches only children (CSS Transforms 2 §6.1).
/// The elements before `n` in document order tell. When `n` is p's first element child there
/// is none. Otherwise the one just before it, and its ancestors below `p`, are each either
/// n's parent or ancestor, or a closed earlier subtree; a box that would hold `n` (a block for
/// an in-flow `n`, a containing block for an out-of-flow one) is a closed subtree, since `n`
/// does not paint under it. Any other box (an inline, an empty static block before an
/// abspos `n`) may be the parent `n` left, and then `n` is not a child.
/// A box with `perspective` contains its absolute and fixed descendants, so every element
/// between it and `n` paints in its subtree: linear in that subtree, per child.
fn is_box_child(tree: &PaintableTree, p: usize, n: &PaintNode) -> bool {
    let (lo, hi) = (tree.nodes[p].tree_order, n.tree_order);
    let Some(previous) = hi.checked_sub(1) else { return false };
    if lo == previous { return true; }
    let (mut prev, mut gap) = (None::<usize>, previous > lo);
    let mut stack = tree.nodes[p].children.clone();
    while let Some(k) = stack.pop() {
        let m = &tree.nodes[k];
        gap &= m.tree_order != previous;
        if m.id.is_some() && m.tree_order > lo && m.tree_order < hi && prev.is_none_or(|q| tree.nodes[q].tree_order < m.tree_order) {
            prev = Some(k);
        }
        stack.extend_from_slice(&m.children);
    }
    // An element with no box of its own right before `n` (an inline holding only blocks) may be
    // the parent `n` was lifted out of.
    if gap {
        return false;
    }
    let Some(mut k) = prev else { return true };
    let position = n.style.box_style.position;
    let holds_n = |m: &PaintNode| {
        let bs = &m.style.box_style;
        match position {
            Position::Absolute => bs.position != Position::Static || bs.has_transform() || has_3d_style(m),
            Position::Fixed => bs.has_transform() || has_3d_style(m),
            _ => m.content != PaintContent::Inline,
        }
    };
    while k != p {
        let m = &tree.nodes[k];
        if !holds_n(m) {
            return false;
        }
        let Some(up) = m.parent else { return false };
        k = up;
    }
    true
}

fn in_parent_context(tree: &PaintableTree, n: &PaintNode) -> bool {
    n.parent.is_some_and(|p| specified_3d(&tree.nodes[p]).1
        && !forces_flat_grouping(&tree.nodes[p].style.box_style) && is_box_child(tree, p, n))
}

/// How a box takes part in 3D painting.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Role3d {
    /// It opens a 3D rendering context (a one-plane one for a lone projective transform).
    pub scene_root: bool,
    /// It paints as a plane of the enclosing context.
    pub plane: bool,
}

pub(crate) fn role(tree: &PaintableTree, i: usize) -> Role3d {
    let n = &tree.nodes[i];
    if n.content == PaintContent::Inline {
        return Role3d::default();
    }
    if in_parent_context(tree, n) {
        return Role3d { scene_root: false, plane: true };
    }
    let own = has_3d_style(n) && node_style_3d(n).preserve_3d;
    let projective = !own
        && n.style.box_style.has_transform()
        && node_transform_4x4(n).is_some_and(|t| {
            projects_plane(&parent_perspective(tree, n).map_or(t, |p| mul4(&p, &t)))
        });
    Role3d { scene_root: own || projective, plane: own || projective }
}

/// True when the box forms a stacking context for its 3D style or role.
pub(crate) fn forms_context(tree: &PaintableTree, i: usize) -> bool {
    has_3d_style(&tree.nodes[i]) || in_parent_context(tree, &tree.nodes[i])
}

/// The matrix from the context's space to the plane of box `i`: the transforms, and the
/// perspectives of their parents, along the chain of planes up to the context's root.
pub(crate) fn plane_matrix(tree: &PaintableTree, i: usize) -> Mat4 {
    let mut chain = vec![i];
    while let Some(&k) = chain.last() {
        if !in_parent_context(tree, &tree.nodes[k]) {
            break;
        }
        chain.push(tree.nodes[k].parent.expect("in a context"));
    }
    chain.iter().rev().fold(IDENTITY4, |acc, &k| {
        let n = &tree.nodes[k];
        let m = parent_perspective(tree, n).map_or(acc, |p| mul4(&acc, &p));
        node_transform_4x4(n).map_or(m, |t| mul4(&m, &t))
    })
}

fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

/// `bounds` (in box `i`'s untransformed space) joined with where the planes among its flat
/// descendants land in that space, and with their filters' ink: layout's overflow knows
/// neither a perspective projection nor a filter's outsets, and a plane's layer must hold all
/// it draws (the rasterizer keeps what its clip shows of a
/// plane this makes too large). Linear in the subtree; run per plane.
fn projected_descendants(tree: &PaintableTree, i: usize, mut bounds: Rect) -> Rect {
    let mut stack: Vec<usize> = tree.nodes[i].children.clone();
    while let Some(j) = stack.pop() {
        let n = &tree.nodes[j];
        if role(tree, j).plane {
            // A plane reaching behind the viewer has no finite image and adds nothing.
            let m = plane_matrix(tree, j);
            let image = corners(union(n.border_box, n.overflow_rect)).map(|(u, v)| project(&m, u, v));
            if image.iter().all(|c| c[3] > NEAR_W) {
                if let Some(r) = bounding_box(image.iter().map(|c| (c[0] / c[3], c[1] / c[3]))) {
                    bounds = union(bounds, r);
                }
            }
        } else if !n.style.box_style.has_transform() {
            // A filter's ink (a drop shadow, a blur) reaches past the box's overflow.
            let bs = &n.style.box_style;
            if !bs.filter.is_empty() {
                let ink = crate::effects::filter_bounds(union(n.border_box, n.overflow_rect), &crate::effects::filter_ops(&bs.filter));
                bounds = union(bounds, ink);
            }
            stack.extend_from_slice(&n.children);
        }
    }
    bounds
}

/// The push and pop of box `i`'s plane, when it paints as one.
pub(crate) fn plane_items(tree: &PaintableTree, i: usize) -> Option<(DisplayItem, DisplayItem)> {
    if !role(tree, i).plane {
        return None;
    }
    let n = &tree.nodes[i];
    let bounds = projected_descendants(tree, i, union(n.border_box, n.overflow_rect));
    let matrix = plane_matrix(tree, i).map(|v| v as f32);
    Some((DisplayItem::BeginPlane3D { matrix, bounds, backface_hidden: n.style.box_style.backface_hidden }, DisplayItem::EndPlane3D))
}

/// Box `i`'s local point under `scene_point` (in its context's space) and its depth, unless
/// the plane is singular, turned away with `backface-visibility: hidden`, or behind the viewer.
pub(crate) fn hit_plane(tree: &PaintableTree, i: usize, scene_point: Point) -> Option<(Point, f64)> {
    let m = plane_matrix(tree, i);
    if is_singular_4x4(&m) || (tree.nodes[i].style.box_style.backface_hidden && shows_back(&m)) {
        return None;
    }
    unproject(&m, scene_point)
}

/// A plane drawn into its own layer: `layer` pixel `(x, y)` holds local point `origin + (x, y) / k`.
pub(super) struct Plane {
    layer: Layer,
    /// Local space to device space.
    m: Mat4,
    k: f64,
    origin: (f64, f64),
    backface_hidden: bool,
    /// The index of its layer in the raster's stack while it is drawn.
    layer_index: usize,
    scene_slot: Option<usize>,
}

pub(super) enum Frame3d {
    Scene { transform: [f32; 6], planes: Vec<Option<Plane>> },
    Plane { outer_clip: Clip, outer_transform: [f32; 6], plane: Plane, alone: bool },
}

impl Frame3d {
    pub(super) fn kind(&self) -> Kind {
        match self {
            Frame3d::Scene { .. } => Kind::Scene3D,
            Frame3d::Plane { alone: true, .. } => Kind::Transform3D,
            Frame3d::Plane { .. } => Kind::Plane3D,
        }
    }
}

struct Poly {
    id: usize,
    pts: Vec<[f64; 3]>,
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// The polygon's unit normal (Newell) and offset, or `None` when it has no area.
fn plane_of(pts: &[[f64; 3]]) -> Option<([f64; 3], f64)> {
    let (mut n, mut c) = ([0.0; 3], [0.0; 3]);
    for (i, a) in pts.iter().enumerate() {
        let b = pts[(i + 1) % pts.len()];
        n[0] += (a[1] - b[1]) * (a[2] + b[2]);
        n[1] += (a[2] - b[2]) * (a[0] + b[0]);
        n[2] += (a[0] - b[0]) * (a[1] + b[1]);
        (0..3).for_each(|k| c[k] += a[k]);
    }
    let len = dot(n, n).sqrt();
    if !(len > 1e-9) {
        return None;
    }
    let n = n.map(|v| v / len);
    Some((n, -dot(n, c.map(|v| v / pts.len() as f64))))
}

/// Splits a polygon spanning a plane at signed distances `dist` into its front and back parts.
fn split(p: &Poly, dist: &[f64]) -> (Poly, Poly) {
    let (mut front, mut back) = (Vec::new(), Vec::new());
    for i in 0..p.pts.len() {
        let j = (i + 1) % p.pts.len();
        let (a, da, b, db) = (p.pts[i], dist[i], p.pts[j], dist[j]);
        if da >= 0.0 {
            front.push(a);
        }
        if da <= 0.0 {
            back.push(a);
        }
        if (da > 0.0 && db < 0.0) || (da < 0.0 && db > 0.0) {
            let t = da / (da - db);
            let x = std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t);
            front.push(x);
            back.push(x);
        }
    }
    (Poly { id: p.id, pts: front }, Poly { id: p.id, pts: back })
}

/// Appends `polys` to `out` back to front for a viewer at +z, splitting the ones that
/// intersect. Coplanar polygons keep their paint order.
fn bsp(polys: Vec<Poly>, out: &mut Vec<Poly>) {
    let mut rest = polys.into_iter();
    let Some(first) = rest.next() else { return };
    let Some((n, d)) = plane_of(&first.pts) else { return bsp(rest.collect(), out) };
    let (mut front, mut back, mut on) = (Vec::new(), Vec::new(), vec![first]);
    for p in rest {
        let dist: Vec<f64> = p.pts.iter().map(|&v| {
            let distance = dot(n, v) + d;
            // The display list stores the composed matrices as f32. Cancel their rounding noise for coplanar vertices, while preserving small,
            // representable z translations (also when the scene is far from the origin).
            let error = 4.0 * f64::from(f32::EPSILON) * (dot(n.map(f64::abs), v.map(f64::abs)) + d.abs()).max(1.0);
            if distance.abs() <= error { 0.0 } else { distance }
        }).collect();
        match (dist.iter().any(|&s| s > 0.0), dist.iter().any(|&s| s < 0.0)) {
            (false, false) => on.push(p),
            (true, false) => front.push(p),
            (false, true) => back.push(p),
            (true, true) => {
                let (f, b) = split(&p, &dist);
                front.push(f);
                back.push(b);
            }
        }
    }
    let (far, near) = if n[2] >= 0.0 { (back, front) } else { (front, back) };
    bsp(far, out);
    out.extend(on);
    bsp(near, out);
}

/// Sutherland–Hodgman clip of a homogeneous polygon to `w > NEAR_W`.
fn clip_near(poly: &[[f64; 4]]) -> Vec<[f64; 4]> {
    let mut out = Vec::with_capacity(poly.len() + 2);
    for (i, &a) in poly.iter().enumerate() {
        let b = poly[(i + 1) % poly.len()];
        let (ia, ib) = (a[3] > NEAR_W, b[3] > NEAR_W);
        if ia {
            out.push(a);
        }
        if ia != ib {
            let t = (NEAR_W - a[3]) / (b[3] - a[3]);
            out.push(std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t));
        }
    }
    out
}

fn corners(r: Rect) -> [(f64, f64); 4] {
    let (x0, y0, x1, y1) = (f64::from(r.x), f64::from(r.y), f64::from(r.right()), f64::from(r.bottom()));
    [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
}

/// Layer pixels per local unit: the largest magnification of the plane's edges, as a whole
/// number up to 4, lowered when the layer would outgrow the raster limit; and whether it was.
fn plane_scale(m: &Mat4, r: Rect) -> (f64, bool) {
    let c = corners(r);
    let mut k = 1.0f64;
    for i in 0..4 {
        let (a, b) = (c[i], c[(i + 1) % 4]);
        let (pa, pb) = (project(m, a.0, a.1), project(m, b.0, b.1));
        let local = (a.0 - b.0).hypot(a.1 - b.1);
        if pa[3] > NEAR_W && pb[3] > NEAR_W && local > 0.0 {
            let device = (pa[0] / pa[3] - pb[0] / pb[3]).hypot(pa[1] / pa[3] - pb[1] / pb[3]);
            k = k.max(device / local);
        }
    }
    let k = (k - 1e-6).ceil().clamp(1.0, 4.0);
    let area = (f64::from(r.width) + 1.0) * (f64::from(r.height) + 1.0);
    if area * k * k <= MAX_RASTER_PIXELS as f64 {
        return (k, false);
    }
    // Capped: a whole number of layer pixels per local pixel keeps local edges on the grid.
    let fit = (MAX_RASTER_PIXELS as f64 / area).sqrt();
    (if fit >= 1.0 { fit.floor() } else { fit }, true)
}

/// The part of local rectangle `r` that `m` maps in front of the viewer and inside the device
/// rectangle `clip`, as a convex polygon. Each condition is a half-plane in local space
/// (`w > NEAR_W`, `x0·w <= X <= x1·w`, `y0·w <= Y <= y1·w`), so the part is `r` cut by five
/// lines, even when the plane's horizon crosses the clip. Empty when nothing is left.
fn visible_polygon(m: &Mat4, r: Rect, clip: [f64; 4]) -> Vec<(f64, f64)> {
    let [x0, y0, x1, y1] = clip;
    // `a·u + b·v + c >= 0`, from rows X (0), Y (1) and W (3) of `m`.
    let row = |i: usize, k: f64, j: usize| [m[i] - k * m[j], m[4 + i] - k * m[4 + j], m[12 + i] - k * m[12 + j]];
    let neg = |p: [f64; 3]| p.map(|v| -v);
    let lines = [[m[3], m[7], m[15] - NEAR_W], row(0, x0, 3), neg(row(0, x1, 3)), row(1, y0, 3), neg(row(1, y1, 3))];
    let mut poly: Vec<(f64, f64)> = corners(r).to_vec();
    for [a, b, c] in lines {
        let side = |p: (f64, f64)| a * p.0 + b * p.1 + c;
        let mut out = Vec::with_capacity(poly.len() + 1);
        for (i, &p) in poly.iter().enumerate() {
            let q = poly[(i + 1) % poly.len()];
            let (sp, sq) = (side(p), side(q));
            if sp >= 0.0 {
                out.push(p);
            }
            if (sp >= 0.0) != (sq >= 0.0) {
                let t = sp / (sp - sq);
                out.push((p.0 + t * (q.0 - p.0), p.1 + t * (q.1 - p.1)));
            }
        }
        poly = out;
        if poly.is_empty() {
            break;
        }
    }
    poly
}

fn bounding_box(points: impl Iterator<Item = (f64, f64)>) -> Option<Rect> {
    let (lo, hi) = points.fold(((f64::MAX, f64::MAX), (f64::MIN, f64::MIN)), |(lo, hi), p| {
        ((lo.0.min(p.0), lo.1.min(p.1)), (hi.0.max(p.0), hi.1.max(p.1)))
    });
    (lo.0 <= hi.0 && lo.1 <= hi.1).then(|| Rect::new(lo.0 as f32, lo.1 as f32, (hi.0 - lo.0) as f32, (hi.1 - lo.1) as f32))
}

fn bilinear(layer: &Layer, x: f64, y: f64) -> Px {
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = ((x - x0) as f32, (y - y0) as f32);
    let (ix, iy) = (x0 as i32, y0 as i32);
    let mix = |a: Px, b: Px, t: f32| -> Px { std::array::from_fn(|c| a[c] + (b[c] - a[c]) * t) };
    let row = |dy: i32| mix(layer.pixel(ix, iy + dy), layer.pixel(ix + 1, iy + dy), fx);
    mix(row(0), row(1), fy)
}

impl Raster<'_> {
    pub(super) fn item_3d(&mut self, item: &DisplayItem) {
        match item {
            DisplayItem::PushScene3D => {
                if !self.saturated(Kind::Scene3D) {
                    self.push(Frame::Space3d(Frame3d::Scene { transform: self.transform, planes: Vec::new() }));
                }
            }
            DisplayItem::BeginPlane3D { matrix, bounds, backface_hidden } => {
                let base = self.frames.iter().rev().find_map(|f| match f {
                    Frame::Space3d(Frame3d::Scene { transform, .. }) => Some(*transform),
                    _ => None,
                });
                self.begin_plane(base.unwrap_or(self.transform), matrix, Some(*bounds), *backface_hidden, false);
            }
            DisplayItem::PushTransform3D { matrix, backface_hidden } => {
                self.begin_plane(self.transform, matrix, None, *backface_hidden, true)
            }
            DisplayItem::EndPlane3D => self.pop(Kind::Plane3D),
            DisplayItem::PopTransform3D => self.pop(Kind::Transform3D),
            DisplayItem::PopScene3D => self.pop(Kind::Scene3D),
            _ => {}
        }
    }

    /// The backdrop of a plane's layer `source` over its pixels `area`, when `source` is the
    /// layer of the innermost open plane: what lies behind the plane is in the layer under it,
    /// seen through the plane's matrix (Filter Effects 2 §3: the Backdrop Root Image in the
    /// element's local space).
    pub(super) fn plane_backdrop(&self, source: usize, area: [i32; 4]) -> Option<Layer> {
        let plane = self.frames.iter().rev().find_map(|f| match f {
            Frame::Space3d(Frame3d::Plane { plane, .. }) => Some(plane),
            _ => None,
        })?;
        if plane.layer_index != source || source == 0 {
            return None;
        }
        let under = &self.layers[source - 1];
        let mut out = Layer::new(area, [0.0; 4], 1.0);
        for y in area[1]..area[3] {
            for x in area[0]..area[2] {
                let u = plane.origin.0 + (f64::from(x) + 0.5) / plane.k;
                let v = plane.origin.1 + (f64::from(y) + 0.5) / plane.k;
                let c = project(&plane.m, u, v);
                if c[3] > NEAR_W {
                    let i = out.index(x, y);
                    out.px[i] = bilinear(under, c[0] / c[3] - 0.5, c[1] / c[3] - 0.5);
                }
            }
        }
        Some(out)
    }

    /// The local bounds of the device clip on the plane, when all of it is in front of the viewer.
    fn clip_on_plane(&self, m: &Mat4) -> Option<Rect> {
        let inv = inv3(homography(m))?;
        let [x0, y0, x1, y1] = self.clip.bounds.map(f64::from);
        let (mut lo, mut hi) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
        for (x, y) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
            let h = |r: usize| inv[r][0] * x + inv[r][1] * y + inv[r][2];
            let w = h(2);
            if w <= 1e-12 {
                return None;
            }
            let (u, v) = (h(0) / w, h(1) / w);
            (lo, hi) = ((lo.0.min(u), lo.1.min(v)), (hi.0.max(u), hi.1.max(v)));
        }
        let r = Rect::new(lo.0 as f32, lo.1 as f32, (hi.0 - lo.0) as f32, (hi.1 - lo.1) as f32);
        (r.x.is_finite() && r.y.is_finite() && r.width.is_finite() && r.height.is_finite()).then_some(r)
    }

    fn begin_plane(&mut self, base: [f32; 6], matrix: &[f32; 16], bounds: Option<Rect>, backface_hidden: bool, alone: bool) {
        if self.saturated(if alone { Kind::Transform3D } else { Kind::Plane3D }) {
            return;
        }
        let m = mul4(&from_affine(base), &matrix.map(f64::from));
        // A lone projective transform whose horizon crosses the clip draws nothing.
        let mut local = bounds.or_else(|| self.clip_on_plane(&m)).unwrap_or_default();
        // A plane too large to hold at its full resolution keeps only what the clip shows of it.
        let (mut k, capped) = plane_scale(&m, local);
        if bounds.is_some() && capped {
            local = bounding_box(visible_polygon(&m, local, self.clip.bounds.map(f64::from)).into_iter()).unwrap_or_default();
            k = plane_scale(&m, local).0;
        }
        let origin = if snap_projected_edges(&m) {
            (f64::from(local.x), f64::from(local.y))
        } else {
            (f64::from(local.x).floor(), f64::from(local.y).floor())
        };
        let size = |end: f32, o: f64| (((f64::from(end) - o) * k).ceil().max(0.0)).min(f64::from(i32::MAX / 2)) as i32;
        let domain = [0, 0, size(local.right(), origin.0), size(local.bottom(), origin.1)];
        let outer_transform = self.transform;
        let k32 = k as f32;
        self.transform = [k32, 0.0, 0.0, k32, (-origin.0 * k) as f32, (-origin.1 * k) as f32];
        let outer_clip = self.open_layer(domain);
        let layer = Layer::new([0; 4], [0.0; 4], 1.0);
        let layer_index = self.layers.len() - 1;
        // Coplanar planes paint in opening order. A parent plane closes after its children.
        let scene_slot = if alone { None } else {
            self.frames.iter_mut().rev().find_map(|frame| match frame {
                Frame::Space3d(Frame3d::Scene { planes, .. }) => {
                    let slot = planes.len();
                    planes.push(None);
                    Some(slot)
                }
                _ => None,
            })
        };
        let plane = Plane { layer, m, k, origin, backface_hidden, layer_index, scene_slot };
        self.push(Frame::Space3d(Frame3d::Plane { outer_clip, outer_transform, plane, alone }));
    }

    pub(super) fn finish_3d(&mut self, frame: Frame3d) {
        match frame {
            Frame3d::Scene { planes, .. } => self.composite(planes.into_iter().flatten().collect()),
            Frame3d::Plane { outer_clip, outer_transform, mut plane, alone } => {
                plane.layer = self.layers.pop().expect("plane layer");
                self.clip = outer_clip;
                self.transform = outer_transform;
                let scene = if alone {
                    None
                } else {
                    self.frames.iter_mut().rev().find_map(|f| match f {
                        Frame::Space3d(Frame3d::Scene { planes, .. }) => Some(planes),
                        _ => None,
                    })
                };
                match scene {
                    Some(planes) => {
                        let slot = plane.scene_slot.expect("plane reserved a slot in this scene");
                        planes[slot] = Some(plane);
                    }
                    None => self.composite(vec![plane]),
                }
            }
        }
    }

    /// Draws the planes of one context back to front.
    fn composite(&mut self, planes: Vec<Plane>) {
        if self.hidden > 0 {
            return;
        }
        let mut polys = Vec::new();
        for (id, p) in planes.iter().enumerate() {
            if p.layer.px.is_empty() || is_singular_4x4(&p.m) || (p.backface_hidden && shows_back(&p.m)) {
                continue;
            }
            // The quad is the layer's pixels: the content's own edges are already antialiased in it.
            let [l, t, r, b] = p.layer.bounds.map(f64::from);
            let at = |v: f64, o: f64| o + v / p.k;
            let quad = [(l, t), (r, t), (r, b), (l, b)].map(|(x, y)| (at(x, p.origin.0), at(y, p.origin.1)));
            let hom = quad.map(|(x, y)| project(&p.m, x, y));
            let near = clip_near(&hom);
            if near.len() >= 3 {
                polys.push(Poly { id, pts: near.iter().map(|h| [h[0] / h[3], h[1] / h[3], h[2] / h[3]]).collect() });
            }
        }
        let mut order = Vec::with_capacity(polys.len());
        bsp(polys, &mut order);
        let view = intersect(self.clip.bounds, self.layers.last().expect("base layer").domain);
        for poly in order {
            self.draw_fragment(&planes[poly.id], &poly.pts, view);
        }
    }

    /// Draws one convex piece of a plane by sampling its layer through the inverse homography.
    fn draw_fragment(&mut self, p: &Plane, pts: &[[f64; 3]], view: [i32; 4]) {
        let Some(inv) = inv3(homography(&p.m)) else { return };
        let mut device: Vec<Point> = pts.iter().map(|v| Point::new(v[0] as f32, v[1] as f32)).collect();
        // Keep axis-aligned projected boxes on the same pixel grid as flat box fills.
        if snap_projected_edges(&p.m) && pts.len() == 4 && device.iter().zip(device.iter().cycle().skip(1)).all(|(a, b)| a.x == b.x || a.y == b.y) {
            for p in &mut device {
                p.x = p.x.round();
                p.y = p.y.round();
            }
        }
        let mask = polygon_mask(view, &device, false);
        let [l, t, r, b] = p.layer.bounds.map(f64::from);
        let (lo, hi) = ((l, t), (r, b));
        // Sample inside the layer: the quad's edges are the mask's to antialias.
        let inside = |v: f64, lo: f64, hi: f64| if hi - lo <= 1.0 { (lo + hi) * 0.5 } else { v.clamp(lo + 0.5, hi - 0.5) };
        self.blit(mask.bounds, &|x, y| {
            let c = mask.coverage(x, y);
            let (x, y) = (f64::from(x), f64::from(y));
            let h = |r: usize| inv[r][0] * x + inv[r][1] * y + inv[r][2];
            let w = h(2);
            if c <= 0.0 || w.abs() <= 1e-12 {
                return [0.0; 4];
            }
            let lx = inside((h(0) / w - p.origin.0) * p.k, lo.0, hi.0);
            let ly = inside((h(1) / w - p.origin.1) * p.k, lo.1, hi.1);
            scale(bilinear(&p.layer, lx - 0.5, ly - 0.5), c)
        });
    }
}

#[cfg(test)]
pub(crate) mod test_overrides {
    use makepad_web_layout::LayoutNodeId;
    use std::{cell::RefCell, collections::HashMap};

    thread_local! {
        static MAP: RefCell<HashMap<LayoutNodeId, (Option<f32>, bool)>> = RefCell::new(HashMap::new());
    }

    /// Stands in for the specified `perspective` and `preserve-3d` of the boxes it names, on
    /// this thread, until the CSS crate computes them.
    pub(crate) fn set(map: HashMap<LayoutNodeId, (Option<f32>, bool)>) {
        MAP.with(|m| *m.borrow_mut() = map);
    }

    pub(super) fn get(id: LayoutNodeId) -> Option<(Option<f32>, bool)> {
        MAP.with(|m| m.borrow().get(&id).copied())
    }
}

#[cfg(test)]
#[path = "transform_3d_tests.rs"]
mod tests;
