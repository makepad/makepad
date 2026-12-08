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
use crate::bfc::{box_edges, clamp, content_size, layout_box, min_max, Constraint, Ctx, Inner, WidthMode};
use crate::box_tree::{BoxKind, BoxNode};
use crate::grid::{definite_row_span_height, margin_offset, non_stretch_replaced, scrolls_axis, Grid};
use crate::grid_place::GridAbsInfo;
use crate::grid::baseline::participates;
use crate::grid_size::{gutter, indefinite_size, positions, size_intrinsic, Align, Contribution, Positions};
use crate::grid_subgrid as subgrid;
use crate::paintable::{AbsPending, Frag, PaintContent, StaticAlign};
use crate::writing_flex_pos::{cross_baseline, left_at_max, start_at_max, FlexAxes, VerticalItem};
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

/// The writing space of a grid container whose columns run vertically, when
/// this module lays it out. A subgrid is laid out here when it shares the
/// writing space of the vertical grid it inherits from (its axes are then
/// parallel); orthogonal subgrids and `grid-lanes` keep the shared path.
pub(crate) fn vertical_grid(b: &BoxNode<'_>) -> Option<GridCoordMap> {
    let m = GridCoordMap::of(&b.style);
    let subgridded = |n: &BoxNode<'_>| subgrid::template(n, 0).is_some() || subgrid::template(n, 1).is_some();
    if !m.ws.inline_is_y()
        || crate::grid::lanes::axis(&b.style.box_style).is_some()
        || subgrid::current(b).iter().flatten().any(|a| !a.vertical)
        || b.children.iter().any(|c| {
            subgridded(c) && (GridCoordMap::of(&c.style) != m || crate::grid::lanes::axis(&c.style.box_style).is_some())
        })
    {
        return None;
    }
    Some(m)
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
    if !parallel(node) {
        return None;
    }
    let e = box_edges(&node.style, c.cb_width);
    let s = &node.style.box_style;
    let stretch = c.forced_height.map(|h| (h - e.pb_height()).max(0.0));
    let v = VerticalItem::measure(ctx, node, &e, c.cb_height, c.cb_height.unwrap_or(f32::INFINITY), stretch)?;
    if c.forced_height.is_none() && s.height.is_auto() {
        c.forced_height = Some(v.inline() + e.pb_height());
    }
    if matches!(c.width, WidthMode::FitContent) && s.width.is_auto() {
        let (lo, hi) = min_max(&s.min_width, &s.max_width, Some(c.cb_width), e.pb_width(), s.box_sizing);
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

/// Lays out an item in a `cb_w` × `cb_h` grid area.
fn layout_cell<'a>(
    ctx: &mut Ctx, node: &'a BoxNode<'a>, cb_w: f32, cb_h: Option<f32>, width: WidthMode, forced_height: Option<f32>,
) -> Cell<'a> {
    let mut c = Constraint { cb_width: cb_w, cb_height: cb_h, width, forced_height, independent: true };
    let lines = fit_vertical_lines(ctx, node, &mut c);
    Cell { frag: layout_box(ctx, node, &c), lines }
}

fn is_form(node: &BoxNode<'_>) -> bool {
    matches!(&node.kind, BoxKind::Replaced(r) if matches!(r.content, PaintContent::Form(_)))
}

/// Whether `normal` self-alignment stretches the item (CSS Align 3 §6.1).
fn normal_stretches(node: &BoxNode<'_>) -> bool {
    !non_stretch_replaced(node) && node.style.box_style.aspect_ratio.effective(None).is_none()
}

fn stretches(a: SelfAlign, node: &BoxNode<'_>) -> bool {
    a.kw == SelfKw::Stretch || (a.kw == SelfKw::Normal && normal_stretches(node))
}

/// Contribution with the automatic minimum of CSS Grid 1 §6.6 along one axis.
fn contribution(span: Range<usize>, min: f32, max: f32, outer_pb: f32, axis_y: bool, node: &BoxNode<'_>) -> Contribution {
    let s = &node.style.box_style;
    let e = box_edges(&node.style, 0.0);
    let (size, min_size, pb, ov) = if axis_y {
        (&s.height, &s.min_height, e.pb_height(), s.overflow_y)
    } else {
        (&s.width, &s.min_width, e.pb_width(), s.overflow_x)
    };
    let scrolls = !is_form(node) && scrolls_axis(ov);
    let auto_min = if content_size(size, None, pb, s.box_sizing).is_some() {
        min
    } else if min_size.is_auto() {
        if scrolls { outer_pb } else { min }
    } else {
        content_size(min_size, None, pb, s.box_sizing).map_or(outer_pb, |v| v + outer_pb)
    };
    let is_auto_min = min_size.is_auto() && !scrolls && (size.is_auto() || size.has_percent());
    Contribution { span, auto_min, outer_pb, is_auto_min, min, max }
}

