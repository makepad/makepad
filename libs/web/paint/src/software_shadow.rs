#![forbid(unsafe_code)]

//! Box shadows: the shadow shape's coverage mask, blurred with three separable box passes.

use super::{intersect, pixel_bounds, premul, scale, Raster, MAX_SHADOW_BLUR_RADIUS};
use makepad_web_types::{BorderRadii, Color, Point, Rect};

/// Separable box blur of a `w x h` mask, `passes` times, edges reading zero.
fn box_blur(mask: &mut [f32], w: usize, h: usize, r: usize, passes: usize) {
    if r == 0 {
        return;
    }
    let mut line = Vec::new();
    let div = (2 * r + 1) as f32;
    for _ in 0..passes {
        for (len, count, step, stride) in [(w, h, 1, w), (h, w, w, 1)] {
            for j in 0..count {
                let base = j * stride;
                line.clear();
                line.extend((0..len).map(|i| mask[base + i * step]));
                let mut sum: f32 = line.iter().take(r + 1).sum();
                for i in 0..len {
                    mask[base + i * step] = sum / div;
                    if i + r + 1 < len {
                        sum += line[i + r + 1];
                    }
                    if i >= r {
                        sum -= line[i - r];
                    }
                }
            }
        }
    }
}

/// CSS Backgrounds 3 §7.1.1 adjusts an expanding corner by the fraction of the
/// original border box its diameter covers in both dimensions.
fn spread_radius(v: f32, d: f32, rect: Rect) -> f32 {
    if v <= 0.0 || !v.is_finite() { return 0.0; }
    if d > 0.0 && v <= d {
        let coverage = if rect.width > 0.0 && rect.width.is_finite() && rect.height > 0.0 && rect.height.is_finite() {
            (2.0 * v / rect.width).min(2.0 * v / rect.height)
        } else { f32::INFINITY };
        if coverage <= 1.0 {
            return v + d * (1.0 - (1.0 - v / d).powi(3) * (1.0 - coverage.powi(3)));
        }
    }
    (v + d).max(0.0)
}

impl Raster<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn shadow(&mut self, rect: Rect, offset: Point, blur: f32, spread: f32, color: Color, radii: BorderRadii, inset: bool) {
        let Some(sp) = self.space() else { return };
        if color.a == 0 || (inset && (rect.width <= 0.0 || rect.height <= 0.0)) {
            return;
        }
        let r = (blur.max(0.0) * 0.5).round().min(MAX_SHADOW_BLUR_RADIUS as f32) as usize;
        let d = if inset { -spread } else { spread };
        let shape = Rect::new(rect.x + offset.x - d, rect.y + offset.y - d, rect.width + 2.0 * d, rect.height + 2.0 * d);
        if !inset && (shape.width <= 0.0 || shape.height <= 0.0) {
            return;
        }
        let grow = |v| spread_radius(v, d, rect);
        let shape_radii = BorderRadii { tl: grow(radii.tl), tr: grow(radii.tr), br: grow(radii.br), bl: grow(radii.bl) };
        let area = if inset { rect } else { shape };
        let bounds = intersect(
            pixel_bounds(sp.device_rect(area), 1.0 + 3.0 * r as f32),
            intersect(self.clip.bounds, self.layers.last().expect("base layer").domain),
        );
        let (w, h) = ((bounds[2] - bounds[0]).max(0) as usize, (bounds[3] - bounds[1]).max(0) as usize);
        if w == 0 || h == 0 {
            return;
        }
        // Blur needs the mask beyond the visible bounds, as far as it reaches.
        let pad = 3 * r as i32;
        let (mw, mh) = (w + 2 * pad as usize, h + 2 * pad as usize);
        let mut mask = vec![0.0f32; mw * mh];
        for y in 0..mh {
            for x in 0..mw {
                let (cx, cy) = ((bounds[0] - pad + x as i32) as f32 + 0.5, (bounds[1] - pad + y as i32) as f32 + 0.5);
                let cov = sp.coverage(shape, shape_radii, cx, cy);
                mask[y * mw + x] = if inset { 1.0 - cov } else { cov };
            }
        }
        box_blur(&mut mask, mw, mh, r, 3);
        let c = premul(color);
        let origin = (bounds[0] - pad, bounds[1] - pad);
        self.blit(bounds, &|x, y| {
            let (ix, iy) = ((x - 0.5) as i32 - origin.0, (y - 0.5) as i32 - origin.1);
            let m = mask[iy as usize * mw + ix as usize];
            let body = sp.coverage(rect, radii, x, y);
            scale(c, m * if inset { body } else { 1.0 - body })
        });
    }
}
