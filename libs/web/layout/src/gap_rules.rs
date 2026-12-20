#![forbid(unsafe_code)]
//! CSS Gaps 1. Build decorations from used track and line positions, before
//! item alignment. The resulting strips are in content-box coordinates.

use crate::grid::Grid;
use crate::grid_size::Positions;
use crate::grid_wm::GridCoordMap;
use crate::paintable::CollapsedSeg;
use makepad_web_css::{GapDecorations, GapRule, RuleBreak, RuleVisibility};
use makepad_web_types::Rect;
use std::ops::Range;

/// A crossing gutter. Its near and far edges bound the adjacent segments.
#[derive(Clone, Copy)]
struct Crossing {
    gap: f32,
    /// A dangling endpoint still resolves percentages against the gutter.
    width: Option<f32>,
}

impl Crossing {
    fn junction(gap: f32, width: f32) -> Self {
        Self { gap, width: Some(width) }
    }
}

struct Geometry {
    style: GapDecorations,
    vertical: bool,
    flip: [bool; 2],
    extent: [f32; 2],
    strips: [Vec<CollapsedSeg>; 2],
}

impl Geometry {
    fn new(style: GapDecorations, map: GridCoordMap, extent: [f32; 2]) -> Self {
        Self {
            style, vertical: map.ws.inline_is_y(), flip: [map.inline_rev, map.block_rev],
            extent, strips: Default::default(),
        }
    }

    // List assignment follows placement, while start/end insets stay logical.
    fn reverse_insets(&mut self, axis: usize, reversed: bool) {
        if reversed {
            self.style.axes[axis].insets.swap(0, 1);
            self.style.axes[axis].insets.swap(2, 3);
        }
    }

    fn emit(&mut self, axis: usize, rule: GapRule, center: f32, span: Range<f32>, ends: [Option<Crossing>; 2]) {
        if rule.width <= 0.0 { return; }
        let inset = |i: usize| {
            let Crossing { gap, width } = ends[i].unwrap_or(Crossing { gap: 0., width: None });
            let at = if width.is_some() { i + 2 } else { i };
            let join = width.map_or(0., |w| -0.5 * (gap + w));
            self.style.axes[axis].insets[at].as_ref().map_or(join, |lp| lp.resolve(gap))
        };
        let start = span.start + inset(0);
        let end = span.end - inset(1);
        if end <= start { return; }
        let c = if self.flip[axis] { self.extent[axis] - center } else { center };
        let along = if self.flip[1-axis] { self.extent[1-axis] - end } else { start };
        let horizontal = (axis == 1) != self.vertical;
        let rect = if horizontal {
            Rect::new(along, c - rule.width * 0.5, end - start, rule.width)
        } else {
            Rect::new(c - rule.width * 0.5, along, rule.width, end - start)
        };
        self.strips[axis].push(CollapsedSeg { rect, horizontal, style: rule.style, color: rule.color });
    }

    fn finish(self) -> Vec<CollapsedSeg> {
        let [columns, rows] = self.strips;
        let (mut first, second) = if self.style.column_over_row { (rows, columns) } else { (columns, rows) };
        first.extend(second);
        first
    }
}

fn tracks(g: &Grid<'_>, axis: usize) -> Vec<usize> {
    g.tracks[axis].iter().enumerate().filter_map(|(i, t)| (!t.collapsed).then_some(i)).collect()
}

/// Record only changes in coverage along each gutter. No rows-by-columns
/// bitmap is needed for sparse grids. A spanner occupies both adjacent tracks.
#[derive(Clone, Copy)]
struct Change {
    track: usize,
    delta: isize,
    side: usize,
}

