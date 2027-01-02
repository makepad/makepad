#![forbid(unsafe_code)]
//! Grid line resolution, item placement and occupied slots.

use makepad_compact_str::CompactStr;
use crate::box_tree::BoxNode;
use makepad_web_css::{GridAutoFlow, GridLine, MAX_GRID_LINE, MAX_GRID_TRACKS};
use makepad_web_types::{EdgeSizes, Rect};
use makepad_web_css::FastMap;
use std::ops::Range;

/// Track geometry cached on a grid container fragment so any out-of-flow descendant
/// whose containing block is that grid container can resolve its grid-area CB (Grid 1 §9.1).
pub(crate) struct GridAbsInfo {
    /// Logical track sizes and explicit ranges before grid-lanes abspos overrides.
    pub used_all_tracks: (Vec<f32>, Vec<f32>),
    pub used_explicit_range: (Range<usize>, Range<usize>),
    /// Physical x coordinates of an exported vertical grid baseline, relative to its content box.
    pub block_baselines: [Option<f32>; 2],
    pub inline: crate::grid_subgrid::InlineGroups,
    pub x_start: Vec<f32>,
    pub x_end: Vec<f32>,
    pub y_start: Vec<f32>,
    pub y_end: Vec<f32>,
    pub explicit: [Range<usize>; 2],
    pub names: [Vec<(CompactStr, usize)>; 2],
    pub padding: EdgeSizes,
    pub width: f32,
    pub height: f32,
    /// Columns run along the physical y axis (`rtl`: from the bottom);
    /// rows along x, from the right edge when `Some(true)`.
    pub vertical: Option<bool>,
    pub rtl: bool,
}

impl GridAbsInfo {
    /// Grid-area containing block in the grid container's padding-box coordinates.
    pub(crate) fn area_for(&self, b: &BoxNode<'_>) -> Rect {
        let cs = &b.style.box_style;
        let vertical = self.vertical.is_some();
        // Track counts and positions per logical axis: columns, rows.
        let lines = |axis: usize| if (axis == 0) != vertical { (&self.x_start, &self.x_end) } else { (&self.y_start, &self.y_end) };
        let span = |axis: usize, start, end| {
            abspos_span(start, end, self.explicit[axis].len(), self.explicit[axis].start, lines(axis).0.len(), &self.names[axis])
        };
        let col = span(0, &cs.grid.grid_column_start, &cs.grid.grid_column_end);
        let row = span(1, &cs.grid.grid_row_start, &cs.grid.grid_row_end);
        let (xs, ys, x_rev, y_rev) = match self.vertical {
            Some(block_rev) => (row, col, block_rev, self.rtl),
            None => (col, row, self.rtl, false),
        };
        let p = &self.padding;
        let (gx, gw) = axis_bounds(xs, &self.x_start, &self.x_end, if x_rev { p.right } else { p.left }, self.width,
            if x_rev { p.left } else { p.right }, x_rev);
        let (gy, gh) = axis_bounds(ys, &self.y_start, &self.y_end, if y_rev { p.bottom } else { p.top }, self.height,
            if y_rev { p.top } else { p.bottom }, y_rev);
        Rect::new(gx + self.padding.left, gy + self.padding.top, gw, gh)
    }
}

