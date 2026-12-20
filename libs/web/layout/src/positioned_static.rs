#![forbid(unsafe_code)]
//! Static-position anchors, relative offsets, and inline containing blocks.

use crate::bfc::{content_size, Ctx};
use crate::box_tree::BoxNode;
use crate::input::LayoutNodeId;
use crate::paintable::{Frag, FragItem, PaintContent, StaticAlign};
use crate::writing_flex_pos::start_at_max;
use makepad_web_css::{Display, Position, WritingSpace};
use makepad_web_types::{EdgeSizes, Point, Rect, Size};

/// A hypothetical block following inline text starts in the next column. The
/// IFC measures its cursor downwards. Project that distance onto the parent's
/// block axis before the positioned descendant bubbles to its containing block.
pub(super) fn project_inline_block_anchors(ctx: &mut Ctx, b: &BoxNode<'_>, f: &mut Frag<'_>, auto_from_left: bool) {
    let ws = b.style.inherited.writing_space();
    let left = f.border.left + f.padding.left;
    let top = f.border.top + f.padding.top;
    let block = (f.size.width - f.border.horizontal() - f.padding.horizontal()).max(0.0);
    let inline = (f.size.height - f.border.vertical() - f.padding.vertical()).max(0.0);
    // Different line lengths can put the anchor after a different number of
    // lines. Only remeasure if the physical IFC broke at a different width.
    let reflow = ((inline - block).abs() > crate::bfc::EPS).then(|| {
        crate::ifc::layout_inline(ctx, b, inline, None, &mut crate::floats::FloatContext::default(), Point::ZERO)
    });
    let cursors = reflow.as_ref().map(|logical| logical.abs.iter()
        .map(|anchor| (anchor.b.order, anchor.static_pos.y)).collect::<std::collections::BTreeMap<_, _>>());
    let lines_end = reflow.as_ref().map_or_else(
        || f.lines.last().map_or(0.0, |line| line.rect.bottom() - top), |logical| logical.height);
    let reversed = ws.mode.is_block_rtl();
    // In a shrink-to-fit box anchored on the left, inserting an in-flow
    // block grows the right edge. Its left edge stays at the same cursor.
    let grows_right = auto_from_left && (block - lines_end).abs() <= crate::bfc::EPS;
    for anchor in &mut f.abs {
        if anchor.b.static_inline || anchor.inline_owner.is_some() || anchor.static_align.is_some() { continue; }
        let cursor = cursors.as_ref().and_then(|all| all.get(&anchor.b.order)).copied().unwrap_or(anchor.static_pos.y - top);
        let x = left + if reversed { block - cursor } else { cursor };
        let item = anchor.b.style.inherited.writing_space();
        let align = |vertical| crate::align_util::abspos_self_in_cb(&anchor.b.style.box_style, item, ws, vertical);
        let (ax, safe_x) = align(false).unwrap_or((u8::from(reversed && !grows_right) as f32, None));
        let (ay, safe_y) = align(true).unwrap_or((u8::from(start_at_max(ws, false)) as f32, None));
        anchor.static_align = Some(StaticAlign {
            rect: Rect::new(x, top, 0.0, inline), x: ax, y: ay, safe_x, safe_y, align_in_cb: false,
        });
    }
}

pub(super) fn rel_offset(style: &makepad_web_css::ComputedStyle, cb_w: f32, cb_h: Option<f32>, ws: WritingSpace) -> Point {
    let bs = &style.box_style;
    if bs.position != Position::Relative {
        return Point::ZERO;
    }
    let dx = match (bs.pos.inset.left.resolve(cb_w), bs.pos.inset.right.resolve(cb_w)) {
        (Some(l), Some(r)) => if start_at_max(ws, true) { -r } else { l },
        (Some(l), None) => l,
        (None, Some(r)) => -r,
        (None, None) => 0.0,
    };
    let dy = match (bs.pos.inset.top.resolve_opt(cb_h), bs.pos.inset.bottom.resolve_opt(cb_h)) {
        (Some(_), Some(b)) if start_at_max(ws, false) => -b,
        (Some(t), _) => t,
        (None, Some(b)) => -b,
        (None, None) => 0.0,
    };
    Point::new(dx, dy)
}

