#![forbid(unsafe_code)]
//! Project a child subgrid's logical axis onto its parent's physical tracks.

use super::{template, BoxNode, Grid};
use crate::bfc::box_edges;
use crate::writing_flex_pos::start_at_max;

pub(crate) struct AxisProjection {
    pub parent_axis: usize,
    pub child_axis: usize,
    pub reverse: bool,
    pub mbp: [f32; 2],
    pub inherited_gap: bool,
    pub half_gap_delta: f32,
}

pub(crate) fn child_axis(parent: &Grid<'_>, child: &BoxNode<'_>, axis: usize) -> usize {
    if child.style.inherited.writing_space().inline_is_y() == parent.vertical { axis } else { 1 - axis }
}

pub(crate) fn project_subgrid_axis(
    parent: &Grid<'_>, child: &BoxNode<'_>, parent_axis: usize, cb_inline: f32,
) -> Option<AxisProjection> {
    let child_axis = child_axis(parent, child, parent_axis);
    template(child, child_axis)?;
    if parent.lane_axis.is_some_and(|axis| axis != parent_axis) { return None; }
    let x = (parent_axis == 0) != parent.vertical;
    let ws = child.style.inherited.writing_space();
    let high = start_at_max(ws, x);
    let reverse = start_at_max(parent.style.inherited.writing_space(), x) != high;
    let e = box_edges(&child.style, cb_inline);
    let mut mbp = if x {
        [e.margin.left + e.border.left + e.padding.left, e.margin.right + e.border.right + e.padding.right]
    } else {
        [e.margin.top + e.border.top + e.padding.top, e.margin.bottom + e.border.bottom + e.padding.bottom]
    };
    if high { mbp.swap(0, 1); }
    let s = &child.style.box_style;
    // Only the keyword normal inherits the parent gutter.
    let (gap, inherited_gap) = if child_axis == 0 {
        (&s.limits.column_gap, s.column_gap_is_normal())
    } else {
        (&s.limits.row_gap, s.row_gap_is_normal())
    };
    let half_gap_delta = if inherited_gap { 0.0 }
        else { (gap.resolve(0.0).max(0.0) - parent.gaps[parent_axis]) * 0.5 };
    Some(AxisProjection { parent_axis, child_axis, reverse, mbp, inherited_gap, half_gap_delta })
}