/// Column (inline, physical y) contributions. `block` is the grid's block
/// size, the fallback row estimate for orthogonal items (Grid 2 §12.1).
fn column_values(ctx: &mut Ctx, g: &Grid<'_>, b: &BoxNode<'_>, block: Option<f32>) -> Vec<Contribution> {
    let bs = &b.style.box_style;
    let mut out = Vec::with_capacity(g.items.len());
    let collect = g.items.iter().any(|it| it.inline_baseline.is_some());
    let mut fragments = Vec::new();
    for it in &g.items {
        let node = it.node;
        let s = &node.style.box_style;
        let e = box_edges(&node.style, 0.0);
        let outer_pb = e.pb_height() + e.margin.vertical();
        let (lo, hi) = min_max(&s.min_height, &s.max_height, None, e.pb_height(), s.box_sizing);
        let row = definite_row_span_height(g, &it.area[1], block, bs.align_content);
        let (min, max) = if let Some(h) = content_size(&s.height, None, e.pb_height(), s.box_sizing) {
            let h = clamp(h, lo, hi) + outer_pb;
            (h, h)
        } else if let Some(v) = parallel(node).then(|| VerticalItem::measure(ctx, node, &e, None, f32::INFINITY, None)).flatten() {
            (clamp(v.min_inline, lo, hi) + outer_pb, clamp(v.max_inline, lo, hi) + outer_pb)
        } else {
            let cb_w = row.or(block).unwrap_or(ctx.viewport.width);
            let width = match row.filter(|_| stretches(au::resolve_align_self(s, bs), node) && s.width.is_auto()) {
                Some(w) => {
                    let (wl, wh) = min_max(&s.min_width, &s.max_width, Some(w), e.pb_width(), s.box_sizing);
                    WidthMode::Forced(clamp(w - e.margin.horizontal() - e.pb_width(), wl, wh) + e.pb_width())
                }
                None => WidthMode::FitContent,
            };
            let h = layout_cell(ctx, node, cb_w, None, width, None).frag.size.height + e.margin.vertical();
            (h, h)
        };
        if collect {
            let measured = it.inline_baseline.and_then(|_| {
                if !participates(it, &g.tracks[0][it.area[0].clone()], &e, false) { return None; }
                let cb_w = row.or(block).unwrap_or(ctx.viewport.width);
                Some(layout_cell(ctx, node, cb_w, None, WidthMode::FitContent, None).frag)
            });
            fragments.push(measured);
        }
        out.push(contribution(it.area[0].clone(), min, max, outer_pb, true, node));
    }
    if collect {
        let (shims, _) = crate::grid::baseline::compute_baseline_shims(g, 0, &fragments, g.tracks[0].len());
        for (c, shim) in out.iter_mut().zip(shims) { c.add_outer(shim); }
    }
    out
}

/// Baseline of a laid-out item along one physical axis: its distance from the
/// group's alignment edge (margin box) and whether that edge is the high one.
fn baseline(cell: &Cell<'_>, ws: WritingSpace, x: bool, first: bool) -> (f32, bool) {
    let axes = FlexAxes { ws, main_x: !x, reverse: false, wrap_reverse: false };
    let (pos, high) = cross_baseline(&cell.frag, cell.lines, axes, first);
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
    fn key(area: &Range<usize>, last: bool, high: bool) -> (usize, usize) {
        (if last { area.end - 1 } else { area.start }, usize::from(high))
    }

    fn add(&mut self, area: &Range<usize>, last: bool, (d, high): (f32, bool)) {
        let (t, k) = Self::key(area, last, high);
        if self.0.len() <= t {
            self.0.resize(t + 1, [f32::NEG_INFINITY; 2]);
        }
        self.0[t][k] = self.0[t][k].max(d);
    }

    /// The shim that moves an item's baseline onto its group's.
    fn shim(&self, area: &Range<usize>, last: bool, (d, high): (f32, bool)) -> f32 {
        let (t, k) = Self::key(area, last, high);
        self.0.get(t).map_or(0.0, |g| (g[k] - d).max(0.0))
    }
}

