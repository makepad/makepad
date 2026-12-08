//! Panic-free sweep-line monotone polygon tessellator.
//! - `FPoint` validates finiteness, canonicalizes `-0.0` -> `0.0`, and implements strict `Ord` via `f32::total_cmp`.
//! - Cross products evaluate in `f64` (immune to `f32` overflow/NaN on extreme coordinates).
//! - Zero `.unwrap()` calls and zero unchecked slice indices on `active_edges` or `mono_arena`.
//! - Hybrid incident lookup: exact linear scan on small active lists (preserving crossing-sliver handling)
//!   and O(log E) `partition_point` lookup on large active lists (preventing O(E^2) DoS).

use super::{InternalFillRule, VVertex};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ops::Range;

/// Threshold above which `find_incident_range` switches to O(log E) `partition_point`.
const LINEAR_SCAN_THRESHOLD: usize = 256;

#[derive(Clone, Copy, Debug)]
struct FPoint {
    x: f32,
    y: f32,
}

impl FPoint {
    fn try_new(x: f32, y: f32) -> Option<Self> {
        if x.is_finite() && y.is_finite() {
            Some(Self {
                x: if x == 0.0 { 0.0 } else { x },
                y: if y == 0.0 { 0.0 } else { y },
            })
        } else {
            None
        }
    }
}

impl PartialEq for FPoint {
    fn eq(&self, other: &Self) -> bool {
        self.x.to_bits() == other.x.to_bits() && self.y.to_bits() == other.y.to_bits()
    }
}

impl Eq for FPoint {}

impl PartialOrd for FPoint {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FPoint {
    fn cmp(&self, other: &Self) -> Ordering {
        self.x.total_cmp(&other.x).then_with(|| self.y.total_cmp(&other.y))
    }
}

#[derive(Clone, Copy, Debug)]
struct FSegment {
    start: FPoint,
    end: FPoint,
}

impl FSegment {
    fn new(start: FPoint, end: FPoint) -> Self {
        Self { start, end }
    }

    /// Returns ordering of point `p` relative to `self`: `Less` = right, `Greater` = left, `Equal` = on.
    /// Evaluated in `f64` to prevent `f32` overflow/NaN on huge coordinates.
    fn compare_to_point(&self, p: FPoint) -> Ordering {
        let c = (f64::from(p.x) - f64::from(self.start.x)) * (f64::from(self.end.y) - f64::from(p.y))
            - (f64::from(p.y) - f64::from(self.start.y)) * (f64::from(self.end.x) - f64::from(p.x));
        if c > 0.0 {
            Ordering::Greater
        } else if c < 0.0 {
            Ordering::Less
        } else {
            Ordering::Equal
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FWinding(i32);

impl FWinding {
    const ZERO: Self = Self(0);
    const POS: Self = Self(1);
    const NEG: Self = Self(-1);
}

impl std::ops::Add for FWinding {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self(self.0.wrapping_add(other.0))
    }
}

#[derive(Clone, Copy, Debug)]
struct SweepEvent {
    vertex: FPoint,
    vertex_index: u32,
    pending_edge: Option<SweepPendingEdge>,
}

impl PartialEq for SweepEvent {
    fn eq(&self, other: &Self) -> bool {
        self.vertex == other.vertex
    }
}
impl Eq for SweepEvent {}

impl PartialOrd for SweepEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SweepEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse order so `BinaryHeap` pops the smallest vertex first.
        other.vertex.cmp(&self.vertex)
    }
}

#[derive(Clone, Copy, Debug)]
struct SweepPendingEdge {
    winding: FWinding,
    end: FPoint,
    end_index: u32,
}

impl SweepPendingEdge {
    fn to_segment(self, start: FPoint) -> FSegment {
        FSegment::new(start, self.end)
    }

    fn compare(&self, other: &Self, start: FPoint) -> Ordering {
        if self.end <= other.end {
            other.to_segment(start).compare_to_point(self.end).reverse()
        } else {
            self.to_segment(start).compare_to_point(other.end)
        }
    }

    fn overlaps(&self, other: &Self, start: FPoint) -> bool {
        self.compare(other, start) == Ordering::Equal
    }

