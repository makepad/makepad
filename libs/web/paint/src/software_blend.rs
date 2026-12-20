//! Compositing groups and `mix-blend-mode` in the software rasterizer (Compositing and
//! Blending 1 §9 and §10).
//!
//! A group that blends, or that isolates, is drawn into a layer of its own. Closing it puts
//! the layer onto the one under it: for each pixel the group's colour is mixed with the
//! blend of backdrop and source by the backdrop's alpha, then composited source-over.
//! Cost: one layer of the group's visible extent and one pass over it.

use super::{intersect, Frame, Layer, Px, Raster, MAX_STATE_DEPTH};
use makepad_web_types::BlendMode;

fn lum([r, g, b]: [f32; 3]) -> f32 {
    0.3 * r + 0.59 * g + 0.11 * b
}

fn clip_color(c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let (n, x) = (c[0].min(c[1]).min(c[2]), c[0].max(c[1]).max(c[2]));
    c.map(|v| {
        let v = if n < 0.0 { l + (v - l) * l / (l - n) } else { v };
        if x > 1.0 { l + (v - l) * (1.0 - l) / (x - l) } else { v }
    })
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color(c.map(|v| v + d))
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

/// `c` with its largest component at `s`, its smallest at zero and the middle one in proportion.
fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let (n, x) = (c[0].min(c[1]).min(c[2]), c[0].max(c[1]).max(c[2]));
    if x <= n {
        return [0.0; 3];
    }
    c.map(|v| (v - n) * s / (x - n))
}

/// The blend of backdrop `cb` and source `cs`, as colours with components in `0..=1`.
pub fn blend(mode: BlendMode, cb: [f32; 3], cs: [f32; 3]) -> [f32; 3] {
    use BlendMode::*;
    let multiply = |b: f32, s: f32| b * s;
    let screen = |b: f32, s: f32| b + s - b * s;
    let hard_light = |b: f32, s: f32| if s <= 0.5 { multiply(b, 2.0 * s) } else { screen(b, 2.0 * s - 1.0) };
    let each = |f: &dyn Fn(f32, f32) -> f32| [f(cb[0], cs[0]), f(cb[1], cs[1]), f(cb[2], cs[2])];
    match mode {
        Normal => cs,
        Multiply => each(&multiply),
        Screen => each(&screen),
        Overlay => each(&|b, s| hard_light(s, b)),
        Darken => each(&f32::min),
        Lighten => each(&f32::max),
        ColorDodge => each(&|b, s| if b == 0.0 { 0.0 } else if s >= 1.0 { 1.0 } else { (b / (1.0 - s)).min(1.0) }),
        ColorBurn => each(&|b, s| if b >= 1.0 { 1.0 } else if s <= 0.0 { 0.0 } else { 1.0 - ((1.0 - b) / s).min(1.0) }),
        HardLight => each(&hard_light),
        SoftLight => each(&|b, s| {
            if s <= 0.5 {
                return b - (1.0 - 2.0 * s) * b * (1.0 - b);
            }
            let d = if b <= 0.25 { ((16.0 * b - 12.0) * b + 4.0) * b } else { b.sqrt() };
            b + (2.0 * s - 1.0) * (d - b)
        }),
        Difference => each(&|b, s| (b - s).abs()),
        Exclusion => each(&|b, s| b + s - 2.0 * b * s),
        Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        Color => set_lum(cs, lum(cb)),
        Luminosity => set_lum(cb, lum(cs)),
    }
}

/// Premultiplied source `s` over premultiplied backdrop `b`, blended by `mode`.
fn composite(mode: BlendMode, b: Px, s: Px) -> Px {
    let k = 1.0 - s[3];
    if mode == BlendMode::Normal || b[3] <= 0.0 {
        return [s[0] + b[0] * k, s[1] + b[1] * k, s[2] + b[2] * k, s[3] + b[3] * k];
    }
    let cs = [s[0] / s[3], s[1] / s[3], s[2] / s[3]];
    let mixed = blend(mode, [b[0] / b[3], b[1] / b[3], b[2] / b[3]], cs);
    let channel = |i: usize| s[3] * ((1.0 - b[3]) * cs[i] + b[3] * mixed[i].clamp(0.0, 1.0)) + b[i] * k;
    [channel(0), channel(1), channel(2), s[3] + b[3] * k]
}

