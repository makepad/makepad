//! Scanline AA rasterizer (Y-bucketed Active Edge Table) and paint shaders for software SVG.
//! Path flattening, dashing, stroke outline expansion, radial gradient solving, and spread modes
//! are delegated to `makepad_svg::geometry`.

use super::{intersect, pixel_bounds, scale, Px, Raster, Space};
use makepad_svg::document::{GradientKind, GradientUnits, SvgGradient, SvgPaint};
use makepad_svg::geometry::{apply_spread, eval_radial_t, subpaths_bbox, Polyline};
use makepad_svg::paint::GradientStop;
use makepad_svg::values::{LenContext, SpreadMethod, SvgLen};
use makepad_web_css::{invert_affine, map_point, mul_affine};
use makepad_web_types::{Color, Point, Rect, Size};

pub(crate) fn color_from_f32((r, g, b, a): (f32, f32, f32, f32)) -> Color {
    let to8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color::rgba(to8(r), to8(g), to8(b), to8(a))
}

pub(crate) fn premul_f32((r, g, b, a): (f32, f32, f32, f32), opacity: f32) -> Px {
    let alpha = (a * opacity).clamp(0.0, 1.0);
    [r.clamp(0.0, 1.0) * alpha, g.clamp(0.0, 1.0) * alpha, b.clamp(0.0, 1.0) * alpha, alpha]
}

pub(crate) fn solid_paint(paint: &Option<SvgPaint>, current: (f32, f32, f32, f32), opacity: f32) -> Option<Color> {
    let base = match paint.as_ref()? {
        SvgPaint::Color(r, g, b, a) => (*r, *g, *b, *a),
        SvgPaint::CurrentColor => current,
        SvgPaint::None | SvgPaint::GradientRef(_) => return None,
    };
    Some(color_from_f32((base.0, base.1, base.2, (base.3 * opacity).clamp(0.0, 1.0))))
}

pub(crate) fn resolve_rect_radii(
    rx: Option<SvgLen>, ry: Option<SvgLen>, w: f32, h: f32, ctx_w: LenContext, ctx_h: LenContext,
) -> (f32, f32) {
    let (rx, ry) = match (rx, ry) {
        (Some(a), Some(b)) => (a.resolve_ctx(ctx_w), b.resolve_ctx(ctx_h)),
        (Some(a), None) => { let v = a.resolve_ctx(ctx_w); (v, v) }
        (None, Some(b)) => { let v = b.resolve_ctx(ctx_h); (v, v) }
        (None, None) => (0.0, 0.0),
    };
    (rx.max(0.0).min(w * 0.5), ry.max(0.0).min(h * 0.5))
}

pub(crate) fn subpaths_bbox_rect(subpaths: &[Polyline]) -> Rect {
    match subpaths_bbox(subpaths) {
        Some([x0, y0, x1, y1]) => Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)),
        None => Rect::ZERO,
    }
}

pub(crate) enum PaintShader {
    Solid(Px),
    Linear { to_grad: [f32; 6], p0: Point, axis: Point, axis_len2: f32, stops: Vec<GradientStop>, spread: SpreadMethod, opacity: f32 },
    Radial { to_grad: [f32; 6], c: [f32; 2], f: [f32; 2], r: f32, fr: f32, stops: Vec<GradientStop>, spread: SpreadMethod, opacity: f32 },
    Pattern { to_pat: [f32; 6], tile_w: f32, tile_h: f32, px: Vec<Px>, pw: u32, ph: u32, opacity: f32 },
}

