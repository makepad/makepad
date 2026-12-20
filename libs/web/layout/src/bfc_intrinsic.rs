#![forbid(unsafe_code)]

//! Intrinsic contributions and size dependencies for block layout.

use crate::bfc::{Ctx, BoxEdges};
use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::sizing::{box_edges, clamp, collapsed_table, content_size, intrinsic_content_widths_with_own_h,
    min_max, ratio_box, ratio_w, replaced_used_size, resolve_width_value, width_limits};
use crate::{flex, grid, table};
use makepad_web_css::{ComputedStyle, ContainerType, LengthOrAuto};

/// CSS Sizing 4 §2.1: `aspect-ratio` does not apply to internal table boxes.
pub(crate) fn ratio_applies(kind: &BoxKind) -> bool {
    !matches!(
        kind,
        BoxKind::TableCell { .. }
            | BoxKind::TableRow
            | BoxKind::TableRowGroup
            | BoxKind::TableColumn { .. }
            | BoxKind::TableColumnGroup { .. }
    )
}

/// Min-content and max-content widths of the content box, cached on the box.
pub(crate) fn intrinsic_content_widths(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    // Tables and cells can be query containers, but their intrinsic sizes
    // still depend on their contents (CSS Containment 2 §3.1).
    if b.style.box_style.is_size_container()
        && !matches!(b.kind, BoxKind::Replaced(_) | BoxKind::Table | BoxKind::TableCell { .. }) {
        return (0., 0.);
    }
    // The common case needs only the inline slot. Parameterized queries
    // must not read or overwrite that slot.
    if ctx.orthogonal_limit.is_some() || crate::table::inside_cell() || ctx.clamp.defer_balance || ctx.clamp.split_spaces {
        use crate::measure_cache::{intrinsic_cached, IntrinsicKind};
        return intrinsic_cached(ctx, b, IntrinsicKind::Plain, [None; 5], |ctx| content_widths(ctx, b));
    }
    let can_cache = crate::measure_cache::enabled() && crate::measure_cache::cacheable(b);
    if can_cache {
        if let Some(v) = b.intrinsic.get() {
            return v;
        }
    }
    let v = content_widths(ctx, b);
    if can_cache {
        b.intrinsic.set(Some(v));
    }
    v
}

fn content_widths(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    let custom = b.worklet.filter(|_| !b.style.inherited.writing_mode().is_vertical())
        .and_then(|_| crate::custom_layout::intrinsic(ctx, b, None));
    let v = custom.unwrap_or_else(|| match &b.kind {
        BoxKind::RubyColumn(_) => {
            let width = crate::ruby::column_width(ctx, b);
            (width, width)
        }
        BoxKind::Replaced(_) => {
            let s = replaced_used_size(ctx, b, None, None);
            (s.width, s.width)
        }
        BoxKind::Flex => flex::intrinsic_flex(ctx, b),
        BoxKind::Grid => grid::intrinsic_grid(ctx, b),
        BoxKind::Table if table::vertical::Flow::of(&b.style).vertical() => {
            // Its width is its block size: what laying it out gives.
            let w = table::vertical::content_width(ctx, b);
            (w, w)
        }
        BoxKind::Table => table::intrinsic_table(ctx, b, &table::Table::new(b)),
        BoxKind::Fieldset => crate::fieldset::intrinsic_fieldset(ctx, b),
        _ if crate::bfc_wm::handles(b) => crate::bfc_wm::intrinsic_widths(ctx, b, None),
        _ if crate::multicol::is_multicol(b) => crate::multicol::intrinsic_widths(ctx,b),
        _ if b.inline_content => crate::inline_segs::intrinsic_inline(ctx, b),
        _ => crate::sizing::intrinsic_block_children_widths(ctx, b),
    });
    let lo = v.0.max(0.0);
    (lo, v.1.max(lo))
}

