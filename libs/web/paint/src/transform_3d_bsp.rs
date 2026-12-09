#![forbid(unsafe_code)]
//! Polygon geometry for 3D planes: BSP back-to-front ordering of a context's quads, the
//! near-plane clip in homogeneous space, the visible part of a projected rectangle and the
//! bilinear layer sampler.

use super::{project, Layer, Mat4, Px, MAX_RASTER_PIXELS, NEAR_W};
use makepad_web_types::Rect;

pub(super) struct Poly {
    pub(super) id: usize,
    pub(super) pts: Vec<[f64; 3]>,
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// The polygon's unit normal (Newell) and offset, or `None` when it has no area.
fn plane_of(pts: &[[f64; 3]]) -> Option<([f64; 3], f64)> {
    let (mut n, mut c) = ([0.0; 3], [0.0; 3]);
    for (i, a) in pts.iter().enumerate() {
        let b = pts[(i + 1) % pts.len()];
        n[0] += (a[1] - b[1]) * (a[2] + b[2]);
        n[1] += (a[2] - b[2]) * (a[0] + b[0]);
        n[2] += (a[0] - b[0]) * (a[1] + b[1]);
        (0..3).for_each(|k| c[k] += a[k]);
    }
    let len = dot(n, n).sqrt();
    if !(len > 1e-9) {
        return None;
    }
    let n = n.map(|v| v / len);
    Some((n, -dot(n, c.map(|v| v / pts.len() as f64))))
}

/// Splits a polygon spanning a plane at signed distances `dist` into its front and back parts.
pub(super) fn split(p: &Poly, dist: &[f64]) -> (Poly, Poly) {
    let (mut front, mut back) = (Vec::new(), Vec::new());
    for i in 0..p.pts.len() {
        let j = (i + 1) % p.pts.len();
        let (a, da, b, db) = (p.pts[i], dist[i], p.pts[j], dist[j]);
        if da >= 0.0 {
            front.push(a);
        }
        if da <= 0.0 {
            back.push(a);
        }
        if (da > 0.0 && db < 0.0) || (da < 0.0 && db > 0.0) {
            let t = da / (da - db);
            let x = std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t);
            front.push(x);
            back.push(x);
        }
    }
    (Poly { id: p.id, pts: front }, Poly { id: p.id, pts: back })
}

/// Appends `polys` to `out` back to front for a viewer at +z, splitting the ones that
/// intersect. Coplanar polygons keep their paint order.
pub(super) fn bsp(polys: Vec<Poly>, out: &mut Vec<Poly>) {
    let mut rest = polys.into_iter();
    let Some(first) = rest.next() else { return };
    let Some((n, d)) = plane_of(&first.pts) else { return bsp(rest.collect(), out) };
    let (mut front, mut back, mut on) = (Vec::new(), Vec::new(), vec![first]);
    for p in rest {
        let dist: Vec<f64> = p.pts.iter().map(|&v| {
            let distance = dot(n, v) + d;
            // The display list stores the composed matrices as f32. Cancel their rounding noise for coplanar vertices, while preserving small,
            // representable z translations (also when the scene is far from the origin).
            let error = 4.0 * f64::from(f32::EPSILON) * (dot(n.map(f64::abs), v.map(f64::abs)) + d.abs()).max(1.0);
            if distance.abs() <= error { 0.0 } else { distance }
        }).collect();
        match (dist.iter().any(|&s| s > 0.0), dist.iter().any(|&s| s < 0.0)) {
            (false, false) => on.push(p),
            (true, false) => front.push(p),
            (false, true) => back.push(p),
            (true, true) => {
                let (f, b) = split(&p, &dist);
                front.push(f);
                back.push(b);
            }
        }
    }
    let (far, near) = if n[2] >= 0.0 { (back, front) } else { (front, back) };
    bsp(far, out);
    out.extend(on);
    bsp(near, out);
}

/// Sutherland–Hodgman clip of a homogeneous polygon to `w > eps`, before the perspective
/// division, so a polygon straddling the viewer's plane never inverts or yields `NaN`/`∞`.
pub(super) fn clip_polygon_w_positive(poly: &[[f64; 4]], eps: f64) -> Vec<[f64; 4]> {
    let mut out = Vec::with_capacity(poly.len() + 2);
    for (i, &a) in poly.iter().enumerate() {
        let b = poly[(i + 1) % poly.len()];
        let (ia, ib) = (a[3] > eps, b[3] > eps);
        if ia {
            out.push(a);
        }
        if ia != ib {
            let t = (eps - a[3]) / (b[3] - a[3]);
            out.push(std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t));
        }
    }
    out
}

