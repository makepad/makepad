//! Closed profiles of a constraint sketch as a [`Sketch`]: its lines and arcs traced into loops
//! with exact arc segments, and its circles.

use super::System;
use crate::region::P2;
use crate::sketch::{Seg, Shape, Sketch};
use std::f64::consts::PI;

#[derive(Clone, Copy, Debug)]
pub struct ProfileOptions {
    /// Coordinate merge tolerance for distinct points made coincident (default 1e-4 mm).
    pub weld_tol: f64,
    /// Reject dangling non-construction open edges if true (default true). If false they are
    /// left out.
    pub require_closed: bool,
}

impl Default for ProfileOptions {
    fn default() -> Self {
        Self { weld_tol: 1e-4, require_closed: true }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProfileError {
    /// No closed non-construction geometry.
    Empty,
    /// An end of this line or arc ("line 3", "arc 0") meets nothing.
    OpenEdge { line_or_arc: String, endpoint: P2 },
    /// More than two edges meet here: mark the helper lines as construction.
    BranchVertex { at: P2, degree: usize },
    /// An edge of no length, or a loop that encloses no area.
    DegenerateLoop { at: P2 },
}

/// A circular arc, counter-clockwise from `from` to `to`.
#[derive(Clone, Copy)]
struct ArcGeom {
    center: P2,
    r: f64,
    sweep: f64,
    from: P2,
    to: P2,
}

impl ArcGeom {
    /// Area between the arc and its chord.
    fn segment_area(&self) -> f64 {
        0.5 * self.r * self.r * (self.sweep - self.sweep.sin())
    }

    /// The point is between the arc and its chord.
    fn segment_contains(&self, p: P2) -> bool {
        let (dx, dy) = (p[0] - self.center[0], p[1] - self.center[1]);
        let right_of_chord = (self.to[0] - self.from[0]) * (p[1] - self.from[1])
            - (self.to[1] - self.from[1]) * (p[0] - self.from[0]) < 0.0;
        dx * dx + dy * dy < self.r * self.r && right_of_chord
    }

    fn midpoint(&self) -> P2 {
        let a = (self.from[1] - self.center[1]).atan2(self.from[0] - self.center[0]) + 0.5 * self.sweep;
        [self.center[0] + self.r * a.cos(), self.center[1] + self.r * a.sin()]
    }
}

struct Edge {
    /// Welded vertices: a line's a and b, an arc's start and end.
    ends: [usize; 2],
    arc: Option<ArcGeom>,
    is_arc: bool,
    index: usize,
}

/// One traced loop: its edges in order, each with whether it runs from `ends[0]` to `ends[1]`.
struct Trace {
    steps: Vec<(usize, bool)>,
}

enum Outline<'a> {
    Loop(&'a Trace),
    Circle(P2, f64),
}

fn loop_area(trace: &Trace, edges: &[Edge], at: &[P2]) -> f64 {
    let mut area = 0.0;
    for &(e, forward) in &trace.steps {
        let edge = &edges[e];
        let (a, b) = if forward { (at[edge.ends[0]], at[edge.ends[1]]) } else { (at[edge.ends[1]], at[edge.ends[0]]) };
        area += 0.5 * (a[0] * b[1] - b[0] * a[1]);
        if let Some(arc) = &edge.arc {
            area += if forward { arc.segment_area() } else { -arc.segment_area() };
        }
    }
    area
}

fn loop_contains(trace: &Trace, edges: &[Edge], at: &[P2], p: P2) -> bool {
    let mut inside = false;
    for &(e, _) in &trace.steps {
        let edge = &edges[e];
        let (a, b) = (at[edge.ends[0]], at[edge.ends[1]]);
        if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < a[0] + (p[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0]) {
            inside = !inside;
        }
        // An arc adds or removes the area between it and its chord.
        if edge.arc.is_some_and(|arc| arc.segment_contains(p)) {
            inside = !inside;
        }
    }
    inside
}

pub(crate) fn extract_sketch(sys: &System, opts: ProfileOptions) -> Result<Sketch, ProfileError> {
    // Weld the edges' end points: one vertex per group of points within the tolerance, placed at
    // the group's first point.
    let mut ends: Vec<usize> = Vec::new();
    for (i, line) in sys.lines.iter().enumerate() {
        if !sys.is_line_construction(super::LineId(i)) {
            ends.extend([line.a.0, line.b.0]);
        }
    }
    for (i, arc) in sys.arcs.iter().enumerate() {
        if !sys.is_arc_construction(super::ArcId(i)) {
            ends.extend([arc.start.0, arc.end.0]);
        }
    }
    ends.sort_unstable();
    ends.dedup();
    let mut parents: Vec<usize> = (0..sys.points.len()).collect();
    fn root(parents: &mut [usize], mut node: usize) -> usize {
        while parents[node] != node {
            parents[node] = parents[parents[node]];
            node = parents[node];
        }
        node
    }
    let mut by_x = ends.clone();
    by_x.sort_by(|&a, &b| sys.at(super::PointId(a))[0].total_cmp(&sys.at(super::PointId(b))[0]));
    for (i, &a) in by_x.iter().enumerate() {
        let pa = sys.at(super::PointId(a));
        for &b in &by_x[i + 1..] {
            let pb = sys.at(super::PointId(b));
            if pb[0] - pa[0] > opts.weld_tol {
                break;
            }
            if (pb[0] - pa[0]).hypot(pb[1] - pa[1]) <= opts.weld_tol {
                let (ra, rb) = (root(&mut parents, a), root(&mut parents, b));
                parents[ra.max(rb)] = ra.min(rb);
            }
        }
    }
    let mut vertex_of = vec![usize::MAX; sys.points.len()];
    let mut at: Vec<P2> = Vec::new();
    for &p in &ends {
        let r = root(&mut parents, p);
        if vertex_of[r] == usize::MAX {
            vertex_of[r] = at.len();
            at.push(sys.at(super::PointId(r)));
        }
        vertex_of[p] = vertex_of[r];
    }

    let mut edges: Vec<Edge> = Vec::new();
    for (i, line) in sys.lines.iter().enumerate() {
        if !sys.is_line_construction(super::LineId(i)) {
            edges.push(Edge { ends: [vertex_of[line.a.0], vertex_of[line.b.0]], arc: None, is_arc: false, index: i });
        }
    }
    for (i, arc) in sys.arcs.iter().enumerate() {
        if !sys.is_arc_construction(super::ArcId(i)) {
            let ends = [vertex_of[arc.start.0], vertex_of[arc.end.0]];
            let center = sys.at(sys.circles[arc.circle.0].center);
            let (from, to) = (at[ends[0]], at[ends[1]]);
            let (u, v) = ([from[0] - center[0], from[1] - center[1]], [to[0] - center[0], to[1] - center[1]]);
            let sweep = (u[0] * v[1] - u[1] * v[0]).atan2(u[0] * v[0] + u[1] * v[1]).rem_euclid(2.0 * PI);
            // At least half the chord, so the arc spans its ends.
            let r = sys.radius(arc.circle).abs().max(0.5 * (to[0] - from[0]).hypot(to[1] - from[1]));
            edges.push(Edge { ends, arc: Some(ArcGeom { center, r, sweep, from, to }), is_arc: true, index: i });
        }
    }
    // A circle that backs an arc is not a shape of its own.
    let mut backs_arc = vec![false; sys.circles.len()];
    for arc in &sys.arcs {
        backs_arc[arc.circle.0] = true;
    }
    let circles: Vec<(P2, f64)> = (0..sys.circles.len())
        .filter(|&i| !backs_arc[i] && !sys.is_circle_construction(super::CircleId(i)))
        .map(|i| (sys.at(sys.circles[i].center), sys.radius(super::CircleId(i)).abs()))
        .collect();
    if edges.is_empty() && circles.is_empty() {
        return Err(ProfileError::Empty);
    }
    if let Some(edge) = edges.iter().find(|edge| edge.ends[0] == edge.ends[1]) {
        return Err(ProfileError::DegenerateLoop { at: at[edge.ends[0]] });
    }

    // Open ends, then branches.
    let mut alive = vec![true; edges.len()];
    let mut degree = vec![0usize; at.len()];
    for edge in &edges {
        degree[edge.ends[0]] += 1;
        degree[edge.ends[1]] += 1;
    }
    if opts.require_closed {
        for edge in &edges {
            if let Some(&v) = edge.ends.iter().find(|&&v| degree[v] == 1) {
                let line_or_arc = format!("{} {}", if edge.is_arc { "arc" } else { "line" }, edge.index);
                return Err(ProfileError::OpenEdge { line_or_arc, endpoint: at[v] });
            }
        }
    } else {
        // Drop dangling edges until every end left meets another.
        let mut changed = true;
        while changed {
            changed = false;
            for (e, edge) in edges.iter().enumerate() {
                if alive[e] && edge.ends.iter().any(|&v| degree[v] == 1) {
                    alive[e] = false;
                    degree[edge.ends[0]] -= 1;
                    degree[edge.ends[1]] -= 1;
                    changed = true;
                }
            }
        }
    }
    if let Some(v) = (0..at.len()).find(|&v| degree[v] > 2) {
        return Err(ProfileError::BranchVertex { at: at[v], degree: degree[v] });
    }

    // Every vertex left has two edges: walk each loop from its first edge.
    let mut incident = vec![[usize::MAX; 2]; at.len()];
    for (e, edge) in edges.iter().enumerate() {
        if alive[e] {
            for &v in &edge.ends {
                let slot = if incident[v][0] == usize::MAX { 0 } else { 1 };
                incident[v][slot] = e;
            }
        }
    }
    let mut used = vec![false; edges.len()];
    let mut traces: Vec<Trace> = Vec::new();
    for first in 0..edges.len() {
        if !alive[first] || used[first] {
            continue;
        }
        let mut steps = Vec::new();
        let (mut e, mut forward) = (first, true);
        loop {
            used[e] = true;
            steps.push((e, forward));
            let head = edges[e].ends[if forward { 1 } else { 0 }];
            let next = if incident[head][0] == e { incident[head][1] } else { incident[head][0] };
            if next == first {
                break;
            }
            forward = edges[next].ends[0] == head;
            e = next;
        }
        let mut trace = Trace { steps };
        let area = loop_area(&trace, &edges, &at);
        if !(area.abs() > opts.weld_tol * opts.weld_tol) {
            return Err(ProfileError::DegenerateLoop { at: at[edges[first].ends[0]] });
        }
        if area < 0.0 {
            trace.steps.reverse();
            for step in &mut trace.steps {
                step.1 = !step.1;
            }
        }
        traces.push(trace);
    }
    if traces.is_empty() && circles.is_empty() {
        return Err(ProfileError::Empty);
    }

    // A loop inside an odd number of other outlines is a hole: it runs clockwise.
    let outlines: Vec<Outline> = traces.iter().map(Outline::Loop)
        .chain(circles.iter().map(|&(center, r)| Outline::Circle(center, r)))
        .collect();
    let contains = |outline: &Outline, p: P2| match *outline {
        Outline::Loop(trace) => loop_contains(trace, &edges, &at, p),
        Outline::Circle(center, r) => (p[0] - center[0]).hypot(p[1] - center[1]) < r,
    };
    let mut shapes = Vec::with_capacity(outlines.len());
    for (i, outline) in outlines.iter().enumerate() {
        let trace = match *outline {
            Outline::Loop(trace) => trace,
            Outline::Circle(center, r) => {
                shapes.push(Shape::Circle { center, r });
                continue;
            }
        };
        // A point on the loop's own boundary.
        let first = &edges[trace.steps[0].0];
        let sample = match &first.arc {
            Some(arc) => arc.midpoint(),
            None => {
                let (a, b) = (at[first.ends[0]], at[first.ends[1]]);
                [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])]
            }
        };
        let depth = outlines.iter().enumerate().filter(|&(j, other)| j != i && contains(other, sample)).count();
        let clockwise = depth % 2 == 1;
        let mut steps = trace.steps.clone();
        if clockwise {
            steps.reverse();
            for step in &mut steps {
                step.1 = !step.1;
            }
        }
        let tail = |&(e, forward): &(usize, bool)| edges[e].ends[if forward { 0 } else { 1 }];
        let start = at[tail(&steps[0])];
        let segs = steps.iter().map(|&(e, forward)| {
            let edge = &edges[e];
            let to = at[edge.ends[if forward { 1 } else { 0 }]];
            match &edge.arc {
                // The radius's sign is the direction: an arc walked backwards is clockwise.
                Some(arc) => Seg::ArcRadius { to, r: if forward { arc.r } else { -arc.r }, large: arc.sweep > PI },
                None => Seg::Line(to),
            }
        }).collect();
        shapes.push(Shape::Path { start, segs });
    }
    Ok(Sketch::new(shapes))
}
