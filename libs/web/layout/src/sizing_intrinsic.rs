//! Contained dimensions and intrinsic contributions at a known cross size.

use super::{
    axis_scrolls, box_edges, clamp, content_size, effective_ratio, intrinsic_content_widths,
    intrinsic_flex_with_cb, intrinsic_flex_with_height, min_max, natural_ratio, natural_size,
    ratio_box, ratio_h, ratio_w, replaced_used_size, resolve_width_value, width_limits,
};
use crate::bfc::Ctx;
use crate::box_tree::{BoxKind, BoxNode, Replaced};
use makepad_web_css::{BoxStyle, ContainIntrinsicAxis, LengthOrAuto};

/// Physical content sizes that stand in for contained content. The cascade
/// has already mapped logical overrides to the element's physical axes.
pub(crate) fn contained_size_with_ratio(
    b: &BoxNode<'_>,
    cb: [Option<f32>; 2],
    pb: [f32; 2],
    is_replaced: bool,
) -> [Option<f32>; 2] {
    let bs = &b.style.box_style;
    if b.id.is_none() || (bs.ext.is_none() && !bs.is_query_container())
        || !matches!(b.kind, BoxKind::Block | BoxKind::Fieldset | BoxKind::Flex | BoxKind::Grid | BoxKind::Replaced(_))
    {
        return [None; 2];
    }
    let vertical = b.style.inherited.writing_mode().is_vertical();
    // A skipped auto override is supplied by the rendering lifecycle. When
    // the style helper defers it, leave the existing measurement in charge.
    let mut sizes = [
        bs.contained_intrinsic_size(true, !vertical),
        bs.contained_intrinsic_size(false, vertical),
    ];
    // A replaced box may have just one substitute natural dimension.
    // Transfer a preferred ratio from that dimension when the opposite
    // dimension is auto and has no explicit intrinsic override of its own.
    if is_replaced {
        if let Some(r) = bs.aspect_ratio.effective(None) {
            let has_override = |width| matches!(bs.contain_intrinsic(width),
                ContainIntrinsicAxis::Length(_) | ContainIntrinsicAxis::AutoLength(_));
            match (has_override(true), has_override(false)) {
                (true, false) if content_size(&bs.height, cb[1], pb[1], bs.box_sizing).is_none() => {
                    if let Some(w) = sizes[0] { sizes[1] = Some(ratio_h(w, r, pb[0], pb[1], ratio_box(bs))); }
                }
                (false, true) if content_size(&bs.width, cb[0], pb[0], bs.box_sizing).is_none() => {
                    if let Some(h) = sizes[1] { sizes[0] = Some(ratio_w(h, r, pb[0], pb[1], ratio_box(bs))); }
                }
                _ => {}
            }
        }
    }
    sizes
}

pub(crate) fn contained_width(b: &BoxNode<'_>) -> Option<f32> {
    contained_size_with_ratio(b, [None; 2], [0.0; 2], false)[0]
}

