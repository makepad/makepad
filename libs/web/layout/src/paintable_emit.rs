#![forbid(unsafe_code)]

use super::*;
use super::shaping::{line_items, text_fragment};

fn map_rect(m: [f32; 6], r: Rect) -> Rect {
    bounds(corners(r).map(|p| map_point(m, p)))
}

/// The overflow clip edge of `n` on each clipping axis (CSS Overflow 3 §2.2): for
/// `overflow: clip` the `overflow-clip-margin` edge (CSS Overflow 4 §3.2), else the border box.
fn clip_window(n: &PaintNode) -> [Option<(f32, f32)>; 2] {
    use makepad_web_css::{Overflow, VisualBox};
    let bs = &n.style.box_style;
    let (clip_x, clip_y) = bs.clip_axes();
    if !clip_x && !clip_y {
        return [None, None];
    }
    let (margin_x, margin_y) = (bs.overflow_x == Overflow::Clip, bs.overflow_y == Overflow::Clip);
    let (visual, margin) = if margin_x || margin_y { bs.overflow_clip_margin() } else { (VisualBox::PaddingBox, 0.0) };
    let edge = match visual {
        VisualBox::BorderBox => n.border_box,
        VisualBox::PaddingBox => n.padding_box,
        VisualBox::ContentBox => n.content_box,
    };
    let own = n.border_box;
    let x = if margin_x { (edge.x - margin, edge.right() + margin) } else { (own.x, own.right()) };
    let y = if margin_y { (edge.y - margin, edge.bottom() + margin) } else { (own.y, own.bottom()) };
    [clip_x.then_some(x), clip_y.then_some(y)]
}

/// The part of a child's overflow its parent sees. On a clipping axis the descendants' ink
/// stops at the clip edge; a margin alone adds no ink, so the result always holds the
/// child's own border box and nothing beyond `covered`.
fn propagated_clip_bounds(n: &PaintNode, covered: Rect) -> Rect {
    let own = n.border_box;
    let [x, y] = clip_window(n);
    let mut out = covered;
    if let Some((lo, hi)) = x {
        let (l, r) = (covered.x.max(lo).min(own.x), covered.right().min(hi).max(own.right()));
        (out.x, out.width) = (l, r - l);
    }
    if let Some((lo, hi)) = y {
        let (t, b) = (covered.y.max(lo).min(own.y), covered.bottom().min(hi).max(own.bottom()));
        (out.y, out.height) = (t, b - t);
    }
    out
}

/// A descendant's transformed overflow as an ancestor sees it: a rectangle under an exact matrix,
/// so opposite rotations still cancel, or the filled convex polygon a clip window left of one.
enum Xform {
    Rect([f32; 6], Rect),
    Poly(Vec<Point>),
}

impl Xform {
    /// The same overflow under the ancestor transform `m`.
    fn under(self, m: [f32; 6]) -> Xform {
        match self {
            Xform::Rect(cm, r) => Xform::Rect(mul_affine(m, cm), r),
            Xform::Poly(ps) => Xform::Poly(ps.into_iter().map(|p| map_point(m, p)).collect()),
        }
    }

    fn bounds(&self) -> Rect {
        match self {
            Xform::Rect(m, r) => map_rect(*m, *r),
            Xform::Poly(ps) => {
                let (lo, hi) = ps.iter().fold((ps[0], ps[0]), |(lo, hi), p| {
                    (Point::new(lo.x.min(p.x), lo.y.min(p.y)), Point::new(hi.x.max(p.x), hi.y.max(p.y)))
                });
                Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y)
            }
        }
    }
}

