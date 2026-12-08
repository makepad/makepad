//! CSS Grid 3 one-dimensional placement. Track sizing precedes placement:
//! the other dimension has one running position per track rather than grid lines.
use crate::grid_subgrid as subgrid;
use super::{grid_abspos, lanes, margin_offset, non_stretch_replaced, reset_tracks, Grid};
use crate::align_util::{self, SelfKw};
use crate::bfc::{box_edges, clamp, min_max, Constraint, Ctx, Inner, WidthMode};
use crate::box_tree::BoxNode;
use crate::grid_size::{
    aligned_offsets, positions, size_intrinsic, Align, Contribution, Maximum, Minimum, Positions,
};
use crate::paintable::Frag;
use makepad_web_css::{BoxStyle, Direction};
use makepad_web_types::{EdgeSizes, Point};
use std::ops::Range;

#[path = "grid_lane_packing.rs"]
mod packing;
use packing::Packing;
#[path = "grid_lane_reverse.rs"]
mod reverse;
use reverse::parse_lane_flow;

pub(super) fn intrinsic_stacking_widths(
    ctx: &mut Ctx,
    b: &BoxNode<'_>,
    g: &mut Grid<'_>,
    height: Option<f32>,
    bounds: (f32, f32),
) -> (f32, f32) {
    let bs = &b.style.box_style;
    let align = align_util::grid_content_align(align_util::align_content(bs), false, false);
    let mut groups = [vec![0.0; g.tracks[1].len()], vec![0.0; g.tracks[1].len()]];
    let p = track_positions(ctx, g, 1, [None, height], bounds, align, bs, &mut groups);
    let tracks = &g.tracks[1];
    let flow = parse_lane_flow(bs, b.style.inherited.font_size, height.unwrap_or(p.extent));
    let mut min = Packing::new(tracks.len(), flow, g.gaps[0]);
    let mut max = Packing::new(tracks.len(), flow, g.gaps[0]);
    for it in &g.items {
        let req = it.request[1];
        for (packing, maximum) in [(&mut min, false), (&mut max, true)] {
            let (span, at) = packing.next(req, tracks);
            let h = Some(p.size(&span));
            let forced = item_constraint(ctx, it.node, bs, 1, 0.0, h)
                .forced_height
                .filter(|_| !stretches_both(it.node, bs))
                .map(|v| (v - box_edges(&it.node.style, 0.0).pb_height()).max(0.0));
            let area = [0..1, span.clone()];
            let (lo, hi) = subgrid::measure_in_area(g, it, &area, [None, Some(&p)], || {
                crate::grid_wm::orthogonal_width(ctx, it.node, h, forced).map_or_else(
                    || crate::sizing::outer_intrinsic_widths_with_height(ctx, it.node, h, forced), |w| (w, w))
            });
            packing.place(req, span, at, if maximum { hi } else { lo }, tracks, &p);
        }
    }
    (min.extent, max.extent.max(min.extent))
}

fn baseline_track(span: &Range<usize>, last: bool) -> usize {
    if last {
        span.end - 1
    } else {
        span.start
    }
}

