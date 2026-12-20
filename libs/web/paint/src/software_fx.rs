#![forbid(unsafe_code)]
//! Gradient and decoration sampling, clip coverage and software filter layers.

use super::{intersect, lerp_stops, pixel_bounds, premul, scale, Clip, Frame, Kind, Layer, Px, Raster, Space, DEVICE_COORD_LIMIT};
use makepad_web_css::map_point;
use makepad_web_types::{
    BorderRadii, ClipShape as BasicShape, Color, CoverageMask, DecorationStyle, FilterOp,
    GradientFill, Point, Rect, Size, MAX_FILTER_REACH_PX,
};

#[path = "software_backdrop.rs"]
mod backdrop;
#[path = "software_filter_fn.rs"]
pub(crate) mod filter_fn;
pub(super) use backdrop::establishes_backdrop_root;

impl Raster<'_> {
    /// UA geometry in units of thickness: double strokes have a one-unit gap, dots alternate 1 on/1 off, dashes 3
    /// on/2 off. The sine wave has amplitude one and wavelength six; all patterns start at run left.
    pub(super) fn decoration(&mut self, rect: Rect, style: DecorationStyle, color: Color, overline: bool) {
        let t = rect.height;
        if matches!(style, DecorationStyle::Solid | DecorationStyle::Double) {
            self.fill(rect, BorderRadii::ZERO, color);
            if style == DecorationStyle::Double {
                let y = rect.y + if overline { -2. * t } else { 2. * t };
                self.fill(Rect { y, ..rect }, BorderRadii::ZERO, color);
            }
            return;
        }
        let Some(sp) = self.space() else { return };
        let area = if style == DecorationStyle::Wavy { Rect { y: rect.y - t, height: 3. * t, ..rect } } else { rect };
        let c = premul(color);
        self.blit(pixel_bounds(sp.device_rect(area), 0.), &|cx, cy| {
            let mut covered = 0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let p = sp.local(cx + (sx as f32 - 1.5) * 0.25, cy + (sy as f32 - 1.5) * 0.25);
                    if p.x < rect.x || p.x >= rect.right() {
                        continue;
                    }
                    let x = (p.x - rect.x) / t;
                    let y = (p.y - rect.y) / t - 0.5;
                    let ink = match style {
                        DecorationStyle::Dotted => (x.rem_euclid(2.) - 0.5).powi(2) + y * y <= 0.25,
                        DecorationStyle::Dashed => x.rem_euclid(5.) < 3. && y.abs() <= 0.5,
                        DecorationStyle::Wavy => (y - (std::f32::consts::TAU * x / 6.).sin()).abs() <= 0.5,
                        _ => unreachable!(),
                    };
                    covered += i32::from(ink);
                }
            }
            scale(c, covered as f32 / 16.)
        });
    }

    pub(super) fn fill_gradient(&mut self, rect: Rect, radii: BorderRadii, tile: Rect, pitch: Size, fill: &GradientFill) {
        if fill.stops.is_empty() { return; }
        let stops: Vec<(f32, Px)> = fill.stops.iter().map(|s| (s.offset, premul(s.color))).collect();
        self.fill_tiled(rect, radii, tile, pitch, |u, size| lerp_stops(&stops, fill.wrap(fill.kind.t(u, size))));
    }

    /// The shader gets a tile-local point and effective tile size. Spacing gaps stay transparent.
    pub(super) fn fill_tiled(&mut self, rect: Rect, radii: BorderRadii, tile: Rect, pitch: Size, shade: impl Fn(Point, Size) -> Px) {
        let Some(sp) = self.space() else { return };
        if tile.width <= 0.0 || tile.height <= 0.0 { return; }
        let single = pitch.width <= 0.0 && pitch.height <= 0.0;
        // Only the tile itself shows on an axis that does not repeat.
        let mut area = rect;
        if pitch.width <= 0.0 {
            let (x0, x1) = (area.x.max(tile.x), area.right().min(tile.right()));
            (area.x, area.width) = (x0, (x1 - x0).max(0.0));
        }
        if pitch.height <= 0.0 {
            let (y0, y1) = (area.y.max(tile.y), area.bottom().min(tile.bottom()));
            (area.y, area.height) = (y0, (y1 - y0).max(0.0));
        }
        // The first tile starts on a pixel boundary, as the box it fills does.
        let origin = sp.snapped_local(tile);
        let sample_size = Size::new(
            if pitch.width <= 0.0 && origin.width > 0.0 { origin.width } else { tile.width },
            if pitch.height <= 0.0 && origin.height > 0.0 { origin.height } else { tile.height },
        );
        self.blit(pixel_bounds(sp.device_rect(area), 1.0), &|x, y| {
            let mut cov = sp.coverage(rect, radii, x, y);
            if single {
                // A lone tile keeps antialiased edges.
                cov *= sp.coverage(tile, BorderRadii::ZERO, x, y);
            }
            if cov <= 0.0 {
                return [0.0; 4];
            }
            let p = sp.local(x, y);
            let wrap = |v: f32, pitch: f32| if pitch > 0.0 { v.rem_euclid(pitch) } else { v };
            let u = Point::new(wrap(p.x - origin.x, pitch.width), wrap(p.y - origin.y, pitch.height));
            if !single && (u.x < 0.0 || u.y < 0.0 || u.x >= sample_size.width || u.y >= sample_size.height) {
                return [0.0; 4];
            }
            scale(shade(u, sample_size), cov)
        });
    }
}

