#![forbid(unsafe_code)]
//! CSS Grid in vertical writing modes (CSS Writing Modes 4 §7, CSS Grid 2
//! §12). Columns are inline-axis tracks and rows block-axis tracks: in a
//! vertical grid container the columns run along the physical y axis and the
//! rows along x, from the right edge in `vertical-rl` / `sideways-rl` and from
//! the bottom when the inline axis is reversed (`direction: rtl`,
//! `sideways-lr`).
//!
//! Placement and the track sizing algorithm (`grid_place`, `grid_size`) are
//! axis-agnostic; this module feeds them logical contributions measured along
//! the right physical axis and projects the resolved track positions back to
//! physical coordinates through [`GridCoordMap`].

use crate::align_util::{self as au, SelfAlign, SelfKw};
use crate::bfc::{box_edges, clamp, content_size, min_max, Constraint, Ctx, Inner, WidthMode};
use crate::box_tree::{BoxKind, BoxNode};
use crate::grid::{definite_row_span_height, margin_offset, non_stretch_replaced, scrolls_axis, Grid};
use crate::grid_place::GridAbsInfo;
use crate::grid::baseline::{is_vertical, pad, participates};
use crate::grid_size::{gutter, indefinite_size, positions, size_intrinsic, Align, Contribution, Positions};
use crate::grid_subgrid as subgrid;
use crate::paintable::{AbsPending, Frag, PaintContent, StaticAlign};
use crate::writing_flex_pos::{item_cross_baseline, left_at_max, start_at_max, FlexAxes, VerticalItem};
use makepad_web_css::{ComputedStyle, WritingSpace};
use makepad_web_types::{EdgeSizes, Point, Rect};
use std::ops::Range;

/// Maps the grid's logical `(column, row)` axes to the physical `(y, x)` axes
/// of a vertical grid container.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GridCoordMap {
    pub ws: WritingSpace,
    /// Columns advance from the bottom edge (inline-start is the bottom).
    pub inline_rev: bool,
    /// Rows advance from the right edge (block-start is the right).
    pub block_rev: bool,
}

impl GridCoordMap {
    pub(crate) fn of(style: &ComputedStyle) -> Self {
        Self::from_ws(style.inherited.writing_space())
    }

    pub(crate) fn from_ws(ws: WritingSpace) -> Self {
        let inline_x = !ws.inline_is_y();
        GridCoordMap { ws, inline_rev: start_at_max(ws, inline_x), block_rev: start_at_max(ws, !inline_x) }
    }

    /// Physical low edge of a track span, from the tracks' start-to-end positions.
    fn place(p: &Positions, span: &Range<usize>, rev: bool) -> f32 {
        if rev { p.extent - p.end[span.end - 1] } else { p.start[span.start] }
    }

    /// Physical offset of an item in a free space `free` (margin box to area)
    /// from a logical start-to-end offset.
    fn project(free: f32, logical: f32, rev: bool) -> f32 {
        if rev { free - logical } else { logical }
    }
}

/// Select the logical-axis layout path when columns run vertically.
pub(crate) fn vertical_grid(b: &BoxNode<'_>) -> Option<GridCoordMap> {
    let m = GridCoordMap::of(&b.style);
    m.ws.inline_is_y().then_some(m)
}

/// The item's own writing space has its inline axis along physical y.
fn parallel(node: &BoxNode<'_>) -> bool {
    node.style.inherited.writing_space().inline_is_y()
}

/// A laid-out cell, with its vertical line metrics when the IFC measured them.
struct Cell<'a> {
    frag: Frag<'a>,
    lines: Option<VerticalItem>,
}

/// A vertical block of inline content: layout fits it to its lines.
pub(crate) fn has_vertical_lines(node: &BoxNode<'_>) -> bool {
    parallel(node) && node.inline_content && matches!(node.kind, BoxKind::Block)
}

/// Fits a vertical block of inline content to its lines: it measures them
/// along y (its inline size is a height) and stacks them along x (its block
/// size is a width). Fills in the height and width the constraint leaves open.
pub(crate) fn fit_vertical_lines(ctx: &mut Ctx, node: &BoxNode<'_>, c: &mut Constraint) -> Option<VerticalItem> {
    fit_vertical_lines_in(ctx, node, c, c.cb_width)
}

pub(crate) fn fit_vertical_lines_in(ctx: &mut Ctx, node: &BoxNode<'_>, c: &mut Constraint, cb_inline: f32) -> Option<VerticalItem> {
    if !parallel(node) { return None; }
    let e = box_edges(&node.style, cb_inline);
    let s = &node.style.box_style;
    let stretch = c.forced_height.map(|h| (h - e.pb_height()).max(0.0));
    let v = VerticalItem::measure(ctx, node, &e, c.cb_height, c.cb_height.unwrap_or(f32::INFINITY), stretch)?;
    if c.forced_height.is_none() && s.height.is_auto() {
        c.forced_height = Some(v.inline() + e.pb_height());
    }
    if matches!(c.width, WidthMode::FitContent) && s.width.is_auto() {
        let (lo, hi) = min_max(&s.limits.min_width, &s.limits.max_width, Some(c.cb_width), e.pb_width(), s.limits.box_sizing);
        c.width = WidthMode::Forced(clamp(v.block, lo, hi) + e.pb_width());
    }
    Some(v)
}

