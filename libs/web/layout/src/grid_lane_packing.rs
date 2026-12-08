#![forbid(unsafe_code)]
//! Track running positions, automatic placement and dense backfilling.
use crate::bfc::EPS;
use crate::grid_place::Request;
use crate::grid_size::{Positions, Track};
use super::reverse::LaneFlowDir;
use std::collections::VecDeque;
use std::ops::Range;

pub(super) struct Packing {
    ends: Vec<f32>,
    cursor: usize,
    pub(super) extent: f32,
    flow: LaneFlowDir,
    gap: f32,
    openings: Option<Openings>,
    candidates: Vec<f32>,
    window: VecDeque<usize>,
}

impl Packing {
    pub(super) fn new(count: usize, flow: LaneFlowDir, gap: f32) -> Self {
        Self {
            ends: vec![0.0; count],
            cursor: if flow.track_reverse { count } else { 0 },
            extent: 0.0,
            flow,
            gap,
            openings: flow.dense.then(|| Openings::new(count)),
            candidates: Vec::new(),
            window: VecDeque::new(),
        }
    }

    pub(super) fn next(&mut self, req: Request, tracks: &[Track]) -> (Range<usize>, f32) {
        if let Some(start) = req.start {
            let span = start as usize..start as usize + req.count;
            let at = self.ends[span.clone()].iter().copied().fold(0.0, f32::max);
            return (span, at);
        }
        // Sliding maximum of all possible spans in one traversal. A collapsed
        // auto-fit track excludes the entire window containing it.
        self.candidates.clear();
        self.window.clear();
        let mut valid_from = 0;
        let mut best = f32::INFINITY;
        for (i, t) in tracks.iter().enumerate() {
            if t.collapsed {
                valid_from = i + 1;
            }
            while self.window.back().is_some_and(|&j| self.ends[j] <= self.ends[i]) {
                self.window.pop_back();
            }
            self.window.push_back(i);
            if i + 1 < req.count {
                continue;
            }
            let start = i + 1 - req.count;
            while self.window.front().is_some_and(|&j| j < start) {
                self.window.pop_front();
            }
            let at = if start < valid_from {
                f32::INFINITY
            } else {
                self.ends[self.window[0]]
            };
            best = best.min(at);
            self.candidates.push(at);
        }
        let tied = |at: &f32| at.is_finite() && *at <= best + self.flow.tolerance_px;
        let cursor = self.cursor.min(self.candidates.len());
        let start = if self.flow.track_reverse {
            let split = (self.cursor + 1).saturating_sub(req.count).min(self.candidates.len());
            self.candidates[..split].iter().rposition(tied)
                .or_else(|| self.candidates[split..].iter().rposition(tied).map(|pos| split + pos))
        } else {
            self.candidates[cursor..].iter().position(tied).map(|pos| cursor + pos)
                .or_else(|| self.candidates[..cursor].iter().position(tied))
        }.expect("the implicit grid includes the largest automatic span");
        (start..start + req.count, self.candidates[start])
    }

    pub(super) fn place(
        &mut self,
        req: Request,
        span: Range<usize>,
        at: f32,
        outer: f32,
        tracks: &[Track],
        positions: &Positions,
    ) -> (Range<usize>, f32) {
        let occupied_in_hole = (outer + self.gap).max(0.0);
        let backfill = self.openings.as_mut().and_then(|holes| {
            holes.take(
                req,
                &span,
                at,
                occupied_in_hole,
                tracks,
                positions,
                &self.ends,
                self.flow,
            )
        });
        if req.start.is_none() && backfill.is_none() {
            self.cursor = if self.flow.track_reverse { span.start } else { span.end };
        }
        let (span, at) = backfill.unwrap_or((span, at));
        if let Some(holes) = &mut self.openings {
            holes.add(span.clone(), &self.ends, at);
        }
        // The margin edge can precede the grid origin. Preserve the gutter after that edge.
        let running_end = (at + outer).max(0.0) + self.gap;
        self.extent = self.extent.max(at + outer.max(0.0));
        // Backfilling can span both a bounded hole and the open end of a
        // neighboring track. Only the latter advances its running position.
        for value in &mut self.ends[span.clone()] {
            *value = value.max(running_end);
        }
        (span, at)
    }
}

/// Closed gaps left below spanning items, ordered by offset within each lane.
struct Openings {
    lanes: Vec<Vec<Range<f32>>>,
    count: usize,
}

impl Openings {
    fn new(count: usize) -> Self {
        Self {
            lanes: vec![Vec::new(); count],
            count: 0,
        }
    }

    fn add(&mut self, span: Range<usize>, ends: &[f32], at: f32) {
        for lane in span {
            if at > ends[lane] {
                self.lanes[lane].push(ends[lane]..at);
                self.count += 1;
            }
        }
    }

    fn fit(&self, span: Range<usize>, size: f32, ends: &[f32]) -> f32 {
        let mut at = 0.0;
        loop {
            let from = at;
            for lane in span.clone() {
                let gaps = &self.lanes[lane];
                let pos = gaps.partition_point(|g| g.end < at + size || g.end <= at);
                let Some(gap) = gaps.get(pos) else {
                    at = at.max(ends[lane]);
                    continue;
                };
                at = at.max(gap.start);
                if at + size > gap.end {
                    at = gaps.get(pos + 1).map_or(ends[lane], |g| g.start);
                    break;
                }
            }
            if at == from {
                return at;
            }
        }
    }

    fn take(
        &mut self,
        req: Request,
        normal: &Range<usize>,
        normal_at: f32,
        size: f32,
        tracks: &[Track],
        positions: &Positions,
        ends: &[f32],
        flow: LaneFlowDir,
    ) -> Option<(Range<usize>, f32)> {
        if self.count == 0 {
            return None;
        }
        let breadth = positions.size(normal);
        let starts = if req.start.is_some() {
            normal.start..normal.start + 1
        } else {
            0..tracks.len() + 1 - req.count
        };
        let mut candidates = Vec::new();
        let mut best = f32::INFINITY;
        for start in starts {
            let span = start..start + req.count;
            if tracks[span.clone()].iter().any(|t| t.collapsed) || (positions.size(&span) - breadth).abs() > EPS {
                continue;
            }
            let at = self.fit(span.clone(), size, ends);
            let earlier_track = if flow.track_reverse { start > normal.start } else { start < normal.start };
            if (at < normal_at || (at == normal_at && earlier_track))
                && ends[span.clone()].iter().any(|&end| at < end) {
                best = best.min(at);
                candidates.push((span, at));
            }
        }
        let tied = |(_, at): &(Range<usize>, f32)| *at <= best + flow.tolerance_px;
        let mut candidates = candidates.into_iter();
        let (span, at) = if flow.track_reverse { candidates.rfind(tied) } else { candidates.find(tied) }?;
        for lane in span.clone() {
            if at >= ends[lane] {
                continue;
            }
            let gaps = &mut self.lanes[lane];
            let i = gaps.partition_point(|g| g.end <= at);
            let old = gaps.remove(i);
            self.count -= 1;
            if at + size < old.end {
                gaps.insert(i, at + size..old.end);
                self.count += 1;
            }
            if old.start < at {
                gaps.insert(i, old.start..at);
                self.count += 1;
            }
        }
        Some((span, at))
    }
}
