#![forbid(unsafe_code)]
//! The software rasterizer's coordinate space, clips and group layers.

use super::{fit_radii, has_radii, rounded_rect_sdf, Px};
use makepad_web_css::{invert_affine, map_point};
use makepad_web_types::{BorderRadii, Point, Rect};

/// Maps local points to device space and measures coverage of local shapes.
#[derive(Clone, Copy)]
pub(super) struct Space {
    pub(super) m: [f32; 6],
    pub(super) inv: [f32; 6],
    /// Device pixels per local unit.
    pub(super) scale: f32,
    /// The most device pixels any local unit length stretches to, in any direction: the
    /// linear part's largest singular value. A local error `e` lands within `e * max_scale`.
    pub(super) max_scale: f32,
    /// Rectangles stay rectangles: a scale, a flip or a quarter turn, and no skew.
    pub(super) axis: bool,
}

/// The bounding rectangle of `r` under `m`.
pub(super) fn map_rect(m: [f32; 6], r: Rect) -> Rect {
    let pts = [(r.x, r.y), (r.right(), r.y), (r.x, r.bottom()), (r.right(), r.bottom())]
        .map(|(x, y)| map_point(m, Point::new(x, y)));
    let (x0, x1) = pts.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.x), b.max(p.x)));
    let (y0, y1) = pts.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.y), b.max(p.y)));
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

impl Space {
    pub(super) fn new(mut m: [f32; 6]) -> Option<Self> {
        let max_lin = m[..4].iter().fold(0.0f32, |n, v| n.max(v.abs()));
        // A turn of 90, 180, 270 or 360 degrees leaves a sine/cosine residue of ~1e-7 behind,
        // which also leaks ~1e-5 into the origin translation and can flip half-pixel rounding.
        let zero_pair = |a: f32, b: f32| a.abs().max(b.abs()) <= 1e-6 * max_lin;
        let (axis, trig_noise) = if zero_pair(m[1], m[2]) {
            let noise = m[1].abs().max(m[2].abs());
            if noise > 0.0 {
                m[1] = 0.0;
                m[2] = 0.0;
            }
            (true, noise)
        } else if zero_pair(m[0], m[3]) {
            let noise = m[0].abs().max(m[3].abs());
            if noise > 0.0 {
                m[0] = 0.0;
                m[3] = 0.0;
            }
            (true, noise)
        } else {
            (false, 0.0)
        };
        if trig_noise > 0.0 {
            let tol = (trig_noise * 1e4).min(1e-3);
            for t in &mut m[4..6] {
                let q = (*t * 64.0).round() / 64.0;
                if (*t - q).abs() <= tol {
                    *t = q;
                }
            }
        }
        let inv = invert_affine(m)?;
        let max_scale = crate::software_glyf::max_stretch(m);
        Some(Self { m, inv, scale: (m[0] * m[3] - m[1] * m[2]).abs().sqrt(), max_scale, axis })
    }

    pub(super) fn local(&self, cx: f32, cy: f32) -> Point {
        map_point(self.inv, Point::new(cx, cy))
    }

    pub(super) fn device_rect(&self, r: Rect) -> Rect {
        map_rect(self.m, r)
    }

    /// The device rectangle of `r` with every edge on the nearest pixel boundary, when
    /// rectangles stay rectangles. Engines draw the edges of boxes there: a box at a
    /// fractional offset has crisp edges, and boxes that share an edge neither blend
    /// over each other nor leave a seam, however many of them make up a shape.
    pub(super) fn snapped(&self, r: Rect) -> Option<Rect> {
        if !self.axis {
            return None;
        }
        let d = self.device_rect(r);
        let (x0, y0) = (d.x.round(), d.y.round());
        Some(Rect::new(x0, y0, d.right().round() - x0, d.bottom().round() - y0))
    }

    /// `r` moved so that its device edges are on pixel boundaries: where its picture is drawn.
    pub(super) fn snapped_local(&self, r: Rect) -> Rect {
        self.snapped(r).map_or(r, |d| map_rect(self.inv, d))
    }