/// What a box contributes to its container's intrinsic widths: its
/// min-content and max-content border-box widths plus its fixed margins.
/// Percentages count as `auto`.
pub(crate) fn outer_intrinsic_widths(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    let bs = &b.style.box_style;
    let mut e = box_edges(&b.style, 0.0);
    if collapsed_table(&b.style) && matches!(b.kind, BoxKind::Table) {
        let table = table::Table::new(b);
        e.border = table.flow.physical_edges(table.outer_border().unwrap_or_default());
        table::intrinsic_table(ctx, b, &table);
    }
    use makepad_web_css::PropId as P;
    if [P::Width, P::Height, P::MinWidth, P::MaxWidth].into_iter().any(|id| has_calc(bs, id)) {
        return crate::sizing::outer_intrinsic_widths_in(ctx, b, None, None, 0.0);
    }
    let pb = e.pb_width();
    let (lo, hi, min_w, max_w) = if matches!(b.kind, BoxKind::Replaced(_)) {
        let (mut lo, hi) = intrinsic_content_widths(ctx, b);
        let (min_w, max_w) = crate::sizing::replaced_min_max_w(bs, pb, hi);
        if bs.width.has_percent() || bs.limits.max_width.has_percent() {
            lo = 0.0;
        }
        (lo, hi, min_w, max_w)
    } else {
        let pb_h = e.pb_height();
        let (min_h, max_h) = min_max(&bs.limits.min_height, &bs.limits.max_height, None, pb_h, bs.limits.box_sizing);
        let own_h = content_size(&bs.height, None, pb_h, bs.limits.box_sizing).map(|h| clamp(h, min_h, max_h));
        let eff_ar = ratio_applies(&b.kind).then(|| bs.limits.aspect_ratio.effective(None)).flatten();
        let m_h = e.margin.horizontal();
        let (specified, min_w, max_w) = if let (Some(r), Some(h)) = (eff_ar, own_h) {
            let rw = ratio_w(h, r, pb, pb_h, ratio_box(bs));
            let mut intr = || (rw, rw);
            let mut val = |v: &LengthOrAuto| resolve_width_value(v, None, f32::INFINITY, pb, m_h, bs.limits.box_sizing, &mut intr);
            let w = val(&bs.width);
            let mn = val(&bs.limits.min_width).unwrap_or_else(|| if matches!(bs.limits.min_width, LengthOrAuto::FitContent(Some(_))) { rw } else { 0.0 });
            let mx = val(&bs.limits.max_width).unwrap_or_else(|| if matches!(bs.limits.max_width, LengthOrAuto::FitContent(Some(_))) { rw } else { f32::INFINITY });
            (w, mn, mx)
        } else {
            width_limits(ctx, b, None, f32::INFINITY, pb)
        };
        // A table is never narrower than its min-content, whatever `width` or `max-width` say.
        let min_w = if matches!(b.kind, BoxKind::Table) && (specified.is_some() || max_w.is_finite()) {
            min_w.max(intrinsic_content_widths(ctx, b).0)
        } else {
            min_w
        };
        let (lo, hi) = match (&bs.width, specified) {
            (LengthOrAuto::FitContent(None), _) | (_, None) => {
                if let (Some(r), Some(h)) = (eff_ar, own_h) {
                    let w = ratio_w(h, r, pb, pb_h, ratio_box(bs));
                    if bs.limits.min_width.is_auto() && !crate::sizing::axis_scrolls(bs.overflow_x) && bs.fx.container_type == ContainerType::Normal {
                        let min_c = intrinsic_with_own_h(ctx, b, h).0;
                        let eff = w.max(min_c.min(max_w));
                        (eff, eff)
                    } else {
                        (w, w)
                    }
                } else if let Some(h) = own_h {
                    intrinsic_with_own_h(ctx, b, h)
                } else {
                    intrinsic_content_widths(ctx, b)
                }
            }
            (_, Some(w)) => (w, w),
        };
        // CSS Sizing 3 §5.2.1 (CSSWG #10721): `min-width: fit-content` and
        // `max-width: fit-content` act as `min-content` for the min-content
        // contribution and `max-content` for the max-content contribution.
        let min_fit = matches!(bs.limits.min_width, LengthOrAuto::FitContent(None));
        let max_fit = matches!(bs.limits.max_width, LengthOrAuto::FitContent(None));
        let (min_lo, max_lo) = if min_fit || max_fit {
            let ic_min = if let (Some(r), Some(h)) = (eff_ar, own_h) {
                ratio_w(h, r, pb, pb_h, ratio_box(bs))
            } else if let Some(h) = own_h {
                intrinsic_with_own_h(ctx, b, h).0
            } else {
                intrinsic_content_widths(ctx, b).0
            };
            (if min_fit { ic_min } else { min_w }, if max_fit { ic_min } else { max_w })
        } else {
            (min_w, max_w)
        };
        let gutter = if specified.is_none() { b.gutters.edges(&b.style).horizontal() } else { 0. };
        let mut lo = clamp(lo + gutter, min_lo, max_lo);
        let mut hi = clamp(hi + gutter, min_w, max_w);
        if let (Some(r), None) = (eff_ar, own_h) {
            if !matches!(bs.width, LengthOrAuto::Length(_)) && (min_h > 0.0 || max_h.is_finite()) {
                let rbox = ratio_box(bs);
                let t_min = if min_h > 0.0 { ratio_w(min_h, r, pb, pb_h, rbox) } else { 0.0 };
                let t_max = if max_h.is_finite() { ratio_w(max_h, r, pb, pb_h, rbox) } else { f32::INFINITY };
                let cap_max = if matches!(bs.limits.max_width, LengthOrAuto::Length(_)) { max_w } else { f32::INFINITY };
                let eff_t_min = t_min.min(cap_max);
                lo = clamp(lo, eff_t_min, t_max).max(min_w);
                hi = clamp(hi, eff_t_min, t_max).max(min_w);
            }
        }
        return (lo + pb + e.margin.horizontal(), hi + pb + e.margin.horizontal());
    };
    let outer = pb + e.margin.horizontal();
    (clamp(lo, min_w, max_w) + outer, clamp(hi, min_w, max_w) + outer)
}

