#![forbid(unsafe_code)]
//! CSS Grid 2 §9. A subgrid has ordinary grid items, but a shared axis has
//! exactly the lines of the item's parent span. During sizing, project its
//! descendants onto that span. During layout, slice the resolved geometry.
use makepad_compact_str::CompactStr;
use crate::bfc::{box_edges, layout_box, Constraint, Ctx, WidthMode};
use crate::box_tree::{BoxKind, BoxNode};
use crate::grid::{lanes, Grid};
use crate::grid_place::{Item, Request};
use crate::grid_size::{column_value, Contribution, Maximum, Minimum, Positions, Track};
use crate::measure_cache::{self, Entry, MeasureKey, MeasureVal};
use crate::paintable::Frag;
use makepad_web_css::{AlignContent, AlignItems, Direction, JustifyItems, PropId};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

#[path = "grid_subgrid_ortho.rs"]
pub(crate) mod ortho;

pub(crate) type SharedAxes = [Option<Rc<SubgridAxis>>; 2];
type Baselines<'a> = (&'a [f32], &'a [f32]);

#[derive(PartialEq)]
pub(crate) struct SubgridAxis {
    pub tracks: Vec<Track>,
    pub positions: Option<Positions>,
    pub names: Vec<(CompactStr, usize)>,
    pub areas: Vec<(CompactStr, Range<usize>)>,
    pub gap: f32,
    parent_span: Range<usize>,
    reverse: bool,
    mbp: [f32; 2],
    half_delta: f32,
    pub(crate) baselines: [Vec<f32>; 2],
    measured_rows: RefCell<Vec<RowValue>>,
}

/// A row sizing pass returns projected tracks in addition to the item size.
/// Keep the last result with its inherited axes, including line names, gaps,
/// positions and baseline groups. The output buffers on those axes are drained.
pub(crate) struct RowProbe {
    key: MeasureKey,
    axes: SharedAxes,
    nested: bool,
    value: MeasureVal,
    rows: Vec<RowValue>,
}

pub(crate) fn template<'a>(node: &'a BoxNode<'_>, axis: usize) -> Option<&'a str> {
    if !matches!(node.kind, BoxKind::Grid) {
        return None;
    }
    let s = &node.style.box_style;
    if node.is_out_of_flow() || s.is_size_container() {
        return None;
    }
    let ext = s.ext.as_ref()?;
    if ext.extra(PropId::Contain).is_some_and(|css| css.split_ascii_whitespace()
        .any(|v| matches!(v, "layout" | "paint" | "strict" | "content")))
        || matches!(ext.extra(PropId::ContentVisibility), Some("auto" | "hidden")) {
        return None;
    }
    let prop = [PropId::GridTemplateColumns, PropId::GridTemplateRows][axis];
    ext.extra(prop)?
        .strip_prefix("subgrid")
        .filter(|_| lanes::axis(s).is_none_or(|a| a == axis))
}

/// A subgrid on either axis: its layout reads its parent's tracks through the inherited binding.
pub(crate) fn is_subgrid(node: &BoxNode<'_>) -> bool {
    template(node, 0).is_some() || template(node, 1).is_some()
}

/// Auto margins on an inherited axis resolve to zero during both sizing and alignment.
pub(crate) fn item_edges(g: &Grid<'_>, node: &BoxNode<'_>, inline_size: f32) -> crate::sizing::BoxEdges {
    let mut e = box_edges(&node.style, inline_size);
    if !matches!(node.kind, BoxKind::Grid) || !e.auto.iter().any(|&a| a) { return e; }
    for (axis, (start, end)) in [(usize::from(g.vertical), (3, 1)), (usize::from(!g.vertical), (0, 2))] {
        if g.lane_axis.is_none_or(|a| a == axis) && template(node, ortho::child_axis(g, node, axis)).is_some() {
            e.auto[start] = false;
            e.auto[end] = false;
        }
    }
    e
}

