#![forbid(unsafe_code)]
//! Contained dimensions and intrinsic contributions at a known cross size.

use super::{
    axis_scrolls, box_edges, clamp, content_size, effective_ratio, intrinsic_content_widths,
    intrinsic_flex_with_cb, intrinsic_flex_with_height, min_max, natural_ratio, natural_size,
    ratio_box, ratio_h, ratio_w, resolve_width_value, width_limits,
};
use crate::bfc::Ctx;
use crate::box_tree::{BoxKind, BoxNode, Replaced};
use crate::measure_cache::{intrinsic_cached, IntrinsicKind};
use makepad_web_css::{BoxStyle, ContainIntrinsicAxis, LengthOrAuto};

/// CSS Sizing 3 §5.1. A text control's explicit max-content size measures
/// its value and placeholder. Its automatic size still comes from the UA.
pub(super) fn text_control_max_content(
    ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced,
) -> [Option<f32>; 2] {
    use crate::box_tree::InlineItem;
    use makepad_web_types::FormControlKind;
    let Some(FormControlKind::TextInput { value, placeholder, password, .. }) = r.content.form()
        else { return [None; 2] };
    let bs = &b.style.box_style;
    let vertical = b.style.inherited.writing_mode().is_vertical();
    let (inline, block) = if vertical { (&bs.height, &bs.width) } else { (&bs.width, &bs.height) };
    let whitespace = b.style.inherited.white_space;
    let measure_inline = matches!(inline, LengthOrAuto::MaxContent)
        && crate::sizing_l4::contained_axis(bs, !vertical, true).is_none();
    // With soft wrapping disabled the line count is independent of the used
    // inline size. A wrapping control also needs its inner editing viewport.
    let measure_block = matches!(block, LengthOrAuto::MaxContent)
        && !whitespace.wraps() && crate::sizing_l4::contained_axis(bs, vertical, false).is_none();
    if !measure_inline && !measure_block { return [None; 2]; }
    let mask;
    let value = if *password {
        mask = "•".repeat(value.chars().count());
        mask.as_str()
    } else { value.as_str() };
    let mut width = 0.0f32;
    let mut lines = 1;
    for text in [value, placeholder.as_str()].into_iter().filter(|s| !s.is_empty()) {
        if measure_inline {
            let mut view = BoxNode::new(BoxKind::Block, b.style.clone(), None, b.order, false);
            view.inline_content = true;
            view.inline.push(InlineItem::Text { text, style: b.style.clone(), node: None, decoration: Default::default() });
            width = width.max(crate::inline_segs::intrinsic_inline(ctx, &view).1);
        }
        if measure_block && whitespace.preserves_newlines() { lines = lines.max(text.split('\n').count()); }
    }
    let inline = measure_inline.then_some(width);
    let block = measure_block.then(|| {
        let metrics = ctx.measurer.font_metrics(&b.style.inherited.font());
        lines as f32 * b.style.inherited.line_height_px(metrics.line_height)
    });
    if vertical { [block, inline] } else { [inline, block] }
}