/// Outer block size (physical width) of a vertical item of lines in a
/// horizontal grid, at its definite or stretched inline size (height).
pub(crate) fn orthogonal_width(ctx: &mut Ctx, node: &BoxNode<'_>, cb_h: Option<f32>, stretch_h: Option<f32>) -> Option<f32> {
    let e = box_edges(&node.style, 0.0);
    let forced_height = stretch_h.map(|h| h + e.pb_height());
    let mut c = Constraint { cb_width: 0.0, cb_height: cb_h, width: WidthMode::FitContent, forced_height, independent: true };
    fit_vertical_lines(ctx, node, &mut c)?;
    match c.width {
        WidthMode::Forced(w) => Some(w + e.margin.horizontal()),
        _ => None,
    }
}

/// Keep the physical percentage-size bases separate from the inline basis
/// used by percentage padding and margins (Grid 2 §6.4).
pub(crate) fn layout_grid_item<'a>(
    ctx: &mut Ctx, node: &'a BoxNode<'a>, c: &Constraint, cb_inline: f32,
) -> Frag<'a> {
    layout_grid_item_with_pass(ctx, node, c, cb_inline, crate::bfc::Pass::default())
}

/// [`layout_grid_item`] through the item's measure cache: a full layout records its
/// measurement, and a `pass.measure_only` probe may be answered from it.
pub(crate) fn layout_grid_item_with_pass<'a>(
    ctx: &mut Ctx, node: &'a BoxNode<'a>, c: &Constraint, cb_inline: f32, pass: crate::bfc::Pass,
) -> Frag<'a> {
    use crate::measure_cache::{layout_cached, Entry};
    layout_cached(ctx, node, c, Entry::GridItem, Some(cb_inline), pass, |ctx, pass| grid_item(ctx, node, c, cb_inline, pass))
}

fn grid_item<'a>(
    ctx: &mut Ctx, node: &'a BoxNode<'a>, c: &Constraint, cb_inline: f32, pass: crate::bfc::Pass,
) -> Frag<'a> {
    let edges = box_edges(&node.style, cb_inline);
    let bs = &node.style.box_style;
    let mut c = *c;
    if let BoxKind::Replaced(r) = &node.kind {
        use makepad_web_css::PropId as P;
        let calculated = bs.ext.as_deref().is_some_and(|ext|
            [P::Width, P::Height, P::MinWidth, P::MaxWidth, P::MinHeight, P::MaxHeight]
                .iter().any(|id| ext.extra(*id).is_some_and(|css| css.starts_with("calc-size("))));
        if calculated || (c.cb_width != cb_inline && edges != box_edges(&node.style, c.cb_width)) {
            let c = crate::sizing::replaced_flex_constraint(ctx, node, r, c, edges, cb_inline);
            return crate::bfc::layout_box(ctx, node, &c);
        }
    }
    if bs.ext.is_some() && bs.limits.aspect_ratio.effective(None).is_some() {
        let pb = [edges.pb_width(), edges.pb_height()];
        let values = crate::sizing_l4::definite_calc_sizes(bs, [Some(c.cb_width), c.cb_height], pb,
            [None; 2], bs.limits.aspect_ratio.effective(None));
        if let Some(w) = values[0] {
            let (lo, hi) = min_max(&bs.limits.min_width, &bs.limits.max_width, Some(c.cb_width), pb[0], bs.limits.box_sizing);
            c.width = WidthMode::Forced(clamp(w, lo, hi) + pb[0]);
        }
        if let Some(h) = values[1] {
            let (lo, hi) = min_max(&bs.limits.min_height, &bs.limits.max_height, c.cb_height, pb[1], bs.limits.box_sizing);
            c.forced_height = Some(clamp(h, lo, hi) + pb[1]);
        }
    }
    crate::bfc::layout_box_with_pass(ctx, node, &c, edges, pass)
}

/// Lays out an item in a `cb_w` × `cb_h` grid area.
fn layout_cell<'a>(
    ctx: &mut Ctx, node: &'a BoxNode<'a>, cb_w: f32, cb_h: Option<f32>, width: WidthMode, forced_height: Option<f32>,
) -> Cell<'a> {
    let mut c = Constraint { cb_width: cb_w, cb_height: cb_h, width, forced_height, independent: true };
    let lines = fit_vertical_lines_in(ctx, node, &mut c, cb_h.unwrap_or(0.0));
    Cell { frag: layout_grid_item(ctx, node, &c, cb_h.unwrap_or(0.0)), lines }
}

fn is_form(node: &BoxNode<'_>) -> bool {
    matches!(&node.kind, BoxKind::Replaced(r) if matches!(r.content, PaintContent::Form(_)))
}

/// Whether `normal` self-alignment stretches the item (CSS Align 3 §6.1).
fn normal_stretches(node: &BoxNode<'_>) -> bool {
    !non_stretch_replaced(node) && node.style.box_style.limits.aspect_ratio.effective(None).is_none()
}

