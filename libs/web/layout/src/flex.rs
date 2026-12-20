#![forbid(unsafe_code)]
//! Flexbox layout (CSS Flexible Box Layout section 9): ordering, flex base
//! sizes, line collection, resolving flexible lengths, cross sizing and
//! alignment on both axes.

#[path = "flex_balance.rs"]
pub(crate) mod balance;

#[path = "flex_item.rs"]
mod flex_item;
pub(crate) use flex_item::measure_height;
use flex_item::make_item;

use crate::align_util::{
    flex_abspos_cross, flex_abspos_main, flex_align_content_dist, flex_item_cross_offset,
    flex_justify_dist, FlexDist, SelfKw,
};
use crate::bfc::{box_edges, clamp, content_size, height_sensitive, min_max, Constraint, Ctx, Inner, WidthMode, EPS};
use crate::box_tree::{BoxKind, BoxNode};
use crate::flex_align::{distribute_flex, item_baseline, measure_line_cross, resolve_flexible, FlexItem as Item};
use crate::paintable::{AbsPending, StaticAlign};
use crate::writing_flex_pos::{item_cross_baseline, layout_item, FlexAxes};
use makepad_web_css::{AlignContent, FlexWrap, Visibility};
use makepad_web_types::{Point, Rect};

/// The physical content-box space of a flex container (Flexbox §9.2, §9.8). The used
/// width places the items; a percentage resolves only against a size that is definite
/// on its own physical axis. A content-derived automatic block size is not, even
/// though layout has a number for it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FlexSpace {
    pub used_width: f32,
    pub percent_width: Option<f32>,
    pub percent_height: Option<f32>,
    /// The content-box minimum and maximum widths the used width was clamped to.
    pub width_limits: (f32, f32),
}

impl FlexSpace {
    /// The percentage bases on the main and cross axes.
    pub(crate) fn percent_bases(self, main_x: bool) -> (Option<f32>, Option<f32>) {
        if main_x { (self.percent_width, self.percent_height) } else { (self.percent_height, self.percent_width) }
    }
}

