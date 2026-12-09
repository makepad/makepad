//! Page zoom for the native engine (Cmd/Ctrl + `+` / `-` / `0`), one factor per tab.
//!
//! A tab zoomed by `z` is laid out for the page area divided by `z`, with a device pixel ratio
//! multiplied by `z` (pictures pick their sharper sources, as in Chrome). Its display list is
//! drawn scaled by `z`: the root scroll's offset is scaled and everything under it sits in one
//! scale transform, so the surface's scroll bars and its spatial index keep working. Pointer
//! positions and wheel deltas go back to the page divided by `z`.
//!
//! Cost: nothing at 100%. Otherwise one clone of the display list per frame the page sends
//! (O(items), on the UI thread, the same order as the surface's own index build), and a scale on
//! each input event.
#![forbid(unsafe_code)]

use makepad_web_renderer::wt;
use makepad_widgets::*;

/// Chrome's zoom levels.
pub const LEVELS: [f32; 17] = [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0];
pub const MIN: f32 = LEVELS[0];
pub const MAX: f32 = LEVELS[LEVELS.len() - 1];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoomStep {
    In,
    Out,
    Reset,
}

/// A zoom factor kept in range; anything not finite is 100%.
pub fn clamp(z: f32) -> f32 {
    if z.is_finite() && z > 0.0 { z.clamp(MIN, MAX) } else { 1.0 }
}

/// The next level up or down from `z` (stopping at the ends), or 100%.
pub fn step(z: f32, step: ZoomStep) -> f32 {
    let z = clamp(z);
    match step {
        ZoomStep::In => LEVELS.iter().copied().find(|&l| l > z + 0.001).unwrap_or(MAX),
        ZoomStep::Out => LEVELS.iter().rev().copied().find(|&l| l < z - 0.001).unwrap_or(MIN),
        ZoomStep::Reset => 1.0,
    }
}

pub fn is_default(z: f32) -> bool {
    (z - 1.0).abs() < 0.001
}

/// The omnibox badge: "125%", none at 100%.
pub fn label(z: f32) -> Option<String> {
    (!is_default(z)).then(|| format!("{}%", (z * 100.0).round() as i32))
}

/// Shows the active tab's zoom on the omnibox badge (hidden at 100% and under Chromium).
pub fn sync_chip(cx: &mut Cx, ui: &WidgetRef, zoom: Option<f32>) {
    let text = zoom.and_then(label);
    let chip = ui.button(cx, ids!(zoom_chip));
    if let Some(text) = text.as_deref().filter(|t| chip.text() != *t) { chip.set_text(cx, text); }
    if chip.visible() != text.is_some() {
        chip.set_visible(cx, text.is_some());
        ui.view(cx, ids!(omnibox_frame)).redraw(cx);
    }
}

/// The page's viewport (CSS px) and device pixel ratio for an area of `w` x `h` points at `dpi`.
pub fn page_viewport((w, h, dpi): (f32, f32, f32), z: f32) -> (f32, f32, f32) {
    (w / z, h / z, dpi * z)
}

/// Whether `items` is one root `PushScroll` .. `PopScroll` around everything (the paint
/// crate's shape for every page).
fn root_scroll_wraps(items: &[wt::DisplayItem]) -> bool {
    if !matches!(items.first(), Some(wt::DisplayItem::PushScroll { .. })) {
        return false;
    }
    let mut depth = 0usize;
    for (i, item) in items.iter().enumerate() {
        match item {
            wt::DisplayItem::PushScroll { .. } => depth += 1,
            wt::DisplayItem::PopScroll => {
                depth = match depth.checked_sub(1) { Some(d) => d, None => return false };
                if depth == 0 { return i + 1 == items.len(); }
            }
            _ => {}
        }
    }
    false
}

/// `list` as the surface draws it at zoom `z` (in the surface's points).
pub fn zoomed_list(list: &wt::DisplayList, z: f32) -> wt::DisplayList {
    let mut items = Vec::with_capacity(list.items.len() + 2);
    let body = match list.items.first() {
        Some(wt::DisplayItem::PushScroll { id, offset }) if root_scroll_wraps(&list.items) => {
            items.push(wt::DisplayItem::PushScroll { id: *id, offset: wt::Point::new(offset.x * z, offset.y * z) });
            &list.items[1..list.items.len() - 1]
        }
        _ => &list.items[..],
    };
    let wrapped = items.len() == 1;
    items.push(wt::DisplayItem::PushTransform([z, 0.0, 0.0, z, 0.0, 0.0]));
    items.extend(body.iter().cloned());
    items.push(wt::DisplayItem::PopTransform);
    if wrapped {
        items.push(wt::DisplayItem::PopScroll);
    }
    let scale = |s: wt::Size| wt::Size::new(s.width * z, s.height * z);
    wt::DisplayList { viewport: scale(list.viewport), content_size: scale(list.content_size), background: list.background, items }
}

