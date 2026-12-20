#![forbid(unsafe_code)]
//! Extended `background-clip` support: `border-area`, `text`, and `border-area text`
//! (CSS Backgrounds 4 §2.2).
//!
//! Both modes lower cleanly to `DisplayItem::PushMask` / `MaskSource { luminance: false }` /
//! `PopMask` so CPU (`software.rs`) and GPU (`makepad-web-renderer`) stay 100% in sync. Text
//! masks place their glyphs and ink bounds through [`crate::text_orient`], as the text does.

use crate::effects::box_clip_item;
use crate::painter::{overflow_clip, scroll_id, visible};
use crate::inline_tree::Ancestry;
use crate::text_orient::{emit_emphasis, emit_glyph_run};
use crate::text_paint::{emit_mask_run, InsetIndex, LineInk};
use makepad_web_css::{map_point, BackgroundClip, BoxStyle, ComputedStyle, Display, Position};
use makepad_web_layout::{LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{BorderRadii, BorderStyle, Color, DisplayItem, DisplayList, Point, Rect};

/// Resolved `background-clip` mode for one background layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExtBgClip {
    Box(BackgroundClip),
    BorderArea,
    Text,
    BorderAreaText,
}

/// Which box or inline fragment supplies the text mask for `background-clip: text`.
#[derive(Clone, Copy)]
pub(crate) enum TextClipScope<'a> {
    Block { tree: &'a PaintableTree, node: usize },
    Inline { tree: &'a PaintableTree, block: usize, line: usize, node: usize },
}

pub(crate) fn ext_clip_at(bs: &BoxStyle, i: usize) -> ExtBgClip {
    if let Some(list) = bs.ext.as_deref().and_then(|e| e.bg_clips_css.as_deref()) {
        if !list.is_empty() {
            return match list[i % list.len()] {
                "border-area" => ExtBgClip::BorderArea,
                "text" => ExtBgClip::Text,
                "border-area text" => ExtBgClip::BorderAreaText,
                "padding-box" => ExtBgClip::Box(BackgroundClip::PaddingBox),
                "content-box" => ExtBgClip::Box(BackgroundClip::ContentBox),
                _ => ExtBgClip::Box(BackgroundClip::BorderBox),
            };
        }
    }
    let len = bs.paint.background_clips.len().max(1);
    ExtBgClip::Box(bs.paint.background_clips.get(i % len).copied().unwrap_or_default())
}

/// CSS Backgrounds 3 §4.4. Resolve the two components against their respective
/// axes, scale all eight radii together and subtract the insets to the clip edge.
pub(crate) fn elliptical_clip(bs: &BoxStyle, border: Rect, edge: Rect) -> Option<makepad_web_types::ClipShape> {
    use makepad_web_types::{ClipShape, Size};
    if bs.ext.as_deref().and_then(|e| e.border_radius_v.as_ref()).is_none() &&
        (border.width == border.height || !bs.paint.border_radius.iter().any(|r| r.has_percent())) {
        return None;
    }
    let corners = bs.corner_radii(border);
    if corners.iter().all(|c| c[0] == c[1]) { return None; }
    let mut x = corners.map(|c| c[0]);
    let mut y = corners.map(|c| c[1]);
    let (left, top, right, bottom) = (edge.x - border.x, edge.y - border.y, border.right() - edge.right(), border.bottom() - edge.bottom());
    for i in 0..4 {
        x[i] = (x[i] - [left, right, right, left][i]).max(0.0);
        y[i] = (y[i] - [top, top, bottom, bottom][i]).max(0.0);
    }
    if x.iter().all(|v| *v == edge.width * 0.5) && y.iter().all(|v| *v == edge.height * 0.5) {
        return Some(ClipShape::Ellipse { center: Point::new(edge.x + x[0], edge.y + y[0]), radii: Size::new(x[0], y[0]) });
    }
    None
}

pub(crate) fn has_special_bg_clip(bs: &BoxStyle) -> bool {
    bs.ext.as_deref().and_then(|e| e.bg_clips_css.as_deref()).is_some_and(|list| {
        list.iter().any(|s| matches!(*s, "border-area" | "text" | "border-area text"))
    })
}

/// Whether a background layer of `bs` is clipped to its text, so it needs a [`TextMask`].
pub(crate) fn has_text_bg_clip(bs: &BoxStyle) -> bool {
    bs.ext.as_deref().and_then(|e| e.bg_clips_css.as_deref()).is_some_and(|list| {
        list.iter().any(|s| matches!(*s, "text" | "border-area text"))
    })
}

/// Alpha mask item representing the box's drawn border stroke area (`background-clip: border-area`).
pub(crate) fn border_area_mask_item(style: &ComputedStyle, rect: Rect, outer: BorderRadii) -> Option<DisplayItem> {
    let bs = &style.box_style;
    let w = bs.border_width;
    let widths = [w.top, w.right, w.bottom, w.left];
    let has_any = (0..4).any(|i| widths[i] > 0.0 && !matches!(bs.paint.border_style[i], BorderStyle::None | BorderStyle::Hidden));
    if !has_any || rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    Some(DisplayItem::border(rect, w, [Color::BLACK; 4], bs.paint.border_style, outer))
}

fn union_opt(acc: Option<Rect>, r: Rect) -> Option<Rect> {
    if r.width <= 0.0 || r.height <= 0.0 {
        return acc;
    }
    Some(match acc {
        None => r,
        Some(a) => {
            let x0 = a.x.min(r.x);
            let y0 = a.y.min(r.y);
            let x1 = a.right().max(r.right());
            let y1 = a.bottom().max(r.bottom());
            Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
        }
    })
}

fn map_rect_bounds(m: [f32; 6], r: Rect) -> Rect {
    let pts = [
        map_point(m, Point::new(r.x, r.y)),
        map_point(m, Point::new(r.right(), r.y)),
        map_point(m, Point::new(r.right(), r.bottom())),
        map_point(m, Point::new(r.x, r.bottom())),
    ];
    let x0 = pts.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
    let y0 = pts.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
    let x1 = pts.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
    let y1 = pts.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);
    Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

fn mul_affine(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

fn node_clips_own_overflow(i: usize, n: &PaintNode) -> bool {
    i != 0
        && n.style.box_style.clips_overflow()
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

fn is_in_flow_descendant_or_self(tree: &PaintableTree, mut cur: usize, ancestor: usize) -> bool {
    loop {
        if cur == ancestor {
            return true;
        }
        if matches!(tree.nodes[cur].style.box_style.position, Position::Absolute | Position::Fixed) {
            return false;
        }
        let Some(p) = tree.nodes[cur].parent else { return false };
        cur = p;
    }
}

fn emit_block_text_mask(
    tree: &PaintableTree,
    i: usize,
    is_root_clip_box: bool,
    cur_xf: [f32; 6],
    texts: &mut DisplayList,
    out: &mut Vec<DisplayItem>,
    bounds: &mut Option<Rect>,
) {
    let n = &tree.nodes[i];
    let bs = &n.style.box_style;
    if !is_root_clip_box && matches!(bs.position, Position::Absolute | Position::Fixed) {
        return;
    }
    if !is_root_clip_box
        && ((bs.fx.backface_hidden && bs.backface_culled(crate::effects::transform_reference_box(n)))
            || crate::effects::is_singular_3d_transform(n))
    {
        return;
    }
    let mark = out.len();
    let mut closers: Vec<DisplayItem> = Vec::new();
    let mut xf = cur_xf;
    if !is_root_clip_box {
        let sticky = crate::effects::sticky_offset(tree, i);
        if sticky != Point::ZERO {
            let m = [1.0, 0.0, 0.0, 1.0, sticky.x, sticky.y];
            out.push(DisplayItem::PushTransform(m));
            closers.push(DisplayItem::PopTransform);
            xf = mul_affine(xf, m);
        }
        if let Some(m) = crate::effects::node_paint_transform(n) {
            out.push(DisplayItem::PushTransform(m));
            closers.push(DisplayItem::PopTransform);
            xf = mul_affine(xf, m);
        }
        if let Some(clip) = box_clip_item(bs, n.border_box) {
            out.push(clip);
            closers.push(DisplayItem::PopClip);
        }
    }
    if node_clips_own_overflow(i, n) {
        let (rect, radii) = overflow_clip(n);
        out.push(DisplayItem::PushClip { rect, radii });
        closers.push(DisplayItem::PopClip);
        let max = n.max_scroll();
        let scroll = crate::painter::effective_scroll_offset(n);
        if bs.is_scroll_container()
            && (max.x > 0.0 || max.y > 0.0 || scroll.x != 0.0 || scroll.y != 0.0)
        {
            out.push(DisplayItem::PushScroll { id: scroll_id(tree, i), offset: scroll });
            closers.push(DisplayItem::PopScroll);
            xf = mul_affine(xf, [1.0, 0.0, 0.0, 1.0, -scroll.x, -scroll.y]);
        }
    }
    let inner_mark = out.len();

    if !crate::skips_node_contents(n) {
        if let Some(m) = n.marker() {
            if !m.text.is_empty() && visible(&tree.nodes[m.owner].style) {
                let mut decoration = m.decoration;
                if decoration.underline || decoration.overline || decoration.line_through {
                    decoration.color = Color::BLACK;
                }
                let ink = emit_glyph_run(tree, m, Point::ZERO, Color::BLACK, decoration, texts, out);
                *bounds = union_opt(*bounds, map_rect_bounds(xf, ink));
                if let Some(marks) = emit_emphasis(tree, m, Point::ZERO, Some(Color::BLACK), texts, out) {
                    *bounds = union_opt(*bounds, map_rect_bounds(xf, marks));
                }
            }
        }

        let mut insets = InsetIndex::default();
        for (line_idx, lb) in n.lines.iter().enumerate() {
            let ink = LineInk::new(tree, &lb.items);
            for (item, it) in lb.items.iter().enumerate() {
                match it {
                    LineItem::Text(t) => {
                        if !t.text.is_empty() && visible(&tree.nodes[t.owner].style) {
                            let r = emit_mask_run(tree, i, line_idx, item, &ink, &mut insets, texts, out);
                            *bounds = union_opt(*bounds, map_rect_bounds(xf, r));
                        }
                    }
                    LineItem::Atomic { node } => {
                        emit_block_text_mask(tree, *node, false, xf, texts, out, bounds);
                    }
                    LineItem::InlineBox { .. } => {}
                }
            }
        }

        if n.lines.is_empty() {
            for &c in &n.children {
                if tree.nodes[c].content == PaintContent::Inline {
                    continue;
                }
                emit_block_text_mask(tree, c, false, xf, texts, out, bounds);
            }
        } else {
            // A block with inline formatting content can still have floated children in `n.children`.
            for &c in &n.children {
                let cbs = &tree.nodes[c].style.box_style;
                if cbs.float != makepad_web_css::Float::None && !tree.nodes[c].style.is_out_of_flow() {
                    emit_block_text_mask(tree, c, false, xf, texts, out, bounds);
                }
            }
        }
    }

    if out.len() == inner_mark {
        out.truncate(mark);
    } else {
        for closer in closers.into_iter().rev() {
            out.push(closer);
        }
    }
}

/// The mask of `background-clip: text`: opaque-black text runs (and decorations) and their bounds.
pub(crate) type TextMask = (Vec<DisplayItem>, Option<Rect>);

/// Collects the [`TextMask`] of `scope`, its runs' text and fonts going into `texts`.
pub(crate) fn text_mask_items(scope: TextClipScope<'_>, texts: &mut DisplayList) -> TextMask {
    let mut out = Vec::new();
    let mut bounds = None;
    let id = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    match scope {
        TextClipScope::Block { tree, node } => {
            emit_block_text_mask(tree, node, true, id, texts, &mut out, &mut bounds);
        }
        TextClipScope::Inline { tree, block, line, node } => {
            let lines = &tree.nodes[block].lines;
            let has_box = |li: usize| {
                lines[li].items.iter().any(|it| matches!(it, LineItem::InlineBox { node: n, .. } if *n == node))
            };
            let is_first_frag = (0..line).all(|li| !has_box(li));
            let ancestry = Ancestry::new(tree, block);
            let mut insets = InsetIndex::default();
            for (li, lb) in lines.iter().enumerate() {
                if li != line && !(is_first_frag && !has_box(li)) {
                    continue;
                }
                let ink = LineInk::new(tree, &lb.items);
                for (item, it) in lb.items.iter().enumerate() {
                    if let LineItem::InlineBox { .. } = it {
                        continue;
                    }
                    let in_scope = ancestry.encloses(it, node);
                    match it {
                        LineItem::Text(t) => {
                            if !t.text.is_empty()
                                && visible(&tree.nodes[t.owner].style)
                                && (in_scope || is_in_flow_descendant_or_self(tree, t.owner, node))
                            {
                                let r = emit_mask_run(tree, block, li, item, &ink, &mut insets, texts, &mut out);
                                bounds = union_opt(bounds, r);
                            }
                        }
                        LineItem::Atomic { node: atom } => {
                            if in_scope || is_in_flow_descendant_or_self(tree, *atom, node) {
                                emit_block_text_mask(tree, *atom, false, id, texts, &mut out, &mut bounds);
                            }
                        }
                        LineItem::InlineBox { .. } => {}
                    }
                }
            }
        }
    }
    (out, bounds)
}

#[cfg(test)]
mod tests {
    use crate::{build_display_list, rasterize_display_list};
    use makepad_web_css::{BoxStyle, ComputedStyle, Display, Edges, LengthOrAuto, LengthPercentage};
    use makepad_web_layout::{compute_layout, LayoutInputNode};
    use makepad_web_types::{BorderStyle, Color, EdgeSizes, FixedTextMeasurer, Size};
    use std::sync::Arc;

    #[test]
    fn border_area_and_text_clip_mask_backgrounds() {
        let mut bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(20.0), height: LengthOrAuto::px(20.0), border_width: EdgeSizes::all(4.0), ..Default::default() }.with_paint(|g| {
            g.border_style = [BorderStyle::Solid; 4];
            g.border_color = [Color::TRANSPARENT; 4];
            g.background_color = Color::rgb(0, 128, 0);
        });
        bs.ext.get_or_insert_with(Default::default).bg_clips_css = Some(vec!["border-area"]);
        let box_el = LayoutInputNode::element(2, "div", ComputedStyle { box_style: bs, ..Default::default() }, vec![]);
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![box_el]);
        let tree = compute_layout(&root, Size::new(40.0, 40.0), &mut FixedTextMeasurer);
        let fb = rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
        assert_eq!(fb.pixel(1, 1), Color::rgb(0, 128, 0), "border ring shows background");
        assert_eq!(fb.pixel(10, 10), Color::WHITE, "interior padding box is clipped out");

        let mut tbs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(40.0), height: LengthOrAuto::px(20.0), padding: Edges { left: LengthPercentage::Px(10.0), ..Default::default() }, ..Default::default() }.with_paint(|g| g.background_color = Color::rgb(0, 0, 255));
        tbs.ext.get_or_insert_with(Default::default).bg_clips_css = Some(vec!["text"]);
        let mut tstyle = ComputedStyle { box_style: tbs, ..Default::default() };
        let inh = Arc::make_mut(&mut tstyle.inherited);
        inh.color = Color::TRANSPARENT;
        inh.font_size = 10.0;
        let text_box = LayoutInputNode::element(2, "div", tstyle, vec![LayoutInputNode::text(3, "X")]);
        let root2 = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![text_box]);
        let tree2 = compute_layout(&root2, Size::new(40.0, 20.0), &mut FixedTextMeasurer);
        let fb2 = rasterize_display_list(&build_display_list(&tree2, tree2.viewport), &Default::default());
        assert_eq!(fb2.pixel(2, 5), Color::WHITE, "padding area outside glyphs stays white");
        let fb2_ref = &fb2;
        let blue_px = (0..20).flat_map(|y| (10..30).map(move |x| fb2_ref.pixel(x, y))).filter(|&c| c == Color::rgb(0, 0, 255)).count();
        assert!(blue_px > 0, "glyph area reveals the blue background");
    }
}
