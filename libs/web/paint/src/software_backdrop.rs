//! Backdrop capture, mirrored filter sampling, and compositing through the active clips.

use super::{bilinear, intersect, pixel_bounds, premul, scale, shadow_behind, spatial, Layer, Px, Raster, Space};
use makepad_web_types::{BlendMode, BorderRadii, DisplayItem, FilterOp, Rect, Size};

/// Whether opening this effect makes a separate source for descendant backdrop reads.
/// Clip-paths lowered to plain rectangles have their isolation group emitted by stacking.
pub(crate) fn establishes_backdrop_root(item: &DisplayItem) -> bool {
    match item {
        DisplayItem::PushOpacity(alpha) => alpha.is_finite() && *alpha < 1.0,
        DisplayItem::PushGroup { blend, isolate } => *isolate || *blend != BlendMode::Normal,
        DisplayItem::PushFilter { ops, .. } => !ops.is_empty(),
        DisplayItem::PushMask { .. } | DisplayItem::PushSvgMask { .. } | DisplayItem::PushSvgFilter { .. }
            | DisplayItem::PushSvgClipPath { .. } | DisplayItem::PushClipShape(_) => true,
        _ => false,
    }
}

fn mirror_idx(k: i64, len: usize) -> usize {
    let n = len as i64;
    if n <= 1 {
        return 0;
    }
    let period = 2 * n;
    let m = k.rem_euclid(period);
    if m >= n { (period - 1 - m) as usize } else { m as usize }
}

/// Filter Effects 2 backdrop-filter triple box blur with mirror edge sampling.
/// Runs in O(w * h) regardless of kernel diameter by folding complete mirror periods.
fn blur_mirror<const N: usize>(px: &mut [[f32; N]], w: usize, h: usize, sigma: Size) {
    if px.is_empty() || w == 0 || h == 0 {
        return;
    }
    let factor = 3. * (2. * std::f64::consts::PI).sqrt() / 4.;
    let mut line = Vec::new();
    for (len, count, step, stride, sigma) in [(w, h, 1, w, sigma.width), (h, w, w, 1, sigma.height)] {
        let d = (f64::from(sigma.max(0.0)) * factor + 0.5).floor();
        if d <= 1. || len == 0 {
            continue;
        }
        let di = d.min(1e12) as i64;
        let even = di % 2 == 0;
        let half = di / 2;
        let period = 2 * len as i64;
        for pass in 0..3 {
            let left = if even && pass == 1 { half - 1 } else { half };
            let right = if even && pass == 0 { half - 1 } else { half };
            let win = left + right + 1;
            let div = win as f64;
            let full_periods = win / period;
            let rem = win % period;
            for j in 0..count {
                let base = j * stride;
                line.clear();
                line.extend((0..len).map(|k| px[base + k * step]));
                let mut sum = [0f64; N];
                if full_periods > 0 {
                    let mut total = [0f64; N];
                    for p in &line {
                        for k in 0..N {
                            total[k] += f64::from(p[k]);
                        }
                    }
                    let mult = (2 * full_periods) as f64;
                    for k in 0..N {
                        sum[k] = total[k] * mult;
                    }
                }
                for m in 0..rem {
                    let p = line[mirror_idx(-left + m, len)];
                    for k in 0..N {
                        sum[k] += f64::from(p[k]);
                    }
                }
                for i in 0..len {
                    px[base + i * step] = sum.map(|v| (v / div) as f32);
                    let out_p = line[mirror_idx(i as i64 - left, len)];
                    let in_p = line[mirror_idx(i as i64 + right + 1, len)];
                    for k in 0..N {
                        sum[k] += f64::from(in_p[k]) - f64::from(out_p[k]);
                    }
                }
            }
        }
    }
}

fn apply_color_matrix(px: &mut [Px], m: &[f32; 20]) {
    for p in px {
        let a = p[3];
        let rgb = |v| if a > 0. { v / a } else { 0. };
        let straight = [rgb(p[0]), rgb(p[1]), rgb(p[2]), a];
        let q: Px = std::array::from_fn(|i| {
            let row = &m[i * 5..i * 5 + 5];
            (row[0] * straight[0] + row[1] * straight[1] + row[2] * straight[2] + row[3] * a + row[4]).clamp(0., 1.)
        });
        *p = [q[0] * q[3], q[1] * q[3], q[2] * q[3], q[3]];
    }
}

