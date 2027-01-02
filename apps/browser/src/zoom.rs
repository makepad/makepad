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

/// The viewport's closing scroll. Ink can follow outside it.
fn root_scroll_end(items: &[wt::DisplayItem]) -> Option<usize> {
    if !matches!(items.first(), Some(wt::DisplayItem::PushScroll { id: wt::ScrollId(0), .. })) { return None; }
    let mut depth = 0usize;
    for (i, item) in items.iter().enumerate() {
        match item {
            wt::DisplayItem::PushScroll { .. } => depth += 1,
            wt::DisplayItem::PopScroll => {
                depth = depth.checked_sub(1)?;
                if depth == 0 { return Some(i); }
            }
            _ => {}
        }
    }
    None
}

/// `list` as the surface draws it at zoom `z` (in the surface's points). The text runs keep
/// their indices, so the font table and text arena come along unchanged.
pub fn zoomed_list(list: &wt::DisplayList, z: f32) -> wt::DisplayList {
    rezoom_snapshot(list, 1., z)
}

/// A hibernated scene keeps only its visible list, already scaled. Replace
/// that scale rather than wrapping the previous snapshot on every zoom step.
pub(crate) fn rezoom_snapshot(list: &wt::DisplayList, from: f32, to: f32) -> wt::DisplayList {
    let ratio = (if is_default(to) { 1. } else { to }) / (if is_default(from) { 1. } else { from });
    let append = |items: &mut Vec<wt::DisplayItem>, body: &[wt::DisplayItem]| {
        let body = match body {
            [wt::DisplayItem::PushTransform(m), inner @ .., wt::DisplayItem::PopTransform]
                if !is_default(from) && *m == [from, 0., 0., from, 0., 0.] => inner,
            _ => body,
        };
        if !is_default(to) { items.push(wt::DisplayItem::PushTransform([to, 0., 0., to, 0., 0.])); }
        items.extend(body.iter().cloned());
        if !is_default(to) { items.push(wt::DisplayItem::PopTransform); }
    };
    let mut items = Vec::with_capacity(list.items.len() + 4);
    if let (Some(wt::DisplayItem::PushScroll { id, offset }), Some(end)) = (list.items.first(), root_scroll_end(&list.items)) {
        items.push(wt::DisplayItem::PushScroll { id: *id, offset: wt::Point::new(offset.x * ratio, offset.y * ratio) });
        append(&mut items, &list.items[1..end]);
        items.push(wt::DisplayItem::PopScroll);
        let tail = &list.items[end + 1..];
        if !tail.is_empty() { append(&mut items, tail); }
    } else {
        append(&mut items, &list.items);
    }
    let scale = |s: wt::Size| wt::Size::new(s.width * ratio, s.height * ratio);
    wt::DisplayList {
        viewport: scale(list.viewport),
        content_size: scale(list.content_size),
        background: list.background,
        scrollbars: list.scrollbars.scaled(ratio),
        items,
        fonts: list.fonts.clone(),
        text_arena: list.text_arena.clone(),
        ..Default::default()
    }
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
        let font = wt::FontSpec::with_families(&["ZoomFace"]);
        let mut list = wt::DisplayList::new(wt::Size::new(400.0, 300.0), wt::Size::new(400.0, 900.0), wt::Color::WHITE);
        let run = list.text_run(wt::Point::new(10.0, 70.0), 60.0, "zoom", &font, wt::Color::BLACK, Default::default());
        list.items = vec![wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(0.0, 50.0) }, text.clone(), run.clone(),
            wt::DisplayItem::PopScroll];
        let z = zoomed_list(&list, 2.0);
        assert_eq!((z.viewport, z.content_size), (wt::Size::new(800.0, 600.0), wt::Size::new(800.0, 1800.0)), "bars see the zoomed page");
        assert_eq!(z.items, vec![
            wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(0.0, 100.0) },
            wt::DisplayItem::PushTransform([2.0, 0.0, 0.0, 2.0, 0.0, 0.0]), text, run, wt::DisplayItem::PopTransform,
            wt::DisplayItem::PopScroll,
        ], "the scroll offset is in surface points, the content scaled under it");
        assert!(z.text_runs().map(|r| (r.text, r.font)).eq([("zoom", &font)]), "runs still resolve in the zoomed list");
        list.items.push(wt::DisplayItem::FillRect { rect: wt::Rect::new(394., 0., 6., 300.),
            color: wt::Color::BLACK, radii: wt::BorderRadii::ZERO });
        list.scrollbars = wt::Scrollbars { thickness: 6., gutters: wt::Size::new(6., 0.), left: true, ..Default::default() };
        let styled = zoomed_list(&list, 2.);
        assert_eq!(&styled.items[..z.items.len()], &z.items);
        assert_eq!(styled.scrollbars, wt::Scrollbars { thickness: 12., gutters: wt::Size::new(12., 0.), ..list.scrollbars });
        assert_eq!(rezoom_snapshot(&styled, 2., 1.), list);
        assert_eq!(unzoom_input(wt::WebInputEvent::MouseDown { x: 40.0, y: 60.0, button: 0, clicks: 1 }, 2.0),
            wt::WebInputEvent::MouseDown { x: 20.0, y: 30.0, button: 0, clicks: 1 });
        assert_eq!(unzoom_input(wt::WebInputEvent::Wheel { x: 8.0, y: 8.0, dx: 0.0, dy: 40.0 }, 2.0),
            wt::WebInputEvent::Wheel { x: 4.0, y: 4.0, dx: 0.0, dy: 20.0 });
    }
}