pub(crate) fn grid(g: &Grid<'_>, p: [&Positions; 2]) -> Vec<CollapsedSeg> {
    let Some(style) = g.style.gap_decorations() else { return Vec::new() };
    let mut geometry = Geometry::new(style, GridCoordMap::of(g.style), p.map(|a| a.extent));
    let live = [tracks(g, 0), tracks(g, 1)];
    let rules = [0, 1].map(|a| geometry.style.axes[a].rules(live[a].len().saturating_sub(1)));
    // Visibility on the other axis determines whether an endpoint is a cap.
    // Store sorted runs, not a row-by-column occupancy matrix.
    let mut runs: [Vec<(usize, Range<usize>)>; 2] = Default::default();
    for axis in 0..2 {
        let breaks = geometry.style.axes[axis].breaks;
        let visibility = geometry.style.axes[axis].visibility;
        let cross = 1 - axis;
        let lines = &live[axis];
        let along = &live[cross];
        if along.is_empty() || rules[axis].iter().all(|r| r.width == 0.) { continue; }
        let mut changes = vec![Vec::new(); rules[axis].len()];
        for item in &g.items {
            let across = &item.area[axis];
            let span = &item.area[cross];
            let lo = lines.partition_point(|&t| t < across.start);
            let hi = lines.partition_point(|&t| t < across.end);
            if lo >= hi { continue; }
            let start = along.partition_point(|&t| t < span.start);
            let end = along.partition_point(|&t| t < span.end);
            let mut add = |i: usize, side| {
                changes[i].push(Change { track: start, delta: 1, side });
                changes[i].push(Change { track: end, delta: -1, side });
            };
            if visibility != RuleVisibility::All {
                if lo > 0 { add(lo-1, 0); }
                if hi < lines.len() { add(hi-1, 1); }
            }
            if breaks != RuleBreak::None || visibility != RuleVisibility::All {
                for i in lo..hi-1 { add(i, 2); }
            }
        }
        for (i, mut events) in changes.into_iter().enumerate() {
            if rules[axis][i].width == 0. { continue; }
            events.sort_unstable_by_key(|e| e.track);
            let mut events = events.into_iter().peekable();
            let mut counts = [0isize; 3];
            let mut run = None;
            let mut at = 0;
            while at < along.len() {
                while let Some(e) = events.next_if(|e| e.track == at) { counts[e.side] += e.delta; }
                let [left, right, blocked] = counts;
                let visible = if blocked > 0 {
                    breaks == RuleBreak::None
                } else {
                    match visibility {
                        RuleVisibility::All => true,
                        RuleVisibility::Around => left > 0 || right > 0,
                        RuleVisibility::Between => left > 0 && right > 0,
                    }
                };
                if visible { run.get_or_insert(at); }
                let next = if visible && breaks == RuleBreak::Intersection {
                    at + 1
                } else {
                    events.peek().map_or(along.len(), |e| e.track)
                };
                if !visible || breaks == RuleBreak::Intersection || next == along.len() {
                    if let Some(start) = run.take() {
                        let end = if visible { next } else { at };
                        runs[axis].push((i, start..end));
                    }
                }
                at = next;
            }
        }
    }
    for axis in 0..2 {
        let cross = 1 - axis;
        let lines = &live[axis];
        let along = &live[cross];
        let q = p[cross];
        for (i, run) in &runs[axis] {
            let i = *i;
            let center = (p[axis].end[lines[i]] + p[axis].start[lines[i+1]]) * 0.5;
            let crossing = |j: usize| (j > 0 && j < along.len()).then(|| {
                let other = &runs[cross];
                let width = rules[cross][j-1].width;
                let visible = width == 0. || {
                    let k = other.partition_point(|(line, r)| (*line, r.end) < (j-1, i+1));
                    other.get(k).is_some_and(|(line, r)| *line == j-1 && r.start <= i+1)
                };
                Crossing {
                    gap: q.start[along[j]] - q.end[along[j-1]],
                    width: visible.then_some(width),
                }
            });
            // Intersection breaks follow grid gutters even when the crossing
            // rule is hidden. Visibility only selects a cap or a junction.
            geometry.emit(axis, rules[axis][i], center, q.start[along[run.start]]..q.end[along[run.end-1]],
                [crossing(run.start), crossing(run.end)]);
        }
    }
    geometry.finish()
}

/// Flex lines and grid lanes share the same geometry. The long rules run
/// between bands. Short rules cross a single band between consecutive items.
#[derive(Default)]
struct Band {
    span: Range<f32>,
    occupied: Vec<(usize, Range<f32>)>,
    placed: bool,
    gaps: Vec<Range<f32>>,
    /// Areas of items spanning this band and its successor.
    blocked: Vec<Range<f32>>,
}

pub(crate) struct Bands {
    geometry: Geometry,
    axis: usize,
    along: Range<f32>,
    bands: Vec<Band>,
    reverse_list: bool,
    lane_gap: Option<f32>,
}

