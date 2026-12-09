#![forbid(unsafe_code)]
//! Positioned layout, run once the normal flow has its final sizes:
//! relative offsets, and absolutely positioned and fixed boxes against
//! their containing blocks (CSS 2.1 sections 10.3.7 and 10.6.4).

use crate::bfc::{
    box_edges, clamp, content_size, intrinsic_content_widths, layout_box, layout_box_in_bfc, min_max, ratio_box,
    ratio_w, Constraint, Ctx, WidthMode,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::writing_flex_pos::{start_at_max, widths_with_height};
#[path = "positioned_static.rs"]
mod static_pos;
use static_pos::{project_inline_block_anchors, rel_offset, rel_cb_height, offset_relative, find_inline_cb, in_top_layer};
use crate::paintable::{AbsPending, Frag, PaintContent, StaticAlign};
use makepad_web_css::{forms_stacking_context, AlignSelf, ContainerType, Direction, Display, JustifySelf, LengthOrAuto, Position, WritingSpace};
use makepad_web_types::{Point, Rect, Size};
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
    layout_abspos_in(ctx, b, cb, ws, static_pos, static_align, rtl_static, None)
}

fn layout_abspos_in<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    cb: Size,
    cb_ws: WritingSpace,
    static_pos: Point,
    static_align: Option<StaticAlign>,
    rtl_static: bool,
    static_bounds: Option<Rect>,
) -> Frag<'a> {
    let bs = &b.style.box_style;
    let cb_inline = if cb_ws.inline_is_y() { cb.height } else { cb.width };
    let e = box_edges(&b.style, cb_inline);
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let left = bs.inset.left.resolve(cb.width);
    let right = bs.inset.right.resolve(cb.width);
    let top = bs.inset.top.resolve(cb.height);
    let bottom = bs.inset.bottom.resolve(cb.height);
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
    } else { (cb.width - left.unwrap_or(0.0) - right.unwrap_or(0.0)).max(0.0) };
    let avail_cb_h = if top.is_none() && bottom.is_none() {
        static_space(cb.height, static_pos.y, start_at_max(cb_ws, false), static_align.map(|s| (s.rect.y, s.rect.height, s.y)))
    } else { (cb.height - top.unwrap_or(0.0) - bottom.unwrap_or(0.0)).max(0.0) };
    let replaced = match &b.kind {
        BoxKind::Replaced(r) => Some(crate::sizing::replaced_size_with_edges(ctx, b, r,
            [Some(cb.width), Some(cb.height)], [Some(avail_cb_w), Some(avail_cb_h)], e, [None; 2], true)),
        _ => None,
    };
    let stretch_h_value = |v| crate::sizing_l4::stretch_in_space(v, cb.height, avail_cb_h, e.margin.vertical(), pb_h);
    let stretch_w_value = |v| crate::sizing_l4::stretch_in_space(v, cb.width, avail_cb_w, e.margin.horizontal(), pb_w);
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
    let available = (avail_cb_w - e.margin.horizontal() - pb_w).max(0.0);
    let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, Some(cb.height), pb_h, bs.box_sizing);
    let min_h = stretch_h_value(&bs.min_height).unwrap_or(min_h);
    let max_h = stretch_h_value(&bs.max_height).unwrap_or(max_h);
    let stretched_h = match (top, bottom) {
        (Some(t), Some(bt)) => Some(clamp(((cb.height - t - bt).max(0.0) - e.margin.vertical() - pb_h).max(0.0), min_h, max_h)),
        _ => None,
    };
    let ratio = bs.aspect_ratio.effective(None).filter(|_| replaced.is_none());
    let rbox = ratio_box(bs);
    // With a ratio, a definite height (given, or set by `top` and `bottom`
    // when `left` and `right` do not set the width) sizes an auto/keyword width.
    let calculated = crate::sizing_l4::definite_calc_sizes(bs, [Some(cb.width), Some(cb.height)],
        [pb_w, pb_h], [None; 2], ratio);
    let definite_h = calculated[1].or_else(|| stretch_h_value(&bs.height)).or_else(|| content_size(&bs.height, Some(cb.height), pb_h, bs.box_sizing)).map(|h| clamp(h, min_h, max_h));
    let own_h_for_intr = definite_h.or(stretched_h.filter(|_| !is_table && bs.height.is_auto()));
    let (specified_w, min_w, max_w) = match replaced {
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
                crate::sizing::width_limits_with_margin(ctx, b, Some(cb.width), available, pb_w, e.margin.horizontal())
            }
        }
    };
    // The BFC evaluates an out-of-flow width calculation using the forced
    // width as its keyword basis. Supply the ratio-transferred basis once.
    let mut specified_w = stretch_w_value(&bs.width).or(specified_w);
    let calc_limit = |ctx: &mut Ctx, id| crate::sizing_l4::calc_with_intrinsics(
        bs, id, Some(cb.width), pb_w, available, 0.0, || match own_h_for_intr {
            Some(h) => widths_with_height(ctx, b, h),
            None => intrinsic_content_widths(ctx, b),
        });
    let min_w = calc_limit(ctx, makepad_web_css::PropId::MinWidth).or_else(|| stretch_w_value(&bs.min_width)).unwrap_or(min_w);
    let max_w = calc_limit(ctx, makepad_web_css::PropId::MaxWidth).or_else(|| stretch_w_value(&bs.max_width)).unwrap_or(max_w);
    let width_is_length = stretch_w_value(&bs.width).is_some() || replaced.is_some() || matches!(bs.width, LengthOrAuto::Length(_));
    let ratio_from = if width_is_length {
        None
    } else {
        definite_h.or(stretched_h.filter(|_| left.is_none() || right.is_none()))
    };
    if let (Some(r), Some(h)) = (ratio, ratio_from) {
        let mut w = ratio_w(h, r, pb_w, pb_h, rbox);
        if calculated[0].is_none() && bs.min_width.is_auto() && !crate::sizing::axis_scrolls(bs.overflow_x) && bs.container_type == ContainerType::Normal {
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
            let (lo, hi) = crate::sizing::contained_width(b).map_or_else(|| match own_h_for_intr {
                Some(h) => widths_with_height(ctx, b, h),
                None => intrinsic_content_widths(ctx, b),
            }, |w| (w, w));
            clamp(transfer_h_limits(hi.min(available.max(lo))), min_w, max_w)
        }
    };
    // A vertical box of inline content breaks its lines along y: its
    // shrink-to-fit inline size is a height and its block size a width.
    let lines = (replaced.is_none() && (specified_w.is_none() || bs.height.is_auto())).then(|| {
        let stretch = stretched_h.filter(|_| stretch_h && bs.height.is_auto());
        let block = (specified_w.is_some() || (left.is_some() && right.is_some() && stretch_w)).then_some(content_w);
        crate::writing_flex_pos::VerticalItem::measure_in_width(ctx, b, &e, Some(cb.height), avail_cb_h, stretch, block)
    }).flatten();
    let width = match &lines {
        Some(v) if specified_w.is_none() && !(left.is_some() && right.is_some() && stretch_w) => clamp(v.block, min_w, max_w) + pb_w,
        _ => content_w + pb_w,
    };

    let is_intr = |v: &LengthOrAuto| {
        matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
    };
    let intr_h_limit = is_intr(&bs.min_height) || is_intr(&bs.max_height);
    // A definite abspos height supplies the percentage basis for its children,
    // including when their resulting flow height determines an intrinsic limit.
    let probe_height = definite_h.filter(|_| intr_h_limit && matches!(b.kind, BoxKind::Block)
        && !b.style.inherited.writing_mode().is_vertical() && crate::bfc::height_sensitive(b));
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
    let uses_height_stretch = [&bs.height, &bs.min_height, &bs.max_height].iter()
        .any(|v| matches!(v, LengthOrAuto::Stretch(_)));
    let forced_height = if (uses_height_stretch || calculated[1].is_some()) && replaced.is_none() {
        definite_h.map(|v| v + pb_h).or(forced_height.map(|v| clamp(v - pb_h, min_h, max_h) + pb_h))
    } else { forced_height };
    let c = Constraint {
        cb_width: cb.width,
        cb_height: Some(cb.height),
        width: WidthMode::Forced(width),
        forced_height: probe_height.map(|h| h + pb_h).or(forced_height),
        independent: true,
    };
    let layout = |ctx: &mut Ctx, c: Constraint| {
        if replaced.is_some() {
            // Both border-box dimensions are final. Only percentage edges
            // still need a basis when the replaced fragment is constructed.
            layout_box(ctx, b, &Constraint { cb_width: cb_inline, ..c })
        } else {
            layout_box_in_bfc(ctx, b, &c, &mut Default::default(), Point::ZERO, e, false, false, Default::default())
        }
    };
    let mut f = layout(ctx, c);
    let constrained = probe_height.or_else(|| stretched_h.filter(|_| replaced.is_none() && intr_h_limit && bs.height.is_auto()));
    if let Some(preferred) = constrained {
        let intrinsic = if probe_height.is_some() { f.flow_height } else { (f.size.height - pb_h).max(0.0) };
        let lo = if is_intr(&bs.min_height) { intrinsic } else { min_h };
        let hi = if is_intr(&bs.max_height) { intrinsic } else { max_h };
        let want = clamp(preferred, lo, hi) + pb_h;
        if (want - f.size.height).abs() > crate::bfc::EPS {
            f = layout(ctx, Constraint { forced_height: Some(want), ..c });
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
                    let (low, high) = static_bounds.map_or((0.0, extent), |bounds| {
                        if vertical { (bounds.y, bounds.bottom()) } else { (bounds.x, bounds.right()) }
                    });
                    let (a_start, a_extent) = if safe_start.is_some() && (!in_cb || static_bounds.is_some()) {
                        if (factor - 0.5).abs() < 0.01 {
                            let center = r_start + r_extent * 0.5;
                            let half = (center - low).min(high - center).max(0.0);
                            (center - half, 2.0 * half)
                        } else if factor < 0.25 {
                            (r_start, (high - r_start).max(0.0))
                        } else {
                            (low, (r_start + r_extent - low).max(0.0))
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
                // The static rectangle and its aligned edges are physical. Its
                // overflow-alignment keywords follow the logical axes into the
                // absolute containing block, whose flow-start is the safe edge.
                let from = child.style.inherited.writing_space();
                let to = frag.style.inherited.writing_space();
                if from != to {
                    if from.inline_is_y() != to.inline_is_y() {
                        std::mem::swap(&mut sa.safe_x, &mut sa.safe_y);
                    }
                    sa.safe_x = sa.safe_x.map(|_| u8::from(start_at_max(to, true)) as f32);
                    sa.safe_y = sa.safe_y.map(|_| u8::from(start_at_max(to, false)) as f32);
                }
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
                    let mut f = layout_abspos_in(ctx, p.b, size, inline_ws, static_pos, sa, p.rtl_static, None);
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
    let captures_fixed = static_pos::captures_fixed(frag);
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
            p.stacking_parent_order = None;
            p.flex_order = 0;
            (initial_origin, size, Some(static_pos::top_layer_alignment(p.b, cb_ws, size)))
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
        // A grid area supplies the positioning edges. Safe self-alignment
        // can use the enclosing grid's padding box on the unanchored side.
        let static_bounds = frag.grid_abspos.as_ref().and(sa)
            .filter(|s| !top_layer && s.align_in_cb && (s.safe_x.is_some() || s.safe_y.is_some()))
            .map(|_| Rect::new(padding_origin.x - origin.x, padding_origin.y - origin.y,
                padding_size.width, padding_size.height));
        let mut f = layout_abspos_in(ctx, p.b, size, cb_ws, static_pos, sa, p.rtl_static, static_bounds);
        f.non_viewport_fixed = fixed && captures_fixed && !top_layer;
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
