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
    let cols = !s.grid_template_columns.is_empty() || ext.extra(PropId::GridTemplateColumns).is_some();
    let rows = !s.grid_template_rows.is_empty() || ext.extra(PropId::GridTemplateRows).is_some();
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

/// An automatic item without a template or implicit track list uses the
/// implicit grid placement path. A definite placement establishes the lane count.
pub(crate) fn prepare_tracks(ctx: &mut Ctx, tracks: &mut [Track], auto: &[TrackSize], axis: usize,
    available: [Option<f32>; 2], gap: f32, items: &[Item<'_>]) -> bool {
    // A subgrid on the stacking axis requires the child's logical axes to
    // be mapped to the parent's before selecting a waterfall direction.
    if items.iter().any(|it| crate::grid_subgrid::template(it.node, 1-axis).is_some()
        && crate::grid_subgrid::template(it.node, axis).is_none()) { return false; }
    let automatic = items.iter().any(|it| it.request[axis].start.is_none());
    if !automatic { return true; }
    if tracks.is_empty() && auto.is_empty() { return false; }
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
        (&s.grid_column_start, &s.grid_column_end)
    } else {
        (&s.grid_row_start, &s.grid_row_end)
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
        (lo, hi, e.pb_width(), e.margin.horizontal(), &s.width, &s.min_width, s.overflow_x)
    } else {
        let w = available[0].unwrap_or_else(|| crate::bfc::outer_intrinsic_widths(ctx, node).1);
        let mut c = Constraint { cb_width: w, cb_height: None, width: WidthMode::FitContent, forced_height: None, independent: true };
        crate::grid_wm::fit_vertical_lines(ctx, node, &mut c);
        let f = layout_box(ctx, node, &c);
        baselines = [e.margin.top + f.first_baseline.unwrap_or(f.size.height),
            e.margin.bottom + f.size.height - f.last_baseline.unwrap_or(f.size.height)];
        let h = f.size.height + e.margin.vertical();
        (h, h, e.pb_height(), e.margin.vertical(), &s.height, &s.min_height, s.overflow_y)
    };
    let outer_pb = pb + margin;
    let auto = min_size.is_auto() && !scrolls_axis(overflow);
    let auto_min = if auto || content_size(size, None, pb, s.box_sizing).is_some() {
        min
    } else {
        let mut intr = || ((min - outer_pb).max(0.0), (max - outer_pb).max(0.0));
        resolve_width_value(min_size, None, f32::INFINITY, pb, margin, s.box_sizing, &mut intr).unwrap_or(0.0) + outer_pb
    };
    (Contribution { span: 0..1, min, max, auto_min, outer_pb, is_auto_min: auto }, baselines)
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
    for n in b.children.iter().filter(|n| !n.is_out_of_flow()) {
        let span = item_span(&n.style.box_style, axis);
        largest = largest.max(span);
        let (value, _) = contribution(ctx, n, axis, available);
        group(&mut groups, span, value);
    }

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