/// Physical content sizes that stand in for contained content. The cascade
/// has already mapped logical overrides to the element's physical axes.
pub(crate) fn contained_size_with_ratio(
    b: &BoxNode<'_>,
    cb: [Option<f32>; 2],
    pb: [f32; 2],
    is_replaced: bool,
) -> [Option<f32>; 2] {
    let bs = &b.style.box_style;
    if b.id.is_none() || (bs.ext.is_none() && !bs.is_size_container())
        || !matches!(b.kind, BoxKind::Block | BoxKind::TableCaption | BoxKind::Fieldset | BoxKind::Flex
            | BoxKind::Grid | BoxKind::Replaced(_))
    {
        return [None; 2];
    }
    let vertical = b.style.inherited.writing_mode().is_vertical();
    let mut sizes = [
        crate::sizing_l4::contained_axis(bs, true, !vertical),
        crate::sizing_l4::contained_axis(bs, false, vertical),
    ];
    if matches!(b.kind, BoxKind::Grid) {
        for (size, by_tracks) in sizes.iter_mut().zip(contained_by_tracks(b)) {
            if by_tracks { *size = None; }
        }
    }
    // The columns of a size-contained multicol box are not its content: they keep their room.
    if sizes[0].is_some() && crate::multicol::is_multicol(b) && !b.style.inherited.writing_mode().is_vertical()
        && matches!(bs.contain_intrinsic(true), ContainIntrinsicAxis::None | ContainIntrinsicAxis::AutoNone)
    {
        sizes[0] = Some(crate::multicol::empty_width(b));
    }
    // A replaced box may have just one substitute natural dimension.
    // Transfer a preferred ratio from that dimension when the opposite
    // dimension is auto and has no explicit intrinsic override of its own.
    if is_replaced {
        if let Some(r) = bs.limits.aspect_ratio.effective(None) {
            let has_override = |width| matches!(bs.contain_intrinsic(width),
                ContainIntrinsicAxis::Length(_) | ContainIntrinsicAxis::AutoLength(_));
            match (has_override(true), has_override(false)) {
                (true, false) if content_size(&bs.height, cb[1], pb[1], bs.limits.box_sizing).is_none() => {
                    if let Some(w) = sizes[0] { sizes[1] = Some(ratio_h(w, r, pb[0], pb[1], ratio_box(bs))); }
                }
                (false, true) if content_size(&bs.width, cb[0], pb[0], bs.limits.box_sizing).is_none() => {
                    if let Some(h) = sizes[1] { sizes[0] = Some(ratio_w(h, r, pb[0], pb[1], ratio_box(bs))); }
                }
                _ => {}
            }
        }
    }
    sizes
}

/// The physical axes on which a size-contained horizontal grid is as large as its
/// tracks are with no items (CSS Contain 1 §3.1), having no `contain-intrinsic-size`.
pub(crate) fn contained_by_tracks(b: &BoxNode<'_>) -> [bool; 2] {
    let bs = &b.style.box_style;
    if b.id.is_none() || bs.ext.is_none() || !matches!(b.kind, BoxKind::Grid) || bs.skips_contents()
        || b.style.inherited.writing_mode().is_vertical()
    {
        return [false; 2];
    }
    [true, false].map(|width| crate::sizing_l4::contained_axis(bs, width, width).is_some()
        && matches!(bs.contain_intrinsic(width), ContainIntrinsicAxis::None | ContainIntrinsicAxis::AutoNone))
}

pub(crate) fn contained_width(b: &BoxNode<'_>) -> Option<f32> {
    contained_size_with_ratio(b, [None; 2], [0.0; 2], false)[0]
}

/// Intrinsic content widths of `b` when `b`'s own content box has a definite
/// height `own_h`, allowing descendants with percentage heights and aspect
/// ratios (or replaced elements) to transfer that height to the inline axis.
/// Cached per height on the box; replaced boxes and tables are cheap or cached already.
pub(crate) fn intrinsic_content_widths_with_own_h(ctx: &mut Ctx, b: &BoxNode<'_>, own_h: f32) -> (f32, f32) {
    if matches!(b.kind, BoxKind::Replaced(_) | BoxKind::Table) {
        return widths_with_own_h(ctx, b, own_h);
    }
    intrinsic_cached(ctx, b, IntrinsicKind::OwnH, [Some(own_h), None, None, None, None], |ctx| widths_with_own_h(ctx, b, own_h))
}

