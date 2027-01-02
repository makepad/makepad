#![forbid(unsafe_code)]
//! Grid layout. Explicit templates are expanded before placement, then columns
//! are sized from intrinsic widths and rows from heights at the final widths.

use makepad_compact_str::CompactStr;
use crate::bfc::{
    box_edges, clamp, content_size, height_sensitive, min_max,
    ratio_box, ratio_w, Constraint, Ctx, Inner, WidthMode, EPS,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::grid_subgrid::{self as subgrid, RowValue, SharedAxes};
use crate::grid_place::{place, request, Item};
use crate::grid_size::{
    aligned_offsets, expand_bounded, gutter, implicit, intrinsic_column_sizes, positions,
    size_intrinsic, Align, Contribution, Maximum, Minimum, Positions, Track,
};
use crate::paintable::{Frag, PaintContent};
use makepad_web_css::{
    AlignContent, AlignItems, Direction, JustifyItems, LengthOrAuto, Overflow,
    MAX_GRID_LINE, MAX_GRID_TRACKS,
};
use makepad_web_types::{EdgeSizes, Point};
use std::ops::Range;

#[path = "grid_abspos.rs"]
mod abspos;
pub(super) use abspos::grid_abspos;
#[cfg(test)]
#[path = "grid_wave_a_tests.rs"]
mod wave_a_tests;
#[path = "grid_baseline.rs"]
pub(crate) mod baseline;
#[path = "grid_lanes.rs"]
pub(crate) mod lanes;
#[path = "grid_lane_layout.rs"]
pub(crate) mod lane_layout;

pub(crate) struct Grid<'a> {
    pub(crate) style: &'a makepad_web_css::ComputedStyle,
    pub(crate) rtl: bool,
    pub(crate) shared: SharedAxes,
    pub(crate) items: Vec<Item<'a>>,
    pub(crate) tracks: [Vec<Track>; 2],
    pub(crate) explicit: [Range<usize>; 2],
    pub(crate) names: [Vec<(CompactStr, usize)>; 2],
    pub(crate) explicit_names: [usize; 2],
    pub(crate) areas: [Vec<(CompactStr, Range<usize>)>; 2],
    pub(crate) gaps: [f32; 2],
    pub(crate) lane_axis: Option<usize>,
    /// Columns run along y: `grid_wm` lays this grid out (subgrids project
    /// their margins, borders and padding along the vertical axes).
    pub(crate) vertical: bool,
}

pub(crate) type UsedGridTracks = ((Vec<f32>, Vec<f32>), (Range<usize>, Range<usize>));

impl<'a> Grid<'a> {
    /// Snapshot logical geometry before grid-lanes substitutes its stacking axis
    /// for abspos. Existing CSSOM callers consume just the explicit portion.
    pub(crate) fn record_tracks(&self, inner: &mut Inner<'_>) -> UsedGridTracks {
        let sizes = |axis: usize| self.tracks[axis].iter().map(|t| t.base).collect::<Vec<_>>();
        let all = (sizes(0), sizes(1));
        let [cols, rows] = self.explicit.clone();
        inner.grid_tracks = Some(Box::new((all.0[cols.clone()].to_vec(), all.1[rows.clone()].to_vec())));
        (all, (cols, rows))
    }