fn stretches(a: SelfAlign, node: &BoxNode<'_>) -> bool {
    a.kw == SelfKw::Stretch || (a.kw == SelfKw::Normal && normal_stretches(node))
}

/// Contribution with the automatic minimum of CSS Grid 1 §6.6 along one axis.
fn contribution(span: Range<usize>, min: f32, max: f32, outer_pb: f32, axis_y: bool, node: &BoxNode<'_>) -> Contribution {
    let s = &node.style.box_style;
    let e = box_edges(&node.style, 0.0);
    let (size, min_size, pb, ov) = if axis_y {
        (&s.height, &s.limits.min_height, e.pb_height(), s.overflow_y)
    } else {
        (&s.width, &s.limits.min_width, e.pb_width(), s.overflow_x)
    };
    let scrolls = !is_form(node) && scrolls_axis(ov);
    let auto_min = if content_size(size, None, pb, s.limits.box_sizing).is_some() {
        min
    } else if min_size.is_auto() {
        if scrolls { outer_pb } else { min }
    } else {
        content_size(min_size, None, pb, s.limits.box_sizing).map_or(outer_pb, |v| v + outer_pb)
    };
    let is_auto_min = min_size.is_auto() && !scrolls && (size.is_auto() || size.has_percent());
    Contribution { span, auto_min, outer_pb, is_auto_min, min, max }
}

/// Column (inline, physical y) contributions. `block` is the grid's block
/// size, the fallback row estimate for orthogonal items (Grid 2 §12.1).
fn column_values(ctx: &mut Ctx, g: &Grid<'_>, b: &BoxNode<'_>, block: Option<f32>, groups: &mut [Vec<f32>; 2]) -> Vec<Contribution> {
    let bs = &b.style.box_style;
    let mut out = Vec::with_capacity(g.items.len());
    let reverse = GridCoordMap::of(&b.style).inline_rev;
    for it in &g.items {
        let node = it.node;
        let s = &node.style.box_style;
        let e = box_edges(&node.style, 0.0);
        let outer_pb = e.pb_height() + e.margin.vertical();
        let (lo, hi) = min_max(&s.limits.min_height, &s.limits.max_height, None, e.pb_height(), s.limits.box_sizing);
        let row = definite_row_span_height(g, &it.area[1], block, bs.align_content);
        if subgrid::template(node, subgrid::ortho::child_axis(g, node, 0)).is_some() {
            let width = row.or(block).unwrap_or(ctx.viewport.width);
            let c = Constraint { cb_width: width, cb_height: None, width: WidthMode::FitContent, forced_height: None, independent: true };
            let x = g.shared[1].as_ref().and_then(|a| a.positions.as_ref());
            let (_, rows) = subgrid::layout_item_for_axis(ctx, g, it, &it.area, [None, x], &c, None, 0);
            if let Some(rows) = rows {
                out.extend(rows);
                continue;
            }
        }
        let (min, max) = if let Some(h) = content_size(&s.height, None, e.pb_height(), s.limits.box_sizing) {
            let h = clamp(h, lo, hi) + outer_pb;
            (h, h)
        } else if let Some((w, ratio)) = row.zip(s.limits.aspect_ratio.effective(None)).filter(|_| {
            s.width.is_auto() && matches!(au::resolve_align_self(s, bs).kw, SelfKw::Normal | SelfKw::Stretch)
        }) {
            // A cyclic percentage inline size behaves as auto in this pass.
            // Transfer the definite area in the other axis through the ratio.
            let (wl, wh) = min_max(&s.limits.min_width, &s.limits.max_width, Some(w), e.pb_width(), s.limits.box_sizing);
            let width = clamp(w - e.margin.horizontal() - e.pb_width(), wl, wh);
            let h = crate::sizing::ratio_h(width, ratio, e.pb_width(), e.pb_height(), crate::bfc::ratio_box(s));
            let outer = clamp(h, lo, hi) + outer_pb;
            (outer, outer)
        } else if let Some(v) = parallel(node).then(|| VerticalItem::measure(ctx, node, &e, None, f32::INFINITY, None)).flatten() {
            (clamp(v.min_inline, lo, hi) + outer_pb, clamp(v.max_inline, lo, hi) + outer_pb)
        } else {
            let cb_w = row.or(block).unwrap_or(ctx.viewport.width);
            let width = match row.filter(|_| stretches(au::resolve_align_self(s, bs), node) && s.width.is_auto()) {
                Some(w) => {
                    let (wl, wh) = min_max(&s.limits.min_width, &s.limits.max_width, Some(w), e.pb_width(), s.limits.box_sizing);
                    WidthMode::Forced(clamp(w - e.margin.horizontal() - e.pb_width(), wl, wh) + e.pb_width())
                }
                None => WidthMode::FitContent,
            };
            let h = layout_cell(ctx, node, cb_w, None, width, None).frag.size.height + e.margin.vertical();
            (h, h)
        };
        let metric = it.inline_baseline.or_else(|| it.content_baseline.filter(|_| !is_vertical(node))).and_then(|last| {
            if !participates(it, &g.tracks[0][it.area[0].clone()], &e, false) { return None; }
            let cb_w = row.or(block).unwrap_or(ctx.viewport.width);
            let cell = layout_cell(ctx, node, cb_w, None, WidthMode::FitContent, None);
            let (distance, high) = baseline(&cell, node, b.style.inherited.writing_space(), false, !last);
            Some((high != reverse, distance))
        });
        let min = if matches!(node.kind, BoxKind::Replaced(_)) && node.style.inherited.writing_space().inline_is_y() {
            crate::sizing::cyclic_min_size(&s.height, &s.limits.max_height, s.limits.box_sizing, e.pb_height(), min - outer_pb)
                .max(lo) + outer_pb
        } else { min };
        let value = contribution(it.area[0].clone(), min, max, outer_pb, true, node);
        out.push(subgrid::RowValue { value, baseline: metric });
    }
    let [first, last] = groups;
    subgrid::baseline_values(g, 0, out, first, last)
}