// The common box-sizing entry point can enter grid layout more than once
// (e.g. aspect-ratio reflow). Keep the inherited axes live for that box's
// entire call. Key by the live box's identity, including for anonymous boxes.
// Nesting and unwinding restore the caller; no layout state survives the call.
type Binding = (usize, SharedAxes);
thread_local! { static INHERITED: Cell<Option<Binding>> = const { Cell::new(None) }; }

struct Restore(Option<Binding>);
impl Drop for Restore {
    fn drop(&mut self) {
        INHERITED.set(self.0.take());
    }
}

fn with_axes<R>(node: &BoxNode<'_>, axes: SharedAxes, f: impl FnOnce() -> R) -> R {
    let _restore = Restore(INHERITED.replace(Some((std::ptr::from_ref(node).addr(), axes))));
    crate::measure_cache::with_grid_axes(node, f)
}

pub(crate) fn current(node: &BoxNode<'_>) -> SharedAxes {
    if node.style.box_style.ext.is_none() { return Default::default(); }
    let binding = Restore(INHERITED.take());
    binding.0.as_ref().filter(|b| b.0 == std::ptr::from_ref(node).addr())
        .map(|b| b.1.clone()).unwrap_or_default()
}

pub(crate) fn clip(r: Range<usize>, count: usize) -> Range<usize> {
    r.start.min(count - 1)..r.end.clamp(1, count)
}

pub(crate) fn clamp_request(req: &mut Request, count: usize) {
    if let Some(start) = req.start {
        let end = (start + req.count as i32).clamp(1, count as i32);
        let start = start.clamp(0, count as i32 - 1);
        req.start = Some(start);
        req.count = (end - start) as usize;
    } else {
        req.count = req.count.min(count);
    }
}

/// The CSS parser provides a canonical list of bracket groups and one-level
/// repeats. Reserve the suffix before expanding auto-fill. Even an empty
/// bracket consumes one line, and an auto-repeat can have zero repetitions.
fn add_names(mut css: &str, lines: usize, names: &mut Vec<(CompactStr, usize)>) {
    fn brackets(css: &str) -> impl Iterator<Item = &str> {
        css.split('[')
            .skip(1)
            .filter_map(|s| s.split_once(']').map(|(names, _)| names))
    }
    let mut parts = Vec::new();
    let mut fixed = 0usize;
    while !css.trim_start().is_empty() {
        css = css.trim_start();
        let (count, group, rest) = if let Some(args) = css.strip_prefix("repeat(") {
            let Some((args, rest)) = args.split_once(')') else {
                break;
            };
            let Some((n, group)) = args.split_once(',') else { break };
            (n.parse::<usize>().ok(), group, rest)
        } else {
            let Some(end) = css.find(']') else { break };
            (Some(1), &css[..=end], &css[end + 1..])
        };
        let groups: Vec<_> = brackets(group).collect();
        if let Some(n) = count {
            fixed = fixed.saturating_add(n.saturating_mul(groups.len()));
        }
        parts.push((count, groups));
        css = rest;
    }
    let mut line = 0;
    for (count, groups) in parts {
        if groups.is_empty() {
            continue;
        }
        let count = count.unwrap_or_else(|| lines.saturating_sub(fixed) / groups.len());
        let slots = count.saturating_mul(groups.len()).min(lines - line);
        for group in groups.iter().cycle().take(slots) {
            names.extend(group.split_whitespace().map(|name| (name.into(), line)));
            line += 1;
        }
    }
}

impl SubgridAxis {
    fn project(&self, span: &Range<usize>) -> Range<usize> {
        if self.reverse {
            self.parent_span.end - span.end..self.parent_span.end - span.start
        } else {
            self.parent_span.start + span.start..self.parent_span.start + span.end
        }
    }

    fn edges(&self, span: &Range<usize>) -> [f32; 2] {
        [
            if span.start == 0 { self.mbp[0] } else { self.half_delta },
            if span.end == self.tracks.len() {
                self.mbp[1]
            } else {
                self.half_delta
            },
        ]
    }