/// True when the box must be laid out again if its height changes after
/// layout: its children read that height.
pub(crate) fn height_sensitive(b: &BoxNode<'_>) -> bool {
    let reads_height = |s: &ComputedStyle| {
        let bs = &s.box_style;
        let relative = |v: &LengthOrAuto| v.has_percent() || matches!(v, LengthOrAuto::Stretch(_))
            || matches!(v, LengthOrAuto::FitContent(Some(p)) if p.has_percent());
        relative(&bs.height)
            || relative(&bs.limits.min_height)
            || relative(&bs.limits.max_height)
            || bs.pos.inset.top.has_percent()
            || bs.pos.inset.bottom.has_percent()
            || has_calculated_size(bs)
            || s.inherited.writing_mode().is_vertical()
    };
    let mut pending = Vec::new();
    let mut next = Some(b);
    while let Some(node) = next {
        if node.worklet.is_some() || node.style.box_style.line_clamp_auto()
            || matches!(node.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table)
        {
            return true;
        }
        for child in &node.children {
            if reads_height(&child.style) { return true; }
            if !child.style.box_style.height.is_auto() { continue; }
            // A normal-flow auto-height child gives its contents the same
            // indefinite height after a stretch. Anonymous blocks pass the
            // containing height through (see child_cb_h in prepare_box).
            if matches!(node.kind, BoxKind::Block)
                && (matches!(child.kind, BoxKind::Flex) || child.id.is_some() && matches!(child.kind, BoxKind::Block))
                && !child.is_out_of_flow() && !child.is_float() && !child.height_quirk
                && child.worklet.is_none() && !child.has_exclusions
                && !node.height_quirk && !node.has_exclusions && !b.style.box_style.is_scroll_container()
                && !node.style.inherited.writing_mode().is_vertical()
                && !crate::align_util::has_block_align_content(&node.style.box_style) && !crate::multicol::is_multicol(node)
            { continue; }
            pending.push(child);
        }
        for item in &node.inline {
            match item {
                InlineItem::Atomic(a) => {
                    if reads_height(&a.style) { return true; }
                    pending.push(a);
                }
                InlineItem::Open { style, .. } if reads_height(style) => return true,
                _ => {}
            }
        }
        next = pending.pop();
    }
    false
}