pub(super) fn rel_cb_height(frag: &Frag<'_>, inherited_cb_h: Option<f32>) -> Option<f32> {
    let bs = &frag.style.box_style;
    let is_anon_block = frag.id.is_none()
        && bs.height.is_auto()
        && !frag.definite_height
        && frag.content == PaintContent::Box;
    if is_anon_block {
        return inherited_cb_h;
    }
    // CSS Position 3 §3.2 / Tables: relative `top`/`bottom` percentages inside a table,
    // row-group or row resolve against the container's specified height, not its expanded used height.
    if matches!(
        bs.display,
        Display::Table
            | Display::InlineTable
            | Display::TableRowGroup
            | Display::TableHeaderGroup
            | Display::TableFooterGroup
            | Display::TableRow
    ) {
        return content_size(
            &bs.height,
            inherited_cb_h,
            frag.border.vertical() + frag.padding.vertical(),
            bs.limits.box_sizing,
        );
    }
    frag.definite_height
        .then(|| (frag.size.height - frag.border.vertical() - frag.padding.vertical()).max(0.0))
}

/// Applies the relative offsets of `frag`'s children, including inline boxes
/// and the text/inline fragments that belong to them.
pub(super) fn offset_relative(frag: &mut Frag<'_>, inherited_cb: (f32, Option<f32>)) {
    let is_anon_block = frag.id.is_none()
        && frag.style.box_style.height.is_auto()
        && !frag.definite_height
        && frag.content == PaintContent::Box;
    let cb_w = if is_anon_block {
        inherited_cb.0
    } else {
        (frag.size.width - frag.border.horizontal() - frag.padding.horizontal()).max(0.0)
    };
    let cb_h = rel_cb_height(frag, inherited_cb.1);
    let cb_ws = frag.style.inherited.writing_space();
    let n = frag.children.len();
    let mut cum = vec![Point::ZERO; n];
    let mut any_inline = false;
    for i in 0..n {
        let child = &frag.children[i];
        let (w, h) = child.grid_area_size.map_or((cb_w, cb_h), |area| (area.width, Some(area.height)));
        let own = rel_offset(&child.style, w, h, cb_ws);
        let parent_off = frag.children[i].inline_parent.and_then(|p| cum.get(p).copied()).unwrap_or(Point::ZERO);
        let total = Point::new(own.x + parent_off.x, own.y + parent_off.y);
        cum[i] = total;
        if total.x != 0.0 || total.y != 0.0 {
            let child = &mut frag.children[i];
            child.pos = Point::new(child.pos.x + total.x, child.pos.y + total.y);
            child.relative_shift = Point::new(child.relative_shift.x + total.x, child.relative_shift.y + total.y);
            if frag.children[i].content == PaintContent::Inline {
                any_inline = true;
            }
        }
    }
    if any_inline {
        for line in &mut frag.lines {
            for item in &mut line.items {
                match item {
                    FragItem::Text(t) => {
                        if let Some(off) = t.owner.and_then(|o| cum.get(o)) {
                            t.rect.x += off.x;
                            t.rect.y += off.y;
                        }
                    }
                    FragItem::InlineBox { child, rect } => {
                        if let Some(off) = cum.get(*child) {
                            rect.x += off.x;
                            rect.y += off.y;
                        }
                    }
                    FragItem::Atomic { .. } => {}
                }
            }
        }
        for p in &mut frag.abs {
            if let Some(off) = p.inline_owner.and_then(|o| cum.get(o)) {
                p.static_pos.x += off.x;
                p.static_pos.y += off.y;
                if let Some(sa) = &mut p.static_align {
                    sa.rect.x += off.x;
                    sa.rect.y += off.y;
                }
            }
        }
    }
}