impl Bands {
    pub(crate) fn flex(style: &makepad_web_css::ComputedStyle, main_size: f32, cross_size: f32,
        spans: impl Iterator<Item = Range<f32>>) -> Option<Self> {
        let d = style.gap_decorations()?;
        let axes = crate::writing_flex_pos::FlexAxes::new(style);
        let axis = usize::from(style.box_style.flex_direction.is_row());
        let mut extent = [main_size; 2];
        extent[axis] = cross_size;
        let mut geometry = Geometry::new(d, GridCoordMap::of(style), extent);
        geometry.reverse_insets(axis, style.box_style.flex_direction.is_reverse());
        geometry.reverse_insets(1-axis, style.box_style.flex_wrap == makepad_web_css::FlexWrap::WrapReverse);
        geometry.flip[axis] = axes.cross_flip();
        geometry.flip[1-axis] = axes.main_flip();
        let bands = spans.map(|span| Band { span, ..Default::default() }).collect();
        Some(Self { geometry, axis, along: 0.0..main_size, bands, reverse_list: false, lane_gap: None })
    }

    pub(crate) fn line_gap(&mut self, line: usize, gap: Range<f32>) {
        self.bands[line].gaps.push(gap);
    }

    pub(crate) fn paint(mut self) -> Vec<CollapsedSeg> {
        let axis = self.axis;
        let cross = 1-axis;
        let g = &mut self.geometry;
        let flex = self.lane_gap.is_none();
        let style = &g.style.axes[axis];
        let breaks = if flex && style.insets[2..].iter().all(Option::is_none) {
            // The through-rule must paint only once across an overlap join.
            RuleBreak::None
        } else { style.breaks };
        let visibility = if flex { RuleVisibility::All } else { style.visibility };
        let mut long = g.style.axes[axis].rules(self.bands.len().saturating_sub(1));
        if self.reverse_list { long.reverse(); }
        let mut short = if flex {
            g.style.axes[cross].rules(self.bands.iter().map(|b| b.gaps.len()).sum()).into_iter()
        } else { Vec::new().into_iter() };
        let mut crossings: Vec<Vec<(Range<f32>, f32)>> = vec![vec![]; long.len()];
        for (i, band) in self.bands.iter().enumerate() {
            let at = |j: usize| Crossing::junction(self.bands[j+1].span.start - self.bands[j].span.end, long[j].width);
            let ends = [(i > 0).then(|| at(i-1)), (i < long.len()).then(|| at(i))];
            if !flex { short = g.style.axes[cross].rules(band.gaps.len()).into_iter(); }
            for gap in &band.gaps {
                let Some(rule) = short.next() else { break };
                let center = (gap.start + gap.end) * 0.5;
                g.emit(cross, rule, center, band.span.clone(), ends);
                let needs_cuts = |j: usize| visibility == RuleVisibility::Between || breaks == RuleBreak::Intersection ||
                    (breaks == RuleBreak::Normal && !self.bands[j].blocked.is_empty());
                if i > 0 && needs_cuts(i-1) { crossings[i-1].push((gap.clone(), rule.width)); }
                if i < long.len() && needs_cuts(i) { crossings[i].push((gap.clone(), rule.width)); }
            }
        }
        for (i, (rule, mut cuts)) in long.into_iter().zip(crossings).enumerate() {
            if rule.width == 0. { continue; }
            let a = &self.bands[i];
            let b = &self.bands[i+1];
            let center = (a.span.end + b.span.start) * 0.5;
            if visibility == RuleVisibility::Around && a.occupied.is_empty() && b.occupied.is_empty() {
                continue;
            }
            cuts.sort_unstable_by(|a,b| a.0.start.total_cmp(&b.0.start));
            // Resolve percentage insets against a single overlap window.
            let mut merged = 0;
            for k in 0..cuts.len() {
                if merged > 0 && (cuts[k].0.start < cuts[merged-1].0.end || cuts[k].0 == cuts[merged-1].0) {
                    cuts[merged-1].0.end = cuts[merged-1].0.end.max(cuts[k].0.end);
                    cuts[merged-1].1 = cuts[merged-1].1.max(cuts[k].1);
                } else {
                    cuts.swap(merged, k);
                    merged += 1;
                }
            }
            cuts.truncate(merged);
            let crossing = |end: f32, before: bool| {
                let edge = |r: &Range<f32>| if before { r.start } else { r.end };
                let k = cuts.partition_point(|(cut, _)| edge(cut) < end);
                let (cut, width) = cuts.get(k)?;
                (edge(cut) == end).then(|| Crossing::junction(cut.end - cut.start, *width))
            };
            let emit = |g: &mut Geometry, span: Range<f32>| {
                if span.end > span.start {
                    let ends = [crossing(span.start, false), crossing(span.end, true)];
                    g.emit(axis, rule, center, span, ends);
                }
            };
            if visibility == RuleVisibility::Between {
                // Both adjacent lanes must contain distinct items here. Walk
                // the two sorted lists together, dropping any one-sided tail.
                let (mut x, mut y) = (0, 0);
                let mut pending: Option<Range<f32>> = None;
                while let (Some((left, u)), Some((right, v))) = (a.occupied.get(x), b.occupied.get(y)) {
                    let part = u.start.max(v.start)..u.end.min(v.end);
                    if left != right && part.start < part.end {
                        if let Some(prev) = pending.as_mut().filter(|prev| breaks != RuleBreak::Intersection
                            && crossing(prev.end, true).is_some_and(|c| part.start <= prev.end + c.gap)) {
                            prev.end = prev.end.max(part.end);
                        } else if let Some(prev) = pending.replace(part) {
                            emit(g, prev);
                        }
                    }
                    if u.end <= v.end { x += 1; }
                    if v.end <= u.end { y += 1; }
                }
                if let Some(prev) = pending { emit(g, prev); }
                continue;
            }
            let mut start = self.along.start;
            let gap = if breaks == RuleBreak::None { 0. } else { self.lane_gap.unwrap_or_default() };
            let mut blocks = a.blocked.iter().filter(|_| breaks != RuleBreak::None || visibility == RuleVisibility::Around)
                .map(|r| r.start-gap..r.end+gap).peekable();
            for (cut, _) in &cuts {
                while let Some(block) = blocks.next_if(|r| r.end < cut.start) {
                    emit(g, start..block.start);
                    start = start.max(block.end);
                }
                let touches = blocks.peek().is_some_and(|r| r.start <= cut.end);
                if touches || breaks == RuleBreak::Intersection {
                    let end = if touches { blocks.peek().unwrap().start.min(cut.start) } else { cut.start };
                    emit(g, start..end);
                    start = start.max(cut.end);
                    while let Some(block) = blocks.next_if(|r| r.start <= cut.end) {
                        start = start.max(block.end);
                    }
                }
            }
            for block in blocks {
                emit(g, start..block.start);
                start = start.max(block.end);
            }
            let occupied_after = |band: &Band| band.occupied.last().is_some_and(|(_, item)| item.end > start);
            if visibility != RuleVisibility::Around || occupied_after(a) || occupied_after(b) {
                emit(g, start..self.along.end);
            }
        }
        self.geometry.finish()
    }
}