/// Gives auto margins the free space (CSS 2.1 §10.3.3). When none takes
/// it, or there is none, the box is overconstrained and `margin-right`
/// absorbs it; [`layout_block_children`] gives it to `margin-left` instead
/// when the containing block is `direction: rtl`.
pub(crate) fn center_with_auto_margins(e: &mut BoxEdges, cb_width: f32, border_box_width: f32) {
    let free = cb_width - border_box_width - e.margin.horizontal();
    if free > 0.0 && (e.auto[3] || e.auto[1]) {
        let share = if e.auto[3] && e.auto[1] { free / 2.0 } else { free };
        if e.auto[3] { e.margin.left = share }
        if e.auto[1] { e.margin.right = share }
    } else {
        e.margin.right = cb_width - border_box_width - e.margin.left;
    }
}


pub(crate) fn has_calculated_size(bs: &makepad_web_css::BoxStyle) -> bool {
    use makepad_web_css::PropId as P;
    bs.ext.as_deref().is_some_and(|ext| ext.extra_props.iter().any(|(id, value)|
        matches!(id, P::Width | P::MinWidth | P::MaxWidth | P::Height | P::MinHeight | P::MaxHeight)
            && value.starts_with("calc-size(")))
}

pub(crate) fn has_calc(bs: &makepad_web_css::BoxStyle, id: makepad_web_css::PropId) -> bool {
    bs.ext.as_deref().and_then(|e| e.extra(id)).is_some_and(|css| css.starts_with("calc-size("))
}

/// Resolve width calculations only after the opposite axis and available space are known.
pub(crate) fn calculated_widths(
    ctx: &mut Ctx, b: &BoxNode<'_>, c: &crate::bfc::Constraint, pb: f32, available: f32,
    own_h: Option<f32>, ratio: Option<f32>, definite: Option<f32>,
    (specified, min, max): (Option<f32>, f32, f32),
) -> (Option<f32>, f32, f32) {
    use makepad_web_css::PropId as P;
    use crate::sizing_l4::calc_with_intrinsics;
    let bs = &b.style.box_style;
    let cb = Some(c.cb_width);
    let intr = |ctx: &mut Ctx| match own_h {
        Some(h) => intrinsic_with_own_h(ctx, b, h),
        None => intrinsic_content_widths(ctx, b),
    };
    let mut width = specified;
    if has_calc(bs, P::Width) {
        width = definite.or_else(|| {
            let auto = specified.unwrap_or_else(|| match c.width {
                crate::bfc::WidthMode::Forced(w) if b.is_out_of_flow() => (w - pb).max(0.0),
                crate::bfc::WidthMode::FitContent => {
                    let (lo, hi) = intr(ctx);
                    hi.min(available.max(lo))
                }
                _ => available,
            });
            calc_with_intrinsics(bs, P::Width, cb, pb, available, auto, || intr(ctx))
        }).or(width);
    }
    let min = if has_calc(bs, P::MinWidth) {
        let auto = own_h.filter(|_| ratio.is_some() && !crate::sizing::axis_scrolls(bs.overflow_x)
            && bs.fx.container_type == ContainerType::Normal)
            .map_or(0.0, |h| intrinsic_with_own_h(ctx, b, h).0);
        calc_with_intrinsics(bs, P::MinWidth, cb, pb, available, auto, || intr(ctx)).unwrap_or(min)
    } else { min };
    let max = if has_calc(bs, P::MaxWidth) {
        calc_with_intrinsics(bs, P::MaxWidth, cb, pb, available, f32::INFINITY, || intr(ctx)).unwrap_or(max)
    } else { max };
    (width, min, max)
}

pub(crate) fn intrinsic_with_own_h(ctx: &mut Ctx, b: &BoxNode<'_>, own_h: f32) -> (f32, f32) {
    if crate::multicol::is_multicol(b) && !crate::bfc_wm::handles(b) { crate::multicol::intrinsic_widths(ctx, b) }
    else { intrinsic_content_widths_with_own_h(ctx, b, own_h) }
}