fn apply_backdrop_ops(layer: &mut Layer, ops: &[FilterOp], sp: Space) {
    let [l, t, r, b] = layer.bounds;
    let (w, h) = ((r - l).max(0) as usize, (b - t).max(0) as usize);
    if w == 0 || h == 0 {
        return;
    }
    for op in ops {
        let (sigma, offset) = spatial(op, sp);
        match op {
            FilterOp::Blur(_) => blur_mirror(&mut layer.px, w, h, sigma),
            FilterOp::ColorMatrix(m) => apply_color_matrix(&mut layer.px, m),
            FilterOp::DropShadow { color, .. } => {
                let mut mask: Vec<_> = layer.px.iter().map(|p| [p[3]]).collect();
                blur_mirror(&mut mask, w, h, sigma);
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

impl Raster<'_> {
    pub(in crate::software) fn backdrop(&mut self, rect: Rect, radii: BorderRadii, ops: &[FilterOp]) {
        if ops.is_empty() { return; }
        let Some(sp) = self.space() else { return };
        if self.hidden != 0 {
            return;
        }
        // When the element opened its own effect layers (`opacity`, `filter`, `mix-blend-mode`,
        // `clip-path`, `mask`), read the enclosing Backdrop Root layer recorded before them.
        let source_idx = self.backdrop_hosts.last_mut().and_then(Option::take).unwrap_or(self.layers.len() - 1);
        if source_idx + 1 < self.layers.len() {
            // The backdrop becomes the `SourceGraphic` of the SVG filter open around it.
            if let Some(crate::software::Frame::Bridge(crate::software::svg_defs_bridge::BridgeFrame::Filter { source_tainted, .. })) =
                self.frames.iter_mut().rev().find(|f| matches!(f, crate::software::Frame::Bridge(crate::software::svg_defs_bridge::BridgeFrame::Filter { .. })))
            {
                *source_tainted = true;
            }
        }
        let source_domain = self.layers[source_idx].domain;
        let backdrop_box = intersect(source_domain, pixel_bounds(sp.device_rect(rect), 0.));
        let current_domain = self.layers.last().expect("current layer").domain;
        let target = intersect(intersect(self.clip.bounds, current_domain), backdrop_box);
        if target[0] >= target[2] || target[1] >= target[3] {
            return;
        }
        // Filter Effects 2 §3.2: clip the Backdrop Root Image to the element's border box,
        // apply the filter chain with mirrored edge sampling, and composite source-over.
        let mut layer = if let Some(seen) = self.plane_backdrop(source_idx, backdrop_box) {
            seen
        } else {
            let mut layer = Layer::new(backdrop_box, [0.; 4], 1.);
            let source = &self.layers[source_idx];
            let copy = intersect(source.bounds, backdrop_box);
            let width = (copy[2] - copy[0]).max(0) as usize;
            if width > 0 {
                for y in copy[1]..copy[3] {
                    let src = source.index(copy[0], y);
                    let dst = layer.index(copy[0], y);
                    layer.px[dst..dst + width].copy_from_slice(&source.px[src..src + width]);
                }
            }
            layer
        };
        apply_backdrop_ops(&mut layer, ops, sp);
        let current = self.layers.last_mut().expect("current layer");
        let target = current.include(intersect(target, layer.bounds));
        for y in target[1]..target[3] {
            for x in target[0]..target[2] {
                let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
                let mut cov = sp.coverage(rect, radii, cx, cy);
                for s in &self.clip.shapes {
                    cov *= s.coverage(cx, cy);
                }
                if cov <= 0.0 {
                    continue;
                }
                let src = scale(layer.px[layer.index(x, y)], cov);
                let i = current.index(x, y);
                let dst = &mut current.px[i];
                let k = 1.0 - src[3];
                *dst = [src[0] + dst[0] * k, src[1] + dst[1] * k, src[2] + dst[2] * k, src[3] + dst[3] * k];
            }
        }
    }
}