    fn project_value(&self, v: &mut Contribution) -> [f32; 2] {
        let edges = self.edges(&v.span);
        v.add_outer(edges[0] + edges[1]);
        v.span = self.project(&v.span);
        edges
    }

    /// For an unoccupied edge, span the intervening empty tracks and the
    /// nearest occupied track. Items at an occupied edge already have its MBP.
    fn placeholders<'a>(&self, values: impl Iterator<Item = &'a Contribution> + Clone, nested: bool) -> Vec<Contribution> {
        let n = self.tracks.len();
        let mut out = Vec::new();
        let nearest = values
            .clone()
            .fold(n..0, |span, v| span.start.min(v.span.start)..span.end.max(v.span.end));
        // A subgrid also contributes its own box as if it were empty. Its
        // border/padding occupy the edge tracks even with no child at that edge.
        let empty_nested = nearest.is_empty() && nested;
        let interior = if empty_nested { self.half_delta } else { 0.0 };
        let count = if empty_nested { n } else { n.min(2) };
        for index in 0..count {
            let k = if !empty_nested && index == 1 { n - 1 } else { index };
            let size = ((if k == 0 { self.mbp[0] } else { interior })
                + if k + 1 == n { self.mbp[1] } else { interior }).max(0.0);
            if size > 0.0 || empty_nested {
                let span = k..k + 1;
                out.push(Contribution {
                    span: self.project(&span),
                    auto_min: size,
                    min: size,
                    max: size,
                    outer_pb: size,
                    is_auto_min: false,
                });
            }
        }
        if nearest.is_empty() {
            return out;
        }
        for end in [false, true] {
            if (if end { nearest.end == n } else { nearest.start == 0 }) || self.mbp[usize::from(end)] == 0.0 {
                continue;
            }
            let mut hypothetical = std::collections::BTreeMap::new();
            for v in values.clone() {
                let mut v = v.clone();
                if end {
                    if v.span.end != nearest.end {
                        continue;
                    }
                    v.span.end = n;
                } else {
                    if v.span.start != nearest.start {
                        continue;
                    }
                    v.span.start = 0;
                }
                self.project_value(&mut v);
                lanes::group(&mut hypothetical, v.span.len(), v);
            }
            out.extend(hypothetical.into_values());
        }
        out
    }
}