fn widths_with_own_h(ctx: &mut Ctx, b: &BoxNode<'_>, own_h: f32) -> (f32, f32) {
    let bs = &b.style.box_style;
    if let Some(w) = contained_width(b).filter(|_| !matches!(b.kind, BoxKind::Replaced(_))) {
        return (w, w);
    }
    if b.worklet.is_some() && !b.style.inherited.writing_mode().is_vertical() {
        if let Some(v) = crate::custom_layout::intrinsic(ctx, b, Some(own_h)) { return v; }
    }
    match &b.kind {
        BoxKind::Replaced(r) => {
            let e = box_edges(&b.style, 0.0);
            let natural = natural_size(ctx, b, r);
            let nr = natural_ratio(r, natural);
            if let Some(ratio) = effective_ratio(&bs.limits.aspect_ratio, nr) {
                let w = ratio_w(own_h, ratio, e.pb_width(), e.pb_height(), ratio_box(bs));
                (w, w)
            } else {
                intrinsic_content_widths(ctx, b)
            }
        }
        BoxKind::Flex if b.style.inherited.writing_mode().is_vertical() =>
            crate::writing_flex_pos::intrinsic_widths(ctx, b, Some(own_h)),
        BoxKind::Flex => intrinsic_flex_with_height(ctx, b, Some(own_h)),
        BoxKind::Grid => crate::grid::intrinsic_grid_with_cb(ctx, b, Some(own_h), None),
        BoxKind::Table => intrinsic_content_widths(ctx, b),
        BoxKind::Fieldset => crate::fieldset::intrinsic_fieldset_with_height(ctx, b, Some(own_h)),
        _ if crate::bfc_wm::handles(b) => crate::bfc_wm::intrinsic_widths(ctx, b, Some(own_h)),
        _ if b.inline_content => crate::inline_segs::intrinsic_inline_with_height(ctx, b, Some(own_h)),
        _ => {
            let mut widths = (0.0f32, 0.0f32);
            for child in b.children.iter().filter(|c| !c.is_out_of_flow()) {
                let (lo, hi) = outer_intrinsic_widths_with_height(ctx, child, Some(own_h), None);
                widths = (widths.0.max(lo), widths.1.max(hi));
            }
            widths
        }
    }
}

/// Min/max content widths of a replaced box when resolving intrinsic widths,
/// substituting its natural/transferred content width `intr_w` for intrinsic keywords.
pub(crate) fn replaced_min_max_w(bs: &BoxStyle, pb: f32, intr_w: f32) -> (f32, f32) {
    let (mut min_w, mut max_w) = min_max(&bs.limits.min_width, &bs.limits.max_width, None, pb, bs.limits.box_sizing);
    let is_intr = |v: &LengthOrAuto| {
        matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
    };
    if is_intr(&bs.limits.min_width) {
        min_w = intr_w;
    }
    if is_intr(&bs.limits.max_width) {
        max_w = intr_w;
    }
    (min_w, max_w)
}

/// Content-box contributions when a percentage inline size depends on
/// the container being measured. The minimum uses a zero percentage basis,
/// preserving an absolute term in calc(), while the maximum treats it as auto.
fn replaced_intrinsic_widths_percent(
    ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced, cb_height: Option<f32>, e: super::BoxEdges,
) -> (f32, f32) {
    let cb = [None, cb_height];
    let avail = if r.natural.is_some_and(|n| n.width.is_none() && n.height.is_none()) {
        [None; 2]
    } else {
        cb
    };
    let used = super::replaced_size_with_edges(ctx, b, r, cb, avail, e, [None; 2], false).width;
    let pb = e.pb_width();
    let min = cyclic_min_width(b, pb, used);
    (min, used)
}

fn cyclic_min_width(b: &BoxNode<'_>, pb: f32, width: f32) -> f32 {
    // Only the inline-axis contribution is compressible (CSS Sizing 3 §5.2.2).
    if b.style.inherited.writing_mode().is_vertical() { return width; }
    let bs = &b.style.box_style;
    cyclic_min_size(&bs.width, &bs.limits.max_width, bs.limits.box_sizing, pb, width)
}