fn sizing_items(
    ctx: &mut Ctx, g: &Grid<'_>, bs: &BoxStyle, axis: usize,
    available: [Option<f32>; 2], groups: &mut [Vec<f32>; 2],
) -> Vec<Contribution> {
    if axis == 0 {
        return subgrid::column_values(ctx, g, bs.justify_items, bs.align_items, available[1], bs.align_content, None);
    }
    let tracks = &g.tracks[axis];
    let mut ordinary = Vec::new();
    let mut rows = Vec::new();
    for it in &g.items {
        let span = &it.area[axis];
        let starts = if it.request[axis].start.is_some() {
            span.start..span.start + 1
        } else { 0..tracks.len() + 1 - span.len() };
        if subgrid::template(it.node, axis).is_some() {
            ordinary.push(None);
            let width = available[0].unwrap_or_else(|| crate::bfc::outer_intrinsic_widths(ctx, it.node).1);
            let c = item_constraint(ctx, it.node, bs, axis, width, None);
            let (_, nested) = subgrid::layout_item(ctx, g, it, &it.area, [None, None], &c, None);
            for r in nested.into_iter().flatten() {
                if it.request[axis].start.is_some() {
                    rows.push(r);
                } else {
                    let count = r.value.span.len();
                    for start in 0..=tracks.len() - count {
                        let span = start..start + count;
                        if tracks[span.clone()].iter().any(|t| t.collapsed) { continue; }
                        rows.push(subgrid::RowValue { value: Contribution { span, ..r.value }, baseline: r.baseline });
                    }
                }
            }
            continue;
        }
        let (mut value, metrics) = lanes::contribution(ctx, it.node, axis, available);
        value.span = span.clone();
        let style = &it.node.style;
        let e = box_edges(style, available[0].unwrap_or(0.0));
        let Some(last) = super::row_baseline_mode(&style.box_style, &[], bs, &e) else {
            ordinary.push(Some(value));
            continue;
        };
        ordinary.push(None);
        for start in starts {
            let span = start..start + span.len();
            let spanned = &tracks[span.clone()];
            if spanned.iter().any(|t| t.collapsed) { continue; }
            let baseline = super::row_baseline_mode(&style.box_style, spanned, bs, &e)
                .map(|_| (last, metrics[usize::from(last)]));
            rows.push(subgrid::RowValue { value: Contribution { span, ..value }, baseline });
        }
    }
    rows.extend(lanes::collect_virtual_items(g, axis, ordinary).into_iter()
        .map(|value| subgrid::RowValue { value, baseline: None }));
    let [first, last] = groups;
    subgrid::row_values(g, rows, first, last)
}

fn track_positions(
    ctx: &mut Ctx,
    g: &mut Grid<'_>,
    axis: usize,
    available: [Option<f32>; 2],
    bounds: (f32, f32),
    align: (Align, bool),
    bs: &BoxStyle,
    groups: &mut [Vec<f32>; 2],
) -> Positions {
    let fixed = g.tracks[axis]
        .iter()
        .all(|t| t.collapsed || (t.min == Minimum::Fixed && t.max == Maximum::Fixed));
    let collect_rows = axis == 1 && (g.shared[1].is_some() || g.items.iter().any(|it| subgrid::template(it.node, 1).is_some()));
    let mut values = if fixed && !collect_rows {
        Vec::new()
    } else {
        sizing_items(ctx, g, bs, axis, available, groups)
    };
    if let Some(p) = g.shared[axis].as_ref().and_then(|a| a.positions.as_ref()) { return p.clone(); }
    let mut size = |g: &mut Grid<'_>, available| {
        let gap = g.gaps[axis];
        let tracks = &mut g.tracks[axis];
        size_intrinsic(tracks, gap, &mut values, 0);
        positions(tracks, gap, available, bounds.0, bounds.1, align.0, align.1, &values)
    };
    let p = size(g, available[axis]);
    if axis == 1
        && available[1].is_none()
        && (g.tracks[1].iter().any(|t| t.has_percent) || bs.row_gap.resolve_opt(None).is_none())
    {
        g.gaps[1] = bs.row_gap.resolve(p.extent).max(0.0);
        reset_tracks(&mut g.tracks[1], Some(p.extent));
        return size(g, Some(p.extent));
    }
    p
}

fn stretches_both(node: &BoxNode<'_>, parent: &BoxStyle) -> bool {
    let bs = &node.style.box_style;
    matches!(node.kind, crate::box_tree::BoxKind::Replaced(_))
        && bs.width.is_auto()
        && bs.height.is_auto()
        && align_util::resolve_align_self(bs, parent).kw == SelfKw::Stretch
        && align_util::resolve_justify_self(bs, parent).kw == SelfKw::Stretch
}