/// The coverage of a clip shape over device pixels: a 4×4-sampled mask, or exact coverage
/// per pixel as SVG paths are rasterized.
pub(super) enum ShapeMask {
    Sub4x4(CoverageMask),
    Exact { bounds: [i32; 4], cov: Vec<f32> },
}

impl ShapeMask {
    pub(super) fn bounds(&self) -> [i32; 4] {
        match self {
            ShapeMask::Sub4x4(m) => m.bounds,
            ShapeMask::Exact { bounds, .. } => *bounds,
        }
    }

    /// Coverage at device point `(x, y)`, 0 outside the bounds.
    pub(super) fn coverage(&self, x: f32, y: f32) -> f32 {
        match self {
            ShapeMask::Sub4x4(m) => m.coverage(x, y),
            ShapeMask::Exact { bounds: [l, t, r, b], cov } => {
                let (px, py) = (x.floor() as i32, y.floor() as i32);
                if px < *l || px >= *r || py < *t || py >= *b {
                    return 0.0;
                }
                cov.get((py - t) as usize * (r - l) as usize + (px - l) as usize).copied().unwrap_or(0.0)
            }
        }
    }
}

impl Raster<'_> {
    pub(super) fn open_layer(&mut self, domain: [i32; 4]) -> Clip {
        let mut layer = Layer::new([0; 4], [0.; 4], 1.);
        layer.domain = domain;
        self.layers.push(layer);
        std::mem::replace(&mut self.clip, Clip { bounds: domain, shapes: Vec::new() })
    }

    pub(super) fn push_shape(&mut self, shape: &BasicShape) {
        if self.saturated(Kind::Clip) { return; }
        let bounds = intersect(self.clip.bounds, self.layers.last().unwrap().domain);
        let mask = match (self.space(), shape) {
            (Some(sp), BasicShape::Ellipse { center, radii }) => ShapeMask::Sub4x4(super::software_ellipse::coverage_mask(bounds, sp, *center, *radii)),
            (Some(sp), BasicShape::Polygon { points, even_odd }) => {
                let mut vertices: Vec<_> = points.iter().map(|&p| map_point(sp.m, p)).collect();
                // Axis-aligned (rectilinear) polygons under an axis-aligned transform snap
                // their edges to pixel boundaries, matching how box fills and `inset()` clips snap.
                // An edge whose reverse is also in the polygon (the bridges joining subpaths) adds
                // no winding, so it does not count against that.
                if sp.axis && vertices.len() >= 3 {
                    let key = |a: Point, b: Point| [a.x.to_bits(), a.y.to_bits(), b.x.to_bits(), b.y.to_bits()];
                    let edges: std::collections::HashSet<_> =
                        (0..vertices.len()).map(|i| key(vertices[i], vertices[(i + 1) % vertices.len()])).collect();
                    let rectilinear = vertices.iter().enumerate().all(|(i, &a)| {
                        let b = vertices[(i + 1) % vertices.len()];
                        (a.x - b.x).abs() <= 1e-3 || (a.y - b.y).abs() <= 1e-3 || edges.contains(&key(b, a))
                    });
                    if rectilinear {
                        for v in &mut vertices {
                            *v = Point::new(v.x.round(), v.y.round());
                        }
                    }
                }
                // Rasterized as SVG `<clipPath>` paths are: exact horizontal coverage over
                // vertical subsamples, so a CSS shape and its SVG twin match pixel for pixel.
                let poly = makepad_svg::geometry::Polyline { pts: vertices.iter().map(|v| [v.x, v.y]).collect(), closed: true };
                let identity = Space::new([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]).expect("the identity is invertible");
                let (bounds, cov) = super::software_svg_geom::raster_subpaths_mask(&[poly], *even_odd, identity, bounds);
                ShapeMask::Exact { bounds, cov }
            }
            _ => ShapeMask::Sub4x4(CoverageMask { bounds: [0; 4], samples: Vec::new() }),
        };
        let outer_clip = self.open_layer(mask.bounds());
        self.push(Frame::Shape { outer_clip, mask });
    }
}