pub(crate) struct LaneItem {
    pub span: Range<usize>,
    pub at: f32,
    pub across: Range<f32>,
    pub along: Range<f32>,
}

/// Stack coordinates are in packing order, before a possible fill reversal.
/// The item iterator is sorted by placement, including dense backfills.
pub(crate) fn lanes<'a>(g: &Grid<'_>, p: &Positions, style: GapDecorations, axis: usize, reversed: [bool; 2],
    stack: Range<f32>, size: f32, gap: f32, items: impl Iterator<Item = &'a LaneItem>) -> Vec<CollapsedSeg> {
    let mut extent = [size; 2];
    extent[axis] = p.extent;
    let mut geometry = Geometry::new(style, GridCoordMap::of(g.style), extent);
    geometry.flip[1-axis] ^= reversed[1-axis];
    geometry.reverse_insets(axis, reversed[1-axis]);
    let mut bands: Vec<_> = p.start.iter().zip(&p.end).map(|(&start, &end)| Band {
        span: start..end, ..Default::default()
    }).collect();
    for (id, item) in items.enumerate() {
        // A gutter before a spanner appears across its entire span.
        let follows = bands[item.span.clone()].iter().any(|b| b.placed);
        for i in item.span.clone() {
            let band = &mut bands[i];
            if follows { band.gaps.push(item.at-gap..item.at); }
            band.placed = true;
            if item.across.start < band.span.end && item.across.end > band.span.start {
                if geometry.style.axes[axis].visibility != RuleVisibility::All {
                    band.occupied.push((id, item.along.clone()));
                }
                if i+1 < item.span.end && item.across.end > p.start[i+1] { band.blocked.push(item.along.clone()); }
            }
        }
    }
    let mut tracks = g.tracks[axis].iter();
    bands.retain(|_| tracks.next().is_some_and(|t| !t.collapsed));
    Bands { geometry, axis, along: stack, bands, reverse_list: reversed[axis], lane_gap: Some(gap) }.paint()
}

/// Multicol rows are split by spanners. A wrap makes a row gutter, while
/// a spanner interrupts column rules without generating another row rule.
struct ColumnRow {
    span: Range<f32>,
    occupied: usize,
    gutter_before: Option<usize>,
}

