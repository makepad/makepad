#![forbid(unsafe_code)]
//! Shared CSS Transforms 2 geometry for CSSOM View, painting and hit testing.

use crate::{LayoutInputNode, LayoutNodeId, PaintContent, PaintNode, PaintableTree};
use makepad_web_css::{resolve_transform_matrix, transform_matrix3d, BoxStyle, Display, Isolation, TransformOp};
use makepad_web_types::{BlendMode, Point};
use makepad_web_css::FastSet;
use std::sync::Arc;

/// Column-major: `m[col * 4 + row]`.
pub type Mat4 = [f64; 16];
pub const IDENTITY4: Mat4 = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.];

pub fn mul4(a: &Mat4, b: &Mat4) -> Mat4 {
    std::array::from_fn(|i| (0..4).map(|k| a[k * 4 + i % 4] * b[(i / 4) * 4 + k]).sum())
}

pub fn from_affine(m: [f32; 6]) -> Mat4 {
    let [a, b, c, d, e, f] = m.map(f64::from);
    [a, b, 0., 0., c, d, 0., 0., 0., 0., 1., 0., e, f, 0., 1.]
}

fn translate(x: f64, y: f64) -> Mat4 {
    let mut m = IDENTITY4;
    (m[12], m[13]) = (x, y);
    m
}