/// An input event from the surface (its points) in the page's CSS px.
pub fn unzoom_input(input: wt::WebInputEvent, z: f32) -> wt::WebInputEvent {
    use wt::WebInputEvent as E;
    if is_default(z) {
        return input;
    }
    match input {
        E::MouseMove { x, y } => E::MouseMove { x: x / z, y: y / z },
        E::MouseDown { x, y, button, clicks } => E::MouseDown { x: x / z, y: y / z, button, clicks },
        E::MouseUp { x, y, button } => E::MouseUp { x: x / z, y: y / z, button },
        E::Wheel { x, y, dx, dy } => E::Wheel { x: x / z, y: y / z, dx: dx / z, dy: dy / z },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_steps_clamp_and_reset() {
        assert_eq!(step(1.0, ZoomStep::In), 1.1);
        assert_eq!(step(1.0, ZoomStep::Out), 0.9);
        assert_eq!(step(1.17, ZoomStep::In), 1.25, "between levels goes to the next one up");
        assert_eq!(step(1.17, ZoomStep::Out), 1.1);
        assert_eq!(step(MAX, ZoomStep::In), MAX, "zooming in stops at the top level");
        assert_eq!(step(MIN, ZoomStep::Out), MIN, "zooming out stops at the bottom level");
        assert_eq!(step(3.0, ZoomStep::Reset), 1.0);
        assert_eq!((clamp(9.0), clamp(0.01), clamp(f32::NAN), clamp(-2.0)), (MAX, MIN, 1.0, 1.0), "out of range clamps");
        let mut z = 1.0;
        for _ in 0..40 { z = step(z, ZoomStep::In); }
        assert_eq!(z, MAX, "repeated Cmd+= ends at the top level");
        assert_eq!((label(1.0), label(1.25).as_deref(), label(0.67).as_deref()), (None, Some("125%"), Some("67%")), "the badge");
        assert_eq!(page_viewport((1000.0, 500.0, 2.0), 2.0), (500.0, 250.0, 4.0), "laid out smaller, sharper pictures");
    }

    #[test]
    fn zoomed_list_scales_under_the_root_scroll_and_input_maps_back() {
        let text = wt::DisplayItem::FillRect { rect: wt::Rect::new(10.0, 20.0, 30.0, 40.0), color: wt::Color::WHITE, radii: wt::BorderRadii::ZERO };
        let list = wt::DisplayList {
            viewport: wt::Size::new(400.0, 300.0), content_size: wt::Size::new(400.0, 900.0), background: wt::Color::WHITE,
            items: vec![wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(0.0, 50.0) }, text.clone(), wt::DisplayItem::PopScroll],
        };
        let z = zoomed_list(&list, 2.0);
        assert_eq!((z.viewport, z.content_size), (wt::Size::new(800.0, 600.0), wt::Size::new(800.0, 1800.0)), "bars see the zoomed page");
        assert_eq!(z.items, vec![
            wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(0.0, 100.0) },
            wt::DisplayItem::PushTransform([2.0, 0.0, 0.0, 2.0, 0.0, 0.0]), text, wt::DisplayItem::PopTransform,
            wt::DisplayItem::PopScroll,
        ], "the scroll offset is in surface points, the content scaled under it");
        assert_eq!(unzoom_input(wt::WebInputEvent::MouseDown { x: 40.0, y: 60.0, button: 0, clicks: 1 }, 2.0),
            wt::WebInputEvent::MouseDown { x: 20.0, y: 30.0, button: 0, clicks: 1 });
        assert_eq!(unzoom_input(wt::WebInputEvent::Wheel { x: 8.0, y: 8.0, dx: 0.0, dy: 40.0 }, 2.0),
            wt::WebInputEvent::Wheel { x: 4.0, y: 4.0, dx: 0.0, dy: 20.0 });
    }
}
