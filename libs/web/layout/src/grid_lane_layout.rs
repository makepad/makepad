#![forbid(unsafe_code)]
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
use makepad_web_css::{BoxStyle, Direction, LengthOrAuto};
use makepad_web_types::{EdgeSizes, Point};
use std::ops::Range;

#[path = "grid_lane_baseline.rs"]
mod lane_baseline;
#[path = "grid_lane_wm.rs"]
pub(super) mod lane_wm;
#[path = "grid_lane_packing.rs"]
mod packing;
use packing::Packing;
#[path = "grid_lane_reverse.rs"]
mod reverse;
use reverse::parse_lane_flow;

pub(crate) fn intrinsic_stacking_widths(
    ctx: &mut Ctx,
    b: &BoxNode<'_>,
    g: &mut Grid<'_>,
    height: Option<f32>,
    bounds: (f32, f32),
) -> (f32, f32) {
    let bs = &b.style.box_style;
    let axis = usize::from(!g.vertical);
    let available = lane_wm::physical([None, height], g.vertical);
    let align = align_util::grid_content_align(if axis == 1 { align_util::align_content(bs) } else { align_util::justify_content(bs) }, false, false);
    let mut groups = [vec![0.0; g.tracks[axis].len()], vec![0.0; g.tracks[axis].len()]];
    let p = track_positions(ctx, g, axis, available, bounds, align, bs, &mut groups);
    let tracks = &g.tracks[axis];
    let flow = parse_lane_flow(bs, b.style.inherited.font_size, height.unwrap_or(p.extent));
    let mut min = Packing::new(tracks.len(), flow, g.gaps[1-axis]);
    let mut max = Packing::new(tracks.len(), flow, g.gaps[1-axis]);
    for it in &g.items {
        let req = it.request[axis];
        for (packing, maximum) in [(&mut min, false), (&mut max, true)] {
            let (span, at) = packing.next(req, tracks);
            let h = Some(p.size(&span));
            let forced = item_constraint(ctx, it.node, g, axis, 0.0, h)
                .forced_height
                .filter(|_| !stretches_both(it.node, bs))
                .map(|v| (v - box_edges(&it.node.style, 0.0).pb_height()).max(0.0));
            let area = lane_wm::physical([0..1, span.clone()], g.vertical);
            let (lo, hi) = subgrid::measure_in_area(g, it, &area, lane_wm::physical([None, Some(&p)], g.vertical), || {
                // While measuring the stacking axis, an indefinite container
                // gives an auto-height orthogonal item its intrinsic inline size.
                let ortho = if !g.vertical && height.is_none() && it.node.style.box_style.height.is_auto() {
                    (None, None)
                } else { (h, forced) };
                crate::grid_wm::orthogonal_width(ctx, it.node, ortho.0, ortho.1).map_or_else(
                    || crate::sizing::outer_intrinsic_widths_with_height(ctx, it.node, h, forced), |w| (w, w))
            });
            // An auto-sized item in the stacking direction is laid out at
            // its max-content width even while packing a min-content grid.
            let auto_width = matches!(it.node.style.box_style.width, LengthOrAuto::Auto);
            packing.place(req, span, at, if maximum || auto_width { hi } else { lo }, tracks, &p);
        }
    }
    (min.extent, max.extent.max(min.extent))
}