/// Baseline of a laid-out item along one physical axis: its distance from the
/// group's alignment edge (margin box) and whether that edge is the high one.
fn baseline(cell: &Cell<'_>, node: &BoxNode<'_>, ws: WritingSpace, x: bool, first: bool) -> (f32, bool) {
    let axes = FlexAxes { ws, main_x: !x, reverse: false, wrap_reverse: false };
    let (pos, high) = item_cross_baseline(&cell.frag, Some(node), cell.lines, axes, first);
    let (size, m) = if x {
        (cell.frag.size.width, (cell.frag.margin.left, cell.frag.margin.right))
    } else {
        (cell.frag.size.height, (cell.frag.margin.top, cell.frag.margin.bottom))
    };
    if high { (size - pos + m.1, true) } else { (pos + m.0, false) }
}

/// Self-alignment baseline mode on the block (x) axis: `Some(last)`.
fn block_baseline_mode(node: &BoxNode<'_>, container: &ComputedStyle) -> Option<bool> {
    match au::resolve_align_self(&node.style.box_style, &container.box_style).kw {
        SelfKw::FirstBaseline => Some(false),
        SelfKw::LastBaseline => Some(true),
        _ => None,
    }
}

fn inline_baseline_mode(node: &BoxNode<'_>, container: &ComputedStyle) -> Option<bool> {
    match au::resolve_justify_self(&node.style.box_style, &container.box_style).kw {
        SelfKw::FirstBaseline => Some(false),
        SelfKw::LastBaseline => Some(true),
        _ => None,
    }
}

/// Baseline-sharing groups (CSS Align 3 §9.3): per track, per
/// physical alignment edge, the largest distance to the baseline.
#[derive(Default)]
struct Groups(Vec<[f32; 2]>);

impl Groups {
    fn key(area: &Range<usize>, reverse: bool, high: bool) -> (usize, usize) {
        (if high == reverse { area.start } else { area.end - 1 }, usize::from(high))
    }

    fn add(&mut self, area: &Range<usize>, reverse: bool, (d, high): (f32, bool)) {
        let (t, k) = Self::key(area, reverse, high);
        if self.0.len() <= t {
            self.0.resize(t + 1, [f32::NEG_INFINITY; 2]);
        }
        self.0[t][k] = self.0[t][k].max(d);
    }

    /// The shim that moves an item's baseline onto its group's.
    fn shim(&self, area: &Range<usize>, reverse: bool, (d, high): (f32, bool)) -> f32 {
        let (t, k) = Self::key(area, reverse, high);
        self.0.get(t).map_or(0.0, |g| (g[k] - d).max(0.0))
    }
}

