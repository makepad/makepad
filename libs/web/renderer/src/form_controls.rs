use super::draw_web_box::{premultiplied, RoundedClip};
use super::image_store::WebResourceStore;
use super::paint_plan::{intersect, is_empty};
use super::painter::{Affine, DisplayListPainter, DrawKind, ItemColors};
use super::wt;
use makepad_widgets::Cx2d;
use std::borrow::Cow;

const CONTROL_FACE: wt::Color = wt::Color::rgb(0xef, 0xef, 0xef);
const CONTROL_FACE_PRESSED: wt::Color = wt::Color::rgb(0xd8, 0xd8, 0xd8);
const CONTROL_FIELD: wt::Color = wt::Color::WHITE;
const CONTROL_EDGE: wt::Color = wt::Color::rgb(0x76, 0x76, 0x76);
const CONTROL_ACCENT: wt::Color = wt::Color::rgb(0x1a, 0x73, 0xe8);
const CONTROL_TEXT: wt::Color = wt::Color::rgb(0x11, 0x11, 0x11);
const CONTROL_PLACEHOLDER: wt::Color = wt::Color::rgb(0x75, 0x75, 0x75);

/// How a control is drawn beyond its kind: the `face`, `accent` and `ink` of its display item.
#[derive(Clone, Copy)]
pub(crate) struct ControlLook {
    pub face: bool,
    pub accent: Option<wt::Color>,
    pub ink: wt::Color,
}

