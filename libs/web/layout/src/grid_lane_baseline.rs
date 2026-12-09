#![forbid(unsafe_code)]
//! A vertical grid-lanes container exports y baselines to a horizontal line
//! and x baselines to a parallel alignment context. Both use logical edges.
use super::{baseline_track, lane_wm::BaselineGroups, Grid, Placed};
use crate::bfc::Inner;
use crate::grid_wm::GridCoordMap;
use crate::writing_flex_pos::{item_cross_baseline, FlexAxes};

/// A lane with an empty edge item takes its next natural baseline in placement order.
pub(super) fn natural(
    lanes: &[Vec<usize>], fill_reverse: bool, last: bool, baseline: impl Fn(usize) -> Option<f32>,
) -> Option<f32> {
    lanes.iter().filter_map(|lane| {
        if last != fill_reverse { lane.iter().rev().find_map(|&i| baseline(i)) }
        else { lane.iter().find_map(|&i| baseline(i)) }
    }).reduce(if last { f32::max } else { f32::min })
}

pub(super) struct Sources {
    inline: [Option<usize>; 2],
    block_grid: Option<[Option<usize>; 2]>,
}

impl Sources {
    pub(super) fn new(
        placed: &[Placed<'_>], axis: usize, fill_reverse: bool, block_rev: bool, groups: &BaselineGroups,
    ) -> Self {
        let pick = |last: bool, inline: bool| {
            let from_end = last != fill_reverse;
            let grid_key = |i, p: &Placed<'_>| {
                let edge = baseline_track(&p.span, last);
                let participant = !inline && groups.aligned_metric(i, block_rev).is_some_and(|(track, end, _)| {
                    track == edge && (end == last || p.span.len() == 1)
                });
                (if last { usize::MAX - edge } else { edge }, !participant)
            };
            placed.iter().enumerate().min_by(|(ai, a), (bi, b)| {
                let grid = grid_key(*ai, a).cmp(&grid_key(*bi, b));
                let stack = if from_end { b.stack_end.total_cmp(&a.stack_end) } else { a.at.total_cmp(&b.at) };
                let order = if inline == (axis == 0) { grid.then(stack) } else { stack.then(grid) };
                order.then_with(|| if last { bi.cmp(ai) } else { ai.cmp(bi) })
            }).map(|(i, _)| i)
        };
        Self {
            inline: [false, true].map(|last| pick(last, true)),
            block_grid: (axis == 1).then(|| [false, true].map(|last| pick(last, false))),
        }
    }

    pub(super) fn export(
        &self, inner: &mut Inner<'_>, g: &Grid<'_>, map: GridCoordMap,
        lane_edges: [&[Option<usize>]; 2], fill_reverse: bool,
    ) -> [Option<f32>; 2] {
        let line = |i: usize, last| {
            let f = &inner.children[i];
            let line = if last { f.last_baseline } else { f.first_baseline };
            f.pos.y + line.unwrap_or(f.size.height)
        };
        inner.first_baseline = self.inline[0].map(|i| line(i, false));
        inner.last_baseline = self.inline[1].map(|i| line(i, true));

        let axes = FlexAxes { ws: map.ws, main_x: false, reverse: false, wrap_reverse: false };
        [false, true].map(|last| {
            let position = |i: usize| {
                let f = &inner.children[i];
                let (x, _) = item_cross_baseline(f, Some(g.items[i].node), None, axes, !last);
                f.pos.x + x
            };
            if let Some(sources) = self.block_grid {
                return sources[usize::from(last)].map(position);
            }
            // In the stacking axis only the items placed at the lane edges
            // participate. Coordinates are physical x from the content origin.
            lane_edges[usize::from(last != fill_reverse)].iter().flatten().copied().map(position)
                .reduce(if last != map.block_rev { f32::max } else { f32::min })
        })
    }
}