/// Clips the transformed overflow of `n`'s descendants to its clip window in its own local
/// coordinates, before an ancestor composes a transform with it (CSS Overflow 3 §2.2). A
/// rectangle the window does not trim keeps its exact matrix. A trimmed one becomes the convex
/// polygon that survives, filled, so a later window or transform keeps its true vertices and its
/// interior rather than the corners of its bounds; one clipped away entirely is dropped.
fn clip_xforms(n: &PaintNode, items: Vec<Xform>) -> Vec<Xform> {
    let [x, y] = clip_window(n);
    if x.is_none() && y.is_none() {
        return items;
    }
    let within = |p: &Point| [(x, p.x), (y, p.y)].iter().all(|&(w, v)| w.is_none_or(|(lo, hi)| (lo..=hi).contains(&v)));
    items.into_iter().filter_map(|item| {
        let mut poly = match item {
            Xform::Rect(m, r) => {
                let [tl, tr, bl, br] = corners(r).map(|p| map_point(m, p));
                if [tl, tr, bl, br].iter().all(within) {
                    return Some(Xform::Rect(m, r));
                }
                vec![tl, tr, br, bl]
            }
            Xform::Poly(ps) => ps,
        };
        for (window, horizontal) in [(x, true), (y, false)] {
            let Some((lo, hi)) = window else { continue };
            poly = clip_side(&poly, horizontal, lo, true);
            poly = clip_side(&poly, horizontal, hi, false);
        }
        (!poly.is_empty()).then_some(Xform::Poly(poly))
    }).collect()
}

/// One Sutherland-Hodgman step: the part of `poly` on the kept side of the line `x = bound`
/// (`y = bound` when not `horizontal`), which is above it when `low` and below it otherwise.
fn clip_side(poly: &[Point], horizontal: bool, bound: f32, low: bool) -> Vec<Point> {
    let v = |p: Point| if horizontal { p.x } else { p.y };
    let inside = |p: Point| if low { v(p) >= bound } else { v(p) <= bound };
    let mut out = Vec::with_capacity(poly.len() + 2);
    for (i, &p) in poly.iter().enumerate() {
        let q = poly[(i + 1) % poly.len()];
        if inside(p) { out.push(p); }
        if inside(p) != inside(q) {
            let t = (bound - v(p)) / (v(q) - v(p));
            out.push(Point::new(p.x + (q.x - p.x) * t, p.y + (q.y - p.y) * t));
        }
    }
    out
}

/// The id of the nearest inline box with one that encloses sibling `k`, skipping anonymous
/// ones (they carry no style of their own to paint). Stops on a broken or cyclic link.
fn id_bearing_inline_parent(links: &[(Option<LayoutNodeId>, Option<usize>)], k: usize) -> Option<LayoutNodeId> {
    let mut at = links[k].1;
    for _ in 0..links.len() {
        let (id, up) = *links.get(at?)?;
        if id.is_some() {
            return id;
        }
        at = up;
    }
    None
}

