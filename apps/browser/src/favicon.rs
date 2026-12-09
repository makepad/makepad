#![forbid(unsafe_code)]
//! A tab's site icon as the tab strip draws it: the page's decoded favicon (pixels, or an SVG
//! rasterized here) brought down to at most 64 px a side and uploaded as a small texture.
//!
//! Cost: once per icon a document reports, on the UI thread. A typical 16-32 px icon is one
//! copy; a large one is box-filtered once, in time linear in its pixels.

use makepad_web_runtime::FaviconImage;
use makepad_widgets::*;

const MAX_FAVICON_SIDE: u32 = 64;

/// Converts a decoded `FaviconImage` (raster or SVG) into a crisp GPU `Texture` for the tab strip.
pub(crate) fn upload_favicon(cx: &mut Cx, image: &FaviconImage) -> Option<Texture> {
    let (width, height, rgba) = match image {
        FaviconImage::Rgba { width, height, rgba } => downscale_rgba(rgba, *width, *height, MAX_FAVICON_SIDE),
        FaviconImage::Svg { source } => makepad_web_renderer::rasterize_svg_rgba(source, MAX_FAVICON_SIDE, MAX_FAVICON_SIDE)?,
    };
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || rgba.len() != w * h * 4 {
        return None;
    }
    let bgra = rgba
        .chunks_exact(4)
        .map(|p| (u32::from(p[3]) << 24) | (u32::from(p[0]) << 16) | (u32::from(p[1]) << 8) | u32::from(p[2]))
        .collect();
    Some(Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 { width: w, height: h, data: Some(bgra), updated: TextureUpdated::Full }))
}

/// Area-averaging box downscale (RGBA8) when either dimension exceeds `max_side`.
pub(crate) fn downscale_rgba(rgba: &[u8], w: u32, h: u32, max_side: u32) -> (u32, u32, Vec<u8>) {
    let (sw, sh) = (w as usize, h as usize);
    let Some(expected) = sw.checked_mul(sh).and_then(|n| n.checked_mul(4)) else {
        return (0, 0, Vec::new());
    };
    if max_side == 0 || sw == 0 || sh == 0 || rgba.len() < expected {
        return (0, 0, Vec::new());
    }
    if w <= max_side && h <= max_side {
        return (w, h, rgba[..expected].to_vec());
    }
    // The longer side becomes `max_side`; the other keeps the aspect ratio, at least 1 px.
    let longest = w.max(h) as usize;
    let side = |n: usize| ((n * max_side as usize + longest / 2) / longest).clamp(1, max_side as usize);
    let (dw, dh) = (side(sw), side(sh));
    let mut out = Vec::with_capacity(dw * dh * 4);
    for dy in 0..dh {
        let (y0, y1) = (dy * sh / dh, ((dy + 1) * sh / dh).max(dy * sh / dh + 1));
        for dx in 0..dw {
            let (x0, x1) = (dx * sw / dw, ((dx + 1) * sw / dw).max(dx * sw / dw + 1));
            // Colours are averaged weighted by alpha, so a transparent pixel's colour never bleeds.
            let mut sum = [0u64; 4];
            for y in y0..y1 {
                for p in rgba[(y * sw + x0) * 4..(y * sw + x1) * 4].chunks_exact(4) {
                    let a = u64::from(p[3]);
                    sum[0] += u64::from(p[0]) * a;
                    sum[1] += u64::from(p[1]) * a;
                    sum[2] += u64::from(p[2]) * a;
                    sum[3] += a;
                }
            }
            let count = ((y1 - y0) * (x1 - x0)) as u64;
            let colour = |c: u64| if sum[3] == 0 { 0 } else { ((c + sum[3] / 2) / sum[3]) as u8 };
            out.extend_from_slice(&[colour(sum[0]), colour(sum[1]), colour(sum[2]), ((sum[3] + count / 2) / count) as u8]);
        }
    }
    (dw as u32, dh as u32, out)
}

#[cfg(test)]
mod tests {
    use super::downscale_rgba;

    fn mean(rgba: &[u8], channel: usize) -> f64 {
        let pixels = rgba.len() / 4;
        rgba.chunks_exact(4).map(|p| f64::from(p[channel])).sum::<f64>() / pixels as f64
    }

    #[test]
    fn browser_favicon_downscale_preserves_aspect_and_bounds_to_64px() {
        let (w, h) = (256u32, 128u32);
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                [x as u8, (y * 2) as u8, ((x + y) % 7 * 30) as u8, if x % 2 == 0 { 255 } else { 101 }]
            })
            .collect();
        let (dw, dh, out) = downscale_rgba(&rgba, w, h, 64);
        assert_eq!((dw, dh, out.len()), (64, 32, 64 * 32 * 4), "the long side is 64 px, the aspect ratio kept");
        // Each output rounds to the nearest step, so an average keeps within half a step.
        assert!((mean(&out, 3) - mean(&rgba, 3)).abs() <= 0.5, "alpha keeps its average: {} vs {}", mean(&out, 3), mean(&rgba, 3));
        let opaque: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2], 255]).collect();
        let (_, _, out) = downscale_rgba(&opaque, w, h, 64);
        for channel in 0..3 {
            let (got, want) = (mean(&out, channel), mean(&opaque, channel));
            assert!((got - want).abs() <= 0.5, "channel {channel} keeps its average: {got} vs {want}");
        }
        assert_eq!(downscale_rgba(&rgba[..16 * 16 * 4], 16, 16, 64), (16, 16, rgba[..16 * 16 * 4].to_vec()), "a small icon is kept as it is");
        assert_eq!(downscale_rgba(&rgba, w, h, 0), (0, 0, Vec::new()), "zero max_side returns empty without panic");
        assert_eq!(downscale_rgba(&[], u32::MAX, u32::MAX, 64), (0, 0, Vec::new()), "overflowing dimensions return empty");
    }
}
