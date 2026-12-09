#![forbid(unsafe_code)]
//! Turns the paint-order list into a `DisplayList`.
//!
//! Coordinates are document pixels. Scrolling is left to the renderer:
//! everything sits inside `PushScroll { id: ScrollId(0), offset }` for the
//! viewport, and the contents of a scrollable box inside a `PushScroll`
//! with that box's own id, both of which move their content by `-offset`.
//! A fixed box is wrapped in a `PushTransform` that undoes the viewport's.

use crate::background::{
    backdrop, canvas_background, decor, inline_decor_sliced, inner_radii, inset_shadows, outline,
    outer_shadows, paint_background, radii, BgContext, LocalScroll,
};
use crate::background_clip::TextClipScope;
use crate::stacking::{build_ops, Op};
use crate::text_paint::TextPainter;
pub(crate) use crate::painter_box::{content, effective_scroll_offset, has_face, line_clamp_float_clip, overflow_clip};
use makepad_web_css::{BorderCollapse, ComputedStyle, Display, Float, Position, VerticalAlign, Visibility};
use makepad_web_layout::{CollapsedSeg, LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{BorderRadii, BorderStyle, DisplayItem, DisplayList, EdgeSizes, Point, Rect, ScrollId, Size};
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

pub(crate) fn emit_marker_image(n: &PaintNode, out: &mut Vec<DisplayItem>) {
    let Some((picture, rect)) = n.marker_image else { return };
    if !visible(&n.style) || rect.width <= 0.0 || rect.height <= 0.0 { return; }
    match picture {
        makepad_web_types::PictureRef::Image(image) => {
            let pixelated = crate::painter_box::pixelated(&n.style);
            if pixelated { out.push(DisplayItem::SetImageRendering { pixelated: true }); }
            out.push(DisplayItem::DrawImage { rect, image });
            if pixelated { out.push(DisplayItem::SetImageRendering { pixelated: false }); }
        }
        makepad_web_types::PictureRef::Svg(svg) => out.push(DisplayItem::DrawSvg { rect, svg }),
    }
}

pub(crate) fn emit_column_rules(n: &PaintNode, out: &mut Vec<DisplayItem>) {
    if !n.column_rules.is_empty() && visible(&n.style) { table_edges(&n.column_rules, out); }
}

pub(crate) fn first_line_styles(tree: &PaintableTree, mut block: usize) -> Option<(&ComputedStyle, &ComputedStyle)> {
    let in_flow = |c: usize| {
        let bs = &tree.nodes[c].style.box_style;
        !matches!(bs.position, Position::Absolute | Position::Fixed) && bs.float == Float::None
    };
    loop {
        let n = &tree.nodes[block];
        if let Some(fl) = n.style.box_style.ext.as_deref().and_then(|e| e.first_line.as_deref()) {
            return Some((&n.style, fl));
        }
        if n.id.is_some() { return None; }
        let parent = n.parent?;
        let p = &tree.nodes[parent];
        if !matches!(p.style.box_style.display, Display::Block | Display::InlineBlock | Display::FlowRoot
            | Display::ListItem | Display::TableCell | Display::TableCaption) {
            return None;
        }
        if p.children.iter().copied().find(|&c| in_flow(c)) != Some(block) { return None; }
        block = parent;
    }
}

pub(crate) fn first_line_bg_rect(tree: &PaintableTree, block: usize) -> Option<(&ComputedStyle, Rect)> {
    use makepad_web_types::{FontSpec, TextMeasurer};
    let n = &tree.nodes[block];
    let line = n.lines.first()?;
    let (parent, fl) = first_line_styles(tree, block)?;
    if !visible(&n.style) || (fl.box_style.background_color.a == 0 && !fl.box_style.has_background_image()) { return None; }
    if line.items.iter().any(|it| matches!(it, LineItem::InlineBox { node, .. }
        if tree.nodes[*node].id.is_none() && tree.nodes[*node].style.as_ref() == fl)) { return None; }
    let rects = line.items.iter().map(|it| match it {
        LineItem::InlineBox { rect, .. } => *rect, LineItem::Text(t) => t.rect,
        LineItem::Atomic { node } => tree.nodes[*node].border_box,
    });
    if n.style.inherited.writing_mode().is_vertical() {
        return Some((fl, rects.reduce(crate::background::union_rect).unwrap_or(line.rect)));
    }
    let (x0, x1) = rects.map(|r| (r.x, r.right()))
        .reduce(|(left, right), (x, end)| (left.min(x), right.max(end))).unwrap_or((line.rect.x, line.rect.right()));

    // A shifted descendant cannot supply the fictional inline box's baseline metrics.
    let all_inline_baseline = !line.items.iter().any(|it| matches!(it, LineItem::InlineBox { node, .. }
        if tree.nodes[*node].style.box_style.vertical_align != VerticalAlign::Baseline));
    let font = &fl.inherited;
    let metrics = line.items.iter().find_map(|it| {
        let LineItem::Text(t) = it else { return None };
        ((t.owner == block || all_inline_baseline) && (tree.fragment_font(t).size_px - font.font_size).abs() <= 0.01
            && tree.fragment_font(t).families == font.font_family)
            .then(|| (line.baseline - t.rect.y, t.rect.bottom() - line.baseline))
    });
    let (ascent, descent) = metrics.unwrap_or_else(|| {
        let m = crate::AhemTextMeasurer.font_metrics(&FontSpec {
            size_px: font.font_size, families: font.font_family.clone(), ..Default::default()
        });
        (m.ascent, m.descent)
    });
    let em_h = (ascent + descent).max(0.0);
    let half = (font.line_height_px(em_h) - em_h) * 0.5;
    let baseline_top = line.baseline - ascent;
    let y = match fl.box_style.vertical_align {
        VerticalAlign::Top => line.rect.y + half,
        VerticalAlign::Bottom => line.rect.bottom() - em_h - half,
        VerticalAlign::Baseline => baseline_top,
        VerticalAlign::Sub => baseline_top + font.font_size * 0.2,
        VerticalAlign::Super => baseline_top - font.font_size * 0.4,
        VerticalAlign::Length(v) => if std::ptr::eq(parent, &*n.style) { baseline_top } else { baseline_top - v },
        VerticalAlign::Middle => line.baseline - em_h * 0.5 - font.font_size * 0.25,
        VerticalAlign::TextTop => baseline_top + half,
        VerticalAlign::TextBottom => baseline_top - half,
    };
    Some((fl, Rect::new(x0, y, (x1 - x0).max(0.0), em_h)))
}

pub(crate) fn first_line_background(tree: &PaintableTree, block: usize, out: &mut Vec<DisplayItem>) {
    if let Some((fl, rect)) = first_line_bg_rect(tree, block) {
        paint_background(fl, rect, rect, BgContext::default(), out);
    }
}

pub(crate) fn first_line_gradient(tree: &PaintableTree, block: usize, style: &ComputedStyle) -> Option<ComputedStyle> {
    use makepad_web_css::{BackgroundImage, PropId};
    let ext = style.box_style.ext.as_deref()?;
    if ext.deferred_color(PropId::BackgroundImage).is_none()
        && !ext.extra(PropId::BackgroundImage).is_some_and(|s| s.to_ascii_lowercase().contains("currentcolor")) { return None; }
    let (parent, fl) = first_line_styles(tree, block)?;
    let color = fl.inherited.color;
    if color == parent.inherited.color || style.inherited.color != parent.inherited.color { return None; }
    let mut used = style.clone();
    std::sync::Arc::make_mut(&mut used.inherited).color = color;
    for image in &mut used.box_style.background_images {
        if let BackgroundImage::Gradient(g) = image {
            for stop in &mut g.stops {
                if stop.color == parent.inherited.color { stop.color = color; }
            }
        }
    }
    Some(used)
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

pub(crate) fn table_edges(edges: &[CollapsedSeg], out: &mut Vec<DisplayItem>) {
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

/// True when the root element's own graphical effects must also apply to the propagated canvas background.
pub(crate) fn root_wraps_canvas(root: &PaintNode) -> bool {
    let bs = &root.style.box_style;
    crate::software::svg_defs_bridge::has_clip(bs) || bs.mask().is_some() || bs.opacity < 1.0 || crate::software::svg_defs_bridge::has_filter(bs)
}

/// The canvas rectangle covering the viewport, scrollable document and root border box.
pub(crate) fn canvas_rect(tree: &PaintableTree, viewport: Size) -> Rect {
    let root = &tree.nodes[0];
    let x0 = 0.0f32.min(tree.viewport_scroll.x).min(root.border_box.x);
    let y0 = 0.0f32.min(tree.viewport_scroll.y).min(root.border_box.y);
    let x1 = viewport.width
        .max(tree.content_size.width)
        .max(tree.viewport_scroll.x + viewport.width)
        .max(root.border_box.right());
    let y1 = viewport.height
        .max(tree.content_size.height)
        .max(tree.viewport_scroll.y + viewport.height)
        .max(root.border_box.bottom());
    Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

/// Collects descendant `TableCell` indices for a table row or row-group.
pub(crate) fn table_cells(tree: &PaintableTree, i: usize, out: &mut Vec<usize>) {
    for &c in &tree.nodes[i].children {
        match tree.nodes[c].style.box_style.display {
            Display::TableCell => out.push(c),
            Display::TableRow | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup => {
                table_cells(tree, c, out);
            }
            _ => {}
        }
    }
}

/// Computes `BgContext` (`fixed` viewport origin, `local` scroll geometry, and `text` clip scope) for box `i`.
/// Fast-paths boxes with default attachment and clip to avoid O(depth) ancestor walks.
pub(crate) fn bg_context<'t>(
    tree: &'t PaintableTree,
    i: usize,
    inline_line: Option<(usize, usize)>,
    viewport: Size,
) -> BgContext<'t> {
    let n = &tree.nodes[i];
    let bs = &n.style.box_style;
    let Some(ext) = bs.ext.as_deref() else {
        return BgContext::default();
    };
    let attach = ext.extra(makepad_web_css::PropId::BackgroundAttachment);
    let wants_fixed = attach.is_some_and(|raw| raw.contains("fixed")) && bs.has_background_image();
    let wants_local = inline_line.is_none()
        && attach.is_some_and(|raw| raw.contains("local"))
        && (bs.background_color.a > 0 || bs.has_background_image());
    let wants_text_clip = crate::background_clip::has_special_bg_clip(bs);
    if !wants_fixed && !wants_local && !wants_text_clip {
        return BgContext::default();
    }
    let fixed_origin = if wants_fixed {
        let sticky_start = inline_line.map_or(i, |(b, _)| b);
        let mut degraded = false;
        let mut cur = Some(i);
        while let Some(a) = cur {
            let abs_bs = &tree.nodes[a].style.box_style;
            let blocks = if a == 0 {
                abs_bs.has_transform() || crate::software::svg_defs_bridge::has_backdrop_filter(abs_bs) || abs_bs.will_change(true)
            } else {
                abs_bs.establishes_abs_cb()
            };
            if blocks {
                degraded = true;
                break;
            }
            cur = tree.nodes[a].parent;
        }
        if degraded {
            None
        } else {
            let mut t = tree.scroll_translation(i);
            let mut s_cur = Some(sticky_start);
            while let Some(a) = s_cur {
                let s = crate::effects::sticky_offset(tree, a);
                t.x -= s.x;
                t.y -= s.y;
                s_cur = tree.nodes[a].parent;
            }
            Some(Rect::new(t.x, t.y, viewport.width, viewport.height))
        }
    } else {
        None
    };
    let local = if wants_local
        && i != 0
        && bs.is_scroll_container()
        && !matches!(n.content, PaintContent::Form(_) | PaintContent::Inline)
        && !matches!(
            bs.display,
            Display::TableRow
                | Display::TableRowGroup
                | Display::TableHeaderGroup
                | Display::TableFooterGroup
                | Display::TableColumn
                | Display::TableColumnGroup
        )
    {
        Some(LocalScroll {
            scroll_id: scroll_id(tree, i),
            scroll_offset: effective_scroll_offset(n),
            padding_box: n.padding_box,
            padding_radii: inner_radii(&n.style, radii(&n.style, n.border_box)),
            overflow_rect: n.overflow_rect,
            content_box: n.content_box,
        })
    } else {
        None
    };
    let text_clip = wants_text_clip.then(|| match inline_line {
        Some((block, line)) => TextClipScope::Inline { tree, block, line, node: i },
        None => TextClipScope::Block { tree, node: i },
    });
    BgContext { fixed_origin, local, text_clip }
}

/// Builds the display list of the whole document, back to front, in
/// CSS 2.1 Appendix E order. `viewport` is the size the list is drawn at.
///
/// Cost: one walk of the tree; nothing is culled.
pub fn build_display_list(tree: &PaintableTree, viewport: Size) -> DisplayList {
    let mut isolate = Vec::new();
    let mut list = build_display_list_at_depth(tree, viewport, 0, &mut isolate);
    list.items = crate::frame_isolation::isolate_cross_origin(list.items, &isolate);
    list
}

/// [`build_display_list`] for a document `depth` frames below the top-level one.
pub(crate) fn build_display_list_at_depth(tree: &PaintableTree, viewport: Size, depth: u8, isolate: &mut Vec<std::ops::Range<usize>>) -> DisplayList {
    let mut items = Vec::new();
    // The kind of each open `Push*`, to emit the matching pop.
    let mut open: Vec<DisplayItem> = Vec::new();
    // The source of each open mask, drawn after its content.
    let mut masks: Vec<Vec<DisplayItem>> = Vec::new();
    let mut text = TextPainter::default();
    let mut stitched = None;
    let root_wrapped = tree.nodes.first().is_some_and(root_wraps_canvas);
    let background = if root_wrapped { makepad_web_types::Color::WHITE } else if tree.canvas_background_node.is_some_and(|i| crate::background::has_bg_blend(&tree.nodes[i].style.box_style)) { makepad_web_types::Color::TRANSPARENT } else { tree.canvas_background };
    for op in build_ops(tree) {
        match op {
            Op::PushRootScroll => {
                items.push(DisplayItem::PushScroll { id: ScrollId(0), offset: tree.viewport_scroll });
                open.push(DisplayItem::PopScroll);
                if !root_wrapped {
                    if let Some(src) = tree.canvas_background_node {
                        let vp_origin = Rect::new(tree.viewport_scroll.x, tree.viewport_scroll.y, viewport.width, viewport.height);
                        canvas_background(&tree.nodes[src], &tree.nodes[0], canvas_rect(tree, viewport), vp_origin, false, &mut items);
                    }
                }
            }
            Op::PushFixed => {
                let s = tree.viewport_scroll;
                items.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, s.x, s.y]));
                open.push(DisplayItem::PopTransform);
            }
            Op::PushSticky(i) => {
                let s = crate::effects::sticky_offset(tree, i);
                items.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, s.x, s.y]));
                open.push(DisplayItem::PopTransform);
            }
            Op::PushScene3D => {
                items.push(DisplayItem::PushScene3D);
                open.push(DisplayItem::PopScene3D);
            }
            Op::PushTransform(i) => {
                let (push, pop) = crate::software::transform_3d::plane_items(tree, i).unwrap_or_else(|| {
                    let m = crate::effects::node_paint_transform(&tree.nodes[i]).expect("transform established by stacking");
                    (DisplayItem::PushTransform(m), DisplayItem::PopTransform)
                });
                items.push(push);
                open.push(pop);
            }
            Op::PushClip(i) => {
                let (rect, radii) = overflow_clip(&tree.nodes[i]);
                items.push(DisplayItem::PushClip { rect, radii });
                open.push(DisplayItem::PopClip);
            }
            Op::PushLineClampFloatClip(i) => {
                let rect = line_clamp_float_clip(&tree.nodes[i]);
                items.push(DisplayItem::PushClip { rect, radii: BorderRadii::ZERO });
                open.push(DisplayItem::PopClip);
            }
            Op::PushScroll(i) => {
                items.push(DisplayItem::PushScroll { id: scroll_id(tree, i), offset: effective_scroll_offset(&tree.nodes[i]) });
                open.push(DisplayItem::PopScroll);
            }
            Op::PushOpacity(i) => {
                items.push(DisplayItem::PushOpacity(tree.nodes[i].style.box_style.opacity.clamp(0.0, 1.0)));
                open.push(DisplayItem::PopOpacity);
            }
            Op::PushFilter(i) => {
                items.push(crate::software::svg_defs_bridge::filter_item(&tree.nodes[i], tree.nodes[i].border_box));
                open.push(DisplayItem::PopFilter);
            }
            Op::PushInlineFilter { node, bounds } => {
                items.push(crate::software::svg_defs_bridge::filter_item(&tree.nodes[node], bounds));
                open.push(DisplayItem::PopFilter);
            }
            Op::PushClipPath(i) => {
                let n = &tree.nodes[i];
                items.push(crate::software::svg_defs_bridge::clip_item(tree, i, n.border_box).expect("clip path established by stacking"));
                open.push(DisplayItem::PopClip);
            }
            Op::PushInlineClipPath { node, rect } => {
                items.push(crate::software::svg_defs_bridge::clip_item(tree, node, rect).expect("inline clip path established by stacking"));
                open.push(DisplayItem::PopClip);
            }
            Op::PushMask(i) => {
                let n = &tree.nodes[i];
                let mask = n.style.box_style.mask().expect("mask established by stacking");
                if let Some(item) = crate::software::svg_defs_bridge::mask_item(n, mask) {
                    items.push(item);
                    masks.push(Vec::new());
                    open.push(DisplayItem::PopMask);
                    continue;
                }
                let group = crate::mask::mask_group(n, mask);
                items.push(DisplayItem::PushMask { bounds: group.bounds });
                let mut source = vec![DisplayItem::MaskSource { luminance: group.luminance }];
                source.extend(group.source);
                masks.push(source);
                open.push(DisplayItem::PopMask);
            }
            Op::PushInlineMask { node, origin_box, clip_box } => {
                let n = &tree.nodes[node];
                let group = crate::mask::mask_group_sliced(
                    n,
                    n.style.box_style.mask().expect("mask established by stacking"),
                    origin_box,
                    clip_box,
                );
                items.push(DisplayItem::PushMask { bounds: group.bounds });
                let mut source = vec![DisplayItem::MaskSource { luminance: group.luminance }];
                source.extend(group.source);
                masks.push(source);
                open.push(DisplayItem::PopMask);
            }
            Op::ExtendInlineMask { node, origin_box, clip_box } => {
                let n = &tree.nodes[node];
                let group = crate::mask::mask_group_sliced(n, n.style.box_style.mask().expect("mask established by stacking"), origin_box, clip_box);
                if let (Some(DisplayItem::PushMask { bounds }), Some(source)) = (items.last_mut(), masks.last_mut()) {
                    *bounds = crate::mask::union(*bounds, group.bounds);
                    source.extend(group.source);
                }
            }
            Op::PushBlend(i) => {
                items.push(DisplayItem::PushGroup { blend: tree.nodes[i].style.box_style.mix_blend_mode, isolate: true });
                open.push(DisplayItem::PopGroup);
            }
            Op::PushIsolate => {
                items.push(DisplayItem::PushGroup { blend: makepad_web_types::BlendMode::Normal, isolate: true });
                open.push(DisplayItem::PopGroup);
            }
            Op::PushBackdropHost => {
                items.push(DisplayItem::PushGroup { blend: makepad_web_types::BlendMode::Normal, isolate: false });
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
                if i == 0 && root_wrapped {
                    if let Some(src) = tree.canvas_background_node {
                        let vp_origin = Rect::new(tree.viewport_scroll.x, tree.viewport_scroll.y, viewport.width, viewport.height);
                        canvas_background(&tree.nodes[src], n, canvas_rect(tree, viewport), vp_origin, true, &mut items);
                    }
                }
                // The renderer draws a form control with its native look whole, face and edge.
                if matches!(&n.content, PaintContent::Form(kind) if has_face(&n.style.box_style, kind)) {
                    continue;
                }
                let ctx = bg_context(tree, i, None, viewport);
                // CSS 2.1 §17.5.1: in the separated borders model, column/column-group and
                // row/row-group backgrounds show only behind their cells (not across
                // `border-spacing` gutters) and have no borders.
                if n.style.inherited.border_collapse == BorderCollapse::Separate
                    && matches!(
                        n.style.box_style.display,
                        Display::TableRow
                            | Display::TableRowGroup
                            | Display::TableHeaderGroup
                            | Display::TableFooterGroup
                            | Display::TableColumn
                            | Display::TableColumnGroup
                    )
                {
                    if visible(&n.style) {
                        let is_col = matches!(
                            n.style.box_style.display,
                            Display::TableColumn | Display::TableColumnGroup
                        );
                        let outer = radii(&n.style, n.border_box);
                        if !is_col {
                            outer_shadows(&n.style, n.border_box, outer, &mut items);
                            backdrop(&n.style.box_style, n.border_box, outer, &mut items);
                        }
                        if n.style.box_style.background_color.a > 0 || n.style.box_style.has_background_image() {
                            let mut cells = Vec::new();
                            if is_col {
                                if let Some(table_node) = n.parent {
                                    table_cells(tree, table_node, &mut cells);
                                }
                            } else {
                                table_cells(tree, i, &mut cells);
                            }
                            for c in cells {
                                let cell = &tree.nodes[c];
                                if cell.border_box.width <= 0.0 || cell.border_box.height <= 0.0 {
                                    continue;
                                }
                                let (clip_rect, clip_radii) = if is_col {
                                    let ix0 = cell.border_box.x.max(n.border_box.x);
                                    let iy0 = cell.border_box.y.max(n.border_box.y);
                                    let ix1 = cell.border_box.right().min(n.border_box.right());
                                    let iy1 = cell.border_box.bottom().min(n.border_box.bottom());
                                    if ix1 <= ix0 || iy1 <= iy0 {
                                        continue;
                                    }
                                    let r = Rect::new(ix0, iy0, ix1 - ix0, iy1 - iy0);
                                    let full = (ix0 - cell.border_box.x).abs() <= 0.5
                                        && (iy0 - cell.border_box.y).abs() <= 0.5
                                        && (ix1 - cell.border_box.right()).abs() <= 0.5
                                        && (iy1 - cell.border_box.bottom()).abs() <= 0.5;
                                    (r, if full { radii(&cell.style, cell.border_box) } else { BorderRadii::ZERO })
                                } else {
                                    (cell.border_box, radii(&cell.style, cell.border_box))
                                };
                                items.push(DisplayItem::PushClip { rect: clip_rect, radii: clip_radii });
                                paint_background(&n.style, n.border_box, n.content_box, ctx, &mut items);
                                items.push(DisplayItem::PopClip);
                            }
                        }
                        if !is_col {
                            inset_shadows(&n.style, n.border_box, outer, &mut items);
                        }
                    }
                    continue;
                }
                // The canvas already shows the background it took.
                let skip_bg = tree.canvas_background_node == Some(i);
                let virt = (n.fragment_count > 1).then(|| stitched.get_or_insert_with(|| crate::background::stitched_boxes(tree)).get(&i).copied()).flatten();
                if let Some(virt) = virt {
                    crate::background::block_decor_sliced(n, virt, skip_bg, i == 0, ctx, &mut items);
                } else {
                    decor(&n.style, n.border_box, n.content_box, skip_bg, i == 0, ctx, &mut items);
                }
                emit_column_rules(n, &mut items);
                first_line_background(tree, i, &mut items);
            }
            Op::InlineDecor { block, line, item } => {
                if let LineItem::InlineBox { node, rect } = &tree.nodes[block].lines[line].items[item] {
                    let n = &tree.nodes[*node];
                    let ctx = bg_context(tree, *node, Some((block, line)), viewport);
                    let used = (line == 0).then(|| first_line_gradient(tree, block, &n.style)).flatten();
                    let style = used.as_ref().unwrap_or(&n.style);
                    // Use the inline's used border and padding insets on this fragment.
                    let border = n.border_box;
                    let content = n.content_box;
                    let fragment_content = Rect::new(
                        rect.x + (content.x - border.x), rect.y + (content.y - border.y),
                        (rect.width - (border.width - content.width)).max(0.0),
                        (rect.height - (border.height - content.height)).max(0.0),
                    );
                    if !n.style.box_style.box_shadow.is_empty() {
                        let mut frags: Vec<(usize, usize, Rect)> = Vec::new();
                        for (li, lb) in tree.nodes[block].lines.iter().enumerate() {
                            for (ii, it) in lb.items.iter().enumerate() {
                                if let LineItem::InlineBox { node: n2, rect: r2 } = it {
                                    if n2 == node {
                                        frags.push((li, ii, *r2));
                                    }
                                }
                            }
                        }
                        if frags.len() > 1 {
                            if let Some(idx) = frags.iter().position(|&(li, ii, _)| li == line && ii == item) {
                                let total_w: f32 = frags.iter().map(|(_, _, r)| r.width).sum();
                                let acc_x: f32 = frags[..idx].iter().map(|(_, _, r)| r.width).sum();
                                let virt = Rect::new(rect.x - acc_x, rect.y, total_w, rect.height);
                                inline_decor_sliced(
                                    style,
                                    *rect,
                                    fragment_content,
                                    virt,
                                    idx == 0,
                                    idx + 1 == frags.len(),
                                    ctx,
                                    &mut items,
                                );
                                continue;
                            }
                        }
                    }
                    decor(style, *rect, fragment_content, false, false, ctx, &mut items);
                }
            }
            Op::Text { block, line, item } => {
                text.line_text(tree, (block, line, item), &mut items);
            }
            Op::Marker(i) => {
                emit_marker_image(&tree.nodes[i], &mut items);
                if let Some(t) = &tree.nodes[i].marker {
                    text.marker(tree, t, &mut items);
                }
            }
            Op::Content(i) => {
                content(&tree.nodes[i], &mut items);
                crate::subframe::emit_node_subframe_mapped(tree, i, depth, &mut items, isolate);
            }
            Op::TableEdges(i) => {
                let n = &tree.nodes[i];
                if visible(&n.style) { table_edges(&n.collapsed_edges, &mut items); }
            }
            Op::Outline { node, rect } => outline(&tree.nodes[node].style, rect, &mut items),
        }
    }
    DisplayList { viewport, content_size: tree.content_size, background, items }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::painter_box::fit_object;
    use makepad_web_css::{BoxStyle, Display, Edges, LengthOrAuto, LengthPercentage, ObjectFit, ObjectPosition, Overflow};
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
        decor(&style, rect, rect, false, false, BgContext::default(), &mut items);
        outline(&style, rect, &mut items);
        assert!(matches!(items[0], DisplayItem::Border { rect: border, .. } if border == rect));
        assert_eq!(items[1], DisplayItem::Border {
            rect: Rect::new(5.0, 5.0, 50.0, 30.0), widths: EdgeSizes::all(2.0), colors: [Color::WHITE; 4],
            styles: [BorderStyle::Dashed; 4], radii: BorderRadii { tl: 11.0, ..BorderRadii::ZERO },
        });
        items.clear();
        decor(&style, Rect::ZERO, Rect::ZERO, false, false, BgContext::default(), &mut items);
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

#[cfg(test)]
#[path = "b2e_paint_tests.rs"]
mod b2e_tests;