/// Cyclic percentage inline sizes of replaced elements resolve against zero
/// for their minimum contribution, preserving any fixed term in a calculation.
pub(crate) fn cyclic_min_size(
    preferred: &LengthOrAuto, maximum: &LengthOrAuto, sizing: makepad_web_css::BoxSizing, pb: f32, intrinsic: f32,
) -> f32 {
    let zero = |prop| content_size(prop, Some(0.0), pb, sizing).unwrap_or(0.0);
    let min = if preferred.has_percent() { zero(preferred) } else { intrinsic };
    if maximum.has_percent() { min.min(zero(maximum)) } else { min }
}

/// Outer intrinsic widths of `b` given its containing block's definite height
/// `cb_h` and/or an externally forced content height `forced_own_h` (e.g. from
/// flex cross-axis stretching).
pub(crate) fn outer_intrinsic_widths_with_height(
    ctx: &mut Ctx,
    b: &BoxNode<'_>,
    cb_h: Option<f32>,
    forced_own_h: Option<f32>,
) -> (f32, f32) {
    outer_intrinsic_widths_in(ctx, b, cb_h, forced_own_h, 0.0)
}

/// For an orthogonal container the basis of percentage edges can be definite
/// even while measuring its content-dependent physical width. Cached per arguments
/// on the box, except the plain query and replaced boxes, which are cheap.
pub(crate) fn outer_intrinsic_widths_in(
    ctx: &mut Ctx, b: &BoxNode<'_>, cb_h: Option<f32>, forced_own_h: Option<f32>, inline_basis: f32,
) -> (f32, f32) {
    if matches!(b.kind, BoxKind::Replaced(_)) || (!calc_size(&b.style.box_style)
        && inline_basis == 0.0 && cb_h.is_none() && forced_own_h.is_none()) {
        return outer_widths_in(ctx, b, cb_h, forced_own_h, inline_basis);
    }
    intrinsic_cached(ctx, b, IntrinsicKind::OuterIn, [cb_h, forced_own_h, Some(inline_basis), None, None],
        |ctx| outer_widths_in(ctx, b, cb_h, forced_own_h, inline_basis))
}

fn calc_size(bs: &BoxStyle) -> bool {
    use makepad_web_css::PropId as P;
    [P::Width, P::Height, P::MinWidth, P::MaxWidth].into_iter().any(|id|
        bs.ext.as_deref().and_then(|e| e.extra(id)).is_some_and(|css| css.starts_with("calc-size(")))
}

