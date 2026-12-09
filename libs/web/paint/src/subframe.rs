#![forbid(unsafe_code)]
//! Child browsing contexts (`<iframe>`) painted in place.
//!
//! A laid-out child document hangs off its parent's [`PaintableTree::subframes`],
//! keyed by the `<iframe>` box. It is emitted at the iframe's own `Op::Content`
//! slot. The list builder receives the cross-origin spans of the spliced content
//! so it can close enclosing SVG filters while retaining iframe transforms and clips.
//!
//! Cost: one display-list build of the child tree per parent rebuild, O(child boxes).

use crate::background::{content_radii_of, radii};
use crate::frame_isolation::isolate_cross_origin_mapped;
use crate::painter::{build_display_list_at_depth, root_wraps_canvas, visible};
use crate::painter_box::own_overflow_clip_is;
use makepad_web_layout::{PaintNode, PaintableTree};
use makepad_web_types::{BorderRadii, DisplayItem, Rect, ScrollId, Size};
use std::ops::Range;

/// Deepest nesting of child documents painted; deeper frames are left blank.
pub(crate) const MAX_SUBFRAME_PAINT_DEPTH: u8 = 8;

/// The scroll id namespace of the frame whose `<iframe>` box is `parent_node`: the
/// iframe's own id plus one, so it never meets the parent's viewport id `ScrollId(0)`.
fn namespaced(frame_id: u64, id: ScrollId) -> ScrollId {
    ScrollId((frame_id << 32) | (id.0 & 0xffff_ffff))
}

/// Emits a child iframe's `DisplayList` clipped to `parent_node.content_box` (with
/// content radii), translated to its origin, with unique namespaced `ScrollId`s and
/// recursive support up to `MAX_SUBFRAME_PAINT_DEPTH`.
///
/// The canvas stays transparent unless the child's root or body has a background colour of
/// its own (CSS Backgrounds 3 §2.11.2): a top-level list carries that colour as its clear
/// `background`, which a frame never uses, so it is filled here under the child's items.
fn emit_subframe(parent_node: &PaintNode, child_tree: &PaintableTree, depth: u8,
    out: &mut Vec<DisplayItem>, isolate: &mut Vec<Range<usize>>) {
    let cb = parent_node.content_box;
    if depth >= MAX_SUBFRAME_PAINT_DEPTH || !(cb.width > 0.0 && cb.height > 0.0) || child_tree.nodes.is_empty() {
        return;
    }
    if !visible(&parent_node.style) {
        return;
    }
    let mut child_isolate = Vec::new();
    let list = build_display_list_at_depth(child_tree, Size::new(cb.width, cb.height), depth + 1, &mut child_isolate);
    let (items, remapped) = isolate_cross_origin_mapped(list.items, &child_isolate);
    let content_radii = content_radii_of(radii(&parent_node.style, parent_node.border_box), parent_node.border_box, cb);
    // The iframe's own `overflow: clip` at its content box is already open around this slot.
    let clip = !own_overflow_clip_is(parent_node, cb, content_radii);
    if clip {
        out.push(DisplayItem::PushClip { rect: cb, radii: content_radii });
    }
    out.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, cb.x, cb.y]));
    let splice_start = out.len();
    let bg = child_tree.canvas_background;
    let wrapped = child_tree.nodes.first().is_some_and(root_wraps_canvas);
    if child_tree.canvas_background_node.is_some() && !wrapped && bg.a > 0 {
        out.push(DisplayItem::FillRect { rect: Rect::new(0.0, 0.0, cb.width, cb.height), color: bg, radii: BorderRadii::ZERO });
    }
    let frame_id = parent_node.id.map_or(0, |id| u64::from(id.0) + 1);
    let items_base = out.len();
    out.reserve(items.len() + 2);
    for item in items {
        out.push(match item {
            DisplayItem::PushScroll { id, offset } => DisplayItem::PushScroll { id: namespaced(frame_id, id), offset },
            other => other,
        });
    }
    if child_tree.cross_origin_to_parent {
        isolate.push(splice_start..out.len());
    } else {
        isolate.extend(remapped.into_iter().map(|r| items_base + r.start..items_base + r.end));
    }
    out.push(DisplayItem::PopTransform);
    if clip {
        out.push(DisplayItem::PopClip);
    }
}

/// Paints the child document of box `index`, when it is an `<iframe>` with one laid out.
pub(crate) fn emit_node_subframe_mapped(tree: &PaintableTree, index: usize, depth: u8,
    out: &mut Vec<DisplayItem>, isolate: &mut Vec<Range<usize>>) {
    if tree.subframes.is_empty() {
        return;
    }
    let n = &tree.nodes[index];
    if let Some(child) = n.id.and_then(|id| tree.subframes.get(&id)) {
        emit_subframe(n, child, depth, out, isolate);
    }
}