/// Collects the inline box rectangles generated for `target` within `frag`'s
/// subtree (stopping at nested non-inline containing blocks) and computes the
/// CSS Position 3 §2.1 / CSS 2.1 §10.1 inline containing block padding box.
fn collect_inline_cb<'f>(
    frag: &'f Frag<'_>,
    target: LayoutNodeId,
    at: Point,
    rects: &mut Vec<(Rect, EdgeSizes, &'f makepad_web_css::InheritedStyle)>,
    fallback: &mut Vec<(Rect, EdgeSizes, &'f makepad_web_css::InheritedStyle)>,
) {
    for line in &frag.lines {
        let mut line_box: Option<Rect> = None;
        let mut source = None;
        for item in &line.items {
            if let FragItem::InlineBox { child, rect } = item {
                let c = &frag.children[*child];
                if c.id == Some(target) {
                    let r = Rect::new(at.x + rect.x, at.y + rect.y, rect.width, rect.height);
                    line_box = Some(line_box.map_or(r, |old| {
                        let x = old.x.min(r.x);
                        let y = old.y.min(r.y);
                        Rect::new(x, y, old.right().max(r.right()) - x, old.bottom().max(r.bottom()) - y)
                    }));
                    source = Some((c.border, c.style.inherited.as_ref()));
                }
            }
        }
        if let (Some(rect), Some((border, style))) = (line_box, source) {
            rects.push((rect, border, style));
        }
    }
    for c in &frag.children {
        if c.content == PaintContent::Inline {
            if c.id == Some(target) {
                fallback.push((
                    Rect::new(at.x + c.pos.x, at.y + c.pos.y, c.size.width, c.size.height),
                    c.border,
                    &c.style.inherited,
                ));
            }
            continue;
        }
        if c.style.is_out_of_flow() {
            continue;
        }
        let stops_cb = (c.style.box_style.positioned_containing_block() && !c.is_ib_rel_wrapper)
            || captures_fixed(c);
        if !stops_cb {
            collect_inline_cb(c, target, Point::new(at.x + c.pos.x, at.y + c.pos.y), rects, fallback);
        }
    }
}

/// Transforms, filters and layout or paint containment capture positioned
/// descendants. Containment applies to the principal box of an eligible element.
pub(super) fn captures_fixed(f: &Frag<'_>) -> bool {
    let bs = &f.style.box_style;
    if f.content == PaintContent::Inline { return false; }
    if bs.establishes_abs_cb() { return true; }
    let Some(ext) = bs.ext.as_deref() else { return false; };
    if f.id.is_none() || matches!(bs.display, Display::TableColumn | Display::TableColumnGroup
        | Display::TableRow | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup)
        || ext.display_css.is_some_and(|s| s.starts_with("ruby-")) { return false; }
    bs.has_paint_containment() || ext.extra(makepad_web_css::PropId::Contain)
        .is_some_and(|value| value.split_ascii_whitespace().any(|token| matches!(token, "layout" | "content" | "strict")))
}

pub(super) fn find_inline_cb(frag: &Frag<'_>, target: LayoutNodeId) -> Option<(Rect, WritingSpace)> {
    let mut rects = Vec::new();
    let mut fallback = Vec::new();
    collect_inline_cb(frag, target, Point::ZERO, &mut rects, &mut fallback);
    let list = if !rects.is_empty() { &rects } else { &fallback };
    if list.is_empty() {
        return None;
    }
    let (first, _, style) = list[0];
    let (last, _, _) = *list.last()?;
    // Line items may point to paint fragments with their continuation borders
    // sliced off. The originating inline still has its computed physical borders.
    let border = fallback.first().map_or(list[0].1, |entry| entry.1);
    // Horizontal fragment edges follow the containing block's writing space.
    // The IFC emits successive lines at increasing physical y.
    let ws = style.writing_space();
    let span = |first_low: f32, first_high: f32, last_low: f32, last_high: f32, x| {
        if start_at_max(ws, x) {
            (last_low.min(first_high), (first_high - last_low).max(0.0))
        } else {
            (first_low, (last_high - first_low).max(0.0))
        }
    };
    let (x, w) = span(first.x + border.left, first.right() - border.right, last.x + border.left, last.right() - border.right, true);
    let (y, h) = span(first.y + border.top, first.bottom() - border.bottom, last.y + border.top, last.bottom() - border.bottom, false);
    Some((Rect::new(x, y, w, h), style.writing_space()))
}

pub(super) fn in_top_layer(b: &BoxNode<'_>) -> bool {
    b.style.box_style.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::Overlay)) == Some("auto")
}

