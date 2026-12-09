#![forbid(unsafe_code)]

use crate::{WebView, WebViewAction};
use makepad_web_renderer::wt;
use makepad_web_runtime::DevToolsHighlightGeometry;
use makepad_widgets::*;

#[derive(Default)]
pub struct Picker {
    pub active: bool,
    pressed: Option<MouseButton>,
    /// The highlighted node: its tab, document (`nav_epoch`) and id.
    pub(crate) highlighted: Option<(crate::TabId, u64, u32)>,
    /// Its boxes as of the tab's frame revision, read outside the draw that shows them.
    geometry: Option<(u64, Option<DevToolsHighlightGeometry>)>,
}

impl Picker {
    fn press(&mut self, button: MouseButton, node: Option<u32>) -> Option<WebViewAction> {
        self.pressed = Some(button);
        if node.is_some() {
            self.active = false;
        }
        node.map(WebViewAction::DevToolsElementPicked)
    }
    fn release(&mut self, button: MouseButton) -> bool {
        if self.pressed != Some(button) {
            return false;
        }
        self.pressed = None;
        true
    }
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect { pos: dvec2(x, y), size: dvec2(w.max(0.), h.max(0.)) }
}

fn ring(outer: Rect, inner: Rect) -> [Rect; 4] {
    // Negative margins cannot cover an adjacent border or invert a strip.
    let x = outer.pos.x.min(inner.pos.x);
    let y = outer.pos.y.min(inner.pos.y);
    let end = outer.pos + outer.size;
    let edge = inner.pos + inner.size;
    let right = end.x.max(edge.x);
    let bottom = end.y.max(edge.y);
    [
        rect(x, y, right - x, inner.pos.y - y),
        rect(x, edge.y, right - x, bottom - edge.y),
        rect(x, inner.pos.y, inner.pos.x - x, inner.size.y),
        rect(edge.x, inner.pos.y, right - edge.x, inner.size.y),
    ]
}

fn tooltip_label(g: &DevToolsHighlightGeometry) -> String {
    let mut name = g.tag.clone();
    if !g.id_attr.is_empty() {
        name.push('#');
        name.push_str(&g.id_attr);
    }
    for class in g.classes.split_whitespace() {
        name.push('.');
        name.push_str(class);
    }
    format!("{name}  {:.0} × {:.0}", g.border_box.width, g.border_box.height)
}

fn tooltip_rect(surface: Rect, margin: Rect, width: f64) -> Rect {
    let width = width.min((surface.size.x - 8.).max(0.));
    let end = surface.pos + surface.size;
    let x = margin.pos.x.clamp(surface.pos.x + 4., (end.x - width - 4.).max(surface.pos.x + 4.));
    let y = if margin.pos.y - surface.pos.y < 28. { margin.pos.y + margin.size.y + 6. } else { margin.pos.y - 28. };
    rect(x, y.clamp(surface.pos.y, (end.y - 22.).max(surface.pos.y)), width, 22.)
}

impl WebView {
    /// The shown tab and the document its last frame shows.
    fn shown_document(&self) -> Option<(crate::TabId, u64)> {
        let id = self.active_id()?;
        Some((id, self.native.as_ref()?.latest_frame(id).map_or(0, |f| f.nav_epoch)))
    }

    pub(crate) fn highlight(&mut self, cx: &mut Cx, node: Option<u32>) {
        let key = node.and_then(|n| self.shown_document().map(|(id, doc)| (id, doc, n)));
        if self.picker.highlighted != key {
            self.picker.highlighted = key;
            self.picker.geometry = None;
            self.refresh_highlight(cx);
            self.native_surface.redraw(cx);
        }
    }

    /// Reads the highlighted node's boxes again once the page drew a new frame (never in a draw).
    pub(crate) fn refresh_highlight(&mut self, cx: &mut Cx) {
        let Some((id, _, node)) = self.picker.highlighted else { return };
        let Some(revision) = self.native.as_ref().and_then(|n| n.frame_revision(id)) else { return };
        if self.picker.geometry.as_ref().is_some_and(|g| g.0 == revision) { return; }
        self.picker.geometry = Some((revision, self.devtools_highlight_geometry(node)));
        self.native_surface.redraw(cx);
    }