fn item_constraint(
    ctx: &mut Ctx,
    node: &BoxNode<'_>,
    parent: &BoxStyle,
    axis: usize,
    cb_width: f32,
    cb_height: Option<f32>,
) -> Constraint {
    let s = &node.style.box_style;
    let e = box_edges(&node.style, cb_width);
    let align = if axis == 0 {
        align_util::resolve_justify_self(s, parent)
    } else {
        align_util::resolve_align_self(s, parent)
    };
    let opposite_auto = if axis == 0 { s.height.is_auto() } else { s.width.is_auto() };
    let normal_stretches = !non_stretch_replaced(node) && (opposite_auto || s.aspect_ratio.effective(None).is_none());
    let stretch = align.kw == SelfKw::Stretch || (align.kw == SelfKw::Normal && normal_stretches);
    let mut c = Constraint {
        cb_width,
        cb_height,
        width: WidthMode::FitContent,
        forced_height: None,
        independent: true,
    };
    if axis == 0 && stretch && s.width.is_auto() && !e.auto[3] && !e.auto[1] {
        let pb = e.pb_width();
        let (min, max) = min_max(&s.min_width, &s.max_width, Some(cb_width), pb, s.box_sizing);
        c.width = WidthMode::Forced(clamp(cb_width - e.margin.horizontal() - pb, min, max) + pb);
    }
    if axis == 1 && stretch && s.height.is_auto() && !e.auto[0] && !e.auto[2] {
        let pb = e.pb_height();
        let (min, max) = min_max(&s.min_height, &s.max_height, cb_height, pb, s.box_sizing);
        c.forced_height = cb_height.map(|h| clamp(h - e.margin.vertical() - pb, min, max) + pb);
    }
    // Size the inline axis first. A subsequent explicit block-axis stretch
    // must not transfer its imposed height back into an independently
    // stretched inline size through the image's natural aspect ratio.
    if axis == 1 && c.forced_height.is_some() && stretches_both(node, parent) && !e.auto[3] && !e.auto[1] {
        let size = crate::sizing::replaced_used_size(ctx, node, Some(cb_width), cb_height);
        c.width = WidthMode::Forced(size.width + e.pb_width());
    }
    c
}

struct Placed<'a> {
    span: Range<usize>,
    at: f32,
    stack_end: f32,
    baseline: Option<bool>,
    limit: f32,
    constraint: Constraint,
    frag: Frag<'a>,
}