impl PaintShader {
    pub(crate) fn sample(&self, cx: f32, cy: f32) -> Px {
        match self {
            PaintShader::Solid(c) => *c,
            PaintShader::Linear { to_grad, p0, axis, axis_len2, stops, spread, opacity } => {
                let p = map_point(*to_grad, Point::new(cx, cy));
                let t = if *axis_len2 > 1e-12 { ((p.x - p0.x) * axis.x + (p.y - p0.y) * axis.y) / *axis_len2 } else { 0.0 };
                eval_stops(stops, apply_spread(t, *spread), *opacity)
            }
            PaintShader::Radial { to_grad, c, f, r, fr, stops, spread, opacity } => {
                let p = map_point(*to_grad, Point::new(cx, cy));
                if *r <= 1e-6 && *fr <= 1e-6 { return eval_stops(stops, 1.0, *opacity); }
                match eval_radial_t([p.x, p.y], *c, *f, *r, *fr) {
                    Some(t) => eval_stops(stops, apply_spread(t, *spread), *opacity),
                    None => [0.0; 4],
                }
            }
            PaintShader::Pattern { to_pat, tile_w, tile_h, px, pw, ph, opacity } => {
                let p = map_point(*to_pat, Point::new(cx, cy));
                let u = Point::new(p.x.rem_euclid(*tile_w), p.y.rem_euclid(*tile_h));
                scale(sample_premul(px, *pw, *ph, u, Size::new(*tile_w, *tile_h)), *opacity)
            }
        }
    }
}

fn eval_stops(stops: &[GradientStop], t: f32, opacity: f32) -> Px {
    let Some(first) = stops.first() else { return [0.0; 4] };
    // `makepad_svg::paint::GradientStop::color` is already premultiplied `[r*a, g*a, b*a, a]`.
    let px = if t <= first.offset {
        first.color
    } else {
        let mut found = stops.last().expect("non-empty").color;
        for w in stops.windows(2) {
            let (a, b) = (&w[0], &w[1]);
            if t <= b.offset {
                let k = if b.offset > a.offset { (t - a.offset) / (b.offset - a.offset) } else { 1.0 };
                found = std::array::from_fn(|i| a.color[i] + (b.color[i] - a.color[i]) * k);
                break;
            }
        }
        found
    };
    scale(px, opacity.clamp(0.0, 1.0))
}

