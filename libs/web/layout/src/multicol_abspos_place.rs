#![forbid(unsafe_code)]
//! Out-of-flow abspos sizing and placement against an explicit containing-block
//! [`WritingSpace`] and optional safe-alignment `static_bounds` for inner
//! multicol positioned resolution.

use crate::bfc::{
    box_edges, clamp, content_size, height_sensitive, intrinsic_content_widths, layout_box,
    layout_box_in_bfc, min_max, ratio_box, ratio_w, Constraint, Ctx, WidthMode, EPS,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{Frag, StaticAlign};
use crate::writing_flex_pos::{start_at_max, widths_with_height, VerticalItem};
use makepad_web_css::{
    AlignSelf, ContainerType, Direction, JustifySelf, LengthOrAuto, PropId, WritingSpace,
};
use makepad_web_types::{FormControlKind, Point, Rect, Size};

/// Lays out an absolutely/fixed positioned box against an explicit `cb_ws` and
/// optional `static_bounds` (identical to `positioned::layout_abspos_in`).
///
/// Fast path: when `b` shares `cb_ws.mode` and `static_bounds.is_none()`,
/// `crate::positioned::layout_abspos` constructs the exact same `WritingSpace`
/// and runs bit-for-bit identically.
#[allow(clippy::too_many_arguments)]
pub(super) fn layout_abspos_with_cb<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    cb: Size,
    cb_ws: WritingSpace,
    static_pos: Point,
    static_align: Option<StaticAlign>,
    rtl_static: bool,
    static_bounds: Option<Rect>,
) -> Frag<'a> {
    if b.style.inherited.writing_mode() == cb_ws.mode && static_bounds.is_none() {
        return crate::positioned::layout_abspos(
            ctx,
            b,
            cb,
            cb_ws.dir == Direction::Rtl,
            static_pos,
            static_align,
            rtl_static,
        );
    }
    layout_abspos_in_cb(ctx, b, cb, cb_ws, static_pos, static_align, rtl_static, static_bounds)
}

