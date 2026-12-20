#![forbid(unsafe_code)]

//! Drawing decoded pictures: an `<img>`/canvas/video frame stretched into its box and a
//! background image tiled over its area, both sampled from straight-alpha RGBA8 pixels.

use super::{pixel_bounds, scale, Px, Raster, RgbaFramebuffer};
use makepad_web_types::{BorderRadii, ImageHandle, Point, Rect, Size};

impl RgbaFramebuffer {
    /// The premultiplied colour at `u` of the picture stretched over `tile`, bilinear between the
    /// four nearest pixel centres (clamped at the picture's edges), or the pixel `u` falls in when
    /// `nearest` (`image-rendering: pixelated | crisp-edges`).
    pub(super) fn sample_tile(&self, u: Point, tile: Rect, nearest: bool) -> Px {
        if nearest {
            let axis = |u: f32, size: f32, pixels: u32| ((u / size * pixels as f32).floor().max(0.0) as usize).min(pixels as usize - 1);
            let (x, y) = (axis(u.x, tile.width, self.width), axis(u.y, tile.height, self.height));
            let at = |k: usize| self.rgba[(y * self.width as usize + x) * 4 + k] as f32 / 255.0;
            let a = at(3);
            return [at(0) * a, at(1) * a, at(2) * a, a];
        }
        let axis = |u: f32, size: f32, pixels: u32| {
            let s = (u / size * pixels as f32 - 0.5).clamp(0.0, (pixels - 1) as f32);
            (s as usize, (s.ceil() as usize).min(pixels as usize - 1), s.fract())
        };
        let (x0, x1, fx) = axis(u.x, tile.width, self.width);
        let (y0, y1, fy) = axis(u.y, tile.height, self.height);
        let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let row = |y: usize, k: usize| {
            let at = |x: usize| self.rgba[(y * self.width as usize + x) * 4 + k] as f32;
            mix(at(x0), at(x1), fx)
        };
        let c: Px = std::array::from_fn(|k| mix(row(y0, k), row(y1, k), fy) / 255.0);
        [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]]
    }
}

impl Raster<'_> {
    pub(super) fn picture(&mut self, rect: Rect, fb: Option<&RgbaFramebuffer>) {
        self.rounded_picture(rect, BorderRadii::ZERO, fb)
    }

    pub(super) fn rounded_picture(&mut self, rect: Rect, radii: BorderRadii, fb: Option<&RgbaFramebuffer>) {
        let Some(fb) = fb else { return };
        let Some(sp) = self.space() else { return };
        if fb.width == 0 || fb.height == 0 || rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let rect = sp.snapped_local(rect);
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let nearest = self.pixelated;
        self.blit(pixel_bounds(sp.device_rect(rect), 1.0), &|x, y| {
            let cov = sp.coverage(rect, radii, x, y);
            if cov <= 0.0 {
                return [0.0; 4];
            }
            let p = sp.local(x, y);
            let u = Point::new(p.x - rect.x, p.y - rect.y);
            scale(fb.sample_tile(u, rect, nearest), cov)
        });
    }

    /// A background image tiled over `rect` (clipped by `radii`), each tile `tile` sized.
    pub(super) fn fill_image(&mut self, rect: Rect, radii: BorderRadii, tile: Rect, pitch: Size, id: ImageHandle) {
        if let Some(fb) = self.res.images.get(&id).filter(|fb| fb.width > 0 && fb.height > 0 && !fb.rgba.is_empty()) {
            let nearest = self.pixelated;
            self.fill_tiled(rect, radii, tile, pitch, |u, size| fb.sample_tile(u, Rect::new(0.0, 0.0, size.width, size.height), nearest));
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{rasterize_display_list, RgbaFramebuffer, SoftwareResources};
    use makepad_web_types::{Color, DisplayItem, DisplayList, ImageHandle, Rect, Size};

    /// `image-rendering: pixelated` draws each picture pixel as a hard-edged block and is reset
    /// after the picture, so the next one is smooth again.
    #[test]
    fn image_rendering_pixelated_uses_nearest_neighbor_sampling() {
        let image = ImageHandle(1);
        let mut res = SoftwareResources::default();
        res.images.insert(image, RgbaFramebuffer { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 0, 255, 255] });
        let draw = |y: f32| DisplayItem::DrawImage { rect: Rect::new(0.0, y, 8.0, 1.0), image };
        let fb = rasterize_display_list(&DisplayList {
            viewport: Size::new(8.0, 2.0), background: Color::WHITE, content_size: Size::ZERO,
            items: vec![DisplayItem::SetImageRendering { pixelated: true }, draw(0.0), DisplayItem::SetImageRendering { pixelated: false }, draw(1.0)],
            ..Default::default()
        }, &res);
        let row = |y| (0..8).map(|x| fb.pixel(x, y)).collect::<Vec<_>>();
        let (red, blue) = (Color::rgb(255, 0, 0), Color::rgb(0, 0, 255));
        assert_eq!(row(0), [red, red, red, red, blue, blue, blue, blue], "nearest neighbour: two hard-edged blocks");
        let smooth = row(1);
        assert_eq!((smooth[0], smooth[7]), (red, blue), "smooth sampling clamps at the edges");
        assert!(smooth[3] != red && smooth[3] != blue && smooth[4] != red && smooth[4] != blue, "and blends in between: {smooth:?}");
    }
}