/// Resolve definite block sizes before child layout so percentages see the calculated height.
pub(crate) fn block_height_limits(
    b: &BoxNode<'_>, e: &BoxEdges, cb_h: Option<f32>, pb_h: f32,
    intrinsic_height: bool, table_cell: bool, calculated: bool, def_h: Option<f32>,
    sizes: (Option<f32>, f32, f32),
) -> (Option<f32>, f32, f32, Option<f32>) {
    use makepad_web_css::{CalcSizeBasis, PropId as P};
    if intrinsic_height { return (None, sizes.1, sizes.2, None) }
    let bs = &b.style.box_style;
    let metrics = crate::sizing_l4::block_margins(b, &e.margin);
    let is_calc = |id| calculated && has_calc(bs, id);
    let stretch_h = metrics.stretch(&LengthOrAuto::Stretch(None), cb_h, pb_h);
    let props = [
        if is_calc(P::Height) { &LengthOrAuto::Auto } else { &bs.height },
        if table_cell || is_calc(P::MinHeight) { &LengthOrAuto::Auto } else { &bs.limits.min_height },
        if table_cell || is_calc(P::MaxHeight) { &LengthOrAuto::Auto } else { &bs.limits.max_height },
    ];
    let (height, min, max) = crate::sizing_l4::stretch_axis(props, cb_h, metrics, pb_h, sizes);
    if !calculated { return (height, min, max, None) }
    let eval_stretch = |id| {
        if !has_calc(bs, id) { return None }
        crate::sizing_l4::eval_calc_size(bs, id, cb_h, pb_h,
            |basis| stretch_h.filter(|_| *basis == CalcSizeBasis::Stretch))
    };
    let height = if has_calc(bs, P::Height) { def_h.or_else(|| eval_stretch(P::Height)) } else { height };
    if table_cell { return (height, min, max, stretch_h) }
    (height, eval_stretch(P::MinHeight).unwrap_or(min), eval_stretch(P::MaxHeight).unwrap_or(max), stretch_h)
}

/// Finish content-dependent block calculations and constrain any preferred size resolved earlier.
pub(crate) fn resolve_block_calc(
    bs: &makepad_web_css::BoxStyle, cb_h: Option<f32>, pb_h: f32, stretch_h: Option<f32>,
    intr_h: f32, content_min_h: f32, ratio_height: Option<f32>, intrinsic_height: bool,
    table_cell: bool, forced_height: bool, definite_h: Option<f32>, min: f32, max: f32,
) -> (Option<f32>, f32, f32, Option<f32>) {
    use makepad_web_css::PropId as P;
    if intrinsic_height { return (definite_h, min, max, None) }
    let calc = |id, auto| crate::sizing_l4::calc_with_intrinsics(bs, id, cb_h, pb_h,
        stretch_h.unwrap_or(intr_h), auto, || (intr_h, intr_h));
    let max_calc = !table_cell && has_calc(bs, P::MaxHeight);
    let min_calc = !table_cell && has_calc(bs, P::MinHeight);
    let max = if max_calc { calc(P::MaxHeight, f32::INFINITY).unwrap_or(max) } else { max };
    let calc_min = if min_calc {
        let auto = if ratio_height.is_some() && !crate::sizing::axis_scrolls(bs.overflow_y)
            && bs.fx.container_type != ContainerType::Size { content_min_h.min(max) } else { 0.0 };
        calc(P::MinHeight, auto)
    } else { None };
    let min = calc_min.unwrap_or(min);
    let height = if !forced_height && (min_calc || max_calc) {
        definite_h.map(|v| clamp(v, min, max))
    } else { definite_h };
    let height = height.or_else(|| {
        if has_calc(bs, P::Height) { calc(P::Height, ratio_height.unwrap_or(intr_h)).map(|v| clamp(v, min, max)) }
        else { None }
    });
    (height, min, max, calc_min)
}