/// Filter Effects 1 Gaussian approximation. For even d, offset the first two windows by opposite half pixels and
/// centre the third (width d+1). Transparent samples outside a line still count in the divisor.
pub(super) fn blur<const N: usize>(px: &mut [[f32; N]], w: usize, h: usize, sigma: Size) {
    if px.is_empty() {
        return;
    }
    let factor = 3. * (2. * std::f64::consts::PI).sqrt() / 4.;
    let mut line = Vec::new();
    for (len, count, step, stride, sigma) in [(w, h, 1, w, sigma.width), (h, w, w, 1, sigma.height)] {
        let d = (f64::from(sigma) * factor + 0.5).floor();
        if d <= 1. {
            continue;
        }
        // Beyond the line all samples are zero. Bounding the indices to the
        // line length keeps the running sum independent of the kernel size.
        let half = ((d * 0.5) as usize).min(len);
        let even = d % 2. == 0.;
        for pass in 0..3 {
            let shorter = (((d * 0.5) - 1.) as usize).min(len);
            let left = if even && pass == 1 { shorter } else { half };
            let right = if even && pass == 0 { shorter } else { half };
            let div = if even && pass == 2 { d + 1. } else { d };
            for j in 0..count {
                let base = j * stride;
                line.clear();
                line.extend((0..len).map(|k| px[base + k * step]));
                let mut sum = [0f64; N];
                for p in line.iter().take(right + 1) {
                    for k in 0..N {
                        sum[k] += f64::from(p[k]);
                    }
                }
                for i in 0..len {
                    px[base + i * step] = sum.map(|v| (v / div) as f32);
                    for k in 0..N {
                        if i >= left {
                            sum[k] -= f64::from(line[i - left][k]);
                        }
                        if i + right + 1 < len {
                            sum[k] += f64::from(line[i + right + 1][k]);
                        }
                    }
                }
            }
        }
    }
}

/// The full-resolution Filter Effects triple box for a row-major alpha plane.
pub fn triple_box_blur(px: &mut [[f32; 1]], w: usize, h: usize, sigma: Size) {
    blur(px, w, h, sigma)
}

fn blur_axis(sigma: f32) -> (f64, f32) {
    let sigma = f64::from(sigma.max(0.).min(f32::MAX));
    let factor = 3. * (2. * std::f64::consts::PI).sqrt() / 4.;
    let (mut cell, mut coarse) = (1., sigma);
    while (coarse * factor + 0.5).floor() > 32. {
        cell *= 2.;
        let variance = sigma * sigma - (cell * cell - 1.) / 12. - cell * cell / 6.;
        coarse = variance.max(0.).sqrt() / cell;
    }
    (cell, coarse as f32)
}

fn bilinear<const N: usize>(px: &[[f32; N]], w: usize, h: usize, x: f32, y: f32) -> [f32; N] {
    let mut sample = [0.; N];
    if x > -1. && y > -1. && x < w as f32 && y < h as f32 {
        let (ix, iy) = (x.floor() as i32, y.floor() as i32);
        let (fx, fy) = (x - ix as f32, y - iy as f32);
        for (v, wy) in [(iy, 1. - fy), (iy + 1, fy)] {
            for (u, wx) in [(ix, 1. - fx), (ix + 1, fx)] {
                if (0..w as i32).contains(&u) && (0..h as i32).contains(&v) {
                    let p = px[v as usize * w + u as usize];
                    for k in 0..N { sample[k] += wy * wx * p[k]; }
                }
            }
        }
    }
    sample
}

struct BlurGrid<const N: usize> {
    bounds: [i32; 4],
    cell: [f64; 2],
    px: Vec<[f32; N]>,
}

impl<const N: usize> BlurGrid<N> {
    fn new(source: &Layer, work: [i32; 4], cell: [f64; 2], sigma: Size, channels: fn(Px) -> [f32; N]) -> Self {
        let [sx, sy] = cell;
        let [l, t, r, b] = work;
        let bounds = [(f64::from(l) / sx).floor() as i32, (f64::from(t) / sy).floor() as i32,
            (f64::from(r) / sx).ceil() as i32, (f64::from(b) / sy).ceil() as i32];
        let [left, top, right, bottom] = bounds;
        let (w, h) = ((right - left) as usize, (bottom - top) as usize);
        let mut px = Vec::with_capacity(w * h);
        for j in top..bottom {
            for i in left..right {
                let area = [(f64::from(i) * sx) as i32, (f64::from(j) * sy) as i32,
                    (f64::from(i + 1) * sx) as i32, (f64::from(j + 1) * sy) as i32];
                let [x0, y0, x1, y1] = intersect(area, source.bounds);
                let mut sum = [0.; N];
                for y in y0..y1 {
                    for x in x0..x1 {
                        let p = channels(source.px[source.index(x, y)]);
                        for k in 0..N { sum[k] += f64::from(p[k]); }
                    }
                }
                px.push(sum.map(|v| (v / (sx * sy)) as f32));
            }
        }
        blur(&mut px, w, h, sigma);
        Self { bounds, cell, px }
    }

