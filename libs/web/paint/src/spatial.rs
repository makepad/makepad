#![forbid(unsafe_code)]
//! Spatial acceleration for `PaintableTree`: precomputed stacking order,
//! conservative visual subtree bounds, and 1D Y-interval BVHs.

use crate::effects::{filtered_bounds, node_paint_transform};
use crate::painter::overflow_clip;
use crate::software::transform_3d::{plane_matrix, projected_bounds, role, Role3d};
use crate::stacking::{
    compute_paint_order, is_context, is_flex_or_grid, is_float, is_hoisted, is_viewport_fixed, stack_key, z_of,
};
use makepad_web_css::{ComputedStyle, Display, Position, PropId, Visibility};
use makepad_web_layout::{LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{Point, Rect};
use makepad_web_css::FastMap;

#[path = "spatial_bvh.rs"]
mod bvh;
pub(crate) use bvh::{Bounds, IntervalBvh};
use bvh::BVH_THRESHOLD;

pub(crate) const FLAG_FIXED: u8 = 1 << 0;
pub(crate) const FLAG_STICKY: u8 = 1 << 1;
pub(crate) const FLAG_FIXED_BG: u8 = 1 << 2;
pub(crate) const FLAG_FIXED_SUBTREE: u8 = 1 << 3;
pub(crate) const FLAG_STICKY_SUBTREE: u8 = 1 << 4;
pub(crate) const FLAG_FIXED_BG_SUBTREE: u8 = 1 << 5;
pub(crate) const FLAG_FLOAT_SUBTREE: u8 = 1 << 6;
pub(crate) const FLAG_SCROLL_SUBTREE: u8 = 1 << 7;
const SUBTREE_FLAGS: u8 = FLAG_FIXED_SUBTREE | FLAG_STICKY_SUBTREE | FLAG_FIXED_BG_SUBTREE
    | FLAG_FLOAT_SUBTREE | FLAG_SCROLL_SUBTREE;

/// Precomputed hoisted children of a stacking context in exact z + paint order.
#[derive(Clone, Debug)]
pub(crate) struct StackingEntry {
    pub hoisted: Vec<usize>,
    /// Conservative bounds of each hoisted entry in this stacking context's coordinate space.
    pub hoisted_bounds: Vec<Bounds>,
    /// Index where non-negative z-index entries begin (`hoisted[..split]` have `z < 0`).
    pub split: usize,
    pub hoisted_blends: bool,
    pub neg_bvh: Option<IntervalBvh>,
    pub pos_bvh: Option<IntervalBvh>,
}

/// Cached spatial and stacking acceleration structure for a `PaintableTree`.
/// Built once after layout in O(N), then reused across scroll frames and hit tests.
#[derive(Clone, Debug)]
pub struct PaintIndex {
    pub(crate) node_count: usize,
    pub(crate) reparented: FastMap<usize, Vec<usize>>,
    pub(crate) backdrop_descendant: Vec<bool>,
    pub(crate) flags: Vec<u8>,
    pub(crate) own_bounds: Vec<Bounds>,
    pub(crate) subtree_bounds: Vec<Bounds>,
    pub(crate) child_bvh: FastMap<usize, IntervalBvh>,
    pub(crate) line_bvh: FastMap<usize, IntervalBvh>,
    pub(crate) flex_order: FastMap<usize, Vec<usize>>,
    pub(crate) stacking: FastMap<usize, StackingEntry>,
    pub has_any_fixed: bool,
    pub has_any_sticky: bool,
    pub has_any_fixed_bg: bool,
    pub has_any_inner_scroll: bool,
    /// Only planes need a role. A patch can add or remove one without touching other scenes.
    pub(crate) planes: FastMap<usize, Role3d>,
}

pub(crate) fn node_clips_overflow(i: usize, n: &PaintNode) -> bool {
    i != 0
        && crate::painter_box::clips_contents(&n.style.box_style)
        && !matches!(n.content, PaintContent::Form(_) | PaintContent::Inline)
        && !matches!(
            n.style.box_style.display,
            Display::TableRow
                | Display::TableRowGroup
                | Display::TableHeaderGroup
                | Display::TableFooterGroup
                | Display::TableColumn
                | Display::TableColumnGroup
        )
}

pub(crate) fn has_fixed_bg(n: &PaintNode) -> bool {
    let bs = &n.style.box_style;
    bs.has_background_image()
        && bs
            .ext
            .as_deref()
            .and_then(|e| e.extra(PropId::BackgroundAttachment))
            .is_some_and(|raw| raw.contains("fixed"))
}

fn text_shadow_reach(style: &ComputedStyle) -> (f32, f32, f32, f32) {
    let (mut l, mut t, mut r, mut b) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for s in style.inherited.text_shadow.iter() {
        let blur = s.blur.max(0.0) * 1.5 + 1.0;
        l = l.min(s.x - blur);
        t = t.min(s.y - blur);
        r = r.max(s.x + blur);
        b = b.max(s.y + blur);
    }
    (l, t, r, b)
}

/// A box's clip-path or legacy clip in its local layout coordinates.
pub fn clip_bounds(tree: &PaintableTree, i: usize) -> Option<Rect> {
    use makepad_web_types::{ClipShape, DisplayItem};
    let node = &tree.nodes[i];
    if !crate::software::svg_defs_bridge::has_clip(&node.style.box_style) { return None; }
    match crate::effects::node_clip_item(tree, i, node.border_box)? {
        DisplayItem::PushClip { rect, .. } => Some(rect),
        DisplayItem::PushClipShape(shape) => Some(match &*shape {
            ClipShape::Ellipse { center, radii } =>
                Rect::new(center.x - radii.width, center.y - radii.height, 2. * radii.width, 2. * radii.height),
            ClipShape::Polygon { points, .. } => crate::corner_shape::bounds_of(points),
        }),
        _ => None,
    }
}

/// Ink in viewport coordinates, in paint order. Built once per visibility
/// update, with the same vertical interval index as a stacking context.
pub struct OcclusionIndex {
    start: Vec<Option<usize>>,
    ink: Vec<(usize, Rect)>,
    bvh: Option<IntervalBvh>,
}

impl OcclusionIndex {
    pub fn new(tree: &PaintableTree, mut viewport: impl FnMut(usize, Rect) -> Option<Rect>,
        svg: impl FnMut(usize) -> Vec<Rect>) -> Self {
        let mut start = vec![None; tree.nodes.len()];
        let mut ink = Vec::new();
        visit_paint_fragments(tree, svg, |i, local| {
            start[i].get_or_insert(ink.len());
            if let Some(r) = local.and_then(|r| viewport(i, r)).filter(|r| r.width > 0. && r.height > 0.) {
                ink.push((i, r));
            }
        });
        let bvh = if ink.len() < BVH_THRESHOLD { None } else {
            IntervalBvh::build(&ink.iter().map(|(_, r)| (r.y, r.bottom())).collect::<Vec<_>>())
        };
        Self { start, ink, bvh }
    }

    /// A target's own descendants cannot occlude it.
    pub fn unoccluded(&self, tree: &PaintableTree, target: usize, rect: Rect,
        viewport: impl Fn(usize) -> crate::Mat4) -> bool {
        let Some(start) = self.start[target] else { return false };
        let plane = |i: usize| {
            let mut plane = None;
            for k in std::iter::successors(Some(i), |&k| tree.nodes[k].parent) {
                let kind = role(tree, k);
                if kind.plane { plane.get_or_insert(k); }
                if kind.scene_root { return Some((k, plane?)); }
            }
            None
        };
        let target_plane = plane(target);
        let covers = |at: usize| {
            let (i, r) = self.ink[at];
            if !r.intersects(rect) || at < start && target_plane.is_none() { return false; }
            if std::iter::successors(Some(i), |&k| tree.nodes[k].parent).any(|k| k == target) { return false; }
            let Some((scene, a)) = target_plane else { return at >= start };
            let Some((_, b)) = plane(i).filter(|&(s, p)| s == scene && p != a) else { return at >= start };
            // Inside a shared 3D rendering context the foremost plane can
            // change across the overlap. Equal depths keep paint order.
            let depth = |k: usize| {
                let m = plane_matrix(tree, k);
                let v = viewport(k);
                move |pt| {
                    let (p, _) = crate::unproject(&v, pt)?;
                    let row = |j: usize| m[j] * f64::from(p.x) + m[j + 4] * f64::from(p.y) + m[j + 12];
                    (row(3) > 0.).then(|| row(2) / row(3))
                }
            };
            let (own, other) = (depth(a), depth(b));
            let (x, y) = (rect.x.max(r.x), rect.y.max(r.y));
            let (right, bottom) = (rect.right().min(r.right()), rect.bottom().min(r.bottom()));
            [(x,y), (x,bottom), (right,y), (right,bottom)].iter().any(|&(x,y)| {
                let p = Point::new(x, y);
                own(p).zip(other(p)).is_some_and(|(z,w)| w > z || w == z && at >= start)
            })
        };
        let Some(bvh) = &self.bvh else { return !(0..self.ink.len()).any(covers) };
        let mut clear = true;
        bvh.visit_y(rect.y, rect.bottom(), |at| clear = clear && !covers(at));
        clear
    }
}

/// Even a transparent target needs a position in the order. Separate
/// fragments keep the gaps between shadows and boxes visible.
fn visit_paint_fragments(tree: &PaintableTree, mut svg: impl FnMut(usize) -> Vec<Rect>,
    mut visit: impl FnMut(usize, Option<Rect>)) {
    use crate::stacking::{build_ops, Op};
    for op in build_ops(tree) {
        let (i, rect) = match op {
            Op::Decor(i) => (i, tree.nodes[i].border_box),
            Op::InlineDecor { block, line, item } => {
                let LineItem::InlineBox { node, rect } = &tree.nodes[block].lines[line].items[item] else { continue };
                (*node, *rect)
            }
            Op::Text { block, line, item } => {
                let LineItem::Text(t) = &tree.nodes[block].lines[line].items[item] else { continue };
                let style = &tree.nodes[t.owner].style;
                if style.inherited.visibility != Visibility::Visible { continue; }
                if t.color.a != 0 { visit(t.owner, Some(t.rect)); }
                for s in style.inherited.text_shadow.iter().filter(|s| s.color.unwrap_or(t.color).a != 0) {
                    let mut r = crate::corner_shape::grow(t.rect, s.blur * 1.5);
                    r.x += s.x;
                    r.y += s.y;
                    visit(t.owner, Some(r));
                }
                continue;
            }
            Op::Content(i) => {
                let n = &tree.nodes[i];
                // Inline SVG applies visibility to individual shapes. A visible
                // descendant can still paint in a hidden SVG viewport.
                if matches!(n.content, PaintContent::Svg(handle) if handle.0 & (1 << 63) != 0) {
                    for r in svg(i) { visit(i, Some(r)); }
                } else if n.style.inherited.visibility == Visibility::Visible {
                    visit(i, Some(n.content_box));
                }
                continue;
            }
            _ => continue,
        };
        let n = &tree.nodes[i];
        if n.style.inherited.visibility != Visibility::Visible { continue; }
        let bs = &n.style.box_style;
        let painted = bs.paint.background_color.a != 0 || bs.has_background_image() || bs.has_border();
        let border = crate::border_shape::Shaped::of(&n.style, rect, n.content_rect()).map_or(rect, |s| s.border_bounds());
        visit(i, painted.then_some(border));
        for s in bs.paint.box_shadow.iter().filter(|s| !s.inset && s.color.a != 0) {
            let mut r = crate::corner_shape::grow(border, s.spread + s.blur * 1.5);
            r.x += s.offset_x;
            r.y += s.offset_y;
            visit(i, Some(r));
        }
        for edge in n.column_rules().iter().chain(n.collapsed_edges()) {
            visit(i, Some(edge.rect));
        }
        if let Some((_, rect)) = crate::painter::first_line_bg_rect(tree, i) {
            visit(i, Some(rect));
        }
    }
}

fn text_run_bounds(tree: &PaintableTree, t: &makepad_web_layout::TextFragment) -> Bounds {
    let em = tree.fragment_font(t).size_px.max(1.0);
    let mut b = Bounds::from_rect(Rect::new(
        t.rect.x - em,
        t.rect.y - em,
        t.rect.width + em * 2.0,
        t.rect.height.max(em) + em * 2.0,
    ));
    let (sl, st, sr, sb) = text_shadow_reach(&tree.nodes[t.owner].style);
    if sl != 0.0 || st != 0.0 || sr != 0.0 || sb != 0.0 {
        b = Bounds { x0: b.x0 + sl, y0: b.y0 + st, x1: b.x1 + sr, y1: b.y1 + sb };
    }
    if t.decoration.underline || t.decoration.overline || t.decoration.line_through {
        let auto = (em / 16.0).max(1.0);
        let thick = t.decoration.thickness.unwrap_or(auto).max(0.0);
        let off = t.decoration.underline_offset.unwrap_or(auto);
        b.y0 = b.y0.min(t.rect.y + off.min(0.0) - thick * 3.0);
        b.y1 = b.y1.max(t.rect.bottom() + off.max(0.0) + thick * 4.0);
    }
    b
}

fn inline_box_bounds(n: &PaintNode, rect: Rect) -> Bounds {
    let bs = &n.style.box_style;
    let mut b = Bounds::from_rect(rect);
    for s in &bs.paint.box_shadow {
        if !s.inset {
            let reach = s.spread.max(0.0) + s.blur.max(0.0) * 1.5 + 2.0;
            b = b.union(Bounds::from_rect(Rect::new(rect.x + s.offset_x - reach, rect.y + s.offset_y - reach,
                rect.width + reach * 2.0, rect.height + reach * 2.0)));
        }
    }
    if crate::background::has_outline(&n.style) {
        b = b.union(Bounds::from_rect(rect).expand((bs.paint.outline_offset + bs.paint.outline_width).max(0.0) + 1.0));
    }
    b
}

fn compute_own_bounds(tree: &PaintableTree, i: usize) -> Bounds {
    let n = &tree.nodes[i];
    let bs = &n.style.box_style;
    let mut b = if n.border_box.width > 0.0 || n.border_box.height > 0.0 {
        Bounds::from_rect(n.border_box)
    } else {
        Bounds::EMPTY
    };
    for s in &bs.paint.box_shadow {
        if !s.inset {
            let reach = s.spread.max(0.0) + s.blur.max(0.0) * 1.5 + 2.0;
            let sr = Rect::new(
                n.border_box.x + s.offset_x - reach,
                n.border_box.y + s.offset_y - reach,
                n.border_box.width + reach * 2.0,
                n.border_box.height + reach * 2.0,
            );
            b = b.union(Bounds::from_rect(sr));
        }
    }
    if crate::background::has_outline(&n.style) {
        let outset = (bs.paint.outline_offset + bs.paint.outline_width).max(0.0) + 1.0;
        let or = Rect::new(
            n.border_box.x - outset,
            n.border_box.y - outset,
            n.border_box.width + outset * 2.0,
            n.border_box.height + outset * 2.0,
        );
        b = b.union(Bounds::from_rect(or));
    }
    if let Some(area) = crate::border_image::area(&n.style, n.border_box) {
        b = b.union(Bounds::from_rect(area));
    }
    if let Some(m) = n.marker() {
        b = b.union(text_run_bounds(tree, m));
    }
    for edge in n.collapsed_edges() {
        b = b.union(Bounds::from_rect(edge.rect).expand(2.0));
    }
    if let Some(rect) = n.marker_rect() {
        if rect.width > 0.0 && rect.height > 0.0 {
            b = b.union(Bounds::from_rect(rect));
        }
    }
    for edge in n.column_rules() {
        b = b.union(Bounds::from_rect(edge.rect).expand(2.0));
    }
    if let Some((_, rect)) = crate::painter::first_line_bg_rect(tree, i) {
        b = b.union(Bounds::from_rect(rect));
    }
    for line in &n.lines {
        b = b.union(Bounds::from_rect(line.rect));
        for item in &line.items {
            match item {
                LineItem::Text(t) => b = b.union(text_run_bounds(tree, t)),
                LineItem::InlineBox { node, rect } => b = b.union(inline_box_bounds(&tree.nodes[*node], *rect)),
                LineItem::Atomic { .. } => {}
            }
        }
    }
    b
}

/// The scroll container a sticky box's parent chain reaches first, and the sticky boxes on
/// the way there (or to a viewport-fixed box, or the root), innermost first.
fn sticky_ancestors(tree: &PaintableTree, i: usize) -> (Option<usize>, Vec<usize>) {
    let mut sticky = Vec::new();
    let mut anc = tree.nodes[i].parent;
    while let Some(a) = anc {
        let an = &tree.nodes[a];
        let bs = &an.style.box_style;
        if a != 0 && bs.is_scroll_container() {
            return (Some(a), sticky);
        }
        if is_viewport_fixed(tree, a) {
            break;
        }
        if bs.position == Position::Sticky && an.parent.is_some() {
            sticky.push(a);
        }
        anc = an.parent;
    }
    (None, sticky)
}

/// Conservative containing-block travel box for a `position: sticky` node under `scrollport`.
fn sticky_travel_containing(tree: &PaintableTree, i: usize, scrollport: Option<usize>) -> Option<Rect> {
    let n = &tree.nodes[i];
    let mut parent = n.parent?;
    while (tree.nodes[parent].id.is_none() || tree.nodes[parent].is_ib_wrapper())
        && tree.nodes[parent].content == PaintContent::Box
        && tree.nodes[parent].style.box_style.display == Display::Block
        && matches!(
            tree.nodes[parent].style.box_style.position,
            Position::Static | Position::Relative | Position::Sticky
        )
    {
        let Some(p) = tree.nodes[parent].parent else { break };
        parent = p;
    }
    let table = match n.style.box_style.display {
        Display::TableCell
        | Display::TableRow
        | Display::TableRowGroup
        | Display::TableHeaderGroup
        | Display::TableFooterGroup => std::iter::successors(Some(parent), |&a| tree.nodes[a].parent)
            .find(|&a| matches!(tree.nodes[a].style.box_style.display, Display::Table | Display::InlineTable)),
        _ => None,
    };
    if let Some(t) = table {
        return Some(tree.nodes[t].border_box);
    }
    let cb = &tree.nodes[parent];
    if Some(parent) == scrollport {
        let u = Bounds::from_rect(cb.content_box).union(Bounds::from_rect(cb.overflow_rect));
        Some(u.to_rect())
    } else {
        Some(cb.content_box)
    }
}

/// How far the sticky box `i` can move from its natural position, as the least and greatest
/// offsets, given the range `carried` of the sticky boxes around it: a box that shares its
/// containing block with one of them is held in that block shifted back by their offsets.
fn sticky_travel(tree: &PaintableTree, i: usize, scrollport: Option<usize>, carried: (Point, Point)) -> Option<(Point, Point)> {
    let containing = sticky_travel_containing(tree, i, scrollport)?;
    let b = tree.nodes[i].border_box;
    let lo = Point::new((containing.x - b.x).min(0.0) - carried.1.x, (containing.y - b.y).min(0.0) - carried.1.y);
    let hi = Point::new((containing.right() - b.right()).max(0.0) - carried.0.x,
        (containing.bottom() - b.bottom()).max(0.0) - carried.0.y);
    Some((lo, hi))
}

fn expand_sticky_bounds(tree: &PaintableTree, i: usize, b: Bounds) -> Bounds {
    let (scrollport, around) = sticky_ancestors(tree, i);
    // Outermost first, so each box's range includes those of the boxes around it.
    let mut carried = (Point::ZERO, Point::ZERO);
    for &a in around.iter().rev() {
        let Some((lo, hi)) = sticky_travel(tree, a, scrollport, carried) else { return Bounds::UNBOUNDED };
        carried = (Point::new(carried.0.x + lo.x, carried.0.y + lo.y), Point::new(carried.1.x + hi.x, carried.1.y + hi.y));
    }
    let Some((lo, hi)) = sticky_travel(tree, i, scrollport, carried) else { return Bounds::UNBOUNDED };
    let b = if b.is_empty() { Bounds::from_rect(tree.nodes[i].border_box) } else { b };
    Bounds { x0: b.x0 + lo.x, y0: b.y0 + lo.y, x1: b.x1 + hi.x, y1: b.y1 + hi.y }
}

fn collect_hoisted_child(tree: &PaintableTree, c: usize, out: &mut Vec<usize>) {
    if tree.nodes[c].stacking_parent().is_some() { return; }
    // A sticky inline inside an effect box paints in that box's group.
    if is_hoisted(tree, c) && !crate::inline_tree::in_effect_group(tree, c) { out.push(c); }
    if !is_context(tree, c) { collect_hoisted(tree, c, out); }
}

pub(crate) fn collect_hoisted(tree: &PaintableTree, i: usize, out: &mut Vec<usize>) {
    for &c in &tree.nodes[i].children { collect_hoisted_child(tree, c, out); }
}

/// Bounds of hoisted box `c` as seen by its enclosing stacking context `sc`,
/// accounting for any intermediate scroll container clipping `c`.
fn hoisted_bounds_in_sc(tree: &PaintableTree, sc: usize, c: usize, subtree_bounds: &[Bounds], flags: &[u8]) -> Bounds {
    if (flags[c] & FLAG_FIXED_SUBTREE) != 0 {
        return Bounds::UNBOUNDED;
    }
    let mut b = subtree_bounds[c];
    let mut cur = c;
    while let Some(a) = tree.nodes[cur].parent {
        if a == sc {
            break;
        }
        if tree.nodes[cur].stacking_parent() == Some(sc) {
            break;
        }
        let an = &tree.nodes[a];
        if node_clips_overflow(a, an) {
            let clip = Bounds::from_rect(overflow_clip(an).0);
            if an.style.box_style.is_scroll_container() {
                // Scrolled descendants can move anywhere inside the scroll container's padding box.
                b = clip;
            } else {
                b = b.intersect(clip);
            }
        }
        cur = a;
    }
    b
}

fn compute_subtree_bounds(tree: &PaintableTree, i: usize, own: &[Bounds], subtree: &[Bounds],
    flags: &[u8], reparented: &FastMap<usize, Vec<usize>>, planes: &FastMap<usize, Role3d>) -> Bounds {
    let n = &tree.nodes[i];
    let bs = &n.style.box_style;
    let plane = planes.contains_key(&i);
    let mut scene = Bounds::EMPTY;
    let mut include = |local: &mut Bounds, c: usize| {
        // The child's matrix already includes all the planes back to the scene
        // root. Only flattened children take this box's projection again.
        if plane && planes.get(&c).is_some_and(|r| !r.scene_root) {
            scene = scene.union(subtree[c]);
        } else {
            *local = local.union(subtree[c]);
            // Anonymous wrappers can hold both flat ink and a plane of the scene.
            if plane && tree.nodes[c].id.is_none() {
                scene = scene.union(subtree[c]);
            }
        }
    };
    let mut children = Bounds::EMPTY;
    for &c in &n.children {
        if tree.nodes[c].stacking_parent().is_none() {
            include(&mut children, c);
        }
    }
    if node_clips_overflow(i, n) {
        let clip = Bounds::from_rect(overflow_clip(n).0);
        children = if bs.is_scroll_container() && !children.is_empty() { clip } else { children.intersect(clip) };
    }
    let mut b = own[i].union(children);
    if let Some(reps) = reparented.get(&i) {
        for &c in reps {
            include(&mut b, c);
        }
    }
    if crate::software::svg_defs_bridge::svg_filter(bs).is_some() {
        // A user-space SVG filter region or flood can paint beyond even an empty box.
        b = Bounds::UNBOUNDED;
    } else if !bs.fx.filter.is_empty() && !b.is_empty() {
        b = Bounds::from_rect(filtered_bounds(b.to_rect(), &bs.fx.filter)).expand(1.0);
    }
    if plane {
        // A scrolling parent's perspective origin can change between index builds.
        if makepad_web_layout::transform_3d::context_parent(tree, n).is_some_and(|p| {
            let parent = &tree.nodes[p].style.box_style;
            parent.is_scroll_container() && parent.perspective().is_some()
        }) {
            return Bounds::UNBOUNDED;
        }
        if !b.is_empty() {
            let m = plane_matrix(tree, i);
            // Hit testing uses the original matrix, display items its f32 representation.
            let project = |m| projected_bounds(&m, b.to_rect()).map_or(Bounds::UNBOUNDED, Bounds::from_rect);
            b = project(m).union(project(m.map(|v| f64::from(v as f32)))).expand(1.0);
        }
        b = b.union(scene);
    } else if let Some(m) = node_paint_transform(n) {
        b = b.map_affine(m);
    }
    if flags[i] & FLAG_STICKY != 0 {
        b = expand_sticky_bounds(tree, i, b);
    }
    // An anchored box goes wherever its anchor scrolls after the index is built.
    if flags[i] & FLAG_FIXED != 0 || crate::anchor_scroll::is_anchored(n) { Bounds::UNBOUNDED } else { b }
}

fn build_line_bvh(tree: &PaintableTree, i: usize, subtree: &[Bounds], flags: &[u8]) -> Option<IntervalBvh> {
    let lines = &tree.nodes[i].lines;
    if lines.len() < BVH_THRESHOLD {
        return None;
    }
    let ranges: Vec<_> = lines.iter().map(|line| {
        let mut b = Bounds::from_rect(line.rect);
        for item in &line.items {
            let ink = match item {
                LineItem::Text(t) => text_run_bounds(tree, t),
                LineItem::InlineBox { node, rect } => inline_box_bounds(&tree.nodes[*node], *rect),
                LineItem::Atomic { node } if flags[*node] & FLAG_FIXED_SUBTREE != 0 => {
                    return (f32::NEG_INFINITY, f32::INFINITY);
                }
                LineItem::Atomic { node } => subtree[*node],
            };
            b = b.union(ink);
        }
        (b.y0, b.y1)
    }).collect();
    IntervalBvh::build(&ranges)
}

fn child_y_range(tree: &PaintableTree, subtree: &[Bounds], flags: &[u8], c: usize) -> (f32, f32) {
    if tree.nodes[c].stacking_parent().is_some() {
        (f32::INFINITY, f32::NEG_INFINITY)
    } else if flags[c] & FLAG_FIXED_SUBTREE != 0 {
        (f32::NEG_INFINITY, f32::INFINITY)
    } else {
        (subtree[c].y0, subtree[c].y1)
    }
}

fn build_child_bvh(tree: &PaintableTree, i: usize, subtree: &[Bounds], flags: &[u8],
    ranges: &mut Vec<(f32, f32)>) -> Option<IntervalBvh> {
    let children = &tree.nodes[i].children;
    if children.len() < BVH_THRESHOLD {
        return None;
    }
    ranges.clear();
    ranges.extend(children.iter().map(|&c| child_y_range(tree, subtree, flags, c)));
    IntervalBvh::build(ranges)
}

fn bounds_eq(a: Bounds, b: Bounds) -> bool {
    (a.is_empty() && b.is_empty())
        || (a.x0.to_bits() == b.x0.to_bits() && a.y0.to_bits() == b.y0.to_bits()
            && a.x1.to_bits() == b.x1.to_bits() && a.y1.to_bits() == b.y1.to_bits())
}

fn replace_bvh(map: &mut FastMap<usize, IntervalBvh>, i: usize, rebuilt: Option<IntervalBvh>) {
    if let Some(bvh) = rebuilt {
        map.insert(i, bvh);
    } else {
        map.remove(&i);
    }
}

fn owning_stacking_context(tree: &PaintableTree, mut cur: usize) -> Option<usize> {
    loop {
        if let Some(sc) = tree.nodes[cur].stacking_parent() { return Some(sc); }
        let parent = tree.nodes[cur].parent?;
        if is_context(tree, parent) { return Some(parent); }
        cur = parent;
    }
}

fn node_flags(tree: &PaintableTree, i: usize) -> u8 {
    let n = &tree.nodes[i];
    let bs = &n.style.box_style;
    let mut f = 0u8;
    if i != 0 && is_viewport_fixed(tree, i) {
        f |= FLAG_FIXED | FLAG_FIXED_SUBTREE;
    }
    if bs.position == Position::Sticky {
        f |= FLAG_STICKY | FLAG_STICKY_SUBTREE;
    }
    if has_fixed_bg(n) {
        f |= FLAG_FIXED_BG | FLAG_FIXED_BG_SUBTREE;
    }
    if is_float(tree, i) {
        f |= FLAG_FLOAT_SUBTREE;
    }
    if i != 0 && bs.is_scroll_container() {
        f |= FLAG_SCROLL_SUBTREE;
    }
    f
}

fn ordered_items(tree: &PaintableTree, n: &PaintNode) -> Option<Vec<usize>> {
    if !is_flex_or_grid(n.style.box_style.display)
        || !n.children.iter().any(|&c| tree.nodes[c].style.box_style.pos.order != 0)
    { return None; }
    let mut items: Vec<_> = n.children.iter().copied()
        .filter(|&c| tree.nodes[c].content != PaintContent::Inline && !is_hoisted(tree, c)).collect();
    // Hoisted flex items also use order as a z-index tie breaker. Keep
    // this container represented even when every ordered item is hoisted.
    items.sort_by_key(|&c| (tree.nodes[c].style.box_style.pos.order, tree.nodes[c].tree_order));
    Some(items)
}

fn stacking_entry(tree: &PaintableTree, i: usize, mut hoisted: Vec<usize>, order: &[u32],
    subtree: &[Bounds], flags: &[u8]) -> StackingEntry {
    hoisted.sort_by_key(|&c| (stack_key(tree, c), if order.is_empty() { tree.nodes[c].tree_order } else { order[c] }));
    let split = hoisted.iter().position(|&c| z_of(tree, c) >= 0).unwrap_or(hoisted.len());
    let hoisted_blends = hoisted
        .iter()
        .any(|&c| tree.nodes[c].style.box_style.fx.mix_blend_mode != makepad_web_types::BlendMode::Normal);
    let mut hoisted_bounds = Vec::with_capacity(hoisted.len());
    for &c in &hoisted {
        hoisted_bounds.push(hoisted_bounds_in_sc(tree, i, c, subtree, flags));
    }
    let neg_bvh = if split >= BVH_THRESHOLD {
        let r: Vec<(f32, f32)> = hoisted_bounds[..split].iter().map(|b| (b.y0, b.y1)).collect();
        IntervalBvh::build(&r)
    } else {
        None
    };
    let pos_bvh = if hoisted.len() - split >= BVH_THRESHOLD {
        let r: Vec<(f32, f32)> = hoisted_bounds[split..].iter().map(|b| (b.y0, b.y1)).collect();
        IntervalBvh::build(&r)
    } else {
        None
    };
    StackingEntry { hoisted, hoisted_bounds, split, hoisted_blends, neg_bvh, pos_bvh }
}

impl PaintIndex {
    /// Regroup the existing z-ordered children after opacity alone created or
    /// removed stacking contexts. Only the changed boxes and their enclosing
    /// contexts can gain or lose members. No visual bounds moved.
    pub fn restack_opacity(&mut self, tree: &PaintableTree, changed: &[usize]) -> bool {
        if self.node_count != tree.nodes.len() || !self.reparented.is_empty() || !self.planes.is_empty() {
            return false;
        }
        let mut contexts = Vec::new();
        let mut reordered = Vec::new();
        for &i in changed {
            let Some(n) = tree.nodes.get(i) else { return false };
            if n.content == PaintContent::Inline || n.fragment_count > 1 || n.style.box_style.transform_style_preserve_3d() {
                return false;
            }
            if i == 0 { continue; }
            let Some(sc) = owning_stacking_context(tree, i) else { return false };
            contexts.extend([i, sc]);
            if let Some(p) = n.parent.filter(|p| self.flex_order.contains_key(p)) {
                reordered.push(p);
            }
        }
        contexts.sort_unstable();
        contexts.dedup();
        // A newly nested context can hide an old owner. That owner is
        // reached from the outermost changed box on the same path.
        let mut members = changed.to_vec();
        for sc in &contexts {
            if let Some(entry) = self.stacking.get(sc) { members.extend_from_slice(&entry.hoisted); }
        }
        members.sort_unstable();
        members.dedup();
        let mut groups = FastMap::<usize, Vec<usize>>::default();
        for i in members {
            if i == 0 || !is_hoisted(tree, i) { continue; }
            let Some(sc) = owning_stacking_context(tree, i) else { return false };
            if contexts.binary_search(&sc).is_err() { return false; }
            groups.entry(sc).or_default().push(i);
        }
        reordered.sort_unstable();
        reordered.dedup();
        for p in reordered {
            if let Some(items) = ordered_items(tree, &tree.nodes[p]) { self.flex_order.insert(p, items); }
        }
        for sc in contexts { self.stacking.remove(&sc); }
        let order = if self.flex_order.is_empty() { Vec::new() } else { compute_paint_order(tree) };
        for (sc, items) in groups {
            self.stacking.insert(sc, stacking_entry(tree, sc, items, &order, &self.subtree_bounds, &self.flags));
        }
        true
    }

    /// One edit of a parent's children, replacing complete subtrees stored
    /// at the end of the arena. All slots below `tail` still refer to the
    /// same boxes. The retained children in `moved` changed coordinates
    /// only. A link to another stacking parent needs the general build.
    /// Returns false without modifying the index if that is necessary.
    pub fn refresh_tail(&mut self, tree: &PaintableTree, parent: usize, tail: usize, moved: &[usize]) -> bool {
        let len = tree.nodes.len();
        if parent >= tail || tail > len || tail > self.node_count || !self.reparented.is_empty()
            || tree.nodes[tail..].iter().any(|n| n.stacking_parent().is_some()
                || !n.parent.is_some_and(|p| p == parent || p >= tail))
            || moved.iter().any(|&i| i >= tail || tree.nodes[i].parent != Some(parent))
        { return false; }
        let Some(sc) = (if is_context(tree, parent) { Some(parent) } else { owning_stacking_context(tree, parent) })
            else { return false };
        let mut shifted = moved.to_vec();
        let mut at = 0;
        while at < shifted.len() {
            shifted.extend_from_slice(&tree.nodes[shifted[at]].children);
            at += 1;
        }
        for i in tail..self.node_count {
            self.line_bvh.remove(&i);
            self.child_bvh.remove(&i);
            self.flex_order.remove(&i);
            self.stacking.remove(&i);
            self.planes.remove(&i);
        }
        self.node_count = len;
        self.own_bounds.resize(len, Bounds::EMPTY);
        self.subtree_bounds.resize(len, Bounds::EMPTY);
        self.backdrop_descendant.resize(len, false);
        self.flags.resize(len, 0);
        let mut ranges = Vec::new();
        let path = std::iter::successors(Some(parent), |&i| tree.nodes[i].parent);
        // A taller containing block can extend a stationary sticky
        // sibling's travel. Follow just the paths to those boxes.
        let mut sticky = Vec::new();
        if self.has_any_sticky {
            let mut branch = None;
            for i in path.clone() {
                sticky.extend(tree.nodes[i].children.iter().copied()
                    .filter(|&c| c < tail && Some(c) != branch && self.flags[c] & FLAG_STICKY_SUBTREE != 0));
                branch = Some(i);
            }
            let mut at = 0;
            while at < sticky.len() {
                sticky.extend(tree.nodes[sticky[at]].children.iter().copied()
                    .filter(|&c| self.flags[c] & FLAG_STICKY_SUBTREE != 0));
                at += 1;
            }
        }
        let mut dirty_hoisted = Vec::new();
        for i in (tail..len).rev().chain(shifted.into_iter().rev()).chain(sticky.into_iter().rev()).chain(path) {
            let n = &tree.nodes[i];
            if i >= tail {
                let r = role(tree, i);
                if r.plane && !std::iter::successors(n.parent, |&p| tree.nodes[p].parent)
                    .any(|p| crate::skips_node_contents(&tree.nodes[p]))
                { self.planes.insert(i, r); }
            } else if is_hoisted(tree, i) {
                dirty_hoisted.push(i);
            }
            if i >= tail || i == parent {
                self.flex_order.remove(&i);
                if let Some(items) = ordered_items(tree, n) { self.flex_order.insert(i, items); }
            }
            if i >= tail || i <= parent {
                let mut flags = node_flags(tree, i);
                let mut backdrop = false;
                for &c in &n.children {
                    flags |= self.flags[c] & SUBTREE_FLAGS;
                    backdrop |= self.backdrop_descendant[c] || crate::software::svg_defs_bridge::has_backdrop_filter(&tree.nodes[c].style.box_style);
                }
                self.flags[i] = flags;
                self.backdrop_descendant[i] = backdrop;
            }
            self.own_bounds[i] = compute_own_bounds(tree, i);
            self.subtree_bounds[i] = compute_subtree_bounds(tree, i, &self.own_bounds, &self.subtree_bounds,
                &self.flags, &self.reparented, &self.planes);
            replace_bvh(&mut self.line_bvh, i, build_line_bvh(tree, i, &self.subtree_bounds, &self.flags));
            let bvh = build_child_bvh(tree, i, &self.subtree_bounds, &self.flags, &mut ranges);
            replace_bvh(&mut self.child_bvh, i, bvh);
        }
        // Only the enclosing context gains or loses hoisted entries.
        // Others keep their members, including contexts in shifted rows.
        let order = if self.flex_order.is_empty() { Vec::new() } else { compute_paint_order(tree) };
        let mut roots = self.stacking.remove(&sc).map_or_else(Vec::new, |s| s.hoisted);
        roots.retain(|&c| c < tail);
        for &c in &tree.nodes[parent].children {
            if c >= tail { collect_hoisted_child(tree, c, &mut roots); }
        }
        self.refresh_hoisted(tree, dirty_hoisted);
        if !roots.is_empty() {
            self.stacking.insert(sc, stacking_entry(tree, sc, roots, &order, &self.subtree_bounds, &self.flags));
        }
        for i in tail..len {
            if !is_context(tree, i) { continue; }
            let mut hoisted = Vec::new();
            collect_hoisted(tree, i, &mut hoisted);
            if !hoisted.is_empty() {
                self.stacking.insert(i, stacking_entry(tree, i, hoisted, &order, &self.subtree_bounds, &self.flags));
            }
        }
        self.root_flags(tree);
        true
    }

    fn root_flags(&mut self, tree: &PaintableTree) {
        let flags = self.flags[0];
        self.has_any_fixed = flags & FLAG_FIXED_SUBTREE != 0;
        self.has_any_sticky = flags & FLAG_STICKY_SUBTREE != 0;
        self.has_any_fixed_bg = flags & FLAG_FIXED_BG_SUBTREE != 0
            || tree.canvas_background_node.is_some_and(|src| has_fixed_bg(&tree.nodes[src]));
        self.has_any_inner_scroll = flags & FLAG_SCROLL_SUBTREE != 0;
    }

    /// A transform patch can add or remove a projective plane.
    fn refresh_planes(&mut self, tree: &PaintableTree, sub: &[usize]) {
        for &i in sub {
            let role = role(tree, i);
            if role.plane && !std::iter::successors(tree.nodes[i].parent, |&p| tree.nodes[p].parent)
                .any(|p| crate::skips_node_contents(&tree.nodes[p]))
            {
                self.planes.insert(i, role);
            } else {
                self.planes.remove(&i);
            }
        }
    }

    /// Incrementally updates `own_bounds`, `subtree_bounds`, `child_bvh`, `line_bvh`,
    /// and `stacking` bounds/BVHs for `root`, its descendants, and touched ancestors
    /// up to the first ancestor whose `subtree_bounds` is unchanged (or document root).
    ///
    /// Precondition: `tree.nodes.len() == self.node_count` and child/stacking topology
    /// did not change (guaranteed by Slice 2's local subtree splice; falls back to
    /// `Self::build(tree)` on node-count mismatch).
    ///
    /// Cost: `O(|subtree| log |subtree| + sum_{i in subtree} (|lines(i)| + |reparented(i)|))`
    /// for the subtree pass, plus per touched ancestor `a` (0 ancestors when
    /// `subtree_bounds[root]` is unchanged and `root` is non-inline):
    /// `O(deg(a) + |reparented(a)|)` for exact 2D `subtree_bounds`, zero-alloc
    /// `O(log deg(a))` in-place `child_bvh` update (after locating the child slot),
    /// and `O(|lines(a)|)` only if `a.lines.len() >= BVH_THRESHOLD`; plus
    /// `O(|hoisted(sc)|)` scan and `O(log |hoisted(sc)|)` in-place `neg_bvh`/`pos_bvh`
    /// updates per touched stacking context `sc`.
    pub fn refresh_subtree(&mut self, tree: &PaintableTree, root: usize) {
        if tree.nodes.len() != self.node_count {
            *self = Self::build(tree);
            return;
        }
        if root >= self.node_count {
            return;
        }
        let old_root_sb = self.subtree_bounds[root];
        let mut sub = vec![root];
        let mut next = 0;
        while next < sub.len() {
            sub.extend_from_slice(&tree.nodes[sub[next]].children);
            next += 1;
        }
        // Match build's reverse index order, including reparented out-of-flow children.
        sub.sort_unstable_by(|a, b| b.cmp(a));
        self.refresh_planes(tree, &sub);
        let mut dirty_hoisted = Vec::new();
        let mut ranges = Vec::new();
        for i in sub {
            self.own_bounds[i] = compute_own_bounds(tree, i);
            self.subtree_bounds[i] = compute_subtree_bounds(tree, i, &self.own_bounds, &self.subtree_bounds,
                &self.flags, &self.reparented, &self.planes);
            replace_bvh(&mut self.line_bvh, i, build_line_bvh(tree, i, &self.subtree_bounds, &self.flags));
            let child_bvh = build_child_bvh(tree, i, &self.subtree_bounds, &self.flags, &mut ranges);
            replace_bvh(&mut self.child_bvh, i, child_bvh);
            if is_hoisted(tree, i) || tree.nodes[i].stacking_parent().is_some() {
                dirty_hoisted.push(i);
            }
        }

        let mut first_parent_inline = tree.nodes[root].content == PaintContent::Inline;
        if first_parent_inline || !bounds_eq(old_root_sb, self.subtree_bounds[root]) {
            let mut prev = root;
            while let Some(i) = tree.nodes[prev].stacking_parent().or(tree.nodes[prev].parent) {
                if first_parent_inline {
                    self.own_bounds[i] = compute_own_bounds(tree, i);
                    first_parent_inline = false;
                }
                if tree.nodes[prev].stacking_parent().is_none() {
                    self.update_child_range(tree, i, prev);
                }
                // A child or atomic line can move inside the same parent bounds.
                replace_bvh(&mut self.line_bvh, i, build_line_bvh(tree, i, &self.subtree_bounds, &self.flags));
                let new_sb = compute_subtree_bounds(tree, i, &self.own_bounds, &self.subtree_bounds,
                    &self.flags, &self.reparented, &self.planes);
                if bounds_eq(self.subtree_bounds[i], new_sb) {
                    break;
                }
                self.subtree_bounds[i] = new_sb;
                if is_hoisted(tree, i) || tree.nodes[i].stacking_parent().is_some() {
                    dirty_hoisted.push(i);
                }
                prev = i;
            }
        }
        self.refresh_hoisted(tree, dirty_hoisted);
    }

    fn refresh_hoisted(&mut self, tree: &PaintableTree, mut dirty_hoisted: Vec<usize>) {
        dirty_hoisted.sort_unstable();
        dirty_hoisted.dedup();
        let mut dirty_scs: Vec<_> = dirty_hoisted.iter().filter_map(|&h| owning_stacking_context(tree, h)).collect();
        dirty_scs.sort_unstable();
        dirty_scs.dedup();
        for sc in dirty_scs {
            let Some(entry) = self.stacking.get_mut(&sc) else { continue };
            for (idx, &c) in entry.hoisted.iter().enumerate() {
                if dirty_hoisted.binary_search(&c).is_err() { continue; }
                let nb = hoisted_bounds_in_sc(tree, sc, c, &self.subtree_bounds, &self.flags);
                if bounds_eq(entry.hoisted_bounds[idx], nb) { continue; }
                entry.hoisted_bounds[idx] = nb;
                let (bvh, start) = if idx < entry.split {
                    (&mut entry.neg_bvh, 0)
                } else {
                    (&mut entry.pos_bvh, entry.split)
                };
                if let Some(bvh) = bvh {
                    let hb = &entry.hoisted_bounds[start..];
                    bvh.update_index(idx - start, |k| (hb[k].y0, hb[k].y1));
                }
            }
        }
    }

    fn update_child_range(&mut self, tree: &PaintableTree, i: usize, child: usize) {
        let children = &tree.nodes[i].children;
        if let Some(bvh) = self.child_bvh.get_mut(&i) {
            if bvh.len() == children.len() {
                if let Some(pos) = children.iter().position(|&c| c == child) {
                    bvh.update_index(pos, |k| child_y_range(tree, &self.subtree_bounds, &self.flags, children[k]));
                }
                return;
            }
        } else if children.len() < BVH_THRESHOLD {
            return;
        }
        let rebuilt = build_child_bvh(tree, i, &self.subtree_bounds, &self.flags, &mut Vec::new());
        replace_bvh(&mut self.child_bvh, i, rebuilt);
    }

    pub fn build(tree: &PaintableTree) -> Self {
        let len = tree.nodes.len();
        if len == 0 {
            return Self {
                node_count: 0,
                reparented: FastMap::default(),
                backdrop_descendant: Vec::new(),
                flags: Vec::new(),
                own_bounds: Vec::new(),
                subtree_bounds: Vec::new(),
                child_bvh: FastMap::default(),
                line_bvh: FastMap::default(),
                flex_order: FastMap::default(),
                stacking: FastMap::default(),
                has_any_fixed: false,
                has_any_sticky: false,
                has_any_fixed_bg: false,
                has_any_inner_scroll: false,
                planes: FastMap::default(),
            };
        }

        let mut reparented = FastMap::<usize, Vec<usize>>::default();
        let mut backdrop_descendant = vec![false; len];
        let mut flags = vec![0u8; len];
        let mut own_bounds = vec![Bounds::EMPTY; len];
        let mut subtree_bounds = vec![Bounds::EMPTY; len];

        let mut planes = FastMap::default();
        let mut has_order = false;
        let mut skipped = vec![false; len];
        for (i, n) in tree.nodes.iter().enumerate() {
            has_order |= n.style.box_style.pos.order != 0;
            if n.parent.is_some_and(|p| skipped[p] || crate::skips_node_contents(&tree.nodes[p])) {
                skipped[i] = true;
            } else {
                let role = role(tree, i);
                if role.plane {
                    planes.insert(i, role);
                }
            }
            if let Some(sc) = n.stacking_parent() {
                reparented.entry(sc).or_default().push(i);
            }
            flags[i] = node_flags(tree, i);
            own_bounds[i] = compute_own_bounds(tree, i);
        }

        // Single reverse pre-order pass: backdrop flags + subtree visual bounds + subtree flags.
        let mut line_bvh = FastMap::default();
        for i in (0..len).rev() {
            let n = &tree.nodes[i];
            let bs = &n.style.box_style;
            if backdrop_descendant[i] || crate::software::svg_defs_bridge::has_backdrop_filter(bs) {
                if let Some(p) = n.parent {
                    backdrop_descendant[p] = true;
                }
                if let Some(sc) = n.stacking_parent() {
                    backdrop_descendant[sc] = true;
                }
            }

            let descendants = n.children.iter().copied().filter(|&c| tree.nodes[c].stacking_parent().is_none())
                .chain(reparented.get(&i).into_iter().flatten().copied());
            for c in descendants {
                flags[i] |= flags[c] & SUBTREE_FLAGS;
            }
            subtree_bounds[i] = compute_subtree_bounds(tree, i, &own_bounds, &subtree_bounds, &flags, &reparented, &planes);
            if let Some(bvh) = build_line_bvh(tree, i, &subtree_bounds, &flags) {
                line_bvh.insert(i, bvh);
            }
        }

        // Build child BVHs, flex order lists, and per-stacking-context sorted hoisted lists + BVHs.
        let paint_order = if has_order { compute_paint_order(tree) } else { Vec::new() };
        let mut child_bvh = FastMap::default();
        let mut flex_order = FastMap::default();
        let mut stacking = FastMap::default();
        let mut ranges = Vec::new();
        for i in 0..len {
            let n = &tree.nodes[i];
            if let Some(bvh) = build_child_bvh(tree, i, &subtree_bounds, &flags, &mut ranges) {
                child_bvh.insert(i, bvh);
            }
            if let Some(items) = ordered_items(tree, n) { flex_order.insert(i, items); }
            // An inline holding reparented boxes paints them in its group, as the full walk's
            // `inline_hoisted` does: only those boxes and theirs, never the enclosing context's.
            let context = is_context(tree, i);
            if context || (n.content == PaintContent::Inline && reparented.contains_key(&i)) {
                let mut hoisted = Vec::new();
                if context {
                    collect_hoisted(tree, i, &mut hoisted);
                }
                if let Some(children) = reparented.get(&i) {
                    for &c in children {
                        hoisted.push(c);
                        if !is_context(tree, c) {
                            collect_hoisted(tree, c, &mut hoisted);
                        }
                    }
                }
                if !hoisted.is_empty() {
                    stacking.insert(i, stacking_entry(tree, i, hoisted, &paint_order, &subtree_bounds, &flags));
                }
            }
        }

        let mut index = Self {
            node_count: len,
            reparented,
            backdrop_descendant,
            flags,
            own_bounds,
            subtree_bounds,
            child_bvh,
            line_bvh,
            flex_order,
            stacking,
            has_any_fixed: false,
            has_any_sticky: false,
            has_any_fixed_bg: false,
            has_any_inner_scroll: false,
            planes,
        };
        index.root_flags(tree);
        index
    }

    pub(crate) fn plane_role(&self, i: usize) -> Role3d {
        self.planes.get(&i).copied().unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn has_3d(&self) -> bool {
        !self.planes.is_empty()
    }

    /// Whether box `i` and everything painted with it leave the pixels inside `window` (document
    /// coordinates, as [`crate::WindowedDisplayList::window_rect`]) as they are: an ancestor-or-self
    /// paints at opacity 0, its subtree's bounds, carried through every ancestor's filter and
    /// transform, miss the window, or every box it paints is `visibility: hidden`. The bounds
    /// cannot tell when a fixed or sticky box moves them with the scroll, an inner scroller above
    /// it is scrolled, or an ancestor is a 3D plane; nor can they for an inline box, whose text lines
    /// and paint group (`inline_parent_id`) its subtree does not hold. O(depth), plus the subtree
    /// when it meets the window.
    pub fn paints_nothing_in(&self, tree: &PaintableTree, i: usize, window: Rect) -> bool {
        if self.node_count != tree.nodes.len() || i == 0 || i >= tree.nodes.len()
            || tree.nodes[i].content == PaintContent::Inline
        {
            return false;
        }
        let mut b = self.subtree_bounds[i];
        let mut placed = self.flags[i] & (FLAG_FIXED_SUBTREE | FLAG_STICKY_SUBTREE) == 0;
        let mut cur = i;
        loop {
            let n = &tree.nodes[cur];
            if n.style.box_style.fx.opacity <= 0.0 {
                return true;
            }
            let Some(p) = n.parent else { break };
            let (pn, bs) = (&tree.nodes[p], &tree.nodes[p].style.box_style);
            placed &= self.flags[p] & (FLAG_FIXED | FLAG_STICKY) == 0 && (p == 0 || pn.scroll_offset == Point::ZERO)
                && !self.planes.contains_key(&p) && crate::software::svg_defs_bridge::svg_filter(bs).is_none();
            if placed {
                if !bs.fx.filter.is_empty() && !b.is_empty() {
                    b = Bounds::from_rect(filtered_bounds(b.to_rect(), &bs.fx.filter)).expand(1.0);
                }
                if let Some(m) = node_paint_transform(pn) {
                    b = b.map_affine(m);
                }
            }
            cur = p;
        }
        (placed && b.intersect(Bounds::from_rect(window)).is_empty()) || self.paints_hidden(tree, i)
    }

    /// True when every box painted with `i` is `visibility: hidden` or `collapse` and draws no
    /// filter, scrollbar or inline SVG (where a visible descendant or a flood still paints).
    fn paints_hidden(&self, tree: &PaintableTree, i: usize) -> bool {
        let mut stack = vec![i];
        while let Some(c) = stack.pop() {
            let n = &tree.nodes[c];
            let bs = &n.style.box_style;
            if n.style.inherited.visibility == Visibility::Visible || crate::software::svg_defs_bridge::has_filter(bs)
                || crate::software::svg_defs_bridge::has_backdrop_filter(bs)
                || bs.is_scroll_container() || matches!(n.content, PaintContent::Svg(_))
            {
                return false;
            }
            stack.extend(n.children.iter().chain(self.reparented.get(&c).into_iter().flatten()));
        }
        true
    }
}

#[cfg(test)]
#[path = "spatial_tests.rs"]
mod tests;