/// Row (block, physical x) contributions at the resolved column sizes `y`,
/// with baseline shims added (Grid 2 §12.5 step 2).
fn row_values(ctx: &mut Ctx, g: &Grid<'_>, b: &BoxNode<'_>, m: GridCoordMap, y: &Positions, block: Option<f32>) -> Vec<Contribution> {
    let bs = &b.style.box_style;
    let mut out = Vec::with_capacity(g.items.len());
    for it in &g.items {
        let node = it.node;
        let ch = y.size(&it.area[0]);
        let e = subgrid::item_edges(&g, node, ch);
        let force_h = stretch_height(node, bs, ch, &e);
        let outer_pb = e.pb_width() + e.margin.horizontal();
        let row = definite_row_span_height(g, &it.area[1], block, bs.align_content);
        if subgrid::template(node, subgrid::ortho::child_axis(g, node, 1)).is_some() {
            let c = Constraint { cb_width: row.or(block).unwrap_or(0.0), cb_height: Some(ch), width: WidthMode::FitContent, forced_height: force_h, independent: true };
            let (_, rows) = subgrid::layout_item(ctx, g, it, &it.area, [Some(y), None], &c, None);
            if let Some(rows) = rows {
                out.extend(rows);
                continue;
            }
        }
        let shares = block_baseline_mode(node, &b.style).or_else(|| it.content_baseline.filter(|_| is_vertical(node)));
        let cell = (parallel(node) || shares.is_some())
            .then(|| layout_cell(ctx, node, row.or(block).unwrap_or(0.0), Some(ch), WidthMode::FitContent, force_h));
        let (min, mut max) = match &cell {
            Some(c) if parallel(node) => {
                let w = c.frag.size.width + e.margin.horizontal();
                (w, w)
            }
            _ => crate::sizing::outer_intrinsic_widths_in(ctx, node, Some(ch), force_h.map(|h| h - e.pb_height()), ch),
        };
        let mode = shares.filter(|_| participates(it, &g.tracks[1][it.area[1].clone()], &e, true));
        let baseline = cell.as_ref().zip(mode).map(|(c, last)| {
            let (distance, high) = baseline(c, node, m.ws, true, !last);
            // An orthogonal item's synthesized left-edge baseline, measured
            // from the right, depends on the very track being sized. Measure
            // that edge at the minimum contribution as for horizontal rows.
            let distance = if high && !parallel(node) && node.style.box_style.width.is_auto()
                && distance == c.frag.size.width + e.margin.right {
                max = min;
                min - e.margin.left
            } else { distance };
            (high != m.block_rev, distance)
        });
        let value = contribution(it.area[1].clone(), min, max, outer_pb, false, node);
        out.push(subgrid::RowValue { value, baseline });
    }
    let count = g.tracks[1].len();
    subgrid::baseline_values(g, 1, out, &mut vec![f32::NEG_INFINITY; count], &mut vec![f32::NEG_INFINITY; count])
}

/// The border-box height an item stretches to on the inline (y) axis.
fn stretch_height(node: &BoxNode<'_>, bs: &makepad_web_css::BoxStyle, area_h: f32, e: &crate::bfc::BoxEdges) -> Option<f32> {
    let s = &node.style.box_style;
    let js = au::resolve_justify_self(s, bs);
    (stretches(js, node) && matches!(s.height, makepad_web_css::LengthOrAuto::Auto) && !e.auto[0] && !e.auto[2]).then(|| {
        let (lo, hi) = crate::sizing_l4::stretch_min_max(&s.limits.min_height, &s.limits.max_height, Some(area_h), e.margin.vertical(), e.pb_height(), s.limits.box_sizing);
        clamp(area_h - e.margin.vertical() - e.pb_height(), lo, hi) + e.pb_height()
    })
}

/// Logical self-alignment along an axis whose start is at the high
/// physical edge when `rev`. `left_high` is the line-left side for
/// `left`/`right` on the inline axis; on the block axis they act as `start`.
fn self_align(a: SelfAlign, rev: bool, item_rev: bool, left_high: Option<bool>) -> Align {
    let toward = |high: bool| if high == rev { Align::Start } else { Align::End };
    match a.kw {
        SelfKw::End | SelfKw::FlexEnd | SelfKw::LastBaseline => Align::End,
        SelfKw::Center => Align::Center,
        SelfKw::SelfStart => toward(item_rev),
        SelfKw::SelfEnd => toward(!item_rev),
        SelfKw::Left => left_high.map_or(Align::Start, toward),
        SelfKw::Right => left_high.map_or(Align::Start, |h| toward(!h)),
        _ => Align::Start,
    }
}

/// Sizes and positions the columns along y. An indefinite inline size is the
/// max-content size, or the min-content size under `height: min-content`.
fn inline_axis(
    ctx: &mut Ctx, g: &mut Grid<'_>, b: &BoxNode<'_>, block: Option<f32>, height: Option<f32>, (lo, hi): (f32, f32),
    (align, safe): (Align, bool),
) -> (Positions, [Vec<f32>; 2]) {
    if let Some(axis) = &g.shared[0] {
        if let Some(p) = &axis.positions {
            return (p.clone(), axis.baselines.clone());
        }
    }
    let mut groups = std::array::from_fn(|_| vec![f32::NEG_INFINITY; g.tracks[0].len()]);
    let mut cols = column_values(ctx, g, b, block, &mut groups);
    let min_content = height.is_none() && b.style.box_style.height == makepad_web_css::LengthOrAuto::MinContent;
    size_intrinsic(&mut g.tracks[0], g.gaps[0], &mut cols, u8::from(min_content));
    let height = height.or_else(|| min_content.then(|| clamp(indefinite_size(&g.tracks[0], g.gaps[0], &cols, false), lo, hi)));
    (positions(&mut g.tracks[0], g.gaps[0], height, lo, hi, align, safe, &cols), groups)
}

pub(crate) fn intrinsic_rows(ctx: &mut Ctx, g: &mut Grid<'_>, b: &BoxNode<'_>, inline: Option<f32>) -> Vec<Contribution> {
    let m = GridCoordMap::of(&b.style);
    let (columns, _) = inline_axis(ctx, g, b, None, inline, (0.0, f32::INFINITY), (Align::Start, false));
    row_values(ctx, g, b, m, &columns, None)
}

