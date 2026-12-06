//! Turns the paint-order list into a `DisplayList`.
//!
//! Coordinates are document pixels. Scrolling is left to the renderer:
//! everything sits inside `PushScroll { id: ScrollId(0), offset }` for the
//! viewport, and the contents of a scrollable box inside a `PushScroll`
//! with that box's own id, both of which move their content by `-offset`.
//! A fixed box is wrapped in a `PushTransform` that undoes the viewport's.

use crate::background::{backdrop, content_radii_of, decor, inner_radii, outline, radii};
use crate::effects::{box_clip_item, filter_bounds, filter_ops};
use crate::stacking::{build_ops, Op};
use crate::text_paint::TextPainter;
use makepad_web_css::{ComputedStyle, ObjectFit, ObjectPosition, Visibility};
use makepad_web_layout::{CollapsedSeg, LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{BorderRadii, BorderStyle, DisplayItem, DisplayList, EdgeSizes, FormControlKind, Point, Rect, ScrollId, Size};
use std::collections::HashMap;

/// The scroll id of a box: its node id plus one (zero is the viewport).
/// Anonymous boxes, which have no id, use their index above the id range.
pub fn scroll_id(tree: &PaintableTree, index: usize) -> ScrollId {
    match tree.nodes[index].id {
        Some(id) => ScrollId(id.0 as u64 + 1),
        None => ScrollId((1u64 << 32) + index as u64),
    }
}

pub(crate) fn visible(style: &ComputedStyle) -> bool {
    style.inherited.visibility == Visibility::Visible
}

fn fit_object(content: Rect, intrinsic: Option<Size>, fit: ObjectFit, position: &ObjectPosition) -> Rect {
    let available = Size::new(content.width, content.height);
    let size = match (fit, intrinsic) {
        (ObjectFit::Fill, _) | (_, None) => available,
        (ObjectFit::None, Some(natural)) => natural,
        (_, Some(natural)) if natural.width > 0.0 && natural.height > 0.0 => {
            let x = content.width / natural.width;
            let y = content.height / natural.height;
            let scale = match fit {
                ObjectFit::Cover => x.max(y),
                ObjectFit::ScaleDown => x.min(y).min(1.0),
                _ => x.min(y),
            };
            Size::new(natural.width * scale, natural.height * scale)
        }
        (ObjectFit::ScaleDown, Some(natural)) => Size::new(
            natural.width.min(content.width), natural.height.min(content.height),
        ),
        _ => available,
    };
    Rect::new(content.x + position.x.resolve(content.width - size.width),
              content.y + position.y.resolve(content.height - size.height), size.width, size.height)
}

fn text_control(kind: &FormControlKind) -> bool {
    matches!(kind, FormControlKind::Button { .. } | FormControlKind::TextInput { .. } | FormControlKind::Select { .. })
}

/// True when a form control is drawn with its native look. A button, text field or select with
/// an author background or border, and any control with `appearance: none`, is its CSS box
/// instead (CSS UI 4 §7.2).
pub(crate) fn has_face(bs: &makepad_web_css::BoxStyle, kind: &FormControlKind) -> bool {
    !bs.appearance_none && !(text_control(kind) && bs.author_face)
}

fn content(n: &PaintNode, out: &mut Vec<DisplayItem>) {
    if !visible(&n.style) {
        return;
    }
    let bs = &n.style.box_style;
    if let PaintContent::Form(kind) = &n.content {
        if !bs.backdrop_filter.is_empty() {
            backdrop(bs, n.border_box, radii(&n.style, n.border_box), out);
        }
        // Without its native look only the text of a text control is left of the control itself.
        let face = has_face(bs, kind);
        if face || text_control(kind) {
            out.push(DisplayItem::FormControl {
                rect: n.border_box,
                kind: kind.clone(),
                font_size: n.style.inherited.font_size,
                disabled: false,
                face,
                accent: n.style.inherited.accent_color,
                ink: n.style.inherited.color,
            });
        }
        return;
    }
    let area = n.content_box;
    let rect = fit_object(area, n.intrinsic_size, bs.object_fit, &bs.object_position);
    let item = match n.content {
        PaintContent::Image(image) => DisplayItem::DrawImage { rect, image },
        PaintContent::Svg(svg) => DisplayItem::DrawSvg { rect, svg },
        PaintContent::Canvas(canvas) => DisplayItem::DrawCanvas { rect, canvas },
        _ => return,
    };
    let radii = content_radii(n);
    let overflows = area.x - rect.x > 1e-3 || area.y - rect.y > 1e-3
        || rect.right() - area.right() > 1e-3 || rect.bottom() - area.bottom() > 1e-3;
    // The usual overflow clip is at the padding edge, before scrolling.
    // Reuse it only when it already clips the same content rectangle.
    let already_clipped = bs.clip_axes() == (true, true) && n.parent.is_some()
        && n.padding_box == area && n.scroll_offset == Point::ZERO;
    let clip = radii != BorderRadii::ZERO || (overflows && !already_clipped);
    if clip {
        out.push(DisplayItem::PushClip { rect: area, radii });
    }
    out.push(item);
    if clip {
        out.push(DisplayItem::PopClip);
    }
}

/// The radii of the content edge of a box.
fn content_radii(n: &PaintNode) -> BorderRadii {
    content_radii_of(radii(&n.style, n.border_box), n.border_box, n.content_box)
}

pub(crate) fn overflow_clip(n: &PaintNode) -> (Rect, BorderRadii) {
    let (clip_x, clip_y) = n.style.box_style.clip_axes();
    let mut rect = n.padding_box;
    if clip_x && clip_y {
        return (rect, inner_radii(&n.style, radii(&n.style, n.border_box)));
    }
    if !clip_x { (rect.x, rect.width) = (-1.0e6, 2.0e6); }
    if !clip_y { (rect.y, rect.height) = (-1.0e6, 2.0e6); }
    (rect, BorderRadii::ZERO)
}

/// The same grid line can be reconstructed as a run's start, start + length,
/// or strip start + half width. Coalesce only floating-point roundoff from
/// those additions. Integer grid coordinates already compare exactly.
fn grid_coordinates(values: &mut [(f32, f32)]) -> HashMap<u32, u32> {
    let mut keys = HashMap::new();
    if values.iter().all(|(v, _)| v.fract() == 0.) { return keys; }
    values.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut anchor = values[0];
    for &(v, error) in values.iter() {
        if v - anchor.0 > error + anchor.1 { anchor = (v, error); }
        let key = (v + 0.).to_bits();
        keys.insert(key, (anchor.0 + 0.).to_bits());
    }
    keys
}

fn table_edges(edges: &[CollapsedSeg], out: &mut Vec<DisplayItem>) {
    // At an L joint the grid runs end on each other's centre lines. Give
    // the horizontal run the corner square, and butt the vertical up to it.
    let endpoints = |e: &CollapsedSeg| {
        let r = e.rect;
        if e.horizontal {
            let y = r.y + r.height * 0.5;
            [Point::new(r.x, y), Point::new(r.right(), y)]
        } else {
            let x = r.x + r.width * 0.5;
            [Point::new(x, r.y), Point::new(x, r.bottom())]
        }
    };
    let (mut xs, mut ys) = (Vec::new(), Vec::new());
    if edges.iter().flat_map(endpoints).any(|p| p.x.fract() != 0. || p.y.fract() != 0.) {
        for e in edges {
            let r = e.rect;
            let ex = f32::EPSILON * (r.x.abs() + r.width);
            let ey = f32::EPSILON * (r.y.abs() + r.height);
            for p in endpoints(e) {
                xs.push((p.x, ex));
                ys.push((p.y, ey));
            }
        }
    }
    let (xs, ys) = (grid_coordinates(&mut xs), grid_coordinates(&mut ys));
    let keys = |e: &CollapsedSeg| endpoints(e).map(|p| {
        let (x, y) = ((p.x + 0.).to_bits(), (p.y + 0.).to_bits());
        (xs.get(&x).copied().unwrap_or(x), ys.get(&y).copied().unwrap_or(y))
    });
    let mut joints = HashMap::new();
    for edge in edges {
        for key in keys(edge) {
            let halves = joints.entry(key).or_insert([0.0, 0.0]);
            let slot = &mut halves[usize::from(edge.horizontal)];
            let width = if edge.horizontal { edge.rect.height } else { edge.rect.width };
            *slot = if *slot == 0.0 { width * 0.5 } else { -1.0 };
        }
    }
    for edge in edges {
        let mut rect = edge.rect;
        let [start, end] = keys(edge).map(|key| {
            let [v, h] = joints[&key];
            if v > 0.0 && h > 0.0 { if edge.horizontal { v } else { -h } } else { 0.0 }
        });
        if edge.horizontal {
            rect.x -= start;
            rect.width += start + end;
        } else {
            rect.y -= start;
            rect.height += start + end;
        }
        if rect.width <= 0.0 || rect.height <= 0.0 { continue; }
        if edge.style == BorderStyle::Solid {
            out.push(DisplayItem::FillRect { rect, color: edge.color, radii: BorderRadii::ZERO });
        } else {
            let mut widths = EdgeSizes::ZERO;
            let mut styles = [BorderStyle::None; 4];
            if edge.horizontal {
                widths.top = rect.height;
                styles[0] = edge.style;
            } else {
                widths.left = rect.width;
                styles[3] = edge.style;
            }
            out.push(DisplayItem::Border { rect, widths, colors: [edge.color; 4], styles, radii: BorderRadii::ZERO });
        }
    }
}

/// Builds the display list of the whole document, back to front, in
/// CSS 2.1 Appendix E order. `viewport` is the size the list is drawn at.
///
/// Cost: one walk of the tree; nothing is culled.
pub fn build_display_list(tree: &PaintableTree, viewport: Size) -> DisplayList {
    let mut items = Vec::new();
    // The kind of each open `Push*`, to emit the matching pop.
    let mut open: Vec<DisplayItem> = Vec::new();
    // The source of each open mask, drawn after its content.
    let mut masks: Vec<Vec<DisplayItem>> = Vec::new();
    let mut text = TextPainter::default();
    for op in build_ops(tree) {
        match op {
            Op::PushRootScroll => {
                items.push(DisplayItem::PushScroll { id: ScrollId(0), offset: tree.viewport_scroll });
                open.push(DisplayItem::PopScroll);
            }
            Op::PushFixed => {
                let s = tree.viewport_scroll;
                items.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, s.x, s.y]));
                open.push(DisplayItem::PopTransform);
            }
            Op::PushSticky(i) => {
                let s = tree.sticky_offset(i);
                items.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, s.x, s.y]));
                open.push(DisplayItem::PopTransform);
            }
            Op::PushTransform(i) => {
                let m = tree.node_transform(i).expect("transform established by stacking");
                items.push(DisplayItem::PushTransform(m));
                open.push(DisplayItem::PopTransform);
            }
            Op::PushClip(i) => {
                let (rect, radii) = overflow_clip(&tree.nodes[i]);
                items.push(DisplayItem::PushClip { rect, radii });
                open.push(DisplayItem::PopClip);
            }
            Op::PushScroll(i) => {
                items.push(DisplayItem::PushScroll { id: scroll_id(tree, i), offset: tree.nodes[i].scroll_offset });
                open.push(DisplayItem::PopScroll);
            }
            Op::PushOpacity(i) => {
                items.push(DisplayItem::PushOpacity(tree.nodes[i].style.box_style.opacity.clamp(0.0, 1.0)));
                open.push(DisplayItem::PopOpacity);
            }
            Op::PushFilter(i) => {
                let n = &tree.nodes[i];
                let ops = filter_ops(&n.style.box_style.filter);
                items.push(DisplayItem::PushFilter { bounds: filter_bounds(n.border_box, &ops), ops });
                open.push(DisplayItem::PopFilter);
            }
            Op::PushClipPath(i) => {
                let n = &tree.nodes[i];
                items.push(box_clip_item(&n.style.box_style, n.border_box).expect("clip path established by stacking"));
                open.push(DisplayItem::PopClip);
            }
            Op::PushMask(i) => {
                let n = &tree.nodes[i];
                let group = crate::mask::mask_group(n, n.style.box_style.mask().expect("mask established by stacking"));
                items.push(DisplayItem::PushMask { bounds: group.bounds });
                let mut source = vec![DisplayItem::MaskSource { luminance: group.luminance }];
                source.extend(group.source);
                masks.push(source);
                open.push(DisplayItem::PopMask);
            }
            Op::PushBlend(i) => {
                items.push(DisplayItem::PushGroup { blend: tree.nodes[i].style.box_style.mix_blend_mode, isolate: true });
                open.push(DisplayItem::PopGroup);
            }
            Op::PushIsolate => {
                items.push(DisplayItem::PushGroup { blend: makepad_web_types::BlendMode::Normal, isolate: true });
                open.push(DisplayItem::PopGroup);
            }
            Op::Pop => {
                let closer = open.pop();
                if closer == Some(DisplayItem::PopMask) {
                    items.extend(masks.pop().unwrap_or_default());
                }
                items.extend(closer);
            }
            Op::Decor(i) => {
                let n = &tree.nodes[i];
                // The renderer draws a form control with its native look whole, face and edge.
                if matches!(&n.content, PaintContent::Form(kind) if has_face(&n.style.box_style, kind)) {
                    continue;
                }
                // The canvas already shows the background it took.
                decor(&n.style, n.border_box, n.content_box, tree.canvas_background_node == Some(i), &mut items);
            }
            Op::InlineDecor { block, line, item } => {
                if let LineItem::InlineBox { node, rect } = &tree.nodes[block].lines[line].items[item] {
                    let n = &tree.nodes[*node];
                    // Use the inline's used border and padding insets on this fragment.
                    let border = n.border_box;
                    let content = n.content_box;
                    let fragment_content = Rect::new(
                        rect.x + (content.x - border.x), rect.y + (content.y - border.y),
                        (rect.width - (border.width - content.width)).max(0.0),
                        (rect.height - (border.height - content.height)).max(0.0),
                    );
                    decor(&n.style, *rect, fragment_content, false, &mut items);
                }
            }
            Op::Text { block, line, item } => {
                text.line_text(tree, (block, line, item), &mut items);
            }
            Op::Marker(i) => {
                if let Some(t) = &tree.nodes[i].marker {
                    text.marker(tree, t, &mut items);
                }
            }
            Op::Content(i) => content(&tree.nodes[i], &mut items),
            Op::TableEdges(i) => {
                let n = &tree.nodes[i];
                if visible(&n.style) { table_edges(&n.collapsed_edges, &mut items); }
            }
            Op::Outline { node, rect } => outline(&tree.nodes[node].style, rect, &mut items),
        }
    }
    DisplayList { viewport, content_size: tree.content_size, background: tree.canvas_background, items }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{
        BoxStyle, Display, Edges, LengthOrAuto, LengthPercentage, Overflow,
    };
    use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_types::{BorderStyle, CanvasHandle, Color, EdgeSizes, FixedTextMeasurer, FormControlKind};

    #[test]
    fn overflow_clip_preserves_the_visible_axis() {
        let block = |id, size, overflow_x, background_color, children| {
            let (w, h) = size;
            let bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(w),
                height: LengthOrAuto::px(h), overflow_x, background_color, ..Default::default() };
            LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, children)
        };
        let child = block(3, (150., 200.), Overflow::Visible, Color::BLACK, vec![]);
        let clip = block(2, (100., 100.), Overflow::Clip, Color::TRANSPARENT, vec![child]);
        let root = block(1, (200., 200.), Overflow::Visible, Color::WHITE, vec![clip]);
        let tree = compute_layout(&root, Size::new(200., 200.), &mut FixedTextMeasurer);
        let fb = crate::rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
        assert_eq!(fb.pixel(99, 199), Color::BLACK);
        assert_eq!(fb.pixel(100, 199), Color::WHITE);
        assert_eq!(crate::hit_test(&tree, Point::new(99., 199.)).unwrap().node, LayoutNodeId(3));
        assert_eq!(crate::hit_test(&tree, Point::new(100., 199.)).unwrap().node, LayoutNodeId(1));
    }

    #[test]
    fn object_fit_positions_and_clips_at_the_content_edge() {
        let natural = Some(Size::new(40.0, 20.0));
        let area = Rect::new(10.0, 20.0, 80.0, 80.0);
        let position = ObjectPosition { x: LengthPercentage::Percent(25.0), y: LengthPercentage::Percent(50.0) };
        for (fit, expected) in [
            (ObjectFit::Fill, area),
            (ObjectFit::Contain, Rect::new(10.0, 40.0, 80.0, 40.0)),
            (ObjectFit::Cover, Rect::new(-10.0, 20.0, 160.0, 80.0)),
            (ObjectFit::None, Rect::new(20.0, 50.0, 40.0, 20.0)),
            (ObjectFit::ScaleDown, Rect::new(20.0, 50.0, 40.0, 20.0)),
        ] {
            assert_eq!(fit_object(area, natural, fit, &position), expected, "{fit:?}");
        }
        assert_eq!(fit_object(area, Some(Size::new(160.0, 40.0)), ObjectFit::ScaleDown, &position),
                   Rect::new(10.0, 50.0, 80.0, 20.0), "scale-down also shrinks larger objects");
        assert_eq!(fit_object(area, None, ObjectFit::Contain, &position), area, "no natural dimensions");

        let style = BoxStyle {
            display: Display::Block, width: LengthOrAuto::px(80.0), height: LengthOrAuto::px(80.0),
            object_fit: ObjectFit::Cover, object_position: position, overflow_x: Overflow::Hidden,
            padding: Edges { left: LengthPercentage::Px(4.0), ..Default::default() }, ..Default::default()
        };
        let mut canvas = LayoutInputNode::element(2, "canvas", ComputedStyle { box_style: style, ..Default::default() }, vec![]);
        if let LayoutInputNode::Element { intrinsic_size, canvas, .. } = &mut canvas {
            *intrinsic_size = natural;
            *canvas = Some(CanvasHandle(1));
        }
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![canvas]);
        let tree = compute_layout(&root, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
        let area = tree.find(LayoutNodeId(2)).unwrap().content_box;
        let list = build_display_list(&tree, tree.viewport);
        let draw = list.items.iter().position(|item| matches!(item, DisplayItem::DrawCanvas { .. })).unwrap();
        assert_eq!(list.items[draw - 1], DisplayItem::PushClip { rect: area, radii: BorderRadii::ZERO },
                   "the padding clip alone would let the object paint under padding");
        assert_eq!(list.items[draw], DisplayItem::DrawCanvas {
            rect: Rect::new(area.x - 20.0, area.y, 160.0, 80.0), canvas: CanvasHandle(1),
        });
        assert_eq!(list.items[draw + 1], DisplayItem::PopClip);
    }

    #[test]
    fn collapsed_table_edges_close_the_frame_above_cell_backgrounds() {
        let bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(30.),
            height: LengthOrAuto::px(30.), background_color: Color::WHITE, ..Default::default() };
        let node = |id, children| LayoutInputNode::element(id, "div", ComputedStyle {
            box_style: bs.clone(), ..Default::default() }, children);
        let mut tree = compute_layout(&node(1, vec![node(2, vec![])]), Size::new(30., 30.), &mut FixedTextMeasurer);
        for (horizontal, rect) in [(true, Rect::new(5., 0., 20., 10.)),
            (true, Rect::new(5., 20., 20., 10.)), (false, Rect::new(0., 5., 10., 20.)),
            (false, Rect::new(20., 5., 10., 20.))] {
            tree.nodes[0].collapsed_edges.push(CollapsedSeg { horizontal, rect,
                style: BorderStyle::Solid, color: Color::BLACK });
        }
        let render = |tree: &PaintableTree| crate::rasterize_display_list(
            &build_display_list(tree, tree.viewport), &Default::default());
        let fb = render(&tree);
        for y in 0..30 {
            for x in 0..30 {
                let inner = (10..20).contains(&x) && (10..20).contains(&y);
                assert_eq!(fb.pixel(x, y), if inner { Color::WHITE } else { Color::BLACK });
            }
        }
        // A fractional table origin takes different f32 addition paths in
        // horizontal and vertical strips, even for one rectangular cell.
        for edge in &mut tree.nodes[0].collapsed_edges {
            edge.rect.x += 0.12;
            edge.rect.y += 0.12;
        }
        let fractional = render(&tree);
        for (x,y) in [(1,1),(29,1),(1,29),(29,29)] { assert_eq!(fractional.pixel(x,y), Color::BLACK); }
        tree.nodes[0].collapsed_edges[0].style = BorderStyle::Double;
        let fb = render(&tree);
        assert_eq!((fb.pixel(15, 1), fb.pixel(15, 5), fb.pixel(15, 8)),
            (Color::BLACK, Color::WHITE, Color::BLACK));
    }

    #[test]
    fn outline_paints_after_content_within_its_clip() {
        let block = |id, bs, children| LayoutInputNode::element(id, "div",
            ComputedStyle { box_style: bs, ..Default::default() }, children);
        let bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(30.),
            height: LengthOrAuto::px(20.), ..Default::default() };
        let child = block(4, BoxStyle { background_color: Color::WHITE, ..bs.clone() }, vec![]);
        let outlined = block(3, BoxStyle { outline_width: 2., outline_offset: -2.,
            outline_style: BorderStyle::Solid, outline_color: Color::BLACK, ..bs.clone() }, vec![child]);
        let clip = block(2, BoxStyle { width: LengthOrAuto::px(15.), overflow_x: Overflow::Clip,
            ..bs.clone() }, vec![outlined]);
        let tree = compute_layout(&block(1, bs, vec![clip]), Size::new(40., 25.), &mut FixedTextMeasurer);
        let list = build_display_list(&tree, tree.viewport);
        let fb = crate::rasterize_display_list(&list, &Default::default());
        assert_eq!(fb.pixel(14, 1), Color::BLACK, "descendant background is below the outline");
        assert_eq!(fb.pixel(15, 1), Color::WHITE, "ancestor clips the outline");
    }

    #[test]
    fn outline_follows_the_border_and_preserves_sharp_corners() {
        let mut style = ComputedStyle::default();
        let bs = &mut style.box_style;
        bs.border_width = EdgeSizes::all(1.0);
        bs.border_color = [Color::BLACK; 4];
        bs.border_style = [BorderStyle::Solid; 4];
        bs.border_radius[0] = LengthPercentage::Px(6.0);
        bs.outline_width = 2.0;
        bs.outline_style = BorderStyle::Dashed;
        bs.outline_color = Color::WHITE;
        bs.outline_offset = 3.0;
        let rect = Rect::new(10.0, 10.0, 40.0, 20.0);
        let mut items = Vec::new();
        decor(&style, rect, rect, false, &mut items);
        outline(&style, rect, &mut items);
        assert!(matches!(items[0], DisplayItem::Border { rect: border, .. } if border == rect));
        assert_eq!(items[1], DisplayItem::Border {
            rect: Rect::new(5.0, 5.0, 50.0, 30.0), widths: EdgeSizes::all(2.0), colors: [Color::WHITE; 4],
            styles: [BorderStyle::Dashed; 4], radii: BorderRadii { tl: 11.0, ..BorderRadii::ZERO },
        });
        items.clear();
        decor(&style, Rect::ZERO, Rect::ZERO, false, &mut items);
        outline(&style, Rect::ZERO, &mut items);
        assert!(matches!(items.as_slice(), [DisplayItem::Border { rect, .. }] if *rect == Rect::new(-5.0, -5.0, 10.0, 10.0)),
                "an empty border box can still have a visible outline");

        style.box_style.outline_offset = -4.0;
        style.box_style.width = LengthOrAuto::px(40.0);
        style.box_style.height = LengthOrAuto::px(20.0);
        style.box_style.display = Display::Block;
        style.box_style.overflow_x = Overflow::Hidden;
        let mut button = LayoutInputNode::element(2, "button", style, vec![]);
        if let LayoutInputNode::Element { form, .. } = &mut button {
            *form = Some(FormControlKind::Button { label: String::new(), pressed: false });
        }
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![button]);
        let tree = compute_layout(&root, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
        let border = tree.find(LayoutNodeId(2)).unwrap().border_box;
        let list = build_display_list(&tree, tree.viewport);
        let face = list.items.iter().position(|item| matches!(item, DisplayItem::FormControl { .. })).unwrap();
        assert!(matches!(list.items[face + 1], DisplayItem::Border { rect, radii, .. }
            if rect == Rect::new(border.x + 2.0, border.y + 2.0, border.width - 4.0, border.height - 4.0)
                && radii.tl == 4.0), "an inset outline is visible above the control's own border");
        assert!(!list.items.iter().any(|item| matches!(item, DisplayItem::PushClip { .. })),
                "a native control's own overflow cannot clip its decorations");
    }

    /// A 20 by 20 control of `kind` alone on a page: its items and its pixels.
    fn control(kind: FormControlKind, edit: impl FnOnce(&mut ComputedStyle)) -> (Vec<DisplayItem>, crate::RgbaFramebuffer) {
        let mut style = ComputedStyle::default();
        (style.box_style.display, style.box_style.width, style.box_style.height) = (Display::Block, LengthOrAuto::px(20.0), LengthOrAuto::px(20.0));
        edit(&mut style);
        let mut node = LayoutInputNode::element(2, "input", style, vec![]);
        if let LayoutInputNode::Element { form, .. } = &mut node {
            *form = Some(kind);
        }
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![node]);
        let list = build_display_list(&compute_layout(&root, Size::new(20.0, 20.0), &mut FixedTextMeasurer), Size::new(20.0, 20.0));
        let fb = crate::rasterize_display_list(&list, &Default::default());
        (list.items, fb)
    }

    fn look(items: &[DisplayItem]) -> Option<(bool, Option<Color>, Color)> {
        items.iter().find_map(|item| match item {
            DisplayItem::FormControl { face, accent, ink, .. } => Some((*face, *accent, *ink)),
            _ => None,
        })
    }

    #[test]
    fn appearance_none_checkbox_is_a_plain_box() {
        let (green, red, edge) = (Color::rgb(0, 128, 0), Color::rgb(255, 0, 0), Color::rgb(118, 118, 118));
        let checked = FormControlKind::Checkbox { checked: true };
        let (items, fb) = control(checked.clone(), |s| (s.box_style.appearance_none, s.box_style.background_color) = (true, green));
        assert_eq!(look(&items), None, "nothing of the native control is left");
        assert_eq!((fb.pixel(0, 0), fb.pixel(10, 10)), (green, green), "the box shows its background edge to edge");
        let (items, fb) = control(checked, |s| s.box_style.background_color = green);
        assert_eq!(look(&items), Some((true, None, Color::BLACK)));
        assert_eq!((fb.pixel(0, 0), fb.pixel(10, 10)), (edge, Color::rgb(0, 117, 255)), "the native face covers the box");
        // A text control without its face keeps its text, in the element's colour.
        let button = FormControlKind::Button { label: "ok".into(), pressed: false };
        let (items, fb) = control(button.clone(), |s| {
            (s.box_style.appearance_none, s.box_style.background_color) = (true, green);
            std::sync::Arc::make_mut(&mut s.inherited).color = red;
        });
        assert_eq!(look(&items), Some((false, None, red)));
        assert_eq!(fb.pixel(0, 0), green, "the face is not drawn over the background");
        let (items, _) = control(button.clone(), |s| s.box_style.author_face = true);
        assert_eq!(look(&items).map(|l| l.0), Some(false), "an author background or border takes the face off a button");
        let (items, _) = control(FormControlKind::Radio { checked: false }, |s| s.box_style.author_face = true);
        assert_eq!(look(&items).map(|l| l.0), Some(true), "but not off a radio button");
    }

    #[test]
    fn auto_outline_rings_a_control_without_its_face() {
        let ring = |s: &mut ComputedStyle| {
            let bs = &mut s.box_style;
            (bs.outline_width, bs.outline_style, bs.outline_auto, bs.outline_color) = (2.0, BorderStyle::Solid, true, Color::rgb(0, 0, 255));
        };
        let field = FormControlKind::TextInput { value: String::new(), placeholder: String::new(), password: false, focused: true, caret: 0 };
        let ringed = |items: &[DisplayItem]| items.iter().any(|item| matches!(item, DisplayItem::Border { .. }));
        let (items, _) = control(field.clone(), ring);
        assert!(!ringed(&items), "a native face shows focus in the face itself");
        let (items, fb) = control(field.clone(), |s| { ring(s); (s.box_style.author_face, s.box_style.outline_offset) = (true, -2.0); });
        assert!(ringed(&items), "an author-styled field keeps a focus ring");
        assert_eq!((fb.pixel(0, 0), fb.pixel(10, 10)), (Color::rgb(0, 0, 255), Color::WHITE), "the ring is drawn, around the box");
        let (items, _) = control(field, |s| { ring(s); s.box_style.outline_auto = false; });
        assert!(ringed(&items), "an author's own outline is drawn on a native control too");
    }

    #[test]
    fn accent_color_tints_checked_controls() {
        let (green, edge) = (Color::rgb(0, 128, 0), Color::rgb(118, 118, 118));
        let accented = |s: &mut ComputedStyle| std::sync::Arc::make_mut(&mut s.inherited).accent_color = Some(green);
        for kind in [FormControlKind::Checkbox { checked: true }, FormControlKind::Radio { checked: true }] {
            let (items, fb) = control(kind.clone(), accented);
            assert_eq!(look(&items), Some((true, Some(green), Color::BLACK)), "{kind:?}");
            assert_eq!((fb.pixel(0, 0), fb.pixel(10, 10)), (edge, green), "{kind:?}: the mark takes the accent, the edge stays");
        }
        let (_, fb) = control(FormControlKind::Checkbox { checked: false }, accented);
        assert_eq!(fb.pixel(10, 10), Color::WHITE, "an unchecked box shows no accent");
    }
}