/// Lays out the items of a flex container in `space`. `min_h` and `max_h` bound the
/// content height when it is not definite. With `measure_only` the caller reads only
/// the content height: the lines are sized but the items are not stretched or placed
/// (a column's items are not laid out at all), and no children or baselines come back.
pub(crate) fn layout_flex<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    space: FlexSpace,
    min_h: f32,
    max_h: f32,
    measure_only: bool,
) -> Inner<'a> {
    let (content_w, definite_h) = (space.used_width, space.percent_height);
    let bs = &b.style.box_style;
    let axes = FlexAxes::new(&b.style);
    let main_x = axes.main_x;
    let cb_inline = if axes.ws.inline_is_y() { definite_h.unwrap_or(0.0) } else { content_w };
    let wrap = bs.flex_wrap != FlexWrap::NoWrap;
    // The used width is the main size of a row on x even when it gives no percentage basis.
    let (main_basis, cross_basis) = if main_x { (Some(content_w), definite_h) } else { (definite_h, Some(content_w)) };
    let (main_gap, cross_gap) = if bs.flex_direction.is_row() {
        (&bs.limits.column_gap, &bs.limits.row_gap)
    } else {
        (&bs.limits.row_gap, &bs.limits.column_gap)
    };
    // Box Alignment 3 §8.3: a cyclic percentage gap resolves against zero.
    let (main_percent, cross_percent) = space.percent_bases(main_x);
    let main_gap = main_gap.resolve(main_percent.unwrap_or(0.0)).max(0.0);
    let cross_gap = cross_gap.resolve(cross_percent.unwrap_or(0.0)).max(0.0);

    let mut inner = Inner::empty();
    inner.collapse_through = false;
    let direct = b.children.iter().all(|child| !child.is_out_of_flow() && child.style.box_style.pos.order == 0);
    let mut order = Vec::new();
    if !direct {
        for child in &b.children {
            if child.is_out_of_flow() {
                inner.abs.push(AbsPending::new(child, Point::ZERO));
            } else {
                order.push(child);
            }
        }
        order.sort_by_key(|c| c.style.box_style.pos.order);
    }
    let balanced = balance::balanced_lines(bs);
    let min_lines = balanced.unwrap_or(1);
    let lines_for_measure = min_lines.min(b.children.len() - inner.abs.len());
    let measure_cross = cross_basis.filter(|_| lines_for_measure > 1).map(|size|
        ((size - cross_gap * (lines_for_measure - 1) as f32) / lines_for_measure as f32).max(0.0));
    let item = |child| make_item(ctx, child, axes, bs, space, wrap, measure_cross);
    let mut items: Vec<Item<'a>> = if direct { b.children.iter().map(item).collect() }
        else { order.into_iter().map(item).collect() };

    // Collect the items into lines; a column wraps at its definite height
    // or else at a finite `max-height`.
    let main_definite = main_basis;
    let wrap_limit = main_definite.or(Some(max_h).filter(|v| v.is_finite()));
    // CSS Flexbox 1 §4.4: if any item has `visibility: collapse`, first determine
    // lines and each line's cross-size strut (after align-content: stretch),
    // then replace collapsed items with 0-main-size struts carrying their initial
    // line cross size and re-run line wrapping & flexing so struts can migrate.
    let has_collapsed = items.iter().any(|it| it.b.style.inherited.visibility == Visibility::Collapse);
    let collect_lines = |items: &[Item<'a>]| -> Vec<(usize, usize)> {
        if balanced.is_some() && (wrap_limit.is_some() || min_lines > 1) {
            let mut active = Vec::new();
            let mut widths = Vec::new();
            for (i, item) in items.iter().enumerate() {
                if item.collapsed_strut.is_none() {
                    active.push(i);
                    widths.push(item.outer_main(item.hypothetical()));
                }
            }
            if !active.is_empty() {
                active[0] = 0;
                active.push(items.len());
                return balance::collect_balanced_lines(&widths, wrap_limit.unwrap_or(f32::INFINITY), main_gap, min_lines)
                    .into_iter().map(|line| (active[line.start], active[line.end])).collect();
            }
        }
        let mut out = Vec::new();
        if !items.is_empty() {
            match wrap_limit {
                Some(limit) if wrap => {
                    let (mut start, mut used, mut active_in_line) = (0, 0.0, 0usize);
                    for (i, it) in items.iter().enumerate() {
                        if it.collapsed_strut.is_some() {
                            continue;
                        }
                        let w = it.outer_main(it.hypothetical());
                        let gap = if active_in_line > 0 { main_gap } else { 0.0 };
                        if active_in_line > 0 && used + gap + w > limit + EPS {
                            out.push((start, i));
                            (start, used, active_in_line) = (i, w, 1);
                        } else {
                            used += gap + w;
                            active_in_line += 1;
                        }
                    }
                    out.push((start, items.len()));
                }
                _ => out.push((0, items.len())),
            }
        }
        out
    };
    let natural_main = |items: &[Item<'a>], lines: &[(usize, usize)]| -> f32 {
        lines
            .iter()
            .map(|&(s, e)| {
                let active = items[s..e].iter().filter(|it| it.collapsed_strut.is_none()).count();
                items[s..e].iter().map(|it| it.outer_main(it.hypothetical())).sum::<f32>()
                    + main_gap * active.saturating_sub(1) as f32
            })
            .fold(0.0, f32::max)
    };
    let compute_main_size = |items: &[Item<'a>], lines: &[(usize, usize)]| -> f32 {
        match main_definite {
            Some(v) => v,
            None => clamp(natural_main(items, lines), min_h, max_h),
        }
    };
    // A row of a vertical box flexes on x. When its width came from its contents, the
    // items flex against their hypothetical sizes and gaps within the physical width
    // limits (Flexbox §9.2 step 3, §9.3); placement still spans the used width.
    let flex_main_size = |items: &[Item<'a>], lines: &[(usize, usize)], main_size: f32| -> f32 {
        if main_x && space.percent_width.is_none() {
            clamp(natural_main(items, lines), space.width_limits.0, space.width_limits.1)
        } else {
            main_size
        }
    };
    // Collect lines with the available main size first. A content-dependent
    // height can only be resolved once the hypothetical lines have been sized.
    let used_main_size = |basis: f32| {
        if main_definite.is_some() { return basis; }
        crate::sizing_l4::calc_flex_height(b, basis)
            .map_or(basis, |h| clamp(h, min_h, max_h))
    };
    let cross_definite = cross_basis;
    let single_definite = if wrap { None } else { cross_definite };
    let stretched_cross = |it: &Item, line_cross: f32| {
        let cs = &it.b.style.box_style;
        let (pref, min, max) = if main_x { (&cs.height, &cs.limits.min_height, &cs.limits.max_height) }
            else { (&cs.width, &cs.limits.min_width, &cs.limits.max_width) };
        let cb = space.percent_bases(main_x).1;
        let (lo, hi) = min_max(min, max, cb, it.pb_cross, cs.limits.box_sizing);
        let target = |v| crate::sizing_l4::stretch_size(v, Some(line_cross), it.m_cross, it.pb_cross);
        let preferred = if it.stretches { None } else {
            content_size(pref, cb, it.pb_cross, cs.limits.box_sizing).or_else(||
                it.frag.as_ref().map(|f| (if main_x { f.size.height } else { f.size.width }) - it.pb_cross))
        };
        let value = target(pref).or(preferred).unwrap_or(line_cross - it.m_cross - it.pb_cross);
        clamp(value, target(min).unwrap_or(lo), target(max).unwrap_or(hi)).max(0.0) + it.pb_cross
    };
    let uses_line_cross = |it: &Item| {
        let cs = &it.b.style.box_style;
        let props = if main_x { [&cs.height, &cs.limits.min_height, &cs.limits.max_height] }
            else { [&cs.width, &cs.limits.min_width, &cs.limits.max_width] };
        (wrap || cross_definite.is_none()) && props.iter().any(|v| matches!(v, makepad_web_css::LengthOrAuto::Stretch(_)))
    };
    // On the physical height axis, an inline size is definite in either the
    // container's or the item's writing mode. A minimum block size alone
    // does not establish a percentage basis for descendants of an auto-basis item.
    let layout_at_target_height = |it: &Item| main_definite.is_some() || it.definite_basis
        || axes.ws.inline_is_y() || it.b.style.inherited.writing_mode().is_vertical()
        // A grid distributes extra space to its tracks during final layout.
        || (matches!(it.b.kind, BoxKind::Grid) && it.target > it.hypothetical() + EPS);
    // Flexbox §9.8: a post-flex main size on x is definite when the container's is, or when
    // the item's flex basis is; a stretched cross size is definite once its line is sized.
    let post_flex_x = |it: &Item| space.percent_width.is_some() || it.definite_basis;
    // With `measure_only` the items' fragments feed only the line cross sizes.
    let lay_items = |ctx: &mut Ctx, items: &mut [Item<'a>], measure_only: bool| {
        for it in items.iter_mut() {
            if it.collapsed_strut.is_some() {
                it.frag = None;
                continue;
            }
            if main_x {
                let known = single_definite.filter(|_| it.stretches);
                let c = Constraint {
                    cb_width: content_w,
                    cb_height: definite_h,
                    width: WidthMode::Forced(it.target + it.pb_main),
                    forced_height: it.cross_stretch.or_else(|| known.map(|cross| stretched_cross(it, cross))),
                    independent: true,
                };
                // A stretched flex or grid with an indefinite height must
                // lay out again at the line height, even when it fits exactly.
                // Measure it here. A ratio or containment can make the first
                // height definite, in which case we need a real fragment now.
                let probe = !measure_only && it.stretches && c.forced_height.is_none()
                    && matches!(it.b.kind, BoxKind::Flex | BoxKind::Grid)
                    && it.vertical.is_none() && it.b.worklet.is_none()
                    && crate::measure_cache::enabled() && crate::measure_cache::cacheable(it.b);
                let mut f = layout_item(ctx, it, c, cb_inline, false, post_flex_x(it), measure_only || probe);
                if probe && f.definite_height {
                    f = layout_item(ctx, it, c, cb_inline, false, post_flex_x(it), false);
                }
                it.frag = Some(f);
            } else {
                let item_definite = layout_at_target_height(it);
                let c = Constraint {
                    cb_width: content_w,
                    cb_height: main_definite,
                    width: it.width_mode,
                    forced_height: item_definite.then_some(it.target + it.pb_main),
                    independent: true,
                };
                let intrinsic = !item_definite && !it.b.style.box_style.limits.flex_basis.is_auto();
                let mut f = layout_item(ctx, it, c, cb_inline, intrinsic, true, measure_only);
                if !item_definite {
                    f.size.height = it.target + it.pb_main;
                }
                it.frag = Some(f);
            }
        }
    };
    if has_collapsed {
        let init_lines = collect_lines(&items);
        let init_main = used_main_size(compute_main_size(&items, &init_lines));
        let init_flex = flex_main_size(&items, &init_lines, init_main);
        for &(s, e) in &init_lines {
            resolve_flexible(&mut items[s..e], init_flex, main_gap);
        }
        lay_items(ctx, &mut items, false);
        let mut init_cross: Vec<f32> = init_lines
            .iter()
            .map(|&(s, e)| measure_line_cross(&items[s..e], axes).cross)
            .collect();
        if !wrap && !init_cross.is_empty() {
            init_cross[0] = match cross_definite {
                Some(v) => v,
                None => clamp(init_cross[0], min_h, max_h),
            };
        } else if wrap && bs.align_content == AlignContent::Stretch && !init_cross.is_empty() {
            let total = init_cross.iter().sum::<f32>() + cross_gap * init_cross.len().saturating_sub(1) as f32;
            let cs = cross_definite.unwrap_or_else(|| clamp(total, min_h, max_h));
            let free = cs - total;
            if free > 0.0 {
                let add = free / init_cross.len() as f32;
                for c in &mut init_cross {
                    *c += add;
                }
            }
        }
        for (&(s, e), &lc) in init_lines.iter().zip(&init_cross) {
            for it in &mut items[s..e] {
                if it.b.style.inherited.visibility == Visibility::Collapse {
                    it.collapsed_strut = Some(lc);
                    it.frag = None;
                }
            }
        }
        if inner.abs.is_empty() && items.iter().all(|it| it.collapsed_strut.is_some()) {
            let max_strut = items.iter().filter_map(|it| it.collapsed_strut).fold(0.0f32, f32::max);
            let cross_size = cross_definite.unwrap_or_else(|| clamp(max_strut, min_h, max_h));
            inner.height = if main_x { cross_size } else { main_definite.unwrap_or_else(|| clamp(0.0, min_h, max_h)) };
            return inner;
        }
    }
    let single = [(0, items.len())];
    let wrapped;
    let lines = if !wrap && balanced.is_none() {
        &single[..usize::from(!items.is_empty())]
    } else {
        wrapped = collect_lines(&items);
        wrapped.as_slice()
    };
    let main_basis_size = compute_main_size(&items, lines);
    let main_size = used_main_size(main_basis_size);
    let flex_size = flex_main_size(&items, lines, main_size);
    for &(s, e) in lines {
        resolve_flexible(&mut items[s..e], flex_size, main_gap);
    }
    let natural_main_extent = lines
        .iter()
        .map(|&(s, e)| {
            let active = items[s..e].iter().filter(|it| it.collapsed_strut.is_none()).count();
            items[s..e].iter().map(|it| it.outer_main(it.target)).sum::<f32>()
                + main_gap * active.saturating_sub(1) as f32
        })
        .fold(0.0, f32::max);
    // Collapsed items size their struts from a first layout of every item.
    let measure_only = measure_only && !has_collapsed;
    if measure_only && !main_x {
        inner.height = main_basis_size;
        inner.content_min_height = natural_main_extent;
        return inner;
    }
    lay_items(ctx, &mut items, measure_only);

    // The cross size of each line, plus first/last baseline metrics per line.
    let mut one;
    let mut many;
    let metrics = if let &[(s, e)] = lines {
        one = measure_line_cross(&items[s..e], axes);
        std::slice::from_mut(&mut one)
    } else {
        many = lines.iter().map(|&(s, e)| measure_line_cross(&items[s..e], axes)).collect::<Vec<_>>();
        many.as_mut_slice()
    };
    let natural_cross_total = metrics.iter().map(|m| m.cross).sum::<f32>() + cross_gap * lines.len().saturating_sub(1) as f32;
    if !wrap && !lines.is_empty() {
        metrics[0].cross = match cross_definite {
            Some(v) => v,
            None => clamp(metrics[0].cross, min_h, max_h),
        };
    }
    let cross_total = metrics.iter().map(|m| m.cross).sum::<f32>() + cross_gap * lines.len().saturating_sub(1) as f32;
    let cross_size = match cross_definite {
        Some(v) => v,
        None => clamp(cross_total, min_h, max_h),
    };
    if measure_only {
        inner.height = cross_size;
        inner.content_min_height = natural_cross_total;
        return inner;
    }

    let rev = axes.reverse;
    let wrap_rev = axes.wrap_reverse;
    let main_flip = axes.main_flip();
    let cross_flip = axes.cross_flip();

    // align-content: place the lines on the cross axis.
    {
        let free = cross_size - cross_total;
        let ac = if wrap {
            flex_align_content_dist(bs, wrap_rev)
        } else {
            FlexDist {
                start: true, end: false, center: false, between: false, around: false,
                stretch: false, safe: false, safe_start_at_end: wrap_rev,
            }
        };
        if ac.stretch && free > 0.0 && !lines.is_empty() {
            let add = free / lines.len() as f32;
            for m in metrics.iter_mut() { m.cross += add; }
        }
        let (first, between) = distribute_flex(if ac.stretch { free.min(0.0) } else { free }, lines.len(), ac);
        let mut y = first as f64;
        for (li, m) in metrics.iter_mut().enumerate() {
            m.pos = if ac.between && free > 0.0 && lines.len() > 1 && li + 1 == lines.len() {
                cross_size - m.cross
            } else {
                y as f32
            };
            y += m.cross as f64 + cross_gap as f64 + between as f64;
        }
    }

    let mut rules = crate::gap_rules::Bands::flex(&b.style, main_size, cross_size, metrics.iter().map(|m| m.pos..m.pos + m.cross));
    let jc_dist = flex_justify_dist(bs, axes);
    for (li, &(s, e)) in lines.iter().enumerate() {
        // Stretch the items that did not know their cross size yet.
        if main_x {
            for it in items[s..e].iter_mut() {
                if !it.stretches && !uses_line_cross(it) {
                    continue;
                }
                let want = stretched_cross(it, metrics[li].cross);
                let Some(f) = &mut it.frag else {
                    continue;
                };
                let size_diff = (want - f.size.height).abs() > EPS;
                // Stretch to the item's own auto size does not impose a new
                // fixed block constraint on the author's layout callback.
                if !size_diff && (f.definite_height || it.b.worklet.is_some()) {
                    continue;
                }
                if height_sensitive(it.b) {
                    let c = Constraint {
                        cb_width: content_w,
                        cb_height: definite_h,
                        width: WidthMode::Forced(it.target + it.pb_main),
                        forced_height: Some(want),
                        independent: true,
                    };
                    it.frag = Some(layout_item(ctx, it, c, cb_inline, false, post_flex_x(it), false));
                } else if size_diff {
                    f.size.height = want;
                    f.definite_height = true;
                    if it.b.style.box_style.is_scroll_container() {
                        f.first_baseline = f.first_baseline.map(|v| v.clamp(0.0, want));
                        f.last_baseline = f.last_baseline.map(|v| v.clamp(0.0, want));
                    }
                }
            }
        } else if wrap {
            for it in items[s..e].iter_mut() {
                if it.collapsed_strut.is_some() {
                    continue;
                }
                if !it.stretches && !uses_line_cross(it) {
                    // CSSWG #11784: in a multi-line column container, shrink-to-fit items
                    // re-fit into the final flex line cross size while keeping main size.
                    if it.b.style.box_style.width.is_auto() && metrics[li].cross > content_w + EPS {
                        let c = Constraint {
                            cb_width: metrics[li].cross,
                            cb_height: main_definite,
                            width: WidthMode::FitContent,
                            forced_height: Some(it.target + it.pb_main),
                            independent: true,
                        };
                        it.frag = Some(layout_item(ctx, it, c, cb_inline, false, true, false));
                    }
                    continue;
                }
                let want = stretched_cross(it, metrics[li].cross);
                if it.frag.as_ref().is_some_and(|f| (want - f.size.width).abs() > EPS) {
                    let item_definite = layout_at_target_height(it);
                    let c = Constraint {
                        cb_width: content_w,
                        cb_height: main_definite,
                        width: WidthMode::Forced(want),
                        forced_height: item_definite.then_some(it.target + it.pb_main),
                        independent: true,
                    };
                    let intrinsic = !item_definite && !it.b.style.box_style.limits.flex_basis.is_auto();
                    let mut f = layout_item(ctx, it, c, cb_inline, intrinsic, true, false);
                    if !item_definite {
                        f.size.height = it.target + it.pb_main;
                    }
                    it.frag = Some(f);
                }
            }
        }

        // Main axis: auto margins take the free space, else justify-content.
        let line = &mut items[s..e];
        let count = line.iter().filter(|it| it.collapsed_strut.is_none()).count();
        let used: f32 =
            line.iter().map(|it| it.outer_main(it.target)).sum::<f32>() + main_gap * count.saturating_sub(1) as f32;
        let free = main_size - used;
        let autos = line.iter().filter(|it| it.collapsed_strut.is_none()).map(|it| it.auto_margins(main_x)).filter(|a| a[0]).count()
            + line.iter().filter(|it| it.collapsed_strut.is_none()).map(|it| it.auto_margins(main_x)).filter(|a| a[1]).count();
        let per_auto = if autos > 0 && free > 0.0 { free as f64 / autos as f64 } else { 0.0 };
        let (first, between) = if autos > 0 { (0.0, 0.0) } else { distribute_flex(free, count, jc_dist) };
        let between_f64 = if autos == 0 && jc_dist.between && free > 0.0 && count > 1 {
            free as f64 / (count - 1) as f64
        } else {
            between as f64
        };
        let last_active = line.iter().rposition(|it| it.collapsed_strut.is_none());
        let mut pen = first as f64;
        for (idx, it) in line.iter_mut().enumerate() {
            if it.collapsed_strut.is_some() {
                continue;
            }
            // Positions are mirrored at the end, so a flipped axis swaps
            // each item's start and end margins here.
            let mut auto = it.auto_margins(main_x);
            let (mut m_start, mut m_end) =
                if main_x { (it.e.margin.left, it.e.margin.right) } else { (it.e.margin.top, it.e.margin.bottom) };
            let (mut c_start, mut c_end) =
                if main_x { (it.e.margin.top, it.e.margin.bottom) } else { (it.e.margin.left, it.e.margin.right) };
            if main_flip {
                auto.swap(0, 1);
                std::mem::swap(&mut m_start, &mut m_end);
            }
            if cross_flip {
                auto.swap(2, 3);
                std::mem::swap(&mut c_start, &mut c_end);
            }
            let m_start_f = m_start as f64 + if auto[0] { per_auto } else { 0.0 };
            let m_end_f = m_end as f64 + if auto[1] { per_auto } else { 0.0 };
            let snap_end = last_active == Some(idx)
                && free > 0.0
                && ((autos == 0 && jc_dist.between && count > 1) || (autos > 0 && !auto[1]));
            let main_pos = if snap_end {
                main_size - (it.target + it.pb_main + m_end)
            } else {
                (pen + m_start_f) as f32
            };
            it.main_pos = main_pos;
            pen += m_start_f + it.target as f64 + it.pb_main as f64 + m_end_f + main_gap as f64 + between_f64;

            if let Some(rules) = &mut rules {
                if last_active != Some(idx) {
                    rules.line_gap(li, (pen - main_gap as f64 - between_f64) as f32..pen as f32);
                }
            }

            // Cross axis: auto margins, else align-self (first & last baseline on main_x & column).
            let size = it.cross_size(main_x);
            let room = metrics[li].cross - size - c_start - c_end;
            if !auto[2] && !auto[3] && matches!(it.self_align.kw, SelfKw::FirstBaseline | SelfKw::LastBaseline) {
                let f = it.frag.as_ref().expect("active flex item has been laid out");
                let (baseline, high) = item_cross_baseline(f, Some(it.b), it.vertical, axes, it.self_align.kw == SelfKw::FirstBaseline);
                let from_low = if high { metrics[li].cross - metrics[li].high_descent } else { metrics[li].low_ascent } - baseline;
                it.cross_pos = metrics[li].pos + if cross_flip { metrics[li].cross - from_low - size } else { from_low };
            } else {
                let offset = if auto[2] || auto[3] {
                    match (auto[2], auto[3]) {
                        (true, true) => room.max(0.0) / 2.0,
                        (true, false) => room.max(0.0),
                        _ => 0.0,
                    }
                } else {
                    flex_item_cross_offset(it.self_align, room, axes, it.b.style.inherited.writing_space())
                };
                it.cross_pos = metrics[li].pos + c_start + offset;
            }
        }
    }

    if let Some(rules) = rules { inner.gap_rules = rules.paint(); }

    // Reversed/RTL axes mirror the positions, then everything becomes x and y.
    let (first, last) = if cross_flip { (lines.last(), lines.first()) } else { (lines.first(), lines.last()) };
    let mut start = None;
    let mut end = None;
    if !has_collapsed { inner.children.reserve_exact(items.len()); }
    for (i, it) in items.into_iter().enumerate() {
        let Some(mut f) = it.frag else { continue };
        let (main_len, cross_len) = if main_x { (f.size.width, f.size.height) } else { (f.size.height, f.size.width) };
        let main = if main_flip { main_size - it.main_pos - main_len } else { it.main_pos };
        let cross = if cross_flip { cross_size - it.cross_pos - cross_len } else { it.cross_pos };
        f.pos = axes.point(main, cross);
        // A collapsed item's strut depends on an earlier pass over other lines.
        f.growing_flex_row = main_x && it.growing_line && !has_collapsed;
        let is_bl = main_x
            && matches!(it.self_align.kw, SelfKw::FirstBaseline | SelfKw::LastBaseline)
            && !it.e.auto[0]
            && !it.e.auto[2];
        // A participating baseline wins. Within each group, keep the
        // physical edge item, accounting for reversed main-axis order.
        let offer = |best: &mut Option<(bool, f32)>, take_last: bool, first| {
            if best.is_none_or(|(participates, _)| if participates == is_bl { take_last } else { is_bl }) {
                *best = Some((is_bl, f.pos.y + item_baseline(&f, first)));
            }
        };
        if first.is_some_and(|&(s, e)| (s..e).contains(&i)) { offer(&mut start, rev, true); }
        if last.is_some_and(|&(s, e)| (s..e).contains(&i)) { offer(&mut end, !rev, false); }
        inner.children.push(f);
    }
    inner.first_baseline = start.map(|(_, y)| y);
    inner.last_baseline = end.map(|(_, y)| y);
    inner.height = if main_x { cross_size } else { main_basis_size };
    inner.content_min_height = if main_x { natural_cross_total } else { natural_main_extent };
    // Flexbox §4.1: static position of abspos children aligns them inside the
    // container's content box using justify-content and align-self.
    let (main_f, main_safe) = flex_abspos_main(jc_dist, axes);
    for a in &mut inner.abs {
        let (cross_f, cross_safe) = flex_abspos_cross(&a.b.style, &b.style, axes);
        let ((x, safe_x), (y, safe_y)) = if main_x {
            ((main_f, main_safe), (cross_f, cross_safe))
        } else {
            ((cross_f, cross_safe), (main_f, main_safe))
        };
        a.static_align = Some(StaticAlign {
            rect: Rect::new(0.0, 0.0, content_w, if main_x { cross_size } else { main_size }),
            x,
            y,
            align_in_cb: false,
            safe_x,
            safe_y,
        });
    }
    inner
}

/// Min-content and max-content widths of a flex container's content box.
pub(crate) fn intrinsic_flex(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    if let Some(w) = crate::sizing::contained_width(b) { return (w, w); }
    if b.style.inherited.writing_mode().is_vertical() {
        let bs = &b.style.box_style;
        let pb = box_edges(&b.style, 0.0).pb_height();
        let (min, max) = min_max(&bs.limits.min_height, &bs.limits.max_height, None, pb, bs.limits.box_sizing);
        let h = content_size(&bs.height, None, pb, bs.limits.box_sizing).map(|h| clamp(h, min, max));
        crate::writing_flex_pos::intrinsic_widths(ctx, b, h)
    } else {
        crate::sizing::intrinsic_flex(ctx, b)
    }
}
