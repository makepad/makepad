//! Draw calls across text. Paint order is list order, and a draw of another kind than the last
//! starts a draw call. A box drawn after text can still join the box call before that text when
//! no pixel it covers is one the text drawn since covers: blending the two in the other order
//! then changes no pixel. So a run of underlined links, or cards that follow their text, keeps
//! one box call and one text call instead of a pair of calls per switch.
//!
//! What a draw covers is read from the quads it hands the GPU: a box's quad through its
//! transform (see [`crate::draw_web_box::DrawWebBox::probe`]), and each glyph's quad as
//! `DrawText` wrote it into the open batch, through the run's axes about its anchor as
//! `DrawWebText`'s vertex shader places it. An upright vector glyph grows past its quad by up
//! to its antialiasing pad in device pixels, which the margin covers in a pass that draws the
//! list at its own scale. Turned or skewed text, and draws in a 3D plane, keep list order.
#![forbid(unsafe_code)]

use crate::wt;
use makepad_widgets::*;

/// How many of the latest text footprints are kept one by one; older ones are kept as their
/// union, which only ever keeps more boxes in order.
const RECENT: usize = 16;

/// The text drawn since the open box call before the text call: where it covers pixels, in the
/// pass's layout pixels.
pub(crate) struct InkGuard {
    recent: [wt::Rect; RECENT],
    len: usize,
    next: usize,
    older: Option<wt::Rect>,
    /// A footprint was not finite: nothing joins the box call any more.
    full: bool,
    /// Layout pixels a box and a glyph quad must stay apart by.
    margin: f32,
}

impl InkGuard {
    /// `aa_pad_px` is the text shader's antialiasing pad in device pixels, at least one of which
    /// an upright vector glyph grows by past its quad. The margin takes √2 of it and two more
    /// device pixels, for rounding.
    pub(crate) fn new(dpi: f32, aa_pad_px: f32) -> Self {
        let px = aa_pad_px.max(1.) * std::f32::consts::SQRT_2 + 2.;
        let dpi = if dpi.is_finite() && dpi > 0. { dpi } else { 1. };
        Self { recent: [wt::Rect::ZERO; RECENT], len: 0, next: 0, older: None, full: false, margin: px / dpi }
    }

    pub(crate) fn add(&mut self, ink: Option<wt::Rect>) {
        let Some(ink) = ink else { return };
        if !finite(ink) {
            self.full = true;
            return;
        }
        if self.len == RECENT {
            let old = self.recent[self.next];
            self.older = Some(self.older.map_or(old, |o| union(o, old)));
        } else {
            self.len += 1;
        }
        self.recent[self.next] = ink;
        self.next = (self.next + 1) % RECENT;
    }

    /// True when a draw covering `ink` (`None`: nothing) touches no pixel the text covers.
    pub(crate) fn clear_of(&self, ink: Option<wt::Rect>) -> bool {
        let Some(ink) = ink else { return true };
        if self.full || !finite(ink) {
            return false;
        }
        let m = self.margin;
        let ink = wt::Rect::new(ink.x - m, ink.y - m, ink.width + 2. * m, ink.height + 2. * m);
        self.older.is_none_or(|o| apart(o, ink)) && self.recent[..self.len].iter().all(|&r| apart(r, ink))
    }
}

/// A footprint that could be anywhere: it keeps every later box in order.
pub(crate) const UNKNOWN: wt::Rect = wt::Rect::new(f32::NAN, f32::NAN, f32::NAN, f32::NAN);

pub(crate) fn finite(r: wt::Rect) -> bool {
    r.x.is_finite() && r.y.is_finite() && r.width.is_finite() && r.height.is_finite()
}

fn apart(a: wt::Rect, b: wt::Rect) -> bool {
    a.right() < b.x || b.right() < a.x || a.bottom() < b.y || b.bottom() < a.y
}

/// The bounds of both; [`UNKNOWN`] when either is not finite.
pub(crate) fn union(a: wt::Rect, b: wt::Rect) -> wt::Rect {
    if !finite(a) || !finite(b) {
        return UNKNOWN;
    }
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    wt::Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

/// Where a glyph's quad sits in the text shader's instances.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GlyphSlots {
    stride: usize,
    pos: usize,
    size: usize,
    run_offset: usize,
}

impl GlyphSlots {
    pub(crate) fn of(cx: &Cx, vars: &DrawVars) -> Option<Self> {
        let inputs = &cx.draw_shaders[vars.draw_shader_id?.index].mapping.instances;
        let at = |id| inputs.find(id).filter(|i| i.slots == 2 && i.offset + 2 <= inputs.total_slots).map(|i| i.offset);
        Some(Self { stride: inputs.total_slots, pos: at(live_id!(rect_pos))?, size: at(live_id!(rect_size))?,
            run_offset: at(live_id!(run_offset))? })
    }

    /// Parent alignment moves `rect_pos` after drawing. Preserve each glyph's position in
    /// the run so its transform and overflow clip are independent of that translation.
    pub(crate) fn set_run_offsets(self, instances: &mut [f32], anchor: Vec2f) {
        for glyph in instances.chunks_exact_mut(self.stride) {
            glyph[self.run_offset] = glyph[self.pos] - anchor.x;
            glyph[self.run_offset + 1] = glyph[self.pos + 1] - anchor.y;
        }
    }

