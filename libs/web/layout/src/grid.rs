//! Grid layout. Explicit templates are expanded before placement, then columns
//! are sized from intrinsic widths and rows from heights at the final widths.

use crate::bfc::{
    box_edges, clamp, content_size, height_sensitive, min_max,
    ratio_box, ratio_w, Constraint, Ctx, Inner, WidthMode, EPS,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::grid_subgrid::{self as subgrid, RowValue, SharedAxes};
use crate::grid_place::{place, request, GridAbsInfo, Item};
use crate::grid_size::{
    aligned_offsets, expand_bounded, gutter, implicit, indefinite_size, positions,
    size_intrinsic, Align, Contribution, Maximum, Minimum, Positions, Track,
};
use crate::paintable::{AbsPending, Frag, PaintContent, StaticAlign};
use makepad_web_css::{
    AlignContent, AlignItems, Direction, JustifyItems, LengthOrAuto, Overflow,
    MAX_GRID_TRACKS,
};
use makepad_web_types::{EdgeSizes, FormControlKind, Point, Rect};
use std::ops::Range;

#[path = "grid_baseline.rs"]
pub(crate) mod baseline;
#[path = "grid_lanes.rs"]
pub(crate) mod lanes;
#[path = "grid_lane_layout.rs"]
mod lane_layout;

pub(crate) struct Grid<'a> {
    pub(crate) style: &'a makepad_web_css::ComputedStyle,
    pub(crate) rtl: bool,
    pub(crate) shared: SharedAxes,
    pub(crate) items: Vec<Item<'a>>,
    pub(crate) tracks: [Vec<Track>; 2],
    pub(crate) explicit: [Range<usize>; 2],
    pub(crate) names: [Vec<(String, usize)>; 2],
    pub(crate) explicit_names: [usize; 2],
    pub(crate) areas: [Vec<(String, Range<usize>)>; 2],
    pub(crate) gaps: [f32; 2],
    pub(crate) lane_axis: Option<usize>,
    /// Columns run along y: `grid_wm` lays this grid out (subgrids project
    /// their margins, borders and padding along the vertical axes).
    pub(crate) vertical: bool,
}