pub(crate) fn sample_premul(px: &[Px], w: u32, h: u32, u: Point, size: Size) -> Px {
    if w == 0 || h == 0 || px.is_empty() || size.width <= 0.0 || size.height <= 0.0 { return [0.0; 4]; }
    let axis = |v: f32, dim: f32, n: u32| {
        let s = (v / dim * n as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        (s as usize, (s.ceil() as usize).min(n as usize - 1), s.fract())
    };
    let ((x0, x1, fx), (y0, y1, fy)) = (axis(u.x, size.width, w), axis(u.y, size.height, h));
    let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let wu = w as usize;
    let (p00, p10, p01, p11) = (px[y0 * wu + x0], px[y0 * wu + x1], px[y1 * wu + x0], px[y1 * wu + x1]);
    std::array::from_fn(|k| mix(mix(p00[k], p10[k], fx), mix(p01[k], p11[k], fx), fy))
}

pub(crate) fn build_gradient_shader(g: &SvgGradient, opacity: f32, bbox: Rect, basis: (f32, f32), sp: Space) -> Option<PaintShader> {
    if g.stops.is_empty() { return None; }
    let g_xf = g.transform.to_array();
    let grad_to_local = match g.units {
        GradientUnits::ObjectBoundingBox => {
            if !(bbox.width > 1e-6 && bbox.height > 1e-6) { return None; }
            mul_affine([bbox.width, 0.0, 0.0, bbox.height, bbox.x, bbox.y], g_xf)
        }
        GradientUnits::UserSpaceOnUse => g_xf,
    };
    let to_grad = invert_affine(mul_affine(sp.m, grad_to_local))?;
    let resolve = |l: Option<SvgLen>, default: f32, axis: f32| match (l, g.units) {
        (Some(len), GradientUnits::ObjectBoundingBox) => len.resolve(1.0),
        (Some(len), GradientUnits::UserSpaceOnUse) => len.resolve(axis),
        (None, _) => default,
    };
    match g.kind {
        GradientKind::Linear => {
            let (x1, y1) = (resolve(g.x1_len, 0.0, basis.0), resolve(g.y1_len, 0.0, basis.1));
            let (x2, y2) = (
                resolve(g.x2_len, if g.units == GradientUnits::ObjectBoundingBox { 1.0 } else { basis.0 }, basis.0),
                resolve(g.y2_len, 0.0, basis.1),
            );
            let axis = Point::new(x2 - x1, y2 - y1);
            Some(PaintShader::Linear {
                to_grad, p0: Point::new(x1, y1), axis, axis_len2: axis.x * axis.x + axis.y * axis.y,
                stops: g.stops.clone(), spread: g.spread, opacity,
            })
        }
        GradientKind::Radial => {
            let diag = basis.0.hypot(basis.1) * std::f32::consts::FRAC_1_SQRT_2;
            let def_c = |a: f32| if g.units == GradientUnits::ObjectBoundingBox { 0.5 } else { a * 0.5 };
            let (cx, cy) = (resolve(g.cx_len, def_c(basis.0), basis.0), resolve(g.cy_len, def_c(basis.1), basis.1));
            let r = resolve(g.r_len, def_c(diag), diag).max(0.0);
            let (fx, fy) = (resolve(g.fx_len, cx, basis.0), resolve(g.fy_len, cy, basis.1));
            let fr = resolve(g.fr_len, 0.0, diag).max(0.0);
            Some(PaintShader::Radial { to_grad, c: [cx, cy], f: [fx, fy], r, fr, stops: g.stops.clone(), spread: g.spread, opacity })
        }
    }
}

#[derive(Clone, Copy)]
struct Edge { y_top: f32, y_bot: f32, x_top: f32, dx_dy: f32, dir: i32 }

fn collect_device_edges(subpaths: &[Polyline], sp: Space) -> Option<(Vec<Edge>, [i32; 4])> {
    let mut edges: Vec<Edge> = Vec::new();
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for sub in subpaths {
        if sub.pts.len() < 2 { continue; }
        let mut pts: Vec<Point> = sub.pts.iter().filter(|p| p[0].is_finite() && p[1].is_finite())
            .map(|&p| map_point(sp.m, Point::new(p[0], p[1]))).collect();
        if pts.len() < 2 { continue; }
        if sp.axis && pts.len() >= 3 && (0..pts.len()).all(|i| {
            let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
            (a.x - b.x).abs() <= 1e-3 || (a.y - b.y).abs() <= 1e-3
        }) {
            for p in &mut pts { *p = Point::new(p.x.round(), p.y.round()); }
        }
        let mut push_edge = |a: Point, b: Point| {
            let dy = b.y - a.y;
            if dy.abs() <= 1e-6 || !dy.is_finite() { return; }
            if dy > 0.0 {
                edges.push(Edge { y_top: a.y, y_bot: b.y, x_top: a.x, dx_dy: (b.x - a.x) / dy, dir: 1 });
            } else {
                edges.push(Edge { y_top: b.y, y_bot: a.y, x_top: b.x, dx_dy: (a.x - b.x) / (-dy), dir: -1 });
            }
        };
        for &p in &pts {
            min_x = min_x.min(p.x); min_y = min_y.min(p.y);
            max_x = max_x.max(p.x); max_y = max_y.max(p.y);
        }
        let mut prev = pts[0];
        for &cur in &pts[1..] { push_edge(prev, cur); prev = cur; }
        push_edge(prev, pts[0]);
    }
    if edges.is_empty() || min_x >= max_x || min_y >= max_y { return None; }
    Some((edges, pixel_bounds(Rect::new(min_x, min_y, max_x - min_x, max_y - min_y), 0.0)))
}

/// Sweeps `edges` across `clipped` using a Y-bucketed Active Edge Table (O(H + E log E))
/// with 8x vertical supersampling and analytical horizontal span integration.
fn sweep_aet(edges: &[Edge], clipped: [i32; 4], even_odd: bool, mut on_row: impl FnMut(i32, &[f32])) {
    let [x0, y0, x1, y1] = clipped;
    if x0 >= x1 || y0 >= y1 { return; }
    let (width, height) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let ((fx0, fx1), (fy0, fy1)) = ((x0 as f32, x1 as f32), (y0 as f32, y1 as f32));
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); height];
    for (idx, e) in edges.iter().enumerate() {
        if e.y_bot <= fy0 || e.y_top >= fy1 { continue; }
        let first_row = (e.y_top.floor() as i32 - y0).max(0) as usize;
        if first_row < height { buckets[first_row].push(idx); }
    }
    let (mut active, mut crossings, mut row_cov) = (Vec::<Edge>::new(), Vec::<(f32, i32)>::new(), vec![0.0f32; width]);
    for (row_idx, bucket) in buckets.iter().enumerate() {
        let y = y0 + row_idx as i32;
        let yf = y as f32;
        active.retain(|e| e.y_bot > yf);
        for &idx in bucket { active.push(edges[idx]); }
        if active.is_empty() { continue; }
        row_cov.fill(0.0);
        for s in 0..8 {
            let sy = yf + (s as f32 + 0.5) * 0.125;
            crossings.clear();
            for e in &active {
                if e.y_top <= sy && sy < e.y_bot { crossings.push((e.x_top + (sy - e.y_top) * e.dx_dy, e.dir)); }
            }
            if crossings.is_empty() { continue; }
            crossings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            let (mut winding, mut span_start, mut inside) = (0i32, 0.0f32, false);
            for &(xc, dir) in &crossings {
                let was = inside;
                winding += dir;
                inside = if even_odd { (winding & 1) != 0 } else { winding != 0 };
                if !was && inside {
                    span_start = xc;
                } else if was && !inside {
                    let (l, r) = (span_start.max(fx0), xc.min(fx1));
                    if r > l {
                        let il = (l.floor() as i32 - x0).max(0) as usize;
                        let ir = ((r.ceil() as i32 - x0).min(width as i32)).max(0) as usize;
                        for (idx, cell) in row_cov.iter_mut().enumerate().take(ir).skip(il) {
                            let px_l = (x0 + idx as i32) as f32;
                            *cell += 0.125 * (r.min(px_l + 1.0) - l.max(px_l)).max(0.0);
                        }
                    }
                }
            }
        }
        on_row(y, &row_cov);
    }
}