impl Raster<'_> {
    pub(super) fn push_group(&mut self, blend: BlendMode, backdrop_root: bool) {
        let within_cap = self.frames.len() < MAX_STATE_DEPTH;
        let layered = backdrop_root && self.hidden == 0 && within_cap;
        let backdrop_host = !backdrop_root && self.hidden == 0 && within_cap;
        if backdrop_host {
            // A host inside an unread one (a shape clip's inside an opacity's) reads what that
            // one would have read, not the still empty layer between them.
            let outer = self.backdrop_hosts.last_mut().and_then(Option::take);
            self.backdrop_hosts.push(Some(outer.unwrap_or(self.layers.len() - 1)));
        }
        if layered {
            let parent = self.layers.last().expect("base layer");
            let mut layer = Layer::new(intersect(parent.bounds, self.clip.bounds), [0.0; 4], 1.0);
            layer.domain = intersect(parent.domain, self.clip.bounds);
            self.layers.push(layer);
        }
        self.push(Frame::Group { layered, blend, backdrop_host });
    }

    /// Puts the group's layer onto the one under it.
    pub(super) fn blend_top(&mut self, mode: BlendMode) {
        let top = self.layers.pop().expect("group layer");
        let parent = self.layers.last_mut().expect("base layer");
        let [x0, y0, x1, y1] = parent.include(top.bounds);
        for y in y0..y1 {
            for x in x0..x1 {
                let src = top.px[top.index(x, y)];
                if src[3] > 0.0 {
                    let at = parent.index(x, y);
                    parent.px[at] = composite(mode, parent.px[at], src);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rasterize_display_list;
    use makepad_web_types::{BorderRadii, Color, DisplayItem, DisplayList, Rect, Size};

    #[test]
    fn blend_formulas_match_compositing_1() {
        let gray = |mode, b: f32, s: f32| blend(mode, [b; 3], [s; 3])[0];
        let close = |a: f32, b: f32| (a - b).abs() < 1e-6;
        use BlendMode::*;
        assert!(close(gray(Multiply, 0.5, 0.5), 0.25) && close(gray(Screen, 0.5, 0.5), 0.75));
        assert!(close(gray(ColorDodge, 0.5, 0.5), 1.0) && close(gray(ColorDodge, 0.0, 1.0), 0.0) && close(gray(ColorDodge, 0.25, 0.5), 0.5));
        assert!(close(gray(ColorBurn, 0.5, 0.5), 0.0) && close(gray(ColorBurn, 1.0, 0.0), 1.0) && close(gray(ColorBurn, 0.75, 0.5), 0.5));
        assert!(close(gray(Overlay, 0.25, 0.5), 0.25) && close(gray(Overlay, 0.75, 0.5), 0.75) && close(gray(HardLight, 0.5, 0.25), 0.25));
        assert!(close(gray(Difference, 0.75, 0.25), 0.5) && close(gray(Exclusion, 0.5, 0.5), 0.5));
        assert!(close(gray(Darken, 0.2, 0.6), 0.2) && close(gray(Lighten, 0.2, 0.6), 0.6) && close(gray(Normal, 0.2, 0.6), 0.6));
        assert!(close(gray(SoftLight, 0.5, 0.5), 0.5) && close(gray(SoftLight, 0.16, 0.75), 0.16 + 0.5 * (((16.0 * 0.16 - 12.0) * 0.16 + 4.0) * 0.16 - 0.16))
            && close(gray(SoftLight, 0.64, 0.75), 0.64 + 0.5 * (0.8 - 0.64)) && close(gray(SoftLight, 0.5, 0.25), 0.375));
        // The non-separable modes exchange hue, saturation and luminosity (§10.2).
        let (red, gray_half) = ([1.0, 0.0, 0.0], [0.5; 3]);
        let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(a, b)| close(*a, b));
        assert!(near(blend(Luminosity, red, gray_half), [1.0, 0.2857143, 0.2857143]), "red lifted to a luminosity of one half");
        assert!(near(blend(Color, gray_half, red), [1.0, 0.2857143, 0.2857143]), "the same: red's colour at the luminosity of the gray");
        assert!(near(blend(Saturation, red, gray_half), [0.3; 3]), "red without saturation is its luminosity");
        // Blue at red's luminosity of 0.3 overshoots to 1.19 and is clipped back around that luminosity.
        let clipped = 0.3 - 0.11 * 0.7 / 0.89;
        assert!(near(blend(Hue, red, [0.0, 0.0, 1.0]), [clipped, clipped, 1.0]) && near(blend(Hue, gray_half, red), gray_half));
        for mode in BlendMode::ALL {
            let out = blend(mode, [0.2, 0.9, 0.4], [0.7, 0.1, 1.0]);
            assert!(out.iter().all(|v| (0.0..=1.0).contains(v)), "{mode:?} stays in range: {out:?}");
        }
    }

    #[test]
    fn isolated_group_bounds_the_backdrop() {
        let fill = |x: f32, color| DisplayItem::FillRect { rect: Rect::new(x, 0., 1., 1.), color, radii: BorderRadii::ZERO };
        let row = |items: Vec<DisplayItem>| {
            let list = DisplayList { viewport: Size::new(3., 1.), content_size: Size::new(3., 1.), background: Color::rgb(0, 0, 255), items, ..Default::default() };
            let fb = rasterize_display_list(&list, &Default::default());
            [fb.pixel(0, 0), fb.pixel(1, 0), fb.pixel(2, 0)]
        };
        let blended = |color| vec![DisplayItem::PushGroup { blend: BlendMode::Multiply, isolate: true }, fill(0., color), fill(1., color), DisplayItem::PopGroup];
        let (yellow, half) = (Color::rgb(255, 255, 0), Color::rgba(255, 255, 0, 128));
        // On the page the group multiplies with what is under it: blue, and a white box at x 1.
        let mut items = vec![fill(1., Color::WHITE)];
        items.extend(blended(yellow));
        assert_eq!(row(items), [Color::BLACK, yellow, Color::rgb(0, 0, 255)]);
        // Inside an isolated group it sees only that group: nothing at x 0, the white box at x 1.
        let mut items = vec![DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: true }, fill(1., Color::WHITE)];
        items.extend(blended(yellow));
        items.push(DisplayItem::PopGroup);
        assert_eq!(row(items), [yellow, yellow, Color::rgb(0, 0, 255)], "with no backdrop the source shows as it is");
        // A half transparent source: (1 - 0.5) * backdrop + 0.5 * multiply.
        assert_eq!(row(blended(half))[0], Color::rgb(0, 0, 127));
        // A group that neither blends nor isolates takes no layer and changes nothing.
        let plain = vec![DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: false }, fill(0., half), DisplayItem::PopGroup];
        assert_eq!(row(plain), row(vec![fill(0., half)]));
        assert_eq!(row(vec![fill(0., yellow), DisplayItem::PopGroup]), row(vec![fill(0., yellow)]), "a stray pop is ignored");
    }
}