fn axes_for(
    parent: &Grid<'_>,
    item: &Item<'_>,
    area: &[Range<usize>; 2],
    positions: [Option<&Positions>; 2],
    cb_width: f32,
    groups: Option<Baselines<'_>>,
) -> SharedAxes {
    let node = item.node;
    std::array::from_fn(|child_axis| {
        let i = ortho::child_axis(parent, node, child_axis);
        let projection = ortho::project_subgrid_axis(parent, node, i, cb_width)?;
        let css = template(node, projection.child_axis)?;
        let span = area[projection.parent_axis].clone();
        let n = span.len();
        let (reverse, mbp) = (projection.reverse, projection.mbp);
        let s = &node.style.box_style;
        let gap_value = if child_axis == 0 { &s.limits.column_gap } else { &s.limits.row_gap };
        let parent_gap = parent.gaps[i];
        let basis = positions[i].map(|p| (p.size(&span) - mbp[0] - mbp[1]).max(0.0));
        let inherited_gap = projection.inherited_gap;
        let gap = if inherited_gap {
            parent_gap
        } else {
            gap_value.resolve(basis.unwrap_or(0.0)).max(0.0)
        };
        let half_delta = if basis.is_some() { (gap - parent_gap) * 0.5 } else { projection.half_gap_delta };
        let mut names = Vec::new();
        let inherit_names = parent.lane_axis != Some(i) || item.request[i].start.is_some();
        for (name, line) in parent.names[i][..parent.explicit_names[i]]
            .iter()
            .filter(|_| inherit_names)
        {
            let k = line + parent.explicit[i].start;
            if k >= span.start && k <= span.end {
                names.push((name.clone(), if reverse { span.end - k } else { k - span.start }));
            }
        }
        let mut areas = Vec::new();
        if inherit_names {
            let origin = parent.explicit[i].start;
            for (name, r) in &parent.areas[i] {
                let lo = span.start.max(origin + r.start);
                let hi = span.end.min(origin + r.end);
                if lo < hi {
                    let local = if reverse {
                        span.end - hi..span.end - lo
                    } else {
                        lo - span.start..hi - span.start
                    };
                    areas.push((name.clone(), local));
                }
            }
        }
        add_names(css, n + 1, &mut names);
        let mut tracks = parent.tracks[i][span.clone()].to_vec();
        if reverse {
            tracks.reverse();
        }
        let positions = positions[i].map(|p| {
            // Work in the child's local coordinate system. Subtracting large
            // absolute line offsets from one another would make equal rows
            // differ in breadth depending on where their subgrid was placed.
            let mut cursor = 0.0;
            let mut active = false;
            let mut out = Positions {
                spacing: if inherited_gap { p.spacing } else { gap },
                start: Vec::with_capacity(n),
                end: Vec::with_capacity(n),
                extent: 0.0,
            };
            for (j, t) in tracks.iter().enumerate() {
                let k = if reverse { span.end - 1 - j } else { span.start + j };
                if !t.collapsed && active {
                    let spacing = if parent.shared[i].is_none() {
                        p.spacing
                    } else if reverse {
                        p.start[k + 1] - p.end[k]
                    } else {
                        p.start[k] - p.end[k - 1]
                    };
                    cursor += spacing;
                }
                out.start.push(cursor);
                cursor += t.base;
                out.end.push(cursor);
                active |= !t.collapsed;
            }
            out.extent = (cursor - mbp[0] - mbp[1]).max(0.0);
            let delta = if inherited_gap { 0.0 } else { (gap - p.spacing) / 2.0 };
            for (j, t) in tracks.iter_mut().enumerate() {
                // First take the part of the track inside the subgrid content
                // box. A wider local gutter may move the two sides of a line
                // past one another. Keep both edges for spanning areas.
                out.start[j] = if j == 0 { 0.0 } else { (out.start[j] - mbp[0]).clamp(0.0, out.extent) + delta };
                out.end[j] = if j + 1 == n { out.extent } else { (out.end[j] - mbp[0]).clamp(0.0, out.extent) - delta };
                t.base = (out.end[j] - out.start[j]).max(0.0);
                t.limit = t.base;
                t.min = Minimum::Fixed;
                t.max = Maximum::Fixed;
                t.has_percent = false;
                t.auto_fit = false;
            }
            out
        });
        let mut baselines = [Vec::new(), Vec::new()];
        if i == usize::from(!parent.vertical) {
            if let Some((first, last)) = groups {
                let targets = [first, last];
                for (end, group) in baselines.iter_mut().enumerate() {
                    let source = targets[end ^ usize::from(reverse)];
                    for j in 0..n {
                        let k = if reverse { span.end - 1 - j } else { span.start + j };
                        let edge = if (end == 0 && j == 0) || (end == 1 && j + 1 == n) {
                            mbp[end]
                        } else { half_delta };
                        group.push(source[k] - edge);
                    }
                }
            }
        }
        Some(Rc::new(SubgridAxis {
            tracks,
            positions,
            names,
            areas,
            gap,
            parent_span: span,
            reverse,
            mbp,
            half_delta,
            baselines,
            measured_rows: RefCell::default(),
        }))
    })
}

pub(crate) fn record_values(g: &Grid<'_>, axis: usize, values: &[Contribution]) {
    if let Some(a) = g.shared[axis].as_ref().filter(|a| a.positions.is_none()) {
        a.measured_rows.replace(values.iter().cloned().map(|value| RowValue { value, baseline: None }).collect());
    }
}

pub(crate) fn measure_in_area<R>(
    parent: &Grid<'_>,
    item: &Item<'_>,
    area: &[Range<usize>; 2],
    positions: [Option<&Positions>; 2],
    f: impl FnOnce() -> R,
) -> R {
    if !matches!(item.node.kind, BoxKind::Grid) {
        return f();
    }
    let axes = axes_for(parent, item, area, positions, 0.0, None);
    if axes.iter().all(Option::is_none) {
        f()
    } else {
        with_axes(item.node, axes, f)
    }
}