/// Lays out a vertical grid container's contents: `width` is its block size,
/// `height` its inline size when definite.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout<'a>(
    ctx: &mut Ctx, b: &'a BoxNode<'a>, m: GridCoordMap, width: f32, height: Option<f32>, min_h: f32, max_h: f32,
    padding: EdgeSizes,
) -> Inner<'a> {
    let bs = &b.style.box_style;
    let mut g = Grid::new_bounded(ctx, b, height, Some(width), (min_h, max_h), (0.0, f32::INFINITY));
    g.vertical = true;
    if let Some(axis) = g.lane_axis {
        return crate::grid::lane_layout::layout(ctx, b, g, axis, width, height, min_h, max_h, padding);
    }
    let left_high = left_at_max(m.ws, false);
    let (jc, jc_safe) = au::grid_content_align(au::justify_content(bs), left_high != m.inline_rev, true);
    let (ac, ac_safe) = au::grid_content_align(au::align_content(bs), false, false);
    let (y, inherited_y) = inline_axis(ctx, &mut g, b, Some(width), height, (min_h, max_h), (jc, jc_safe));
    let x = match g.shared[1].as_ref().and_then(|a| a.positions.clone()) {
        Some(p) => p,
        None => {
            let mut rows = row_values(ctx, &g, b, m, &y, Some(width));
            size_intrinsic(&mut g.tracks[1], g.gaps[1], &mut rows, 0);
            positions(&mut g.tracks[1], g.gaps[1], Some(width), 0.0, f32::INFINITY, ac, ac_safe, &rows)
        }
    };

    let mut inner = Inner::empty();
    inner.height = y.extent;
    inner.content_min_height =
        g.tracks[0].iter().filter(|t| !t.collapsed).map(|t| t.base).sum::<f32>() + gutter(&g.tracks[0], g.gaps[0]);
    inner.collapse_through = false;

    // Final pass: lay each item out in its area, then align it.
    let mut cells = Vec::with_capacity(g.items.len());
    let mut y_groups = Groups::default();
    if g.shared[0].is_some() || g.items.iter().any(|it| subgrid::template(it.node, subgrid::ortho::child_axis(&g, it.node, 0)).is_some()) {
        for (end, group) in inherited_y.iter().enumerate() {
            for (track, &distance) in group.iter().enumerate() {
                y_groups.add(&(track..track + 1), m.inline_rev, (distance, (end != 0) != m.inline_rev));
            }
        }
    }
    let mut subgrid_baselines = subgrid::InlineGroups::default();
    for it in &g.items {
        let node = it.node;
        let s = &node.style.box_style;
        let (cw, ch) = (x.size(&it.area[1]), y.size(&it.area[0]));
        let e = subgrid::item_edges(&g, node, ch);
        let force_h = stretch_height(node, bs, ch, &e);
        let al = au::resolve_align_self(s, bs);
        let width_mode = if stretches(al, node) && matches!(s.width, makepad_web_css::LengthOrAuto::Auto) && !e.auto[1] && !e.auto[3] {
            let (lo, hi) = crate::sizing_l4::stretch_min_max(&s.limits.min_width, &s.limits.max_width, Some(cw), e.margin.horizontal(), e.pb_width(), s.limits.box_sizing);
            WidthMode::Forced(clamp(cw - e.margin.horizontal() - e.pb_width(), lo, hi) + e.pb_width())
        } else {
            WidthMode::FitContent
        };
        let cell = if subgrid::template(node, 0).is_some() || subgrid::template(node, 1).is_some() {
            let c = Constraint { cb_width: cw, cb_height: Some(ch), width: width_mode, forced_height: force_h, independent: true };
            let groups = (inherited_y[0].len() == g.tracks[0].len()).then_some((inherited_y[0].as_slice(), inherited_y[1].as_slice()));
            let frag = subgrid::layout_item(ctx, &g, it, &it.area, [Some(&y), Some(&x)], &c, groups).0;
            Cell { frag, lines: None }
        } else {
            layout_cell(ctx, node, cw, Some(ch), width_mode, force_h)
        };
        let x_content = it.content_baseline.filter(|_| is_vertical(node));
        let y_content = it.content_baseline.filter(|_| !is_vertical(node));
        let xm = block_baseline_mode(node, &b.style).or(x_content)
            .filter(|_| subgrid::template(node, subgrid::ortho::child_axis(&g, node, 1)).is_none())
            .filter(|_| participates(it, &g.tracks[1][it.area[1].clone()], &e, true)).map(|last| (last, baseline(&cell, node, m.ws, true, !last)));
        let ym = inline_baseline_mode(node, &b.style).or(y_content).filter(|_| participates(it, &g.tracks[0][it.area[0].clone()], &e, false)).map(|last| (last, baseline(&cell, node, m.ws, false, !last)));
        if let Some((_, d)) = ym { y_groups.add(&it.area[0], m.inline_rev, d); }
        cells.push((cell, xm, ym));
    }
    // Grid §11.6: choose in grid order within the first/last occupied row.
    // Prefer a baseline-sharing item there, even when it is not the first child.
    let sources = [false, true].map(|last| {
        let (index, (item, (cell, _, _))) = g.items.iter().zip(&cells).enumerate()
            .min_by_key(|(index, (it, (_, participation, _)))| {
                let key = |area: &Range<usize>| if last { usize::MAX - area.end } else { area.start };
                let shares_edge = participation.is_some_and(|(end, _)| end == last || it.area[1].len() == 1);
                (key(&it.area[1]), !shares_edge, key(&it.area[0]),
                    if last { usize::MAX - index } else { *index })
            })?;
        let axes = FlexAxes { ws: m.ws, main_x: false, reverse: false, wrap_reverse: false };
        let (offset, _) = item_cross_baseline(&cell.frag, Some(item.node), cell.lines, axes, !last);
        Some((index, offset))
    });
    for (it, (cell, xm, ym)) in g.items.iter().zip(cells) {
        let node = it.node;
        let s = &node.style.box_style;
        let mut f = cell.frag;
        let (cw, ch) = (x.size(&it.area[1]), y.size(&it.area[0]));
        let e = subgrid::item_edges(&g, node, ch);
        let y_content = it.content_baseline.is_some() && !is_vertical(node);
        if let Some((_, d)) = ym.filter(|_| y_content) {
            let grows = s.height.is_auto() && stretch_height(node, bs, ch, &e).is_none();
            pad(&mut f, y_groups.shim(&it.area[0], m.inline_rev, d), false, d.1, grows);
        }
        let item_ws = node.style.inherited.writing_space();
        let free_x = cw - f.size.width - e.margin.horizontal();
        let free_y = ch - f.size.height - e.margin.vertical();
        let axis_offset = |free: f32, rev: bool, baseline: Option<(f32, bool)>,
                           autos: (bool, bool), a: SelfAlign, item_rev: bool, left: Option<bool>| {
            if let Some((shim, high)) = baseline {
                return if high { free - shim } else { shim };
            }
            let (auto_start, auto_end) = if rev { (autos.1, autos.0) } else { autos };
            let align = self_align(a, rev, item_rev, left);
            let logical = margin_offset(free, auto_start, auto_end, align, a.safe, false);
            GridCoordMap::project(free, logical, rev)
        };
        let horizontal_metric = xm.map(|(_, (distance, high))| {
            let end = high != m.block_rev;
            let track = if end { it.area[1].end - 1 } else { it.area[1].start };
            (track, end, distance)
        });
        let x_content = it.content_baseline.filter(|_| is_vertical(node)).map(|_| {
            s.width.is_auto() && !stretches(au::resolve_align_self(s, bs), node)
        });
        subgrid_baselines.collect_measured(horizontal_metric, x_content, inner.children.len(), &mut f);
        // Shared physical-x shims are applied after gathering the subgrid descendants.
        let dx = axis_offset(free_x, m.block_rev, xm.filter(|_| x_content.is_none()).map(|(_, (_, high))| (0.0, high)), (e.auto[3], e.auto[1]),
            au::resolve_align_self(s, bs), start_at_max(item_ws, true), None);
        let y_baseline = ym.filter(|_| !y_content).map(|(_, d)| (y_groups.shim(&it.area[0], m.inline_rev, d), d.1));
        let dy = axis_offset(free_y, m.inline_rev, y_baseline, (e.auto[0], e.auto[2]),
            au::resolve_justify_self(s, bs), start_at_max(item_ws, false), Some(left_at_max(m.ws, false)));
        let px = GridCoordMap::place(&x, &it.area[1], m.block_rev);
        let py = GridCoordMap::place(&y, &it.area[0], m.inline_rev);
        f.pos = Point::new(px + e.margin.left + dx, py + e.margin.top + dy);
        f.grid_area_size = Some(makepad_web_types::Size::new(cw, ch));
        inner.children.push(f);
    }
    // The line layout that holds the grid aligns along y: export the
    // alphabetic baselines of the items at the inline-start and -end edges.
    let pick = |last: bool| {
        let key = |it: &crate::grid_place::Item<'_>| if last { (it.area[0].end, it.area[1].end) } else { (usize::MAX - it.area[0].start, usize::MAX - it.area[1].start) };
        let (_, f) = g.items.iter().zip(&inner.children).max_by_key(|(it, _)| key(it))?;
        let bl = if last { f.last_baseline } else { f.first_baseline };
        Some(f.pos.y + bl.unwrap_or(f.size.height))
    };
    (inner.first_baseline, inner.last_baseline) = (pick(false), pick(true));
    let exported_baselines = subgrid_baselines.align(&g, &mut inner);
    inner.gap_rules = crate::gap_rules::grid(&g, [&y, &x]);
    let used_tracks = g.record_tracks(&mut inner);
    abspos(&mut inner, b, m, &x, &y, &g, padding, used_tracks);
    if let Some(info) = &mut inner.grid_abspos {
        info.inline = exported_baselines;
        info.block_baselines = sources.map(|source| source.map(|(index, offset)| inner.children[index].pos.x + offset));
    }
    inner
}