#[allow(clippy::too_many_arguments)]
fn layout_abspos_in_cb<'a>(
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
    let left = bs.pos.inset.left.resolve(cb.width);
    let right = bs.pos.inset.right.resolve(cb.width);
    let top = bs.pos.inset.top.resolve(cb.height);
    let bottom = bs.pos.inset.bottom.resolve(cb.height);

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
    } else {
        (cb.width - left.unwrap_or(0.0) - right.unwrap_or(0.0)).max(0.0)
    };
    let avail_cb_h = if top.is_none() && bottom.is_none() {
        static_space(
            cb.height,
            static_pos.y,
            start_at_max(cb_ws, false),
            static_align.map(|s| (s.rect.y, s.rect.height, s.y)),
        )
    } else {
        (cb.height - top.unwrap_or(0.0) - bottom.unwrap_or(0.0)).max(0.0)
    };

    let replaced = match &b.kind {
        BoxKind::Replaced(r) => Some(crate::sizing::replaced_size_with_edges(
            ctx,
            b,
            r,
            [Some(cb.width), Some(cb.height)],
            [Some(avail_cb_w), Some(avail_cb_h)],
            e,
            [None; 2],
            true,
        )),
        _ => None,
    };
    let stretch_h_value = |v| crate::sizing_l4::stretch_in_space(v, cb.height, avail_cb_h, e.margin.vertical(), pb_h);
    let stretch_w_value = |v| crate::sizing_l4::stretch_in_space(v, cb.width, avail_cb_w, e.margin.horizontal(), pb_w);
    let is_table = matches!(b.kind, BoxKind::Table);
    // Tables 3 §abspos: a table is never given more than its containing block has.
    let avail_cb_w = if is_table { avail_cb_w.min(cb.width) } else { avail_cb_w };
    let semi_replaced_stretch = matches!(
        &b.kind,
        BoxKind::Replaced(r) if matches!(
            r.content.form(),
            Some(
                FormControlKind::Button { .. }
                    | FormControlKind::TextInput { .. }
                    | FormControlKind::Select { .. }
                    | FormControlKind::Range { .. }
            )
        )
    );
    let available = (avail_cb_w - e.margin.horizontal() - pb_w).max(0.0);
    let (min_h, max_h) = min_max(&bs.limits.min_height, &bs.limits.max_height, Some(cb.height), pb_h, bs.limits.box_sizing);
    let min_h = stretch_h_value(&bs.limits.min_height).unwrap_or(min_h);
    let max_h = stretch_h_value(&bs.limits.max_height).unwrap_or(max_h);
    let stretched_h = match (top, bottom) {
        (Some(t), Some(bt)) => Some(clamp(
            ((cb.height - t - bt).max(0.0) - e.margin.vertical() - pb_h).max(0.0),
            min_h,
            max_h,
        )),
        _ => None,
    };
    let ratio = bs.limits.aspect_ratio.effective(None).filter(|_| replaced.is_none());
    let rbox = ratio_box(bs);
    let calculated = crate::sizing_l4::definite_calc_sizes(
        bs,
        [Some(cb.width), Some(cb.height)],
        [pb_w, pb_h],
        [None; 2],
        ratio,
    );
    let definite_h = calculated[1]
        .or_else(|| stretch_h_value(&bs.height))
        .or_else(|| content_size(&bs.height, Some(cb.height), pb_h, bs.limits.box_sizing))
        .map(|h| clamp(h, min_h, max_h));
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
                let (lo, hi) = min_max(&bs.limits.min_width, &bs.limits.max_width, Some(cb.width), pb_w, bs.limits.box_sizing);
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
                    crate::sizing::resolve_width_value(v, Some(cb.width), available, pb_w, m_h, bs.limits.box_sizing, &mut intr)
                };
                let w = val(&bs.width);
                let min_val = val(&bs.limits.min_width);
                let max_val = val(&bs.limits.max_width);
                let mn = min_val.unwrap_or_else(|| {
                    if matches!(bs.limits.min_width, LengthOrAuto::FitContent(Some(_))) { intr().0 } else { 0.0 }
                });
                let mx = max_val.unwrap_or_else(|| {
                    if matches!(bs.limits.max_width, LengthOrAuto::FitContent(Some(_))) { intr().1 } else { f32::INFINITY }
                });
                (w, mn, mx)
            } else {
                crate::sizing::width_limits_with_margin(ctx, b, Some(cb.width), available, pb_w, e.margin.horizontal())
            }
        }
    };

    let mut specified_w = stretch_w_value(&bs.width).or(specified_w);
    let calc_limit = |ctx: &mut Ctx, id| {
        crate::sizing_l4::calc_with_intrinsics(bs, id, Some(cb.width), pb_w, available, 0.0, || {
            match own_h_for_intr {
                Some(h) => widths_with_height(ctx, b, h),
                None => intrinsic_content_widths(ctx, b),
            }
        })
    };
    let min_w = calc_limit(ctx, PropId::MinWidth).or_else(|| stretch_w_value(&bs.limits.min_width)).unwrap_or(min_w);
    let max_w = calc_limit(ctx, PropId::MaxWidth).or_else(|| stretch_w_value(&bs.limits.max_width)).unwrap_or(max_w);
    let width_is_length =
        stretch_w_value(&bs.width).is_some() || replaced.is_some() || matches!(bs.width, LengthOrAuto::Length(_));
    let ratio_from = if width_is_length {
        None
    } else {
        definite_h.or(stretched_h.filter(|_| left.is_none() || right.is_none()))
    };
    if let (Some(r), Some(h)) = (ratio, ratio_from) {
        let mut w = ratio_w(h, r, pb_w, pb_h, rbox);
        if calculated[0].is_none()
            && bs.limits.min_width.is_auto()
            && !crate::sizing::axis_scrolls(bs.overflow_x)
            && bs.fx.container_type == ContainerType::Normal
        {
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

    let justify_stretch = matches!(bs.grid.justify_self, JustifySelf::Auto | JustifySelf::Normal | JustifySelf::Stretch);
    let align_stretch = matches!(bs.align_self, AlignSelf::Auto | AlignSelf::Normal | AlignSelf::Stretch);
    let (stretch_w, stretch_h) = if cb_ws.inline_is_y() {
        (align_stretch, justify_stretch)
    } else {
        (justify_stretch, align_stretch)
    };
    let content_w = match (specified_w, left, right) {
        (Some(w), _, _) => clamp(transfer_h_limits(w), min_w, max_w),
        (None, Some(_), Some(_)) if !is_table && stretch_w => clamp(transfer_h_limits(available), min_w, max_w),
        (None, _, _) => {
            let (lo, hi) = crate::sizing::contained_width(b).map_or_else(
                || match own_h_for_intr {
                    Some(h) => widths_with_height(ctx, b, h),
                    None => intrinsic_content_widths(ctx, b),
                },
                |w| (w, w),
            );
            clamp(transfer_h_limits(hi.min(available.max(lo))), min_w, max_w)
        }
    };

    let lines = (replaced.is_none() && (specified_w.is_none() || bs.height.is_auto()))
        .then(|| {
            let stretch = stretched_h.filter(|_| stretch_h && bs.height.is_auto());
            let block = (specified_w.is_some() || (left.is_some() && right.is_some() && stretch_w)).then_some(content_w);
            VerticalItem::measure_in_width(ctx, b, &e, Some(cb.height), avail_cb_h, stretch, block)
        })
        .flatten();
    let width = match &lines {
        Some(v) if specified_w.is_none() && !(left.is_some() && right.is_some() && stretch_w) => {
            clamp(v.block, min_w, max_w) + pb_w
        }
        _ => content_w + pb_w,
    };

    let is_intr = |v: &LengthOrAuto| {
        matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
    };
    let intr_h_limit = is_intr(&bs.limits.min_height) || is_intr(&bs.limits.max_height);
    let probe_height = definite_h.filter(|_| {
        intr_h_limit
            && matches!(b.kind, BoxKind::Block)
            && !b.style.inherited.writing_mode().is_vertical()
            && height_sensitive(b)
    });
    let forced_height = match (replaced, stretched_h) {
        (Some(_), Some(h)) if semi_replaced_stretch && bs.height.is_auto() && !e.auto[0] && !e.auto[2] => {
            Some(h + pb_h)
        }
        (Some(s), _) => Some(s.height + pb_h),
        (None, Some(h))
            if !is_table
                && stretch_h
                && bs.height.is_auto()
                && !intr_h_limit
                && (ratio.is_none() || ratio_from.is_some()) =>
        {
            Some(h + pb_h)
        }
        _ => lines.filter(|_| bs.height.is_auto()).map(|v| v.inline() + pb_h),
    };
    let uses_height_stretch = [&bs.height, &bs.limits.min_height, &bs.limits.max_height]
        .iter()
        .any(|v| matches!(v, LengthOrAuto::Stretch(_)));
    let forced_height = if (uses_height_stretch || calculated[1].is_some()) && replaced.is_none() {
        definite_h
            .map(|v| v + pb_h)
            .or(forced_height.map(|v| clamp(v - pb_h, min_h, max_h) + pb_h))
    } else {
        forced_height
    };

    let c = Constraint {
        cb_width: cb.width,
        cb_height: Some(cb.height),
        width: WidthMode::Forced(width),
        forced_height: probe_height.map(|h| h + pb_h).or(forced_height),
        independent: true,
    };
    let layout = |ctx: &mut Ctx, c: Constraint| {
        if replaced.is_some() {
            layout_box(ctx, b, &Constraint { cb_width: cb_inline, ..c })
        } else {
            layout_box_in_bfc(ctx, b, &c, &mut Default::default(), Point::ZERO, e, false, false, Default::default())
        }
    };
    let mut f = layout(ctx, c);
    let constrained = probe_height.or_else(|| {
        stretched_h.filter(|_| replaced.is_none() && intr_h_limit && bs.height.is_auto())
    });
    if let Some(preferred) = constrained {
        let intrinsic = if probe_height.is_some() {
            f.flow_height
        } else {
            (f.size.height - pb_h).max(0.0)
        };
        let lo = if is_intr(&bs.limits.min_height) { intrinsic } else { min_h };
        let hi = if is_intr(&bs.limits.max_height) { intrinsic } else { max_h };
        let want = clamp(preferred, lo, hi) + pb_h;
        if (want - f.size.height).abs() > EPS {
            f = layout(ctx, Constraint { forced_height: Some(want), ..c });
        }
    }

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
        f.size.width,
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
        f.size.height,
        (e.margin.top, e.margin.bottom),
        (e.auto[0], e.auto[2]),
        static_pos.y,
        static_align.map(|sa| (sa.rect.y, sa.rect.height, sa.y, sa.align_in_cb, sa.safe_y)),
        true,
    );
    f.margin.left = margin_left;
    f.margin.top = margin_top;
    f.pos = Point::new(x, y);

    if b.inline_content
        && b.style.inherited.writing_space().inline_is_y()
        && f.abs.iter().any(|a| !a.b.static_inline && a.inline_owner.is_none() && a.static_align.is_none())
    {
        let anchored_left = right.is_none() && (left.is_some() || static_align.map_or(!rtl_static, |sa| sa.x == 0.0));
        project_inline_block_anchors(ctx, b, &mut f, specified_w.is_none() && anchored_left);
    }
    f
}