fn outer_widths_in(
    ctx: &mut Ctx, b: &BoxNode<'_>, cb_h: Option<f32>, forced_own_h: Option<f32>, inline_basis: f32,
) -> (f32, f32) {
    use makepad_web_css::PropId as P;
    let bs = &b.style.box_style;
    if calc_size(bs) {
        let edges = box_edges(&b.style, inline_basis);
        let pb = edges.pb_width();
        let margins = edges.margin.horizontal();
        let pb_axes = [pb, edges.pb_height()];
        let natural = match &b.kind {
            BoxKind::Replaced(r) => natural_ratio(r, natural_size(ctx, b, r)),
            _ => None,
        };
        let ratio = effective_ratio(&bs.limits.aspect_ratio, natural);
        let calculated = crate::sizing_l4::definite_calc_sizes(bs, [None, cb_h], pb_axes, [None, forced_own_h], ratio);
        let own_h = forced_own_h.or(calculated[1]).or_else(|| content_size(&bs.height, cb_h, pb_axes[1], bs.limits.box_sizing));
        let widths = match &b.kind {
            BoxKind::Replaced(r) => replaced_intrinsic_widths_percent(ctx, b, r, cb_h, edges),
            _ => match own_h {
                Some(h) => intrinsic_content_widths_with_own_h(ctx, b, h),
                None => intrinsic_content_widths(ctx, b),
            },
        };
        let contribution = |auto: f32| {
            let value = |id, prop: &LengthOrAuto, fallback| {
                crate::sizing_l4::calc_with_intrinsics(bs, id, None, pb, auto, fallback, || widths)
                    .or_else(|| resolve_width_value(prop, None, auto, pb, margins, bs.limits.box_sizing, &mut || widths))
                    .unwrap_or(fallback)
            };
            let transferred = ratio.zip(own_h).map(|(r, h)| ratio_w(h, r, pb, pb_axes[1], ratio_box(bs)));
            let automatic_min = if transferred.is_some() && !axis_scrolls(bs.overflow_x) { widths.0 } else { 0.0 };
            let min = crate::sizing_l4::calc_size_with_ratio(bs, P::MinWidth, None, pb_axes, own_h, ratio,
                |keyword| match keyword { makepad_web_css::CalcSizeBasis::Auto => Some(automatic_min), _ => None })
                .unwrap_or_else(|| value(P::MinWidth, &bs.limits.min_width, 0.0));
            let preferred = calculated[0].unwrap_or_else(|| value(P::Width, &bs.width, transferred.unwrap_or(auto)));
            clamp(preferred, min,
                value(P::MaxWidth, &bs.limits.max_width, f32::INFINITY)) + pb + margins
        };
        return (contribution(widths.0), contribution(widths.1));
    }
    if inline_basis == 0.0 && cb_h.is_none() && forced_own_h.is_none() && !matches!(b.kind, BoxKind::Replaced(_)) {
        return crate::bfc::outer_intrinsic_widths(ctx, b);
    }
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, inline_basis);
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let (lo, hi, min_w, max_w) = if let BoxKind::Replaced(r) = &b.kind {
        let (lo, w) = if let Some(h) = forced_own_h {
            let natural = natural_size(ctx, b, r);
            let nr = natural_ratio(r, natural);
            let w = if let Some(spec_w) = content_size(&bs.width, None, pb_w, bs.limits.box_sizing) {
                spec_w
            } else if let Some(ratio) = effective_ratio(&bs.limits.aspect_ratio, nr) {
                ratio_w(h, ratio, pb_w, pb_h, ratio_box(bs))
            } else {
                super::replaced_size_with_edges(ctx, b, r, [None, cb_h], [None; 2], e, [None; 2], false).width
            };
            (cyclic_min_width(b, pb_w, w), w)
        } else {
            replaced_intrinsic_widths_percent(ctx, b, r, cb_h, e)
        };
        let (min_w, max_w) = replaced_min_max_w(bs, pb_w, w);
        let min_w = if matches!(bs.limits.min_width, LengthOrAuto::MinContent) && super::compressible_control(r) {
            lo
        } else { min_w };
        (lo, w, min_w, max_w)
    } else {
        let (min_h, max_h) = min_max(&bs.limits.min_height, &bs.limits.max_height, cb_h, pb_h, bs.limits.box_sizing);
        let own_h = forced_own_h.or_else(|| {
            content_size(&bs.height, cb_h, pb_h, bs.limits.box_sizing).map(|h| clamp(h, min_h, max_h))
        });
        let pass_h = own_h.or_else(|| {
            (b.id.is_none() && bs.height.is_auto() && matches!(b.kind, BoxKind::Block))
                .then_some(cb_h)
                .flatten()
        });
        let eff_ar = crate::bfc::ratio_applies(&b.kind).then(|| bs.limits.aspect_ratio.effective(None)).flatten();
        let m_h = e.margin.horizontal();
        let (specified, min_w, max_w) = if let (Some(r), Some(h)) = (eff_ar, own_h) {
            let rw = ratio_w(h, r, pb_w, pb_h, ratio_box(bs));
            let mut intr = || (rw, rw);
            let mut val = |v: &LengthOrAuto| resolve_width_value(v, None, f32::INFINITY, pb_w, m_h, bs.limits.box_sizing, &mut intr);
            let w = val(&bs.width);
            let mn = val(&bs.limits.min_width).unwrap_or_else(|| if matches!(bs.limits.min_width, LengthOrAuto::FitContent(Some(_))) { rw } else { 0.0 });
            let mx = val(&bs.limits.max_width).unwrap_or_else(|| if matches!(bs.limits.max_width, LengthOrAuto::FitContent(Some(_))) { rw } else { f32::INFINITY });
            (w, mn, mx)
        } else if let Some(h) = pass_h {
            let mut intr = || intrinsic_content_widths_with_own_h(ctx, b, h);
            let mut val = |v: &LengthOrAuto| resolve_width_value(v, None, f32::INFINITY, pb_w, m_h, bs.limits.box_sizing, &mut intr);
            let w = val(&bs.width);
            let min_val = val(&bs.limits.min_width);
            let max_val = val(&bs.limits.max_width);
            let mn = min_val.unwrap_or_else(|| if matches!(bs.limits.min_width, LengthOrAuto::FitContent(Some(_))) { intr().0 } else { 0.0 });
            let mx = max_val.unwrap_or_else(|| if matches!(bs.limits.max_width, LengthOrAuto::FitContent(Some(_))) { intr().1 } else { f32::INFINITY });
            (w, mn, mx)
        } else {
            width_limits(ctx, b, None, f32::INFINITY, pb_w)
        };
        let (lo, hi) = match (&bs.width, specified) {
            (LengthOrAuto::FitContent(None), _) | (_, None) => {
                if let (Some(r), Some(h)) = (eff_ar, own_h) {
                    let w = ratio_w(h, r, pb_w, pb_h, ratio_box(bs));
                    if bs.limits.min_width.is_auto() && !axis_scrolls(bs.overflow_x) && bs.fx.container_type == makepad_web_css::ContainerType::Normal {
                        let min_c = intrinsic_content_widths_with_own_h(ctx, b, h).0;
                        let eff = w.max(min_c.min(max_w));
                        (eff, eff)
                    } else {
                        (w, w)
                    }
                } else if let Some(h) = pass_h {
                    intrinsic_content_widths_with_own_h(ctx, b, h)
                } else if matches!(b.kind, BoxKind::Grid) {
                    crate::grid::intrinsic_grid_with_cb(ctx, b, None, cb_h)
                } else if matches!(b.kind, BoxKind::Flex) {
                    intrinsic_cached(ctx, b, IntrinsicKind::FlexCb, [None, cb_h, None, None, None],
                        |ctx| intrinsic_flex_with_cb(ctx, b, None, cb_h))
                } else {
                    intrinsic_content_widths(ctx, b)
                }
            }
            (_, Some(w)) => (w, w),
        };
        let min_fit = matches!(bs.limits.min_width, LengthOrAuto::FitContent(None));
        let max_fit = matches!(bs.limits.max_width, LengthOrAuto::FitContent(None));
        let (min_lo, max_lo) = if min_fit || max_fit {
            let ic_min = if let (Some(r), Some(h)) = (eff_ar, own_h) {
                ratio_w(h, r, pb_w, pb_h, ratio_box(bs))
            } else if let Some(h) = pass_h {
                intrinsic_content_widths_with_own_h(ctx, b, h).0
            } else {
                intrinsic_content_widths(ctx, b).0
            };
            (if min_fit { ic_min } else { min_w }, if max_fit { ic_min } else { max_w })
        } else {
            (min_w, max_w)
        };
        let gutter = if specified.is_none() { b.gutters.edges(&b.style).horizontal() } else { 0. };
        let (mut lo, mut hi) = (clamp(lo + gutter, min_lo, max_lo), clamp(hi + gutter, min_w, max_w));
        if let (Some(r), None) = (eff_ar, own_h) {
            if !matches!(bs.width, LengthOrAuto::Length(_)) && (min_h > 0.0 || max_h.is_finite()) {
                let rbox = ratio_box(bs);
                let t_min = if min_h > 0.0 { ratio_w(min_h, r, pb_w, pb_h, rbox) } else { 0.0 };
                let t_max = if max_h.is_finite() { ratio_w(max_h, r, pb_w, pb_h, rbox) } else { f32::INFINITY };
                let cap_max = if matches!(bs.limits.max_width, LengthOrAuto::Length(_)) { max_w } else { f32::INFINITY };
                let eff_t_min = t_min.min(cap_max);
                lo = clamp(lo, eff_t_min, t_max).max(min_w);
                hi = clamp(hi, eff_t_min, t_max).max(min_w);
            }
        }
        return (lo + pb_w + e.margin.horizontal(), hi + pb_w + e.margin.horizontal());
    };
    let outer = pb_w + e.margin.horizontal();
    (clamp(lo, min_w, max_w) + outer, clamp(hi, min_w, max_w) + outer)
}