    /// Coverage of the pixel centred on device `(cx, cy)` by a local rounded rectangle.
    /// Its straight edges are snapped; its corners and any rotated or skewed edge are
    /// antialiased.
    pub(super) fn coverage(&self, r: Rect, radii: BorderRadii, cx: f32, cy: f32) -> f32 {
        if r.width <= 0.0 || r.height <= 0.0 {
            return 0.0;
        }
        let Some(d) = self.snapped(r) else {
            return (0.5 - rounded_rect_sdf(self.local(cx, cy), r, fit_radii(r, radii)) * self.scale).clamp(0.0, 1.0);
        };
        let inside = cx > d.x && cx < d.right() && cy > d.y && cy < d.bottom();
        if !inside || !has_radii(radii) {
            return if inside { 1.0 } else { 0.0 };
        }
        let r = map_rect(self.inv, d);
        (0.5 - rounded_rect_sdf(self.local(cx, cy), r, fit_radii(r, radii)) * self.scale).clamp(0.0, 1.0)
    }
}

#[derive(Clone)]
pub(super) struct RoundedClip {
    pub(super) space: Space,
    pub(super) rect: Rect,
    pub(super) radii: BorderRadii,
}

impl RoundedClip {
    pub(super) fn coverage(&self, x: f32, y: f32) -> f32 {
        self.space.coverage(self.rect, self.radii, x, y)
    }
}

/// Device pixel bounds `[x0, y0, x1, y1)` and the shapes that cut inside them.
#[derive(Clone)]
pub(super) struct Clip {
    pub(super) bounds: [i32; 4],
    pub(super) shapes: Vec<RoundedClip>,
}

pub(super) const DEVICE_COORD_LIMIT: f32 = 1e6;

pub(super) fn pixel_bounds(d: Rect, pad: f32) -> [i32; 4] {
    let f = |v: f32| if v.is_finite() { v.clamp(-DEVICE_COORD_LIMIT, DEVICE_COORD_LIMIT) } else { 0.0 };
    [
        f(d.x - pad).floor() as i32, f(d.y - pad).floor() as i32,
        f(d.right() + pad).ceil() as i32, f(d.bottom() + pad).ceil() as i32,
    ]
}

pub(super) fn intersect(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    let (x, y) = (a[0].max(b[0]), a[1].max(b[1]));
    [x, y, a[2].min(b[2]).max(x), a[3].min(b[3]).max(y)]
}

pub(super) struct Layer {
    pub(super) bounds: [i32; 4],
    /// The region the group can sample. Storage grows when an offscreen
    /// item actually contributes to a filter's visible output.
    pub(super) domain: [i32; 4],
    pub(super) px: Vec<Px>,
    pub(super) alpha: f32,
}

impl Layer {
    /// Keep a transparent halo implicit until something draws into it. A large blur on a small box need only
    /// allocate the sampled ink and the visible destination, even when its theoretical bounds are enormous.
    pub(super) fn include(&mut self, area: [i32; 4]) -> [i32; 4] {
        let area = intersect(area, self.domain);
        let [x, y, r, b] = area;
        if x >= r || y >= b { return area; }
        let [l, t, right, bottom] = self.bounds;
        if x >= l && y >= t && r <= right && b <= bottom {
            return area;
        }
        let bounds = if self.px.is_empty() { area } else { [l.min(x), t.min(y), right.max(r), bottom.max(b)] };
        let mut next = Layer::new(bounds, [0.; 4], self.alpha);
        next.domain = self.domain;
        if !self.px.is_empty() {
            let width = (right - l) as usize;
            for row in t..bottom {
                let src = self.index(l, row);
                let dst = next.index(l, row);
                next.px[dst..dst + width].copy_from_slice(&self.px[src..src + width]);
            }
        }
        *self = next;
        area
    }

    pub(super) fn pixel(&self, x: i32, y: i32) -> Px {
        let [l, t, r, b] = self.bounds;
        if (l..r).contains(&x) && (t..b).contains(&y) { self.px[self.index(x, y)] } else { [0.; 4] }
    }

    pub(super) fn map_region(&self, bounds: [i32; 4], sample: impl Fn(i32, i32) -> Px) -> Layer {
        let [l, t, r, b] = bounds;
        let mut px = Vec::with_capacity((r - l) as usize * (b - t) as usize);
        for y in t..b {
            for x in l..r {
                px.push(sample(x, y));
            }
        }
        Layer { bounds, domain: self.domain, alpha: self.alpha, px }
    }

    pub(super) fn index(&self, x: i32, y: i32) -> usize {
        let stride = (self.bounds[2] - self.bounds[0]) as usize;
        (y - self.bounds[1]) as usize * stride + (x - self.bounds[0]) as usize
    }

    pub(super) fn new(bounds: [i32; 4], fill: Px, alpha: f32) -> Self {
        let n = (bounds[2] - bounds[0]).max(0) as usize * (bounds[3] - bounds[1]).max(0) as usize;
        Self { bounds, domain: bounds, px: vec![fill; n], alpha }
    }
}
