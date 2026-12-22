//! Grid fitting for native-size grayscale text. Fit the edges of a stroke together,
//! then interpolate the intervening outline, including its curve control points.
use super::{Command, GlyphOutline, Point, SubimageMut, R};
use crate::raster::COVERAGE_PHASES;

#[derive(Clone, Copy)]
struct Edge<const N: usize> {
    at: f32,
    start: f32,
    end: f32,
    shift: [f32; N],
}

impl<const N: usize> Edge<N> {
    fn new(at: f32, start: f32, end: f32) -> Self {
        Self { at, start, end, shift: [0.0; N] }
    }

    // Opposite directions and a long shared run relative to the distance
    // between them distinguish a stem from the gap to the next stroke.
    fn stroke_ratio(self, other: Self, em: f32) -> f32 {
        let width = other.at - self.at;
        if width > em * 0.25 || (self.end - self.start) * (other.end - other.start) >= 0.0 {
            return 0.0;
        }
        let lo = self.start.min(self.end).max(other.start.min(other.end));
        let hi = self.start.max(self.end).min(other.start.max(other.end));
        (hi - lo).max(0.0) / width
    }

    fn limit_from(&mut self, other: Self) {
        let limit = (self.at - other.at).abs() * 0.5;
        for (shift, prev) in self.shift.iter_mut().zip(other.shift) {
            *shift = shift.clamp(prev - limit, prev + limit);
        }
    }
}

/// One sorted list of knots in device pixels. All N phases share the
/// same stroke pairs and use the same allocation as the original edges.
#[derive(Default)]
struct Axis<const N: usize>(Vec<Edge<N>>);

impl<const N: usize> Axis<N> {
    fn fit(&mut self, min: f32, max: f32, em: f32, zones: &[f32]) {
        let edges = &mut self.0;
        // Interpolate back to the side bearings outside the outermost stem.
        edges.push(Edge::new(min, 0.0, 0.0));
        edges.push(Edge::new(max, 0.0, 0.0));
        edges.sort_unstable_by(|a, b| a.at.total_cmp(&b.at));
        edges.dedup_by(|a, b| {
            if a.at != b.at {
                return false;
            }
            if (a.end - a.start).abs() > (b.end - b.start).abs() {
                *b = *a;
            }
            true
        });
        // Round and flat extrema share a row. Keep a little of the overshoot.
        let zone = |p: f32| zones.iter().find(|z| (p - **z).abs() <= em * 0.02)
            .map(|&z| z.round() + (p - z) * 0.25 - p);
        let mut i = 0;
        let mut kept = 0;
        let mut free_start = false;
        while i < edges.len() {
            let a = edges[i];
            i += 1;
            let za = zone(a.at);
            let Some(&b) = edges.get(i).filter(|&&b| {
                let score = a.stroke_ratio(b, em);
                score > 0.0 && edges.get(i + 1).is_none_or(|&c| score >= b.stroke_ratio(c, em))
            }) else {
                // A lone edge (for example the dot above a stem) must follow
                // the interpolation, never constrain its neighbours.
                if i == 1 || i == edges.len() || za.is_some() {
                    if i == 1 {
                        free_start = za.is_none();
                    }
                    edges[kept] = Edge { shift: [za.unwrap_or(0.0); N], ..a };
                    kept += 1;
                }
                continue;
            };
            // One crisp edge is enough. Anchor the nearer one and leave the
            // fractional part of the stem on the other side. Only subpixel
            // strokes gain weight, continuously from zero to one pixel.
            let zb = zone(b.at);
            let width = b.at - a.at;
            let weight = (1.0 - width).max(0.0) * width * 0.5;
            let shift = std::array::from_fn(|i| {
                let phase = i as f32 / N as f32;
                let snap = |p: f32| (p + phase).round() - (p + phase);
                let da = za.unwrap_or_else(|| snap(a.at));
                let db = zb.unwrap_or_else(|| snap(b.at));
                if zb.is_some() || (za.is_none() && db.abs() < da.abs()) { db - weight } else { da }
            });
            edges[kept] = Edge { shift, ..a };
            edges[kept + 1] = Edge { shift: shift.map(|v| v + weight), ..b };
            kept += 2;
            i += 1;
        }
        edges.truncate(kept);
        // A slope between 1/2 and 3/2 keeps counters open. Limit the
        // displacement towards both cell boundaries before interpolating,
        // so an overshoot cannot flatten against the edge of the bitmap.
        if free_start && kept > 1 {
            let next = edges[1];
            edges[0].limit_from(next);
        }
        let mut prev = edges[0];
        for edge in edges {
            for (i, shift) in edge.shift.iter_mut().enumerate() {
                let phase = i as f32 / N as f32;
                let lo = (min + phase).floor() - (min + phase) - (edge.at - min) * 0.5;
                let hi = (max + phase).ceil() - (max + phase) + (max - edge.at) * 0.5;
                *shift = shift.clamp(lo, hi);
            }
            if edge.at != prev.at {
                edge.limit_from(prev);
            }
            prev = *edge;
        }
    }