    fn sample(&self, cx: f64, cy: f64) -> [f32; N] {
        let [l, t, r, b] = self.bounds;
        let x = cx / self.cell[0] - 0.5 - f64::from(l);
        let y = cy / self.cell[1] - 0.5 - f64::from(t);
        bilinear(&self.px, (r - l) as usize, (b - t) as usize, x as f32, y as f32)
    }
}

fn shadow_behind(p: Px, color: Px, alpha: f32) -> Px {
    let behind = alpha * (1. - p[3]);
    std::array::from_fn(|k| p[k] + color[k] * behind)
}

pub(super) fn apply_ops(layer: &mut Layer, ops: &[FilterOp], sp: Space, target: [i32; 4]) {
    let (mut need, limit) = (target, reach_limit(target));
    let outputs: Vec<_> = ops.iter().rev().map(|op| {
        let output = need;
        need = required_input(output, std::slice::from_ref(op), sp, limit);
        (need, output)
    }).collect();
    for (op, (input, output)) in ops.iter().zip(outputs.into_iter().rev()) {
        if layer.px.is_empty() { break; }
        let (sigma, offset) = spatial(op, sp);
        if !matches!(op, FilterOp::ColorMatrix(_)) {
            let reach = Size::new(3. * sigma.width + offset.x.abs() + 1., 3. * sigma.height + offset.y.abs() + 1.);
            let support = expanded(layer.bounds, reach, reach);
            let work = intersect(input, support);
            let ((sx, bx), (sy, by)) = (blur_axis(sigma.width), blur_axis(sigma.height));
            if sx > 1. || sy > 1. {
                let bounds = intersect(output, support);
                let coarse = Size::new(bx, by);
                *layer = if let FilterOp::DropShadow { color, .. } = op {
                    let grid = BlurGrid::new(layer, work, [sx, sy], coarse, |p| [p[3]]);
                    let c = premul(*color);
                    layer.map_region(bounds, |x, y| {
                        let alpha = grid.sample(f64::from(x) + 0.5 - f64::from(offset.x), f64::from(y) + 0.5 - f64::from(offset.y));
                        shadow_behind(layer.pixel(x, y), c, alpha[0])
                    })
                } else {
                    let grid = BlurGrid::new(layer, work, [sx, sy], coarse, |p| p);
                    layer.map_region(bounds, |x, y| grid.sample(f64::from(x) + 0.5, f64::from(y) + 0.5))
                };
                continue;
            }
            // Intermediate box passes can spread outside the output and return on a later pass.
            layer.include(work);
        }
        let [l, t, r, b] = layer.bounds;
        let (w, h) = ((r - l) as usize, (b - t) as usize);
        match op {
            FilterOp::Blur(_) => blur(&mut layer.px, w, h, sigma),
            FilterOp::ColorMatrix(m) => {
                for p in &mut layer.px {
                    let a = p[3];
                    let rgb = |v| if a > 0. { v / a } else { 0. };
                    let straight = [rgb(p[0]), rgb(p[1]), rgb(p[2]), a];
                    let q: Px = std::array::from_fn(|i| {
                        let row = &m[i * 5..i * 5 + 5];
                        (row[0] * straight[0] + row[1] * straight[1] + row[2] * straight[2] + row[3] * a + row[4])
                            .clamp(0., 1.)
                    });
                    *p = [q[0] * q[3], q[1] * q[3], q[2] * q[3], q[3]];
                }
            }
            FilterOp::DropShadow { color, .. } => {
                let mut mask: Vec<_> = layer.px.iter().map(|p| [p[3]]).collect();
                blur(&mut mask, w, h, sigma);
                let c = premul(*color);
                for (i, p) in layer.px.iter_mut().enumerate() {
                    let x = (i % w) as f32 - offset.x;
                    let y = (i / w) as f32 - offset.y;
                    *p = shadow_behind(*p, c, bilinear(&mask, w, h, x, y)[0]);
                }
            }
        }
    }
}

/// The farthest a chain may read around `target`: `MAX_FILTER_REACH_PX` on every side.
fn reach_limit([l, t, r, b]: [i32; 4]) -> [i32; 4] {
    let reach = MAX_FILTER_REACH_PX as i32;
    [l.saturating_sub(reach), t.saturating_sub(reach), r.saturating_add(reach), b.saturating_add(reach)]
}