/// 8x vertical supersampled analytical horizontal scanline rasterizer (Y-bucketed AET).
pub(crate) fn raster_subpaths(r: &mut Raster<'_>, subpaths: &[Polyline], even_odd: bool, shader: &PaintShader, sp: Space) {
    if r.hidden > 0 { return; }
    let Some((edges, dev_bounds)) = collect_device_edges(subpaths, sp) else { return };
    let layer = r.layers.last_mut().expect("base layer");
    let clipped = layer.include(intersect(dev_bounds, r.clip.bounds));
    let [x0, _, x1, _] = clipped;
    if x0 >= x1 || clipped[1] >= clipped[3] { return; }
    let (stride, l_x0, l_y0) = ((layer.bounds[2] - layer.bounds[0]) as usize, layer.bounds[0], layer.bounds[1]);
    let shapes = &r.clip.shapes;
    sweep_aet(&edges, clipped, even_odd, |y, row_cov| {
        let (row, cy) = ((y - l_y0) as usize * stride, y as f32 + 0.5);
        for (i, &cov) in row_cov.iter().enumerate() {
            if cov <= 0.0 { continue; }
            let x = x0 + i as i32;
            let cx = x as f32 + 0.5;
            let mut src = scale(shader.sample(cx, cy), cov.min(1.0));
            if src[3] <= 0.0 { continue; }
            for s in shapes { src = scale(src, s.coverage(cx, cy)); }
            let dst = &mut layer.px[row + (x - l_x0) as usize];
            let k = 1.0 - src[3];
            *dst = [src[0] + dst[0] * k, src[1] + dst[1] * k, src[2] + dst[2] * k, src[3] + dst[3] * k];
        }
    });
}

/// Computes per-pixel coverage mask for `subpaths` within `bounds` using the Y-bucketed AET.
pub(crate) fn raster_subpaths_mask(subpaths: &[Polyline], even_odd: bool, sp: Space, bounds: [i32; 4]) -> ([i32; 4], Vec<f32>) {
    let Some((edges, dev_bounds)) = collect_device_edges(subpaths, sp) else { return ([0; 4], Vec::new()); };
    let clipped = intersect(dev_bounds, bounds);
    let [x0, y0, x1, y1] = clipped;
    if x0 >= x1 || y0 >= y1 { return ([0; 4], Vec::new()); }
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let mut out = vec![0.0f32; w * h];
    sweep_aet(&edges, clipped, even_odd, |y, row_cov| {
        out[(y - y0) as usize * w..(y - y0 + 1) as usize * w].copy_from_slice(row_cov);
    });
    (clipped, out)
}