fn emit(frag: Frag<'_>, origin: Point, parent: Option<usize>, tree: &mut PaintableTree,
        stacking_parents: &mut Vec<(usize, u32)>) -> (usize, Vec<Xform>) {
    let at = Point::new(origin.x + frag.pos.x, origin.y + frag.pos.y);
    let (b, p) = (frag.border, frag.padding);
    let border_box = Rect::new(at.x, at.y, frag.size.width, frag.size.height);
    let padding_box = Rect::new(
        at.x + b.left,
        at.y + b.top,
        (frag.size.width - b.horizontal()).max(0.0),
        (frag.size.height - b.vertical()).max(0.0),
    );
    let content_box = Rect::new(
        padding_box.x + p.left,
        padding_box.y + p.top,
        (padding_box.width - p.horizontal()).max(0.0),
        (padding_box.height - p.vertical()).max(0.0),
    );
    let index = tree.nodes.len();
    if let Some(order) = frag.stacking_parent_order {
        stacking_parents.push((index, order));
    }
    if let Some(id) = frag.id {
        tree.index.entry(id).or_insert(index);
    }
    let content_origin = Point::new(content_box.x, content_box.y);
    let shift_edge = |mut edge: CollapsedSeg| {
        edge.rect = shift(edge.rect, content_origin);
        edge
    };
    let (grid_all_tracks, grid_explicit_range) = frag.grid_abspos
        .map(|info| (info.used_all_tracks, info.used_explicit_range)).unzip();
    tree.nodes.push(PaintNode {
        grid_all_tracks,
        grid_explicit_range,
        marker_image: frag.marker_image.map(|(image, rect)| (image, shift(rect, at))),
        trimmed_margins: frag.trimmed_margins,
        fragment_index: frag.fragment_index,
        fragment_count: frag.fragment_count,
        column_rules: frag.column_rules.into_iter().map(shift_edge).collect(),
        column_boxes: frag.column_boxes.into_iter().map(|r| shift(r, content_origin)).collect(),
        id: frag.id,
        parent,
        inline_parent_id: None,
        children: Vec::new(),
        tree_order: frag.order,
        style: frag.style,
        border_box,
        padding_box,
        content_box,
        overflow_rect: padding_box,
        scroll_offset: Point::ZERO,
        lines: Vec::new(),
        content: frag.content,
        marker: frag.marker.map(|m| text_fragment(m, index, at, None, 0)),
        stacking_parent: None,
        intrinsic_size: frag.intrinsic_size,
        grid_tracks: frag.grid_tracks,
        collapsed_edges: frag.collapsed_edges.into_iter().map(shift_edge).collect(),
        is_ib_wrapper: frag.is_ib_rel_wrapper,
        non_viewport_fixed: frag.non_viewport_fixed,
    });
    let mut map = Vec::with_capacity(frag.children.len());
    let mut child_margins = Vec::with_capacity(frag.children.len());
    let mut child_hung_cap = Vec::with_capacity(frag.children.len());
    let mut child_collapse_through = Vec::with_capacity(frag.children.len());
    let mut child_xforms = Vec::with_capacity(frag.children.len());
    let mut child_flow = Vec::with_capacity(frag.children.len());
    let inline_links: Vec<(Option<LayoutNodeId>, Option<usize>)> =
        frag.children.iter().map(|c| (c.id, c.inline_parent)).collect();
    for child in frag.children {
        child_margins.push(child.margin);
        child_flow.push((child.relative_shift, child.mb.value()));
        child_hung_cap.push(child.hung_inline_max_right.map(|x| at.x + x));
        child_collapse_through.push(child.collapse_through);
        let (ci, xforms) = emit(child, at, Some(index), tree, stacking_parents);
        map.push(ci);
        child_xforms.push(xforms);
    }
    for (k, &ci) in map.iter().enumerate() {
        tree.nodes[ci].inline_parent_id = id_bearing_inline_parent(&inline_links, k);
    }
    let self_scroll = tree.nodes[index].style.box_style.is_scroll_container();
    let (neg_x, neg_y) = if self_scroll { scroll_overflow_neg(&tree.nodes[index].style) } else { (false, false) };
    let self_flex_or_grid = matches!(
        tree.nodes[index].style.box_style.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
    );
    let (mut inflow_l, mut inflow_r) = (content_box.right(), content_box.x);
    let (mut inflow_t, mut inflow_b) = (content_box.bottom(), content_box.y);
    let mut has_inflow = false;
    let mut any_transformed = false;
    let mut overflow = padding_box;
    let mut plain_overflow = padding_box;
    let mut propagated_xforms: Vec<Xform> = Vec::new();
    let mut lines = Vec::with_capacity(frag.lines.len());
    for line in frag.lines {
        let rect = shift(line.rect, at);
        overflow = union(overflow, rect);
        plain_overflow = union(plain_overflow, rect);
        if self_scroll {
            has_inflow = true;
            inflow_l = inflow_l.min(rect.x);
            inflow_r = inflow_r.max(rect.right());
            inflow_t = inflow_t.min(rect.y);
            inflow_b = inflow_b.max(rect.bottom());
        }
        let items = line_items(line.items, line.shaping.as_deref(), line.projection.as_ref(), &map, index, at);
        lines.push(LineBox { rect, baseline: line.baseline + at.y, items });
    }
    for (idx, (&c, cm)) in map.iter().zip(child_margins.iter()).enumerate() {
        let hung_cap = &child_hung_cap[idx];
        let collapse_through = child_collapse_through[idx];
        let cxforms = std::mem::take(&mut child_xforms[idx]);
        let n = &tree.nodes[c];
        let bs = &n.style.box_style;
        if tree.is_viewport_fixed(c) {
            continue;
        }
        // Inline boxes inside a scroll container already participate through their
        // line boxes; their own glyph height/margins do not inflate scrollHeight.
        if self_scroll && n.content == PaintContent::Inline {
            continue;
        }
        let (clip_x, clip_y) = bs.clip_axes();
        let (rel, collapsed_end) = child_flow[idx];
        let transformed = !cxforms.is_empty();
        // A clip on either axis keeps the true vertices of the transformed descendants (`clip_xforms`);
        // with the box itself and the plain overflow that travels with them, they are all it covers.
        let cxforms = clip_xforms(n, cxforms);
        let mut covered = if (clip_x || clip_y) && transformed {
            cxforms.iter().fold(n.border_box, |a, x| union(a, x.bounds()))
        } else {
            union(n.border_box, n.overflow_rect)
        };
        if let Some(cap_r) = hung_cap {
            if covered.right() > *cap_r {
                covered.width = (*cap_r - covered.x).max(0.0);
            }
        }
        covered = propagated_clip_bounds(n, covered);
        let clipped = covered;
        // CSS Position 3 §3.3: a relative offset moves the box's ink but keeps its
        // normal-flow space, which is what the parent's alignment bounds hold.
        let flow_box = Rect::new(n.border_box.x - rel.x, n.border_box.y - rel.y, n.border_box.width, n.border_box.height);
        let is_inflow = !n.style.is_out_of_flow();
        let matrix = tree.node_transform(c);
        if matrix.is_some() || transformed {
            any_transformed = true;
        }
        let add_float_margin = is_inflow && bs.float != makepad_web_css::Float::None;
        // CSS Overflow 3 §2.2: a scroll container's in-flow child joins its alignment bounds
        // with its normal-flow margin box, wherever a relative offset moves its ink. A
        // transformed child contributes its transformed box instead (csswg-drafts #12113).
        let flow_bounds = is_inflow && self_scroll && matrix.is_none() && (covered.width > 0.0 || covered.height > 0.0);
        let (mut layout_l, mut layout_r) = (flow_box.x, flow_box.right());
        let (mut layout_t, mut layout_b) = (flow_box.y, flow_box.bottom());
        if add_float_margin || flow_bounds {
            // Use authored inline-end margin in block containers so CSS 2.1 §10.3.3
            // overconstrained margin expansion does not inflate scrollWidth.
            let end_r = if self_flex_or_grid || add_float_margin {
                cm.right.max(0.0)
            } else {
                bs.margin.right.resolve(content_box.width).unwrap_or(0.0).max(0.0)
            };
            let end_l = if self_flex_or_grid {
                cm.left.max(0.0)
            } else {
                bs.margin.left.resolve(content_box.width).unwrap_or(0.0).max(0.0)
            };
            let end_t = cm.top.max(0.0);
            // Self-collapsing block children already contributed their collapsed
            // end margin to `frag.flow_height`; adding raw `cm.bottom` double-counts.
            // A block-level child in a horizontal block flow ends at its collapsed
            // block-end margin, joined with the adjoining margins of its last child.
            let block_end_collapsed = !self_flex_or_grid && !add_float_margin
                && !tree.nodes[index].style.inherited.writing_mode().is_vertical()
                && !bs.display.is_inline_level();
            let end_b = if !self_flex_or_grid && !add_float_margin && collapse_through {
                0.0
            } else if block_end_collapsed {
                collapsed_end.max(0.0)
            } else {
                cm.bottom.max(0.0)
            };
            layout_l = flow_box.x - if neg_x && self_scroll { end_l } else { 0.0 };
            layout_r = flow_box.right() + if !neg_x || !self_scroll { end_r } else { 0.0 };
            layout_t = flow_box.y - if neg_y && self_scroll { end_t } else { 0.0 };
            layout_b = flow_box.bottom() + if !neg_y || !self_scroll { end_b } else { 0.0 };
            // The margins still surround the displaced box's own coverage.
            let left = if neg_x && self_scroll { (layout_l + rel.x).min(covered.x) } else { covered.x };
            let right = if !neg_x || !self_scroll { (layout_r + rel.x).max(covered.right()) } else { covered.right() };
            let top = if neg_y && self_scroll { (layout_t + rel.y).min(covered.y) } else { covered.y };
            let bottom = if !neg_y || !self_scroll { (layout_b + rel.y).max(covered.bottom()) } else { covered.bottom() };
            covered = Rect::new(left, top, (right - left).max(0.0), (bottom - top).max(0.0));
        }
        let mut own_covered = covered;
        let mut xform_items: Vec<Xform> = Vec::new();
        if let Some(m) = matrix {
            // `cxforms` hold the descendants' exact transformed overflow, clipped to this box's
            // window; compose it with `m` so e.g. rotate(-45deg) * rotate(45deg) cancels out.
            let own = if !cxforms.is_empty() { n.border_box } else if clip_x && clip_y { clipped } else { covered };
            xform_items.push(Xform::Rect(m, own));
            xform_items.extend(cxforms.into_iter().map(|x| x.under(m)));
            let tb = xform_items[1..].iter().fold(xform_items[0].bounds(), |a, x| union(a, x.bounds()));
            covered = tb;
            own_covered = tb;
        } else if transformed {
            xform_items = cxforms;
            own_covered = n.border_box;
        }
        if flow_bounds {
            // Even when the moved ink lies beyond the scroll origin.
            has_inflow = true;
            inflow_l = inflow_l.min(layout_l);
            inflow_r = inflow_r.max(layout_r);
            inflow_t = inflow_t.min(layout_t);
            inflow_b = inflow_b.max(layout_b);
        }
        if self_scroll {
            let outside_x = if !neg_x {
                (covered.width > 0.0 && covered.right() <= padding_box.x) || covered.right() < padding_box.x
            } else {
                (covered.width > 0.0 && covered.x >= padding_box.right()) || covered.x > padding_box.right()
            };
            let outside_y = if !neg_y {
                (covered.height > 0.0 && covered.bottom() <= padding_box.y) || covered.bottom() < padding_box.y
            } else {
                (covered.height > 0.0 && covered.y >= padding_box.bottom()) || covered.y > padding_box.bottom()
            };
            if outside_x || outside_y {
                continue;
            }
            // CSS Overflow 3 §2.2: scroll-container end padding inflates direct in-flow
            // layout bounds (border+margin box), not overflowing descendant rectangles.
            if is_inflow && matrix.is_some() && (covered.width > 0.0 || covered.height > 0.0) {
                has_inflow = true;
                inflow_l = inflow_l.min(covered.x);
                inflow_r = inflow_r.max(covered.right());
                inflow_t = inflow_t.min(covered.y);
                inflow_b = inflow_b.max(covered.bottom());
            }
        } else {
            if matrix.is_none() {
                plain_overflow = union(plain_overflow, own_covered);
            }
            propagated_xforms.extend(xform_items);
        }
        overflow = union(overflow, covered);
    }
    if !any_transformed && frag.flow_height > 0.0 {
        let flow_b = content_box.y + frag.flow_height;
        if self_scroll {
            has_inflow = true;
            inflow_b = inflow_b.max(flow_b);
        } else if flow_b > overflow.bottom() {
            overflow.height = flow_b - overflow.y;
            plain_overflow.height = plain_overflow.height.max(flow_b - plain_overflow.y);
        }
    }
    if self_scroll && has_inflow {
        let x = if neg_x { overflow.x.min(inflow_l - p.left) } else { overflow.x };
        let r = if !neg_x { overflow.right().max(inflow_r + p.right) } else { overflow.right() };
        let y = if neg_y { overflow.y.min(inflow_t - p.top) } else { overflow.y };
        let b = if !neg_y { overflow.bottom().max(inflow_b + p.bottom) } else { overflow.bottom() };
        overflow = Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0));
    }
    if self_scroll {
        // Overflow beyond the scroll origin is unreachable (CSS Overflow 3 §2.2).
        let left = if neg_x { overflow.x } else { padding_box.x };
        let right = if neg_x { padding_box.right() } else { overflow.right() };
        let top = if neg_y { overflow.y } else { padding_box.y };
        let bottom = if neg_y { padding_box.bottom() } else { overflow.bottom() };
        overflow = Rect::new(left, top, right - left, bottom - top);
    }
    let node = &mut tree.nodes[index];
    node.children = map;
    node.lines = lines;
    node.overflow_rect = overflow;
    let out_xforms = if self_scroll {
        Vec::new()
    } else if !propagated_xforms.is_empty() {
        // The parent composes this box's border box with the exact items, so the overflow that
        // no transform moved travels with them: a clip window above may keep part of it.
        propagated_xforms.push(Xform::Rect([1.0, 0.0, 0.0, 1.0, 0.0, 0.0], plain_overflow));
        propagated_xforms
    } else {
        Vec::new()
    };
    (index, out_xforms)
}

