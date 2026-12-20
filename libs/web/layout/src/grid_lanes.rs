#![forbid(unsafe_code)]
//! Grid-lane track sizing (CSS Grid 3 §§3.1.1, 3.4). Automatic items can
//! contribute at multiple positions before their final tracks are known.

use super::{scrolls_axis, Grid, Item};
use crate::bfc::{box_edges, content_size, layout_box, resolve_width_value, Constraint, Ctx, WidthMode};
use crate::box_tree::BoxNode;
use crate::grid_size::{size_intrinsic, Contribution, Maximum, Minimum, RepeatSpace, Track};
use makepad_web_css::{GridLine, PropId, MAX_GRID_TRACKS};
use makepad_web_css::{BoxStyle, TrackBreadth, TrackEntry, TrackRepeat, TrackSize};
use std::collections::BTreeMap;

pub(crate) fn axis(s: &BoxStyle) -> Option<usize> {
    let ext = s.ext.as_ref()?;
    if !matches!(ext.display_css?, "grid-lanes" | "inline-grid-lanes" | "inline grid-lanes" | "run-in grid-lanes") {
        return None;
    }
    match ext.extra(PropId::GridLanesDirection).and_then(|s| s.split_ascii_whitespace().next()) {
        Some("column") => return Some(0),
        Some("row") => return Some(1),
        _ => {}
    }
    // A subgridded axis also has a template; its tracks are supplied by the
    // parent, so the style carries its line names separately.
    let cols = !s.grid.grid_template_columns.is_empty() || ext.extra(PropId::GridTemplateColumns).is_some();
    let rows = !s.grid.grid_template_rows.is_empty() || ext.extra(PropId::GridTemplateRows).is_some();
    Some(usize::from(!cols && rows))
}