fn stacking_size(f: &Frag<'_>, axis: usize) -> f32 {
    if axis == 0 {
        f.size.height + f.margin.vertical()
    } else {
        f.size.width + f.margin.horizontal()
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn layout<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    mut g: Grid<'a>,
    axis: usize,
    width: f32,
    height: Option<f32>,
    min_h: f32,
    max_h: f32,
    padding: EdgeSizes,
) -> Inner<'a> {
    let bs = &b.style.box_style;
    let rtl = b.style.inherited.direction == Direction::Rtl;
    let reversed = reverse::reversed_axes(bs, axis);
    let content = [
        reverse::content(align_util::justify_content(bs), reversed[0]),
        reverse::content(align_util::align_content(bs), reversed[1]),
    ];
    let align = [
        align_util::grid_content_align(content[0], rtl, true),
        align_util::grid_content_align(content[1], rtl, false),
    ];
    let available = [Some(width), height];
    let bounds = if axis == 1 {
        (min_h, max_h)
    } else {
        (0.0, f32::INFINITY)
    };
    let mut groups = std::array::from_fn(|_| vec![0.0; if axis == 1 { g.tracks[1].len() } else { 0 }]);
    let p = track_positions(ctx, &mut g, axis, available, bounds, align[axis], bs, &mut groups);
    if axis == 1 && g.shared[1].as_ref().is_some_and(|a| a.positions.is_none()) {
        let mut inner = Inner::empty();
        inner.height = p.extent;
        return inner;
    }
    let flow = parse_lane_flow(bs, b.style.inherited.font_size, available[axis].unwrap_or(p.extent));
    let inherited = (axis == 1).then_some((groups[0].as_slice(), groups[1].as_slice()));
    let tracks = &g.tracks[axis];
    let mut pack = |gap, previous: Vec<Placed<'a>>| {
        let mut previous = previous.into_iter();
        let mut packing = Packing::new(tracks.len(), flow, gap);
        let mut placed = Vec::with_capacity(g.items.len());
        for it in &g.items {
            let req = it.request[axis];
            let (span, at) = packing.next(req, tracks);
            let breadth = p.size(&span);
            let (w, h) = if axis == 0 {
                (breadth, height)
            } else {
                (width, Some(breadth))
            };
            let layout = |ctx: &mut Ctx, c: &Constraint, span: Range<usize>| {
                let mut area = it.area.clone();
                area[axis] = span;
                let mut positions = [None, None];
                positions[axis] = Some(&p);
                subgrid::layout_item(ctx, &g, it, &area, positions, c, inherited).0
            };
            let (mut constraint, mut frag) = match previous.next() {
                Some(old) if old.span == span && old.constraint.cb_width == w && old.constraint.cb_height == h => {
                    (old.constraint, old.frag)
                }
                _ => {
                    let c = item_constraint(ctx, it.node, bs, axis, w, h);
                    let f = layout(ctx, &c, span.clone());
                    (c, f)
                }
            };
            let outer = stacking_size(&frag, axis);
            let original = span.start;
            let (span, at) = packing.place(req, span, at, outer, tracks, &p);
            if span.start != original && subgrid::template(it.node, axis).is_some() {
                // Dense backfill fits the item as sized at its normal
                // placement. The new span can have different interior lines.
                if axis == 0 { constraint.forced_height = Some(frag.size.height); }
                else { constraint.width = WidthMode::Forced(frag.size.width); }
                frag = layout(ctx, &constraint, span.clone());
            }
            let baseline = if axis == 1 && subgrid::template(it.node, 1).is_none() {
                let e = box_edges(&it.node.style, w);
                super::row_baseline_mode(&it.node.style.box_style, &tracks[span.clone()], bs, &e)
            } else {
                None
            };
            placed.push(Placed {
                span,
                at,
                stack_end: at + outer,
                baseline,
                limit: f32::INFINITY,
                constraint,
                frag,
            });
        }
        (packing.extent, placed)
    };
    let mut gap = g.gaps[1 - axis];
    let (intrinsic, mut placed) = pack(gap, Vec::new());
    let extent = if axis == 0 {
        height.unwrap_or_else(|| clamp(intrinsic, min_h, max_h))
    } else {
        width
    };
    let mut natural = intrinsic;
    if axis == 0 && height.is_none() && bs.row_gap.resolve_opt(None).is_none() {
        // Cyclic gaps contribute zero percentage to the intrinsic size. Pack
        // again against the resolved box, reusing items of the same breadth.
        let resolved = bs.row_gap.resolve(extent).max(0.0);
        if resolved != gap {
            gap = resolved;
            (natural, placed) = pack(gap, placed);
        }
    }
    // Find each item's next neighbor before self-alignment moves any boxes.
    // Dense placement can reorder items. A single sorted index suffices for
    // every lane, including items spanning the entire grid.
    let mut first: Vec<Option<usize>> = vec![None; tracks.len()];
    let mut last: Vec<Option<usize>> = vec![None; tracks.len()];
    let mut visual_order = Vec::new();
    if flow.dense {
        visual_order.extend(0..placed.len());
        visual_order.sort_by(|&a, &b| placed[a].at.total_cmp(&placed[b].at));
    }
    for k in 0..placed.len() {
        let i = visual_order.get(k).copied().unwrap_or(k);
        let next_limit = placed[i].at - gap;
        for lane in placed[i].span.clone() {
            first[lane].get_or_insert(i);
            if let Some(prev) = last[lane].replace(i) {
                placed[prev].limit = placed[prev].limit.min(next_limit);
            }
        }
    }
    let mut shared: Vec<_> = groups[0].iter().zip(&groups[1]).map(|(&a, &b)| [a,b]).collect();
    let metric = |f: &Frag<'_>, last| {
        if last {
            f.margin.bottom + f.size.height - f.last_baseline.unwrap_or(f.size.height)
        } else {
            f.margin.top + f.first_baseline.unwrap_or(f.size.height)
        }
    };
    let first_row = first.iter().position(Option::is_some);
    let last_row = last.iter().rposition(Option::is_some);
    let mut first_participant = None;
    let mut last_participant = None;
    for k in 0..placed.len() {
        let i = visual_order.get(k).copied().unwrap_or(k);
        let p = &placed[i];
        if let Some(last) = p.baseline {
            let bl = &mut shared[baseline_track(&p.span, last)][usize::from(last)];
            *bl = bl.max(metric(&p.frag, last));
            if Some(p.span.start) == first_row {
                first_participant.get_or_insert(i);
            }
            if Some(p.span.end - 1) == last_row {
                last_participant = Some(i);
            }
        }
    }
    let mut inline = subgrid::InlineGroups::default();
    let stack_align = align[1 - axis];
    let lane_end = if content[1 - axis].kw == align_util::ContentKw::Stretch { extent.max(natural) } else { natural };
    let room = extent - lane_end;
    let offset = if flow.fill_reverse && (matches!(stack_align.0, Align::Stretch) || (room < 0.0 && stack_align.1)) {
        room
    } else {
        aligned_offsets(stack_align.0, room, 1, stack_align.1).0
    };
    let stack_offset = if flow.fill_reverse { room - offset } else { offset };
    let mut inner = Inner::empty();
    inner.content_min_height = if axis == 0 {
        intrinsic
    } else {
        tracks.iter().map(|t| t.base).sum::<f32>() + crate::grid_size::gutter(tracks, g.gaps[1])
    };
    inner.height = if axis == 0 { extent } else { p.extent };
    inner.collapse_through = false;
    for (it, item) in g.items.iter().zip(placed) {
        let Placed {
            span,
            at,
            stack_end,
            baseline,
            limit,
            mut constraint,
            mut frag,
        } = item;
        let grid_size = p.size(&span);
        let start = p.start[span.start];
        let slack = (limit.min(lane_end) - stack_end).max(0.0);
        let stack_size = stacking_size(&frag, axis) + slack;
        let (w, h) = if axis == 0 {
            (grid_size, stack_size)
        } else {
            (stack_size, grid_size)
        };
        let style = &it.node.style;
        let s = &style.box_style;
        let e = box_edges(style, constraint.cb_width);
        let justify = align_util::resolve_justify_self(s, bs);
        let align = align_util::resolve_align_self(s, bs);
        let relayout = |ctx: &mut Ctx, c: &Constraint| {
            let mut area = it.area.clone();
            area[axis] = span.clone();
            let mut positions = [None, None];
            positions[axis] = Some(&p);
            subgrid::layout_item(ctx, &g, it, &area, positions, c, inherited).0
        };
        if slack > 0.0 {
            if axis == 0 && align.kw == SelfKw::Stretch && s.height.is_auto() && !e.auto[0] && !e.auto[2] {
                let pb = e.pb_height();
                let (lo, hi) = min_max(&s.min_height, &s.max_height, height, pb, s.box_sizing);
                constraint.forced_height = Some(clamp(h - e.margin.vertical() - pb, lo, hi) + pb);
                frag = relayout(ctx, &constraint);
            } else if axis == 1 && justify.kw == SelfKw::Stretch && s.width.is_auto() && !e.auto[3] && !e.auto[1] {
                let pb = e.pb_width();
                let (lo, hi) = min_max(&s.min_width, &s.max_width, Some(width), pb, s.box_sizing);
                constraint.width = WidthMode::Forced(clamp(w - e.margin.horizontal() - pb, lo, hi) + pb);
                frag = relayout(ctx, &constraint);
            }
        }
        let item_rtl = style.inherited.direction == Direction::Rtl;
        let (ax, safe_x, end_x) = align_util::grid_self_physical(reverse::self_align(justify, reversed[0]), rtl, item_rtl, true);
        let (ay, safe_y, _) = align_util::grid_self_physical(reverse::self_align(align, reversed[1]), rtl, item_rtl, false);
        let free = w - frag.size.width - e.margin.horizontal();
        if axis == 0 { inline.collect(&g, it, &span, &e, inner.children.len(), &mut frag); }
        let dx = if let Some((_, end, _)) = (axis == 0).then(|| super::baseline::inline_metric(&g, it, &span, &e, frag.size.width, Some(&frag))).flatten() {
            if end != rtl { free } else { 0.0 }
        } else { margin_offset(free, e.auto[3], e.auto[1], ax, safe_x, end_x) };
        let room = h - frag.size.height - e.margin.vertical();
        let dy = if let Some(last) = baseline {
            let shim = shared[baseline_track(&span, last)][usize::from(last)] - metric(&frag, last);
            if last {
                room - shim
            } else {
                shim
            }
        } else {
            margin_offset(room, e.auto[0], e.auto[2], ay, safe_y, false)
        };
        let stack_start = if flow.fill_reverse { extent - stack_offset - at - stack_size } else { at + stack_offset };
        let (mut x, y) = if axis == 0 { (start, stack_start) } else { (stack_start, start) };
        if rtl {
            x = width - x - if axis == 0 { grid_size } else { w };
        }
        frag.pos = Point::new(x + e.margin.left + dx, y + e.margin.top + dy);
        inner.children.push(frag);
    }
    let baseline = |i: usize, last: bool| {
        let f = &inner.children[i];
        let v = if last { f.last_baseline } else { f.first_baseline };
        f.pos.y + v.unwrap_or(f.size.height)
    };
    if (axis == 0 && flow.fill_reverse) || (axis == 1 && flow.track_reverse) {
        std::mem::swap(&mut first, &mut last);
    }
    let mut first = first.into_iter().flatten();
    let last = last.into_iter().flatten();
    if axis == 0 {
        inner.first_baseline = first.map(|i| baseline(i, false)).reduce(f32::min);
        inner.last_baseline = last.map(|i| baseline(i, true)).reduce(f32::max);
    } else {
        inner.first_baseline = first_participant.or_else(|| first.next()).map(|i| baseline(i, false));
        inner.last_baseline = last_participant.or_else(|| last.last()).map(|i| baseline(i, true));
    }
    let stack = Positions {
        spacing: 0.0,
        start: vec![offset],
        end: vec![offset + lane_end],
        extent,
    };
    // Keep specified definite template sizes available to computed style on
    // both axes. Only the lane-axis tracks participate in item placement.
    let used = |i: usize| g.tracks[i][g.explicit[i].clone()].iter().map(|t| t.base).collect();
    inner.grid_tracks = Some((used(0), used(1)));
    g.explicit[1 - axis] = 0..1;
    g.names[1 - axis].clear();

    let (x, y) = if axis == 0 { (&p, &stack) } else { (&stack, &p) };
    let inline = inline.align(&g, &mut inner);
    grid_abspos(&mut inner, b, x, y, g.explicit, g.names, padding, inline);
    for abs in &mut inner.abs {
        if let Some(a) = &mut abs.static_align {
            let child = &abs.b.style.box_style;
            for (dim, factor, alignment) in [
                (0, &mut a.x, align_util::resolve_justify_self(child, bs)),
                (1, &mut a.y, align_util::resolve_align_self(child, bs)),
            ] {
                if reversed[dim] && matches!(alignment.kw, SelfKw::Normal | SelfKw::Stretch | SelfKw::FlexStart | SelfKw::FlexEnd) {
                    *factor = 1.0 - *factor;
                }
            }
        }
    }
    inner
}
