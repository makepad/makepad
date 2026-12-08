//! Positioned layout, run once the normal flow has its final sizes:
//! relative offsets, and absolutely positioned and fixed boxes against
//! their containing blocks (CSS 2.1 sections 10.3.7 and 10.6.4).

use crate::bfc::{
    box_edges, clamp, content_size, intrinsic_content_widths, layout_box, min_max, ratio_box,
    ratio_w, replaced_used_size, width_limits, Constraint, Ctx, WidthMode,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::writing_flex_pos::{start_at_max, widths_with_height};
use crate::input::LayoutNodeId;
use crate::paintable::{AbsPending, Frag, FragItem, PaintContent, StaticAlign};
use makepad_web_css::{forms_stacking_context, AlignSelf, ContainerType, Direction, Display, JustifySelf, LengthOrAuto, Position, WritingSpace};
use makepad_web_types::{EdgeSizes, Point, Rect, Size};
use std::sync::Arc;

/// Lays out an absolutely positioned box against a containing block of
/// size `cb`. `static_pos`, `static_align` and the returned position are
/// relative to the containing block's origin.
pub(crate) fn layout_abspos<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    cb: Size,
    cb_rtl: bool,
    static_pos: Point,
    static_align: Option<StaticAlign>,
    rtl_static: bool,
) -> Frag<'a> {
    // The absolute root takes its writing mode from the root element.
    let ws = WritingSpace::new(b.style.inherited.writing_mode(), if cb_rtl { Direction::Rtl } else { Direction::Ltr });
    layout_abspos_in(ctx, b, cb, ws, static_pos, static_align, rtl_static)
}