/// Row (block, physical x) contributions at the resolved column sizes `y`,
/// with baseline shims added (Grid 2 §12.5 step 2).
fn row_values(ctx: &mut Ctx, g: &Grid<'_>, b: &BoxNode<'_>, m: GridCoordMap, y: &Positions, block: Option<f32>) -> Vec<Contribution> {
    let bs = &b.style.box_style;
    let mut out = Vec::with_capacity(g.items.len());
    let mut groups = Groups::default();
    let mut metrics = Vec::with_capacity(g.items.len());
    for it in &g.items {
        let node = it.node;
        let ch = y.size(&it.area[0]);
        let e = box_edges(&node.style, 0.0);
        let force_h = stretch_height(node, bs, ch, &e);
        let outer_pb = e.pb_width() + e.margin.horizontal();
        let row = definite_row_span_height(g, &it.area[1], block, bs.align_content);
        let cell = (parallel(node) || block_baseline_mode(node, &b.style).is_some())
            .then(|| layout_cell(ctx, node, row.or(block).unwrap_or(0.0), Some(ch), WidthMode::FitContent, force_h));
        let (min, max) = match &cell {
            Some(c) if parallel(node) => {
                let w = c.frag.size.width + e.margin.horizontal();
                (w, w)
            }
            _ => crate::sizing::outer_intrinsic_widths_with_height(ctx, node, Some(ch), force_h.map(|h| h - e.pb_height())),
        };
        let mode = block_baseline_mode(node, &b.style).filter(|_| participates(it, &g.tracks[1][it.area[1].clone()], &e, true));
        let metric = cell.as_ref().zip(mode).map(|(c, last)| (last, baseline(c, m.ws, true, !last)));
        if let Some((last, d)) = metric {
            groups.add(&it.area[1], last, d);
        }
        metrics.push(metric);
        out.push(contribution(it.area[1].clone(), min, max, outer_pb, false, node));
    }
    for ((v, metric), it) in out.iter_mut().zip(&metrics).zip(&g.items) {
        if let Some((last, d)) = *metric {
            let shim = groups.shim(&it.area[1], last, d);
            v.add_outer(shim);
        }
    }
    out
}

