//! Positioned layout, run once the normal flow has its final sizes:
//! relative offsets, and absolutely positioned and fixed boxes against
//! their containing blocks (CSS 2.1 sections 10.3.7 and 10.6.4).

use crate::bfc::{
    box_edges, clamp, content_size, intrinsic_content_widths, layout_box, min_max, ratio_w,
    replaced_used_size, width_limits, Constraint, Ctx, WidthMode,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{AbsPending, Frag, PaintContent};
use makepad_web_css::{forms_stacking_context, Display, Position};
use makepad_web_types::{Point, Size};

/// Lays out an absolutely positioned box against a containing block of
/// size `cb`. `static_pos` and the returned position are relative to the
/// containing block's origin (its padding box).
fn layout_abspos<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, cb: Size, static_pos: Point) -> Frag<'a> {
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, cb.width);
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let left = bs.inset.left.resolve(cb.width);
    let right = bs.inset.right.resolve(cb.width);
    let top = bs.inset.top.resolve(cb.height);
    let bottom = bs.inset.bottom.resolve(cb.height);
    let replaced = match b.kind {
        BoxKind::Replaced(_) => Some(replaced_used_size(ctx, b, Some(cb.width), Some(cb.height))),
        _ => None,
    };

    let available = (cb.width - left.unwrap_or(0.0) - right.unwrap_or(0.0) - e.margin.horizontal() - pb_w).max(0.0);
    let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, Some(cb.height), pb_h, bs.box_sizing);
    let stretched_h = match (top, bottom) {
        (Some(t), Some(bt)) => Some(clamp((cb.height - t - bt - e.margin.vertical() - pb_h).max(0.0), min_h, max_h)),
        _ => None,
    };
    let ratio = bs.aspect_ratio.effective(None).filter(|_| replaced.is_none());
    let (mut specified_w, min_w, max_w) = match replaced {
        Some(s) => (Some(s.width), 0.0, f32::INFINITY),
        None => width_limits(ctx, b, Some(cb.width), available, pb_w),
    };
    // With a ratio, a definite height (given, or set by `top` and `bottom`
    // when `left` and `right` do not set the width) sizes an auto width.
    let definite_h = content_size(&bs.height, Some(cb.height), pb_h, bs.box_sizing).map(|h| clamp(h, min_h, max_h));
    let ratio_from = definite_h.or(stretched_h.filter(|_| left.is_none() || right.is_none()));
    if let (Some(r), None, Some(h)) = (ratio, specified_w, ratio_from) {
        specified_w = Some(ratio_w(h, r, pb_w, pb_h, bs.box_sizing));
    }
    let content_w = match (specified_w, left, right) {
        (Some(w), _, _) => clamp(w, min_w, max_w),
        (None, Some(_), Some(_)) => clamp(available, min_w, max_w),
        (None, _, _) => {
            // Shrink to fit.
            let (lo, hi) = intrinsic_content_widths(ctx, b);
            clamp(hi.min(available.max(lo)), min_w, max_w)
        }
    };
    let width = content_w + pb_w;

    let forced_height = match (replaced, stretched_h) {
        (Some(s), _) => Some(s.height + pb_h),
        // A ratio sizes the height from the width instead.
        (None, Some(h)) if bs.height.is_auto() && (ratio.is_none() || ratio_from.is_some()) => Some(h + pb_h),
        _ => None,
    };
    let c = Constraint {
        cb_width: cb.width,
        cb_height: Some(cb.height),
        width: WidthMode::Forced(width),
        forced_height,
        independent: true,
    };
    let mut f = layout_box(ctx, b, &c);
    let height = f.size.height;

    // Along one axis: the border-box offset from the containing block's
    // start, with the free space going to the auto margins. Two auto
    // margins split it evenly, negative too on the vertical axis
    // (CSS 2.1 §10.6.4); horizontally they stop at zero (§10.3.7).
    let place = |start: Option<f32>, end: Option<f32>, extent: f32, size: f32, m: (f32, f32), auto: (bool, bool), fallback: f32, vertical: bool| {
        match (start, end) {
            (Some(s), Some(en)) => {
                let free = extent - s - en - size - m.0 - m.1;
                let margin = match auto {
                    (true, true) if vertical => free / 2.0,
                    (true, true) => (free / 2.0).max(0.0),
                    (true, false) => free,
                    _ => m.0,
                };
                (s + margin, margin)
            }
            (Some(s), None) => (s + m.0, m.0),
            (None, Some(en)) => (extent - en - m.1 - size, m.0),
            (None, None) => (fallback + m.0, m.0),
        }
    };
    let (x, margin_left) = place(
        left,
        right,
        cb.width,
        width,
        (e.margin.left, e.margin.right),
        (e.auto[3], e.auto[1]),
        static_pos.x,
        false,
    );
    let (y, margin_top) = place(
        top,
        bottom,
        cb.height,
        height,
        (e.margin.top, e.margin.bottom),
        (e.auto[0], e.auto[2]),
        static_pos.y,
        true,
    );
    f.margin.left = margin_left;
    f.margin.top = margin_top;
    f.pos = Point::new(x, y);
    f
}