fn layout_abspos_in<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    cb: Size,
    cb_ws: WritingSpace,
    static_pos: Point,
    static_align: Option<StaticAlign>,
    rtl_static: bool,
) -> Frag<'a> {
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

    // A static-position edge anchors the available interval to one side of
    // the containing block. Center alignment needs equal space on both sides.
    let static_space = |extent: f32, anchor: f32, from_high: bool, alignment: Option<(f32, f32, f32)>| {
        let (low, span, factor) = alignment.unwrap_or((anchor, 0.0, u8::from(from_high) as f32));
        if factor == 0.5 {
            let center = low + span * 0.5;
            2.0 * center.min(extent - center).max(0.0)
        } else if factor == 0.0 {
            (extent - low).max(0.0)
        } else {
            (low + span).max(0.0)
        }
    };
    let avail_cb_w = if left.is_none() && right.is_none() {
        static_space(cb.width, static_pos.x, rtl_static, static_align.map(|s| (s.rect.x, s.rect.width, s.x)))
    } else { cb.width };
    let is_table = matches!(b.kind, BoxKind::Table);
    let semi_replaced_stretch = matches!(
        &b.kind,
        BoxKind::Replaced(r) if matches!(
            r.content,
            PaintContent::Form(
                makepad_web_types::FormControlKind::Button { .. }
                    | makepad_web_types::FormControlKind::TextInput { .. }
                    | makepad_web_types::FormControlKind::Select { .. }
                    | makepad_web_types::FormControlKind::Range { .. }
            )
        )
    );
    let available = ((avail_cb_w - left.unwrap_or(0.0) - right.unwrap_or(0.0)).max(0.0) - e.margin.horizontal() - pb_w).max(0.0);
    let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, Some(cb.height), pb_h, bs.box_sizing);
    let stretched_h = match (top, bottom) {
        (Some(t), Some(bt)) => Some(clamp(((cb.height - t - bt).max(0.0) - e.margin.vertical() - pb_h).max(0.0), min_h, max_h)),
        _ => None,
    };
    let ratio = bs.aspect_ratio.effective(None).filter(|_| replaced.is_none());
    let rbox = ratio_box(bs);
    // With a ratio, a definite height (given, or set by `top` and `bottom`
    // when `left` and `right` do not set the width) sizes an auto/keyword width.
    let definite_h = content_size(&bs.height, Some(cb.height), pb_h, bs.box_sizing).map(|h| clamp(h, min_h, max_h));
    let own_h_for_intr = definite_h.or(stretched_h.filter(|_| !is_table && bs.height.is_auto()));
    let (mut specified_w, min_w, max_w) = match replaced {
        Some(s) => {
            if semi_replaced_stretch
                && bs.width.is_auto()
                && left.is_some()
                && right.is_some()
                && !e.auto[1]
                && !e.auto[3]
            {
                let (lo, hi) = min_max(&bs.min_width, &bs.max_width, Some(cb.width), pb_w, bs.box_sizing);
                (None, lo, hi)
            } else {
                (Some(s.width), 0.0, f32::INFINITY)
            }
        }
        None => {
            if let Some(h) = own_h_for_intr {
                let m_h = e.margin.horizontal();
                let mut intr = || widths_with_height(ctx, b, h);
                let mut val = |v: &LengthOrAuto| {
                    crate::sizing::resolve_width_value(v, Some(cb.width), available, pb_w, m_h, bs.box_sizing, &mut intr)
                };
                let w = val(&bs.width);
                let min_val = val(&bs.min_width);
                let max_val = val(&bs.max_width);
                let mn = min_val.unwrap_or_else(|| {
                    if matches!(bs.min_width, LengthOrAuto::FitContent(Some(_))) { intr().0 } else { 0.0 }
                });
                let mx = max_val.unwrap_or_else(|| {
                    if matches!(bs.max_width, LengthOrAuto::FitContent(Some(_))) { intr().1 } else { f32::INFINITY }
                });
                (w, mn, mx)
            } else {
                width_limits(ctx, b, Some(cb.width), available, pb_w)
            }
        }
    };
    let width_is_length = replaced.is_some() || matches!(bs.width, LengthOrAuto::Length(_));
    let ratio_from = if width_is_length {
        None
    } else {
        definite_h.or(stretched_h.filter(|_| left.is_none() || right.is_none()))
    };
    if let (Some(r), Some(h)) = (ratio, ratio_from) {
        let mut w = ratio_w(h, r, pb_w, pb_h, rbox);
        if bs.min_width.is_auto() && !crate::sizing::axis_scrolls(bs.overflow_x) && bs.container_type == ContainerType::Normal {
            let min_c = widths_with_height(ctx, b, h).0;
            w = w.max(min_c.min(max_w));
        }
        specified_w = Some(w);
    }
    let transfer_h_limits = |w: f32| {
        if !width_is_length && ratio_from.is_none() {
            if let Some(r) = ratio {
                let t_min = if min_h > 0.0 { ratio_w(min_h, r, pb_w, pb_h, rbox) } else { 0.0 };
                let t_max = if max_h.is_finite() { ratio_w(max_h, r, pb_w, pb_h, rbox) } else { f32::INFINITY };
                return clamp(w, t_min, t_max);
            }
        }
        w
    };
    let justify_stretch = matches!(bs.justify_self, JustifySelf::Auto | JustifySelf::Normal | JustifySelf::Stretch);
    let align_stretch = matches!(bs.align_self, AlignSelf::Auto | AlignSelf::Normal | AlignSelf::Stretch);
    let (stretch_w, stretch_h) = if cb_ws.inline_is_y() { (align_stretch, justify_stretch) } else { (justify_stretch, align_stretch) };
    let content_w = match (specified_w, left, right) {
        (Some(w), _, _) => clamp(transfer_h_limits(w), min_w, max_w),
        (None, Some(_), Some(_)) if !is_table && stretch_w => clamp(transfer_h_limits(available), min_w, max_w),
        (None, _, _) => {
            // Shrink to fit (also applies to `display: table` or non-stretch `justify-self` with opposing insets).
            let (lo, hi) = match own_h_for_intr {
                Some(h) => widths_with_height(ctx, b, h),
                None => intrinsic_content_widths(ctx, b),
            };
            clamp(transfer_h_limits(hi.min(available.max(lo))), min_w, max_w)
        }
    };
    // A vertical box of inline content breaks its lines along y: its
    // shrink-to-fit inline size is a height and its block size a width.
    let lines = (replaced.is_none() && (specified_w.is_none() || bs.height.is_auto())).then(|| {
        let avail_h = if top.is_none() && bottom.is_none() {
            static_space(cb.height, static_pos.y, false, static_align.map(|s| (s.rect.y, s.rect.height, s.y)))
        } else {
            (cb.height - top.unwrap_or(0.0) - bottom.unwrap_or(0.0)).max(0.0)
        };
        let stretch = stretched_h.filter(|_| stretch_h && bs.height.is_auto());
        crate::writing_flex_pos::VerticalItem::measure(ctx, b, &e, Some(cb.height), avail_h, stretch)
    }).flatten();
    let width = match &lines {
        Some(v) if specified_w.is_none() && !(left.is_some() && right.is_some() && stretch_w) => clamp(v.block, min_w, max_w) + pb_w,
        _ => content_w + pb_w,
    };

    let is_intr = |v: &LengthOrAuto| {
        matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
    };
    let intr_h_limit = is_intr(&bs.min_height) || is_intr(&bs.max_height);
    let forced_height = match (replaced, stretched_h) {
        (Some(_), Some(h)) if semi_replaced_stretch && bs.height.is_auto() && !e.auto[0] && !e.auto[2] => {
            Some(h + pb_h)
        }
        (Some(s), _) => Some(s.height + pb_h),
        // A ratio sizes the height from the width instead when width is definite/stretched;
        // tables and non-stretch `align-self` size to intrinsic height unless `height` is explicit.
        (None, Some(h))
            if !is_table && stretch_h && bs.height.is_auto() && !intr_h_limit && (ratio.is_none() || ratio_from.is_some()) =>
        {
            Some(h + pb_h)
        }
        _ => lines.filter(|_| bs.height.is_auto()).map(|v| v.inline() + pb_h),
    };
    let c = Constraint {
        cb_width: cb.width,
        cb_height: Some(cb.height),
        width: WidthMode::Forced(width),
        forced_height,
        independent: true,
    };
    let mut f = layout_box(ctx, b, &c);
    if replaced.is_none() && intr_h_limit && bs.height.is_auto() {
        if let Some(sh) = stretched_h {
            let intr_h = (f.size.height - pb_h).max(0.0);
            let lo = if is_intr(&bs.min_height) { intr_h } else { min_h };
            let hi = if is_intr(&bs.max_height) { intr_h } else { max_h };
            let want = clamp(sh, lo, hi) + pb_h;
            if (want - f.size.height).abs() > crate::bfc::EPS {
                let c2 = Constraint { forced_height: Some(want), ..c };
                f = layout_box(ctx, b, &c2);
            }
        }
    }
    let width = f.size.width;
    let height = f.size.height;

    // Along one axis: the border-box offset from the containing block's
    // start, with the free space going to the auto margins. Two auto
    // margins split negative space on the block axis. On the inline axis,
    // the end margin absorbs the deficit (CSS Position 3 §4.2).
    let place = |start: Option<f32>,
                 end: Option<f32>,
                 extent: f32,
                 size: f32,
                 m: (f32, f32),
                 auto: (bool, bool),
                 fallback: f32,
                 align_rect: Option<(f32, f32, f32, bool, Option<f32>)>,
                 vertical: bool| {
        let reversed = start_at_max(cb_ws, !vertical);
        let block_axis = vertical != cb_ws.inline_is_y();
        match (start, end) {
            (Some(s), Some(en)) => {
                // CSS Position 3 §3.5: clamp a negative inset-modified CB to 0
                // by reducing the end inset (or start inset in RTL).
                let imcb = (extent - s - en).max(0.0);
                let imcb_start = if reversed && s + en > extent { extent - en } else { s };
                let free = imcb - size - m.0 - m.1;
                if auto.0 || auto.1 {
                    let margin = match auto {
                        (true, true) if block_axis => free / 2.0,
                        (true, true) if reversed && free < 0.0 => free,
                        (true, true) => (free / 2.0).max(0.0),
                        (true, false) => free,
                        _ => m.0,
                    };
                    (imcb_start + margin, margin)
                } else if let Some((factor, safe_start)) = align_rect
                    .and_then(|(_, _, f, in_cb, ss)| in_cb.then_some((f, ss)))
                    .or_else(|| {
                        crate::align_util::abspos_self_in_cb(
                            bs,
                            b.style.inherited.writing_space(),
                            cb_ws,
                            vertical,
                        )
                    })
                {
                    let eff = match safe_start {
                        Some(sf) if free < 0.0 => sf,
                        _ => factor,
                    };
                    (imcb_start + m.0 + free * eff, m.0)
                } else if reversed {
                    (extent - en - m.1 - size, m.0)
                } else {
                    (s + m.0, m.0)
                }
            }
            (Some(s), None) => (s + m.0, m.0),
            (None, Some(en)) => (extent - en - m.1 - size, m.0),
            (None, None) => {
                if let Some((r_start, r_extent, factor, in_cb, safe_start)) = align_rect {
                    let outer = size + m.0 + m.1;
                    // CSS Position 3 §3.5 (CSSWG #11934): when `safe` alignment uses a static-pos
                    // rectangle inside an outer containing block, safe overflow is tested against
                    // the symmetric/anchored IMCB carved out of the containing block.
                    let (a_start, a_extent) = if safe_start.is_some()
                        && !in_cb
                        && r_start >= 0.0
                        && r_start + r_extent <= extent
                    {
                        if (factor - 0.5).abs() < 0.01 {
                            let center = r_start + r_extent * 0.5;
                            let half = center.min(extent - center).max(0.0);
                            (center - half, 2.0 * half)
                        } else if factor < 0.25 {
                            (r_start, (extent - r_start).max(0.0))
                        } else {
                            (0.0, (r_start + r_extent).max(0.0))
                        }
                    } else {
                        (r_start, r_extent)
                    };
                    let free = a_extent - outer;
                    let eff = match safe_start {
                        Some(sf) if free < 0.0 => sf,
                        _ => factor,
                    };
                    (a_start + free * eff + m.0, m.0)
                } else if !vertical && rtl_static {
                    (fallback - size - m.1, m.0)
                } else {
                    (fallback + m.0, m.0)
                }
            }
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
        static_align.map(|sa| (sa.rect.x, sa.rect.width, sa.x, sa.align_in_cb, sa.safe_x)),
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
        static_align.map(|sa| (sa.rect.y, sa.rect.height, sa.y, sa.align_in_cb, sa.safe_y)),
        true,
    );
    f.margin.left = margin_left;
    f.margin.top = margin_top;
    f.pos = Point::new(x, y);
    if b.inline_content && b.style.inherited.writing_space().inline_is_y()
        && f.abs.iter().any(|a| !a.b.static_inline && a.inline_owner.is_none() && a.static_align.is_none())
    {
        let anchored_left = right.is_none() && (left.is_some() || static_align.map_or(!rtl_static, |sa| sa.x == 0.0));
        project_inline_block_anchors(ctx, b, &mut f, specified_w.is_none() && anchored_left);
    }
    f
}