    fn shift(&self, p: f32, phase: usize) -> f32 {
        let (before, after) = self.0.split_at(self.0.partition_point(|edge| edge.at < p));
        match (before.last(), after.first()) {
            (Some(a), Some(b)) => a.shift[phase] + (b.shift[phase] - a.shift[phase]) * ((p - a.at) / (b.at - a.at)),
            (Some(edge), None) | (None, Some(edge)) => edge.shift[phase],
            _ => 0.0,
        }
    }
}

pub(crate) struct GridFit<'a> {
    outline: &'a GlyphOutline,
    em: f32,
    horizontal: Axis<COVERAGE_PHASES>,
    vertical: Axis<1>,
}

impl GlyphOutline {
    pub(crate) fn grid_fit(&self, em: f32, zones: &[f32]) -> GridFit<'_> {
        let scale = em / self.units_per_em;
        let x = |v: f32| (v - self.bounds.origin.x) * scale;
        let y = |v: f32| v * scale;
        let (mut horizontal, mut vertical) = (Axis::default(), Axis::default());
        let mut segment = |a: Point<f32>, b: Point<f32>| {
            if a.x == b.x && (a.y - b.y).abs() * scale >= 1.0 {
                horizontal.0.push(Edge::new(x(a.x), y(a.y), y(b.y)));
            }
            if a.y == b.y && (a.x - b.x).abs() * scale >= 1.0 {
                vertical.0.push(Edge::new(y(a.y), x(a.x), x(b.x)));
            }
        };
        let mut start = Point::default();
        let mut last = start;
        for &cmd in &self.commands {
            // At a curve's endpoint the adjacent control point gives its tangent.
            last = match cmd {
                Command::MoveTo(p) => { start = p; p }
                Command::LineTo(p) => { segment(last, p); p }
                Command::QuadTo(c, p) => { segment(last, c); segment(c, p); p }
                Command::CurveTo(c1, c2, p) => { segment(last, c1); segment(c2, p); p }
                Command::Close => { segment(last, start); start }
            };
        }
        horizontal.fit(0.0, self.bounds.size.width * scale, em, &[]);
        vertical.fit(y(self.bounds.origin.y), y(self.bounds.max().y), em, zones);
        GridFit { outline: self, em, horizontal, vertical }
    }
}

impl GridFit<'_> {
    pub(crate) fn rasterize(&self, phase: usize, bottom: f32, output: &mut SubimageMut<R>) {
        let scale = self.em / self.outline.units_per_em;
        let dx = phase as f32 / COVERAGE_PHASES as f32;
        let size = output.size();
        self.outline.rasterize_with(output, |p| {
            let x = (p.x - self.outline.bounds.origin.x) * scale;
            let y = p.y * scale;
            // Leave a little of the original horizontal spacing in the fit.
            Point::new(
                (x + dx + self.horizontal.shift(x, phase) * 0.85).clamp(0.0, size.width as f32),
                (y + self.vertical.shift(y, 0) - bottom).clamp(0.0, size.height as f32),
            )
        });
    }
}