impl<'a> Grid<'a> {
    #[cfg(test)]
    fn new(b: &'a BoxNode<'a>, width: Option<f32>, height: Option<f32>) -> Self {
        let mut ctx = Ctx {
            measurer: &mut makepad_web_types::FixedTextMeasurer,
            viewport: makepad_web_types::Size::ZERO,
            in_line_clamp: false,
            fonts: Default::default(),
        };
        Self::new_bounded(&mut ctx, b, width, height, (0.0, f32::INFINITY), (0.0, f32::INFINITY))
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
            s.column_gap.resolve(width.unwrap_or(0.0)).max(0.0),
            s.row_gap.resolve(height.unwrap_or(0.0)).max(0.0),
        ];
        let col_rnames = s.ext.as_ref().and_then(|e| e.grid_col_repeat_names.as_deref());
        let row_rnames = s.ext.as_ref().and_then(|e| e.grid_row_repeat_names.as_deref());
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
        let (cols, mut col_names) = expand(0, &s.grid_template_columns, w_bounds, col_rnames);
        let (rows, mut row_names) = expand(1, &s.grid_template_rows, h_bounds, row_rnames);
        let template_len = [cols.len(), rows.len()];
        let mut tracks = [cols, rows];
        let auto = [&s.grid_auto_columns, &s.grid_auto_rows];
        // `grid-template-areas` sizes the explicit grid and names the lines of its areas.
        let explicit_names = [col_names.len(), row_names.len()];
        let mut areas = std::array::from_fn(|i| shared[i].as_ref().map_or_else(Vec::new, |a| a.areas.clone()));
        for a in &s.grid_template_areas {
            areas[0].push((a.name.clone(), a.col_start..a.col_end));
            areas[1].push((a.name.clone(), a.row_start..a.row_end));
            for (i, end) in [(0, a.col_end), (1, a.row_end)] {
                let have = tracks[i].len();
                let target = end.min(if shared[i].is_some() { have } else { MAX_GRID_TRACKS });
                if target > have {
                    tracks[i].extend((have..target).map(|k| implicit(auto[i], (k - template_len[i]) as isize, available[i])));
                }
            }
        }
        if let Some((area_rows, area_cols)) = s.ext.as_ref().and_then(|e| e.grid_areas_dims) {
            for (i, end) in [(0, area_cols), (1, area_rows)] {
                let have = tracks[i].len();
                let target = end.min(if shared[i].is_some() { have } else { MAX_GRID_TRACKS });
                if target > have {
                    tracks[i].extend((have..target).map(|k| implicit(auto[i], (k - template_len[i]) as isize, available[i])));
                }
            }
        }
        for (axis, names) in [&mut col_names, &mut row_names].into_iter().enumerate() {
            for (name, span) in &areas[axis] {
                names.extend([(format!("{name}-start"), span.start), (format!("{name}-end"), span.end)]);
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
                    request: [
                        request(&cs.grid_column_start, &cs.grid_column_end, tracks[0].len(), &col_names),
                        request(&cs.grid_row_start, &cs.grid_row_end, tracks[1].len(), &row_names),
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
        items.sort_by_key(|it| it.node.style.box_style.order);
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
            lanes::prepare_tracks(ctx, &mut tracks[i], auto[i], i, available, gaps[i], &items)
        });
        let counts = [tracks[0].len(), tracks[1].len()];
        let mut extent = if let Some(axis) = lane_axis {
            lanes::initial_areas(&mut items, axis, counts)
        } else {
            place(&mut items, counts, s.grid_auto_flow)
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
        Self { style: &b.style, rtl: b.style.inherited.direction == Direction::Rtl, shared, items, tracks, explicit, explicit_names, areas, names: [col_names, row_names], gaps, lane_axis, vertical: false }
    }
}

pub(crate) fn scrolls_axis(ov: Overflow) -> bool {
    matches!(ov, Overflow::Hidden | Overflow::Scroll | Overflow::Auto)
}

/// True for replaced boxes whose `normal` self-alignment behaves as `start`
/// rather than `stretch` (CSS Align 3 §6.1). Form widgets like `<button>`,
/// `<input>`, and `<select>` stretch under `normal` alignment.
pub(crate) fn non_stretch_replaced(node: &BoxNode<'_>) -> bool {
    match &node.kind {
        BoxKind::Replaced(r) => !matches!(
            r.content,
            PaintContent::Form(
                FormControlKind::Button { .. }
                    | FormControlKind::TextInput { .. }
                    | FormControlKind::Select { .. }
                    | FormControlKind::Range { .. }
            )
        ),
        _ => false,
    }
}

/// Returns `Some(false)` for `first baseline`, `Some(true)` for `last baseline`,
/// or `None` when the item does not participate in row baseline alignment.
fn row_baseline_mode(
    s: &makepad_web_css::BoxStyle,
    rows: &[Track],
    container: &makepad_web_css::BoxStyle,
    e: &crate::sizing::BoxEdges,
) -> Option<bool> {
    let is_last = match crate::align_util::resolve_align_self(s, container).kw {
        crate::align_util::SelfKw::FirstBaseline => false,
        crate::align_util::SelfKw::LastBaseline => true,
        _ => return None,
    };
    if e.auto[0] || e.auto[2] {
        return None;
    }
    let pct_h = s.height.has_percent() || s.min_height.has_percent() || s.max_height.has_percent();
    if pct_h
        && rows.iter()
            .any(|t| t.min != Minimum::Fixed || t.max != Maximum::Fixed)
    {
        return None;
    }
    Some(is_last)
}

pub(crate) fn definite_row_span_height(
    g: &Grid<'_>,
    span: &Range<usize>,
    grid_h: Option<f32>,
    align_content: AlignContent,
) -> Option<f32> {
    if let Some(p) = g.shared[1].as_ref().and_then(|a| a.positions.as_ref()) {
        return Some(p.size(span));
    }
    let row_span = &g.tracks[1][span.clone()];
    if row_span.iter().all(|t| t.min == Minimum::Fixed && t.max == Maximum::Fixed) {
        return Some(row_span.iter().map(|t| t.base).sum::<f32>() + gutter(row_span, g.gaps[1]));
    }
    let h = grid_h?;
    let active: Vec<&Track> = g.tracks[1].iter().filter(|t| !t.collapsed).collect();
    if active.len() == 1 && align_content == AlignContent::Stretch && active[0].max == Maximum::Auto && !row_span.is_empty() {
        return Some(h);
    }
    if active.iter().all(|t| (t.min == Minimum::Fixed && t.max == Maximum::Fixed) || t.max.is_flex()) {
        let mut preview = g.tracks[1].clone();
        let track_space = (h - gutter(&preview, g.gaps[1])).max(0.0);
        crate::grid_size::flex(&mut preview, track_space);
        let pspan = &preview[span.clone()];
        return Some(pspan.iter().map(|t| t.base).sum::<f32>() + gutter(pspan, g.gaps[1]));
    }
    None
}

fn columns(
    ctx: &mut Ctx,
    g: &mut Grid<'_>,
    justify_items: JustifyItems,
    align_items: AlignItems,
    grid_h: Option<f32>,
    align_content: AlignContent,
) -> Vec<Contribution> {
    let mut values = subgrid::column_values(ctx, g, justify_items, align_items, grid_h, align_content, None);
    size_intrinsic(&mut g.tracks[0], g.gaps[0], &mut values, 0);
    values
}

pub(crate) fn intrinsic_grid<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>) -> (f32, f32) {
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, 0.0);
    let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, None, e.pb_height(), bs.box_sizing);
    let own_h = content_size(&bs.height, None, e.pb_height(), bs.box_sizing).map(|h| clamp(h, min_h, max_h));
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
    let w_bounds = min_max(&bs.min_width, &bs.max_width, None, e.pb_width(), bs.box_sizing);
    let h_bounds = min_max(&bs.min_height, &bs.max_height, cb_h, e.pb_height(), bs.box_sizing);
    intrinsic_grid_with_bounds(ctx, b, own_h, w_bounds, h_bounds)
}