    pub(crate) fn new_bounded(
        ctx: &mut Ctx,
        b: &'a BoxNode<'a>,
        width: Option<f32>,
        height: Option<f32>,
        w_bounds: (f32, f32),
        h_bounds: (f32, f32),
    ) -> Self {
        let s = &b.style.box_style;
        let shared = subgrid::current(b);
        let available = [width, height];
        let mut gaps = [
            s.limits.column_gap.resolve(width.unwrap_or(0.0)).max(0.0),
            s.limits.row_gap.resolve(height.unwrap_or(0.0)).max(0.0),
        ];
        let col_rnames = s.ext.as_ref().and_then(|e| e.grid_col_repeat_names.as_deref());
        let row_rnames = s.ext.as_ref().and_then(|e| e.grid_row_repeat_names.as_deref());
        let vertical = b.style.inherited.writing_space().inline_is_y();
        let axis = lanes::axis(s);
        let mut expand = |i: usize, entries: &[makepad_web_css::TrackEntry], (min, max), names| {
            if let Some(a) = &shared[i] {
                gaps[i] = a.gap;
                return (a.tracks.clone(), a.names.clone());
            }
            let intrinsic = if axis == Some(i) {
                lanes::measure_repeat(ctx, b, i, entries, available, (min, max), gaps[i])
            } else {
                None
            };
            expand_bounded(entries, available[i], min, max, gaps[i], names, intrinsic)
        };
        let (cols, mut col_names) = expand(0, &s.grid.grid_template_columns, w_bounds, col_rnames);
        let (rows, mut row_names) = expand(1, &s.grid.grid_template_rows, h_bounds, row_rnames);
        let template_len = [cols.len(), rows.len()];
        let mut tracks = [cols, rows];
        let auto = [&s.grid.grid_auto_columns, &s.grid.grid_auto_rows];
        // `grid-template-areas` sizes the explicit grid and names the lines of its areas.
        let explicit_names = [col_names.len(), row_names.len()];
        let mut areas = std::array::from_fn(|i| shared[i].as_ref().map_or_else(Vec::new, |a| a.areas.clone()));
        for a in &s.grid.grid_template_areas {
            for (i, start, end) in [(0, a.col_start, a.col_end), (1, a.row_start, a.row_end)] {
                let have = tracks[i].len();
                let target = end.min(if shared[i].is_some() { have } else { MAX_GRID_LINE as usize });
                if start < target {
                    areas[i].push((a.name.as_str().into(), start..target));
                }
                if target > have {
                    tracks[i].extend((have..target).map(|k| implicit(auto[i], (k - template_len[i]) as isize, available[i])));
                }
            }
        }
        if let Some((area_rows, area_cols)) = s.ext.as_ref().and_then(|e| e.grid_areas_dims) {
            for (i, end) in [(0, area_cols), (1, area_rows)] {
                let have = tracks[i].len();
                let target = end.min(if shared[i].is_some() { have } else { MAX_GRID_LINE as usize });
                if target > have {
                    tracks[i].extend((have..target).map(|k| implicit(auto[i], (k - template_len[i]) as isize, available[i])));
                }
            }
        }
        for (axis, names) in [&mut col_names, &mut row_names].into_iter().enumerate() {
            for (name, span) in &areas[axis] {
                names.extend([(format_args!("{name}-start").into(), span.start), (format_args!("{name}-end").into(), span.end)]);
            }
        }
        let mut items: Vec<_> = b
            .children
            .iter()
            .filter(|n| !n.is_out_of_flow())
            .map(|node| {
                let cs = &node.style.box_style;
                Item {
                    node,
                    inline_baseline: crate::grid_place::inline_baseline_mode(cs, s),
                    content_baseline: baseline::content_mode(node, s, vertical),
                    request: [
                        request(&cs.grid.grid_column_start, &cs.grid.grid_column_end, tracks[0].len(), &col_names),
                        request(&cs.grid.grid_row_start, &cs.grid.grid_row_end, tracks[1].len(), &row_names),
                    ],
                    area: [0..0, 0..0],
                }
            })
            .collect();
        for (i, a) in shared.iter().enumerate() {
            if let Some(a) = a {
                for it in &mut items { subgrid::clamp_request(&mut it.request[i], a.tracks.len()); }
            }
        }
        items.sort_by_key(|it| it.node.style.box_style.pos.order);
        let mut explicit = [0..0, 0..0];
        for i in 0..2 {
            let first = items.iter().filter_map(|it| it.request[i].start).min().unwrap_or(0).min(0);
            let leading = (first.unsigned_abs() as usize).min(MAX_GRID_TRACKS - tracks[i].len());
            explicit[i] = leading..leading + tracks[i].len();
            tracks[i]
                .splice(0..0, (0..leading).map(|j| implicit(auto[i], j as isize - leading as isize, available[i])));
            for it in &mut items {
                if let Some(start) = it.request[i].start.as_mut() {
                    *start = (*start + leading as i32).clamp(0, MAX_GRID_TRACKS as i32 - 1);
                    it.request[i].count = it.request[i].count.min(MAX_GRID_TRACKS - *start as usize);
                }
            }
        }
        let lane_axis = axis.filter(|&i| {
            vertical || lanes::prepare_tracks(ctx, &mut tracks[i], auto[i], i, available, gaps[i], &items)
        });
        let counts = [tracks[0].len(), tracks[1].len()];
        let mut extent = if let Some(axis) = lane_axis {
            lanes::initial_areas(&mut items, axis, counts)
        } else {
            place(&mut items, counts, s.grid.grid_auto_flow)
        };
        for i in 0..2 {
            if let Some(a) = &shared[i] {
                extent[i] = a.tracks.len();
                for it in &mut items { it.area[i] = subgrid::clip(it.area[i].clone(), extent[i]); }
                continue;
            }
            let explicit_end = tracks[i].len();
            let template_end = explicit[i].start + template_len[i];
            tracks[i].extend(
                (explicit_end..extent[i]).map(|k| implicit(auto[i], (k - template_end) as isize, available[i])),
            );
            let mut used = vec![0i32; tracks[i].len() + 1];
            let mut auto_spans = 0;
            for it in &items {
                if lane_axis == Some(i) && it.request[i].start.is_none() {
                    auto_spans += it.request[i].count;
                    continue;
                }
                used[it.area[i].start] += 1;
                used[it.area[i].end] -= 1;
            }
            let mut active = 0;
            let reverse = lane_axis == Some(i) && s.ext.as_ref()
                .and_then(|e| e.extra(makepad_web_css::PropId::GridLanesDirection))
                .is_some_and(|css| css.split_ascii_whitespace().any(|w| w == "track-reverse"));
            let count = tracks[i].len();
            for (j, t) in tracks[i].iter_mut().enumerate() {
                active += used[j];
                // Hypothetical auto-placement starts at the packing origin.
                // Definite items do not advance its cursor, even when they overlap.
                let auto_occupied = (if reverse { count - j - 1 } else { j }) < auto_spans;
                t.collapsed = t.auto_fit && active == 0 && !auto_occupied;
                if t.collapsed {
                    t.base = 0.0;
                    t.limit = 0.0;
                }
            }
        }
        Self { style: &b.style, rtl: b.style.inherited.direction == Direction::Rtl, shared, items, tracks, explicit, explicit_names, areas, names: [col_names, row_names], gaps, lane_axis, vertical }
    }
}

