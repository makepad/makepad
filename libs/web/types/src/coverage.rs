use crate::{Point, Rect, Size};

/// Four-by-four subsample counts, rasterised once when the shape clip opens.
pub struct CoverageMask {
    pub bounds: [i32; 4],
    pub samples: Vec<u8>,
}

impl CoverageMask {
    pub fn coverage(&self, x: f32, y: f32) -> f32 {
        let [l, t, r, b] = self.bounds;
        let (x, y) = (f64::from(x), f64::from(y));
        if !((f64::from(l)..f64::from(r)).contains(&x) && (f64::from(t)..f64::from(b)).contains(&y)) {
            return 0.;
        }
        let row = u64::from((y.floor() as i32).abs_diff(t));
        let index = row * u64::from(r.abs_diff(l)) + u64::from((x.floor() as i32).abs_diff(l));
        usize::try_from(index).ok().and_then(|i| self.samples.get(i)).copied().unwrap_or(0) as f32 / 16.
    }

    fn new(bounds: [i32; 4]) -> Self {
        let [l, t, r, b] = bounds;
        Self { bounds, samples: vec![0; (r - l) as usize * (b - t) as usize] }
    }

    /// One horizontal span on one of the four subscanlines. Count the four
    /// x samples algebraically so interior pixels need only one addition.
    fn span(&mut self, y: i32, left: f32, right: f32) {
        let [l, t, r, _] = self.bounds;
        let width = (r - l) as usize;
        let sub = |x: f32| (((x - l as f32) * 4. - 0.5).ceil() as usize).min(width * 4);
        let (lo, hi) = (sub(left), sub(right));
        let row = (y - t) as usize * width;
        for i in lo / 4..hi.div_ceil(4) {
            self.samples[row + i] += (hi.min(i * 4 + 4) - lo.max(i * 4)) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_checks_each_edge_and_missing_samples() {
        let mask = CoverageMask { bounds: [-1, -2, 1, 0], samples: vec![8, 16, 4] };
        assert_eq!(mask.coverage(-0.5, -1.5), 0.5, "negative device coordinates select the first sample");
        for (x, y) in [(-1.5, -1.), (1., -2.), (0., -2.5), (-1., 0.), (0., -1.)] {
            assert_eq!(mask.coverage(x, y), 0., "absent coverage at ({x}, {y})");
        }
    }

    #[test]
    fn coverage_masks_keep_winding_and_ellipse_area() {
        // Two overlapping rectangles traced in the same direction.
        let path = [(0., 0.), (4., 0.), (4., 4.), (0., 4.), (0., 0.),
                    (2., 0.), (6., 0.), (6., 4.), (2., 4.), (2., 0.)]
            .map(|(x, y)| Point::new(x, y));
        let view = [1, 1, 5, 3];
        for (even_odd, double_coverage) in [(false, 1.), (true, 0.)] {
            let mask = polygon_mask(view, &path, even_odd);
            assert_eq!(mask.bounds, view, "the polygon extends beyond all four view edges");
            assert_eq!(mask.coverage(0.5, 1.5), 0., "the filled shape is cut to its view");
            assert_eq!(mask.coverage(1.5, 1.5), 1., "both rules fill the singly wound region");
            assert_eq!(mask.coverage(2.5, 1.5), double_coverage, "doubly wound region, even_odd={even_odd}");
        }

        let radii = Size::new(10., 6.);
        let mask = ellipse_mask([-12, -8, 12, 8], [1., 0., 0., 1., 0., 0.], Point::ZERO, radii);
        let area: f32 = mask.samples.iter().map(|&s| f32::from(s) / 16.).sum();
        let expected = std::f32::consts::PI * radii.width * radii.height;
        assert!((area - expected).abs() <= expected * 0.01, "ellipse coverage {area}, analytic area {expected}");
    }
}

pub fn polygon_mask(view: [i32; 4], device_points: &[Point], even_odd: bool) -> CoverageMask {
    let Some(&last) = device_points.last() else { return CoverageMask::new([0; 4]) };
    let (mut lo, mut hi) = (last, last);
    for p in device_points {
        lo = Point::new(lo.x.min(p.x), lo.y.min(p.y));
        hi = Point::new(hi.x.max(p.x), hi.y.max(p.y));
    }
    let bounds = intersect(view, pixel_bounds(Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y), 0.));
    let mut mask = CoverageMask::new(bounds);
    let mut crossings = Vec::new();
    for y in bounds[1]..bounds[3] {
        for sy in 0..4 {
            let scan = y as f32 + (sy as f32 + 0.5) * 0.25;
            crossings.clear();
            let mut a = last;
            for &b in device_points {
                crossings.extend(crossing(a, b, scan));
                a = b;
            }
            crossings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            let (mut winding, mut left) = (0, 0.);
            for &(x, step) in &crossings {
                let inside = if even_odd { winding % 2 != 0 } else { winding != 0 };
                if inside {
                    mask.span(y, left, x);
                }
                winding += step;
                left = x;
            }
        }
    }
    mask
}

pub fn ellipse_mask(view: [i32; 4], m: [f32; 6], center: Point, radii: Size) -> CoverageMask {
    if radii.width <= 0. || radii.height <= 0. {
        return CoverageMask::new([0; 4]);
    }
    // The transformed unit circle is c + (u*cos(t) + v*sin(t)).
    let c = map_point(m, center);
    let (ux, uy) = (m[0] * radii.width, m[1] * radii.width);
    let (vx, vy) = (m[2] * radii.height, m[3] * radii.height);
    let (w, h) = (ux.hypot(vx), uy.hypot(vy));
    let bounds = intersect(view, pixel_bounds(Rect::new(c.x - w, c.y - h, 2. * w, 2. * h), 0.));
    let mut mask = CoverageMask::new(bounds);
    let shift = ux * (uy / h) + vx * (vy / h);
    let radius = (ux * (vy / h) - vx * (uy / h)).abs();
    for y in bounds[1]..bounds[3] {
        for sy in 0..4 {
            let dy = (y as f32 + (sy as f32 + 0.5) * 0.25 - c.y) / h;
            if dy.abs() >= 1. {
                continue;
            }
            let x = c.x + shift * dy;
            let half = radius * (1. - dy * dy).sqrt();
            mask.span(y, x - half, x + half);
        }
    }
    mask
}

fn pixel_bounds(d: Rect, pad: f32) -> [i32; 4] {
    let f = |v: f32| if v.is_finite() { v.clamp(-1e6, 1e6) } else { 0.0 };
    [
        f(d.x - pad).floor() as i32, f(d.y - pad).floor() as i32,
        f(d.right() + pad).ceil() as i32, f(d.bottom() + pad).ceil() as i32,
    ]
}

fn intersect(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    let (x, y) = (a[0].max(b[0]), a[1].max(b[1]));
    [x, y, a[2].min(b[2]).max(x), a[3].min(b[3]).max(y)]
}

fn map_point([a, b, c, d, tx, ty]: [f32; 6], p: Point) -> Point {
    Point::new(a * p.x + c * p.y + tx, b * p.x + d * p.y + ty)
}

/// Crossing of a half-open edge by a horizontal scanline. Horizontal edges
/// never cross, and a shared vertex is counted by exactly one incident edge.
fn crossing(a: Point, b: Point, y: f32) -> Option<(f32, i32)> {
    if (a.y > y) == (b.y > y) {
        return None;
    }
    let t = (y - a.y) / (b.y - a.y);
    Some((a.x + t * (b.x - a.x), if b.y > a.y { 1 } else { -1 }))
}