/// Content-box main size of a replaced flex item ignoring its main-axis size
/// and min/max properties (Flexbox §9.2.3.E and §4.5 content size suggestion).
pub(crate) fn replaced_flex_main(
    ctx: &mut Ctx,
    child: &BoxNode<'_>,
    r: &Replaced,
    main_x: bool,
    pb_main: f32,
    pb_cross: f32,
    m_cross: f32,
    cross_base: Option<f32>,
    definite_cross: Option<f32>,
    inline_space: f32,
) -> f32 {
    let cs = &child.style.box_style;
    let natural = natural_size(ctx, child, r);
    let nr = natural_ratio(r, natural);
    let ratio = crate::sizing::effective_ratio(&cs.limits.aspect_ratio, nr);
    let (min_c_prop, max_c_prop) = if main_x { (&cs.limits.min_height, &cs.limits.max_height) } else { (&cs.limits.min_width, &cs.limits.max_width) };
    let (min_c, max_c) = crate::sizing_l4::stretch_min_max(min_c_prop, max_c_prop, cross_base, m_cross, pb_cross, cs.limits.box_sizing);
    let rbox = crate::sizing::ratio_box(cs);
    let transfer = |c: f32, rat: f32| {
        if main_x {
            ratio_w(c, rat, pb_main, pb_cross, rbox)
        } else {
            ratio_h(c, rat, pb_cross, pb_main, rbox)
        }
    };
    if let (Some(c), Some(rat)) = (definite_cross, ratio) {
        return transfer(clamp(c, min_c, max_c), rat);
    }
    // CSS Sizing 3 §5.1: with only a ratio to go by, the inline size is the
    // stretch-fit size, held within the cross limits carried through the ratio.
    if let (Some(rat), true) = (ratio, natural.is_ratio_only()) {
        if main_x && !child.style.inherited.writing_mode().is_vertical() {
            let space = (inline_space - pb_main).max(0.0);
            return clamp(space, transfer(min_c, rat), if max_c.is_finite() { transfer(max_c, rat) } else { f32::INFINITY });
        }
    }
    let nat_main = if main_x { natural.width } else { natural.height };
    let nat_cross = if main_x { natural.height } else { natural.width };
    if let Some(rat) = ratio {
        let clamped_c = clamp(nat_cross, min_c, max_c);
        if clamped_c != nat_cross {
            return transfer(clamped_c, rat);
        }
    }
    nat_main
}

/// Resolve both physical dimensions before the shared replaced-box layout
/// constructs a fragment with edges relative to the containing inline size.
pub(crate) fn replaced_flex_constraint(
    ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced, c: crate::bfc::Constraint, e: super::BoxEdges,
    cb_inline: f32,
) -> crate::bfc::Constraint {
    let cb = [Some(c.cb_width), c.cb_height];
    let pb = [e.pb_width(), e.pb_height()];
    let forced_w = match c.width { crate::bfc::WidthMode::Forced(w) => Some(w), _ => None };
    let forced = [forced_w.map(|w| (w - pb[0]).max(0.0)), c.forced_height.map(|h| (h - pb[1]).max(0.0))];
    let size = super::replaced_size_with_edges(ctx, b, r, cb, cb, e, forced, true);
    let width = size.width + pb[0];
    let height = size.height + pb[1];
    crate::bfc::Constraint { cb_width: cb_inline, width: crate::bfc::WidthMode::Forced(width), forced_height: Some(height), ..c }
}