pub(crate) fn scrolls_axis(ov: Overflow) -> bool {
    matches!(ov, Overflow::Hidden | Overflow::Scroll | Overflow::Auto)
}

/// True for replaced boxes whose `normal` self-alignment behaves as `start`
/// rather than `stretch` (CSS Align 3 §6.1). Form widgets like `<button>`,
/// `<input>`, and `<select>` stretch under `normal` alignment.
pub(crate) fn non_stretch_replaced(node: &BoxNode<'_>) -> bool {
    matches!(&node.kind, BoxKind::Replaced(r) if !matches!(r.content, PaintContent::Form(_)))
}

/// Returns `Some(false)` for `first baseline`, `Some(true)` for `last baseline`,
/// or `None` when the item does not participate in row baseline alignment.
/// `content` is the `align-content` baseline of an item with horizontal lines.
fn row_baseline_mode(
    node: &BoxNode<'_>,
    content: Option<bool>,
    rows: &[Track],
    container: &makepad_web_css::BoxStyle,
    e: &crate::sizing::BoxEdges,
) -> Option<bool> {
    let s = &node.style.box_style;
    let own = match crate::align_util::resolve_align_self(s, container).kw {
        crate::align_util::SelfKw::FirstBaseline => Some(false),
        crate::align_util::SelfKw::LastBaseline => Some(true),
        _ => None,
    };
    let is_last = own.or(content)?;
    if e.auto[0] || e.auto[2] {
        return None;
    }
    let pct_h = s.height.has_percent() || s.limits.min_height.has_percent() || s.limits.max_height.has_percent();
    // The first line of horizontal text has a natural baseline independent
    // of the box's percentage block size. A synthesized under-edge does not,
    // and a content shim would change the box being measured.
    let independent_first = own.is_some() && pct_h && !is_last && !node.style.inherited.writing_space().inline_is_y()
        && node.inline_content && node.inline.iter().any(|item|
            matches!(item, crate::box_tree::InlineItem::Text { text, .. } if !text.trim().is_empty()));
    if pct_h && !independent_first
        && rows.iter()
            .any(|t| t.min != Minimum::Fixed || t.max != Maximum::Fixed)
    {
        return None;
    }
    Some(is_last)
}

pub(crate) use crate::grid_size::definite_row_span_height;

fn columns(
    ctx: &mut Ctx,
    g: &mut Grid<'_>,
    justify_items: JustifyItems,
    align_items: AlignItems,
    grid_h: Option<f32>,
    align_content: AlignContent,
) -> Vec<Contribution> {
    let mut values = subgrid::column_values(ctx, g, justify_items, align_items, grid_h, align_content, None);
    subgrid::record_values(g, 0, &values);
    size_intrinsic(&mut g.tracks[0], g.gaps[0], &mut values, 0);
    values
}

pub(crate) fn intrinsic_grid<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>) -> (f32, f32) {
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, 0.0);
    let (min_h, max_h) = min_max(&bs.limits.min_height, &bs.limits.max_height, None, e.pb_height(), bs.limits.box_sizing);
    let own_h = content_size(&bs.height, None, e.pb_height(), bs.limits.box_sizing).map(|h| clamp(h, min_h, max_h));
    intrinsic_grid_with_cb(ctx, b, own_h, None)
}

pub(crate) fn intrinsic_grid_with_cb<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    own_h: Option<f32>,
    cb_h: Option<f32>,
) -> (f32, f32) {
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, 0.0);
    let w_bounds = min_max(&bs.limits.min_width, &bs.limits.max_width, None, e.pb_width(), bs.limits.box_sizing);
    let h_bounds = min_max(&bs.limits.min_height, &bs.limits.max_height, cb_h, e.pb_height(), bs.limits.box_sizing);
    intrinsic_grid_with_bounds(ctx, b, own_h, w_bounds, h_bounds)
}

/// Cached per height and bounds on the box (see [`crate::measure_cache`]).
pub(crate) fn intrinsic_grid_with_bounds<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    own_h: Option<f32>,
    w_bounds: (f32, f32),
    h_bounds: (f32, f32),
) -> (f32, f32) {
    use crate::measure_cache::{intrinsic_cached, IntrinsicKind};
    let args = [own_h, Some(w_bounds.0), Some(w_bounds.1), Some(h_bounds.0), Some(h_bounds.1)];
    intrinsic_cached(ctx, b, IntrinsicKind::GridBounds, args, |ctx| intrinsic_grid_uncached(ctx, b, own_h, w_bounds, h_bounds))
}