/// Equal flexible columns in definite space need no virtual track sizing pass
/// when every item's minimum fits its span, wherever auto-placement puts it.
fn resolve_equal_flex(
    ctx: &mut Ctx, tracks: &mut [Track], items: &[Item<'_>], available: [Option<f32>; 2], gap: f32,
) -> bool {
    let (Some(width), Some(first)) = (available[0], tracks.first()) else { return false; };
    let Maximum::Flex(factor) = first.max else { return false; };
    if tracks.iter().any(|t| t.auto_fit || t.min != Minimum::Auto || t.max != Maximum::Flex(factor)) {
        return false;
    }
    let count = tracks.len() as f32;
    let space = (width - gap * (count - 1.0)).max(0.0);
    let breadth = factor * (space / (count * factor).max(1.0));
    for it in items {
        let span = it.request[0].count;
        let (c, _) = contribution(ctx, it.node, 0, available);
        let minimum = if span > 1 && c.is_auto_min { c.outer_pb } else { c.auto_min };
        if minimum > breadth * span as f32 + gap * (span - 1) as f32 {
            return false;
        }
    }
    for track in tracks {
        track.min = Minimum::Fixed;
        track.max = Maximum::Fixed;
        track.base = breadth;
        track.limit = breadth;
    }
    true
}

/// Resolve equal flexible columns ahead of placement when their item minima fit.
pub(crate) fn prepare_tracks(ctx: &mut Ctx, tracks: &mut [Track], _auto: &[TrackSize], axis: usize,
    available: [Option<f32>; 2], gap: f32, items: &[Item<'_>]) -> bool {
    let automatic = items.iter().any(|it| it.request[axis].start.is_none());
    if !automatic { return true; }
    // Preserve the definite, equal-flex path. In indefinite space the
    // max-content flex fraction instead comes from all virtual placements.
    if axis == 0 && available[0].is_some() && tracks.first().is_some_and(|t| t.max.is_flex())
        && tracks.iter().all(|t| t.min == Minimum::Auto && t.max == tracks[0].max)
        && items.iter().all(|it| it.request[axis].start.unwrap_or(0) as usize + it.request[axis].count <= tracks.len())
    {
        return resolve_equal_flex(ctx, tracks, items, available, gap);
    }
    true
}

fn definite_breadth(s: &TrackSize, available: Option<f32>) -> Option<f32> {
    let size = |b: &TrackBreadth| match b {
        TrackBreadth::Length(v) => v.resolve_opt(available),
        _ => None,
    };
    match s {
        TrackSize::Single(b) => size(b),
        TrackSize::MinMax(min, max) => match (size(min), size(max)) {
            (Some(min), Some(max)) => Some(min.max(max)),
            (min, max) => max.or(min),
        },
        TrackSize::FitContent(_) => None,
    }
}

/// Ignore definite starts in the hypothetical grid, retaining the item span.
/// With no explicit tracks yet, named lines cannot determine that span.
fn item_span(s: &BoxStyle, axis: usize) -> usize {
    let (start, end) = if axis == 0 {
        (&s.grid.grid_column_start, &s.grid.grid_column_end)
    } else {
        (&s.grid.grid_row_start, &s.grid.grid_row_end)
    };
    let span = match (start, end) {
        // Placement conflict handling removes the end span first. Without
        // a definite anchor, a span to a named line becomes a single track.
        (GridLine::Span(n), _) => usize::from(*n),
        (GridLine::SpanNamed(..), _) => 1,
        (_, GridLine::Span(n)) => usize::from(*n),
        (GridLine::Line(a), GridLine::Line(b)) if a.signum() == b.signum() => a.abs_diff(*b) as usize,
        _ => 1,
    };
    span.clamp(1, MAX_GRID_TRACKS)
}

pub(crate) fn contribution(
    ctx: &mut Ctx, node: &BoxNode<'_>, axis: usize, available: [Option<f32>; 2],
) -> (Contribution, [f32; 2]) {
    let s = &node.style.box_style;
    let e = box_edges(&node.style, if axis == 1 { available[0].unwrap_or(0.0) } else { 0.0 });
    let mut baselines = [0.0; 2];
    let (min, max, pb, margin, size, min_size, overflow) = if axis == 0 {
        let (lo, hi) = crate::grid_wm::orthogonal_width(ctx, node, available[1], None).map_or_else(
            || crate::sizing::outer_intrinsic_widths_with_height(ctx, node, available[1], None), |w| (w, w));
        (lo, hi, e.pb_width(), e.margin.horizontal(), &s.width, &s.limits.min_width, s.overflow_x)
    } else {
        let w = available[0].unwrap_or_else(|| crate::bfc::outer_intrinsic_widths(ctx, node).1);
        let mut c = Constraint { cb_width: w, cb_height: None, width: WidthMode::FitContent, forced_height: None, independent: true };
        let vertical = crate::grid_wm::fit_vertical_lines(ctx, node, &mut c);
        let f = layout_box(ctx, node, &c);
        baselines = [e.margin.top + crate::grid::baseline::row_baseline(&f, false),
            e.margin.bottom + f.size.height - crate::grid::baseline::row_baseline(&f, true)];
        let h = f.size.height + e.margin.vertical();
        let (min, max) = match vertical.filter(|_| s.height.is_auto()) {
            Some(v) => {
                let (lo, hi) = crate::bfc::min_max(&s.limits.min_height, &s.limits.max_height, None, e.pb_height(), s.limits.box_sizing);
                let outer = e.pb_height() + e.margin.vertical();
                (crate::bfc::clamp(v.min_inline, lo, hi) + outer, crate::bfc::clamp(v.max_inline, lo, hi) + outer)
            }
            None => (h, h),
        };
        (min, max, e.pb_height(), e.margin.vertical(), &s.height, &s.limits.min_height, s.overflow_y)
    };
    let outer_pb = pb + margin;
    let auto = min_size.is_auto() && !scrolls_axis(overflow);
    let definite = content_size(size, None, pb, s.limits.box_sizing).is_some()
        || matches!(size, makepad_web_css::LengthOrAuto::MinContent | makepad_web_css::LengthOrAuto::MaxContent);
    let auto_min = if auto || definite {
        min
    } else {
        let mut intr = || ((min - outer_pb).max(0.0), (max - outer_pb).max(0.0));
        resolve_width_value(min_size, None, f32::INFINITY, pb, margin, s.limits.box_sizing, &mut intr).unwrap_or(0.0) + outer_pb
    };
    (Contribution { span: 0..1, min, max, auto_min, outer_pb, is_auto_min: auto && !definite }, baselines)
}

fn collect_repeat_groups(
    ctx: &mut Ctx, container: &BoxNode<'_>, axis: usize, available: [Option<f32>; 2],
    max_span: usize, outer: f32, largest: &mut usize, groups: &mut Groups,
) -> bool {
    let vertical = container.style.inherited.writing_space().inline_is_y();
    let physical_axis = if vertical { 1 - axis } else { axis };
    let physical = if vertical { [available[1], available[0]] } else { available };
    let mut occupied = false;
    for n in container.children.iter().filter(|n| !n.is_out_of_flow()) {
        occupied = true;
        let s = &n.style.box_style;
        let span = item_span(s, axis).min(max_span);
        *largest = (*largest).max(span);
        let child_vertical = n.style.inherited.writing_space().inline_is_y();
        let child_axis = if child_vertical { 1 - physical_axis } else { physical_axis };
        if crate::grid_subgrid::template(n, child_axis).is_some() {
            let e = box_edges(&n.style, available[0].unwrap_or(0.0));
            let (edges, cross, pb) = if physical_axis == 0 {
                (e.margin.horizontal() + e.pb_width(), &s.height, e.pb_height())
            } else {
                (e.margin.vertical() + e.pb_height(), &s.width, e.pb_width())
            };
            let mut child_available = if child_vertical == vertical { available } else { [available[1], available[0]] };
            child_available[1 - child_axis] = content_size(cross, available[1 - axis], pb, s.limits.box_sizing)
                .or(available[1 - axis]);
            let outer = outer + edges;
            if !collect_repeat_groups(ctx, n, child_axis, child_available, span, outer, largest, groups) {
                group(groups, span, Contribution { span: 0..span, min: outer, max: outer,
                    auto_min: outer, outer_pb: outer, is_auto_min: false });
            }
        } else {
            let (mut value, _) = contribution(ctx, n, physical_axis, physical);
            value.add_outer(outer);
            group(groups, span, value);
        }
    }
    occupied
}

pub(crate) fn measure_repeat(
    ctx: &mut Ctx, b: &BoxNode<'_>, axis: usize, entries: &[TrackEntry],
    available: [Option<f32>; 2], bounds: (f32, f32), gap: f32,
) -> Option<RepeatSpace> {
    let definite = available[axis].or_else(|| {
        if bounds.1.is_finite() { Some(bounds.1.max(bounds.0)) }
        else { (bounds.0 > 0.0).then_some(bounds.0) }
    })?;
    let (entry, pattern) = entries.iter().enumerate().find_map(|(i, e)| match e {
        TrackEntry::Repeat(TrackRepeat::AutoFill | TrackRepeat::AutoFit, tracks) => Some((i, tracks)),
        _ => None,
    })?;
    if pattern.is_empty() || entries.iter().all(|e| match e {
        TrackEntry::Size(s) => definite_breadth(s, Some(definite)).is_some(),
        TrackEntry::Repeat(_, sizes) => sizes.iter().all(|s| definite_breadth(s, Some(definite)).is_some()),
        TrackEntry::LineNames(_) => true,
    }) {
        return None;
    }

    // One virtual item per span and minimum-size behavior. The hypothetical
    // item contributes those maxima at every possible starting track.
    let mut groups = BTreeMap::new();
    let mut largest = 1;
    collect_repeat_groups(ctx, b, axis, available, MAX_GRID_TRACKS, 0.0, &mut largest, &mut groups);

    // Include enough repetitions to see each possible phase of the largest
    // span, plus the non-repeating tracks on either side.
    let reps = 1 + (largest + pattern.len() - 2) / pattern.len();
    let mut tracks = Vec::new();
    let mut repeated = 0..0;
    for (i, e) in entries.iter().enumerate() {
        let (n, sizes) = match e {
            TrackEntry::Size(s) => (1, std::slice::from_ref(s)),
            TrackEntry::Repeat(TrackRepeat::Count(n), v) => (usize::from(*n), v.as_slice()),
            TrackEntry::Repeat(_, v) => (reps, v.as_slice()),
            TrackEntry::LineNames(_) => continue,
        };
        let start = tracks.len();
        let count = (n * sizes.len()).min(MAX_GRID_TRACKS - start);
        tracks.extend(sizes.iter().cycle().take(count).map(|s| Track::new(s, Some(definite), false)));
        if i == entry { repeated = start..tracks.len(); }
    }
    let mut values = Vec::new();
    distribute(groups, &tracks, &mut values);
    size_intrinsic(&mut tracks, gap, &mut values, 0);
    let mut unit = vec![0.0f32; pattern.len()];
    let mut other = 0.0;
    for (i, t) in tracks.iter().enumerate() {
        let size = definite_breadth(&t.spec, Some(definite)).unwrap_or(t.limit.max(t.base));
        if repeated.contains(&i) {
            let slot = (i - repeated.start) % pattern.len();
            unit[slot] = unit[slot].max(size);
        } else {
            other += size + gap;
        }
    }
    let pitch = unit.iter().map(|size| size.max(1.0) + gap).sum::<f32>();
    Some(RepeatSpace { pitch, outside: other })
}

type Groups = BTreeMap<(usize, bool), Contribution>;

pub(crate) fn group(groups: &mut Groups, span: usize, value: Contribution) {
    groups.entry((span, value.is_auto_min)).and_modify(|v| {
        v.min = v.min.max(value.min);
        v.max = v.max.max(value.max);
        v.auto_min = v.auto_min.max(value.auto_min);
        v.outer_pb = v.outer_pb.max(value.outer_pb);
    }).or_insert(value);
}

pub(crate) fn distribute(groups: Groups, tracks: &[Track], result: &mut Vec<Contribution>) {
    let mut offset = 0;
    for run in tracks.split(|t| t.collapsed) {
        for (&(span, _), v) in groups.range(..=(run.len(), true)) {
            for start in offset..=offset + run.len() - span {
                result.push(Contribution { span: start..start + span, ..*v });
            }
        }
        offset += run.len() + 1;
    }
}

/// Before sizing, only definite positions and the largest auto span can extend
/// the grid axis. There are no implicit tracks in the stacking axis.
pub(crate) fn initial_areas(items: &mut [Item<'_>], axis: usize, mut extent: [usize; 2]) -> [usize; 2] {
    for it in items {
        let req = it.request[axis];
        let start = req.start.unwrap_or(0) as usize;
        it.area[axis] = start..start + req.count;
        it.area[1 - axis] = 0..1;
        extent[axis] = extent[axis].max(start + req.count);
    }
    extent[1 - axis] = extent[1 - axis].max(1);
    extent
}

/// Automatic items make a virtual contribution at every possible starting track.
pub(crate) fn collect_virtual_items(
    g: &Grid<'_>, axis: usize, items: impl IntoIterator<Item = Option<Contribution>>,
) -> Vec<Contribution> {
    let tracks = &g.tracks[axis];
    let mut groups = BTreeMap::new();
    let mut result = Vec::new();
    for (it, value) in g.items.iter().zip(items) {
        let Some(value) = value else { continue; };
        if it.request[axis].start.is_some() {
            result.push(value);
        } else {
            group(&mut groups, value.span.len(), value);
        }
    }
    distribute(groups, tracks, &mut result);
    result
}