pub(super) fn top_layer_alignment(b: &BoxNode<'_>, cb_ws: WritingSpace, size: Size) -> StaticAlign {
    let aligned = |vertical| {
        crate::align_util::abspos_self_in_cb(&b.style.box_style, b.style.inherited.writing_space(), cb_ws, vertical)
            .unwrap_or((u8::from(start_at_max(cb_ws, !vertical)) as f32, None))
    };
    let (x, safe_x) = aligned(false);
    let (y, safe_y) = aligned(true);
    StaticAlign { rect: Rect::new(0.0, 0.0, size.width, size.height), x, y, safe_x, safe_y, align_in_cb: true }
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{AlignSelf, ComputedStyle, Direction, Display, JustifySelf, LengthOrAuto, Position, PropId};
    use makepad_web_types::{FixedTextMeasurer, Rect, Size};
    use std::sync::Arc;

    #[test]
    fn top_layer_static_position_uses_icb_across_all_writing_modes() {
        let viewport = Size::new(120.0, 80.0);
        for (mode, start_ltr, start_rtl) in [
            ("horizontal-tb", (0.0, 0.0), (100.0, 0.0)),
            ("vertical-lr", (0.0, 0.0), (0.0, 70.0)),
            ("vertical-rl", (100.0, 0.0), (100.0, 70.0)),
            ("sideways-lr", (0.0, 70.0), (0.0, 0.0)),
            ("sideways-rl", (100.0, 0.0), (100.0, 70.0)),
        ] {
            for (direction, (x, y)) in [(Direction::Ltr, start_ltr), (Direction::Rtl, start_rtl)] {
                let mut root = ComputedStyle::default();
                root.box_style.display = Display::Block;
                let inherited = Arc::make_mut(&mut root.inherited);
                inherited.direction = direction;
                Arc::make_mut(inherited.ext.get_or_insert_with(Default::default))
                    .set_extra(PropId::WritingMode, Some(mode.into()));

                let mut start = ComputedStyle::default();
                start.box_style.display = Display::Block;
                start.box_style.position = Position::Absolute;
                start.box_style.width = LengthOrAuto::px(20.0);
                start.box_style.height = LengthOrAuto::px(10.0);
                start.box_style.ext.get_or_insert_with(Default::default)
                    .set_extra(PropId::Overlay, Some("auto".into()));
                let mut center = start.clone();
                center.box_style.grid_mut().justify_self = JustifySelf::Center;
                center.box_style.align_self = AlignSelf::Center;
                start.box_style.position = Position::Fixed;
                let mut ancestor = ComputedStyle::default();
                ancestor.box_style.display = Display::Block;
                ancestor.box_style.position = Position::Absolute;
                ancestor.box_style.pos_mut().inset.left = LengthOrAuto::px(31.);
                ancestor.box_style.pos_mut().inset.top = LengthOrAuto::px(23.);
                ancestor.box_style.width = LengthOrAuto::px(40.);
                let children = vec![
                    LayoutInputNode::element(3, "div", ancestor, vec![
                        LayoutInputNode::element(1, "div", start, vec![])]),
                    LayoutInputNode::element(2, "div", center, vec![]),
                ];
                let tree = compute_layout(&LayoutInputNode::element(0, "div", root, children), viewport, &mut FixedTextMeasurer);
                assert_eq!(tree.border_box(LayoutNodeId(1)), Some(Rect::new(x, y, 20.0, 10.0)), "{mode} {direction:?} start");
                assert_eq!(tree.border_box(LayoutNodeId(2)), Some(Rect::new(50.0, 35.0, 20.0, 10.0)), "{mode} {direction:?} center");
            }
        }
    }
}