pub(super) fn corners(r: Rect) -> [(f64, f64); 4] {
    let (x0, y0, x1, y1) = (f64::from(r.x), f64::from(r.y), f64::from(r.right()), f64::from(r.bottom()));
    [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
}

/// Layer pixels per local unit: the largest magnification of the plane's edges, as a whole
/// number up to 4, lowered when the layer would outgrow the raster limit; and whether it was.
pub(super) fn plane_scale(m: &Mat4, r: Rect) -> (f64, bool) {
    let c = corners(r);
    let mut k = 1.0f64;
    for i in 0..4 {
        let (a, b) = (c[i], c[(i + 1) % 4]);
        let (pa, pb) = (project(m, a.0, a.1), project(m, b.0, b.1));
        let local = (a.0 - b.0).hypot(a.1 - b.1);
        if pa[3] > NEAR_W && pb[3] > NEAR_W && local > 0.0 {
            let device = (pa[0] / pa[3] - pb[0] / pb[3]).hypot(pa[1] / pa[3] - pb[1] / pb[3]);
            k = k.max(device / local);
        }
    }
    let k = (k - 1e-6).ceil().clamp(1.0, 4.0);
    let area = (f64::from(r.width) + 1.0) * (f64::from(r.height) + 1.0);
    if area * k * k <= MAX_RASTER_PIXELS as f64 {
        return (k, false);
    }
    // Capped: a whole number of layer pixels per local pixel keeps local edges on the grid.
    let fit = (MAX_RASTER_PIXELS as f64 / area).sqrt();
    (if fit >= 1.0 { fit.floor() } else { fit }, true)
}

/// The part of local rectangle `r` that `m` maps in front of the viewer and inside the device
/// rectangle `clip`, as a convex polygon. Each condition is a half-plane in local space
/// (`w > NEAR_W`, `x0·w <= X <= x1·w`, `y0·w <= Y <= y1·w`), so the part is `r` cut by five
/// lines, even when the plane's horizon crosses the clip. Empty when nothing is left.
pub(super) fn visible_polygon(m: &Mat4, r: Rect, clip: [f64; 4]) -> Vec<(f64, f64)> {
    let [x0, y0, x1, y1] = clip;
    // `a·u + b·v + c >= 0`, from rows X (0), Y (1) and W (3) of `m`.
    let row = |i: usize, k: f64, j: usize| [m[i] - k * m[j], m[4 + i] - k * m[4 + j], m[12 + i] - k * m[12 + j]];
    let neg = |p: [f64; 3]| p.map(|v| -v);
    let lines = [[m[3], m[7], m[15] - NEAR_W], row(0, x0, 3), neg(row(0, x1, 3)), row(1, y0, 3), neg(row(1, y1, 3))];
    let mut poly: Vec<(f64, f64)> = corners(r).to_vec();
    for [a, b, c] in lines {
        let side = |p: (f64, f64)| a * p.0 + b * p.1 + c;
        let mut out = Vec::with_capacity(poly.len() + 1);
        for (i, &p) in poly.iter().enumerate() {
            let q = poly[(i + 1) % poly.len()];
            let (sp, sq) = (side(p), side(q));
            if sp >= 0.0 {
                out.push(p);
            }
            if (sp >= 0.0) != (sq >= 0.0) {
                let t = sp / (sp - sq);
                out.push((p.0 + t * (q.0 - p.0), p.1 + t * (q.1 - p.1)));
            }
        }
        poly = out;
        if poly.is_empty() {
            break;
        }
    }
    poly
}

pub(super) fn bounding_box(points: impl Iterator<Item = (f64, f64)>) -> Option<Rect> {
    let (lo, hi) = points.fold(((f64::MAX, f64::MAX), (f64::MIN, f64::MIN)), |(lo, hi), p| {
        ((lo.0.min(p.0), lo.1.min(p.1)), (hi.0.max(p.0), hi.1.max(p.1)))
    });
    (lo.0 <= hi.0 && lo.1 <= hi.1).then(|| Rect::new(lo.0 as f32, lo.1 as f32, (hi.0 - lo.0) as f32, (hi.1 - lo.1) as f32))
}

pub(super) fn bilinear(layer: &Layer, x: f64, y: f64) -> Px {
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = ((x - x0) as f32, (y - y0) as f32);
    let (ix, iy) = (x0 as i32, y0 as i32);
    let mix = |a: Px, b: Px, t: f32| -> Px { std::array::from_fn(|c| a[c] + (b[c] - a[c]) * t) };
    let row = |dy: i32| mix(layer.pixel(ix, iy + dy), layer.pixel(ix + 1, iy + dy), fx);
    mix(row(0), row(1), fy)
}