/// Min-content and max-content block sizes (physical widths) of a vertical
/// grid. Both are its content block size (CSS Sizing 3 §5.1): rows sized from
/// their contributions at the grid's inline size.
pub(crate) fn intrinsic_widths<'a>(
    ctx: &mut Ctx, b: &'a BoxNode<'a>, m: GridCoordMap, own_h: Option<f32>, w_bounds: (f32, f32), h_bounds: (f32, f32),
) -> (f32, f32) {
    let mut g = Grid::new_bounded(ctx, b, own_h, None, h_bounds, w_bounds);
    g.vertical = true;
    if g.lane_axis == Some(0) {
        return crate::grid::lane_layout::intrinsic_stacking_widths(ctx, b, &mut g, own_h, h_bounds);
    }
    if g.lane_axis == Some(1) {
        let w = crate::grid::lane_layout::intrinsic_row_width(ctx, &mut g, own_h, w_bounds);
        return (w, w);
    }
    let (y, _) = inline_axis(ctx, &mut g, b, None, own_h, h_bounds, (Align::Start, false));
    let mut rows = row_values(ctx, &g, b, m, &y, None);
    size_intrinsic(&mut g.tracks[1], g.gaps[1], &mut rows, 0);
    let x = positions(&mut g.tracks[1], g.gaps[1], None, w_bounds.0, w_bounds.1, Align::Start, false, &rows);
    (x.extent, x.extent)
}