/// Intrinsic content widths of `b` when `b`'s own content box has a definite
/// height `own_h`, allowing descendants with percentage heights and aspect
/// ratios (or replaced elements) to transfer that height to the inline axis.
pub(crate) fn intrinsic_content_widths_with_own_h(ctx: &mut Ctx, b: &BoxNode<'_>, own_h: f32) -> (f32, f32) {
    let bs = &b.style.box_style;
    if let Some(w) = contained_width(b).filter(|_| !matches!(b.kind, BoxKind::Replaced(_))) {
        return (w, w);
    }
    match &b.kind {
        BoxKind::Replaced(r) => {
            let e = box_edges(&b.style, 0.0);
            let natural = natural_size(ctx, b, r);
            let nr = natural_ratio(r, natural);
            if let Some(ratio) = effective_ratio(&bs.aspect_ratio, nr) {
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
    let (mut min_w, mut max_w) = min_max(&bs.min_width, &bs.max_width, None, pb, bs.box_sizing);
    let is_intr = |v: &LengthOrAuto| {
        matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
    };
    if is_intr(&bs.min_width) {
        min_w = intr_w;
    }
    if is_intr(&bs.max_width) {
        max_w = intr_w;
    }
    (min_w, max_w)
}

/// Content-box contributions when a percentage inline size depends on
/// the container being measured. The minimum uses a zero percentage basis,
/// preserving an absolute term in calc(), while the maximum treats it as auto.
pub(crate) fn replaced_intrinsic_widths_percent(
    ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced, cb_height: Option<f32>,
) -> (f32, f32) {
    let used = super::replaced_used_size_in(ctx, b, r, None, cb_height).width;
    let pb = box_edges(&b.style, 0.0).pb_width();
    let min = cyclic_min_width(b, pb, used);
    (min, used)
}

fn cyclic_min_width(b: &BoxNode<'_>, pb: f32, width: f32) -> f32 {
    // Only the inline-axis contribution is compressible (CSS Sizing 3 §5.2.2).
    if b.style.inherited.writing_mode().is_vertical() { return width; }
    let bs = &b.style.box_style;
    let zero = |prop| content_size(prop, Some(0.0), pb, bs.box_sizing).unwrap_or(0.0);
    let mut min = width;
    if bs.width.has_percent() { min = zero(&bs.width); }
    if bs.max_width.has_percent() { min = min.min(zero(&bs.max_width)); }
    min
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
    if cb_h.is_none() && forced_own_h.is_none() && !matches!(b.kind, BoxKind::Replaced(_)) {
        return crate::bfc::outer_intrinsic_widths(ctx, b);
    }
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, 0.0);
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let (lo, hi, min_w, max_w) = if let BoxKind::Replaced(r) = &b.kind {
        let (lo, w) = if let Some(h) = forced_own_h {
            let natural = natural_size(ctx, b, r);
            let nr = natural_ratio(r, natural);
            let w = if let Some(spec_w) = content_size(&bs.width, None, pb_w, bs.box_sizing) {
                spec_w
            } else if let Some(ratio) = effective_ratio(&bs.aspect_ratio, nr) {
                ratio_w(h, ratio, pb_w, pb_h, ratio_box(bs))
            } else {
                replaced_used_size(ctx, b, None, cb_h).width
            };
            (cyclic_min_width(b, pb_w, w), w)
        } else {
            replaced_intrinsic_widths_percent(ctx, b, r, cb_h)
        };
        let (min_w, max_w) = replaced_min_max_w(bs, pb_w, w);
        (lo, w, min_w, max_w)
    } else {
        let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, cb_h, pb_h, bs.box_sizing);
        let own_h = forced_own_h.or_else(|| {
            content_size(&bs.height, cb_h, pb_h, bs.box_sizing).map(|h| clamp(h, min_h, max_h))
        });
        let pass_h = own_h.or_else(|| {
            (b.id.is_none() && bs.height.is_auto() && matches!(b.kind, BoxKind::Block))
                .then_some(cb_h)
                .flatten()
        });
        let eff_ar = crate::bfc::ratio_applies(&b.kind).then(|| bs.aspect_ratio.effective(None)).flatten();
        let m_h = e.margin.horizontal();
        let (specified, min_w, max_w) = if let (Some(r), Some(h)) = (eff_ar, own_h) {
            let rw = ratio_w(h, r, pb_w, pb_h, ratio_box(bs));
            let mut intr = || (rw, rw);
            let mut val = |v: &LengthOrAuto| resolve_width_value(v, None, f32::INFINITY, pb_w, m_h, bs.box_sizing, &mut intr);
            let w = val(&bs.width);
            let mn = val(&bs.min_width).unwrap_or_else(|| if matches!(bs.min_width, LengthOrAuto::FitContent(Some(_))) { rw } else { 0.0 });
            let mx = val(&bs.max_width).unwrap_or_else(|| if matches!(bs.max_width, LengthOrAuto::FitContent(Some(_))) { rw } else { f32::INFINITY });
            (w, mn, mx)
        } else if let Some(h) = pass_h {
            let mut intr = || intrinsic_content_widths_with_own_h(ctx, b, h);
            let mut val = |v: &LengthOrAuto| resolve_width_value(v, None, f32::INFINITY, pb_w, m_h, bs.box_sizing, &mut intr);
            let w = val(&bs.width);
            let min_val = val(&bs.min_width);
            let max_val = val(&bs.max_width);
            let mn = min_val.unwrap_or_else(|| if matches!(bs.min_width, LengthOrAuto::FitContent(Some(_))) { intr().0 } else { 0.0 });
            let mx = max_val.unwrap_or_else(|| if matches!(bs.max_width, LengthOrAuto::FitContent(Some(_))) { intr().1 } else { f32::INFINITY });
            (w, mn, mx)
        } else {
            width_limits(ctx, b, None, f32::INFINITY, pb_w)
        };
        let (lo, hi) = match (&bs.width, specified) {
            (LengthOrAuto::FitContent(None), _) | (_, None) => {
                if let (Some(r), Some(h)) = (eff_ar, own_h) {
                    let w = ratio_w(h, r, pb_w, pb_h, ratio_box(bs));
                    if bs.min_width.is_auto() && !axis_scrolls(bs.overflow_x) && bs.container_type == makepad_web_css::ContainerType::Normal {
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
                    intrinsic_flex_with_cb(ctx, b, None, cb_h)
                } else {
                    intrinsic_content_widths(ctx, b)
                }
            }
            (_, Some(w)) => (w, w),
        };
        let min_fit = matches!(bs.min_width, LengthOrAuto::FitContent(None));
        let max_fit = matches!(bs.max_width, LengthOrAuto::FitContent(None));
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
        let (mut lo, mut hi) = (clamp(lo, min_lo, max_lo), clamp(hi, min_w, max_w));
        if let (Some(r), None) = (eff_ar, own_h) {
            if !matches!(bs.width, LengthOrAuto::Length(_)) && (min_h > 0.0 || max_h.is_finite()) {
                let rbox = ratio_box(bs);
                let t_min = if min_h > 0.0 { ratio_w(min_h, r, pb_w, pb_h, rbox) } else { 0.0 };
                let t_max = if max_h.is_finite() { ratio_w(max_h, r, pb_w, pb_h, rbox) } else { f32::INFINITY };
                let cap_max = if matches!(bs.max_width, LengthOrAuto::Length(_)) { max_w } else { f32::INFINITY };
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