/// Bit-for-bit parity with `positioned_static::project_inline_block_anchors`.
fn project_inline_block_anchors(ctx: &mut Ctx, b: &BoxNode<'_>, f: &mut Frag<'_>, auto_from_left: bool) {
    let ws = b.style.inherited.writing_space();
    let left = f.border.left + f.padding.left;
    let top = f.border.top + f.padding.top;
    let block = (f.size.width - f.border.horizontal() - f.padding.horizontal()).max(0.0);
    let inline = (f.size.height - f.border.vertical() - f.padding.vertical()).max(0.0);
    let reflow = ((inline - block).abs() > EPS).then(|| {
        crate::ifc::layout_inline(ctx, b, inline, None, &mut crate::floats::FloatContext::default(), Point::ZERO)
    });
    let cursors = reflow.as_ref().map(|logical| {
        logical.abs.iter().map(|anchor| (anchor.b.order, anchor.static_pos.y)).collect::<std::collections::BTreeMap<_, _>>()
    });
    let lines_end = reflow.as_ref().map_or_else(
        || f.lines.last().map_or(0.0, |line| line.rect.bottom() - top),
        |logical| logical.height,
    );
    let reversed = ws.mode.is_block_rtl();
    let grows_right = auto_from_left && (block - lines_end).abs() <= EPS;
    for anchor in &mut f.abs {
        if anchor.b.static_inline || anchor.inline_owner.is_some() || anchor.static_align.is_some() {
            continue;
        }
        let cursor = cursors
            .as_ref()
            .and_then(|all| all.get(&anchor.b.order))
            .copied()
            .unwrap_or(anchor.static_pos.y - top);
        let x = left + if reversed { block - cursor } else { cursor };
        let item = anchor.b.style.inherited.writing_space();
        let align = |vertical| crate::align_util::abspos_self_in_cb(&anchor.b.style.box_style, item, ws, vertical);
        let (ax, safe_x) = align(false).unwrap_or((u8::from(reversed && !grows_right) as f32, None));
        let (ay, safe_y) = align(true).unwrap_or((u8::from(start_at_max(ws, false)) as f32, None));
        anchor.static_align = Some(StaticAlign {
            rect: Rect::new(x, top, 0.0, inline),
            x: ax,
            y: ay,
            safe_x,
            safe_y,
            align_in_cb: false,
        });
    }
}