/// The border-box height an item stretches to on the inline (y) axis.
fn stretch_height(node: &BoxNode<'_>, bs: &makepad_web_css::BoxStyle, area_h: f32, e: &crate::bfc::BoxEdges) -> Option<f32> {
    let s = &node.style.box_style;
    let js = au::resolve_justify_self(s, bs);
    (stretches(js, node) && s.height.is_auto() && !e.auto[0] && !e.auto[2]).then(|| {
        let (lo, hi) = min_max(&s.min_height, &s.max_height, Some(area_h), e.pb_height(), s.box_sizing);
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
) -> Positions {
    if let Some(p) = g.shared[0].as_ref().and_then(|a| a.positions.clone()) {
        return p;
    }
    let mut cols = column_values(ctx, g, b, block);
    let min_content = height.is_none() && b.style.box_style.height == makepad_web_css::LengthOrAuto::MinContent;
    size_intrinsic(&mut g.tracks[0], g.gaps[0], &mut cols, u8::from(min_content));
    let height = height.or_else(|| min_content.then(|| clamp(indefinite_size(&g.tracks[0], g.gaps[0], &cols, false), lo, hi)));
    positions(&mut g.tracks[0], g.gaps[0], height, lo, hi, align, safe, &cols)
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
    let left_high = left_at_max(m.ws, false);
    let (jc, jc_safe) = au::grid_content_align(au::justify_content(bs), left_high != m.inline_rev, true);
    let (ac, ac_safe) = au::grid_content_align(au::align_content(bs), false, false);
    let y = inline_axis(ctx, &mut g, b, Some(width), height, (min_h, max_h), (jc, jc_safe));
    let x = match g.shared[1].as_ref().and_then(|a| a.positions.clone()) {
        Some(p) => p,
        None => {
            let mut rows = row_values(ctx, &g, b, m, &y, Some(width));
            size_intrinsic(&mut g.tracks[1], g.gaps[1], &mut rows, 0);
            positions(&mut g.tracks[1], g.gaps[1], Some(width), 0.0, f32::INFINITY, ac, ac_safe, &rows)
        }
    };

    let mut inner = Inner::empty();
    let used = |axis: usize| g.tracks[axis][g.explicit[axis].clone()].iter().map(|t| t.base).collect();
    inner.grid_tracks = Some((used(0), used(1)));
    inner.height = y.extent;
    inner.content_min_height =
        g.tracks[0].iter().filter(|t| !t.collapsed).map(|t| t.base).sum::<f32>() + gutter(&g.tracks[0], g.gaps[0]);
    inner.collapse_through = false;

    // Final pass: lay each item out in its area, then align it.
    let mut cells = Vec::with_capacity(g.items.len());
    let (mut x_groups, mut y_groups) = (Groups::default(), Groups::default());
    for it in &g.items {
        let node = it.node;
        let s = &node.style.box_style;
        let (cw, ch) = (x.size(&it.area[1]), y.size(&it.area[0]));
        let e = box_edges(&node.style, cw);
        let force_h = stretch_height(node, bs, ch, &e);
        let al = au::resolve_align_self(s, bs);
        let width_mode = if stretches(al, node) && s.width.is_auto() && !e.auto[1] && !e.auto[3] {
            let (lo, hi) = min_max(&s.min_width, &s.max_width, Some(cw), e.pb_width(), s.box_sizing);
            WidthMode::Forced(clamp(cw - e.margin.horizontal() - e.pb_width(), lo, hi) + e.pb_width())
        } else {
            WidthMode::FitContent
        };
        let cell = if subgrid::template(node, 0).is_some() || subgrid::template(node, 1).is_some() {
            let c = Constraint { cb_width: cw, cb_height: Some(ch), width: width_mode, forced_height: force_h, independent: true };
            let frag = subgrid::layout_item(ctx, &g, it, &it.area, [Some(&y), Some(&x)], &c, None).0;
            Cell { frag, lines: None }
        } else {
            layout_cell(ctx, node, cw, Some(ch), width_mode, force_h)
        };
        let xm = block_baseline_mode(node, &b.style).filter(|_| participates(it, &g.tracks[1][it.area[1].clone()], &e, true)).map(|last| (last, baseline(&cell, m.ws, true, !last)));
        let ym = inline_baseline_mode(node, &b.style).filter(|_| participates(it, &g.tracks[0][it.area[0].clone()], &e, false)).map(|last| (last, baseline(&cell, m.ws, false, !last)));
        if let Some((last, d)) = xm { x_groups.add(&it.area[1], last, d); }
        if let Some((last, d)) = ym { y_groups.add(&it.area[0], last, d); }
        cells.push((cell, xm, ym));
    }
    for (it, (cell, xm, ym)) in g.items.iter().zip(cells) {
        let node = it.node;
        let s = &node.style.box_style;
        let mut f = cell.frag;
        let (cw, ch) = (x.size(&it.area[1]), y.size(&it.area[0]));
        let e = box_edges(&node.style, cw);
        let item_ws = node.style.inherited.writing_space();
        let free_x = cw - f.size.width - e.margin.horizontal();
        let free_y = ch - f.size.height - e.margin.vertical();
        let axis_offset = |free: f32, rev: bool, metric: Option<(bool, (f32, bool))>, groups: &Groups, area: &Range<usize>,
                           autos: (bool, bool), a: SelfAlign, item_rev: bool, left: Option<bool>| {
            if let Some((last, (d, high))) = metric {
                let shim = groups.shim(area, last, (d, high));
                return if high { free - shim } else { shim };
            }
            let (auto_start, auto_end) = if rev { (autos.1, autos.0) } else { autos };
            let align = self_align(a, rev, item_rev, left);
            let logical = margin_offset(free, auto_start, auto_end, align, a.safe, false);
            GridCoordMap::project(free, logical, rev)
        };
        let dx = axis_offset(free_x, m.block_rev, xm, &x_groups, &it.area[1], (e.auto[3], e.auto[1]),
            au::resolve_align_self(s, bs), start_at_max(item_ws, true), None);
        let dy = axis_offset(free_y, m.inline_rev, ym, &y_groups, &it.area[0], (e.auto[0], e.auto[2]),
            au::resolve_justify_self(s, bs), start_at_max(item_ws, false), Some(left_at_max(m.ws, false)));
        let px = GridCoordMap::place(&x, &it.area[1], m.block_rev);
        let py = GridCoordMap::place(&y, &it.area[0], m.inline_rev);
        f.pos = Point::new(px + e.margin.left + dx, py + e.margin.top + dy);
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
    abspos(&mut inner, b, m, &x, &y, &g, padding);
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
    let y = inline_axis(ctx, &mut g, b, None, own_h, h_bounds, (Align::Start, false));
    let mut rows = row_values(ctx, &g, b, m, &y, None);
    size_intrinsic(&mut g.tracks[1], g.gaps[1], &mut rows, 0);
    let x = positions(&mut g.tracks[1], g.gaps[1], None, w_bounds.0, w_bounds.1, Align::Start, false, &rows);
    (x.extent, x.extent)
}

/// Out-of-flow children: static-position alignment in the grid's axes, and
/// the grid-area containing blocks of every descendant whose containing block
/// is this grid (Grid 1 §9.1).
fn abspos<'a>(inner: &mut Inner<'a>, b: &'a BoxNode<'a>, m: GridCoordMap, x: &Positions, y: &Positions, g: &Grid<'_>, padding: EdgeSizes) {
    let bs = &b.style.box_style;
    let grid_is_cb = bs.position != makepad_web_css::Position::Static || bs.establishes_abs_cb();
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
