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
use crate::painter::{build_items_at_depth, root_wraps_canvas, visible};
use crate::painter_box::own_overflow_clip_is;
use makepad_web_layout::{PaintNode, PaintableTree};
use makepad_web_types::{BorderRadii, DisplayItem, DisplayList, Rect, ScrollId, Size};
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
///
/// The child's text runs intern their text and fonts straight into the parent's `texts`, so the
/// spliced items need no remapping.
fn emit_subframe(parent_node: &PaintNode, child_tree: &PaintableTree, depth: u8, texts: &mut DisplayList,
    out: &mut Vec<DisplayItem>, isolate: &mut Vec<Range<usize>>) {
    let cb = parent_node.content_rect();
    let viewport = parent_node.content_box;
    let zoom = parent_node.style.inherited.effective_zoom() as f32;
    if depth >= MAX_SUBFRAME_PAINT_DEPTH || !(cb.width > 0.0 && cb.height > 0.0) || child_tree.nodes.is_empty() {
        return;
    }
    if !visible(&parent_node.style) {
        return;
    }
    let mut child_isolate = Vec::new();
    let size = Size::new(viewport.width, viewport.height);
    let mut items = build_items_at_depth(child_tree, size, depth + 1, &mut child_isolate, texts);
    // Only the page's own viewport has a surface to draw its bars.
    crate::painter_box::root_scrollbars(child_tree, size).paint(Rect::new(0.0, 0.0, size.width, size.height),
        child_tree.content_size, child_tree.viewport_scroll, &mut items);
    let (items, remapped) = isolate_cross_origin_mapped(items, &child_isolate);
    let content_radii = content_radii_of(radii(&parent_node.style, parent_node.border_box), parent_node.border_box, cb);
    // The iframe's own `overflow: clip` at its content box is already open around this slot.
    let clip = !own_overflow_clip_is(parent_node, cb, content_radii);
    if clip {
        out.push(DisplayItem::PushClip { rect: cb, radii: content_radii });
    }
    out.push(DisplayItem::PushTransform([zoom, 0.0, 0.0, zoom, cb.x, cb.y]));
    let splice_start = out.len();
    let bg = child_tree.canvas_background;
    let wrapped = child_tree.nodes.first().is_some_and(root_wraps_canvas);
    if child_tree.canvas_background_node.is_some() && !wrapped && bg.a > 0 {
        out.push(DisplayItem::FillRect { rect: Rect::new(0.0, 0.0, viewport.width, viewport.height), color: bg, radii: BorderRadii::ZERO });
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

/// Hit regions share the painted box's coordinate stack. Transparent parent boxes
/// still receive input. Pages without independent children emit no routing data.
pub(crate) fn emit_hit_region(tree: &PaintableTree, n: &PaintNode, rect: Rect, out: &mut Vec<DisplayItem>) {
    if tree.embedded_surfaces.is_empty() || !visible(&n.style)
        || n.style.inherited.pointer_events == makepad_web_css::PointerEvents::None { return; }
    out.push(DisplayItem::SurfaceHitRegion { surface_id: makepad_web_types::SurfaceId::LOCAL, rect, radii: radii(&n.style, rect) });
}

/// Paints the child document of box `index`, when it is an `<iframe>` with one laid out.
pub(crate) fn emit_node_subframe_mapped(tree: &PaintableTree, index: usize, depth: u8, texts: &mut DisplayList,
    out: &mut Vec<DisplayItem>, isolate: &mut Vec<Range<usize>>) {
    if tree.subframes.is_empty() && tree.embedded_surfaces.is_empty() { return; }
    let n = &tree.nodes[index];
    if let Some(&surface_id) = n.id.and_then(|id| tree.embedded_surfaces.get(&id)) {
        let rect = n.content_rect();
        if visible(&n.style) && rect.width > 0.0 && rect.height > 0.0 {
            let clip_radii = content_radii_of(radii(&n.style, n.border_box), n.border_box, rect);
            let start = out.len();
            out.push(DisplayItem::EmbedSurface { surface_id, rect, clip_radii });
            if n.style.inherited.pointer_events != makepad_web_css::PointerEvents::None {
                out.push(DisplayItem::SurfaceHitRegion { surface_id, rect, radii: clip_radii });
            } else {
                // An explicit empty input region also identifies a list with no hittable boxes.
                out.push(DisplayItem::SurfaceHitRegion { surface_id, rect: Rect::ZERO, radii: BorderRadii::ZERO });
            }
            isolate.push(start..out.len());
        }
        return;
    }
    if let Some(child) = n.id.and_then(|id| tree.subframes.get(&id)) {
        emit_subframe(n, child, depth, texts, out, isolate);
    }
}

#[cfg(test)]
mod tests {
    use crate::{build_display_list, rasterize_display_list};
    use makepad_web_css::{BoxStyle, ComputedStyle, Display, LengthOrAuto};
    use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
    use makepad_web_types::{Color, DisplayItem, EdgeSizes, FixedTextMeasurer, FontSpec, Size};
    use std::sync::Arc;

    fn block(id: u32, w: f32, h: f32, bg: Color, children: Vec<LayoutInputNode>) -> LayoutInputNode {
        let bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(w), height: LengthOrAuto::px(h), ..Default::default() }.with_paint(|g| g.background_color = bg);
        LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, children)
    }

    fn child_doc(bg: Color) -> Arc<PaintableTree> {
        let square = block(11, 10.0, 10.0, Color::rgb(255, 0, 0), vec![]);
        Arc::new(compute_layout(&block(10, 40.0, 200.0, bg, vec![square]), Size::new(40.0, 30.0), &mut FixedTextMeasurer))
    }

    #[test]
    fn viewport_and_element_scrollbars_paint_between_padding_and_border() {
        use makepad_web_css::{Overflow, PropId};
        let viewport = Size::new(64., 54.);
        let render = |frame| {
            let mut styled = ComputedStyle::default().anonymous_block();
            let inherited = Arc::make_mut(&mut styled.inherited);
            Arc::make_mut(inherited.ext.get_or_insert_with(Default::default))
                .set_extra(PropId::ScrollbarColor, Some("red blue".into()));
            let large = block(4, 120., 100., Color::TRANSPARENT, vec![]);
            let (mut child, doc) = if frame {
                let html = LayoutInputNode::element(3, "html", styled, vec![large]);
                let doc = compute_layout(&html, Size::new(60., 50.), &mut FixedTextMeasurer);
                assert_eq!(doc.viewport, Size::new(48., 38.));
                let frame = LayoutInputNode::element(2, "iframe", ComputedStyle::default().anonymous_block(), vec![]);
                (frame, Some(doc))
            } else {
                styled.box_style.overflow_x = Overflow::Scroll;
                styled.box_style.overflow_y = Overflow::Scroll;
                (LayoutInputNode::element(2, "div", styled, vec![large]), None)
            };
            if let LayoutInputNode::Element { style, replaced, .. } = &mut child {
                let style = Arc::make_mut(style);
                if frame { replaced.intrinsic_size = Some(Size::new(300., 150.)); }
                let bs = &mut style.box_style;
                bs.width = LengthOrAuto::px(60.);
                bs.height = LengthOrAuto::px(50.);
                bs.border_width = EdgeSizes::all(2.);
                bs.paint_mut().border_style = [makepad_web_types::BorderStyle::Solid; 4];
                bs.paint_mut().border_color = [Color::BLACK; 4];
            }
            let root = block(1, 64., 54., Color::WHITE, vec![child]);
            let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
            if let Some(doc) = doc { tree.subframes.insert(LayoutNodeId(2), Arc::new(doc)); }
            rasterize_display_list(&build_display_list(&tree, viewport), &Default::default())
        };
        let reference = render(false);
        assert_eq!(reference.pixel(61, 3), Color::rgb(255, 0, 0));
        assert_eq!(reference.pixel(3, 51), Color::rgb(255, 0, 0));
        assert_eq!(reference.pixel(49, 39), Color::WHITE);
        assert_eq!(render(true), reference);
    }

    #[test]
    fn child_document_paints_clipped_inside_the_iframe_content_box() {
        let mut frame_style = BoxStyle { display: Display::Block, width: LengthOrAuto::px(40.0),
            height: LengthOrAuto::px(30.0), ..Default::default() };
        frame_style.border_width = EdgeSizes::all(5.0);
        frame_style.paint_mut().border_style = [makepad_web_types::BorderStyle::Solid; 4];
        frame_style.paint_mut().border_color = [Color::BLACK; 4];
        let mut iframe = LayoutInputNode::element(2, "iframe", ComputedStyle { box_style: frame_style, ..Default::default() }, vec![]);
        if let LayoutInputNode::Element { replaced, .. } = &mut iframe { replaced.intrinsic_size = Some(Size::new(300.0, 150.0)); }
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
    fn zoomed_frame_keeps_a_local_viewport_and_scales_its_canvas() {
        let mut frame = block(2, 40., 30., Color::TRANSPARENT, vec![]);
        if let LayoutInputNode::Element { tag, style, replaced, .. } = &mut frame {
            let style = Arc::make_mut(style);
            *tag = "iframe".into();
            replaced.intrinsic_size = Some(Size::new(300., 150.));
            style.box_style.ext.get_or_insert_with(Default::default).set_extra(makepad_web_css::PropId::Zoom, Some("2".into()));
        }
        let root = block(1, 100., 100., Color::WHITE, vec![frame]);
        let mut tree = compute_layout(&root, Size::new(100., 100.), &mut FixedTextMeasurer);
        let node = tree.find(LayoutNodeId(2)).unwrap();
        assert_eq!((node.content_box.width, node.content_box.height), (40., 30.));
        assert_eq!((node.border_box.width, node.border_box.height), (80., 60.));
        let green = Color::rgb(0, 128, 0);
        tree.subframes.insert(LayoutNodeId(2), child_doc(green));
        let fb = rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
        assert_eq!(fb.pixel(19, 19), Color::rgb(255, 0, 0));
        assert_eq!(fb.pixel(79, 59), green);
        assert_eq!(fb.pixel(80, 60), Color::WHITE);
    }

    #[test]
    fn nested_frame_isolation_preserves_same_origin_canvas() {
        let size = Size::new(40., 30.);
        let green = Color::rgb(10, 200, 30);
        let red = Color::rgb(255, 0, 0);
        let frame = || {
            let mut f = block(2, 40., 30., Color::TRANSPARENT, vec![]);
            if let LayoutInputNode::Element { tag, replaced, .. } = &mut f {
                *tag = "iframe".into();
                replaced.intrinsic_size = Some(size);
            }
            f
        };
        let positioned = |id, position| {
            let mut item = block(id, 2., 2., Color::BLACK, vec![]);
            if let LayoutInputNode::Element { style, .. } = &mut item {
                let style = Arc::make_mut(style);
                style.box_style.position = position;
                style.box_style.pos_mut().inset.top = LengthOrAuto::px(0.);
            }
            item
        };
        use makepad_web_css::Position;
        let mut root = block(1, 40., 30., Color::WHITE, vec![positioned(3, Position::Fixed), positioned(4, Position::Sticky), frame()]);
        if let LayoutInputNode::Element { style, .. } = &mut root {
            let style = Arc::make_mut(style);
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
                        DisplayItem::PushSvgFilter(_) => filtered = true,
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
        if let LayoutInputNode::Element { style, .. } = &mut root { Arc::make_mut(style).box_style.ext = None; }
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
            bs.paint_mut().border_style = [makepad_web_types::BorderStyle::Solid; 4];
            bs.paint_mut().border_color = [Color::BLACK; 4];
            bs.paint_mut().border_radius = std::array::from_fn(|_| LengthPercentage::Px(15.0));
            let mut iframe = LayoutInputNode::element(2, "iframe", ComputedStyle { box_style: bs, ..Default::default() }, vec![]);
            if let LayoutInputNode::Element { replaced, .. } = &mut iframe { replaced.intrinsic_size = Some(Size::new(300.0, 150.0)); }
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

    /// A child document's text runs intern into the parent list's font table and text arena,
    /// so every run of the composed list resolves to its own document's text and face.
    #[test]
    fn subframe_text_runs_resolve_in_the_parent_list_tables() {
        let styled = |id, family: &str, w, h, children| {
            let box_style = BoxStyle { display: Display::Block, width: LengthOrAuto::px(w), height: LengthOrAuto::px(h), ..Default::default() };
            let mut style = ComputedStyle { box_style, ..Default::default() };
            let inh = Arc::make_mut(&mut style.inherited);
            (inh.font_size, inh.color, inh.font_family) = (10.0, Color::BLACK, FontSpec::families_from_strs(&[family]));
            LayoutInputNode::element(id, "div", style, children)
        };
        let size = Size::new(40.0, 30.0);
        let child = compute_layout(&styled(1, "Child Face", 40.0, 30.0, vec![LayoutInputNode::text(2, "inner")]), size, &mut FixedTextMeasurer);
        let mut frame = styled(3, "Parent Face", 40.0, 30.0, vec![]);
        if let LayoutInputNode::Element { tag, replaced, .. } = &mut frame {
            *tag = "iframe".into();
            replaced.intrinsic_size = Some(size);
        }
        let root = styled(1, "Parent Face", 100.0, 100.0, vec![LayoutInputNode::text(2, "outer"), frame]);
        let mut tree = compute_layout(&root, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
        tree.subframes.insert(LayoutNodeId(3), Arc::new(child));
        let index = crate::PaintIndex::build(&tree);
        let windowed = crate::build_display_list_windowed(&tree, &index, tree.viewport, Size::default()).list;
        for (list, path) in [(build_display_list(&tree, tree.viewport), "full"), (windowed, "windowed")] {
            let runs: Vec<(&str, Option<&str>)> = list.text_runs().map(|r| (r.text, r.font.families.first().map(|f| &**f))).collect();
            assert!(runs.iter().any(|&(text, face)| text.contains("outer") && face == Some("Parent Face")), "{path}: {runs:?}");
            assert!(runs.iter().any(|&(text, face)| text.contains("inner") && face == Some("Child Face")), "{path}: {runs:?}");
            assert!(list.items.iter().all(|item| !matches!(item, DisplayItem::TextRun { font_id, .. } if list.font(*font_id).is_none())),
                "{path}: every run names a font of the composed list");
        }
    }
}