pub(crate) fn intrinsic_grid_with_bounds<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    own_h: Option<f32>,
    w_bounds: (f32, f32),
    h_bounds: (f32, f32),
) -> (f32, f32) {
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, 0.0);
    let (mut min_w, mut max_w) = w_bounds;
    let (min_h, max_h) = h_bounds;
    // Transfer block-axis bounds through `aspect-ratio` so auto-repeat counts see them.
    if bs.width.is_auto() {
        if let Some(r) = bs.aspect_ratio.effective(None) {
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
    let mut values = subgrid::column_values(ctx, &g, bs.justify_items, bs.align_items, own_h, bs.align_content, None);
    let needs_max_pass = values.iter().any(|c| c.span.len() >= 2)
        && g.tracks[0].iter().any(|t| !t.collapsed && (t.min == Minimum::Auto || t.max.is_flex()));
    let mut max_tracks = needs_max_pass.then(|| g.tracks[0].clone());
    size_intrinsic(&mut g.tracks[0], g.gaps[0], &mut values, 1);
    let min = indefinite_size(&g.tracks[0], g.gaps[0], &values, false);
    let max = if let Some(mut mt) = max_tracks.take() {
        size_intrinsic(&mut mt, g.gaps[0], &mut values, 2);
        indefinite_size(&mt, g.gaps[0], &values, true).max(min)
    } else {
        indefinite_size(&g.tracks[0], g.gaps[0], &values, true).max(min)
    };
    (min, max)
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
) -> (Positions, Vec<(Constraint, Frag<'a>)>, Vec<Option<bool>>, Vec<f32>, Vec<f32>) {
    let mut fragments: Vec<(Constraint, Frag<'a>)> = Vec::with_capacity(g.items.len());
    let mut heights = Vec::with_capacity(g.items.len());
    let mut first_bl = vec![0.0f32; g.tracks[1].len()];
    let mut last_bl = vec![0.0f32; g.tracks[1].len()];
    let mut bl_modes: Vec<Option<bool>> = Vec::with_capacity(g.items.len());
    for it in &g.items {
        let s = &it.node.style.box_style;
        let w = x.size(&it.area[0]);
        let e = box_edges(&it.node.style, w);
        let no_normal_stretch = non_stretch_replaced(it.node);
        let justify = s.justify_self.resolve(bs.justify_items);
        let ratio = s.aspect_ratio.effective(None).is_some();
        let def_row_h = definite_row_span_height(g, &it.area[1], height, bs.align_content);
        let has_definite_h = content_size(&s.height, def_row_h, e.pb_height(), s.box_sizing).is_some();
        let vertical_stretch = s.align_self.resolve(bs.align_items) == AlignItems::Stretch && !e.auto[0] && !e.auto[2];
        let normal_width = !no_normal_stretch && !(ratio && (vertical_stretch || has_definite_h));
        let width_mode = if (justify == JustifyItems::Stretch || (normal_width && justify == JustifyItems::Normal))
            && s.width.is_auto()
            && !e.auto[3]
            && !e.auto[1]
        {
            let pb = e.pb_width();
            let (lo, hi) = min_max(&s.min_width, &s.max_width, Some(w), pb, s.box_sizing);
            WidthMode::Forced(clamp(w - e.margin.horizontal() - pb, lo, hi) + pb)
        } else {
            WidthMode::FitContent
        };
        let c = Constraint { cb_width: w, cb_height: None, width: width_mode, forced_height: None, independent: true };
        let (f, nested) = subgrid::layout_item(ctx, g, it, &it.area, [Some(x), None], &c, None);
        let h = f.size.height + f.margin.vertical();
        let outer_pb_h = e.pb_height() + e.margin.vertical();
        let is_form = matches!(&it.node.kind, BoxKind::Replaced(r) if matches!(r.content, PaintContent::Form(_)));
        let y_scrolls = !is_form && scrolls_axis(s.overflow_y);
        let definite_h = content_size(&s.height, None, e.pb_height(), s.box_sizing).is_some();
        let auto_min_h = if definite_h {
            h
        } else if s.min_height.is_auto() {
            if y_scrolls { outer_pb_h } else { h }
        } else if let Some(mh) = content_size(&s.min_height, None, e.pb_height(), s.box_sizing) {
            mh + outer_pb_h
        } else if matches!(s.min_height, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_)) {
            h
        } else {
            outer_pb_h
        };
        let is_auto_min_h = s.min_height.is_auto() && !y_scrolls && (s.height.is_auto() || s.height.has_percent());
        let value = Contribution {
            span: it.area[1].clone(),
            auto_min: auto_min_h,
            outer_pb: outer_pb_h,
            is_auto_min: is_auto_min_h,
            min: h,
            max: h,
        };
        let mode = row_baseline_mode(s, &g.tracks[1][it.area[1].clone()], bs, &e)
            .filter(|_| nested.is_none());
        bl_modes.push(mode);
        if let Some(rows) = nested { heights.extend(rows); }
        else { heights.push(RowValue::new(value, mode, &f)); }
        fragments.push((c, f));
    }
    let mut heights = subgrid::row_values(g, heights, &mut first_bl, &mut last_bl);
    if let Some(y) = g.shared[1].as_ref().and_then(|a| a.positions.clone()) {
        return (y, fragments, bl_modes, first_bl, last_bl);
    }
    size_intrinsic(&mut g.tracks[1], g.gaps[1], &mut heights, 0);
    let mut y = positions(&mut g.tracks[1], g.gaps[1], height, min_h, max_h, ac, ac_safe, &heights);
    // Grid 1 §7.2.1: when container block size is indefinite and row tracks or row-gap
    // contain percentages, resolve them against the Pass-1 container height in a 2nd pass.
    if height.is_none() && (g.tracks[1].iter().any(|t| t.has_percent) || bs.row_gap.resolve_opt(None).is_none()) {
        let resolved_h = y.extent;
        g.gaps[1] = bs.row_gap.resolve(resolved_h).max(0.0);
        reset_tracks(&mut g.tracks[1], Some(resolved_h));
        size_intrinsic(&mut g.tracks[1], g.gaps[1], &mut heights, 0);
        y = positions(&mut g.tracks[1], g.gaps[1], Some(resolved_h), min_h, max_h, ac, ac_safe, &heights);
    }
    (y, fragments, bl_modes, first_bl, last_bl)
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
    let bs = &b.style.box_style;
    let rtl = b.style.inherited.direction == Direction::Rtl;
    if let Some(m) = crate::grid_wm::vertical_grid(b) {
        return crate::grid_wm::layout(ctx, b, m, width, height, min_h, max_h, padding);
    }
    let mut g = Grid::new_bounded(ctx, b, Some(width), height, (0.0, f32::INFINITY), (min_h, max_h));
    if let Some(axis) = g.lane_axis {
        return lane_layout::layout(ctx, b, g, axis, width, height, min_h, max_h, padding);
    }
    let had_non_fixed_row =
        g.tracks[1].iter().any(|t| !t.collapsed && (t.min != Minimum::Fixed || t.max != Maximum::Fixed));
    let col_values = if g.shared[0].is_none() { columns(ctx, &mut g, bs.justify_items, bs.align_items, height, bs.align_content) } else { Vec::new() };
    let (jc, jc_safe) = crate::align_util::grid_content_align(crate::align_util::justify_content(bs), rtl, true);
    let (ac, ac_safe) = crate::align_util::grid_content_align(crate::align_util::align_content(bs), rtl, false);
    let mut x = g.shared[0].as_ref().and_then(|a| a.positions.clone()).unwrap_or_else(||
        positions(&mut g.tracks[0], g.gaps[0], Some(width), 0.0, f32::INFINITY, jc, jc_safe, &col_values));
    let (mut y, mut fragments, mut bl_modes, mut first_bl, mut last_bl) =
        layout_rows(ctx, bs, &mut g, &x, height, min_h, max_h, ac, ac_safe);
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
            subgrid::column_values(ctx, &g, bs.justify_items, bs.align_items, height, bs.align_content, Some(&y));
        let changed = col_values.len() != col_values2.len() || col_values.iter().zip(&col_values2).any(|(a, b)| {
            a.span != b.span || (a.min - b.min).abs() > EPS || (a.max - b.max).abs() > EPS || (a.auto_min - b.auto_min).abs() > EPS
        });
        if changed {
            reset_tracks(&mut g.tracks[0], Some(width));
            size_intrinsic(&mut g.tracks[0], g.gaps[0], &mut col_values2, 0);
            x = positions(&mut g.tracks[0], g.gaps[0], Some(width), 0.0, f32::INFINITY, jc, jc_safe, &col_values2);
            if g.shared[1].is_none() {
                g.gaps[1] = bs.row_gap.resolve(height.unwrap_or(0.0)).max(0.0);
                reset_tracks(&mut g.tracks[1], height);
            }
            (y, fragments, bl_modes, first_bl, last_bl) =
                layout_rows(ctx, bs, &mut g, &x, height, min_h, max_h, ac, ac_safe);
        }
    }
    let mut inner = Inner::empty();
    let used = |axis: usize| g.tracks[axis][g.explicit[axis].clone()].iter().map(|t| t.base).collect();
    inner.grid_tracks = Some((used(0), used(1)));
    inner.height = y.extent;
    inner.content_min_height = g.tracks[1].iter().filter(|t| !t.collapsed).map(|t| t.base).sum::<f32>()
        + gutter(&g.tracks[1], g.gaps[1]);
    inner.collapse_through = false;
    // Re-lay out items that need the final row height (percentages, stretching, aspect-ratio)
    // and refresh row baselines from the final fragments before positioning.
    let mut inline = subgrid::InlineGroups::default();
    let mut final_frags: Vec<Frag<'a>> = Vec::with_capacity(g.items.len());
    let inherited_groups = (&first_bl[..], &last_bl[..]);
    let mut final_first = first_bl.clone();
    let mut final_last = last_bl.clone();
    for ((it, (mut c, mut f)), &mode) in g.items.iter().zip(fragments).zip(&bl_modes) {
        let s = &it.node.style.box_style;
        let w = c.cb_width;
        let h = y.size(&it.area[1]);
        let e = box_edges(&it.node.style, w);
        let align = s.align_self.resolve(bs.align_items);
        c.cb_height = Some(h);
        let replaced = matches!(it.node.kind, BoxKind::Replaced(_));
        let no_normal_stretch = non_stretch_replaced(it.node);
        let ratio = s.aspect_ratio.effective(None).is_some();
        let fit_width = matches!(c.width, WidthMode::FitContent) && s.width.is_auto();
        let normal_height = !no_normal_stretch && (!ratio || fit_width);
        let stretch = (align == AlignItems::Stretch || (normal_height && align == AlignItems::Normal))
            && s.height.is_auto()
            && !e.auto[0]
            && !e.auto[2];
        if stretch {
            let pb = e.pb_height();
            let (lo, hi) = min_max(&s.min_height, &s.max_height, Some(h), pb, s.box_sizing);
            c.forced_height = Some(clamp(h - e.margin.vertical() - pb, lo, hi) + pb);
        }
        let width_from_height = fit_width && (ratio || replaced);
        if crate::grid_wm::has_vertical_lines(it.node) {
            f = subgrid::layout_item(ctx, &g, it, &it.area, [Some(&x), Some(&y)], &c, Some(inherited_groups)).0;
        } else if subgrid::template(it.node, 1).is_some() || s.height.has_percent()
            || s.min_height.has_percent()
            || s.max_height.has_percent()
            || c.forced_height.is_some_and(|want| {
                width_from_height
                    || (((f.size.height - want).abs() > EPS || !f.definite_height) && height_sensitive(it.node))
            })
        {
            f = subgrid::layout_item(ctx, &g, it, &it.area, [Some(&x), Some(&y)], &c, Some(inherited_groups)).0;
        } else if let Some(want) = c.forced_height {
            f.size.height = want;
            f.definite_height = true;
            if s.is_scroll_container() {
                f.first_baseline = f.first_baseline.map(|v| v.clamp(0.0, want));
                f.last_baseline = f.last_baseline.map(|v| v.clamp(0.0, want));
            }
        }
        match mode {
            Some(false) => {
                let r = it.area[1].start;
                final_first[r] = final_first[r].max(e.margin.top + f.first_baseline.unwrap_or(f.size.height));
            }
            Some(true) => {
                let r = it.area[1].end - 1;
                final_last[r] = final_last[r].max(e.margin.bottom + (f.size.height - f.last_baseline.unwrap_or(f.size.height)));
            }
            None => {}
        }
        inline.collect(&g, it, &it.area[0], &e, final_frags.len(), &mut f);
        final_frags.push(f);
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
    for ((it, mut f), &mode) in g.items.iter().zip(final_frags).zip(&bl_modes) {
        let s = &it.node.style.box_style;
        let w = x.size(&it.area[0]);
        let h = y.size(&it.area[1]);
        let e = box_edges(&it.node.style, w);
        let item_rtl = it.node.style.inherited.direction == Direction::Rtl;
        let (ix, safe_x, safe_x_end) = crate::align_util::grid_self_physical(
            crate::align_util::resolve_justify_self(s, bs),
            rtl,
            item_rtl,
            true,
        );
        let (iy, safe_y, _) = crate::align_util::grid_self_physical(
            crate::align_util::resolve_align_self(s, bs),
            rtl,
            item_rtl,
            false,
        );
        let free = w - f.size.width - e.margin.horizontal();
        let dx = if let Some((_, end, _)) = baseline::inline_metric(&g, it, &it.area[0], &e, f.size.width, Some(&f)) {
            if end != rtl { free } else { 0.0 }
        } else { margin_offset(free, e.auto[3], e.auto[1], ix, safe_x, safe_x_end) };
        let dy = match mode {
            Some(false) => first_bl[it.area[1].start] - e.margin.top - f.first_baseline.unwrap_or(f.size.height),
            Some(true) => {
                let desc = e.margin.bottom + (f.size.height - f.last_baseline.unwrap_or(f.size.height));
                let shim = (last_bl[it.area[1].end - 1] - desc).max(0.0);
                h - f.size.height - e.margin.vertical() - shim
            }
            None => margin_offset(h - f.size.height - e.margin.vertical(), e.auto[0], e.auto[2], iy, safe_y, false),
        };
        let track_x = if rtl { width - x.end[it.area[0].end - 1] } else { x.start[it.area[0].start] };
        f.pos = Point::new(track_x + e.margin.left + dx, y.start[it.area[1].start] + e.margin.top + dy);
        if Some(it.area[1].start) == first_row {
            let bl = f.pos.y + f.first_baseline.unwrap_or(f.size.height);
            if mode.is_some() && it.area[0].start < first_part_col {
                first_part_col = it.area[0].start;
                first_part_bl = Some(bl);
            }
            if it.area[0].start < first_any_col {
                first_any_col = it.area[0].start;
                first_any_bl = Some(bl);
            }
        }
        if Some(it.area[1].end - 1) == last_row {
            let bl = f.pos.y + f.last_baseline.unwrap_or(f.size.height);
            if mode.is_some() && it.area[0].end >= last_part_col {
                last_part_col = it.area[0].end;
                last_part_bl = Some(bl);
            }
            if it.area[0].end >= last_any_col {
                last_any_col = it.area[0].end;
                last_any_bl = Some(bl);
            }
        }
        inner.children.push(f);
    }
    let inline = inline.align(&g, &mut inner);
    grid_abspos(&mut inner, b, &x, &y, g.explicit, g.names, padding, inline);
    inner.first_baseline = first_part_bl.or(first_any_bl);
    inner.last_baseline = last_part_bl.or(last_any_bl);
    inner
}

fn grid_abspos<'a>(
    inner: &mut Inner<'a>, b: &'a BoxNode<'a>, x: &Positions, y: &Positions,
    explicit: [Range<usize>; 2], names: [Vec<(String, usize)>; 2], padding: EdgeSizes,
    inline: subgrid::InlineGroups,
) {
    let bs = &b.style.box_style;
    let rtl = b.style.inherited.direction == Direction::Rtl;
    let width = x.extent;
    let content_rect = Rect::new(0.0, 0.0, width, y.extent);
    let grid_is_cb = bs.position != makepad_web_css::Position::Static || bs.establishes_abs_cb();
    for child in b.children.iter().filter(|c| c.is_out_of_flow()) {
        let (ax, safe_x) = crate::align_util::grid_abspos_factor(&child.style, &b.style, rtl, true, true);
        let (ay, safe_y) = crate::align_util::grid_abspos_factor(&child.style, &b.style, rtl, false, grid_is_cb);
        inner.abs.push(AbsPending {
            b: child,
            stacking_parent_order: None,
            static_pos: Point::ZERO,
            static_align: Some(StaticAlign {
                rect: content_rect,
                x: ax,
                y: ay,
                align_in_cb: grid_is_cb,
                safe_x,
                safe_y,
            }),
            rtl_static: rtl,
            flex_order: 0,
            inline_owner: None,
            inherited_opacity: 1.0,
        });
    }
    inner.grid_abspos = Some(Box::new(GridAbsInfo {
        inline,
        x_start: x.start.clone(),
        x_end: x.end.clone(),
        y_start: y.start.clone(),
        y_end: y.end.clone(),
        explicit,
        names,
        padding,
        width,
        height: y.extent,
        rtl,
        vertical: None,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid_size::flex;
    use makepad_web_css::{GridAutoFlow, GridLine, LengthPercentage, TrackBreadth, TrackEntry, TrackRepeat, TrackSize};

    fn expand(entries: &[TrackEntry], available: Option<f32>, gap: f32) -> (Vec<Track>, Vec<(String, usize)>) {
        expand_bounded(entries, available, 0.0, f32::INFINITY, gap, None, None)
    }

    #[test]
    fn footer_spanning_full_row_follows_auto_items() {
        use crate::{box_tree::build_box_tree, LayoutInputNode};
        use makepad_web_css::{ComputedStyle, Display};
        let mut shell = ComputedStyle::default();
        shell.box_style.display = Display::Grid;
        shell.box_style.grid_template_columns =
            vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Auto)); 2];
        let mut footer = ComputedStyle::default();
        footer.box_style.grid_column_start = GridLine::Line(1);
        footer.box_style.grid_column_end = GridLine::Line(-1);
        let children = vec![
            LayoutInputNode::element(1, "aside", Default::default(), vec![]),
            LayoutInputNode::element(2, "main", Default::default(), vec![]),
            LayoutInputNode::element(3, "footer", footer, vec![]),
        ];
        let input = LayoutInputNode::element(0, "div", shell, children);
        let tree = build_box_tree(&input).unwrap();
        let grid = Grid::new(&tree, None, None);
        assert_eq!(grid.items[0].area, [0..1, 0..1]);
        assert_eq!(grid.items[1].area, [1..2, 0..1]);
        assert_eq!(grid.items[2].area, [0..2, 1..2]);
    }

    #[test]
    fn repeat_counts_include_other_tracks_and_pattern_gutters() {
        let size = TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(40.0)));
        let entries =
            [TrackEntry::Size(size.clone()), TrackEntry::Repeat(TrackRepeat::AutoFill, vec![size.clone(), size])];
        assert_eq!(expand(&entries, Some(250.0), 10.0).0.len(), 5);
        assert_eq!(expand(&entries, None, 10.0).0.len(), 3);
    }

    #[test]
    fn used_explicit_tracks_after_auto_repeat_and_placement() {
        use crate::{compute_layout, LayoutInputNode};
        use makepad_web_css::{ComputedStyle, Display, LengthOrAuto};
        use makepad_web_types::{FixedTextMeasurer, Size};

        let px = |n| TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(n)));
        for (width, columns, placements, expected_cols, expected_row) in [
            (
                400.0,
                vec![TrackEntry::Repeat(TrackRepeat::AutoFit, vec![px(100.0)])],
                [(0, 0), (0, 0)],
                vec![100.0, 100.0, 0.0, 0.0],
                60.0,
            ),
            (
                200.0,
                vec![TrackEntry::Size(px(30.0)), TrackEntry::Repeat(TrackRepeat::AutoFill, vec![px(50.0)])],
                [(-6, -3), (6, 3)],
                vec![30.0, 50.0, 50.0, 50.0],
                36.0,
            ),
        ] {
            let mut s = ComputedStyle::default();
            s.box_style.display = Display::Grid;
            s.box_style.height = LengthOrAuto::px(60.0);
            s.box_style.grid_template_columns = columns;
            s.box_style.grid_template_rows = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Fr(1.0)))];
            let kids = placements
                .into_iter()
                .enumerate()
                .map(|(i, (column, row))| {
                    let mut s = ComputedStyle::default();
                    s.box_style.height = LengthOrAuto::px(12.0);
                    if column != 0 {
                        s.box_style.grid_column_start = GridLine::Line(column);
                        s.box_style.grid_row_start = GridLine::Line(row);
                    }
                    LayoutInputNode::element(i as u32 + 1, "div", s, vec![])
                })
                .collect();
            let grid = LayoutInputNode::element(0, "div", s, kids);
            let tree = compute_layout(&grid, Size::new(width, 100.0), &mut FixedTextMeasurer);
            let (cols, rows) = tree.root().unwrap().grid_tracks.as_ref().unwrap();
            assert_eq!(cols, &expected_cols, "used explicit columns at width {width}");
            assert_eq!(rows, &[expected_row], "explicit row after implicit rows are sized");
        }
    }

    #[test]
    fn negative_grid_end_and_flexible_track_freeze() {
        let req = request(&GridLine::Line(1), &GridLine::Line(-1), 4, &[]);
        assert_eq!((req.start, req.count), (Some(0), 4));
        let req = request(&GridLine::Span(2), &GridLine::Span(4), 4, &[]);
        assert_eq!((req.start, req.count), (None, 2), "two spans drop the end one");
        let names = [("a".to_string(), 1), ("a-end".to_string(), 3)];
        let req = request(&GridLine::Named("a".into(), 0), &GridLine::Named("a".into(), 0), 4, &names);
        assert_eq!((req.start, req.count), (Some(1), 2), "a bare name prefers the -end line on the end side");
        let fr = Track::new(&TrackSize::Single(TrackBreadth::Fr(1.0)), Some(110.0), false);
        let mut tracks = [fr.clone(), fr];
        tracks[0].base = 80.0;
        flex(&mut tracks, 110.0);
        assert_eq!((tracks[0].base, tracks[1].base), (80.0, 30.0));
    }

    #[test]
    fn dense_unit_items_fill_in_order_and_overlapping_spans_use_sparse_rows() {
        use crate::{box_tree::build_box_tree, grid_place::Slots, LayoutInputNode};
        use makepad_web_css::{ComputedStyle, Display};

        let mut style = ComputedStyle::default();
        style.box_style.display = Display::Grid;
        style.box_style.grid_auto_flow = GridAutoFlow::RowDense;
        style.box_style.grid_template_columns =
            vec![TrackEntry::Repeat(TrackRepeat::Count(7), vec![TrackSize::Single(TrackBreadth::Auto)])];
        let child = ComputedStyle::default();
        let children = (1..=35).map(|id| LayoutInputNode::element(id, "div", child.clone(), vec![])).collect();
        let input = LayoutInputNode::element(0, "div", style, children);
        let b = build_box_tree(&input).unwrap();
        let g = Grid::new(&b, None, None);
        assert_eq!(g.items.len(), 35);
        for (i, it) in g.items.iter().enumerate() {
            assert_eq!((it.area[0].start, it.area[1].start), (i % 7, i / 7));
        }
        let mut slots = Slots::default();
        let entire = 0..MAX_GRID_TRACKS;
        slots.occupy(entire.clone(), entire.clone());
        slots.occupy(entire.clone(), entire.clone());
        slots.occupy(10..20, 1..900);
        assert_eq!(slots.next_minor(entire.clone(), 999..1000), Some(MAX_GRID_TRACKS));
        assert_eq!(slots.used.len(), MAX_GRID_TRACKS, "overlapping full-grid spans stay sparse");
    }
}