/// A hypothetical block following inline text starts in the next column. The
/// IFC measures its cursor downwards. Project that distance onto the parent's
/// block axis before the positioned descendant bubbles to its containing block.
fn project_inline_block_anchors(ctx: &mut Ctx, b: &BoxNode<'_>, f: &mut Frag<'_>, auto_from_left: bool) {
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

fn rel_offset(style: &makepad_web_css::ComputedStyle, cb_w: f32, cb_h: Option<f32>, ws: WritingSpace) -> Point {
    let bs = &style.box_style;
    if bs.position != Position::Relative {
        return Point::ZERO;
    }
    let dx = match (bs.inset.left.resolve(cb_w), bs.inset.right.resolve(cb_w)) {
        (Some(l), Some(r)) => if start_at_max(ws, true) { -r } else { l },
        (Some(l), None) => l,
        (None, Some(r)) => -r,
        (None, None) => 0.0,
    };
    let dy = match (bs.inset.top.resolve_opt(cb_h), bs.inset.bottom.resolve_opt(cb_h)) {
        (Some(_), Some(b)) if start_at_max(ws, false) => -b,
        (Some(t), _) => t,
        (None, Some(b)) => -b,
        (None, None) => 0.0,
    };
    Point::new(dx, dy)
}

fn rel_cb_height(frag: &Frag<'_>, inherited_cb_h: Option<f32>) -> Option<f32> {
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
            bs.box_sizing,
        );
    }
    frag.definite_height
        .then(|| (frag.size.height - frag.border.vertical() - frag.padding.vertical()).max(0.0))
}