/// The physical block size of a vertical row-lanes grid is the breadth of its
/// row tracks, including virtual placements of automatically positioned items.
pub(crate) fn intrinsic_row_width(ctx: &mut Ctx, g: &mut Grid<'_>, height: Option<f32>, bounds: (f32, f32)) -> f32 {
    let bs = &g.style.box_style;
    let mut groups = std::array::from_fn(|_| vec![0.0; g.tracks[1].len()]);
    track_positions(ctx, g, 1, [height, None], bounds, (Align::Start, false), bs, &mut groups).extent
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
    if g.vertical {
        return lane_wm::sizing_items(ctx, g, axis, available, groups);
    }
    if axis == 0 {
        return subgrid::column_values(ctx, g, bs.grid.justify_items, bs.align_items, available[1], bs.align_content, None);
    }
    let tracks = &g.tracks[axis];
    let mut ordinary = Vec::new();
    let mut rows = Vec::new();
    for it in &g.items {
        let span = &it.area[axis];
        let starts = if it.request[axis].start.is_some() {
            span.start..span.start + 1
        } else { 0..tracks.len() + 1 - span.len() };
        if subgrid::template(it.node, subgrid::ortho::child_axis(g, it.node, axis)).is_some() {
            ordinary.push(None);
            let width = available[0].unwrap_or_else(|| crate::bfc::outer_intrinsic_widths(ctx, it.node).1);
            let c = item_constraint(ctx, it.node, g, axis, width, None);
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
        let Some(last) = super::row_baseline_mode(it.node, None, &[], bs, &e) else {
            ordinary.push(Some(value));
            continue;
        };
        ordinary.push(None);
        for start in starts {
            let span = start..start + span.len();
            let spanned = &tracks[span.clone()];
            if spanned.iter().any(|t| t.collapsed) { continue; }
            let baseline = super::row_baseline_mode(it.node, None, spanned, bs, &e)
                .map(|_| (last, metrics[usize::from(last)]));
            rows.push(subgrid::RowValue { value: Contribution { span, ..value }, baseline });
        }
    }
    rows.extend(lanes::collect_virtual_items(g, axis, ordinary).into_iter()
        .map(|value| subgrid::RowValue { value, baseline: None }));
    let [first, last] = groups;
    subgrid::baseline_values(g, axis, rows, first, last)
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
    let collect_rows = (g.vertical || axis == 1) && (g.shared[axis].is_some() || g.items.iter().any(|it| subgrid::template(it.node, subgrid::ortho::child_axis(g, it.node, axis)).is_some()));
    let mut values = if fixed && !collect_rows {
        Vec::new()
    } else {
        sizing_items(ctx, g, bs, axis, available, groups)
    };
    if let Some(p) = g.shared[axis].as_ref().and_then(|a| a.positions.as_ref()) { return p.clone(); }
    let mut size = |g: &mut Grid<'_>, available: Option<f32>| {
        let gap = g.gaps[axis];
        let tracks = &mut g.tracks[axis];
        let min_content = g.vertical && axis == 0 && available.is_none() && bs.height == makepad_web_css::LengthOrAuto::MinContent;
        size_intrinsic(tracks, gap, &mut values, u8::from(min_content));
        let available = available.or_else(|| min_content.then(|| clamp(
            crate::grid_size::indefinite_size(tracks, gap, &values, false), bounds.0, bounds.1,
        )));
        positions(tracks, gap, available, bounds.0, bounds.1, align.0, align.1, &values)
    };
    let p = size(g, available[axis]);
    if axis == 1
        && available[1].is_none()
        && (g.tracks[1].iter().any(|t| t.has_percent) || bs.limits.row_gap.resolve_opt(None).is_none())
    {
        g.gaps[1] = bs.limits.row_gap.resolve(p.extent).max(0.0);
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
    g: &Grid<'_>,
    axis: usize,
    cb_width: f32,
    cb_height: Option<f32>,
) -> Constraint {
    let s = &node.style.box_style;
    let vertical = g.vertical;
    let parent = &g.style.box_style;
    let basis = if vertical { cb_height.unwrap_or(0.0) } else { cb_width };
    let e = subgrid::item_edges(g, node, basis);
    let align = if axis == 0 {
        align_util::resolve_justify_self(s, parent)
    } else {
        align_util::resolve_align_self(s, parent)
    };
    let track_x = (axis == 0) != vertical;
    let opposite_auto = if track_x { s.height.is_auto() } else { s.width.is_auto() };
    let normal_stretches = !non_stretch_replaced(node) && (opposite_auto || s.limits.aspect_ratio.effective(None).is_none());
    let stretch = align.kw == SelfKw::Stretch || (align.kw == SelfKw::Normal && normal_stretches);
    let mut c = Constraint {
        cb_width,
        cb_height,
        width: WidthMode::FitContent,
        forced_height: None,
        independent: true,
    };
    if track_x && stretch && s.width.is_auto() && !e.auto[3] && !e.auto[1] {
        let pb = e.pb_width();
        let (min, max) = min_max(&s.limits.min_width, &s.limits.max_width, Some(cb_width), pb, s.limits.box_sizing);
        c.width = WidthMode::Forced(clamp(cb_width - e.margin.horizontal() - pb, min, max) + pb);
    }
    if !track_x && stretch && s.height.is_auto() && !e.auto[0] && !e.auto[2] {
        let pb = e.pb_height();
        let (min, max) = min_max(&s.limits.min_height, &s.limits.max_height, cb_height, pb, s.limits.box_sizing);
        c.forced_height = cb_height.map(|h| clamp(h - e.margin.vertical() - pb, min, max) + pb);
    }
    // Size the inline axis first. A subsequent explicit block-axis stretch
    // must not transfer its imposed height back into an independently
    // stretched inline size through the image's natural aspect ratio.
    if !track_x && c.forced_height.is_some() && stretches_both(node, parent) && !e.auto[3] && !e.auto[1] {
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
pub(crate) fn layout<'a>(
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
    let map = crate::grid_wm::GridCoordMap::of(&b.style);
    let vertical = g.vertical;
    let track_x = (axis == 0) != vertical;
    let dim = usize::from(!track_x);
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
    let available = lane_wm::physical([Some(width), height], vertical);
    let bounds = if !track_x {
        (min_h, max_h)
    } else {
        (0.0, f32::INFINITY)
    };
    let baseline_floor = if vertical { f32::NEG_INFINITY } else { 0.0 };
    let mut groups = std::array::from_fn(|_| vec![baseline_floor; if vertical || axis == 1 { g.tracks[axis].len() } else { 0 }]);
    let mut p = track_positions(ctx, &mut g, axis, available, bounds, align[axis], bs, &mut groups);
    if !vertical && axis == 1 && g.shared[1].as_ref().is_some_and(|a| a.positions.is_none()) {
        let mut inner = Inner::empty();
        inner.height = p.extent;
        return inner;
    }
    let flow = parse_lane_flow(bs, b.style.inherited.font_size, available[axis].unwrap_or(p.extent));
    let track_overflow = if track_x { bs.overflow_x } else { bs.overflow_y };
    if flow.track_reverse && track_overflow != makepad_web_css::Overflow::Visible && matches!(align[axis].0, Align::Stretch) {
        if let (Some(avail), Some(&end)) = (available[axis], p.end.last()) {
            let shift = (avail - end).min(0.0);
            if shift < 0.0 {
                for edge in p.start.iter_mut().chain(&mut p.end) { *edge += shift; }
            }
        }
    }
    let inherited = (!track_x).then_some((groups[0].as_slice(), groups[1].as_slice()));
    let tracks = &g.tracks[axis];
    let mut pack = |gap, previous: Vec<Placed<'a>>| {
        let mut previous = previous.into_iter();
        let mut packing = Packing::new(tracks.len(), flow, gap);
        let mut placed = Vec::with_capacity(g.items.len());
        for it in &g.items {
            let req = it.request[axis];
            let (span, at) = packing.next(req, tracks);
            let breadth = p.size(&span);
            let (w, h) = if track_x {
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
                    let c = item_constraint(ctx, it.node, &g, axis, w, h);
                    let f = layout(ctx, &c, span.clone());
                    (c, f)
                }
            };
            let outer = stacking_size(&frag, dim);
            let original = span.start;
            let (span, at) = packing.place(req, span, at, outer, tracks, &p);
            if span.start != original && subgrid::template(it.node, subgrid::ortho::child_axis(&g, it.node, axis)).is_some() {
                // Dense backfill fits the item as sized at its normal
                // placement. The new span can have different interior lines.
                if track_x { constraint.forced_height = Some(frag.size.height); }
                else { constraint.width = WidthMode::Forced(frag.size.width); }
                frag = layout(ctx, &constraint, span.clone());
            }
            let baseline = if !vertical && axis == 1 && subgrid::template(it.node, 1).is_none() {
                let e = box_edges(&it.node.style, w);
                super::row_baseline_mode(it.node, None, &tracks[span.clone()], bs, &e)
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
    let extent = if track_x {
        height.unwrap_or_else(|| clamp(intrinsic, min_h, max_h))
    } else {
        width
    };
    let mut natural = intrinsic;
    let stack_gap = if axis == 0 { &bs.limits.row_gap } else { &bs.limits.column_gap };
    if track_x && height.is_none() && stack_gap.resolve_opt(None).is_none() {
        // Cyclic gaps contribute zero percentage to the intrinsic size. Pack
        // again against the resolved box, reusing items of the same breadth.
        let resolved = stack_gap.resolve(extent).max(0.0);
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
    let mut lane_items = (!vertical && track_x).then(|| vec![Vec::new(); tracks.len()]);
    let mut visual_order = Vec::new();
    if flow.dense {
        visual_order.extend(0..placed.len());
        visual_order.sort_by(|&a, &b| placed[a].at.total_cmp(&placed[b].at));
    }
    for k in 0..placed.len() {
        let i = visual_order.get(k).copied().unwrap_or(k);
        let next_limit = placed[i].at - gap;
        for lane in placed[i].span.clone() {
            if let Some(lanes) = &mut lane_items { lanes[lane].push(i); }
            first[lane].get_or_insert(i);
            if let Some(prev) = last[lane].replace(i) {
                placed[prev].limit = placed[prev].limit.min(next_limit);
            }
        }
    }
    let mut shared: Vec<_> = groups[0].iter().zip(&groups[1]).map(|(&a, &b)| [a,b]).collect();
    let metric = |f: &Frag<'_>, last| {
        if last {
            f.margin.bottom + f.size.height - super::baseline::row_baseline(f, true)
        } else {
            f.margin.top + super::baseline::row_baseline(f, false)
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
    let vertical_baselines = if vertical {
        lane_wm::BaselineGroups::collect(&g, axis, &placed, &groups)
    } else {
        lane_wm::BaselineGroups::default()
    };
    let mut inline = subgrid::InlineGroups::default();
    let stack_align = align[1 - axis];
    let lane_end = if matches!(stack_align.0, Align::Stretch) { extent.max(natural) } else { natural };
    let room = extent - lane_end;
    let offset = if flow.fill_reverse && (matches!(stack_align.0, Align::Stretch) || (room < 0.0 && stack_align.1)) {
        room
    } else {
        aligned_offsets(stack_align.0, room, 1, stack_align.1).0
    };
    let stack_offset = if flow.fill_reverse { room - offset } else { offset };
    let vertical_sources = vertical.then(|| lane_baseline::Sources::new(
        &placed, axis, flow.fill_reverse, map.block_rev, &vertical_baselines,
    ));
    let mut inner = Inner::empty();
    inner.content_min_height = if track_x {
        intrinsic
    } else {
        tracks.iter().map(|t| t.base).sum::<f32>() + crate::grid_size::gutter(tracks, g.gaps[axis])
    };
    inner.height = if track_x { extent } else { p.extent };
    let mut decorations = g.style.gap_decorations().map(|style| (style, Vec::with_capacity(placed.len())));
    inner.collapse_through = false;
    for (index, (it, item)) in g.items.iter().zip(placed).enumerate() {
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
        let stack_size = stacking_size(&frag, dim) + slack;
        let (w, h) = if track_x {
            (grid_size, stack_size)
        } else {
            (stack_size, grid_size)
        };
        let style = &it.node.style;
        let s = &style.box_style;
        let basis = if vertical { constraint.cb_height.unwrap_or(0.0) } else { constraint.cb_width };
        let e = subgrid::item_edges(&g, it.node, basis);
        let justify = align_util::resolve_justify_self(s, bs);
        let align = align_util::resolve_align_self(s, bs);
        let relayout = |ctx: &mut Ctx, c: &Constraint| {
            let mut area = it.area.clone();
            area[axis] = span.clone();
            let mut positions = [None, None];
            positions[axis] = Some(&p);
            subgrid::layout_item(ctx, &g, it, &area, positions, c, inherited).0
        };
        let stack_self = if vertical { align } else { justify };
        let anon_vertical_rl = vertical && map.block_rev && it.node.id.is_none()
            && crate::grid_wm::has_vertical_lines(it.node) && stack_self.kw == SelfKw::Normal;
        if slack > 0.0 && s.limits.aspect_ratio.effective(None).is_none() {
            if track_x && (if vertical { justify } else { align }).kw == SelfKw::Stretch && s.height.is_auto() && !e.auto[0] && !e.auto[2] {
                let pb = e.pb_height();
                let (lo, hi) = min_max(&s.limits.min_height, &s.limits.max_height, height, pb, s.limits.box_sizing);
                constraint.forced_height = Some(clamp(h - e.margin.vertical() - pb, lo, hi) + pb);
                frag = relayout(ctx, &constraint);
            } else if !track_x && (stack_self.kw == SelfKw::Stretch || (anon_vertical_rl && !non_stretch_replaced(it.node))) && s.width.is_auto() && !e.auto[3] && !e.auto[1] {
                let pb = e.pb_width();
                let (lo, hi) = min_max(&s.limits.min_width, &s.limits.max_width, Some(width), pb, s.limits.box_sizing);
                constraint.width = WidthMode::Forced(clamp(w - e.margin.horizontal() - pb, lo, hi) + pb);
                frag = relayout(ctx, &constraint);
            }
        }
        let item_ws = style.inherited.writing_space();
        let physical_align = lane_wm::physical([
            lane_wm::alignment(map, item_ws, reverse::self_align(justify, reversed[0], axis == 1), 0),
            lane_wm::alignment(map, item_ws, reverse::self_align(align, reversed[1], axis == 0), 1),
        ], vertical);
        let [(ax, safe_x, end_x), (ay, safe_y, end_y)] = physical_align;
        let free = w - frag.size.width - e.margin.horizontal();
        let inline_end = if !vertical && axis == 0 { inline.collect(ctx, &g, it, &span, &e, None, inner.children.len(), &mut frag) } else { None };
        if vertical && track_x {
            let metric = vertical_baselines.aligned_metric(index, map.block_rev);
            inline.collect_measured(metric, None, inner.children.len(), &mut frag);
        }
        let dx = if let Some(offset) = vertical_baselines.offset(index, track_x, free) {
            offset
        } else if let Some(end) = inline_end {
            if end != rtl { free } else { 0.0 }
        } else { margin_offset(free, e.auto[3], e.auto[1], ax, safe_x, end_x) };
        let room = h - frag.size.height - e.margin.vertical();
        let dy = if let Some(offset) = vertical_baselines.offset(index, !track_x, room) {
            offset
        } else if let Some(last) = baseline {
            let shim = shared[baseline_track(&span, last)][usize::from(last)] - metric(&frag, last);
            if last {
                room - shim
            } else {
                shim
            }
        } else {
            margin_offset(room, e.auto[0], e.auto[2], ay, safe_y, end_y)
        };
        let stack_start = if flow.fill_reverse { extent - stack_offset - at - stack_size } else { at + stack_offset };
        let grid_start = lane_wm::physical_start(map, axis, start, grid_size, p.extent);
        let stack_start = lane_wm::physical_start(map, 1 - axis, stack_start, stack_size, extent);
        let (x, y) = if track_x { (grid_start, stack_start) } else { (stack_start, grid_start) };
        frag.pos = Point::new(x + e.margin.left + dx, y + e.margin.top + dy);
        frag.grid_area_size = Some(makepad_web_types::Size::new(w, h));
        if let Some((_, items)) = &mut decorations {
            // Gap placement follows packing order. Visibility and collisions
            // use the actual margin boxes after self-alignment.
            let (across, along, grid_outer) = if track_x {
                (x + dx, y + dy, frag.size.width + e.margin.horizontal())
            } else {
                (y + dy, x + dx, frag.size.height + e.margin.vertical())
            };
            let outer = stacking_size(&frag, dim);
            let across = lane_wm::physical_start(map, axis, across, grid_outer, p.extent);
            let along = lane_wm::physical_start(map, 1-axis, along, outer, extent);
            let along = if flow.fill_reverse { extent - along - outer } else { along };
            items.push(crate::gap_rules::LaneItem {
                span, at: stack_offset + at, across: across..across + grid_outer, along: along..along + outer,
            });
        }
        inner.children.push(frag);
    }
    if let Some((style, items)) = decorations {
        let stack = stack_offset..stack_offset + lane_end;
        inner.gap_rules = crate::gap_rules::lanes(&g, &p, style, axis, reversed, stack, extent, gap,
            (0..items.len()).map(|k| &items[visual_order.get(k).copied().unwrap_or(k)]));
    }
    let stack = Positions {
        spacing: 0.0,
        start: vec![offset],
        end: vec![offset + lane_end],
        extent,
    };
    // Keep specified definite template sizes available to computed style on
    // both axes. Only the lane-axis tracks participate in item placement.
    let used_tracks = g.record_tracks(&mut inner);
    g.explicit[1 - axis] = 0..1;
    g.names[1 - axis].clear();

    let (x, y) = if track_x { (&p, &stack) } else { (&stack, &p) };
    if let Some(sources) = vertical_sources {
        let exported = inline.align(&g, &mut inner);
        let block_baselines = sources.export(&mut inner, &g, map, [&first, &last], flow.fill_reverse);
        crate::grid_wm::abspos(&mut inner, b, map, x, y, &g, padding, used_tracks);
        if let Some(info) = &mut inner.grid_abspos {
            info.inline = exported;
            info.block_baselines = block_baselines;
        }
        return inner;
    }
    let baseline = |i: usize, last: bool| {
        let f = &inner.children[i];
        let v = super::baseline::row_baseline(f, last);
        let clips = f.style.box_style.overflow_y != makepad_web_css::Overflow::Visible;
        f.pos.y + if clips { v.clamp(0.0, f.size.height) } else { v }
    };
    if (track_x && flow.fill_reverse) || (!track_x && flow.track_reverse) {
        std::mem::swap(&mut first, &mut last);
    }
    let mut first = first.into_iter().flatten();
    let last = last.into_iter().flatten();
    if let Some(lanes) = lane_items {
        let real = |i: usize, last| {
            let f = &inner.children[i];
            (f.style.inherited.writing_space().inline_is_y()
                || (if last { f.last_baseline } else { f.first_baseline }).is_some()).then(|| baseline(i, last))
        };
        inner.first_baseline = lane_baseline::natural(&lanes, flow.fill_reverse, false, |i| real(i, false))
            .or_else(|| first.map(|i| baseline(i, false)).reduce(f32::min));
        inner.last_baseline = lane_baseline::natural(&lanes, flow.fill_reverse, true, |i| real(i, true))
            .or_else(|| last.map(|i| baseline(i, true)).reduce(f32::max));
    } else {
        inner.first_baseline = first_participant.or_else(|| first.next()).map(|i| baseline(i, false));
        inner.last_baseline = last_participant.or_else(|| last.last()).map(|i| baseline(i, true));
    }
    let inline = inline.align(&g, &mut inner);
    grid_abspos(&mut inner, b, x, y, used_tracks, g.explicit, g.names, padding, inline);
    for abs in &mut inner.abs {
        if let Some(a) = &mut abs.static_align {
            let child = &abs.b.style.box_style;
            for (dim, factor, alignment) in [
                (0, &mut a.x, align_util::resolve_justify_self(child, bs)),
                (1, &mut a.y, align_util::resolve_align_self(child, bs)),
            ] {
                // An absolutely positioned item's default static position is
                // the flow-start edge, including on a reversed track axis.
                let auto = if dim == 0 { child.grid.justify_self == makepad_web_css::JustifySelf::Auto }
                    else { child.align_self == makepad_web_css::AlignSelf::Auto };
                let flow_start = auto && alignment.kw == SelfKw::Normal;
                if reversed[dim] && (flow_start || reverse::self_align(alignment, true, dim != axis).kw != alignment.kw) {
                    *factor = 1.0 - *factor;
                }
            }
        }
    }
    inner
}
