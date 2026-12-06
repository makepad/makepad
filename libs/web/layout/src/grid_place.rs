//! Grid line resolution, item placement and occupied slots.

use crate::box_tree::BoxNode;
use makepad_web_css::{GridAutoFlow, GridLine, MAX_GRID_TRACKS};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Request {
    pub(crate) start: Option<i32>,
    pub(crate) count: usize,
}

/// The 0-based index of the `n`th line named `name` (from the end when
/// `n < 0`). Lines past the explicit grid carry every name (Grid 1 §8.3).
fn named_line(names: &[(String, usize)], name: &str, n: i32, explicit: usize) -> i32 {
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
fn span_to(names: &[(String, usize)], name: &str, n: u16, from: i32, forward: bool, explicit: usize) -> i32 {
    let mut lines: Vec<i32> = names.iter().filter(|(m, _)| m == name).map(|(_, l)| *l as i32).collect();
    lines.sort_unstable();
    lines.dedup();
    let n = usize::from(n.max(1));
    if forward {
        let after: Vec<i32> = lines.into_iter().filter(|l| *l > from).collect();
        after.get(n - 1).copied().unwrap_or(from.max(explicit as i32) + (n - after.len()) as i32)
    } else {
        let before: Vec<i32> = lines.into_iter().filter(|l| *l < from).collect();
        before.len().checked_sub(n).map_or(from.min(0) - (n - before.len()) as i32, |i| before[i])
    }
}

pub(crate) fn request(start: &GridLine, end: &GridLine, explicit: usize, names: &[(String, usize)]) -> Request {
    let limit = MAX_GRID_TRACKS as i32;
    let line = |l: &GridLine, side: &str| match l {
        GridLine::Line(n) if *n > 0 => Some(n.min(&limit) - 1),
        GridLine::Line(n) if *n < 0 => Some(explicit as i32 + 1 + n.max(&-limit)),
        // A bare name finds `<name>-start`/`-end` (an area's edge) first.
        GridLine::Named(name, 0) => {
            let edge = format!("{name}-{side}");
            Some(if names.iter().any(|(m, _)| *m == edge) { named_line(names, &edge, 1, explicit) } else { named_line(names, name, 1, explicit) })
        }
        GridLine::Named(name, n) => Some(named_line(names, name, *n, explicit)),
        _ => None,
    };
    let span = |l: &GridLine| if let GridLine::Span(n) = l { usize::from(*n).clamp(1, MAX_GRID_TRACKS) } else { 1 };
    let between = |a: i32, b: i32| Request { start: Some(a.min(b)), count: a.abs_diff(b).clamp(1, MAX_GRID_TRACKS as u32) as usize };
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

pub(crate) struct Item<'a> {
    pub(crate) node: &'a BoxNode<'a>,
    pub(crate) request: [Request; 2],
    pub(crate) area: [Range<usize>; 2], // columns, rows
}

// Allocate only occupied (row, column) pairs. The reserved column at the
// track limit represents a whole row, so a maximal span costs 1,000 entries.
#[derive(Default)]
pub(crate) struct Slots {
    pub(crate) used: HashSet<(usize, usize)>,
}

impl Slots {
    pub(crate) fn occupy(&mut self, major: Range<usize>, minor: Range<usize>) {
        for row in major {
            if minor.start == 0 && minor.end == MAX_GRID_TRACKS {
                self.used.insert((row, MAX_GRID_TRACKS));
            } else if !self.used.contains(&(row, MAX_GRID_TRACKS)) {
                self.used.extend(minor.clone().map(|column| (row, column)));
            }
        }
    }

    pub(crate) fn next_minor(&self, major: Range<usize>, minor: Range<usize>) -> Option<usize> {
        let mut next = None;
        for row in major {
            if self.used.contains(&(row, MAX_GRID_TRACKS)) {
                return Some(MAX_GRID_TRACKS);
            }
            if let Some(column) = minor.clone().rev().find(|&col| self.used.contains(&(row, col))) {
                next = Some(next.unwrap_or(0).max(column + 1));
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
    let mut dense_starts = HashMap::new();
    let mut sparse_lines = HashMap::new();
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