/// CSS Transforms 2 §6.1: `perspective: d` about `origin`; `d` below 1px is used as 1px.
pub fn perspective_matrix(d: f32, origin: Point) -> Mat4 {
    let mut p = IDENTITY4;
    p[11] = -1.0 / f64::from(d.max(1.0));
    let (x, y) = (f64::from(origin.x), f64::from(origin.y));
    mul4(&mul4(&translate(x, y), &p), &translate(-x, -y))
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
pub fn node_transform_4x4(n: &PaintNode) -> Option<Mat4> {
    let bs = &n.style.box_style;
    if n.content == PaintContent::Inline || !bs.has_transform() {
        return None;
    }
    let rb = n.transform_reference_box();
    let oz = bs.ext.as_deref().map_or(0.0, |e| e.transform_origin_z);
    let mut ops = n.transform_list();
    for i in 0..ops.len() {
        if let Some(exact) = exact_axis_turn(&ops[i]) {
            ops.to_mut()[i] = exact;
        }
    }
    if oz != 0.0 {
        let ops = ops.to_mut();
        ops.reserve(2);
        ops.insert(0, TransformOp::TranslateZ(oz));
        ops.push(TransformOp::TranslateZ(-oz));
    }
    transform_matrix3d(&ops, &bs.fx.transform_origin, rb)
        .or_else(|| resolve_transform_matrix(&ops, &bs.fx.transform_origin, rb).map(from_affine))
}

pub fn perspective_origin(n: &PaintNode) -> Point {
    let bs = &n.style.box_style;
    let rb = n.transform_reference_box();
    let perspective_origin = match bs.ext.as_deref().and_then(|e| e.perspective_origin.as_ref()) {
        Some(p) => Point::new(rb.x + p.x.resolve(rb.width), rb.y + p.y.resolve(rb.height)),
        None => Point::new(rb.x + rb.width * 0.5, rb.y + rb.height * 0.5),
    };
    // The scroll transform follows perspective in device space. Express the fixed
    // vanishing point in the scrolling child's coordinate system.
    let scroll = n.effective_scroll_offset();
    Point::new(perspective_origin.x + scroll.x, perspective_origin.y + scroll.y)
}

/// CSS Transforms 2 §8. The effect applies to a single flattened image of the group.
pub fn forces_flat_grouping(bs: &BoxStyle) -> bool {
    bs.is_scroll_container()
        || bs.has_paint_containment()
        || bs.fx.opacity < 1.0
        || !bs.fx.filter.is_empty()
        || !bs.fx.backdrop_filter.is_empty()
        || bs.fx.clip_path != makepad_web_css::ClipPath::None
        || bs.legacy_clip().is_some()
        || bs.ext.as_deref().is_some_and(|e| {
            e.filter_css.as_deref().is_some_and(|s| s.contains("url("))
                || e.backdrop_filter_css.as_deref().is_some_and(|s| s.contains("url("))
                || e.extra(makepad_web_css::PropId::ClipPath).is_some_and(|s| s != "none")
        })
        || bs.mask().is_some()
        || bs.fx.isolation == Isolation::Isolate
        || bs.fx.mix_blend_mode != BlendMode::Normal
}

/// An out-of-flow descendant may paint directly under its containing block.
/// Record actual children of perspective and preserve-3d boxes before reparenting.
#[derive(Default)]
pub(crate) struct ContextChildren(Vec<(LayoutNodeId, FastSet<LayoutNodeId>)>);

impl ContextChildren {
    pub fn record(&mut self, id: LayoutNodeId, children: &[LayoutInputNode]) {
        fn collect(children: &[LayoutInputNode], ids: &mut FastSet<LayoutNodeId>) {
            for child in children {
                let LayoutInputNode::Element { id, style, children, .. } = child else { continue };
                match style.box_style.display {
                    Display::Contents => collect(children, ids),
                    Display::None => (),
                    _ => { ids.insert(*id); }
                }
            }
        }
        let mut ids = FastSet::default();
        collect(children, &mut ids);
        self.0.push((id, ids));
    }

    pub fn attach(self, tree: &mut PaintableTree) {
        for (id, children) in self.0 {
            if let Some(i) = tree.index_of(id) {
                tree.nodes[i].edit_rare(|r| r.context_children = Some(Arc::new(children)));
            }
        }
    }
}

/// The box whose 3D context and `perspective` reach `n`: its paint parent, past anonymous boxes
/// (table wrappers, rows, anonymous blocks), which have no style of their own to flatten it.
pub fn context_parent(tree: &PaintableTree, n: &PaintNode) -> Option<usize> {
    let mut p = n.parent?;
    while tree.nodes[p].id.is_none() {
        p = tree.nodes[p].parent?;
    }
    if let Some(children) = tree.nodes[p].rare.as_ref().and_then(|r| r.context_children.as_ref()) {
        if !children.contains(&n.id?) { return None; }
    }
    Some(p)
}


/// Map a box plane to the viewport. Project onto its parent's plane only at
/// the end of a rendering context. Keep w until the final perspective divide.
pub(crate) fn client_matrix(tree: &PaintableTree, index: usize) -> Mat4 {
    let mut m = IDENTITY4;
    let mut cur = Some(index);
    let mut fixed = false;
    while let Some(i) = cur {
        let n = &tree.nodes[i];
        if i != index && i != 0 {
            let scroll = n.effective_scroll_offset();
            m = mul4(&translate(-f64::from(scroll.x), -f64::from(scroll.y)), &m);
        }
        if let Some(t) = node_transform_4x4(n) { m = mul4(&t, &m); }
        let sticky = tree.sticky_offset(i);
        m = mul4(&translate(f64::from(sticky.x), f64::from(sticky.y)), &m);
        let mut preserve = false;
        // Anonymous wrappers do not introduce a new rendering context. Apply
        // perspective only once, on the wrapped box, in document coordinates.
        if n.id.is_none() {
            preserve = true;
        } else if let Some(parent) = context_parent(tree, n).map(|p| &tree.nodes[p]).filter(|p| p.content != PaintContent::Inline) {
            let bs = &parent.style.box_style;
            if let Some(d) = bs.perspective() {
                m = mul4(&perspective_matrix(d, perspective_origin(parent)), &m);
            }
            preserve = bs.transform_style_preserve_3d() && !forces_flat_grouping(bs);
        }
        if !preserve {
            for col in m.chunks_exact_mut(4) { col[2] = 0.0; }
        }
        fixed |= tree.is_viewport_fixed(i);
        cur = n.parent;
    }
    if !fixed {
        m = mul4(&translate(-f64::from(tree.viewport_scroll.x), -f64::from(tree.viewport_scroll.y)), &m);
    }
    m
}