fn intrinsic_grid_uncached<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    own_h: Option<f32>,
    w_bounds: (f32, f32),
    h_bounds: (f32, f32),
) -> (f32, f32) {
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, 0.0);
    if let Some(width) = crate::sizing::contained_width(b) {
        return (width, width);
    }
    if crate::sizing::contained_by_tracks(b)[0] {
        return intrinsic_grid_uncached(ctx, &without_items(b), own_h, w_bounds, h_bounds);
    }
    let (mut min_w, mut max_w) = w_bounds;
    let (min_h, max_h) = h_bounds;
    // Transfer block-axis bounds through `aspect-ratio` so auto-repeat counts see them.
    if bs.width.is_auto() {
        if let Some(r) = bs.limits.aspect_ratio.effective(None) {
            let rbox = ratio_box(bs);
            if let Some(h) = own_h {
                let tw = ratio_w(h, r, e.pb_width(), e.pb_height(), rbox);
                min_w = min_w.max(tw);
                max_w = max_w.min(tw).max(min_w);
            } else {
                if min_h > 0.0 {
                    min_w = min_w.max(ratio_w(min_h, r, e.pb_width(), e.pb_height(), rbox));
                }
                if max_h.is_finite() {
                    max_w = max_w.min(ratio_w(max_h, r, e.pb_width(), e.pb_height(), rbox)).max(min_w);
                }
            }
        }
    }
    if let Some(m) = crate::grid_wm::vertical_grid(b) {
        return crate::grid_wm::intrinsic_widths(ctx, b, m, own_h, (min_w, max_w), (min_h, max_h));
    }
    let mut g = Grid::new_bounded(ctx, b, None, own_h, (min_w, max_w), (min_h, max_h));
    if let Some(p) = g.shared[0].as_ref().and_then(|a| a.positions.as_ref()) {
        return (p.extent, p.extent);
    }
    if g.lane_axis == Some(1) {
        return lane_layout::intrinsic_stacking_widths(ctx, b, &mut g, own_h, h_bounds);
    }
    let mut values = subgrid::column_values(ctx, &g, bs.grid.justify_items, bs.align_items, own_h, bs.align_content, None);
    let needs_rows = g.lane_axis.is_none() && g.shared[0].is_none() && g.tracks[1].iter().any(|t| !crate::grid_size::fixed_breadth(t))
        && g.items.iter().any(|it| it.node.style.inherited.writing_space().inline_is_y());
    if !needs_rows { return intrinsic_column_sizes(&mut g.tracks[0], g.gaps[0], &mut values); }
    let widths = intrinsic_column_sizes(&mut g.tracks[0].clone(), g.gaps[0], &mut values);
    let rows = g.tracks[1].clone();
    let gap = g.gaps[1];
    let (ac, safe) = crate::align_util::grid_content_align(crate::align_util::align_content(bs), g.rtl, false);
    let mut resolve = |width: f32, maximum: bool| {
        g.tracks[1].clone_from(&rows);
        g.gaps[1] = gap;
        let mut tracks = g.tracks[0].clone();
        let mut first = values.clone();
        size_intrinsic(&mut tracks, g.gaps[0], &mut first, if maximum { 2 } else { 1 });
        let x = positions(&mut tracks, g.gaps[0], Some(width), 0.0, f32::INFINITY, Align::Start, false, &first);
        let y = layout_rows(ctx, bs, &mut g, &x, own_h, min_h, max_h, ac, safe, true).0;
        let mut resolved = subgrid::column_values(ctx, &g, bs.grid.justify_items, bs.align_items, own_h, bs.align_content, Some(&y));
        if contributions_changed(&values, &resolved) { intrinsic_column_sizes(&mut g.tracks[0].clone(), g.gaps[0], &mut resolved) } else { widths }
    };
    let lo = resolve(widths.0, false);
    let hi = if (widths.1 - widths.0).abs() <= EPS { lo } else { resolve(widths.1, true) };
    (lo.0, hi.1.max(lo.0))
}

fn contributions_changed(a: &[Contribution], b: &[Contribution]) -> bool {
    a.len() != b.len() || a.iter().zip(b).any(|(a, b)| a.span != b.span
        || (a.min - b.min).abs() > EPS || (a.max - b.max).abs() > EPS || (a.auto_min - b.auto_min).abs() > EPS)
}

pub(crate) fn margin_offset(space: f32, auto_start: bool, auto_end: bool, align: Align, safe: bool, safe_start_is_end: bool) -> f32 {
    if auto_start || auto_end {
        let room = space.max(0.0);
        if !auto_start {
            0.0
        } else if auto_end {
            room / 2.0
        } else {
            room
        }
    } else if safe && space < 0.0 {
        if safe_start_is_end { space } else { 0.0 }
    } else {
        aligned_offsets(align, space, 1, false).0
    }
}

fn reset_tracks(tracks: &mut [Track], avail: Option<f32>) {
    for t in tracks {
        let collapsed = t.collapsed;
        *t = Track::new(&t.spec, avail, t.auto_fit);
        t.collapsed = collapsed;
        if collapsed {
            t.base = 0.0;
            t.limit = 0.0;
        }
    }
}

/// Pass 2 is expected to lay a stretched or percentage-height item out again at its row
/// height, whatever its first fragment: then row sizing needs only its measurement. A
/// wrong guess costs one more layout in Pass 2, never a different result.
fn relayout_expected(node: &BoxNode<'_>, bs: &makepad_web_css::BoxStyle, c: &Constraint, e: &crate::sizing::BoxEdges) -> bool {
    let s = &node.style.box_style;
    if [&s.height, &s.limits.min_height, &s.limits.max_height].iter().any(|v| v.has_percent() || matches!(v, LengthOrAuto::Stretch(_))) {
        return true;
    }
    let align = s.align_self.resolve(bs.align_items);
    let ratio = s.limits.aspect_ratio.effective(None).is_some();
    let fit_width = matches!(c.width, WidthMode::FitContent) && s.width.is_auto();
    let normal_height = !non_stretch_replaced(node) && (!ratio || fit_width);
    (align == AlignItems::Stretch || (normal_height && align == AlignItems::Normal))
        && matches!(s.height, LengthOrAuto::Auto) && !e.auto[0] && !e.auto[2]
        && !ratio && s.fx.container_type != makepad_web_css::ContainerType::Size && height_sensitive(node)
}