/// Device-space support needed by a filter chain, kept inside `limit` so that the chain's cumulative growth
/// stays bounded by its target. Traverse in reverse because each shadow reads the preceding result at the
/// opposite offset.
fn required_input(mut input: [i32; 4], ops: &[FilterOp], sp: Space, limit: [i32; 4]) -> [i32; 4] {
    for op in ops.iter().rev() {
        if matches!(op, FilterOp::ColorMatrix(_)) { continue; }
        let (sigma, offset) = spatial(op, sp);
        let (sx, sy) = (3. * sigma.width + 1., 3. * sigma.height + 1.);
        let [l, t, r, b] = expanded(input, Size::new((sx + offset.x).max(0.), (sy + offset.y).max(0.)),
            Size::new((sx - offset.x).max(0.), (sy - offset.y).max(0.)));
        input = [l.max(limit[0]), t.max(limit[1]), r.min(limit[2]), b.min(limit[3])];
    }
    input
}

fn spatial(op: &FilterOp, sp: Space) -> (Size, Point) {
    let (sigma, offset) = match op {
        FilterOp::Blur(s) => (*s, Point::ZERO),
        FilterOp::DropShadow { offset, blur, .. } => (*blur, *offset),
        FilterOp::ColorMatrix(_) => return (Size::ZERO, Point::ZERO),
    };
    (Size::new(sigma * sp.m[0].hypot(sp.m[2]), sigma * sp.m[1].hypot(sp.m[3])),
        Point::new(sp.m[0] * offset.x + sp.m[2] * offset.y, sp.m[1] * offset.x + sp.m[3] * offset.y))
}

fn expanded([l, t, r, b]: [i32; 4], before: Size, after: Size) -> [i32; 4] {
    [(l as f32 - before.width).max(-DEVICE_COORD_LIMIT).floor() as i32,
        (t as f32 - before.height).max(-DEVICE_COORD_LIMIT).floor() as i32,
        (r as f32 + after.width).min(DEVICE_COORD_LIMIT).ceil() as i32,
        (b as f32 + after.height).min(DEVICE_COORD_LIMIT).ceil() as i32]
}