/// Turns the fragment tree into the output tree, in document coordinates.
pub(crate) fn flatten(root: Frag<'_>, viewport: Size, font_table: Vec<FontSpec>) -> PaintableTree {
    let mut tree = PaintableTree::empty(viewport);
    tree.font_table = font_table;
    let margin = root.margin;
    let mut stacking_parents = Vec::new();
    emit(root, Point::ZERO, None, &mut tree, &mut stacking_parents);
    if !stacking_parents.is_empty() {
        let mut order_to_idx = HashMap::with_capacity(tree.nodes.len());
        for (i, node) in tree.nodes.iter().enumerate() {
            // An anonymous table continuation can share its ancestor's order.
            order_to_idx.entry(node.tree_order).or_insert(i);
        }
        for (i, order) in stacking_parents {
            tree.nodes[i].stacking_parent = order_to_idx.get(&order).copied();
        }
    }
    for (i, node) in tree.nodes.iter().enumerate() {
        if matches!(node.style.box_style.position, makepad_web_css::Position::Absolute | makepad_web_css::Position::Fixed) {
            tree.out_of_flow_nodes.push(i);
        }
    }
    if let Some(root) = tree.nodes.first() {
        let extent = union(root.border_box, root.overflow_rect);
        let (neg_x, neg_y) = scroll_overflow_neg(&root.style);
        let width = if neg_x { viewport.width - extent.x.min(root.border_box.x - margin.left).min(0.0) }
            else { extent.right().max(root.border_box.right() + margin.right) };
        let height = if neg_y { viewport.height - extent.y.min(root.border_box.y - margin.top).min(0.0) }
            else { extent.bottom().max(root.border_box.bottom() + margin.bottom) };
        tree.content_size = Size::new(width.max(0.0), height.max(0.0));
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::Overflow;

    #[test]
    fn fragment_marker_and_columns_use_their_own_origins() {
        use makepad_web_types::{BorderStyle, ImageHandle, PictureRef};
        let mut f = Frag::bare(None, 0, Default::default());
        f.pos = Point::new(13., 17.);
        f.border.left = 2.;
        f.border.top = 3.;
        f.padding.left = 5.;
        f.padding.top = 7.;
        let rect = Rect::new(-1., 4., 8., 9.);
        let image = PictureRef::Image(ImageHandle(1));
        f.marker_image = Some((image, rect));
        f.column_boxes.push(rect);
        f.column_rules.push(CollapsedSeg { rect, horizontal: false, style: BorderStyle::Solid, color: Color::BLACK });
        let tree = flatten(f, Size::ZERO, vec![]);
        let node = &tree.nodes[0];
        assert_eq!(node.marker_image, Some((image, Rect::new(12., 21., 8., 9.))));
        assert_eq!(node.column_boxes, [Rect::new(19., 31., 8., 9.)]);
        assert_eq!(node.column_rules[0].rect, node.column_boxes[0]);
    }

    #[test]
    fn overflow_propagates_on_each_visible_axis() {
        for (x, y, expected) in [(Overflow::Clip, Overflow::Visible, Size::new(100., 200.)),
                                 (Overflow::Visible, Overflow::Clip, Size::new(200., 100.))] {
            let style = ComputedStyle::default();
            let mut root = Frag::bare(None, 0, Arc::new(style.clone()));
            let mut leaf = Frag::bare(None, 2, Arc::new(style.clone()));
            let mut clip_style = style;
            (clip_style.box_style.overflow_x, clip_style.box_style.overflow_y) = (x, y);
            let mut clip = Frag::bare(None, 1, Arc::new(clip_style));
            clip.size = Size::new(100., 100.);
            leaf.size = Size::new(200., 200.);
            clip.children.push(leaf);
            root.children.push(clip);
            assert_eq!(flatten(root, Size::ZERO, Vec::new()).content_size, expected);
        }
    }
}

#[cfg(test)]
mod scroll_tests {
    use super::*;
    use makepad_web_css::{Direction, FlexDirection, Overflow, PropId};

    #[test]
    fn paintable_overflow_rect_rtl_and_vertical_rl_scroll_origin() {
        for (dir, mode, flex, expected) in [
            (Direction::Rtl, "horizontal-tb", None, Point::new(-40., 60.)),
            (Direction::Ltr, "vertical-rl", None, Point::new(-40., 60.)),
            (Direction::Rtl, "vertical-rl", None, Point::new(-40., -20.)),
            (Direction::Rtl, "horizontal-tb", Some(FlexDirection::RowReverse), Point::new(50., 60.)),
            (Direction::Ltr, "vertical-rl", Some(FlexDirection::RowReverse), Point::new(-40., -20.)),
        ] {
            let mut s = ComputedStyle::default();
            let inherited = Arc::make_mut(&mut s.inherited);
            inherited.direction = dir;
            let ext = inherited.ext.get_or_insert_with(Default::default);
            Arc::make_mut(ext).set_extra(PropId::WritingMode, Some(mode.into()));
            s.box_style.overflow_x = Overflow::Auto;
            s.box_style.overflow_y = Overflow::Auto;
            if let Some(fd) = flex {
                s.box_style.display = Display::Flex;
                s.box_style.flex_direction = fd;
            }
            let id = LayoutNodeId(1);
            let mut root = Frag::bare(Some(id), 0, Arc::new(s));
            root.size = Size::new(100., 100.);
            let mut child = Frag::bare(None, 1, Default::default());
            child.pos = Point::new(-40., -20.);
            child.size = Size::new(190., 180.);
            root.children.push(child);
            let mut tree = flatten(root, Size::new(200., 200.), vec![]);
            let node = tree.find(id).unwrap();
            assert_eq!(node.overflow_rect, Rect::new(expected.x.min(0.), expected.y.min(0.),
                100. + expected.x.abs(), 100. + expected.y.abs()), "{mode} {dir:?} {flex:?}");
            let beyond = Point::new(expected.x * 2., expected.y * 2.);
            assert_eq!(tree.set_scroll_offset(id, beyond), Some(expected));
            assert_eq!(tree.set_scroll_offset(id, Point::new(-beyond.x, -beyond.y)), Some(Point::ZERO));
        }
    }
}