/// The row baseline an item shares through `align-content`: its block axis is y.
fn row_content(it: &Item<'_>) -> Option<bool> {
    it.content_baseline.filter(|_| !baseline::is_vertical(it.node))
}

/// A row-sizing fragment with the constraint it was laid out under. `true` marks a
/// measurement only: no children, to be laid out again before it is placed.
type RowFrag<'a> = (Constraint, Frag<'a>, bool);

/// Sizes the rows from the items laid out at the column sizes `x`. With `discard` the
/// caller keeps no fragments, so every item that is not a subgrid is only measured.
#[allow(clippy::too_many_arguments)]
fn layout_rows<'a>(
    ctx: &mut Ctx,
    bs: &makepad_web_css::BoxStyle,
    g: &mut Grid<'a>,
    x: &Positions,
    height: Option<f32>,
    min_h: f32,
    max_h: f32,
    ac: Align,
    ac_safe: bool,
    discard: bool,
) -> (Positions, Vec<RowFrag<'a>>, Vec<Option<bool>>, Vec<f32>, Vec<f32>) {
    let mut fragments: Vec<RowFrag<'a>> = Vec::with_capacity(g.items.len());
    let mut heights = Vec::with_capacity(g.items.len());
    let mut first_bl = vec![0.0f32; g.tracks[1].len()];
    let mut last_bl = vec![0.0f32; g.tracks[1].len()];
    let mut bl_modes: Vec<Option<bool>> = Vec::with_capacity(g.items.len());
    for it in &g.items {
        let s = &it.node.style.box_style;
        let w = x.size(&it.area[0]);
        let e = subgrid::item_edges(&g, it.node, w);
        let no_normal_stretch = non_stretch_replaced(it.node);
        let justify = s.grid.justify_self.resolve(bs.grid.justify_items);
        let ratio = s.limits.aspect_ratio.effective(None).is_some();
        let def_row_h = definite_row_span_height(g, &it.area[1], height, bs.align_content);
        // A percentage in an intrinsically sized row is indefinite while sizing that row.
        let has_definite_h = content_size(&s.height, def_row_h.filter(|_| !s.height.has_percent()
            || g.tracks[1][it.area[1].clone()].iter().all(crate::grid_size::fixed_breadth)), e.pb_height(), s.limits.box_sizing).is_some();
        let vertical_stretch = s.align_self.resolve(bs.align_items) == AlignItems::Stretch && !e.auto[0] && !e.auto[2];
        let normal_width = !no_normal_stretch && !(ratio && (vertical_stretch || has_definite_h));
        let width_mode = if (justify == JustifyItems::Stretch || (normal_width && justify == JustifyItems::Normal))
            && matches!(s.width, LengthOrAuto::Auto)
            && !e.auto[3]
            && !e.auto[1]
        {
            let pb = e.pb_width();
            let (lo, hi) = crate::sizing_l4::stretch_min_max(&s.limits.min_width, &s.limits.max_width, Some(w), e.margin.horizontal(), pb, s.limits.box_sizing);
            WidthMode::Forced(clamp(w - e.margin.horizontal() - pb, lo, hi) + pb)
        } else {
            WidthMode::FitContent
        };
        let c = Constraint { cb_width: w, cb_height: None, width: width_mode, forced_height: None, independent: true };
        let mode = row_baseline_mode(it.node, row_content(it), &g.tracks[1][it.area[1].clone()], bs, &e);
        let measured = crate::measure_cache::enabled()
            && !subgrid::is_subgrid(it.node)
            && (discard || relayout_expected(it.node, bs, &c, &e));
        let (f, nested) = if measured {
            (subgrid::measure_item(ctx, g, it.node, &c, mode.is_some()), None)
        } else {
            subgrid::layout_item(ctx, g, it, &it.area, [Some(x), None], &c, None)
        };
        let h = f.size.height + f.margin.vertical();
        let outer_pb_h = e.pb_height() + e.margin.vertical();
        let is_form = matches!(&it.node.kind, BoxKind::Replaced(r) if matches!(r.content, PaintContent::Form(_)));
        let y_scrolls = !is_form && scrolls_axis(s.overflow_y);
        let definite_h = content_size(&s.height, None, e.pb_height(), s.limits.box_sizing).is_some();
        let mode = mode.filter(|_| nested.is_none());
        let (min, max) = if s.height.is_auto() && crate::grid_wm::has_vertical_lines(it.node) {
            let outer = outer_pb_h;
            let (lo, hi) = min_max(&s.limits.min_height, &s.limits.max_height, None, e.pb_height(), s.limits.box_sizing);
            crate::writing_flex_pos::VerticalItem::measure(ctx, it.node, &e, None, f32::INFINITY, None)
                .map_or((h, h), |v| {
                    let min = clamp(v.min_inline, lo, hi) + outer;
                    // During row sizing the orthogonal item's auto inline size
                    // depends on this track. Use its intrinsic minimum until
                    // its synthesized baseline can be measured in the final area.
                    let max = if mode.is_some() && matches!(width_mode, WidthMode::Forced(_)) {
                        min
                    } else { clamp(v.max_inline, lo, hi) + outer };
                    (min, max)
                })
        } else { (h, h) };
        let auto_min_h = if definite_h {
            h
        } else if s.limits.min_height.is_auto() {
            if y_scrolls { outer_pb_h } else { min }
        } else if let Some(mh) = content_size(&s.limits.min_height, None, e.pb_height(), s.limits.box_sizing) {
            mh + outer_pb_h
        } else if matches!(s.limits.min_height, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_)) {
            h
        } else {
            outer_pb_h
        };
        let is_auto_min_h = s.limits.min_height.is_auto() && !y_scrolls && (s.height.is_auto() || s.height.has_percent());
        let value = Contribution {
            span: it.area[1].clone(),
            auto_min: auto_min_h,
            outer_pb: outer_pb_h,
            is_auto_min: is_auto_min_h,
            min,
            max,
        };
        bl_modes.push(mode);
        if let Some(rows) = nested { heights.extend(rows); }
        else { heights.push(RowValue::new(value, mode, &f)); }
        fragments.push((c, f, measured));
    }
    let mut heights = subgrid::baseline_values(g, 1, heights, &mut first_bl, &mut last_bl);
    if let Some(y) = g.shared[1].as_ref().and_then(|a| a.positions.clone()) {
        return (y, fragments, bl_modes, first_bl, last_bl);
    }
    size_intrinsic(&mut g.tracks[1], g.gaps[1], &mut heights, 0);
    let mut y = positions(&mut g.tracks[1], g.gaps[1], height, min_h, max_h, ac, ac_safe, &heights);
    // Grid 1 §7.2.1: when container block size is indefinite and row tracks or row-gap
    // contain percentages, resolve them against the Pass-1 container height in a 2nd pass.
    if height.is_none() && (g.tracks[1].iter().any(|t| t.has_percent) || bs.limits.row_gap.resolve_opt(None).is_none()) {
        let resolved_h = y.extent;
        g.gaps[1] = bs.limits.row_gap.resolve(resolved_h).max(0.0);
        reset_tracks(&mut g.tracks[1], Some(resolved_h));
        size_intrinsic(&mut g.tracks[1], g.gaps[1], &mut heights, 0);
        y = positions(&mut g.tracks[1], g.gaps[1], Some(resolved_h), min_h, max_h, ac, ac_safe, &heights);
    }
    (y, fragments, bl_modes, first_bl, last_bl)
}