/// Applies the relative offsets of `frag`'s children, including inline boxes
/// and the text/inline fragments that belong to them.
fn offset_relative(frag: &mut Frag<'_>, inherited_cb: (f32, Option<f32>)) {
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
        let own = rel_offset(&frag.children[i].style, cb_w, cb_h, cb_ws);
        let parent_off = frag.children[i].inline_parent.and_then(|p| cum.get(p).copied()).unwrap_or(Point::ZERO);
        let total = Point::new(own.x + parent_off.x, own.y + parent_off.y);
        cum[i] = total;
        if total.x != 0.0 || total.y != 0.0 {
            frag.children[i].pos = Point::new(frag.children[i].pos.x + total.x, frag.children[i].pos.y + total.y);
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
        for item in &line.items {
            if let FragItem::InlineBox { child, rect } = item {
                let c = &frag.children[*child];
                if c.id == Some(target) {
                    rects.push((
                        Rect::new(at.x + rect.x, at.y + rect.y, rect.width, rect.height),
                        c.border,
                        &c.style.inherited,
                    ));
                }
            }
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
        let stops_cb = (c.style.box_style.position != Position::Static && !c.is_ib_rel_wrapper)
            || c.style.box_style.establishes_abs_cb();
        if !stops_cb {
            collect_inline_cb(c, target, Point::new(at.x + c.pos.x, at.y + c.pos.y), rects, fallback);
        }
    }
}

fn find_inline_cb(frag: &Frag<'_>, target: LayoutNodeId) -> Option<(Rect, WritingSpace)> {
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
    let x_reversed = start_at_max(style.writing_space(), true);
    let span = |first_low: f32, first_high: f32, last_low: f32, last_high: f32, x| {
        if x && x_reversed {
            (last_low.min(first_high), (first_high - last_low).max(0.0))
        } else {
            (first_low, (last_high - first_low).max(0.0))
        }
    };
    let (x, w) = span(first.x + border.left, first.right() - border.right, last.x + border.left, last.right() - border.right, true);
    let (y, h) = span(first.y + border.top, first.bottom() - border.bottom, last.y + border.top, last.bottom() - border.bottom, false);
    Some((Rect::new(x, y, w, h), style.writing_space()))
}

fn in_top_layer(b: &BoxNode<'_>) -> bool {
    b.style.box_style.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::Overlay)) == Some("auto")
}