fn axis_bounds(
    span: (Option<usize>, Option<usize>),
    start: &[f32],
    end: &[f32],
    pad_start: f32,
    extent: f32,
    pad_end: f32,
    rtl: bool,
) -> (f32, f32) {
    let n = start.len();
    let line_start = |k: usize| if n == 0 { 0.0 } else if k < n { start[k] } else { end[n - 1] };
    let line_end = |k: usize| if n == 0 { 0.0 } else if k > 0 { end[k - 1] } else { start[0] };
    let lo = span.0.map_or(-pad_start, line_start);
    let hi = span.1.map_or(extent + pad_end, line_end);
    if rtl {
        let r_lo = extent - hi;
        let r_hi = extent - lo;
        (r_lo, (r_hi - r_lo).max(0.0))
    } else {
        (lo, (hi - lo).max(0.0))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Request {
    pub(crate) start: Option<i32>,
    pub(crate) count: usize,
}

fn first_line(names: &[(CompactStr, usize)], is: impl Fn(&str) -> bool) -> Option<i32> {
    names.iter().filter(|(m, _)| is(m)).map(|(_, l)| *l as i32).min()
}

/// The line a bare `name` picks: the edge `<name>-start` or `<name>-end` of an area first.
fn area_line(names: &[(CompactStr, usize)], name: &str, side: &str, explicit: usize) -> i32 {
    first_line(names, |m| m.strip_suffix(side).and_then(|m| m.strip_suffix('-')) == Some(name))
        .or_else(|| first_line(names, |m| m == name))
        .unwrap_or(explicit as i32 + 1)
}

/// The 0-based index of the `n`th line named `name` (from the end when
/// `n < 0`). Lines past the explicit grid carry every name (Grid 1 §8.3).
fn named_line(names: &[(CompactStr, usize)], name: &str, n: i32, explicit: usize) -> i32 {
    let mut lines: Vec<i32> = names.iter().filter(|(m, _)| m == name).map(|(_, l)| *l as i32).collect();
    lines.sort_unstable();
    lines.dedup();
    let k = n.unsigned_abs() as usize;
    match (n > 0, lines.len() >= k) {
        (true, true) => lines[k - 1],
        (true, false) => (explicit + k - lines.len()) as i32,
        (false, true) => lines[lines.len() - k],
        (false, false) => -((k - lines.len()) as i32),
    }
}

/// The line `n` lines named `name` away from line `from`, searching forwards or backwards.
fn span_to(names: &[(CompactStr, usize)], name: &str, n: u16, from: i32, forward: bool, explicit: usize) -> i32 {
    let mut lines: Vec<i32> = names.iter().filter(|(m, _)| m == name).map(|(_, l)| *l as i32).collect();
    lines.sort_unstable();
    lines.dedup();
    let n = usize::from(n.max(1));
    if forward {
        let after: Vec<i32> = lines.into_iter().filter(|l| *l > from).collect();
        after.get(n - 1).copied().unwrap_or_else(|| from.max(explicit as i32) + (n - after.len()) as i32)
    } else {
        let before: Vec<i32> = lines.into_iter().filter(|l| *l < from).collect();
        before.len().checked_sub(n).map_or_else(|| from.min(0) - (n - before.len()) as i32, |i| before[i])
    }
}

pub(crate) fn request(start: &GridLine, end: &GridLine, explicit: usize, names: &[(CompactStr, usize)]) -> Request {
    let limit = MAX_GRID_LINE;
    let line = |l: &GridLine, side: &str| match l {
        GridLine::Line(n) if *n > 0 => Some(n.min(&limit) - 1),
        GridLine::Line(n) if *n < 0 => Some(explicit as i32 + 1 + n.max(&-limit)),
        GridLine::Named(name, 0) => Some(area_line(names, name, side, explicit)),
        GridLine::Named(name, n) => Some(named_line(names, name, *n, explicit)),
        _ => None,
    };
    let span = |l: &GridLine| if let GridLine::Span(n) = l { usize::from(*n).clamp(1, MAX_GRID_LINE as usize) } else { 1 };
    let between = |a: i32, b: i32| Request { start: Some(a.min(b)), count: a.abs_diff(b).clamp(1, MAX_GRID_LINE as u32) as usize };
    match (line(start, "start"), line(end, "end")) {
        (Some(a), Some(b)) => between(a, b),
        (Some(a), None) => match end {
            GridLine::SpanNamed(n, name) => between(a, span_to(names, name, *n, a, true, explicit)),
            _ => Request { start: Some(a), count: span(end) },
        },
        (None, Some(b)) => match start {
            GridLine::SpanNamed(n, name) => between(span_to(names, name, *n, b, false, explicit), b),
            _ => Request { start: Some(b - span(start) as i32), count: span(start) },
        },
        // Two spans: the end one is dropped (Grid 1 §8.3.1); a named span alone is 1.
        (None, None) if matches!(start, GridLine::Span(_)) => Request { start: None, count: span(start) },
        (None, None) => Request { start: None, count: span(end) },
    }
}

/// Grid 1 §9.1: resolve a grid-placement pair for an absolutely positioned child.
/// Returns `(start, end)` as 0-based line indices into `0..=total` (existing grid),
/// where `None` means `auto` (the grid container's corresponding padding edge).
pub(crate) fn abspos_span(
    start: &GridLine,
    end: &GridLine,
    explicit: usize,
    leading: usize,
    total: usize,
    names: &[(CompactStr, usize)],
) -> (Option<usize>, Option<usize>) {
    let line = |l: &GridLine, side: &str| match l {
        GridLine::Line(n) if *n > 0 => Some(*n - 1),
        GridLine::Line(n) if *n < 0 => Some(explicit as i32 + 1 + *n),
        GridLine::Named(name, 0) => Some(area_line(names, name, side, explicit)),
        GridLine::Named(name, n) => Some(named_line(names, name, *n, explicit)),
        _ => None,
    };
    let (a, b) = match (line(start, "start"), line(end, "end")) {
        (Some(a), Some(b)) if a == b => (Some(a), Some(a.saturating_add(1))),
        (Some(a), Some(b)) => (Some(a.min(b)), Some(a.max(b))),
        (Some(a), None) => match end {
            GridLine::Span(k) => (Some(a), Some(a + i32::from((*k).max(1)))),
            GridLine::SpanNamed(k, name) => (Some(a), Some(span_to(names, name, *k, a, true, explicit))),
            _ => (Some(a), None),
        },
        (None, Some(b)) => match start {
            GridLine::Span(k) => (Some(b - i32::from((*k).max(1))), Some(b)),
            GridLine::SpanNamed(k, name) => (Some(span_to(names, name, *k, b, false, explicit)), Some(b)),
            _ => (None, Some(b)),
        },
        (None, None) => (None, None),
    };
    let check = |v: Option<i32>| {
        v.and_then(|x| {
            let s = x + leading as i32;
            (0..=total as i32).contains(&s).then_some(s as usize)
        })
    };
    (check(a), check(b))
}

pub(crate) struct Item<'a> {
    pub(crate) node: &'a BoxNode<'a>,
    pub(crate) inline_baseline: Option<bool>,
    /// `align-content` baseline sharing, along the item's own block axis.
    pub(crate) content_baseline: Option<bool>,
    pub(crate) request: [Request; 2],
    pub(crate) area: [Range<usize>; 2], // columns, rows
}

pub(crate) fn inline_baseline_mode(item: &makepad_web_css::BoxStyle, parent: &makepad_web_css::BoxStyle) -> Option<bool> {
    use crate::align_util::{resolve_justify_self, SelfKw};
    match resolve_justify_self(item, parent).kw {
        SelfKw::FirstBaseline => Some(false),
        SelfKw::LastBaseline => Some(true),
        _ => None,
    }
}

// The reserved column stores the end of each occupied prefix. A wide prefix
// stays one entry per row even when implicit tracks extend the grid past it.
#[derive(Default)]
pub(crate) struct Slots {
    pub(crate) used: FastMap<(usize, usize), usize>,
}

impl Slots {
    pub(crate) fn occupy(&mut self, major: Range<usize>, minor: Range<usize>) {
        for row in major {
            let key = (row, MAX_GRID_TRACKS);
            let prefix = self.used.get(&key).copied().unwrap_or(0);
            if minor.start <= prefix {
                if minor.end > prefix {
                    self.used.insert(key, minor.end);
                }
            } else {
                self.used.extend(minor.clone().map(|column| ((row, column), column + 1)));
            }
        }
    }

    pub(crate) fn next_minor(&self, major: Range<usize>, minor: Range<usize>) -> Option<usize> {
        let mut next = None;
        for row in major {
            let prefix = self.used.get(&(row, MAX_GRID_TRACKS)).copied().unwrap_or(0);
            if minor.start < prefix {
                next = Some(next.unwrap_or(0).max(prefix));
                if prefix == MAX_GRID_TRACKS { return next; }
            }
            if let Some(end) = (minor.start.max(prefix)..minor.end).rev().find_map(|col| self.used.get(&(row, col))) {
                next = Some(next.unwrap_or(0).max(*end));
            }
        }
        next
    }
}

pub(crate) fn place(items: &mut [Item<'_>], mut extent: [usize; 2], flow: GridAutoFlow) -> [usize; 2] {
    let fast = usize::from(matches!(flow, GridAutoFlow::Column | GridAutoFlow::ColumnDense));
    let slow = 1 - fast;
    let dense = matches!(flow, GridAutoFlow::RowDense | GridAutoFlow::ColumnDense);
    for it in items.iter() {
        for (i, req) in it.request.iter().enumerate() {
            extent[i] = extent[i].max(req.start.unwrap_or(0) as usize + req.count).min(MAX_GRID_TRACKS);
        }
    }
    let mut slots = Slots::default();
    let mut cursor = (0, 0);
    // For a fixed span, slots rejected by an earlier dense search stay
    // occupied. Resume there until an implicit column widens the search.
    let mut dense_starts = FastMap::default();
    let mut sparse_lines = FastMap::default();
    let mut last_occupied = None;
    // Slow-axis auto items share one cursor in order, even with a definite fast axis.
    for phase in [2, 1, 0] {
        for it in items.iter_mut() {
            let a = it.request[slow];
            let b = it.request[fast];
            if a.start.map_or(0, |_| 1 + usize::from(b.start.is_some())) != phase {
                continue;
            }
            let fixed_a = a.start.map(|v| v as usize);
            let fixed_b = b.start.map(|v| v as usize);
            let mut r = fixed_a.unwrap_or(if dense { 0 } else { cursor.0 });
            let mut c = fixed_b.unwrap_or(if dense || fixed_a.is_some() { 0 } else { cursor.1 });
            let key = (fixed_a, fixed_b, a.count, b.count);
            if phase != 2 {
                if dense {
                    if let Some(&(row, col)) = dense_starts.get(&key) {
                        (r, c) = (row, col);
                    }
                } else if let Some(row) = fixed_a {
                    c = *sparse_lines.get(&row).unwrap_or(&0);
                }
                if fixed_b.is_some() && fixed_a.is_none() && !dense && c < cursor.1 {
                    r += 1;
                }
                loop {
                    if r + a.count > MAX_GRID_TRACKS {
                        r = MAX_GRID_TRACKS - a.count;
                        c = c.min(MAX_GRID_TRACKS - b.count);
                        break;
                    }
                    let limit = if fixed_a.is_some() { MAX_GRID_TRACKS } else { extent[fast] };
                    if c + b.count > limit {
                        if fixed_a.is_some() {
                            c = MAX_GRID_TRACKS - b.count;
                            break;
                        }
                        c = fixed_b.unwrap_or(0);
                        r += 1;
                        continue;
                    }
                    let Some(next) = slots.next_minor(r..r + a.count, c..c + b.count) else { break };
                    if fixed_b.is_some() {
                        r += 1;
                    } else {
                        c = next;
                    }
                }
            }
            it.area[slow] = r..r + a.count;
            it.area[fast] = c..c + b.count;
            let placed = (r, c, a.count, b.count);
            if last_occupied != Some(placed) {
                slots.occupy(it.area[slow].clone(), it.area[fast].clone());
                last_occupied = Some(placed);
            }
            if c + b.count > extent[fast] {
                dense_starts.clear();
            }
            if phase != 2 {
                if dense {
                    dense_starts.insert(key, (r, c));
                } else if let Some(row) = fixed_a {
                    sparse_lines.insert(row, c + b.count);
                }
            }
            extent[slow] = extent[slow].max(r + a.count);
            extent[fast] = extent[fast].max(c + b.count);
            if fixed_a.is_none() && !dense {
                cursor = (r, c + b.count);
            }
        }
    }
    extent
}
