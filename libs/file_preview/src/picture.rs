use makepad_image_decode::{decode_with, Limits};
use makepad_widgets::{makepad_draw::svg, Cx, Texture, TextureFormat, TextureUpdated};
use std::{io, path::Path, sync::Arc};

use crate::check;

pub const MAX_IMAGE_BYTES: usize = 96 * 1024 * 1024;
pub const PREVIEW_EDGE: usize = 4096;
const LIMITS: Limits = Limits {
    max_decoded_bytes: 128 * 1024 * 1024,
    ..Limits::DEFAULT
};

pub struct Pixels {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u32>,
}

impl Pixels {
    pub fn into_texture(self, cx: &mut Cx) -> Texture {
        Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
            width: self.width,
            height: self.height,
            data: Some(self.data),
            updated: TextureUpdated::Full,
        })
    }
}

pub enum Picture {
    Raster(Pixels),
    Vector(Arc<svg::SvgDocument>),
}

pub(crate) fn decode(
    path: &Path,
    bytes: &[u8],
    vector: bool,
    edge: usize,
    stale: &dyn Fn() -> bool,
) -> io::Result<(Picture, String)> {
    check(stale)?;
    if vector {
        let source = std::str::from_utf8(bytes).map_err(io::Error::other)?;
        let doc = svg::parse_svg_with(source, &svg::SvgParseOptions::web()).map_err(io::Error::other)?;
        let (w, h) = doc.logical_size();
        return Ok((Picture::Vector(Arc::new(doc)), format!("{w:.0} × {h:.0}")));
    }
    let decoded = decode_with(path, bytes, &LIMITS).map_err(|e| io::Error::other(e.to_string()))?;
    let (w, h) = (decoded.width, decoded.height);
    let mut details = format!("{w} × {h} · RGBA8");
    let orientation = makepad_image_decode::extract_exif_orientation(bytes);
    if orientation > 1 {
        details.push_str(&format!(" · EXIF orientation {orientation}"));
    }
    let rgba = decoded.into_first_frame();
    let pixels = resize(w, h, &rgba, edge, stale)?;
    Ok((Picture::Raster(pixels), details))
}

// A box filter in premultiplied space avoids fringes on transparent icons.
// Convert directly from the codec's RGBA bytes to the GPU's BGRA words.
fn resize(w: usize, h: usize, src: &[u8], edge: usize, stale: &dyn Fn() -> bool) -> io::Result<Pixels> {
    let long = w.max(h);
    let fit = |n: usize| ((n * edge.min(long) + long / 2) / long).max(1);
    let (width, height) = (fit(w), fit(h));
    let mut data = Vec::with_capacity(width * height);
    for y in 0..height {
        check(stale)?;
        if width == w && height == h {
            data.extend(src[y * w * 4..(y + 1) * w * 4].chunks_exact(4)
                .map(|p| u32::from_le_bytes([p[2], p[1], p[0], p[3]])));
            continue;
        }
        let y0 = y * h / height;
        let y1 = (y + 1) * h / height;
        for x in 0..width {
            let x0 = x * w / width;
            let x1 = (x + 1) * w / width;
            let (mut r, mut g, mut b, mut a) = (0u64, 0u64, 0u64, 0u64);
            for row in y0..y1 {
                for p in src[(row * w + x0) * 4..(row * w + x1) * 4].chunks_exact(4) {
                    let alpha = p[3] as u64;
                    r += p[0] as u64 * alpha;
                    g += p[1] as u64 * alpha;
                    b += p[2] as u64 * alpha;
                    a += alpha;
                }
            }
            let n = ((x1 - x0) * (y1 - y0)) as u64;
            data.push(if a == 0 { 0 } else {
                u32::from_le_bytes([(b / a) as u8, (g / a) as u8, (r / a) as u8, (a / n) as u8])
            });
        }
    }
    Ok(Pixels { width, height, data })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_ignores_transparent_colors_and_bounds_the_texture() {
        let pixels = resize(2, 1, &[255, 0, 0, 255, 0, 255, 0, 0], 1, &|| false).unwrap();
        assert_eq!(pixels.data, [0x7fff0000]);
        let wide = resize(8192, 2, &vec![255; 8192 * 8], PREVIEW_EDGE, &|| false).unwrap();
        assert_eq!((wide.width, wide.height), (4096, 1));
    }
}
