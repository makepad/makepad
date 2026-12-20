#![forbid(unsafe_code)]
//! Aspect-ratio transfer and intrinsic flex-container sizes.

use super::*;
use crate::bfc::WidthMode;
use makepad_web_css::{AlignItems, FlexWrap};

/// The content height `aspect-ratio` (w / h) gives a content width; the
/// ratio sizes the border box under `box-sizing: border-box`.
pub(crate) fn ratio_h(w: f32, r: f32, pb_w: f32, pb_h: f32, sizing: BoxSizing) -> f32 {
    match sizing {
        BoxSizing::ContentBox => w / r,
        BoxSizing::BorderBox => ((w + pb_w) / r - pb_h).max(0.0),
    }
}

/// The content width `aspect-ratio` gives a content height.
pub(crate) fn ratio_w(h: f32, r: f32, pb_w: f32, pb_h: f32, sizing: BoxSizing) -> f32 {
    match sizing {
        BoxSizing::ContentBox => h * r,
        BoxSizing::BorderBox => ((h + pb_h) * r - pb_w).max(0.0),
    }
}

/// CSS 2.1 §10.4: an `auto`-sized replaced box with a ratio meets its
/// min/max constraints with that ratio kept where the table allows.
pub(crate) fn constrain_with_ratio(w: f32, h: f32, min_w: f32, max_w: f32, min_h: f32, max_h: f32) -> (f32, f32) {
    let (max_w, max_h) = (max_w.max(min_w), max_h.max(min_h));
    if w <= 0.0 || h <= 0.0 {
        return (clamp(w, min_w, max_w), clamp(h, min_h, max_h));
    }
    match (w > max_w, w < min_w, h > max_h, h < min_h) {
        (true, _, true, _) if max_w / w <= max_h / h => (max_w, (max_w * h / w).max(min_h)),
        (true, _, true, _) => ((max_h * w / h).max(min_w), max_h),
        (_, true, _, true) if min_w / w <= min_h / h => ((min_h * w / h).min(max_w), min_h),
        (_, true, _, true) => (min_w, (min_w * h / w).min(max_h)),
        (_, true, true, _) => (min_w, max_h),
        (true, _, _, true) => (max_w, min_h),
        (true, ..) => (max_w, (max_w * h / w).max(min_h)),
        (_, true, ..) => (min_w, (min_w * h / w).min(max_h)),
        (_, _, true, _) => ((max_h * w / h).max(min_w), max_h),
        (_, _, _, true) => ((min_h * w / h).min(max_w), min_h),
        _ => (w, h),
    }
}

/// Min-content and max-content widths of a flex container's content box (Flexbox §9.9.1).
pub(crate) fn intrinsic_flex(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, 0.0);
    let pb_h = e.pb_height();
    let (min_h, max_h) = min_max(&bs.limits.min_height, &bs.limits.max_height, None, pb_h, bs.limits.box_sizing);
    let own_h = content_size(&bs.height, None, pb_h, bs.limits.box_sizing).map(|h| clamp(h, min_h, max_h));
    intrinsic_flex_with_height(ctx, b, own_h)
}

pub(crate) fn intrinsic_flex_with_height(ctx: &mut Ctx, b: &BoxNode<'_>, own_h: Option<f32>) -> (f32, f32) {
    intrinsic_flex_with_cb(ctx, b, own_h, None)
}