#[cfg(test)]
mod tests {
    use crate::{build_display_list, rasterize_display_list};
    use makepad_web_css::{BoxStyle, ComputedStyle, Display, LengthOrAuto};
    use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
    use makepad_web_types::{Color, DisplayItem, EdgeSizes, FixedTextMeasurer, Size};
    use std::sync::Arc;

    fn block(id: u32, w: f32, h: f32, bg: Color, children: Vec<LayoutInputNode>) -> LayoutInputNode {
        let bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(w), height: LengthOrAuto::px(h),
            background_color: bg, ..Default::default() };
        LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, children)
    }

    fn child_doc(bg: Color) -> Arc<PaintableTree> {
        let square = block(11, 10.0, 10.0, Color::rgb(255, 0, 0), vec![]);
        Arc::new(compute_layout(&block(10, 40.0, 200.0, bg, vec![square]), Size::new(40.0, 30.0), &mut FixedTextMeasurer))
    }

    #[test]
    fn child_document_paints_clipped_inside_the_iframe_content_box() {
        let mut frame_style = BoxStyle { display: Display::Block, width: LengthOrAuto::px(40.0),
            height: LengthOrAuto::px(30.0), ..Default::default() };
        frame_style.border_width = EdgeSizes::all(5.0);
        frame_style.border_style = [makepad_web_types::BorderStyle::Solid; 4];
        frame_style.border_color = [Color::BLACK; 4];
        let mut iframe = LayoutInputNode::element(2, "iframe", ComputedStyle { box_style: frame_style, ..Default::default() }, vec![]);
        if let LayoutInputNode::Element { intrinsic_size, .. } = &mut iframe { *intrinsic_size = Some(Size::new(300.0, 150.0)); }
        let root = block(1, 100.0, 100.0, Color::WHITE, vec![iframe]);
        let mut tree = compute_layout(&root, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
        let green = Color::rgb(0, 128, 0);
        tree.subframes.insert(LayoutNodeId(2), child_doc(green));
        let list = build_display_list(&tree, tree.viewport);
        let scrolls: Vec<u64> = list.items.iter().filter_map(|i| match i {
            DisplayItem::PushScroll { id, .. } => Some(id.0), _ => None }).collect();
        assert_eq!(scrolls, vec![0, 3 << 32], "the child viewport scrolls under its own namespaced id");
        let fb = rasterize_display_list(&list, &Default::default());
        assert_eq!(fb.pixel(6, 6), Color::rgb(255, 0, 0), "child content sits at the content-box origin");
        assert_eq!(fb.pixel(30, 30), green, "the child canvas fills the content box");
        assert_eq!(fb.pixel(2, 2), Color::BLACK, "the iframe border stays the parent's");
        assert_eq!(fb.pixel(30, 37), Color::BLACK, "the taller child is clipped at the content edge");
        assert_eq!(fb.pixel(60, 60), Color::WHITE, "nothing leaks outside the iframe");
        tree.subframes.insert(LayoutNodeId(2), child_doc(Color::TRANSPARENT));
        let fb = rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
        assert_eq!(fb.pixel(30, 30), Color::WHITE, "a child without a background shows its parent through");
    }

    #[test]
    fn nested_frame_isolation_preserves_same_origin_canvas() {
        let size = Size::new(40., 30.);
        let green = Color::rgb(10, 200, 30);
        let red = Color::rgb(255, 0, 0);
        let frame = || {
            let mut f = block(2, 40., 30., Color::TRANSPARENT, vec![]);
            if let LayoutInputNode::Element { tag, intrinsic_size, .. } = &mut f {
                *tag = "iframe".into();
                *intrinsic_size = Some(size);
            }
            f
        };
        let positioned = |id, position| {
            let mut item = block(id, 2., 2., Color::BLACK, vec![]);
            if let LayoutInputNode::Element { style, .. } = &mut item {
                style.box_style.position = position;
                style.box_style.inset.top = LengthOrAuto::px(0.);
            }
            item
        };
        use makepad_web_css::Position;
        let mut root = block(1, 40., 30., Color::WHITE, vec![positioned(3, Position::Fixed), positioned(4, Position::Sticky), frame()]);
        if let LayoutInputNode::Element { style, .. } = &mut root {
            style.box_style.ext.get_or_insert_with(Default::default).filter_css = Some("url(#f)".into());
        }
        let mut parent = compute_layout(&root, size, &mut FixedTextMeasurer);
        let mut middle = compute_layout(&block(1, 40., 30., green, vec![frame()]), size, &mut FixedTextMeasurer);
        let mut leaf = child_doc(Color::TRANSPARENT);
        Arc::make_mut(&mut leaf).cross_origin_to_parent = true;
        middle.subframes.insert(LayoutNodeId(2), leaf);
        parent.subframes.insert(LayoutNodeId(2), Arc::new(middle));
        for cross in [false, true] {
            Arc::make_mut(parent.subframes.get_mut(&LayoutNodeId(2)).unwrap()).cross_origin_to_parent = cross;
            let check = |list: makepad_web_types::DisplayList, path: &str| {
                let mut filtered = false;
                let mut seen = (false, false);
                for item in list.items {
                    match item {
                        DisplayItem::PushSvgFilter { .. } => filtered = true,
                        DisplayItem::PopFilter => filtered = false,
                        DisplayItem::FillRect { color, .. } if color == green => {
                            assert_eq!(filtered, !cross, "{path}: middle canvas"); seen.0 = true;
                        }
                        DisplayItem::FillRect { color, .. } if color == red => {
                            assert!(!filtered, "{path}: cross-origin grandchild"); seen.1 = true;
                        }
                        _ => {}
                    }
                }
                assert_eq!(seen, (true, true));
            };
            check(build_display_list(&parent, size), "full");
            let index = crate::PaintIndex::build(&parent);
            let window = crate::build_display_list_windowed(&parent, &index, size, Size::default());
            assert!(window.fixed_transform_indices.is_empty() && window.sticky_transform_slots.is_empty());
            assert!(window.has_clipped_fixed && window.has_nonroot_sticky_in_window && window.has_fixed_bg_in_window);
            check(window.list, "windowed");
        }
        // The same cross-origin child in an ordinary scroll window preserves both patch slots.
        if let LayoutInputNode::Element { style, .. } = &mut root { style.box_style.ext = None; }
        let mut plain = compute_layout(&root, size, &mut FixedTextMeasurer);
        plain.subframes = parent.subframes;
        let index = crate::PaintIndex::build(&plain);
        let window = crate::build_display_list_windowed(&plain, &index, size, Size::default());
        assert_eq!((window.fixed_transform_indices.len(), window.sticky_transform_slots.len()), (1, 1));
        assert!(window.can_shift_scroll(size, makepad_web_types::Point::ZERO));
    }

    /// An iframe that clips its own overflow to the same rounded content box the child document
    /// is clipped to pushes that clip once, and still clips the child's corners.
    #[test]
    fn subframe_deduplicates_identical_overflow_clip_content_box_radii() {
        use makepad_web_css::{LengthPercentage, Overflow};
        let frame = |overflow: Overflow| {
            let mut bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(40.0), height: LengthOrAuto::px(30.0),
                overflow_x: overflow, overflow_y: overflow, ..Default::default() };
            bs.border_width = EdgeSizes::all(5.0);
            bs.border_style = [makepad_web_types::BorderStyle::Solid; 4];
            bs.border_color = [Color::BLACK; 4];
            bs.border_radius = std::array::from_fn(|_| LengthPercentage::Px(15.0));
            let mut iframe = LayoutInputNode::element(2, "iframe", ComputedStyle { box_style: bs, ..Default::default() }, vec![]);
            if let LayoutInputNode::Element { intrinsic_size, .. } = &mut iframe { *intrinsic_size = Some(Size::new(300.0, 150.0)); }
            let mut tree = compute_layout(&block(1, 100.0, 100.0, Color::WHITE, vec![iframe]), Size::new(100.0, 100.0), &mut FixedTextMeasurer);
            tree.subframes.insert(LayoutNodeId(2), child_doc(Color::rgb(0, 128, 0)));
            build_display_list(&tree, tree.viewport)
        };
        let content = makepad_web_types::Rect::new(5.0, 5.0, 40.0, 30.0);
        let clips = |list: &makepad_web_types::DisplayList| list.items.iter().filter(|i| matches!(i,
            DisplayItem::PushClip { rect, radii } if *rect == content && *radii != makepad_web_types::BorderRadii::ZERO)).count();
        let hidden = frame(Overflow::Hidden);
        assert_eq!(clips(&hidden), 1, "overflow: hidden and the child document share one rounded content-box clip");
        assert_eq!(clips(&frame(Overflow::Visible)), 1, "a visible iframe still clips its child document");
        let fb = rasterize_display_list(&hidden, &Default::default());
        assert_eq!(fb.pixel(25, 20), Color::rgb(0, 128, 0), "the child fills the content box");
        assert_ne!(fb.pixel(6, 6), Color::rgb(0, 128, 0), "the rounded corner still clips the child");
    }
}
