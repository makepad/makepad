//! Masked groups in the software rasterizer (CSS Masking 1 §6).
//!
//! `PushMask` opens a layer for the content. `MaskSource` sets it aside and opens a second layer
//! of the same extent, which the mask is drawn into. `PopMask` scales each content pixel by the
//! mask's coverage there and draws the result where the group sits. Cost: two layers of the
//! group's visible extent and one pass over it.

use super::{intersect, pixel_bounds, scale, Clip, Frame, Kind, Layer, Raster};
use makepad_web_types::{Rect, MASK_LUMINANCE};

impl Raster<'_> {
    pub(super) fn push_mask(&mut self, bounds: Rect) {
        if self.saturated(Kind::Mask) {
            return;
        }
        let visible = intersect(self.clip.bounds, self.layers.last().unwrap().domain);
        let domain = self.space().filter(|_| self.hidden == 0)
            .map_or([0; 4], |sp| intersect(visible, pixel_bounds(sp.device_rect(bounds), 0.0)));
        let outer_clip = self.open_layer(domain);
        self.push(Frame::Mask { outer_clip, content: None, luminance: false });
    }

    /// Ends the content of the innermost open mask and starts its source. Ignored anywhere else.
    pub(super) fn mask_source(&mut self, luminance: bool) {
        match self.frames.last_mut() {
            Some(Frame::Mask { content: content @ None, luminance: mode, .. }) => {
                let layer = self.layers.pop().expect("mask content layer");
                let domain = layer.domain;
                (*content, *mode) = (Some(layer), luminance);
                self.open_layer(domain);
            }
            // Past the depth cap the mask has no layers: its source must not show as content.
            Some(frame @ Frame::Ignored(Kind::Mask)) => {
                *frame = Frame::MaskHidden;
                self.hidden += 1;
            }
            _ => {}
        }
    }

    pub(super) fn finish_mask(&mut self, outer_clip: Clip, content: Option<Layer>, luminance: bool) {
        let top = self.layers.pop().expect("mask layer");
        self.clip = outer_clip;
        // Without a source the group is drawn as it is.
        let Some(content) = content else {
            return self.blit(top.bounds, &|x, y| top.px[top.index(x.floor() as i32, y.floor() as i32)]);
        };
        let [r, g, b] = MASK_LUMINANCE;
        self.blit(content.bounds, &|x, y| {
            let (x, y) = (x.floor() as i32, y.floor() as i32);
            let m = top.pixel(x, y);
            let coverage = if luminance { r * m[0] + g * m[1] + b * m[2] } else { m[3] };
            scale(content.px[content.index(x, y)], coverage.clamp(0.0, 1.0))
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::rasterize_display_list;
    use makepad_web_types::{BorderRadii, Color, DisplayItem, DisplayList, FillGradientData, GradientFill, GradientKind, GradientStop, Rect, Size};

    fn fill(rect: Rect, color: Color) -> DisplayItem {
        DisplayItem::FillRect { rect, color, radii: BorderRadii::ZERO }
    }

    fn row(items: Vec<DisplayItem>) -> Vec<u8> {
        let list = DisplayList { viewport: Size::new(4., 1.), content_size: Size::new(4., 1.), background: Color::BLACK, items, ..Default::default() };
        let fb = rasterize_display_list(&list, &Default::default());
        (0..4).map(|x| fb.pixel(x, 0).r).collect()
    }

    #[test]
    fn alpha_and_luminance_masks_scale_the_group() {
        let view = Rect::new(0., 0., 4., 1.);
        let fade = |from: Color, to: Color| DisplayItem::from(FillGradientData { rect: view, radii: BorderRadii::ZERO, tile: view, pitch: Size::ZERO,
            fill: GradientFill { kind: GradientKind::Linear { angle_deg: 90. }, repeating: false,
                stops: vec![GradientStop { offset: 0., color: from }, GradientStop { offset: 1., color: to }] } });
        let masked = |luminance, source: Vec<DisplayItem>| {
            let mut items = vec![DisplayItem::PushMask { bounds: view }, fill(view, Color::WHITE), DisplayItem::MaskSource { luminance }];
            items.extend(source);
            items.push(DisplayItem::PopMask);
            row(items)
        };
        // White under a mask that fades from opaque to clear: the pixel centres are at 1/8, 3/8, ...
        assert_eq!(masked(false, vec![fade(Color::BLACK, Color::TRANSPARENT)]), [223, 159, 96, 32], "alpha: the colour of the mask is not read");
        assert_eq!(masked(true, vec![fade(Color::WHITE, Color::BLACK)]), [223, 159, 96, 32], "luminance: white shows, black hides");
        assert_eq!(masked(true, vec![fill(view, Color::rgb(255, 0, 0))]), [54; 4], "red weighs 0.2125");
        assert_eq!(masked(true, vec![fill(view, Color::rgba(255, 255, 255, 128))]), [128; 4], "luminance counts the mask's alpha");
        assert_eq!(masked(false, vec![]), [0; 4], "an empty mask hides the group");
        assert_eq!(masked(false, vec![fill(Rect::new(1., 0., 2., 1.), Color::BLACK)]), [0, 255, 255, 0]);
        // Two layers drawn in turn add up; a masked group as the source intersects them.
        let half = Color::rgba(0, 0, 0, 128);
        assert_eq!(masked(false, vec![fill(view, half), fill(Rect::new(0., 0., 2., 1.), half)]), [192, 192, 128, 128]);
        let both = vec![DisplayItem::PushMask { bounds: view }, fill(Rect::new(0., 0., 3., 1.), Color::BLACK),
            DisplayItem::MaskSource { luminance: false }, fill(Rect::new(1., 0., 3., 1.), Color::BLACK), DisplayItem::PopMask];
        assert_eq!(masked(false, both), [0, 255, 255, 0]);
        // The group is cut at its bounds, and without a source it is drawn unmasked.
        let narrow = Rect::new(0., 0., 2., 1.);
        assert_eq!(row(vec![DisplayItem::PushMask { bounds: narrow }, fill(view, Color::WHITE), DisplayItem::MaskSource { luminance: false },
            fill(view, Color::BLACK), DisplayItem::PopMask]), [255, 255, 0, 0]);
        assert_eq!(row(vec![DisplayItem::PushMask { bounds: view }, fill(view, Color::WHITE), DisplayItem::PopMask]), [255; 4]);
        assert_eq!(row(vec![fill(view, Color::WHITE), DisplayItem::MaskSource { luminance: false }, DisplayItem::PopMask]), [255; 4],
            "a source or a pop without a mask is ignored");
    }
}
