#![forbid(unsafe_code)]

use super::*;

fn map_rect(m: [f32; 6], r: Rect) -> Rect {
    bounds(corners(r).map(|p| map_point(m, p)))
}

fn text_fragment(t: FragText, owner: usize, by: Point) -> TextFragment {
    TextFragment {
        node: t.node,
        owner,
        rect: shift(t.rect, by),
        text: t.text,
        font_id: t.font_id,
        color: t.color,
        decoration: t.decoration,
    }
}

fn emit(frag: Frag<'_>, origin: Point, parent: Option<usize>, tree: &mut PaintableTree,
        stacking_parents: &mut Vec<(usize, u32)>) -> (usize, Vec<([f32; 6], Rect)>) {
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
        marker: frag.marker.map(|m| text_fragment(m, index, at)),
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
    for child in frag.children {
        child_margins.push(child.margin);
        child_hung_cap.push(child.hung_inline_max_right.map(|x| at.x + x));
        child_collapse_through.push(child.collapse_through);
        let (ci, xforms) = emit(child, at, Some(index), tree, stacking_parents);
        map.push(ci);
        child_xforms.push(xforms);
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
    let mut propagated_xforms: Vec<([f32; 6], Rect)> = Vec::new();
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
        let items = line
            .items
            .into_iter()
            .map(|item| match item {
                FragItem::Text(t) => {
                    let owner = t.owner.map_or(index, |o| map[o]);
                    LineItem::Text(text_fragment(t, owner, at))
                }
                FragItem::InlineBox { child, rect } => {
                    LineItem::InlineBox { node: map[child], rect: shift(rect, at) }
                }
                FragItem::Atomic { child } => LineItem::Atomic { node: map[child] },
            })
            .collect();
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
        let mut covered = union(n.border_box, n.overflow_rect);
        if let Some(cap_r) = hung_cap {
            if covered.right() > *cap_r {
                covered.width = (*cap_r - covered.x).max(0.0);
            }
        }
        if clip_x {
            covered.x = n.border_box.x;
            covered.width = n.border_box.width;
        }
        if clip_y {
            covered.y = n.border_box.y;
            covered.height = n.border_box.height;
        }
        let is_inflow = !n.style.is_out_of_flow();
        let matrix = tree.node_transform(c);
        if matrix.is_some() || !cxforms.is_empty() {
            any_transformed = true;
        }
        let add_float_margin = is_inflow && bs.float != makepad_web_css::Float::None;
        let add_scroll_margin = is_inflow
            && self_scroll
            && matrix.is_none()
            && (covered.width > 0.0 || covered.height > 0.0);
        let (mut layout_l, mut layout_r) = (n.border_box.x, n.border_box.right());
        let (mut layout_t, mut layout_b) = (n.border_box.y, n.border_box.bottom());
        if add_float_margin || add_scroll_margin {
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
            let end_b = if !self_flex_or_grid && !add_float_margin && collapse_through {
                0.0
            } else {
                cm.bottom.max(0.0)
            };
            layout_l = n.border_box.x - if neg_x && self_scroll { end_l } else { 0.0 };
            layout_r = n.border_box.right() + if !neg_x || !self_scroll { end_r } else { 0.0 };
            layout_t = n.border_box.y - if neg_y && self_scroll { end_t } else { 0.0 };
            layout_b = n.border_box.bottom() + if !neg_y || !self_scroll { end_b } else { 0.0 };
            let left = if neg_x && self_scroll { layout_l.min(covered.x) } else { covered.x };
            let right = if !neg_x || !self_scroll { layout_r.max(covered.right()) } else { covered.right() };
            let top = if neg_y && self_scroll { layout_t.min(covered.y) } else { covered.y };
            let bottom = if !neg_y || !self_scroll { layout_b.max(covered.bottom()) } else { covered.bottom() };
            covered = Rect::new(left, top, (right - left).max(0.0), (bottom - top).max(0.0));
        }
        let mut own_covered = covered;
        let mut xform_items: Vec<([f32; 6], Rect)> = Vec::new();
        if let Some(m) = matrix {
            if clip_x && clip_y {
                xform_items.push((m, n.border_box));
            } else {
                // `cxforms` hold exact pre-AABB descendant transformed rects; compose
                // directly with `m` so e.g. rotate(-45deg) * rotate(45deg) cancels out.
                xform_items.push((m, if cxforms.is_empty() { covered } else { n.border_box }));
                for (cm, cr) in cxforms {
                    xform_items.push((mul_affine(m, cm), cr));
                }
            }
            let mut tb = map_rect(xform_items[0].0, xform_items[0].1);
            for &(xm, xr) in &xform_items[1..] {
                tb = union(tb, map_rect(xm, xr));
            }
            covered = tb;
            own_covered = tb;
        } else if !cxforms.is_empty() {
            if !(clip_x && clip_y) {
                xform_items = cxforms;
            }
            own_covered = n.border_box;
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
            if is_inflow && (covered.width > 0.0 || covered.height > 0.0) {
                has_inflow = true;
                let (xl, xr, yt, yb) = if matrix.is_some() {
                    (covered.x, covered.right(), covered.y, covered.bottom())
                } else {
                    (layout_l, layout_r, layout_t, layout_b)
                };
                inflow_l = inflow_l.min(xl);
                inflow_r = inflow_r.max(xr);
                inflow_t = inflow_t.min(yt);
                inflow_b = inflow_b.max(yb);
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
        let _ = plain_overflow;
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