    /// The bounds of the glyph quads in `instances`, placed by `axes` (a, b, c, d) about
    /// `anchor`: `axes * (p - anchor) + anchor`. `None` when there is no glyph; not finite
    /// when the instances are not whole.
    pub(crate) fn ink(self, instances: &[f32], axes: Vec4f, anchor: Vec2f) -> Option<wt::Rect> {
        if instances.is_empty() {
            return None;
        }
        if self.stride == 0 || instances.len() % self.stride != 0 {
            return Some(UNKNOWN);
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for glyph in instances.chunks_exact(self.stride) {
            let (x, y, w, h) = (glyph[self.pos], glyph[self.pos + 1], glyph[self.size], glyph[self.size + 1]);
            // NaN reaches the bounds instead of being skipped by `min`/`max`.
            if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) {
                return Some(UNKNOWN);
            }
            (x0, y0, x1, y1) = (x0.min(x.min(x + w)), y0.min(y.min(y + h)), x1.max(x.max(x + w)), y1.max(y.max(y + h)));
        }
        let place = |px: f32, py: f32| {
            let (qx, qy) = (px - anchor.x, py - anchor.y);
            (axes.x * qx + axes.z * qy + anchor.x, axes.y * qx + axes.w * qy + anchor.y)
        };
        let corners = [place(x0, y0), place(x1, y0), place(x0, y1), place(x1, y1)];
        let (mut a, mut b) = (corners[0], corners[0]);
        for (x, y) in corners {
            a = (a.0.min(x), a.1.min(y));
            b = (b.0.max(x), b.1.max(y));
        }
        Some(wt::Rect::new(a.0, a.1, b.0 - a.0, b.1 - a.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_keeps_apart_only_what_no_footprint_touches() {
        let mut guard = InkGuard::new(1., 1.);
        let margin = std::f32::consts::SQRT_2 + 2.;
        assert!(guard.clear_of(Some(wt::Rect::new(0., 0., 10., 10.))), "no text yet");
        guard.add(Some(wt::Rect::new(0., 0., 100., 20.)));
        assert!(!guard.clear_of(Some(wt::Rect::new(50., 10., 10., 1.))), "a box over the glyphs");
        assert!(!guard.clear_of(Some(wt::Rect::new(0., 20. + margin - 0.01, 10., 1.))), "a box inside the margin");
        assert!(guard.clear_of(Some(wt::Rect::new(0., 20. + margin + 0.01, 10., 1.))), "a box past the margin");
        assert!(guard.clear_of(None), "a draw of nothing");
        // Older footprints fold into their union, which still keeps boxes in order.
        for i in 0..RECENT {
            guard.add(Some(wt::Rect::new(0., 100. + i as f32 * 30., 10., 10.)));
        }
        assert_eq!(guard.older, Some(wt::Rect::new(0., 0., 100., 20.)));
        assert!(!guard.clear_of(Some(wt::Rect::new(60., 5., 5., 5.))));
        guard.add(Some(wt::Rect::new(500., 500., 1., 1.)));
        assert!(!guard.clear_of(Some(wt::Rect::new(1., 99., 1., 1.))), "the first recent one folded in too");
        guard.add(Some(wt::Rect::new(f32::NAN, 0., 1., 1.)));
        assert!(!guard.clear_of(Some(wt::Rect::new(-500., -500., 1., 1.))), "a footprint that is not finite covers everything");
        assert!(!InkGuard::new(1., 1.).clear_of(Some(wt::Rect::new(f32::INFINITY, 0., 1., 1.))));
    }

    #[test]
    fn glyph_ink_places_quads_like_the_text_vertex_shader() {
        let slots = GlyphSlots { stride: 7, pos: 1, size: 3, run_offset: 5 };
        let mut glyphs = [0., 10., 20., 4., 8., 0., 0., /**/ 0., 16., 18., 5., 12., 0., 0.];
        slots.set_run_offsets(&mut glyphs, vec2(10., 20.));
        assert_eq!(&glyphs[5..7], &[0., 0.]);
        assert_eq!(&glyphs[12..], &[6., -2.]);
        let upright = slots.ink(&glyphs, vec4(1., 0., 0., 1.), vec2(10., 20.)).unwrap();
        assert_eq!(upright, wt::Rect::new(10., 18., 11., 12.));
        // A quarter turn about the anchor: (x, y) -> (anchor.x - (y - anchor.y), anchor.y + (x - anchor.x)).
        let turned = slots.ink(&glyphs, vec4(0., 1., -1., 0.), vec2(10., 20.)).unwrap();
        assert_eq!(turned, wt::Rect::new(0., 20., 12., 11.));
        assert_eq!(slots.ink(&[], vec4(1., 0., 0., 1.), vec2(0., 0.)), None);
        assert!(!finite(slots.ink(&glyphs[..5], vec4(1., 0., 0., 1.), vec2(0., 0.)).unwrap()), "a torn instance");
        let mut nan = glyphs;
        nan[3] = f32::NAN;
        assert!(!finite(slots.ink(&nan, vec4(1., 0., 0., 1.), vec2(0., 0.)).unwrap()));
    }
}
