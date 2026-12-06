//! A fallback ID belongs to one loader for its lifetime. Only the pixel cache
//! is tied to an atlas epoch, so cached layouts keep their measured advances.
use super::{
    font::{FontId, GlyphId},
    font_atlas::{GlyphImageKey, GlyphImageKind},
    geom::{Point, Size},
    image::{Bgra, Image, SubimageMut, R},
};
use fxhash::FxHashMap;
use std::{fmt, num::NonZeroU32, rc::Rc};

#[cfg(target_arch = "wasm32")]
use makepad_platform::os::web::web_glyph::{web_measure_glyph, web_rasterize_glyph};
#[cfg(target_arch = "wasm32")]
pub use makepad_platform::os::web::web_glyph::{WebRasterizeResult, WebRasterizedBitmap};

#[cfg(not(target_arch = "wasm32"))]
pub struct WebRasterizedBitmap {
    pub width: u32,
    pub height: u32,
    pub origin_x_in_dpxs: f32,
    pub origin_y_in_dpxs: f32,
}

#[cfg(not(target_arch = "wasm32"))]
pub enum WebRasterizeResult {
    Ready(WebRasterizedBitmap),
    Empty,
    Unavailable,
}

pub const MAX_WEB_FALLBACK_ENTRIES: usize = 16_384;
pub const MIN_WEB_DPXS_PER_EM: f32 = 32.0;
pub const MAX_WEB_DPXS_PER_EM: f32 = 128.0;
pub const WEB_FALLBACK_FONT_ID_TAG: u64 = 0xFFFE_0000_0000_0000;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WebFallbackGlyphId(NonZeroU32);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WebGlyphStyle {
    pub weight: u16,
    pub italic: bool,
    pub prefer_emoji: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WebFallbackRasterKey {
    pub id: WebFallbackGlyphId,
    pub dpxs_bucket: u16,
}

#[derive(Clone, Debug)]
pub struct WebFallbackEntry {
    pub cluster: Box<str>,
    pub style: WebGlyphStyle,
    pub advance_in_ems: f32,
}

pub trait WebFallbackHost {
    fn is_available(&self) -> bool {
        true
    }
    fn measure(&self, cluster: &str, style: WebGlyphStyle) -> Option<f32>;
    fn rasterize(
        &self,
        cluster: &str,
        em: f32,
        style: WebGlyphStyle,
        rgba: &mut Vec<u8>,
    ) -> WebRasterizeResult;
}

#[cfg(target_arch = "wasm32")]
#[derive(Default)]
struct BrowserHost {
    unavailable: std::cell::Cell<bool>,
}

#[cfg(target_arch = "wasm32")]
impl WebFallbackHost for BrowserHost {
    fn is_available(&self) -> bool {
        !self.unavailable.get()
    }

    fn measure(&self, cluster: &str, style: WebGlyphStyle) -> Option<f32> {
        let advance = web_measure_glyph(cluster, style.weight, style.italic, style.prefer_emoji);
        // All input here is a valid, nonempty Rust grapheme. A worker or trace
        // host returns unavailable on its first measurement; keep its normal font chain.
        self.unavailable.set(advance.is_none());
        advance
    }

    fn rasterize(
        &self,
        cluster: &str,
        em: f32,
        style: WebGlyphStyle,
        rgba: &mut Vec<u8>,
    ) -> WebRasterizeResult {
        web_rasterize_glyph(
            cluster,
            em,
            style.weight,
            style.italic,
            style.prefer_emoji,
            rgba,
        )
    }
}

#[derive(Default)]
pub struct WebFallbackTable {
    entries: Vec<WebFallbackEntry>,
    by_style: FxHashMap<WebGlyphStyle, FxHashMap<Box<str>, WebFallbackGlyphId>>,
    host: Option<Rc<dyn WebFallbackHost>>,
}

impl fmt::Debug for WebFallbackTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebFallbackTable")
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl WebFallbackTable {
    pub fn new_platform() -> Self {
        Self {
            #[cfg(target_arch = "wasm32")]
            host: Some(Rc::new(BrowserHost::default())),
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub fn new_with_host(host: Rc<dyn WebFallbackHost>) -> Self {
        Self {
            host: Some(host),
            ..Default::default()
        }
    }

    pub fn is_available(&self) -> bool {
        self.host.as_ref().is_some_and(|host| host.is_available())
    }

    pub fn intern_or_measure(
        &mut self,
        cluster: &str,
        style: WebGlyphStyle,
    ) -> Option<(WebFallbackGlyphId, f32)> {
        if let Some(&id) = self.by_style.get(&style).and_then(|ids| ids.get(cluster)) {
            return Some((id, self.get(id)?.advance_in_ems));
        }
        if cluster.is_empty()
            || self.entries.len() >= MAX_WEB_FALLBACK_ENTRIES
            || !self.is_available()
        {
            return None;
        }
        let measured = self.host.as_ref()?.measure(cluster, style)?;
        let advance = if measured.is_finite() {
            measured.max(0.0)
        } else {
            0.0
        };
        let advance = if advance == 0.0 && style.prefer_emoji {
            1.0
        } else {
            advance
        };
        let id = WebFallbackGlyphId(NonZeroU32::new(self.entries.len() as u32 + 1)?);
        self.entries.push(WebFallbackEntry {
            cluster: cluster.into(),
            style,
            advance_in_ems: advance,
        });
        self.by_style
            .entry(style)
            .or_default()
            .insert(cluster.into(), id);
        Some((id, advance))
    }

    pub fn get(&self, id: WebFallbackGlyphId) -> Option<&WebFallbackEntry> {
        self.entries.get(id.0.get() as usize - 1)
    }

    pub fn rasterize(
        &self,
        id: WebFallbackGlyphId,
        em: f32,
        rgba: &mut Vec<u8>,
    ) -> WebRasterizeResult {
        match (self.host.as_ref(), self.get(id)) {
            (Some(host), Some(entry)) => host.rasterize(&entry.cluster, em, entry.style, rgba),
            _ => WebRasterizeResult::Unavailable,
        }
    }
}

pub fn quantize_web_dpxs_per_em(requested: f32) -> (u16, f32) {
    let em = requested.max(MIN_WEB_DPXS_PER_EM);
    let bucket = [32, 40, 50, 63, 79, 99]
        .into_iter()
        .find(|&n| em <= n as f32)
        .unwrap_or(MAX_WEB_DPXS_PER_EM as u16);
    (bucket, bucket as f32)
}

pub fn web_fallback_glyph_image_key(
    id: WebFallbackGlyphId,
    dpxs_bucket: u16,
    size: Size<usize>,
    kind: GlyphImageKind,
) -> GlyphImageKey {
    let id = id.0.get();
    GlyphImageKey {
        font_id: FontId::from(
            WEB_FALLBACK_FONT_ID_TAG | (u64::from(dpxs_bucket) << 32) | u64::from(id >> 16),
        ),
        glyph_id: (id & 0xffff) as GlyphId,
        size,
        kind,
    }
}

pub fn classify_rgba_is_color(rgba: &[u8]) -> bool {
    rgba.chunks_exact(4).any(|p| {
        let min = p[0].min(p[1]).min(p[2]);
        let max = p[0].max(p[1]).max(p[2]);
        (p[3] >= 24 && max - min > 16) || (p[3] >= 96 && min < 232)
    })
}

pub fn write_color_rgba_to_bgra_padded(
    rgba: &[u8],
    ink_size: Size<usize>,
    padding: usize,
    dst: &mut SubimageMut<'_, Bgra>,
) {
    let size = dst.size();
    assert_eq!(size, ink_size + Size::from(padding * 2));
    assert_eq!(rgba.len(), ink_size.width * ink_size.height * 4);
    for y in 0..size.height {
        for x in 0..size.width {
            let at = Point::new(x, y);
            dst[at] = if (padding..padding + ink_size.width).contains(&x)
                && (padding..padding + ink_size.height).contains(&y)
            {
                let i = ((y - padding) * ink_size.width + x - padding) * 4;
                Bgra::new(rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3])
            } else {
                Bgra::default()
            };
        }
    }
    // Dilation never changes alpha, so newly written RGB cannot propagate a second pixel.
    for y in 1..size.height.saturating_sub(1) {
        for x in 1..size.width.saturating_sub(1) {
            let at = Point::new(x, y);
            if dst[at].a() != 0 {
                continue;
            }
            let (mut r, mut g, mut b, mut weight) = (0u32, 0u32, 0u32, 0u32);
            for ny in y - 1..=y + 1 {
                for nx in x - 1..=x + 1 {
                    let p = dst[Point::new(nx, ny)];
                    let a = u32::from(p.a());
                    r += u32::from(p.r()) * a;
                    g += u32::from(p.g()) * a;
                    b += u32::from(p.b()) * a;
                    weight += a;
                }
            }
            if weight > 0 {
                dst[at] = Bgra::new(
                    (b / weight) as u8,
                    (g / weight) as u8,
                    (r / weight) as u8,
                    0,
                );
            }
        }
    }
}

pub fn extract_alpha_coverage(rgba: &[u8], ink_size: Size<usize>) -> Image<R> {
    Image::from_size_and_pixels(
        ink_size,
        rgba.chunks_exact(4).map(|p| R::new(p[3])).collect(),
    )
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct TestHost {
    pub available: bool,
    pub measures: std::cell::RefCell<Vec<(String, WebGlyphStyle)>>,
}

#[cfg(test)]
impl WebFallbackHost for TestHost {
    fn measure(&self, cluster: &str, style: WebGlyphStyle) -> Option<f32> {
        self.measures.borrow_mut().push((cluster.into(), style));
        self.available
            .then_some(if style.prefer_emoji { 1.25 } else { 0.75 })
    }

    fn rasterize(&self, _: &str, _: f32, _: WebGlyphStyle, _: &mut Vec<u8>) -> WebRasterizeResult {
        WebRasterizeResult::Unavailable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_rgba_distinguishes_color_dark_emoji_white_bordered_emoji_and_monochrome() {
        assert!(classify_rgba_is_color(&[250, 20, 20, 24]));
        assert!(classify_rgba_is_color(&[46, 46, 46, 255]));
        assert!(classify_rgba_is_color(&[
            255, 255, 255, 255, 231, 231, 231, 96
        ]));
        let mono = [255, 255, 255, 255, 254, 255, 255, 80, 255, 160, 160, 23];
        assert!(!classify_rgba_is_color(&mono));
        assert_eq!(
            extract_alpha_coverage(&mono, Size::new(3, 1)).as_pixels(),
            &[R::new(255), R::new(80), R::new(23)]
        );
    }

    #[test]
    fn color_padding_dilates_inner_ring_and_keeps_outer_ring_transparent_zero() {
        let size = Size::new(6, 5);
        let mut image = Image::new(size);
        write_color_rgba_to_bgra_padded(
            &[180, 90, 0, 200, 0, 0, 240, 100],
            Size::new(2, 1),
            2,
            &mut image.subimage_mut(size.into()),
        );
        assert_eq!(image[Point::new(2, 2)].bits, 0xc8b45a00);
        assert_eq!(image[Point::new(1, 1)], Bgra::new(0, 90, 180, 0));
        assert_eq!(image[Point::new(2, 1)], Bgra::new(80, 60, 120, 0));
        for y in 0..5 {
            for x in 0..6 {
                if x == 0 || x == 5 || y == 0 || y == 4 {
                    assert_eq!(image[Point::new(x, y)].bits, 0);
                }
            }
        }
    }

    #[test]
    fn quantize_web_dpxs_uses_bounded_geometric_buckets() {
        let mut buckets: Vec<_> = (0..=512)
            .map(|n| quantize_web_dpxs_per_em(n as f32 * 0.5).0)
            .collect();
        buckets.dedup();
        assert_eq!(buckets, [32, 40, 50, 63, 79, 99, 128]);
        for bucket in buckets {
            assert_eq!(
                quantize_web_dpxs_per_em(bucket as f32),
                (bucket, bucket as f32)
            );
        }
        assert_eq!(quantize_web_dpxs_per_em(14.0 * 2.0), (32, 32.0));
    }
}