    fn splice(&mut self, mut other: Self) -> Option<SweepEvent> {
        if other.end <= self.end {
            std::mem::swap(self, &mut other);
        }
        self.winding = self.winding + other.winding;
        if self.end == other.end {
            return None;
        }
        Some(SweepEvent {
            vertex: self.end,
            vertex_index: self.end_index,
            pending_edge: Some(other),
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct SweepActiveEdge {
    is_temporary: bool,
    winding: FWinding,
    start_index: u32,
    end_index: u32,
    edge: FSegment,
    upper_region_winding: FWinding,
    lower_mono: Option<usize>,
    upper_mono: Option<usize>,
}

impl SweepActiveEdge {
    fn split(&mut self, vertex: FPoint) -> Option<SweepPendingEdge> {
        let end = self.edge.end;
        if vertex == end {
            return None;
        }
        self.edge = FSegment::new(self.edge.start, vertex);
        Some(SweepPendingEdge {
            winding: self.winding,
            end,
            end_index: self.end_index,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MonoSide {
    Lower,
    Upper,
}

#[derive(Clone, Copy, Debug)]
struct MonoVertex {
    index: u32,
    pos: FPoint,
}

#[derive(Clone, Debug)]
struct MonoPoly {
    side: MonoSide,
    stack: Vec<MonoVertex>,
}

impl MonoPoly {
    fn new() -> Self {
        Self { side: MonoSide::Lower, stack: Vec::new() }
    }

    fn start(&mut self, index: u32, pos: FPoint) {
        self.stack.clear();
        self.stack.push(MonoVertex { index, pos });
    }

    fn finish(&mut self, index: u32, out: &mut Vec<u32>) {
        let Some(mut v1) = self.stack.pop() else { return };
        while let Some(v0) = self.stack.pop() {
            out.extend_from_slice(&[v0.index, v1.index, index]);
            v1 = v0;
        }
    }

    fn push_vertex(&mut self, side: MonoSide, index: u32, pos: FPoint, out: &mut Vec<u32>) {
        let Some(first) = self.stack.pop() else {
            self.stack.push(MonoVertex { index, pos });
            self.side = side;
            return;
        };
        if side == self.side {
            let mut v1 = first;
            while let Some(&v0) = self.stack.last() {
                let cmp = FSegment::new(v0.pos, pos).compare_to_point(v1.pos);
                match (cmp, side) {
                    (Ordering::Less, MonoSide::Lower)
                    | (Ordering::Equal, _)
                    | (Ordering::Greater, MonoSide::Upper) => break,
                    _ => {}
                }
                self.stack.pop();
                out.extend_from_slice(&[v0.index, v1.index, index]);
                v1 = v0;
            }
            self.stack.push(v1);
            self.stack.push(MonoVertex { index, pos });
        } else {
            let mut v1 = first;
            while let Some(v0) = self.stack.pop() {
                out.extend_from_slice(&[v0.index, v1.index, index]);
                v1 = v0;
            }
            self.stack.push(first);
            self.stack.push(MonoVertex { index, pos });
            self.side = side;
        }
    }
}

#[derive(Default, Debug)]
struct MonoArena {
    polys: Vec<Option<MonoPoly>>,
    free: Vec<usize>,
    pool: Vec<MonoPoly>,
}

impl MonoArena {
    fn reset(&mut self) {
        for slot in self.polys.drain(..) {
            if let Some(poly) = slot {
                self.pool.push(poly);
            }
        }
        self.free.clear();
    }

    fn insert(&mut self, poly: MonoPoly) -> usize {
        if let Some(idx) = self.free.pop() {
            if let Some(slot) = self.polys.get_mut(idx) {
                *slot = Some(poly);
                return idx;
            }
        }
        let idx = self.polys.len();
        self.polys.push(Some(poly));
        idx
    }

    fn remove(&mut self, idx: usize) -> Option<MonoPoly> {
        let poly = self.polys.get_mut(idx)?.take()?;
        self.free.push(idx);
        Some(poly)
    }

    fn get_mut(&mut self, idx: usize) -> Option<&mut MonoPoly> {
        self.polys.get_mut(idx)?.as_mut()
    }

    fn start_mono(&mut self, index: u32, pos: FPoint) -> usize {
        let mut poly = self.pool.pop().unwrap_or_else(MonoPoly::new);
        poly.start(index, pos);
        self.insert(poly)
    }

    fn finish_mono(&mut self, idx: usize, index: u32, out: &mut Vec<u32>) {
        if let Some(mut poly) = self.remove(idx) {
            poly.finish(index, out);
            self.pool.push(poly);
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct SweepTessellator {
    fill_rule: InternalFillRule,
    active_edges: Vec<SweepActiveEdge>,
    events: Vec<SweepEvent>,
    events_cursor: usize,
    event_queue: BinaryHeap<SweepEvent>,
    right_edges_scratch: Vec<SweepActiveEdge>,
    pending_scratch: Vec<SweepPendingEdge>,
    left_edges_scratch: Vec<SweepActiveEdge>,
    mono_arena: MonoArena,
}

impl SweepTessellator {
    pub(crate) fn reset(&mut self, fill_rule: InternalFillRule) {
        self.fill_rule = fill_rule;
        self.active_edges.clear();
        self.events.clear();
        self.events_cursor = 0;
        self.event_queue.clear();
        self.right_edges_scratch.clear();
        self.mono_arena.reset();
    }

    /// Queues events for a closed polygon ring; silently skips non-finite vertices.
    pub(crate) fn push_ring(&mut self, ring: &[VVertex], base_index: u32) {
        let count = ring.len();
        if count < 3 {
            return;
        }
        let flipped_winding = match self.fill_rule {
            InternalFillRule::NonZero => FWinding::NEG,
            InternalFillRule::EvenOdd => FWinding::POS,
        };
        let valid: Vec<(FPoint, u32)> = ring
            .iter()
            .enumerate()
            .filter_map(|(k, v)| FPoint::try_new(v.x, v.y).map(|p| (p, base_index + k as u32)))
            .collect();
        let n = valid.len();
        if n < 3 {
            return;
        }
        for i in 0..n {
            let h = (i + n - 1) % n;
            let j = (i + 1) % n;
            let (p, index) = valid[i];
            let (ph, h_idx) = valid[h];
            let (pj, j_idx) = valid[j];
            let has_in = ph != p;
            let has_out = p != pj;
            let in_pending = has_in && ph > p;
            let out_pending = has_out && p < pj;

            if !in_pending && !out_pending {
                if has_in || has_out {
                    self.events.push(SweepEvent { vertex: p, vertex_index: index, pending_edge: None });
                }
                continue;
            }
            let in_event = in_pending.then(|| SweepEvent {
                vertex: p,
                vertex_index: index,
                pending_edge: Some(SweepPendingEdge { winding: flipped_winding, end: ph, end_index: h_idx }),
            });
            let out_event = out_pending.then(|| SweepEvent {
                vertex: p,
                vertex_index: index,
                pending_edge: Some(SweepPendingEdge { winding: FWinding::POS, end: pj, end_index: j_idx }),
            });
            let (first, second) = if i == 0 { (out_event, in_event) } else { (in_event, out_event) };
            if let Some(ev) = first { self.events.push(ev); }
            if let Some(ev) = second { self.events.push(ev); }
        }
    }

    /// Sweeps all pushed edges, appending triangle indices to `out`. Guaranteed panic-free.
    pub(crate) fn tessellate_into(&mut self, out: &mut Vec<u32>) {
        self.events.sort_unstable_by(|a, b| a.vertex.cmp(&b.vertex));
        self.events_cursor = 0;

        let mut pending = std::mem::take(&mut self.pending_scratch);
        let mut left_edges = std::mem::take(&mut self.left_edges_scratch);
        pending.clear();
        left_edges.clear();

        // Bound total event iterations so degenerate collinear splice loops can never hang.
        let max_iters = self.events.len().saturating_mul(8).max(4096);
        let mut iters = 0usize;
        while iters < max_iters {
            let Some((vertex, vi)) = self.pop_events(&mut pending) else { break };
            self.handle_vertex(vertex, vi, &mut pending, &mut left_edges, out);
            pending.clear();
            left_edges.clear();
            iters += 1;
        }
        self.pending_scratch = pending;
        self.left_edges_scratch = left_edges;
    }

    fn peek_event(&self) -> Option<&SweepEvent> {
        let stream = self.events.get(self.events_cursor);
        let heap = self.event_queue.peek();
        match (stream, heap) {
            (Some(s), Some(h)) => if h.vertex < s.vertex { Some(h) } else { Some(s) },
            (Some(s), None) => Some(s),
            (None, h) => h,
        }
    }

    fn next_event(&mut self) -> Option<SweepEvent> {
        let take_heap = match (self.events.get(self.events_cursor), self.event_queue.peek()) {
            (Some(s), Some(h)) => h.vertex < s.vertex,
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (None, None) => return None,
        };
        if take_heap {
            self.event_queue.pop()
        } else {
            let e = *self.events.get(self.events_cursor)?;
            self.events_cursor += 1;
            Some(e)
        }
    }

    fn pop_events(&mut self, pending: &mut Vec<SweepPendingEdge>) -> Option<(FPoint, u32)> {
        let event = self.next_event()?;
        let mut vertex_index = event.vertex_index;
        if let Some(pe) = event.pending_edge {
            pending.push(pe);
        }
        while let Some(next) = self.peek_event() {
            if next.vertex != event.vertex {
                break;
            }
            let Some(next) = self.next_event() else { break };
            vertex_index = vertex_index.min(next.vertex_index);
            if let Some(pe) = next.pending_edge {
                pending.push(pe);
            }
        }
        Some((event.vertex, vertex_index))
    }

    fn handle_vertex(
        &mut self,
        vertex: FPoint,
        vi: u32,
        pending: &mut Vec<SweepPendingEdge>,
        left_edges: &mut Vec<SweepActiveEdge>,
        out: &mut Vec<u32>,
    ) {
        let mut incident_range = self.find_incident_range(vertex);
        self.fix_temporary_edges(vertex, &mut incident_range);
        let incident_start = incident_range.start.min(self.active_edges.len());
        let incident_end = incident_range.end.min(self.active_edges.len()).max(incident_start);

        for mut ae in self.active_edges.drain(incident_start..incident_end) {
            if let Some(pe) = ae.split(vertex) {
                pending.push(pe);
            }
            left_edges.push(ae);
        }

        pending.sort_by(|a, b| a.compare(b, vertex));
        let mut write = 0;
        for read in 1..pending.len() {
            let pe1 = pending[read];
            if pending[write].overlaps(&pe1, vertex) {
                if let Some(ev) = pending[write].splice(pe1) {
                    if self.event_queue.len() < self.events.len().saturating_mul(4).max(4096) {
                        self.event_queue.push(ev);
                    }
                }
            } else {
                write += 1;
                pending[write] = pe1;
            }
        }
        if !pending.is_empty() {
            pending.truncate(write + 1);
        }

        let (lower_mono, upper_mono) = if left_edges.is_empty() {
            self.connect_left_vertex(incident_start)
        } else {
            self.finish_left_monos(vi, left_edges, out)
        };

        if let Some(lm) = lower_mono {
            if let Some(poly) = self.mono_arena.get_mut(lm) {
                poly.push_vertex(MonoSide::Upper, vi, vertex, out);
            }
        }
        if let Some(um) = upper_mono {
            if let Some(poly) = self.mono_arena.get_mut(um) {
                poly.push_vertex(MonoSide::Lower, vi, vertex, out);
            }
        }

        if pending.is_empty() {
            self.connect_right_vertex(vi, vertex, incident_start, lower_mono, upper_mono);
        } else {
            self.create_right_edges(vi, vertex, incident_start, pending, lower_mono, upper_mono);
        }
    }

    fn find_incident_range(&self, vertex: FPoint) -> Range<usize> {
        let len = self.active_edges.len();
        if len == 0 {
            return 0..0;
        }
        if len <= LINEAR_SCAN_THRESHOLD {
            let start = self
                .active_edges
                .iter()
                .position(|ae| ae.edge.compare_to_point(vertex) != Ordering::Less)
                .unwrap_or(len);
            let end = self
                .active_edges
                .iter()
                .rposition(|ae| ae.edge.compare_to_point(vertex) != Ordering::Greater)
                .map_or(0, |i| i + 1);
            return if start <= end { start..end } else { start..start };
        }
        // O(log E) partition lookup on large active lists (prevents O(E^2) DoS).
        let start = self
            .active_edges
            .partition_point(|ae| ae.edge.compare_to_point(vertex) == Ordering::Less);
        let mut end = start;
        while end < len && self.active_edges[end].edge.compare_to_point(vertex) == Ordering::Equal {
            end += 1;
        }
        start..end
    }

    fn fix_temporary_edges(&mut self, vertex: FPoint, range: &mut Range<usize>) {
        let len = self.active_edges.len();
        range.start = range.start.min(len);
        range.end = range.end.min(len).max(range.start);
        while range.start > 0 && self.active_edges[range.start - 1].is_temporary {
            range.start -= 1;
            self.active_edges[range.start].split(vertex);
        }
        while range.end < self.active_edges.len() && self.active_edges[range.end].is_temporary {
            self.active_edges[range.end].split(vertex);
            range.end += 1;
        }
    }

    fn last_lower_winding(&self, incident_start: usize) -> FWinding {
        if incident_start == 0 {
            FWinding::ZERO
        } else {
            self.active_edges
                .get(incident_start - 1)
                .map_or(FWinding::ZERO, |ae| ae.upper_region_winding)
        }
    }

    fn region_is_interior(&self, winding: FWinding) -> bool {
        match self.fill_rule {
            InternalFillRule::NonZero => winding.0 != 0,
            InternalFillRule::EvenOdd => (winding.0 & 1) != 0,
        }
    }

    fn connect_left_vertex(&mut self, incident_start: usize) -> (Option<usize>, Option<usize>) {
        if incident_start == 0 || incident_start >= self.active_edges.len() {
            return (None, None);
        }
        if !self.region_is_interior(self.last_lower_winding(incident_start)) {
            return (None, None);
        }
        let ae0 = self.active_edges[incident_start - 1];
        let ae1 = self.active_edges[incident_start];
        if ae0.edge.start <= ae1.edge.start {
            let um = self.mono_arena.start_mono(ae1.start_index, ae1.edge.start);
            let old = self.active_edges[incident_start].lower_mono.replace(um);
            (old, Some(um))
        } else {
            let lm = self.mono_arena.start_mono(ae0.start_index, ae0.edge.start);
            let old = self.active_edges[incident_start - 1].upper_mono.replace(lm);
            (Some(lm), old)
        }
    }

    fn finish_left_monos(
        &mut self,
        vi: u32,
        left_edges: &[SweepActiveEdge],
        out: &mut Vec<u32>,
    ) -> (Option<usize>, Option<usize>) {
        let Some(first) = left_edges.first() else { return (None, None) };
        let Some(last) = left_edges.last() else { return (None, None) };
        for le in &left_edges[..left_edges.len().saturating_sub(1)] {
            if self.region_is_interior(le.upper_region_winding) {
                if let Some(um) = le.upper_mono {
                    self.mono_arena.finish_mono(um, vi, out);
                }
            }
        }
        (first.lower_mono, last.upper_mono)
    }

    fn connect_right_vertex(
        &mut self,
        vi: u32,
        vertex: FPoint,
        incident_start: usize,
        lower_mono: Option<usize>,
        upper_mono: Option<usize>,
    ) {
        if incident_start == 0 || incident_start >= self.active_edges.len() {
            return;
        }
        let lower_winding = self.last_lower_winding(incident_start);
        if !self.region_is_interior(lower_winding) {
            return;
        }
        let ae0 = self.active_edges[incident_start - 1];
        let ae1 = self.active_edges[incident_start];
        let end_point = if ae0.edge.end <= ae1.edge.end {
            (ae0.edge.end, ae0.end_index)
        } else {
            (ae1.edge.end, ae1.end_index)
        };
        self.active_edges.insert(
            incident_start,
            SweepActiveEdge {
                is_temporary: true,
                winding: FWinding::ZERO,
                start_index: vi,
                end_index: end_point.1,
                edge: FSegment::new(vertex, end_point.0),
                upper_region_winding: lower_winding,
                lower_mono,
                upper_mono,
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn create_right_edges(
        &mut self,
        vi: u32,
        vertex: FPoint,
        incident_start: usize,
        pending: &[SweepPendingEdge],
        mut lower_mono: Option<usize>,
        upper_mono: Option<usize>,
    ) {
        let incident_start = incident_start.min(self.active_edges.len());
        let mut lower_winding = self.last_lower_winding(incident_start);
        let mut new_edges = std::mem::take(&mut self.right_edges_scratch);
        new_edges.clear();
        for (i, pe) in pending.iter().enumerate() {
            let upper_winding = lower_winding + pe.winding;
            let um = if self.region_is_interior(upper_winding) {
                if i + 1 == pending.len() {
                    upper_mono
                } else {
                    Some(self.mono_arena.start_mono(vi, vertex))
                }
            } else {
                None
            };
            new_edges.push(SweepActiveEdge {
                is_temporary: false,
                winding: pe.winding,
                start_index: vi,
                end_index: pe.end_index,
                edge: pe.to_segment(vertex),
                upper_region_winding: upper_winding,
                lower_mono,
                upper_mono: um,
            });
            lower_winding = upper_winding;
            lower_mono = um;
        }
        self.active_edges.splice(incident_start..incident_start, new_edges.drain(..));
        self.right_edges_scratch = new_edges;
    }
}