impl DisplayListPainter {
    /// Place the label within its control's local box and carry its overflow clip through the transform.
    #[allow(clippy::too_many_arguments)]
    fn draw_control_text(&mut self, cx: &mut Cx2d, res: &WebResourceStore, xf: Affine, rect: wt::Rect, align: f32,
        scroll_x: f32, font: &wt::FontSpec, color: wt::Color, ink: ItemColors<'_>, text: &str, clip: Option<RoundedClip>) {
        if text.is_empty() || is_empty(rect) { return; }
        let laidout = self.fonts.layout_with(cx, font, text, res);
        let Some(row) = laidout.rows.first() else { return };
        let left = rect.x + ((rect.width - row.width_without_hanging_in_lpxs()) * align).max(0.0) - scroll_x;
        let top = rect.y + (rect.height - row.ascender_in_lpxs + row.descender_in_lpxs) * 0.5;
        self.text_at(cx, res, xf, wt::Point::new(left, top), font, color, ink, text, Some(rect), clip);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_form_control(&mut self, cx: &mut Cx2d, res: &WebResourceStore, xf: Affine, rect: wt::Rect, kind: &wt::FormControlKind, font_size: f32, look: ControlLook, ink: ItemColors<'_>, clip: Option<RoundedClip>) {
        // Without its face a control is its CSS box: a text control still shows its text, in the element's colour.
        let text_kind = matches!(kind, wt::FormControlKind::Button { .. } | wt::FormControlKind::TextInput { .. } | wt::FormControlKind::Select { .. });
        if !look.face && !text_kind { return; }
        let (accent, text) = (look.accent.unwrap_or(CONTROL_ACCENT), if look.face { CONTROL_TEXT } else { look.ink });
        let font = wt::FontSpec { size_px: if font_size.is_finite() && font_size > 0.0 { font_size } else { 13.333 }, ..wt::FontSpec::default() };
        let edge = |w: f32| wt::EdgeSizes::all(w);
        let solid = [wt::BorderStyle::Solid; 4];
        let face = |color| ink.premul(color);
        let centre_y = rect.y + rect.height * 0.5;
        let pad = 6.0;
        self.begin(cx, DrawKind::Box);
        match kind {
            wt::FormControlKind::Button { label, pressed } => {
                let radii = wt::BorderRadii::all(3.0);
                let fill = if *pressed { CONTROL_FACE_PRESSED } else { CONTROL_FACE };
                if look.face {
                    self.draw_box.draw_fill(cx, xf, rect, radii, face(fill), clip);
                    self.draw_box.draw_border(cx, xf, rect, radii, edge(1.0), [face(CONTROL_EDGE); 4], solid, clip);
                }
                self.draw_control_text(cx, res, xf, rect, 0.5, 0.0, &font, text, ink, label, clip);
            }
            wt::FormControlKind::TextInput { value, placeholder, password, focused, caret } => {
                let radii = wt::BorderRadii::all(2.0);
                let (edge_width, edge_color) = if *focused { (2.0, accent) } else { (1.0, CONTROL_EDGE) };
                if look.face {
                    self.draw_box.draw_fill(cx, xf, rect, radii, face(CONTROL_FIELD), clip);
                    self.draw_box.draw_border(cx, xf, rect, radii, edge(edge_width), [face(edge_color); 4], solid, clip);
                }
                let shown: Cow<'_, str> = if *password {
                    Cow::Owned("\u{2022}".repeat(value.chars().count()))
                } else {
                    Cow::Borrowed(value.as_str())
                };
                let inner = wt::Rect { x: rect.x + pad, y: rect.y, width: (rect.width - pad * 2.0).max(0.0), height: rect.height };
                let (caret_x, scroll_x) = if *focused {
                    // `caret` counts characters of the value.
                    let byte_end = shown.char_indices().nth(*caret).map_or(shown.len(), |(i, _)| i);
                    let before = &shown[..byte_end];
                    let cx_pos = if before.is_empty() { 0.0 } else { self.fonts.width_with(cx, &font, before, Some(res)) };
                    (cx_pos, (cx_pos + 1.0 - inner.width).max(0.0))
                } else {
                    (0.0, 0.0)
                };
                if shown.is_empty() {
                    self.draw_control_text(cx, res, xf, inner, 0.0, 0.0, &font, CONTROL_PLACEHOLDER, ink, placeholder, clip);
                } else {
                    self.draw_control_text(cx, res, xf, inner, 0.0, scroll_x, &font, text, ink, &shown, clip);
                }
                if *focused {
                    let height = (font.size_px * 1.2).min(rect.height);
                    let caret_rect = wt::Rect { x: inner.x + caret_x - scroll_x, y: centre_y - height * 0.5, width: 1.0, height };
                    self.begin(cx, DrawKind::Box);
                    let caret_rect = intersect(caret_rect, inner);
                    if !is_empty(caret_rect) {
                        self.draw_box.draw_fill(cx, xf, caret_rect, wt::BorderRadii::ZERO, face(text), clip);
                    }
                }
            }
            wt::FormControlKind::Checkbox { checked } | wt::FormControlKind::Radio { checked } => {
                let round = matches!(kind, wt::FormControlKind::Radio { .. });
                let side = rect.width.min(rect.height);
                let mark = wt::Rect { x: rect.x + (rect.width - side) * 0.5, y: rect.y + (rect.height - side) * 0.5, width: side, height: side };
                let radii = wt::BorderRadii::all(if round { side * 0.5 } else { 2.0 });
                let on = *checked;
                self.draw_box.draw_fill(cx, xf, mark, radii, face(if on && !round { accent } else { CONTROL_FIELD }), clip);
                self.draw_box.draw_border(cx, xf, mark, radii, edge(1.0), [face(if on { accent } else { CONTROL_EDGE }); 4], solid, clip);
                if on {
                    let inset = side * if round { 0.25 } else { 0.28 };
                    let dot = wt::Rect { x: mark.x + inset, y: mark.y + inset, width: side - inset * 2.0, height: side - inset * 2.0 };
                    let dot_radii = wt::BorderRadii::all(if round { dot.width * 0.5 } else { 1.0 });
                    self.draw_box.draw_fill(cx, xf, dot, dot_radii, face(if round { accent } else { CONTROL_FIELD }), clip);
                }
            }
            wt::FormControlKind::Range { value, focused, active } => {
                let radius = (rect.height * 0.5).clamp(6.0, 10.0).min(rect.width * 0.5);
                let track = wt::Rect::new(rect.x + radius, centre_y - 2.0, rect.width - 2.0 * radius, 4.0);
                let t = if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.5 };
                let fill = wt::Rect { width: track.width * t, ..track };
                let thumb_x = fill.right();
                if track.width > 0.0 {
                    self.draw_box.draw_fill(cx, xf, track, wt::BorderRadii::all(2.0), face(CONTROL_FACE_PRESSED), clip);
                    if fill.width > 0.0 {
                        self.draw_box.draw_fill(cx, xf, fill, wt::BorderRadii::all(2.0), face(accent), clip);
                    }
                }
                let thumb = wt::Rect::new(thumb_x - radius, centre_y - radius, radius * 2.0, radius * 2.0);
                self.draw_box.draw_fill(cx, xf, thumb, wt::BorderRadii::all(radius),
                    face(if *active { accent } else { CONTROL_FIELD }), clip);
                self.draw_box.draw_border(cx, xf, thumb, wt::BorderRadii::all(radius), edge(if *focused { 2.0 } else { 1.0 }),
                    [face(if *focused || *active { accent } else { CONTROL_EDGE }); 4], solid, clip);
            }
            wt::FormControlKind::Select { selected_label } => {
                let radii = wt::BorderRadii::all(3.0);
                if look.face {
                    self.draw_box.draw_fill(cx, xf, rect, radii, face(CONTROL_FIELD), clip);
                    self.draw_box.draw_border(cx, xf, rect, radii, edge(1.0), [face(CONTROL_EDGE); 4], solid, clip);
                }
                let arrow = 14.0;
                let inner = wt::Rect { x: rect.x + pad, y: rect.y, width: (rect.width - pad * 2.0 - arrow).max(0.0), height: rect.height };
                self.draw_control_text(cx, res, xf, inner, 0.0, 0.0, &font, text, ink, selected_label, clip);
                if !look.face { return; }
                // The arrow is a CSS triangle: a box that is all border, whose top side is inked
                // and whose left and right sides are clear, so the mitres cut it to a point.
                let half = 4.0;
                let tip = wt::Rect { x: rect.x + rect.width - pad - half * 2.0, y: centre_y - half * 0.5, width: half * 2.0, height: half };
                let clear = premultiplied(wt::Color::TRANSPARENT, 0.0);
                self.begin(cx, DrawKind::Box);
                self.draw_box.draw_border(
                    cx, xf,
                    tip,
                    wt::BorderRadii::ZERO,
                    wt::EdgeSizes { top: half, right: half, bottom: 0.0, left: half },
                    [face(CONTROL_TEXT), clear, clear, clear],
                    solid,
                    clip,
                );
            }
        }
    }
}