pub(crate) fn layout_item<'a>(
    ctx: &mut Ctx,
    parent: &Grid<'_>,
    item: &Item<'a>,
    area: &[Range<usize>; 2],
    positions: [Option<&Positions>; 2],
    c: &Constraint,
    groups: Option<Baselines<'_>>,
) -> (Frag<'a>, Option<Vec<RowValue>>) {
    layout_item_for_axis(ctx, parent, item, area, positions, c, groups, 1)
}

pub(crate) fn layout_item_for_axis<'a>(
    ctx: &mut Ctx,
    parent: &Grid<'_>,
    item: &Item<'a>,
    area: &[Range<usize>; 2],
    positions: [Option<&Positions>; 2],
    c: &Constraint,
    groups: Option<Baselines<'_>>,
    measure_axis: usize,
) -> (Frag<'a>, Option<Vec<RowValue>>) {
    let node = item.node;
    let cb_inline = if parent.vertical { c.cb_height.unwrap_or(0.0) } else { c.cb_width };
    if !matches!(node.kind, BoxKind::Grid) {
        let mut c = *c;
        crate::grid_wm::fit_vertical_lines_in(ctx, node, &mut c, cb_inline);
        return (crate::grid_wm::layout_grid_item(ctx, node, &c, cb_inline), None);
    }
    let axes = axes_for(parent, item, area, positions, cb_inline, groups);
    if axes.iter().all(Option::is_none) {
        return (crate::grid_wm::layout_grid_item(ctx, node, c, cb_inline), None);
    }
    let mut c = *c;
    let e = box_edges(&node.style, cb_inline);
    let extent = |i: usize| axes[i].as_ref().and_then(|a| a.positions.as_ref()).map(|p| p.extent);
    // A vertical grid's columns are heights and its rows widths.
    let (w, h) = if node.style.inherited.writing_space().inline_is_y() { (extent(1), extent(0)) } else { (extent(0), extent(1)) };
    if let Some(w) = w {
        c.width = WidthMode::Forced(w + e.pb_width());
    }
    if let Some(h) = h {
        c.forced_height = Some(h + e.pb_height());
    }
    let measure = axes[ortho::child_axis(parent, node, measure_axis)].as_ref().filter(|a| a.positions.is_none()).cloned();
    let nested = parent.shared[measure_axis].is_some();
    // With unresolved inherited rows layout_grid_probe only computes height
    // and contributions. The final pass with resolved positions needs fragments.
    let probe = (measure.is_some() && measure_axis == 1 && !parent.vertical
        && !node.style.inherited.writing_space().inline_is_y() && lanes::axis(&node.style.box_style).is_none()
        && c.independent && measure_cache::enabled() && measure_cache::cacheable(node))
        .then(|| MeasureKey::new(ctx, &c, Entry::GridItem, Some(cb_inline), Default::default()));
    if let Some(key) = probe {
        if let Some(old) = node.subgrid_rows.take() {
            if old.key == key && old.nested == nested && old.axes == axes {
                let result = (old.value.frag(node), Some(old.rows.clone()));
                node.subgrid_rows.set(Some(old));
                return result;
            }
        }
    }
    let save = probe.map(|key| (key, axes.clone()));
    let frag = with_axes(node, axes, || crate::grid_wm::layout_grid_item(ctx, node, &c, cb_inline));
    let rows = measure.map(|a| {
        let mut rows = a.measured_rows.take();
        let extra = a.placeholders(rows.iter().map(|r| &r.value), nested);
        for r in &mut rows {
            let edges = a.project_value(&mut r.value);
            if let Some((last, metric)) = &mut r.baseline {
                *metric += edges[usize::from(*last)];
                *last ^= a.reverse;
            }
        }
        rows.extend(extra.into_iter().map(|value| RowValue { value, baseline: None }));
        if let Some((key, axes)) = save {
            node.subgrid_rows.set(Some(Box::new(RowProbe {
                key, axes, nested, value: MeasureVal::of(&frag), rows: rows.clone(),
            })));
        }
        rows
    });
    (frag, rows)
}