pub(crate) fn intrinsic_flex_with_cb(
    ctx: &mut Ctx,
    b: &BoxNode<'_>,
    own_h: Option<f32>,
    cb_h: Option<f32>,
) -> (f32, f32) {
    let bs = &b.style.box_style;
    let row = bs.flex_direction.is_row();
    let wrap = bs.flex_wrap != FlexWrap::NoWrap;
    let col_gap = bs.limits.column_gap.resolve(0.0).max(0.0);
    let row_gap = bs.limits.row_gap.resolve(own_h.unwrap_or(0.0)).max(0.0);
    let mut children: Vec<&BoxNode<'_>> = b
        .children
        .iter()
        .filter(|c| !c.is_out_of_flow() && c.style.inherited.visibility != makepad_web_css::Visibility::Collapse)
        .collect();
    if children.is_empty() {
        return (0.0, 0.0);
    }
    children.sort_by_key(|c| c.style.box_style.pos.order);

    let balanced = crate::flex::balance::balanced_lines(bs);
    if !row && wrap {
        let e = box_edges(&b.style, 0.0);
        let (_, max_h) = min_max(&bs.limits.min_height, &bs.limits.max_height, cb_h, e.pb_height(), bs.limits.box_sizing);
        if let Some(limit) = own_h.or(Some(max_h).filter(|v| v.is_finite())).or(balanced.filter(|n| *n > 1).map(|_| f32::INFINITY)) {
            let (mut min_single, mut max_total) = (0.0f32, 0.0f32);
            let (mut col_min, mut col_max) = (0.0f32, 0.0f32);
            let (mut f_above, mut f_below, mut has_first) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
            let (mut l_above, mut l_below, mut has_last) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
            let (mut used, mut in_col, mut cols) = (0.0f32, 0usize, 0usize);
            let col_cross = |cm: f32, fa: f32, fb: f32, hf: bool, la: f32, lb: f32, hl: bool| {
                let mut v = cm;
                if hf { v = v.max(fa + fb); }
                if hl { v = v.max(la + lb); }
                v
            };
            let mut measure = children.iter().map(|child| {
                let cs = &child.style.box_style;
                let ce = box_edges(&child.style, 0.0);
                let (pb_w, pb_h) = (ce.pb_width(), ce.pb_height());
                let (lo, hi) = outer_intrinsic_widths_with_height(ctx, child, own_h, None);
                let basis = if cs.limits.flex_basis.is_auto() { &cs.height } else { &cs.limits.flex_basis };
                let (min_ch, max_ch) = min_max(&cs.limits.min_height, &cs.limits.max_height, own_h, pb_h, cs.limits.box_sizing);
                let h = content_size(basis, own_h, pb_h, cs.limits.box_sizing).unwrap_or_else(|| {
                    let hi_border = (hi - ce.margin.horizontal()).max(0.0);
                    let hi_content = (hi_border - pb_w).max(0.0);
                    if let Some(r) = cs.limits.aspect_ratio.effective(None).filter(|_| !matches!(child.kind, BoxKind::Replaced(_))) {
                        ratio_h(hi_content, r, pb_w, pb_h, cs.limits.box_sizing)
                    } else {
                        (crate::flex::measure_height(ctx, child, WidthMode::Forced(hi_border), hi_border, own_h, false) - pb_h).max(0.0)
                    }
                });
                let outer_h = clamp(h, min_ch, max_ch) + pb_h + ce.margin.vertical();
                (lo, hi, outer_h, ce)
            });
            let mut measured = Vec::new();
            let breaks = balanced.map(|n| {
                measured.extend(measure.by_ref());
                let heights: Vec<_> = measured.iter().map(|item| item.2).collect();
                crate::flex::balance::collect_balanced_lines(&heights, limit, row_gap, n)
            });
            for (i, ((lo, hi, outer_h, ce), child)) in measured.into_iter().chain(measure).zip(&children).enumerate() {
                let cs = &child.style.box_style;
                let gap = if in_col > 0 { row_gap } else { 0.0 };
                if in_col > 0 && breaks.as_ref().map_or(used + gap + outer_h > limit + EPS, |lines| i == lines[cols].end) {
                    min_single = min_single.max(col_min);
                    max_total += col_cross(col_max, f_above, f_below, has_first, l_above, l_below, has_last);
                    cols += 1;
                    (col_min, col_max, used, in_col) = (lo, hi, outer_h, 1);
                    (f_above, f_below, has_first) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
                    (l_above, l_below, has_last) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
                } else {
                    col_min = col_min.max(lo);
                    col_max = col_max.max(hi);
                    used += gap + outer_h;
                    in_col += 1;
                }
                if !ce.auto[3] && !ce.auto[1] {
                    match crate::align_util::resolve_align_self(cs, bs).kw {
                        crate::align_util::SelfKw::FirstBaseline => {
                            f_above = f_above.max(ce.margin.left);
                            f_below = f_below.max(hi - ce.margin.left);
                            has_first = true;
                        }
                        crate::align_util::SelfKw::LastBaseline => {
                            l_below = l_below.max(ce.margin.right);
                            l_above = l_above.max(hi - ce.margin.right);
                            has_last = true;
                        }
                        _ => {}
                    }
                }
            }
            if in_col > 0 {
                min_single = min_single.max(col_min);
                max_total += col_cross(col_max, f_above, f_below, has_first, l_above, l_below, has_last);
                cols += 1;
            }
            let gaps = col_gap * cols.saturating_sub(1) as f32;
            return (min_single, max_total + gaps);
        }
    }

    if !row {
        let (mut min, mut max) = (0.0f32, 0.0f32);
        let (mut f_above, mut f_below, mut has_first) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
        let (mut l_above, mut l_below, mut has_last) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
        for child in &children {
            let cs = &child.style.box_style;
            let ce = box_edges(&child.style, 0.0);
            let (lo, hi) = outer_intrinsic_widths_with_height(ctx, child, own_h, None);
            min = min.max(lo);
            max = max.max(hi);
            if !ce.auto[3] && !ce.auto[1] {
                match crate::align_util::resolve_align_self(cs, bs).kw {
                    crate::align_util::SelfKw::FirstBaseline => {
                        f_above = f_above.max(ce.margin.left);
                        f_below = f_below.max(hi - ce.margin.left);
                        has_first = true;
                    }
                    crate::align_util::SelfKw::LastBaseline => {
                        l_below = l_below.max(ce.margin.right);
                        l_above = l_above.max(hi - ce.margin.right);
                        has_last = true;
                    }
                    _ => {}
                }
            }
        }
        if has_first { max = max.max(f_above + f_below); }
        if has_last { max = max.max(l_above + l_below); }
        return (min, max);
    }

    // Row flex container (Flexbox 1 §9.9.1): (lo, hi, raw_fb, min_outer, max_outer, grow, shrink)
    let gaps = col_gap * children.len().saturating_sub(1) as f32;
    let mut row_items: Vec<(f32, f32, f32, f32, f32, f32, f32)> = Vec::with_capacity(children.len());
    for child in &children {
        let cs = &child.style.box_style;
        let ce = box_edges(&child.style, 0.0);
        let pb_w = ce.pb_width();
        let outer = pb_w + ce.margin.horizontal();
        let fixed_stretch = crate::sizing_l4::stretch_size(&cs.height, own_h, ce.margin.vertical(), ce.pb_height());
        let forced_h = fixed_stretch.or_else(|| own_h.filter(|_| {
            let align = cs.align_self.resolve(bs.align_items);
            !wrap
                && matches!(align, AlignItems::Normal | AlignItems::Stretch)
                && cs.height.is_auto()
                && !ce.auto[0]
                && !ce.auto[2]
        }).map(|h| {
            let (lo_h, hi_h) = min_max(&cs.limits.min_height, &cs.limits.max_height, own_h, ce.pb_height(), cs.limits.box_sizing);
            clamp((h - ce.margin.vertical() - ce.pb_height()).max(0.0), lo_h, hi_h)
        }));
        let (outer_lo, outer_hi) = outer_intrinsic_widths_with_height(ctx, child, own_h, forced_h);
        let (mut min_w, max_w) = min_max(&cs.limits.min_width, &cs.limits.max_width, None, pb_w, cs.limits.box_sizing);
        let main_value = |v| crate::sizing_l4::stretch_size(v, None, ce.margin.horizontal(), pb_w)
            .or_else(|| content_size(v, None, pb_w, cs.limits.box_sizing));
        let spec_w = main_value(&cs.width);
        let spec_basis = if matches!(cs.limits.flex_basis, LengthOrAuto::Auto) {
            spec_w
        } else {
            // A zero-percent basis contributes zero on the row's inline
            // axis. It will still be resolved against the used row width.
            match cs.limits.flex_basis {
                LengthOrAuto::Length(LengthPercentage::Percent(0.0)) if cs.limits.flex_grow == 0.0 => Some(0.0),
                _ => main_value(&cs.limits.flex_basis),
            }
        };
        let (cl, ch) = if !matches!(child.kind, BoxKind::Replaced(_)) {
            if let Some(h) = forced_h {
                intrinsic_content_widths_with_own_h(ctx, child, h)
            } else {
                contained_width(child).map_or_else(|| intrinsic_content_widths(ctx, child), |w| (w, w))
            }
        } else {
            ((outer_lo - outer).max(0.0), (outer_hi - outer).max(0.0))
        };
        let main_scrolls = matches!(
            cs.overflow_x,
            makepad_web_css::Overflow::Hidden | makepad_web_css::Overflow::Scroll | makepad_web_css::Overflow::Auto
        );
        if matches!(cs.limits.min_width, LengthOrAuto::Auto) && !main_scrolls {
            let auto_min = cl.min(spec_w.unwrap_or(f32::INFINITY)).min(max_w);
            min_w = min_w.max(auto_min);
        }
        let (mut lo, mut hi) = if !cs.limits.flex_basis.is_auto() && !matches!(child.kind, BoxKind::Replaced(_)) {
            let sw = spec_w.unwrap_or(0.0);
            (clamp(cl.max(sw), min_w, max_w) + outer, clamp(ch.max(sw), min_w, max_w) + outer)
        } else {
            (outer_lo.max(min_w + outer), outer_hi.max(min_w + outer))
        };
        let min_o = min_w + outer;
        let max_o = if max_w.is_finite() { max_w + outer } else { f32::INFINITY };
        if let Some(basis) = spec_basis {
            let clamped_fb = clamp(basis, min_w, max_w) + outer;
            if cs.limits.flex_grow == 0.0 {
                lo = lo.min(clamped_fb);
                hi = hi.min(clamped_fb);
            }
            if cs.limits.flex_shrink == 0.0 {
                lo = lo.max(clamped_fb);
                hi = hi.max(clamped_fb);
            }
            hi = hi.max(lo);
            let raw_fb = if cs.limits.flex_grow > 0.0 { basis + outer } else { clamped_fb };
            row_items.push((lo, hi, raw_fb, min_o, max_o, cs.limits.flex_grow, cs.limits.flex_shrink));
        } else {
            row_items.push((lo, hi, hi, min_o, max_o, cs.limits.flex_grow, cs.limits.flex_shrink));
        }
    }

    if wrap {
        let min = row_items.iter().map(|it| it.0).fold(0.0f32, f32::max);
        let max = if let Some(count) = balanced.filter(|n| *n > 1) {
            let widths: Vec<_> = row_items.iter().map(|it| it.1).collect();
            crate::flex::balance::collect_balanced_lines(&widths, f32::INFINITY, col_gap, count)
                .into_iter().map(|range| {
                    let gap = col_gap * range.len().saturating_sub(1) as f32;
                    widths[range].iter().sum::<f32>() + gap
                }).fold(0.0, f32::max)
        } else { row_items.iter().map(|it| it.1).sum::<f32>() + gaps };
        return (min, max.max(min));
    }

    let solve = |use_max: bool| -> f32 {
        let sum_grow: f32 = row_items.iter().map(|it| it.5).sum();
        let mut max_frac = 0.0f32;
        for &(lo, hi, fb, _, _, grow, _) in &row_items {
            let contrib = if use_max { hi } else { lo };
            let diff = contrib - fb;
            if diff > 0.0 && grow > 0.0 {
                let f = if grow < 1.0 { diff * grow } else { diff / grow };
                max_frac = max_frac.max(f);
            }
        }
        if max_frac > 0.0 {
            let scale = if sum_grow < 1.0 && sum_grow > 0.0 { 1.0 / sum_grow } else { 1.0 };
            let mut sum = gaps;
            for &(_, _, fb, min_o, max_o, grow, _) in &row_items {
                let sz = if grow > 0.0 {
                    clamp(fb + max_frac * grow * scale, min_o, max_o)
                } else {
                    clamp(fb, min_o, max_o)
                };
                sum += sz;
            }
            sum
        } else {
            row_items.iter().map(|&(lo, hi, _, _, _, _, _)| if use_max { hi } else { lo }).sum::<f32>() + gaps
        }
    };
    let min = solve(false);
    let max = solve(true).max(min);
    (min, max)
}