/// Resolves the out-of-flow boxes below `frag`. Each is laid out against
/// its containing block and becomes a child of that block's fragment.
/// Returns the ones whose containing block is further up, their static
/// positions relative to `frag`'s border box.
fn finish<'a>(
    ctx: &mut Ctx,
    frag: &mut Frag<'a>,
    is_root: bool,
    in_flex_or_grid: bool,
    inherited_cb: (f32, Option<f32>),
) -> Vec<AbsPending<'a>> {
    offset_relative(frag, inherited_cb);
    let own_cb = {
        let is_anon = frag.id.is_none()
            && frag.style.box_style.height.is_auto()
            && !frag.definite_height
            && frag.content == PaintContent::Box;
        if is_anon {
            inherited_cb
        } else {
            let w = (frag.size.width - frag.border.horizontal() - frag.padding.horizontal()).max(0.0);
            let h = rel_cb_height(frag, inherited_cb.1);
            (w, h)
        }
    };
    let mut pending: Vec<AbsPending<'a>> = std::mem::take(&mut frag.abs);
    crate::writing_flex_pos::block_static_positions(frag, &mut pending);
    let child_in_fg = matches!(frag.style.box_style.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid);
    for child in &mut frag.children {
        let at = child.pos;
        let item_order = if child_in_fg && !child.style.is_out_of_flow() {
            Some(child.style.box_style.order)
        } else {
            None
        };
        for mut p in finish(ctx, child, false, child_in_fg, own_cb) {
            p.static_pos = Point::new(p.static_pos.x + at.x, p.static_pos.y + at.y);
            if let Some(sa) = &mut p.static_align {
                sa.rect.x += at.x;
                sa.rect.y += at.y;
                sa.align_in_cb = false;
            }
            if let Some(o) = item_order {
                p.flex_order = o;
            }
            pending.push(p);
        }
    }
    if pending.is_empty() { return pending }
    // Resolve abspos boxes whose containing block is a positioned inline inside `frag`.
    // Wait until a real container (not an anonymous IB-split block) so all split pieces are visible.
    let mut added_abs = false;
    let can_resolve_inline_cb = frag.id.is_some()
        || is_root
        || matches!(frag.style.box_style.display, Display::TableCell);
    if can_resolve_inline_cb && pending.iter().any(|p| p.b.inline_cb.is_some()) {
        let mut rest = Vec::with_capacity(pending.len());
        for p in pending {
            if let Some(cb_id) = p.b.inline_cb.filter(|_| !in_top_layer(p.b)) {
                if let Some((cb_rect, inline_ws)) = find_inline_cb(frag, cb_id) {
                    let origin = Point::new(cb_rect.x, cb_rect.y);
                    let size = Size::new(cb_rect.width, cb_rect.height);
                    let sa = p.static_align.map(|mut sa| {
                        sa.rect.x -= origin.x;
                        sa.rect.y -= origin.y;
                        sa
                    });
                    let static_pos = Point::new(p.static_pos.x - origin.x, p.static_pos.y - origin.y);
                    let mut f = layout_abspos_in(ctx, p.b, size, inline_ws, static_pos, sa, p.rtl_static);
                    if p.b.style.box_style.position == Position::Fixed {
                        f.non_viewport_fixed = true;
                    }
                    if p.inherited_opacity < 1.0 {
                        Arc::make_mut(&mut f.style).box_style.opacity *= p.inherited_opacity;
                    }
                    f.stacking_parent_order = p.stacking_parent_order;
                    f.flex_order = p.flex_order;
                    f.pos = Point::new(f.pos.x + origin.x, f.pos.y + origin.y);
                    let at = f.pos;
                    for mut q in finish(ctx, &mut f, false, child_in_fg, own_cb) {
                        q.stacking_parent_order = q.stacking_parent_order.or(p.stacking_parent_order);
                        q.static_pos = Point::new(q.static_pos.x + at.x, q.static_pos.y + at.y);
                        if let Some(sa) = &mut q.static_align {
                            sa.rect.x += at.x;
                            sa.rect.y += at.y;
                            sa.align_in_cb = false;
                        }
                        rest.push(q);
                    }
                    frag.children.push(f);
                    added_abs = true;
                    continue;
                }
            }
            rest.push(p);
        }
        pending = rest;
    }
    let is_sc = forms_stacking_context(&frag.style, frag.content == PaintContent::Inline, in_flex_or_grid);
    let positioned = frag.style.box_style.position != Position::Static
        && frag.content != PaintContent::Inline
        && !frag.is_ib_rel_wrapper;
    let captures_fixed = frag.style.box_style.establishes_abs_cb() && frag.content != PaintContent::Inline;
    if !positioned && !captures_fixed && !is_root {
        if added_abs {
            frag.children.sort_by_key(|c| if c.style.is_out_of_flow() { (1u8, c.flex_order, c.order) } else { (0u8, 0, 0) });
        }
        for p in &mut pending {
            if let Some(sa) = &mut p.static_align {
                sa.align_in_cb = false;
            }
            if is_sc {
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
    let cb_ws = frag.style.inherited.writing_space();
    let mut out = Vec::new();
    while let Some(mut p) = pending.pop() {
        let fixed = p.b.style.box_style.position == Position::Fixed;
        let top_layer = in_top_layer(p.b);
        if top_layer && !is_root {
            out.push(p);
            continue;
        }
        let (origin, size, sa) = if top_layer {
            let size = ctx.viewport;
            let rect = Rect::new(0.0, 0.0, size.width, size.height);
            let aligned = |vertical| {
                crate::align_util::abspos_self_in_cb(&p.b.style.box_style, p.b.style.inherited.writing_space(), cb_ws, vertical)
                    .unwrap_or((u8::from(start_at_max(cb_ws, !vertical)) as f32, None))
            };
            let (x, safe_x) = aligned(false);
            let (y, safe_y) = aligned(true);
            p.stacking_parent_order = None;
            (initial_origin, size, Some(StaticAlign { rect, x, y, safe_x, safe_y, align_in_cb: true }))
        } else if is_root && !captures_fixed && (fixed || !positioned) {
            let sa = p.static_align.map(|mut sa| {
                sa.rect.x -= initial_origin.x;
                sa.rect.y -= initial_origin.y;
                sa.align_in_cb = false;
                sa
            });
            (initial_origin, ctx.viewport, sa)
        } else if fixed && !captures_fixed {
            if let Some(sa) = &mut p.static_align {
                sa.align_in_cb = false;
            }
            if is_sc { p.stacking_parent_order.get_or_insert(frag.order); }
            out.push(p);
            continue;
        } else if let Some(grid_info) = &frag.grid_abspos {
            // Grid 1 §9.1: any out-of-flow descendant whose CB is this grid container uses
            // its grid-area containing block in padding-box coordinates.
            let area = grid_info.area_for(p.b);
            let origin = Point::new(padding_origin.x + area.x, padding_origin.y + area.y);
            let size = Size::new(area.width, area.height);
            let sa = p.static_align.map(|mut sa| {
                if sa.align_in_cb {
                    sa.rect = Rect::new(0.0, 0.0, size.width, size.height);
                } else {
                    // A descendant's static parent (e.g. a flex item)
                    // supplied its own rectangle in this fragment's space.
                    sa.rect.x -= origin.x;
                    sa.rect.y -= origin.y;
                }
                sa
            });
            (origin, size, sa)
        } else {
            let sa = p.static_align.map(|mut sa| {
                sa.rect.x -= padding_origin.x;
                sa.rect.y -= padding_origin.y;
                sa
            });
            (padding_origin, padding_size, sa)
        };
        let static_pos = Point::new(p.static_pos.x - origin.x, p.static_pos.y - origin.y);
        let mut f = layout_abspos_in(ctx, p.b, size, cb_ws, static_pos, sa, p.rtl_static);
        if p.inherited_opacity < 1.0 {
            Arc::make_mut(&mut f.style).box_style.opacity *= p.inherited_opacity;
        }
        f.stacking_parent_order = p.stacking_parent_order;
        f.flex_order = p.flex_order;
        f.pos = Point::new(f.pos.x + origin.x, f.pos.y + origin.y);
        // The new box is positioned, so only fixed boxes come back from it.
        let at = f.pos;
        for mut q in finish(ctx, &mut f, false, child_in_fg, own_cb) {
            // A fixed descendant can pass through this box and every
            // stacking context the box crossed before reaching its CB.
            q.stacking_parent_order = q.stacking_parent_order.or(p.stacking_parent_order);
            q.static_pos = Point::new(q.static_pos.x + at.x, q.static_pos.y + at.y);
            if let Some(sa) = &mut q.static_align {
                sa.rect.x += at.x;
                sa.rect.y += at.y;
                sa.align_in_cb = false;
            }
            pending.push(q);
        }
        frag.children.push(f);
    }
    // The boxes added here go in paint order (flex/grid item `order` then
    // document order), after the in-flow children, whose indices the line items refer to.
    frag.children.sort_by_key(|c| if c.style.is_out_of_flow() { (1u8, c.flex_order, c.order) } else { (0u8, 0, 0) });
    if frag.children.iter().any(|c| c.style.is_out_of_flow() && c.flex_order != 0) {
        let mut orders: Vec<u32> = frag.children.iter().filter(|c| c.style.is_out_of_flow()).map(|c| c.order).collect();
        orders.sort_unstable();
        for (c, o) in frag.children.iter_mut().filter(|c| c.style.is_out_of_flow()).zip(orders) {
            c.order = o;
        }
    }
    out
}

/// Resolves every positioned box of the tree under the root fragment.
pub(crate) fn finish_positioned<'a>(ctx: &mut Ctx, root: &mut Frag<'a>) {
    let vp = ctx.viewport;
    let off = rel_offset(&root.style, vp.width, Some(vp.height), root.style.inherited.writing_space());
    root.pos = Point::new(root.pos.x + off.x, root.pos.y + off.y);
    finish(ctx, root, true, false, (vp.width, Some(vp.height)));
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