/// [`layout_item`] for a caller that reads only the item's measurement (and its baselines
/// when `needs_baselines`). The item must not be a subgrid: a subgrid's rows are its
/// parent's, measured through [`layout_item`].
pub(crate) fn measure_item<'a>(
    ctx: &mut Ctx, parent: &Grid<'_>, node: &'a BoxNode<'a>, c: &Constraint, needs_baselines: bool,
) -> Frag<'a> {
    debug_assert!(!is_subgrid(node));
    let cb_inline = if parent.vertical { c.cb_height.unwrap_or(0.0) } else { c.cb_width };
    let mut c = *c;
    if !matches!(node.kind, BoxKind::Grid) {
        crate::grid_wm::fit_vertical_lines_in(ctx, node, &mut c, cb_inline);
    }
    let pass = crate::bfc::Pass { measure_only: true, needs_baselines, ..Default::default() };
    crate::grid_wm::layout_grid_item_with_pass(ctx, node, &c, cb_inline, pass)
}

struct ColumnParticipant {
    value: Contribution,
    end: bool,
    min: f32,
    max: f32,
}

pub(crate) fn column_values(
    ctx: &mut Ctx,
    g: &Grid<'_>,
    justify: JustifyItems,
    align: AlignItems,
    grid_h: Option<f32>,
    content: AlignContent,
    resolved_rows: Option<&Positions>,
) -> Vec<Contribution> {
    collect_columns(ctx, g, justify, align, grid_h, content, resolved_rows, None)
}