    pub(crate) fn picker_event(&mut self, cx: &mut Cx, event: &Event) -> bool {
        if let Event::MouseUp(mouse) = event {
            if self.picker.release(mouse.button) {
                event.hits(cx, self.native_surface.area());
                return true;
            }
        }
        if !self.picker.active {
            return false;
        }
        let area = self.native_surface.area();
        let (abs, button, handled) = match event {
            Event::MouseMove(m) => (m.abs, None, &m.handled),
            Event::MouseDown(m) => (m.abs, Some(m.button), &m.handled),
            _ => return false,
        };
        if !area.is_valid(cx) || !area.clipped_rect(cx).contains(abs) || !handled.get().is_empty() {
            self.highlight(cx, None);
            return false;
        }
        let zoom = self.active_id().and_then(|id| self.native.as_ref()?.zoom(id)).unwrap_or(1.);
        let p = (abs - area.rect(cx).pos) / f64::from(zoom);
        let hit = self.devtools_hit_test(wt::Point::new(p.x as f32, p.y as f32));
        handled.set(area);
        let node = hit.as_ref().map(|g| g.node_id);
        let key = node.and_then(|n| self.shown_document().map(|(id, doc)| (id, doc, n)));
        if self.picker.highlighted != key {
            // The hit test brought the boxes along.
            let revision = self.active_id().and_then(|id| self.native.as_ref()?.frame_revision(id));
            self.picker.highlighted = key;
            self.picker.geometry = revision.map(|r| (r, hit));
            self.native_surface.redraw(cx);
        }
        let hit = node;
        cx.set_cursor(MouseCursor::Crosshair);
        if let Some(button) = button {
            if let Some(action) = self.picker.press(button, hit) {
                cx.widget_action(self.widget_uid(), action);
                cx.set_cursor(MouseCursor::Default);
            }
        }
        true
    }

    pub(crate) fn draw_devtools_overlay(&mut self, cx: &mut Cx2d, surface: Rect) {
        let Some((id, doc, _)) = self.picker.highlighted else { return };
        if self.shown_document() != Some((id, doc)) {
            return;
        }
        let Some((_, Some(g))) = self.picker.geometry.clone() else { return };
        let zoom = f64::from(self.native.as_ref().and_then(|n| n.zoom(id)).unwrap_or(1.));
        let to_rect = |r: wt::Rect| Rect {
            pos: surface.pos + dvec2(r.x.into(), r.y.into()) * zoom,
            size: dvec2(r.width.max(0.).into(), r.height.max(0.).into()) * zoom,
        };
        let boxes = [g.margin_box, g.border_box, g.padding_box, g.content_box].map(to_rect);
        let colors = [vec4(246., 178., 107., 128.), vec4(255., 229., 153., 140.), vec4(147., 196., 125., 128.)];
        cx.begin_turtle(Walk::abs_rect(surface), Layout { clip_x: true, clip_y: true, ..Default::default() });
        for (pair, color) in boxes.windows(2).zip(colors) {
            self.find_ink.color = color / 255.;
            for strip in ring(pair[0], pair[1]) {
                if strip.size.x > 0. && strip.size.y > 0. {
                    self.find_ink.draw_abs(cx, strip);
                }
            }
        }
        self.find_ink.color = vec4(111., 168., 220., 128.) / 255.;
        self.find_ink.draw_abs(cx, boxes[3]);
        let label = tooltip_label(&g);
        let text = self.tooltip_text.layout(cx, 0., 0., None, false, Align::default(), &label);
        let pill = tooltip_rect(surface, boxes[0], f64::from(text.size_in_lpxs.width) + 14.);
        self.tooltip_bg.draw_abs(cx, pill);
        cx.begin_turtle(Walk::abs_rect(pill), Layout { clip_x: true, clip_y: true, ..Default::default() });
        self.tooltip_text.draw_abs(
            cx,
            pill.pos + dvec2(7., (pill.size.y - f64::from(text.size_in_lpxs.height)) / 2.),
            &label,
        );
        cx.end_turtle();
        cx.end_turtle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlay_ring_strips_are_disjoint_and_cover_margin_border_padding_content() {
        let boxes = [rect(0., 0., 40., 38.), rect(0., 2., 39., 35.), rect(2., 4., 35., 31.), rect(6., 8., 27., 23.)];
        let mut strips: Vec<_> = boxes.windows(2).flat_map(|p| ring(p[0], p[1])).collect();
        strips.push(boxes[3]);
        for x in 0..40 {
            for y in 0..38 {
                let hits = strips.iter().filter(|r| r.contains(dvec2(x as f64 + 0.5, y as f64 + 0.5))).count();
                assert_eq!(hits, 1, "at {x}, {y}");
            }
        }
        assert!(ring(boxes[1], boxes[0]).iter().all(|r| r.size.x * r.size.y == 0.));
    }
    #[test]
    fn overlay_tooltip_flips_below_near_top_edge_and_clamps_horizontally() {
        let s = rect(10., 10., 300., 200.);
        let p = tooltip_rect(s, rect(290., 10., 20., 10.), 120.);
        assert_eq!(p.pos, dvec2(186., 26.));
        assert_eq!(tooltip_rect(s, rect(0., 100., 20., 10.), 120.).pos, dvec2(14., 72.));
        let g = DevToolsHighlightGeometry {
            tag: "div".into(),
            id_attr: "hero".into(),
            classes: "wide".into(),
            border_box: wt::Rect::new(0., 0., 960., 420.),
            ..Default::default()
        };
        assert_eq!(tooltip_label(&g), "div#hero.wide  960 × 420");
    }
    #[test]
    fn picker_click_selects_node_and_swallows_page_release() {
        let mut picker = Picker { active: true, ..Default::default() };
        let button = MouseButton::PRIMARY;
        assert_eq!(picker.press(button, Some(17)), Some(WebViewAction::DevToolsElementPicked(17)));
        assert!(!picker.active);
        assert!(picker.release(button));
        assert!(!picker.release(button));
    }
}