/// Applies the relative offsets of `frag`'s children.
fn offset_relative(frag: &mut Frag<'_>) {
    let cb_w = (frag.size.width - frag.border.horizontal() - frag.padding.horizontal()).max(0.0);
    // Percentages of an indefinite height act as `auto` (CSS 2.1 §9.3.2).
    let cb_h = frag.definite_height
        .then(|| (frag.size.height - frag.border.vertical() - frag.padding.vertical()).max(0.0));
    for child in &mut frag.children {
        let bs = &child.style.box_style;
        // The rectangles of an inline box live in its lines: it stays put.
        if bs.position != Position::Relative || child.content == PaintContent::Inline {
            continue;
        }
        let dx = match (bs.inset.left.resolve(cb_w), bs.inset.right.resolve(cb_w)) {
            (Some(l), _) => l,
            (None, Some(r)) => -r,
            (None, None) => 0.0,
        };
        let dy = match (bs.inset.top.resolve_opt(cb_h), bs.inset.bottom.resolve_opt(cb_h)) {
            (Some(t), _) => t,
            (None, Some(b)) => -b,
            (None, None) => 0.0,
        };
        child.pos = Point::new(child.pos.x + dx, child.pos.y + dy);
    }
}

/// Resolves the out-of-flow boxes below `frag`. Each is laid out against
/// its containing block and becomes a child of that block's fragment.
/// Returns the ones whose containing block is further up, their static
/// positions relative to `frag`'s border box.
fn finish<'a>(ctx: &mut Ctx, frag: &mut Frag<'a>, is_root: bool, in_flex_or_grid: bool) -> Vec<AbsPending<'a>> {
    offset_relative(frag);
    let mut pending: Vec<AbsPending<'a>> = std::mem::take(&mut frag.abs);
    let child_in_fg = matches!(frag.style.box_style.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid);
    for child in &mut frag.children {
        let at = child.pos;
        for mut p in finish(ctx, child, false, child_in_fg) {
            p.static_pos = Point::new(p.static_pos.x + at.x, p.static_pos.y + at.y);
            pending.push(p);
        }
    }
    if pending.is_empty() { return pending }
    let is_sc = forms_stacking_context(&frag.style, frag.content == PaintContent::Inline, in_flex_or_grid);
    let positioned = frag.style.box_style.position != Position::Static && frag.content != PaintContent::Inline;
    let captures_fixed = frag.style.box_style.establishes_abs_cb() && frag.content != PaintContent::Inline;
    if !positioned && !captures_fixed && !is_root {
        if is_sc {
            for p in &mut pending {
                p.stacking_parent_order.get_or_insert(frag.order);
            }
        }
        return pending;
    }
    // The padding box of `frag`, and for the root the initial containing
    // block (the viewport at the document origin), relative to the border box.
    let padding_origin = Point::new(frag.border.left, frag.border.top);
    let padding_size = Size::new(
        (frag.size.width - frag.border.horizontal()).max(0.0),
        (frag.size.height - frag.border.vertical()).max(0.0),
    );
    let initial_origin = Point::new(-frag.pos.x, -frag.pos.y);
    let mut out = Vec::new();
    while let Some(mut p) = pending.pop() {
        let fixed = p.b.style.box_style.position == Position::Fixed;
        let (origin, size) = if is_root && !captures_fixed && (fixed || !positioned) {
            (initial_origin, ctx.viewport)
        } else if fixed && !captures_fixed {
            if is_sc { p.stacking_parent_order.get_or_insert(frag.order); }
            out.push(p);
            continue;
        } else {
            (padding_origin, padding_size)
        };
        let static_pos = Point::new(p.static_pos.x - origin.x, p.static_pos.y - origin.y);
        let mut f = layout_abspos(ctx, p.b, size, static_pos);
        f.stacking_parent_order = p.stacking_parent_order;
        f.pos = Point::new(f.pos.x + origin.x, f.pos.y + origin.y);
        // The new box is positioned, so only fixed boxes come back from it.
        let at = f.pos;
        for mut q in finish(ctx, &mut f, false, child_in_fg) {
            // A fixed descendant can pass through this box and every
            // stacking context the box crossed before reaching its CB.
            q.stacking_parent_order = q.stacking_parent_order.or(p.stacking_parent_order);
            q.static_pos = Point::new(q.static_pos.x + at.x, q.static_pos.y + at.y);
            pending.push(q);
        }
        frag.children.push(f);
    }
    // The boxes added here go in document order, after the in-flow
    // children, whose indices the line items refer to.
    frag.children.sort_by_key(|c| if c.style.is_out_of_flow() { c.order } else { 0 });
    out
}

/// Resolves every positioned box of the tree under the root fragment.
pub(crate) fn finish_positioned<'a>(ctx: &mut Ctx, root: &mut Frag<'a>) {
    finish(ctx, root, true, false);
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{AspectRatio, ComputedStyle, Display, LengthOrAuto, Position};
    use makepad_web_types::{FixedTextMeasurer, Rect, Size};

    #[test]
    fn opposing_insets_size_the_other_axis_through_the_ratio() {
        let px = LengthOrAuto::px;
        let item = |id, stretch_width| {
            let mut s = ComputedStyle::default();
            let bs = &mut s.box_style;
            bs.display = Display::Block;
            bs.position = Position::Absolute;
            bs.aspect_ratio = AspectRatio { auto: false, ratio: Some((2., 1.)) };
            bs.inset.top = px(10.);
            bs.inset.left = px(10.);
            if stretch_width { bs.inset.right = px(10.) } else { bs.inset.bottom = px(20.) }
            LayoutInputNode::element(id, "div", s, vec![])
        };
        let mut s = ComputedStyle::default();
        s.box_style.display = Display::Block;
        s.box_style.position = Position::Relative;
        s.box_style.height = px(90.);
        let root = LayoutInputNode::element(0, "div", s, vec![item(1, true), item(2, false)]);
        let tree = compute_layout(&root, Size::new(120., 200.), &mut FixedTextMeasurer);
        let bounds = |id| tree.border_box(LayoutNodeId(id)).unwrap();
        assert_eq!(bounds(1), Rect::new(10., 10., 100., 50.));
        assert_eq!(bounds(2), Rect::new(10., 10., 120., 60.));
    }
}