impl Raster<'_> {
    pub(super) fn push_filter(&mut self, ops: &[FilterOp]) {
        if self.saturated(Kind::Filter) {
            return;
        }
        let target = intersect(self.clip.bounds, self.layers.last().unwrap().domain);
        let domain = self.space().filter(|_| self.hidden == 0 && target[0] < target[2] && target[1] < target[3])
            .map_or([0; 4], |sp| required_input(target, ops, sp, reach_limit(target)));
        let outer_clip = self.open_layer(domain);
        self.push(Frame::Filter { outer_clip, ops: ops.to_vec() });
    }

    pub(super) fn finish_filter(&mut self, outer_clip: Clip, ops: &[FilterOp]) {
        let mut layer = self.layers.pop().expect("filter layer");
        self.clip = outer_clip;
        let Some(sp) = self.space() else { return };
        let target = intersect(self.clip.bounds, self.layers.last().unwrap().domain);
        apply_ops(&mut layer, ops, sp, target);
        self.blit(layer.bounds, &|x, y| layer.px[layer.index(x.floor() as i32, y.floor() as i32)]);
    }


}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rasterize_display_list, RgbaFramebuffer};
    use makepad_web_css::Filter;
    use makepad_web_types::{BackdropFilterData, BoxShadowData, Color, DisplayItem, DisplayList, PushFilterData};

    const VIEW: Rect = Rect::new(0., 0., 32., 32.);

    fn render(items: Vec<DisplayItem>) -> RgbaFramebuffer {
        rasterize_display_list(&DisplayList { viewport: Size::new(VIEW.width, VIEW.height), content_size: Size::ZERO,
            background: Color::BLACK, items, ..Default::default() }, &Default::default())
    }

    fn fill(rect: Rect, color: Color) -> DisplayItem {
        DisplayItem::FillRect { rect, color, radii: BorderRadii::ZERO }
    }

    #[test]
    fn chained_huge_blurs_stay_bounded() {
        // Each blur's reach is 300,001 px; unclamped, the chain's intermediate is 600,042 px a side.
        let ink = Rect::new(0., 0., 40., 38.);
        let blur = DisplayItem::from(PushFilterData { bounds: ink, ops: vec![FilterOp::Blur(100000.), FilterOp::Blur(100000.)] });
        let fb = rasterize_display_list(&DisplayList { viewport: Size::new(40., 38.), content_size: Size::ZERO,
            background: Color::BLACK, items: vec![blur, fill(ink, Color::WHITE), DisplayItem::PopFilter], ..Default::default() }, &Default::default());
        assert_eq!(fb.pixel(0, 0), Color::BLACK, "the ink is spread too thin to show");
        let limit = reach_limit([0, 0, 40, 38]);
        let sp = Space::new([1., 0., 0., 1., 0., 0.]).unwrap();
        let ops = [FilterOp::DropShadow { offset: Point::new(5000., 0.), blur: 9000., color: Color::BLACK }, FilterOp::Blur(1e9)];
        assert_eq!(required_input([0, 0, 40, 38], &ops, sp, limit), [-2048, -2048, 2088, 2086], "cumulative growth is clamped per side");
    }

    #[test]
    fn filter_layer_keeps_overflow_and_outer_shadow() {
        let bounds = Rect::new(10., 10., 4., 4.);
        let red = Color::rgb(255, 0, 0);
        let cyan = Color::rgb(0, 255, 255);
        let filter = |bounds| DisplayItem::from(PushFilterData { bounds, ops: crate::effects::filter_ops(&[Filter::Invert(1.)]) });
        let fb = render(vec![filter(bounds), DisplayItem::from(BoxShadowData { rect: bounds, offset: Point::new(-6., 0.),
            blur: 0., spread: 0., color: red, radii: BorderRadii::ZERO, inset: false }),
            fill(Rect::new(16., 10., 2., 2.), red), DisplayItem::PopFilter,
            filter(Rect { height: 0., ..bounds }), fill(Rect::new(20., 10., 2., 2.), red), DisplayItem::PopFilter]);
        assert_eq!(fb.pixel(5, 11), cyan, "the outer shadow is visible and filtered");
        assert_eq!(fb.pixel(17, 11), cyan, "the overflowing child is visible and filtered");
        assert_eq!(fb.pixel(21, 11), cyan, "a zero-height wrapper still filters its child");
    }

    #[test]
    fn blur_is_independent_of_layer_bounds() {
        let render_blur = |size, origin| {
            let view = Rect::new(0., 0., size, size);
            let items = vec![DisplayItem::PushClip { rect: view, radii: BorderRadii::ZERO },
                DisplayItem::from(PushFilterData { bounds: view, ops: vec![FilterOp::Blur(2.5)] }),
                fill(Rect::new(origin, origin, 8., 8.), Color::WHITE), DisplayItem::PopFilter, DisplayItem::PopClip];
            rasterize_display_list(&DisplayList { viewport: Size::new(size, size), content_size: Size::ZERO,
                background: Color::BLACK, items, ..Default::default() }, &Default::default())
        };
        let edge = render_blur(12., 0.);
        let interior = render_blur(32., 10.);
        for y in 0..12 {
            for x in 0..12 {
                assert_eq!(edge.pixel(x, y), interior.pixel(x + 10, y + 10), "viewport-independent blur at ({x}, {y})");
            }
        }
        let scene = |rect, op| render(vec![DisplayItem::from(PushFilterData { bounds: VIEW, ops: vec![op] }),
            fill(rect, Color::WHITE), DisplayItem::PopFilter]);
        let ink = Rect::new(-29., -31., 40., 38.);
        let large = scene(ink, FilterOp::Blur(20.));
        let moved = scene(Rect { x: ink.x + 6., y: ink.y + 4., ..ink }, FilterOp::Blur(20.));
        for y in 0..28 {
            for x in 0..26 {
                assert_eq!(large.pixel(x, y), moved.pixel(x + 6, y + 4), "coarse blur follows a whole-cell translation at ({x}, {y})");
            }
        }
        let stripe = Rect::new(8., -64., 1., 160.);
        assert_eq!(scene(stripe, FilterOp::Blur(20.)), scene(Rect { x: 9., ..stripe }, FilterOp::Blur(20.)),
            "device columns 8 and 9 average into the same coarse cell");
        let flat = scene(Rect::new(-64., -64., 160., 160.), FilterOp::Blur(20.));
        assert_eq!(flat.pixel(16, 16), Color::WHITE, "coarse blur preserves a flat interior");
        let shadow = scene(ink, FilterOp::DropShadow { offset: Point::new(6., 4.), blur: 20., color: Color::WHITE });
        assert_eq!(shadow.pixel(18, 12), large.pixel(12, 8), "the shifted shadow samples the same coarse alpha");
        assert_eq!(shadow.pixel(0, 0), Color::WHITE, "the source stays over the shadow");
        let huge = scene(ink, FilterOp::Blur(100_000.));
        assert_eq!(huge.pixel(0, 0), Color::BLACK, "finite ink disperses across the large kernel");
    }

    #[test]
    fn blur_preserves_energy_and_symmetry_and_matrix_uses_straight_srgb() {
        // An impulse comes out as the closed-form kernel the GPU evaluates (the renderer's `kernel_weight`).
        for d in 2..=33i64 {
            let (r, n) = (d / 2, 2 * (d - 1 + d / 2) + 1);
            let mut px: Vec<[f32; 1]> = (0..n).map(|i| [f32::from(i == n / 2)]).collect();
            triple_box_blur(&mut px, n as usize, 1, Size::new(d as f32 / 1.879_971_2, 0.));
            let tri = |x: i64| if x <= -d { 0 } else if x <= 0 { (d + x) * (d + x + 1) / 2 } else if x < d { d * d - (d - x) * (d - x - 1) / 2 } else { d * d };
            for (k, p) in (-(n / 2)..).zip(&px) {
                assert!((p[0] - (tri(k + r) - tri(k - r - 1)) as f32 / (d * d * (2 * r + 1)) as f32).abs() < 1e-6, "d={d} n={k}");
            }
        }
        let square = Rect::new(13.,13.,6.,6.);
        for sigma in [1.5, 2.] {
            let fb = render(vec![DisplayItem::from(PushFilterData { bounds: VIEW, ops: vec![FilterOp::Blur(sigma)] }),
                fill(square, Color::WHITE), DisplayItem::PopFilter]);
            let mut energy = 0i32;
            for y in 0..32 {
                for x in 0..32 {
                    let p = fb.pixel(x,y);
                    assert_eq!(p, fb.pixel(31-x,y));
                    assert_eq!(p, fb.pixel(y,x));
                    energy += i32::from(p.r);
                }
            }
            assert!((energy - 36*255).abs() < 36, "energy after RGBA8 rounding: {energy}");
            assert!(fb.pixel(12,16).r > 0 && fb.pixel(15,16).r < 255, "blur spreads ink");
        }
        let outside = Rect::new(-16., -16., 64., 64.);
        let fb = render(vec![DisplayItem::from(PushFilterData { bounds: outside, ops: vec![FilterOp::Blur(3.)] }),
            fill(outside, Color::WHITE), DisplayItem::PopFilter]);
        assert_eq!(fb.pixel(0,0), Color::WHITE, "offscreen source pixels preserve a flat interior");
        let fb = render(vec![DisplayItem::from(PushFilterData { bounds: VIEW, ops: crate::effects::filter_ops(&[Filter::Grayscale(1.)]) }),
            fill(square, Color::rgb(255,0,0)), DisplayItem::PopFilter]);
        assert_eq!(fb.pixel(15,15), Color::rgb(54,54,54));
        let fb = render(vec![DisplayItem::from(PushFilterData { bounds: VIEW, ops: crate::effects::filter_ops(&[
            Filter::Invert(1.), Filter::DropShadow { x: 8.5, y: 0., blur: 0., color: Color::WHITE }]) }),
            fill(square, Color::rgba(255,0,0,128)), DisplayItem::PopFilter]);
        assert_eq!(fb.pixel(15,15), Color::rgb(0,128,128));
        assert_eq!(fb.pixel(21,15), Color::rgb(64,64,64), "fractional shadow offset interpolates alpha");
        assert_eq!(fb.pixel(22,15), Color::rgb(128,128,128));
    }

    #[test]
    fn clip_shape_masks_the_group_once() {
        let shape = BasicShape::Ellipse { center: Point::new(2., 2.), radii: Size::new(2., 2.) };
        let fb = render(vec![DisplayItem::push_clip_shape(shape), fill(VIEW, Color::rgba(255, 0, 0, 128)),
            fill(VIEW, Color::rgba(0, 255, 0, 128)), DisplayItem::PopClip]);
        // Six of the sixteen subsamples at (0, 0) lie inside this circle.
        assert_eq!(fb.pixel(0, 0), Color::rgb(24, 48, 0), "6/16 coverage multiplies green over red once");
        assert_eq!(fb.pixel(2, 2), Color::rgb(64, 128, 0), "the covered interior keeps the child composite");
        let shape = BasicShape::Ellipse { center: Point::new(16., 16.), radii: Size::new(14., 14.) };
        let fb = render(vec![DisplayItem::push_clip_shape(shape), fill(Rect::new(8., 14., 4., 4.), Color::WHITE),
            DisplayItem::from(BackdropFilterData { rect: Rect::new(8., 14., 14., 4.), radii: BorderRadii::ZERO, ops: vec![
                FilterOp::DropShadow { offset: Point::new(8., 0.), blur: 0., color: Color::WHITE }] }), DisplayItem::PopClip]);
        assert_eq!(fb.pixel(17, 16), Color::WHITE, "backdrop can spread group ink into unallocated pixels");
    }

    #[test]
    fn clip_coverage_respects_polygon_winding_and_ellipse_area() {
        let clipped = |shape| render(vec![DisplayItem::push_clip_shape(shape), fill(VIEW, Color::WHITE), DisplayItem::PopClip]);
        let points: Vec<_> = [(1.,1.),(31.,1.),(31.,31.),(1.,31.),(1.,1.),
            (9.,9.),(23.,9.),(23.,23.),(9.,23.),(9.,9.)].into_iter().map(|(x,y)| Point::new(x,y)).collect();
        for even_odd in [true,false] {
            let fb = clipped(BasicShape::Polygon { points: points.clone(), even_odd });
            assert_eq!(fb.pixel(5,5), Color::WHITE);
            assert_eq!(fb.pixel(16,16), if even_odd { Color::BLACK } else { Color::WHITE });
        }
        let fb = clipped(BasicShape::Ellipse { center: Point::new(16.,16.), radii: Size::new(16.,10.) });
        let area: f32 = fb.rgba.chunks_exact(4).map(|p| f32::from(p[0])/255.).sum();
        assert!((area / (16.*10.*std::f32::consts::PI) - 1.).abs() < 0.01, "ellipse area {area}");
    }

    #[test]
    fn backdrop_replaces_only_the_clipped_rounded_region() {
        let fb = render(vec![fill(VIEW, Color::rgb(255,0,0)),
            DisplayItem::PushClip { rect: Rect::new(0.,0.,16.,32.), radii: BorderRadii::ZERO },
            DisplayItem::from(BackdropFilterData { rect: Rect::new(4.,4.,24.,24.), radii: BorderRadii::all(8.),
                ops: crate::effects::filter_ops(&[Filter::Invert(1.)]) }), DisplayItem::PopClip]);
        assert_eq!(fb.pixel(4,4), Color::rgb(255,0,0));
        assert_eq!(fb.pixel(15,12), Color::rgb(0,255,255));
        assert_eq!(fb.pixel(16,12), Color::rgb(255,0,0));
    }

    fn decorated(style: DecorationStyle, overline: bool) -> RgbaFramebuffer {
        let font = makepad_web_types::FontSpec { families: makepad_web_types::FontSpec::families_from_strs(&["Ahem"]), size_px: 10., ..Default::default() };
        let decoration = makepad_web_types::TextDecoration { style, underline: true, overline,
            thickness: Some(2.), underline_offset: Some(2.), color: Color::WHITE, ..Default::default() };
        let mut list = DisplayList::new(Size::new(VIEW.width, VIEW.height), Size::ZERO, Color::BLACK);
        list.push_text_run(Point::new(2.,8.), 24., "  ", &font, Color::WHITE, decoration);
        rasterize_display_list(&list, &Default::default())
    }

    #[test]
    fn solid_underline_and_overline_cover_the_used_rectangles() {
        let fb = decorated(DecorationStyle::Solid, true);
        for y in 0..32 {
            for x in 0..32 {
                let ink = (2..26).contains(&x) && ((8..10).contains(&y) || (18..20).contains(&y));
                assert_eq!(fb.pixel(x,y), if ink { Color::WHITE } else { Color::BLACK });
            }
        }
    }

    #[test]
    fn double_strokes_are_separated_by_their_thickness() {
        let fb = decorated(DecorationStyle::Double, true);
        for y in 0..32 {
            let ink = matches!(y, 4..=5 | 8..=9 | 18..=19 | 22..=23);
            assert_eq!(fb.pixel(10,y), if ink { Color::WHITE } else { Color::BLACK });
        }
    }

    #[test]
    fn dotted_decoration_starts_with_a_round_dot() {
        let fb = decorated(DecorationStyle::Dotted, false);
        for x in 2..26 {
            let v = fb.pixel(x,18).r;
            if (x-2)%4 < 2 { assert!(v > 0 && v < 255, "round dot edge"); }
            else { assert_eq!(v, 0, "one diameter gap"); }
        }
    }

    #[test]
    fn dashed_decoration_uses_three_to_two_pattern() {
        let fb = decorated(DecorationStyle::Dashed, false);
        for x in 2..26 {
            assert_eq!(fb.pixel(x,19).r, if (x-2)%10 < 6 { 255 } else { 0 });
        }
        assert_eq!(fb.pixel(26,19), Color::BLACK, "final dash stops at run end");
    }

    #[test]
    fn wavy_decoration_is_antialiased_and_periodic() {
        let fb = decorated(DecorationStyle::Wavy, false);
        for y in 15..24 {
            for x in 2..14 { assert_eq!(fb.pixel(x,y), fb.pixel(x+12,y)); }
        }
        assert!(fb.pixel(4,21).r > 0 && fb.pixel(4,17).r == 0, "positive crest");
        assert!(fb.pixel(10,16).r > 0 && fb.pixel(10,20).r == 0, "negative crest");
        assert!(fb.rgba.chunks_exact(4).any(|p| p[0] > 0 && p[0] < 255));
    }
}