/// A view of the grid container alone, to size its tracks as if it were empty.
fn without_items<'a>(b: &BoxNode<'a>) -> BoxNode<'a> {
    BoxNode::new(BoxKind::Grid, b.style.clone(), None, b.order, false)
}

pub(crate) fn layout_grid<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    width: f32,
    height: Option<f32>,
    min_h: f32,
    max_h: f32,
    padding: EdgeSizes,
) -> Inner<'a> {
    layout_grid_probe(ctx, b, width, height, min_h, max_h, padding, false)
}

/// [`layout_grid`]; with `measure_only` the caller reads only the content height, so the
/// rows are sized from item measurements and the items are not laid out at their final
/// areas: no children, tracks or baselines come back.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_grid_probe<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    width: f32,
    height: Option<f32>,
    min_h: f32,
    max_h: f32,
    padding: EdgeSizes,
    measure_only: bool,
) -> Inner<'a> {
    let bs = &b.style.box_style;
    let rtl = b.style.inherited.direction == Direction::Rtl;
    if let Some(m) = crate::grid_wm::vertical_grid(b) {
        return crate::grid_wm::layout(ctx, b, m, width, height, min_h, max_h, padding);
    }
    let empty_height = (height.is_none() && crate::sizing::contained_by_tracks(b)[1])
        .then(|| layout_grid_probe(ctx, &without_items(b), width, None, min_h, max_h, padding, true).height);
    // Size containment fixes the percentage basis before items contribute to rows.
    let height = height.or(empty_height);
    let mut g = Grid::new_bounded(ctx, b, Some(width), height, (0.0, f32::INFINITY), (min_h, max_h));
    if let Some(axis) = g.lane_axis {
        let mut inner = lane_layout::layout(ctx, b, g, axis, width, height, min_h, max_h, padding);
        if let Some(h) = empty_height {
            (inner.height, inner.content_min_height) = (h, h);
        }
        return inner;
    }
    let had_non_fixed_row =
        g.tracks[1].iter().any(|t| !crate::grid_size::fixed_breadth(t));
    let col_values = if g.shared[0].as_ref().is_none_or(|a| a.positions.is_none()) { columns(ctx, &mut g, bs.grid.justify_items, bs.align_items, height, bs.align_content) } else { Vec::new() };
    let (jc, jc_safe) = crate::align_util::grid_content_align(crate::align_util::justify_content(bs), rtl, true);
    let (ac, ac_safe) = crate::align_util::grid_content_align(crate::align_util::align_content(bs), rtl, false);
    let mut x = g.shared[0].as_ref().and_then(|a| a.positions.clone()).unwrap_or_else(||
        positions(&mut g.tracks[0], g.gaps[0], Some(width), 0.0, f32::INFINITY, jc, jc_safe, &col_values));
    let (mut y, mut fragments, mut bl_modes, mut first_bl, mut last_bl) =
        layout_rows(ctx, bs, &mut g, &x, height, min_h, max_h, ac, ac_safe, measure_only);
    if g.shared[1].as_ref().is_some_and(|a| a.positions.is_none()) {
        // The parent is collecting row contributions. Its resolved rows will
        // supply the containing blocks for the final fragment pass.
        let mut inner = Inner::empty();
        inner.height = y.extent;
        return inner;
    }
    // Grid 2 §12.1 Step 3: if any item's inline contribution changed based on the
    // row sizes resolved in Step 2, re-resolve columns once and re-run row sizing.
    if had_non_fixed_row && g.shared[0].is_none() && !g.items.is_empty() {
        let mut col_values2 =
            subgrid::column_values(ctx, &g, bs.grid.justify_items, bs.align_items, height, bs.align_content, Some(&y));
        if contributions_changed(&col_values, &col_values2) {
            reset_tracks(&mut g.tracks[0], Some(width));
            size_intrinsic(&mut g.tracks[0], g.gaps[0], &mut col_values2, 0);
            x = positions(&mut g.tracks[0], g.gaps[0], Some(width), 0.0, f32::INFINITY, jc, jc_safe, &col_values2);
            if g.shared[1].is_none() {
                g.gaps[1] = bs.limits.row_gap.resolve(height.unwrap_or(0.0)).max(0.0);
                reset_tracks(&mut g.tracks[1], height);
            }
            (y, fragments, bl_modes, first_bl, last_bl) =
                layout_rows(ctx, bs, &mut g, &x, height, min_h, max_h, ac, ac_safe, measure_only);
        }
    }
    let mut inner = Inner::empty();
    inner.height = y.extent;
    inner.content_min_height = g.tracks[1].iter().filter(|t| !t.collapsed).map(|t| t.base).sum::<f32>()
        + gutter(&g.tracks[1], g.gaps[1]);
    inner.collapse_through = false;
    if let Some(h) = empty_height {
        (inner.height, inner.content_min_height) = (h, h);
    }
    if measure_only {
        return inner;
    }
    // Re-lay out items that need the final row height (percentages, stretching, aspect-ratio)
    // and refresh row baselines from the final fragments before positioning.
    let mut inline = subgrid::InlineGroups::default();
    let mut final_frags: Vec<(Frag<'a>, Option<bool>, bool)> = Vec::with_capacity(g.items.len());
    let inherited_groups = (&first_bl[..], &last_bl[..]);
    let [mut final_first, mut final_last] = subgrid::final_row_groups(&g, &first_bl, &last_bl);
    for ((it, (mut c, mut f, measured)), &mode) in g.items.iter().zip(fragments).zip(&bl_modes) {
        let first = c;
        let s = &it.node.style.box_style;
        let w = c.cb_width;
        let h = y.size(&it.area[1]);
        let e = subgrid::item_edges(&g, it.node, w);
        let align = s.align_self.resolve(bs.align_items);
        c.cb_height = Some(h);
        let replaced = matches!(it.node.kind, BoxKind::Replaced(_));
        let no_normal_stretch = non_stretch_replaced(it.node);
        let ratio = s.limits.aspect_ratio.effective(None).is_some();
        let fit_width = matches!(c.width, WidthMode::FitContent) && s.width.is_auto();
        let normal_height = !no_normal_stretch && (!ratio || fit_width);
        let stretch = (align == AlignItems::Stretch || (normal_height && align == AlignItems::Normal))
            && matches!(s.height, LengthOrAuto::Auto)
            && !e.auto[0]
            && !e.auto[2];
        if stretch {
            let pb = e.pb_height();
            let (lo, hi) = crate::sizing_l4::stretch_min_max(&s.limits.min_height, &s.limits.max_height, Some(h), e.margin.vertical(), pb, s.limits.box_sizing);
            c.forced_height = Some(clamp(h - e.margin.vertical() - pb, lo, hi) + pb);
        }
        let width_from_height = fit_width && (ratio || replaced);
        if crate::grid_wm::has_vertical_lines(it.node) {
            f = subgrid::layout_item(ctx, &g, it, &it.area, [Some(&x), Some(&y)], &c, Some(inherited_groups)).0;
        } else if subgrid::template(it.node, subgrid::ortho::child_axis(&g, it.node, 1)).is_some() || s.height.has_percent()
            || s.limits.min_height.has_percent()
            || s.limits.max_height.has_percent()
            || [&s.height, &s.limits.min_height, &s.limits.max_height].iter().any(|v| matches!(v, LengthOrAuto::Stretch(_)))
            || c.forced_height.is_some_and(|want| {
                width_from_height
                    || !matches!(crate::align_util::align_content(s).kw, crate::align_util::ContentKw::Normal | crate::align_util::ContentKw::Stretch)
                    || (((f.size.height - want).abs() > EPS || (!f.definite_height && it.node.worklet.is_none())) && height_sensitive(it.node))
            })
        {
            f = subgrid::layout_item(ctx, &g, it, &it.area, [Some(&x), Some(&y)], &c, Some(inherited_groups)).0;
        } else {
            if measured {
                // Row sizing guessed this item would be laid out again: lay it out as measured.
                f = subgrid::layout_item(ctx, &g, it, &it.area, [Some(&x), None], &first, None).0;
            }
            if let Some(want) = c.forced_height {
                f.size.height = want;
                f.definite_height = true;
                if s.is_scroll_container() {
                    f.first_baseline = f.first_baseline.map(|v| v.clamp(0.0, want));
                    f.last_baseline = f.last_baseline.map(|v| v.clamp(0.0, want));
                }
            }
        }
        match mode {
            Some(false) => {
                let r = it.area[1].start;
                final_first[r] = final_first[r].max(e.margin.top + crate::grid::baseline::row_baseline(&f, false));
            }
            Some(true) => {
                let r = it.area[1].end - 1;
                final_last[r] = final_last[r].max(e.margin.bottom + (f.size.height - crate::grid::baseline::row_baseline(&f, true)));
            }
            None => {}
        }
        let content = it.content_baseline.filter(|_| baseline::is_vertical(it.node))
            .map(|_| s.width.is_auto() && matches!(c.width, WidthMode::FitContent));
        let end = inline.collect(ctx, &g, it, &it.area[0], &e, content, final_frags.len(), &mut f);
        final_frags.push((f, end, !stretch && s.height.is_auto()));
    }
    let first_bl = final_first;
    let last_bl = final_last;
    let first_row = g.items.iter().map(|it| it.area[1].start).min();
    let last_row = g.items.iter().map(|it| it.area[1].end - 1).max();
    let mut first_part_col = usize::MAX;
    let mut first_part_bl: Option<f32> = None;
    let mut first_any_col = usize::MAX;
    let mut first_any_bl: Option<f32> = None;
    let mut last_part_col = 0usize;
    let mut last_part_bl: Option<f32> = None;
    let mut last_any_col = 0usize;
    let mut last_any_bl: Option<f32> = None;
    for ((it, (mut f, inline_end, grows)), &mode) in g.items.iter().zip(final_frags).zip(&bl_modes) {
        let s = &it.node.style.box_style;
        let w = x.size(&it.area[0]);
        let h = y.size(&it.area[1]);
        let e = subgrid::item_edges(&g, it.node, w);
        let map = crate::grid_wm::GridCoordMap::of(&b.style);
        let item_ws = it.node.style.inherited.writing_space();
        let (ix, safe_x, safe_x_end) = lane_layout::lane_wm::alignment(map, item_ws, crate::align_util::resolve_justify_self(s, bs), 0);
        let (iy, safe_y, _) = lane_layout::lane_wm::alignment(map, item_ws, crate::align_util::resolve_align_self(s, bs), 1);
        if let Some(last) = mode.filter(|_| row_content(it).is_some()) {
            let shim = if last {
                last_bl[it.area[1].end - 1] - e.margin.bottom - (f.size.height - baseline::row_baseline(&f, true))
            } else {
                first_bl[it.area[1].start] - e.margin.top - baseline::row_baseline(&f, false)
            };
            if shim > 0.0 { baseline::pad(&mut f, shim, false, last, grows); }
        }
        // A content-baseline item has moved its contents; its box aligns as usual.
        let moves = mode.filter(|_| row_content(it).is_none());
        let free = w - f.size.width - e.margin.horizontal();
        let dx = if let Some(end) = inline_end {
            if end != rtl { free } else { 0.0 }
        } else { margin_offset(free, e.auto[3], e.auto[1], ix, safe_x, safe_x_end) };
        let dy = match moves {
            Some(false) => first_bl[it.area[1].start] - e.margin.top - crate::grid::baseline::row_baseline(&f, false),
            Some(true) => {
                let desc = e.margin.bottom + (f.size.height - crate::grid::baseline::row_baseline(&f, true));
                let shim = (last_bl[it.area[1].end - 1] - desc).max(0.0);
                h - f.size.height - e.margin.vertical() - shim
            }
            None => margin_offset(h - f.size.height - e.margin.vertical(), e.auto[0], e.auto[2], iy, safe_y, false),
        };
        let track_x = if rtl { width - x.end[it.area[0].end - 1] } else { x.start[it.area[0].start] };
        f.pos = Point::new(track_x + e.margin.left + dx, y.start[it.area[1].start] + e.margin.top + dy);
        if Some(it.area[1].start) == first_row {
            let bl = f.pos.y + crate::grid::baseline::row_baseline(&f, false);
            if (mode == Some(false) || (mode == Some(true) && it.area[1].len() == 1))
                && it.area[0].start < first_part_col {
                first_part_col = it.area[0].start;
                first_part_bl = Some(bl);
            }
            if it.area[0].start < first_any_col {
                first_any_col = it.area[0].start;
                first_any_bl = Some(bl);
            }
        }
        if Some(it.area[1].end - 1) == last_row {
            let bl = f.pos.y + crate::grid::baseline::row_baseline(&f, true);
            if (mode == Some(true) || (mode == Some(false) && it.area[1].len() == 1))
                && it.area[0].end >= last_part_col {
                last_part_col = it.area[0].end;
                last_part_bl = Some(bl);
            }
            if it.area[0].end >= last_any_col {
                last_any_col = it.area[0].end;
                last_any_bl = Some(bl);
            }
        }
        f.grid_area_size = Some(makepad_web_types::Size::new(w, h));
        inner.children.push(f);
    }
    let inline = inline.align(&g, &mut inner);
    inner.gap_rules = crate::gap_rules::grid(&g, [&x, &y]);
    let used_tracks = g.record_tracks(&mut inner);
    grid_abspos(&mut inner, b, &x, &y, used_tracks, g.explicit, g.names, padding, inline);
    inner.first_baseline = first_part_bl.or(first_any_bl);
    inner.last_baseline = last_part_bl.or(last_any_bl);
    inner
}