pub(super) struct ColumnRules {
    geometry: Geometry,
    rows: Vec<ColumnRow>,
    gutters: usize,
    count: usize,
    width: f32,
    gap: f32,
}

impl ColumnRules {
    pub(super) fn new(style: &makepad_web_css::ComputedStyle, inline: f32, count: usize, width: f32, gap: f32) -> Option<Self> {
        use makepad_web_css::PropId;
        let mut d = style.gap_decorations()?;
        // In multicol the normal column rule only separates occupied columns.
        if matches!(style.box_style.ext.as_ref()?.extra(PropId::ColumnRuleVisibilityItems), None | Some("normal")) {
            d.axes[0].visibility = RuleVisibility::Between;
        }
        // Vertical-rl multicol positions are negative until the block size is known.
        let geometry = Geometry::new(d, GridCoordMap::of(style), [inline, 0.]);
        Some(Self { geometry, rows: Vec::new(), gutters: 0, count, width, gap })
    }

    pub(super) fn column(&mut self, column: usize, span: Range<f32>, starts_run: bool, at_break: bool) {
        if starts_run || column == 0 {
            let gutter_before = (!starts_run).then(|| {
                self.gutters += 1;
                self.gutters - 1
            });
            // The assignment sequence advances through suppressed gutters.
            self.rows.push(ColumnRow { span, occupied: column + 1, gutter_before: gutter_before.filter(|_| !at_break) });
        } else if let Some(row) = self.rows.last_mut() {
            row.occupied = column + 1;
        }
    }

    pub(super) fn paint(mut self) -> Vec<CollapsedSeg> {
        let g = &mut self.geometry;
        let pitch = self.width + self.gap;
        let visibility = g.style.axes[0].visibility;
        let gaps = |row: &ColumnRow| match visibility {
            RuleVisibility::All => self.count.max(row.occupied).saturating_sub(1),
            RuleVisibility::Around if row.occupied < self.count => row.occupied,
            _ => row.occupied.saturating_sub(1),
        };
        let columns = g.style.axes[0].rules(self.rows.iter().map(gaps).max().unwrap_or(0));
        let rows = g.style.axes[1].rules(self.gutters);
        let mut open = vec![None; columns.len()];
        let column_break = g.style.axes[0].breaks;
        let row_visibility = g.style.axes[1].visibility;
        let occupied = |prev: &ColumnRow, row: &ColumnRow| match row_visibility {
            RuleVisibility::All => self.count,
            RuleVisibility::Between => prev.occupied.min(row.occupied),
            RuleVisibility::Around => prev.occupied.max(row.occupied),
        };
        for (i, row) in self.rows.iter().enumerate() {
            let n = gaps(row);
            let next = self.rows.get(i + 1);
            let crossing = |i: usize, column: usize| {
                let j = self.rows.get(i)?.gutter_before?;
                let prev = &self.rows[i-1];
                let row = &self.rows[i];
                let visible = column < occupied(prev, row);
                Some(Crossing { gap: row.span.start - prev.span.end, width: visible.then_some(rows[j].width) })
            };
            for j in 0..n {
                let start = *open[j].get_or_insert(i);
                // In multicol a normal column rule stops at each row gutter.
                let join = column_break == RuleBreak::None && next.is_some_and(|r| j < gaps(r));
                if join { continue; }
                open[j] = None;
                let center = pitch * (j+1) as f32 - self.gap * 0.5;
                g.emit(0, columns[j], center, self.rows[start].span.start..row.span.end, [crossing(start,j), crossing(i+1,j)]);
            }
            let Some(k) = row.gutter_before else { continue };
            let prev = &self.rows[i-1];
            let center = (prev.span.end + row.span.start) * 0.5;
            let cells = occupied(prev, row);
            let extent = if cells == self.count { g.extent[0] } else { cells as f32 * pitch - self.gap };
            let mut start = 0.;
            let mut before = None;
            if g.style.axes[1].breaks == RuleBreak::Intersection && g.style.axes[1].insets[2..].iter().any(Option::is_some) {
                for (j, col) in columns.iter().take(cells.saturating_sub(1)).enumerate() {
                    let end = (j+1) as f32 * pitch;
                    let junction = Some(Crossing::junction(self.gap, col.width));
                    g.emit(1, rows[k], center, start..end-self.gap, [before, junction]);
                    start = end;
                    before = junction;
                }
            }
            let after = (cells < self.count && cells <= columns.len()).then(|| Crossing::junction(self.gap, columns[cells-1].width));
            g.emit(1, rows[k], center, start..extent, [before, after]);
        }
        self.geometry.finish()
    }
}