fn collect_columns(
    ctx: &mut Ctx,
    g: &Grid<'_>,
    justify: JustifyItems,
    align: AlignItems,
    grid_h: Option<f32>,
    content: AlignContent,
    resolved_rows: Option<&Positions>,
    parent_group: Option<&mut Vec<ColumnParticipant>>,
) -> Vec<Contribution> {
    let resolved_rows = resolved_rows.or_else(|| g.shared[1].as_ref().and_then(|a| a.positions.as_ref()));
    if g.lane_axis != Some(0)
        && g.items
            .iter()
            .all(|it| crate::grid::baseline::inline_mode(it).is_none() && !matches!(it.node.kind, BoxKind::Grid))
    {
        return g
            .items
            .iter()
            .map(|it| column_value(ctx, g, it, justify, align, grid_h, content, resolved_rows))
            .collect();
    }
    let mut ordinary = Vec::with_capacity(g.items.len());
    let mut projected = Vec::new();
    let mut virtuals = std::collections::BTreeMap::new();
    let mut participants = Vec::new();
    for it in &g.items {
        let auto = g.lane_axis == Some(0) && it.request[0].start.is_none();
        if template(it.node, ortho::child_axis(g, it.node, 0)).is_some() && g.lane_axis != Some(1) {
            ordinary.push(None);
            let axes = axes_for(g, it, &it.area, [None, resolved_rows], 0.0, None);
            let child_axis = ortho::child_axis(g, it.node, 0);
            let a = axes[child_axis].as_ref().unwrap().clone();
            let s = &it.node.style.box_style;
            // Its standalone rows size against its definite height: its own
            // `height`, else its definite row area (Grid 2 §9.1, §12.1).
            let e = box_edges(&it.node.style, 0.0);
            let h = resolved_rows.map(|p| p.size(&it.area[1])).or_else(|| {
                crate::bfc::content_size(&s.height, None, e.pb_height(), s.limits.box_sizing).or_else(|| {
                    let area = crate::grid::definite_row_span_height(g, &it.area[1], grid_h, content)?;
                    Some((area - e.margin.vertical() - e.pb_height()).max(0.0))
                })
            });
            let bounds = (0.0, f32::INFINITY);
            let mut nested = Vec::new();
            let mut children = with_axes(it.node, axes, || {
                if child_axis == 1 {
                    let mut child = Grid::new_bounded(ctx, it.node, h, None, bounds, bounds);
                    child.vertical = true;
                    crate::grid_wm::intrinsic_rows(ctx, &mut child, it.node, h)
                } else {
                    let child = Grid::new_bounded(ctx, it.node, None, h, bounds, bounds);
                    collect_columns(ctx, &child, s.grid.justify_items, s.align_items, h, s.align_content,
                        None, Some(&mut nested))
                }
            });
            let extra = a.placeholders(children.iter().chain(nested.iter().map(|m| &m.value)), g.shared[0].is_some());
            for mut m in nested {
                let edge = a.project_value(&mut m.value)[usize::from(m.end)];
                m.min += edge;
                m.max += edge;
                m.end ^= a.reverse;
                if auto {
                    let count = m.value.span.len();
                    for start in 0..=g.tracks[0].len() - count {
                        let span = start..start + count;
                        if g.tracks[0][span.clone()].iter().any(|t| t.collapsed) {
                            continue;
                        }
                        participants.push(ColumnParticipant {
                            value: Contribution { span, ..m.value },
                            ..m
                        });
                    }
                } else {
                    participants.push(m);
                }
            }
            for v in &mut children {
                a.project_value(v);
            }
            for v in children.into_iter().chain(extra) {
                // Grid 3 §3.4.1: descendants of an auto-placed subgrid
                // contribute at every possible span, including definite descendants.
                if auto {
                    lanes::group(&mut virtuals, v.span.len(), v);
                } else {
                    projected.push(v);
                }
            }
            continue;
        }
        let v = measure_in_area(g, it, &it.area, [None, resolved_rows], || {
            column_value(ctx, g, it, justify, align, grid_h, content, resolved_rows)
        });
        if crate::grid::baseline::inline_mode(it).is_none() || g.lane_axis == Some(1) {
            ordinary.push(Some(v));
            continue;
        }
        ordinary.push(None);
        let e = box_edges(&it.node.style, 0.0);
        let margin = e.margin.horizontal();
        let starts = if auto {
            0..g.tracks[0].len() + 1 - v.span.len()
        } else {
            v.span.start..v.span.start + 1
        };
        // Measure the orthogonal item's baseline at its resolved line length.
        // Reuse it for every possible placement of a virtual item.
        let mut measured = None;
        let frag = it.node.style.inherited.writing_mode().is_vertical().then(|| {
            let h = resolved_rows.map(|p| p.size(&it.area[1]))
                .or_else(|| crate::grid::definite_row_span_height(g, &it.area[1], grid_h, content));
            let mut c = Constraint { cb_width: v.min, cb_height: h, forced_height: None, width: WidthMode::FitContent, independent: true };
            if it.node.style.box_style.height.is_auto() && matches!(it.node.style.box_style.align_self.resolve(align), AlignItems::Stretch | AlignItems::Normal) {
                c.forced_height = h.map(|h| (h - e.margin.vertical()).max(0.0));
            }
            measured = crate::grid_wm::fit_vertical_lines(ctx, it.node, &mut c);
            layout_box(ctx, it.node, &c)
        });
        for start in starts {
            let span = start..start + v.span.len();
            if g.tracks[0][span.clone()].iter().any(|t| t.collapsed) {
                continue;
            }
            let mut copy = v.clone();
            copy.span = span.clone();
            if let Some((_, end, min)) = crate::grid::baseline::inline_metric(ctx, g, it, &span, &e, v.min - margin, frag.as_ref(), measured) {
                let item_rtl = it.node.style.inherited.direction == Direction::Rtl;
                let width_is_metric = frag.is_none() && (end != g.rtl) != item_rtl;
                let max = min + if width_is_metric { v.max - v.min } else { 0.0 };
                participants.push(ColumnParticipant {
                    value: copy,
                    end,
                    min,
                    max,
                });
            } else {
                projected.push(copy);
            }
        }
    }
    let mut values = if g.lane_axis == Some(0) {
        lanes::collect_virtual_items(g, 0, ordinary)
    } else {
        ordinary.into_iter().flatten().collect()
    };
    if let Some(parent) = parent_group {
        parent.append(&mut participants);
    } else if !participants.is_empty() {
        let mut groups = vec![[[f32::NEG_INFINITY; 2]; 2]; g.tracks[0].len()];
        let track = |m: &ColumnParticipant| {
            if m.end {
                m.value.span.end - 1
            } else {
                m.value.span.start
            }
        };
        for m in &participants {
            let group = &mut groups[track(m)][usize::from(m.end)];
            group[0] = group[0].max(m.min);
            group[1] = group[1].max(m.max);
        }
        for mut m in participants {
            let target = groups[track(&m)][usize::from(m.end)];
            let shim = target[0] - m.min;
            m.value.add_outer(shim);
            m.value.max += (target[1] - m.max) - shim;
            values.push(m.value);
        }
    }
    values.append(&mut projected);
    lanes::distribute(virtuals, &g.tracks[0], &mut values);
    values
}