/// Out-of-flow children: static-position alignment in the grid's axes, and
/// the grid-area containing blocks of every descendant whose containing block
/// is this grid (Grid 1 §9.1).
pub(crate) fn abspos<'a>(inner: &mut Inner<'a>, b: &'a BoxNode<'a>, m: GridCoordMap, x: &Positions, y: &Positions, g: &Grid<'_>, padding: EdgeSizes, used: crate::grid::UsedGridTracks) {
    let bs = &b.style.box_style;
    let grid_is_cb = bs.positioned_containing_block() || bs.establishes_abs_cb();
    let left_high = left_at_max(m.ws, false);
    for child in b.children.iter().filter(|c| c.is_out_of_flow()) {
        let cs = &child.style.box_style;
        let item_ws = child.style.inherited.writing_space();
        let factor = |a: SelfAlign, rev: bool, item_rev: bool, left: Option<bool>| {
            let f = match self_align(a, rev, item_rev, left) {
                Align::End => 1.0,
                Align::Center => 0.5,
                _ => 0.0,
            };
            let physical = if rev { 1.0 - f } else { f };
            (physical, a.safe.then_some(if rev { 1.0 } else { 0.0 }))
        };
        let (fx, safe_x) = factor(au::resolve_align_self(cs, bs), m.block_rev, start_at_max(item_ws, true), None);
        let (fy, safe_y) = factor(au::resolve_justify_self(cs, bs), m.inline_rev, start_at_max(item_ws, false), Some(left_high));
        let mut p = AbsPending::new(child, Point::ZERO);
        p.static_align = Some(StaticAlign {
            rect: Rect::new(0.0, 0.0, x.extent, y.extent), x: fx, y: fy, align_in_cb: grid_is_cb, safe_x, safe_y,
        });
        p.rtl_static = m.ws.dir == makepad_web_css::Direction::Rtl;
        inner.abs.push(p);
    }
    inner.grid_abspos = Some(Box::new(GridAbsInfo {
        block_baselines: [None; 2],
        used_all_tracks: used.0,
        used_explicit_range: used.1,
        inline: subgrid::InlineGroups::default(),
        x_start: x.start.clone(),
        x_end: x.end.clone(),
        y_start: y.start.clone(),
        y_end: y.end.clone(),
        explicit: g.explicit.clone(),
        names: g.names.clone(),
        padding,
        width: x.extent,
        height: y.extent,
        rtl: m.inline_rev,
        vertical: Some(m.block_rev),
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{Direction, WritingMode};

    #[test]
    fn coordinate_map_follows_writing_mode_and_direction() {
        let map = |mode, rtl| {
            let m = GridCoordMap::from_ws(WritingSpace::new(mode, if rtl { Direction::Rtl } else { Direction::Ltr }));
            (m.inline_rev, m.block_rev)
        };
        assert_eq!(map(WritingMode::VerticalRl, false), (false, true), "vertical-rl: columns from the top, rows from the right");
        assert_eq!(map(WritingMode::VerticalLr, false), (false, false), "vertical-lr: rows from the left");
        assert_eq!(map(WritingMode::VerticalLr, true), (true, false), "rtl columns start at the bottom");
        assert_eq!(map(WritingMode::SidewaysLr, false), (true, false), "sideways-lr columns start at the bottom");
        assert_eq!(map(WritingMode::SidewaysRl, true), (true, true));
        let p = Positions { spacing: 0.0, start: vec![0.0, 10.0], end: vec![10.0, 30.0], extent: 50.0 };
        assert_eq!(GridCoordMap::place(&p, &(1..2), false), 10.0);
        assert_eq!(GridCoordMap::place(&p, &(1..2), true), 20.0, "track 1 of a reversed axis ends 20px from the far edge");
        assert_eq!(GridCoordMap::project(8.0, 2.0, true), 6.0, "a logical start offset counts from the high edge");
    }
}
