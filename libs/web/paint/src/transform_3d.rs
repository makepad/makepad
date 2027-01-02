#![forbid(unsafe_code)]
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
pub use makepad_web_layout::transform_3d::{Mat4, mul4, from_affine};
use makepad_web_layout::transform_3d::{
    context_parent, forces_flat_grouping, node_transform_4x4, perspective_matrix, perspective_origin, IDENTITY4,
};
use makepad_web_layout::{PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{polygon_mask, DisplayItem, Plane3DData, Point, Rect};

/// Points closer to the viewer's plane than this `w` are clipped away.
const NEAR_W: f64 = 1e-4;

#[path = "transform_3d_bsp.rs"]
mod bsp;
use bsp::{bilinear, bounding_box, bsp, clip_polygon_w_positive, corners, plane_scale, visible_polygon, Poly};

/// True when the plane z = 0 is mapped with a perspective divide (`w` varies or is not 1 on it).
fn projects_plane(m: &Mat4) -> bool {
    m[3] != 0.0 || m[7] != 0.0 || m[15] != 1.0
}

/// Axis-aligned planes seen at a different scale or from behind snap their
/// projected edges on the final grid. Identity planes share the ordinary fill grid.
fn snap_projected_edges(m: &Mat4) -> bool {
    m[3] == 0.0 && m[7] == 0.0 && m[1] == 0.0 && m[4] == 0.0 && (m[15] != 1.0 || m[0] < 0.0 || m[5] < 0.0)
}

/// A plane the matrix only moves and mirrors (no scale, no rotation, no perspective) keeps its
/// layer pixels on the device pixels, so drawing it through the layer resamples nothing: the
/// origin is the local point under a device pixel corner at or before the plane's top left.
fn device_aligned_origin(m: &Mat4, k: f64, local: Rect) -> Option<(f64, f64)> {
    let near = |v: f64, t: f64| (v - t).abs() <= 1e-9;
    let unit = |v: f64| near(v.abs(), 1.0);
    let flat = near(m[3], 0.0) && near(m[7], 0.0) && near(m[15], 1.0) && near(m[1], 0.0) && near(m[4], 0.0);
    if k != 1.0 || !flat || !unit(m[0]) || !unit(m[5]) {
        return None;
    }
    // Device x = m0 * x + m12, so local x - origin is whole at every device pixel corner.
    let axis = |scale: f64, offset: f64, start: f32| {
        let phase = (-offset / scale).rem_euclid(1.0);
        phase + (f64::from(start) - phase).floor()
    };
    Some((axis(m[0], m[12], local.x), axis(m[5], m[13], local.y)))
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

pub fn is_singular_4x4(m: &Mat4) -> bool {
    let d = det4(m);
    !d.is_finite() || d.abs() <= 1e-12
}

/// CSS Transforms 2 §9: the back of a plane faces the viewer when `(M⁻¹)₂₂ = det(H) / det(M) < 0`,
/// with `H` the rows and columns {0, 1, 3} of `M`.
pub fn shows_back(m: &Mat4) -> bool {
    let d = det4(m);
    d.is_finite() && d.abs() > 1e-12 && det3(minor(m, 2, 2)) / d < 0.0
}

/// The homography from a plane's local `(x, y, 1)` to device `(X·w, Y·w, w)`, row-major.
pub fn homography(m: &Mat4) -> [[f64; 3]; 3] {
    minor(m, 2, 2)
}

/// The inverse of `h`, unless it is singular.
pub fn inv3(h: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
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

/// The projected rectangle's bounds. A plane crossing the eye has no finite
/// bound, so its rendering context must be kept for near-plane clipping.
pub fn projected_bounds(m: &Mat4, r: Rect) -> Option<Rect> {
    let b = if !projects_plane(m) && m[1] == 0. && m[4] == 0. && m[2] == 0. && m[6] == 0. && m[14].is_finite() {
        // Independent axes with constant depth: opposite corners contain
        // both extrema, even for mirrors. Round the far edges in local
        // space before transforming, just as the four-corner path does.
        let [a, _, b, _] = corners(r);
        let image = [a, b].map(|(x, y)| (m[0] * x + m[12], m[5] * y + m[13]));
        if !image.iter().all(|(x, y)| x.is_finite() && y.is_finite()) { return None; }
        bounding_box(image.into_iter())?
    } else {
        let image = corners(r).map(|(x, y)| project(m, x, y));
        if !image.iter().all(|c| c[3] > NEAR_W && c.iter().all(|v| v.is_finite())) {
            return None;
        }
        bounding_box(image.iter().map(|c| (c[0] / c[3], c[1] / c[3])))?
    };
    (b.x.is_finite() && b.y.is_finite() && b.width.is_finite() && b.height.is_finite()).then_some(b)
}

/// Bounds of the visible part of a plane, in local and projected space.
/// Clip before perspective division so points behind the eye never
/// appear on the opposite side of the viewport.
pub fn clipped_projection(m: &Mat4, local: Rect, clip: Rect) -> Option<(Rect, Rect)> {
    let points = visible_polygon(m, local, [clip.x, clip.y, clip.right(), clip.bottom()].map(f64::from));
    let part = bounding_box(points.iter().copied())?;
    let projected = bounding_box(points.into_iter().map(|(x, y)| {
        let p = project(m, x, y);
        (p[0] / p[3], p[1] / p[3])
    }))?;
    Some((part, projected))
}

/// The local point of `m`'s plane seen at device point `p`, and its depth there (larger is
/// nearer), when the plane is in front of the viewer at `p`.
pub fn unproject(m: &Mat4, p: Point) -> Option<(Point, f64)> {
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

/// Independent plane layers cannot inherit a parent's local overflow clip.
/// Keep clipped content on its parent's layer, including for overflow: clip.
fn preserves_planes(n: &PaintNode) -> bool {
    let bs = &n.style.box_style;
    specified_3d(n).1 && !bs.clips_overflow() && !forces_flat_grouping(bs)
}

/// The single style read for 3D paint and hit testing.
pub(crate) fn node_style_3d(n: &PaintNode) -> NodeStyle3d {
    NodeStyle3d { perspective: specified_3d(n).0, perspective_origin: perspective_origin(n), preserve_3d: preserves_planes(n) }
}

fn parent_perspective(tree: &PaintableTree, n: &PaintNode) -> Option<Mat4> {
    let pi = context_parent(tree, n)?;
    let p = &tree.nodes[pi];
    let distance = specified_3d(p).0?;
    Some(perspective_matrix(distance, node_style_3d(p).perspective_origin))
}

/// A child of a `preserve-3d` box paints as a plane of its context only when it has a plane of
/// its own: a transform, its own 3D style, or a face to hide. Any other child paints flat into
/// its parent's plane in CSS 2.1 paint order, and its positioned descendants keep stacking in
/// the parent's context (the preserve3d-and-flattening z-order cases).
fn takes_own_plane(n: &PaintNode) -> bool {
    let bs = &n.style.box_style;
    bs.has_transform() || has_3d_style(n) || bs.fx.backface_hidden || bs.will_change(true)
}

fn in_parent_context(tree: &PaintableTree, n: &PaintNode) -> bool {
    context_parent(tree, n).is_some_and(|p| takes_own_plane(n) && preserves_planes(&tree.nodes[p]))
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
        chain.push(context_parent(tree, &tree.nodes[k]).expect("in a context"));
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
    let mut stack: Vec<usize> = tree.nodes[i].children.to_vec();
    while let Some(j) = stack.pop() {
        let n = &tree.nodes[j];
        if role(tree, j).plane {
            // A plane reaching behind the viewer has no finite image and adds nothing.
            let m = plane_matrix(tree, j);
            if let Some(r) = projected_bounds(&m, union(n.border_box, n.overflow_rect)) {
                bounds = union(bounds, r);
            }
        } else if !n.style.box_style.has_transform() {
            // A filter's ink (a drop shadow, a blur) reaches past the box's overflow.
            let bs = &n.style.box_style;
            if !bs.fx.filter.is_empty() {
                let ink = crate::effects::filter_bounds(union(n.border_box, n.overflow_rect), &crate::effects::filter_ops(&bs.fx.filter));
                bounds = union(bounds, ink);
            }
            stack.extend_from_slice(&n.children);
        }
    }
    bounds
}

/// The opening display item for a box that paints as a plane.
pub(crate) fn begin_plane(tree: &PaintableTree, i: usize) -> DisplayItem {
    let n = &tree.nodes[i];
    let bounds = projected_descendants(tree, i, union(n.border_box, n.overflow_rect));
    let matrix = plane_matrix(tree, i).map(|v| v as f32);
    DisplayItem::from(Plane3DData { matrix, bounds, backface_hidden: n.style.box_style.fx.backface_hidden })
}

/// Box `i`'s local point under `scene_point` (in its context's space) and its depth, unless
/// the plane is singular, turned away with `backface-visibility: hidden`, or behind the viewer.
pub(crate) fn hit_plane(tree: &PaintableTree, i: usize, scene_point: Point) -> Option<(Point, f64)> {
    let m = plane_matrix(tree, i);
    if is_singular_4x4(&m) || (tree.nodes[i].style.box_style.fx.backface_hidden && shows_back(&m)) {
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

impl Raster<'_> {
    pub(super) fn item_3d(&mut self, item: &DisplayItem) {
        match item {
            DisplayItem::PushScene3D => {
                if !self.saturated(Kind::Scene3D) {
                    self.push(Frame::Space3d(Frame3d::Scene { transform: self.transform, planes: Vec::new() }));
                }
            }
            DisplayItem::BeginPlane3D(plane) => {
                let base = self.frames.iter().rev().find_map(|f| match f {
                    Frame::Space3d(Frame3d::Scene { transform, .. }) => Some(*transform),
                    _ => None,
                });
                self.begin_plane(base.unwrap_or(self.transform), &plane.matrix, Some(plane.bounds), plane.backface_hidden, false);
            }
            DisplayItem::PushTransform3D(t) => self.begin_plane(self.transform, &t.matrix, None, t.backface_hidden, true),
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
        let origin = if let Some(o) = device_aligned_origin(&m, k, local) {
            o
        } else if snap_projected_edges(&m) {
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
                        self.continue_parent_plane();
                    }
                    None => self.composite(vec![plane]),
                }
            }
        }
    }

    /// After a child plane closes, the flat content its parent plane paints next lies in front
    /// of it when the two are coplanar (CSS 2.1 paint order inside the context): the parent's
    /// layer so far keeps its slot, and the parent goes on in a fresh layer with a slot after
    /// the child. Only when the parent's layer is the top one; under an open group or clip the
    /// parent keeps one layer.
    fn continue_parent_plane(&mut self) {
        let Some(Frame::Space3d(Frame3d::Plane { plane: parent, alone: false, .. })) = self.frames.last() else { return };
        let index = parent.layer_index;
        if index + 1 != self.layers.len() || self.layers[index].px.is_empty() {
            return;
        }
        let Some(new_slot) = self.frames.iter_mut().rev().find_map(|f| match f {
            Frame::Space3d(Frame3d::Scene { planes, .. }) => {
                planes.push(None);
                Some(planes.len() - 1)
            }
            _ => None,
        }) else { return };
        let domain = self.layers[index].domain;
        let mut fresh = Layer::new([0; 4], [0.0; 4], 1.0);
        fresh.domain = domain;
        let layer = std::mem::replace(self.layers.last_mut().expect("parent layer"), fresh);
        let Some(Frame::Space3d(Frame3d::Plane { plane: parent, .. })) = self.frames.last_mut() else { return };
        let old_slot = parent.scene_slot.replace(new_slot);
        let done = Plane {
            layer,
            m: parent.m,
            k: parent.k,
            origin: parent.origin,
            backface_hidden: parent.backface_hidden,
            layer_index: parent.layer_index,
            scene_slot: old_slot,
        };
        if let (Some(slot), Some(planes)) = (old_slot, self.frames.iter_mut().rev().find_map(|f| match f {
            Frame::Space3d(Frame3d::Scene { planes, .. }) => Some(planes),
            _ => None,
        })) {
            planes[slot] = Some(done);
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
            let near = clip_polygon_w_positive(&hom, NEAR_W);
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