#[path = "grid_subgrid_baseline.rs"]
mod baseline;
pub(crate) use baseline::InlineGroups;

#[derive(Clone, PartialEq)]
pub(crate) struct RowValue {
    pub(crate) value: Contribution,
    pub(crate) baseline: Option<(bool, f32)>,
}

impl RowValue {
    pub(crate) fn new(value: Contribution, mode: Option<bool>, frag: &Frag<'_>) -> Self {
        let baseline = mode.map(|last| {
            (
                last,
                if last {
                    frag.margin.bottom + frag.size.height - crate::grid::baseline::row_baseline(&frag, true)
                } else if frag.style.inherited.writing_space().inline_is_y() {
                    // For intrinsic track sizing, synthesize at the edge of
                    // the item's min-content contribution. Its final inline
                    // size and baseline are resolved against the sized track.
                    value.min - frag.margin.bottom
                } else {
                    frag.margin.top + crate::grid::baseline::row_baseline(frag, false)
                },
            )
        });
        Self { value, baseline }
    }
}

pub(crate) fn final_row_groups(g: &Grid<'_>, first: &[f32], last: &[f32]) -> [Vec<f32>; 2] {
    let count = g.tracks[1].len();
    let mut groups = std::array::from_fn(|i| g.shared[1].as_ref()
        .filter(|a| a.baselines[i].len() == count).map_or_else(|| vec![0.0; count], |a| a.baselines[i].clone()));
    for it in &g.items {
        if template(it.node, ortho::child_axis(g, it.node, 1)).is_some() {
            let span = it.area[1].clone();
            groups[0][span.clone()].copy_from_slice(&first[span.clone()]);
            groups[1][span.clone()].copy_from_slice(&last[span]);
        }
    }
    groups
}

pub(crate) fn baseline_values(g: &Grid<'_>, axis: usize, rows: Vec<RowValue>, first: &mut [f32], last: &mut [f32]) -> Vec<Contribution> {
    if let Some(a) = &g.shared[axis] {
        if a.positions.is_none() {
            a.measured_rows.replace(rows.clone());
        }
        for (group, inherited) in [(&mut *first, &a.baselines[0]), (&mut *last, &a.baselines[1])] {
            for (v, &m) in group.iter_mut().zip(inherited) {
                *v = m;
            }
        }
    }
    for r in &rows {
        if let Some((end, metric)) = r.baseline {
            let v = if end {
                &mut last[r.value.span.end - 1]
            } else {
                &mut first[r.value.span.start]
            };
            *v = v.max(metric);
        }
    }
    rows.into_iter()
        .map(|r| {
            let mut v = r.value;
            if let Some((end, metric)) = r.baseline {
                let target = if end { last[v.span.end - 1] } else { first[v.span.start] };
                v.add_outer((target - metric).max(0.0));
            }
            v
        })
        .collect()
}
