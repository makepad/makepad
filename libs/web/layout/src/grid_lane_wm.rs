#![forbid(unsafe_code)]
//! Resolve logical grid-lane coordinates to physical containing blocks.

use super::{lanes, subgrid, Grid, Placed};
use crate::align_util::{self as au, SelfAlign, SelfKw};
use crate::bfc::{box_edges, layout_box, Constraint, Ctx, WidthMode};
use crate::grid_place::Item;
use crate::grid_size::{Align, Contribution};
use crate::paintable::Frag;
use crate::grid_wm::GridCoordMap;
use crate::writing_flex_pos::{item_cross_baseline, left_at_max, start_at_max, FlexAxes};
use makepad_web_css::WritingSpace;
use std::ops::Range;

pub(super) fn physical<T>(logical: [T; 2], vertical: bool) -> [T; 2] {
    let [inline, block] = logical;
    if vertical { [block, inline] } else { [inline, block] }
}

pub(super) fn physical_start(map: GridCoordMap, axis: usize, start: f32, size: f32, extent: f32) -> f32 {
    if [map.inline_rev, map.block_rev][axis] { extent - start - size } else { start }
}

pub(in crate::grid) fn alignment(map: GridCoordMap, item: WritingSpace, a: SelfAlign, axis: usize) -> (Align, bool, bool) {
    let reverse = [map.inline_rev, map.block_rev][axis];
    let x = (axis == 0) != map.ws.inline_is_y();
    let high = match a.kw {
        SelfKw::Center => return (Align::Center, a.safe, reverse),
        SelfKw::SelfStart => start_at_max(item, x),
        SelfKw::SelfEnd => !start_at_max(item, x),
        SelfKw::Left if axis == 0 => left_at_max(map.ws, x),
        SelfKw::Right if axis == 0 => !left_at_max(map.ws, x),
        SelfKw::End | SelfKw::FlexEnd | SelfKw::LastBaseline => !reverse,
        _ => reverse,
    };
    (if high { Align::End } else { Align::Start }, a.safe, reverse)
}

#[derive(Clone, Copy)]
struct Metric {
    high: bool,
    distance: f32,
}

impl Metric {
    fn slot(self, span: &Range<usize>, reverse: bool) -> (usize, usize) {
        (if self.high == reverse { span.start } else { span.end - 1 }, usize::from(self.high))
    }
}

fn mode(g: &Grid<'_>, it: &Item<'_>, axis: usize) -> Option<bool> {
    if subgrid::template(it.node, subgrid::ortho::child_axis(g, it.node, axis)).is_some() {
        return None;
    }
    let bs = &g.style.box_style;
    let item = &it.node.style.box_style;
    let align = if axis == 0 { au::resolve_justify_self(item, bs) } else { au::resolve_align_self(item, bs) };
    match align.kw {
        SelfKw::FirstBaseline => Some(true),
        SelfKw::LastBaseline => Some(false),
        _ => None,
    }
}

fn metric(g: &Grid<'_>, it: &Item<'_>, axis: usize, f: &Frag<'_>, first: bool) -> Metric {
    let ws = g.style.inherited.writing_space();
    let x = axis == 1;
    let axes = FlexAxes { ws, main_x: !x, reverse: false, wrap_reverse: false };
    let (pos, high) = item_cross_baseline(f, Some(it.node), None, axes, first);
    let distance = match (x, high) {
        (true, true) => f.size.width - pos + f.margin.right,
        (true, false) => pos + f.margin.left,
        (false, true) => f.size.height - pos + f.margin.bottom,
        (false, false) => pos + f.margin.top,
    };
    Metric { distance, high }
}

#[derive(Default)]
pub(super) struct BaselineGroups {
    targets: Vec<[f32; 2]>,
    entries: Vec<Option<(usize, Metric)>>,
}

impl BaselineGroups {
    pub(super) fn collect(g: &Grid<'_>, axis: usize, items: &[Placed<'_>], groups: &[Vec<f32>; 2]) -> Self {
        if !g.items.iter().any(|it| mode(g, it, axis).is_some()) { return Self::default(); }
        let reverse = start_at_max(g.style.inherited.writing_space(), axis == 1);
        let mut targets = vec![[f32::NEG_INFINITY; 2]; g.tracks[axis].len()];
        if axis == 0 && (g.shared[axis].is_some() || g.items.iter().any(|it| subgrid::template(it.node, subgrid::ortho::child_axis(g, it.node, axis)).is_some())) {
            for (end, group) in groups.iter().enumerate() {
                for (track, &distance) in group.iter().enumerate() {
                    targets[track][end ^ usize::from(reverse)] = distance;
                }
            }
        }
        let entries = g.items.iter().zip(items).map(|(it, p)| {
            let first = mode(g, it, axis)?;
            let e = box_edges(&it.node.style, p.constraint.cb_height.unwrap_or(0.0));
            if !crate::grid::baseline::participates(it, &g.tracks[axis][p.span.clone()], &e, axis == 1) { return None; }
            let m = metric(g, it, axis, &p.frag, first);
            let (track, edge) = m.slot(&p.span, reverse);
            targets[track][edge] = targets[track][edge].max(m.distance);
            Some((track, m))
        }).collect();
        Self { targets, entries }
    }

    pub(super) fn aligned_metric(&self, item: usize, reverse: bool) -> Option<(usize, bool, f32)> {
        let (track, metric) = (*self.entries.get(item)?)?;
        Some((track, metric.high != reverse, self.targets[track][usize::from(metric.high)]))
    }

    pub(super) fn offset(&self, item: usize, track_axis: bool, free: f32) -> Option<f32> {
        if !track_axis { return None; }
        let (track, m) = (*self.entries.get(item)?)?;
        let shim = self.targets[track][usize::from(m.high)] - m.distance;
        Some(if m.high { free - shim } else { shim })
    }
}

pub(super) fn sizing_items(ctx: &mut Ctx, g: &Grid<'_>, axis: usize, available: [Option<f32>; 2], groups: &mut [Vec<f32>; 2]) -> Vec<Contribution> {
    let dim = 1 - axis;
    let physical = physical(available, true);
    let mut definite = Vec::new();
    let mut virtuals = std::collections::BTreeMap::new();
    let tracks = &g.tracks[axis];
    let reverse = start_at_max(g.style.inherited.writing_space(), axis == 1);
    for it in &g.items {
        let child_axis = subgrid::ortho::child_axis(g, it.node, axis);
        let mut add = |value: Contribution, baseline: Option<(bool, f32)>, edges: Option<&crate::sizing::BoxEdges>| {
            let Some(metric) = baseline else {
                if it.request[axis].start.is_some() {
                    definite.push(subgrid::RowValue { value, baseline: None });
                } else {
                    lanes::group(&mut virtuals, value.span.len(), value);
                }
                return;
            };
            let starts = if it.request[axis].start.is_some() {
                value.span.start..value.span.start + 1
            } else {
                // A descendant keeps its offset inside an auto-placed subgrid.
                let offset = value.span.start - it.area[axis].start;
                offset..offset + tracks.len() + 1 - it.area[axis].len()
            };
            for start in starts {
                let area = start..start + value.span.len();
                let spanned = &tracks[area.clone()];
                if spanned.iter().any(|t| t.collapsed) { continue; }
                let participates = edges.is_none_or(|e| crate::grid::baseline::participates(it, spanned, e, axis == 1));
                definite.push(subgrid::RowValue {
                    value: Contribution { span: area, ..value },
                    baseline: participates.then_some(metric),
                });
            }
        };
        if subgrid::template(it.node, child_axis).is_some() {
            let c = Constraint { cb_width: physical[0].unwrap_or(0.0), cb_height: physical[1],
                width: WidthMode::FitContent, forced_height: None, independent: true };
            let (_, rows) = subgrid::layout_item_for_axis(ctx, g, it, &it.area, [None, None], &c, None, axis);
            if let Some(rows) = rows {
                for r in rows {
                    add(r.value, r.baseline, None);
                }
                continue;
            }
        }
        let (mut value, _) = lanes::contribution(ctx, it.node, dim, physical);
        value.span = it.area[axis].clone();
        let Some(first) = mode(g, it, axis) else { add(value, None, None); continue };
        let e = box_edges(&it.node.style, available[0].unwrap_or(0.0));
        let mut c = Constraint { cb_width: physical[0].unwrap_or(ctx.viewport.width), cb_height: physical[1],
            width: WidthMode::FitContent, forced_height: None, independent: true };
        crate::grid_wm::fit_vertical_lines_in(ctx, it.node, &mut c, available[0].unwrap_or(0.0));
        let m = metric(g, it, axis, &layout_box(ctx, it.node, &c), first);
        add(value, Some((m.high != reverse, m.distance)), Some(&e));
    }
    let mut distributed = Vec::new();
    lanes::distribute(virtuals, tracks, &mut distributed);
    definite.extend(distributed.into_iter().map(|value| subgrid::RowValue { value, baseline: None }));
    let [first, last] = groups;
    subgrid::baseline_values(g, axis, definite, first, last)
}
