//! `WebSurface`: the widget a page is seen through.
//!
//! It shows the latest `DisplayList` it was given and reports what the user does over it as
//! `WebInputEvent`s, in CSS px from its own top-left corner. It knows nothing of the page
//! session: the host forwards `WebSurfaceAction::Input` to the session as `PageCommand::Input`
//! and hands `PageEvent`s back through [`WebSurface::apply_event`].
//!
//! Per frame the widget draws one background quad and paints the list
//! (see [`crate::painter`]); per input event it does a hit test and posts at most one action.
//! Nothing here waits on the session.
//!
//! Over a page bigger than the viewport it draws the viewport's scroll bars and takes the
//! pointer on them itself: a drag or a press on a track asks the host for a scroll offset with
//! `WebSurfaceAction::ScrollTo`. The bars are worked out once per list, from its viewport, its
//! content size and its outermost scroll offset; a draw adds up to five quads for them.

#![forbid(unsafe_code)]

use crate::image_store::WebResourceStore;
use crate::painter::{Affine, DisplayListPainter, PaintStats};
use crate::text_measurer::MakepadTextMeasurer;
use crate::wt;
use makepad_widgets::*;
use std::rc::Rc;

script_mod! {
    use mod.prelude.widgets_internal.*

    mod.widgets.WebSurfaceBase = #(WebSurface::register_widget(vm))
    mod.widgets.WebSurface = set_type_default() do mod.widgets.WebSurfaceBase{
        width: Fill
        height: Fill
        draw_bg +: {color: #fff}
    }
}

#[derive(Clone, Debug, Default)]
pub enum WebSurfaceAction {
    #[default]
    None,
    /// What the user did, for `PageCommand::Input`.
    Input(wt::WebInputEvent),
    FocusIn,
    FocusOut,
    /// The user moved a scroll bar: where the viewport's scroll offset should go, in CSS px.
    /// The host clamps it to the page.
    ScrollTo { x: f32, y: f32 },
}

/// The breadth of a scroll bar's track, which is also the corner two bars leave free.
const BAR_TRACK: f32 = 12.0;
/// A thumb is never shorter than this, however long the page.
const BAR_MIN_THUMB: f32 = 32.0;

/// Where a scroll bar's thumb sits on its track; lengths along the bar, in px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarGeom {
    pub track_len: f32,
    pub thumb_pos: f32,
    pub thumb_len: f32,
    /// The scroll offset with the thumb at the end of the track.
    pub max_scroll: f32,
}

/// The bar of one axis, or `None` when `content` fits in `viewport` and nothing scrolls.
pub fn compute_bar_geom(viewport: f32, content: f32, scroll: f32, track_len: f32, min_thumb: f32) -> Option<BarGeom> {
    let max_scroll = content - viewport;
    if !(max_scroll > 0.5 && viewport > 0.0 && track_len > 0.0) {
        return None;
    }
    let thumb_len = (track_len * viewport / content).max(min_thumb).min(track_len);
    let thumb_pos = (track_len - thumb_len) * (scroll / max_scroll).clamp(0.0, 1.0);
    Some(BarGeom { track_len, thumb_pos, thumb_len, max_scroll })
}

impl BarGeom {
    /// The scroll offset that puts the start of the thumb at `thumb_pos` on the track.
    pub fn scroll_at(&self, thumb_pos: f32) -> f32 {
        let travel = self.track_len - self.thumb_len;
        if travel > 0.0 { (thumb_pos / travel).clamp(0.0, 1.0) * self.max_scroll } else { 0.0 }
    }
}

/// The viewport's scroll offset in `list`: that of its outermost `PushScroll`.
pub fn scroll_offset_of(list: &wt::DisplayList) -> wt::Point {
    let root = list.items.iter().find_map(|item| match item {
        wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset } => Some(*offset),
        _ => None,
    });
    root.unwrap_or(wt::Point::ZERO)
}

/// The bars of a list scrolled to `scroll`: across, then down. Each stops short of the corner
/// when the other one shows.
fn bars_of(list: &wt::DisplayList, scroll: wt::Point) -> [Option<BarGeom>; 2] {
    let (view, content) = (list.viewport, list.content_size);
    let corner = |other_content: f32, other_view: f32| if other_content > other_view + 0.5 { BAR_TRACK } else { 0.0 };
    [
        compute_bar_geom(view.width, content.width, scroll.x, view.width - corner(content.height, view.height), BAR_MIN_THUMB),
        compute_bar_geom(view.height, content.height, scroll.y, view.height - corner(content.width, view.width), BAR_MIN_THUMB),
    ]
}

#[derive(Script, ScriptHook, Widget)]
pub struct WebSurface {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    /// Shown until the first frame arrives. Behind a page the ground is white, the canvas of a
    /// page that paints none.
    #[redraw]
    #[live]
    draw_bg: DrawColor,
    #[live]
    painter: DisplayListPainter,
    #[rust]
    display_list: Option<Rc<wt::DisplayList>>,
    #[rust]
    resources: WebResourceStore,
    #[rust]
    cursor: wt::CursorKind,
    /// The pointer is over the surface.
    #[rust]
    hovered: bool,
    /// The size and density last reported as `WebInputEvent::Resize`.
    #[rust]
    reported: Option<(f32, f32, f32)>,
    /// Local IME anchor inside the surface so macOS AppKit forwards keystrokes to `TextInput`.
    #[rust]
    ime_pos: Vec2d,
    /// The viewport's scroll offset in the shown list, and its scroll bars: across, then down.
    #[rust]
    scroll: wt::Point,
    #[rust]
    bars: [Option<BarGeom>; 2],
    /// The bar (0 across, 1 down) under the pointer.
    #[rust]
    bar_hover: Option<usize>,
    /// The bar being dragged, and how far into its thumb it was taken.
    #[rust]
    bar_drag: Option<(usize, f32)>,
}

/// The DOM `code` of a key: the physical key, whatever the layout.
pub fn dom_code(key: KeyCode) -> &'static str {
    use KeyCode::*;
    match key {
        Escape => "Escape",
        Back => "BrowserBack",
        Backtick => "Backquote",
        Key0 => "Digit0",
        Key1 => "Digit1",
        Key2 => "Digit2",
        Key3 => "Digit3",
        Key4 => "Digit4",
        Key5 => "Digit5",
        Key6 => "Digit6",
        Key7 => "Digit7",
        Key8 => "Digit8",
        Key9 => "Digit9",
        Minus => "Minus",
        Equals => "Equal",
        Backspace => "Backspace",
        Tab => "Tab",
        KeyA => "KeyA",
        KeyB => "KeyB",
        KeyC => "KeyC",
        KeyD => "KeyD",
        KeyE => "KeyE",
        KeyF => "KeyF",
        KeyG => "KeyG",
        KeyH => "KeyH",
        KeyI => "KeyI",
        KeyJ => "KeyJ",
        KeyK => "KeyK",
        KeyL => "KeyL",
        KeyM => "KeyM",
        KeyN => "KeyN",
        KeyO => "KeyO",
        KeyP => "KeyP",
        KeyQ => "KeyQ",
        KeyR => "KeyR",
        KeyS => "KeyS",
        KeyT => "KeyT",
        KeyU => "KeyU",
        KeyV => "KeyV",
        KeyW => "KeyW",
        KeyX => "KeyX",
        KeyY => "KeyY",
        KeyZ => "KeyZ",
        LBracket => "BracketLeft",
        RBracket => "BracketRight",
        ReturnKey => "Enter",
        Semicolon => "Semicolon",
        Quote => "Quote",
        Backslash => "Backslash",
        Comma => "Comma",
        Period => "Period",
        Slash => "Slash",
        Control => "ControlLeft",
        Alt => "AltLeft",
        Shift => "ShiftLeft",
        Logo => "MetaLeft",
        Space => "Space",
        Capslock => "CapsLock",
        F1 => "F1",
        F2 => "F2",
        F3 => "F3",
        F4 => "F4",
        F5 => "F5",
        F6 => "F6",
        F7 => "F7",
        F8 => "F8",
        F9 => "F9",
        F10 => "F10",
        F11 => "F11",
        F12 => "F12",
        PrintScreen => "PrintScreen",
        ScrollLock => "ScrollLock",
        Pause => "Pause",
        Insert => "Insert",
        Delete => "Delete",
        Home => "Home",
        End => "End",
        PageUp => "PageUp",
        PageDown => "PageDown",
        Numpad0 => "Numpad0",
        Numpad1 => "Numpad1",
        Numpad2 => "Numpad2",
        Numpad3 => "Numpad3",
        Numpad4 => "Numpad4",
        Numpad5 => "Numpad5",
        Numpad6 => "Numpad6",
        Numpad7 => "Numpad7",
        Numpad8 => "Numpad8",
        Numpad9 => "Numpad9",
        NumpadEquals => "NumpadEqual",
        NumpadSubtract => "NumpadSubtract",
        NumpadAdd => "NumpadAdd",
        NumpadDecimal => "NumpadDecimal",
        NumpadMultiply => "NumpadMultiply",
        NumpadDivide => "NumpadDivide",
        Numlock => "NumLock",
        NumpadEnter => "NumpadEnter",
        ArrowUp => "ArrowUp",
        ArrowDown => "ArrowDown",
        ArrowLeft => "ArrowLeft",
        ArrowRight => "ArrowRight",
        Unknown => "Unidentified",
    }
}

/// The DOM `key` of a key press: the character it types on a US layout, or the key's name.
pub fn dom_key(key: KeyCode, shift: bool) -> String {
    use KeyCode::*;
    let named = match key {
        ReturnKey | NumpadEnter => "Enter",
        Control => "Control",
        Alt => "Alt",
        Shift => "Shift",
        Logo => "Meta",
        Space => " ",
        Tab => "Tab",
        Backspace => "Backspace",
        Escape => "Escape",
        _ => "",
    };
    if !named.is_empty() {
        return named.to_string();
    }
    match key.to_char(shift) {
        Some(c) if !c.is_control() => c.to_string(),
        _ => dom_code(key).to_string(),
    }
}

fn key_input(key: &KeyEvent, down: bool) -> wt::WebInputEvent {
    let m = key.modifiers;
    let (key, code) = (dom_key(key.key_code, m.shift), dom_code(key.key_code).to_string());
    if down {
        wt::WebInputEvent::KeyDown { key, code, shift: m.shift, ctrl: m.control, alt: m.alt, meta: m.logo }
    } else {
        wt::WebInputEvent::KeyUp { key, code, shift: m.shift, ctrl: m.control, alt: m.alt, meta: m.logo }
    }
}

/// The DOM `button` of a pointer: 0 primary, 1 middle, 2 secondary. Touch is the primary one.
fn dom_button(device: &DigitDevice) -> u8 {
    match device.mouse_button() {
        Some(button) if button.contains(MouseButton::MIDDLE) => 1,
        Some(button) if button.contains(MouseButton::SECONDARY) => 2,
        _ => 0,
    }
}

fn mouse_cursor(cursor: wt::CursorKind) -> MouseCursor {
    match cursor {
        wt::CursorKind::Default => MouseCursor::Default,
        wt::CursorKind::Pointer => MouseCursor::Hand,
        wt::CursorKind::Text => MouseCursor::Text,
        wt::CursorKind::NotAllowed => MouseCursor::NotAllowed,
        wt::CursorKind::Move => MouseCursor::Move,
        wt::CursorKind::Crosshair => MouseCursor::Crosshair,
    }
}

impl WebSurface {
    /// Shows `list` from the next draw on.
    pub fn set_display_list(&mut self, cx: &mut Cx, list: Rc<wt::DisplayList>) {
        self.scroll = scroll_offset_of(&list);
        self.bars = bars_of(&list, self.scroll);
        self.display_list = Some(list);
        self.redraw(cx);
    }

    pub fn display_list(&self) -> Option<&Rc<wt::DisplayList>> {
        self.display_list.as_ref()
    }

    /// Releases the kept GPU layers and repaints them when the surface is next shown.
    pub fn release_layers(&mut self, cx: &mut Cx) {
        self.painter.layers.release_all(cx);
        self.redraw(cx);
    }

    /// Shows the bare ground again until the next list.
    pub fn clear_display_list(&mut self, cx: &mut Cx) {
        self.display_list = None;
        (self.scroll, self.bars, self.bar_hover, self.bar_drag) = (wt::Point::ZERO, [None; 2], None, None);
        self.redraw(cx);
    }

    /// The ground shown until a page's first frame: the host's own colour, so an empty or
    /// loading tab does not flash white in a dark theme.
    pub fn set_fallback_bg(&mut self, cx: &mut Cx, color: Vec4f) {
        if self.draw_bg.color != color {
            self.draw_bg.color = color;
            if self.display_list.is_none() {
                self.redraw(cx);
            }
        }
    }

    /// The pictures the shown lists name. Redraw after changing one that is on screen.
    pub fn resources(&mut self) -> &mut WebResourceStore {
        &mut self.resources
    }

    /// The cursor shown while the pointer is over the surface.
    pub fn set_cursor(&mut self, cursor: wt::CursorKind) {
        self.cursor = cursor;
    }

    /// Takes what a page event means for the surface: a frame to show, a cursor to wear. The
    /// other events are the host's and are left alone.
    pub fn apply_event(&mut self, cx: &mut Cx, event: &wt::PageEvent) {
        match event {
            wt::PageEvent::Frame(list) => self.set_display_list(cx, Rc::new(list.clone())),
            wt::PageEvent::CursorChanged(cursor) => {
                self.set_cursor(*cursor);
                // A page answers a pointer move after the move set the cursor. Over a scroll bar
                // the cursor is the surface's own.
                if self.hovered && self.bar_hover.is_none() && self.bar_drag.is_none() {
                    cx.set_cursor(mouse_cursor(*cursor));
                }
            }
            _ => {}
        }
    }

    /// A text measurer on the fonts this surface draws with.
    pub fn text_measurer<'a>(&'a mut self, cx: &'a mut Cx) -> MakepadTextMeasurer<'a> {
        MakepadTextMeasurer::with_resources(cx, &mut self.painter.fonts, &self.resources)
    }

    pub fn text_measurer_with<'a>(&'a mut self, cx: &'a mut Cx, res: &'a WebResourceStore) -> MakepadTextMeasurer<'a> {
        MakepadTextMeasurer::with_resources(cx, &mut self.painter.fonts, res)
    }

    /// What the last draw did with its list.
    pub fn paint_stats(&self) -> PaintStats {
        self.painter.stats
    }

    fn input(&self, cx: &mut Cx, input: wt::WebInputEvent) {
        cx.widget_action(self.uid, WebSurfaceAction::Input(input));
    }

    /// The bar whose track holds the point `(x, y)` of the surface: 0 across, 1 down.
    fn bar_at(&self, x: f32, y: f32) -> Option<usize> {
        let view = self.display_list.as_ref()?.viewport;
        let on = |axis: usize, along: f32, off: f32, extent: f32| {
            self.bars[axis].is_some_and(|bar| off >= extent - BAR_TRACK && off <= extent && along >= 0.0 && along <= bar.track_len)
        };
        if on(1, y, x, view.width) {
            Some(1)
        } else if on(0, x, y, view.height) {
            Some(0)
        } else {
            None
        }
    }

    fn set_bar_hover(&mut self, cx: &mut Cx, bar: Option<usize>) {
        if self.bar_hover != bar {
            self.bar_hover = bar;
            self.redraw(cx);
        }
    }

    /// A press on bar `axis`, `along` px down its track. On the thumb it takes the thumb where
    /// it is; on the track it brings the middle of the thumb under the pointer. Either way the
    /// thumb then follows the pointer until the release.
    fn press_bar(&mut self, cx: &mut Cx, axis: usize, along: f32) {
        let Some(bar) = self.bars[axis] else { return };
        let on_thumb = along >= bar.thumb_pos && along <= bar.thumb_pos + bar.thumb_len;
        self.bar_drag = Some((axis, if on_thumb { along - bar.thumb_pos } else { bar.thumb_len * 0.5 }));
        if !on_thumb {
            self.drag_bar(cx, along);
        }
        self.redraw(cx);
    }

    /// Asks for the scroll offset that keeps the held thumb under the pointer, `along` px down
    /// its track.
    fn drag_bar(&mut self, cx: &mut Cx, along: f32) {
        let Some((axis, grab)) = self.bar_drag else { return };
        let Some(bar) = self.bars[axis] else { return };
        let to = bar.scroll_at(along - grab);
        let (x, y) = if axis == 0 { (to, self.scroll.y) } else { (self.scroll.x, to) };
        cx.widget_action(self.uid, WebSurfaceAction::ScrollTo { x, y });
    }

    /// Draws the bars over the page whose top-left corner is at `origin`: a grey pill for each
    /// thumb, with a hairline that is dark on a light page and light on a dark one, so it shows
    /// on both. The bar under the pointer or in the hand is broader and stronger and shows its
    /// track.
    fn draw_bars(&mut self, cx: &mut Cx2d, origin: Vec2d, list: &wt::DisplayList) {
        if self.bars == [None; 2] {
            return;
        }
        let (view, bg) = (list.viewport, list.background);
        let (left, top) = (origin.x as f32, origin.y as f32);
        let light_page = bg.a == 0 || 0.2126 * bg.r as f32 + 0.7152 * bg.g as f32 + 0.0722 * bg.b as f32 > 127.5;
        let rim = if light_page { vec4(0.0, 0.0, 0.0, 0.3) } else { vec4(0.4, 0.4, 0.4, 0.4) };
        let grey = |alpha: f32| vec4(0.5 * alpha, 0.5 * alpha, 0.5 * alpha, alpha);
        let draw = &mut self.painter.draw_box;
        // Over everything the page drew, whatever shader drew it last.
        draw.new_draw_call(cx);
        for axis in 0..2 {
            let Some(bar) = self.bars[axis] else { continue };
            let held = self.bar_drag.is_some_and(|(dragged, _)| dragged == axis);
            let lit = held || (self.bar_drag.is_none() && self.bar_hover == Some(axis));
            let (breadth, alpha) = if held { (8.0, 0.92) } else if lit { (8.0, 0.78) } else { (6.0, 0.55) };
            // A stretch of the bar, `breadth` px broad and centred in the track.
            let place = |pos: f32, len: f32, breadth: f32| {
                let inset = (BAR_TRACK - breadth) * 0.5;
                if axis == 0 {
                    wt::Rect::new(left + pos, top + view.height - BAR_TRACK + inset, len, breadth)
                } else {
                    wt::Rect::new(left + view.width - BAR_TRACK + inset, top + pos, breadth, len)
                }
            };
            if lit {
                draw.draw_fill(cx, Affine::IDENTITY, place(0.0, bar.track_len, BAR_TRACK), wt::BorderRadii::ZERO, grey(0.16), None);
            }
            let thumb = place(bar.thumb_pos + 1.0, bar.thumb_len - 2.0, breadth);
            let radii = wt::BorderRadii::all(breadth * 0.5);
            draw.draw_fill(cx, Affine::IDENTITY, thumb, radii, grey(alpha), None);
            draw.draw_border(cx, Affine::IDENTITY, thumb, radii, wt::EdgeSizes::all(1.0), [rim; 4], [wt::BorderStyle::Solid; 4], None);
        }
    }
}

impl Widget for WebSurface {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        let area = self.draw_bg.area();
        let hit = event.hits(cx, area);
        if matches!(hit, Hit::Nothing) {
            return;
        }
        let origin = area.rect(cx).pos;
        let local = |abs: Vec2d| ((abs.x - origin.x) as f32, (abs.y - origin.y) as f32);
        match hit {
            Hit::KeyFocus(_) => {
                // A page takes its own keys and text; AppKit only runs its input context while IME is active.
                cx.set_key_focus_takes_text(area, true);
                cx.show_text_ime(area, self.ime_pos);
                cx.widget_action(self.uid, WebSurfaceAction::FocusIn);
            }
            Hit::KeyFocusLost(_) => {
                cx.hide_text_ime();
                cx.widget_action(self.uid, WebSurfaceAction::FocusOut);
            }
            Hit::FingerHoverOut(_) => {
                self.hovered = false;
                self.set_bar_hover(cx, None);
                self.input(cx, wt::WebInputEvent::MouseLeave);
            }
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                self.hovered = true;
                let (x, y) = local(e.abs);
                let (bar, was_on_bar) = (self.bar_at(x, y), self.bar_hover.is_some());
                self.set_bar_hover(cx, bar);
                if bar.is_some() {
                    // The bars are the surface's own: to the page the pointer has left.
                    cx.set_cursor(MouseCursor::Default);
                    if !was_on_bar {
                        self.input(cx, wt::WebInputEvent::MouseLeave);
                    }
                    return;
                }
                cx.set_cursor(mouse_cursor(self.cursor));
                self.input(cx, wt::WebInputEvent::MouseMove { x, y });
            }
            Hit::FingerDown(e) => {
                let (x, y) = local(e.abs);
                // A press on a bar scrolls; it is no click on what the page has under it.
                if let Some(axis) = self.bar_at(x, y) {
                    return self.press_bar(cx, axis, if axis == 0 { x } else { y });
                }
                cx.set_key_focus_from_user(area);
                self.ime_pos = dvec2(x as f64, y as f64);
                cx.show_text_ime(area, self.ime_pos);
                let clicks = e.tap_count.clamp(1, u8::MAX as u32) as u8;
                self.input(cx, wt::WebInputEvent::MouseDown { x, y, button: dom_button(&e.device), clicks });
            }
            Hit::FingerMove(e) => {
                let (x, y) = local(e.abs);
                // The held thumb follows the pointer wherever it goes, off the bar too.
                if let Some((axis, _)) = self.bar_drag {
                    return self.drag_bar(cx, if axis == 0 { x } else { y });
                }
                self.input(cx, wt::WebInputEvent::MouseMove { x, y });
            }
            Hit::FingerUp(e) => {
                let (x, y) = local(e.abs);
                if self.bar_drag.take().is_some() {
                    self.bar_hover = self.bar_at(x, y);
                    return self.redraw(cx);
                }
                self.input(cx, wt::WebInputEvent::MouseUp { x, y, button: dom_button(&e.device) });
            }
            Hit::FingerScroll(e) => {
                // The page scrolls itself; whatever is drawn under the surface must not as well.
                let mut scroll = e.scroll;
                if let Event::Scroll(event) = event {
                    if event.handled_x.replace(true) {
                        scroll.x = 0.0;
                    }
                    if event.handled_y.replace(true) {
                        scroll.y = 0.0;
                    }
                }
                let (x, y) = local(e.abs);
                self.input(cx, wt::WebInputEvent::Wheel { x, y, dx: scroll.x as f32, dy: scroll.y as f32 });
            }
            Hit::KeyDown(e) => self.input(cx, key_input(&e, true)),
            Hit::KeyUp(e) => self.input(cx, key_input(&e, false)),
            Hit::TextInput(e) => {
                if !e.input.is_empty() {
                    self.input(cx, wt::WebInputEvent::TextInput { text: e.input });
                }
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let ground = self.draw_bg.color;
        if self.display_list.is_some() {
            self.draw_bg.color = vec4(1.0, 1.0, 1.0, 1.0);
        }
        let rect = self.draw_bg.draw_walk(cx, walk);
        self.draw_bg.color = ground;
        let size = (rect.size.x as f32, rect.size.y as f32, cx.current_dpi_factor() as f32);
        if self.reported != Some(size) {
            self.reported = Some(size);
            self.input(cx, wt::WebInputEvent::Resize { width: size.0, height: size.1, dpi: size.2 });
        }
        if let Some(list) = self.display_list.clone() {
            self.painter.paint(cx, rect.pos, &list, &self.resources);
            self.draw_bars(cx, rect.pos, &list);
        }
        let area = self.draw_bg.area();
        if cx.has_key_focus(area) {
            cx.show_text_ime(area, self.ime_pos);
        }
        DrawStep::done()
    }
}

impl WebSurfaceRef {
    pub fn release_layers(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.release_layers(cx);
        }
    }

    pub fn set_display_list(&self, cx: &mut Cx, list: Rc<wt::DisplayList>) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_display_list(cx, list);
        }
    }

    pub fn apply_event(&self, cx: &mut Cx, event: &wt::PageEvent) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.apply_event(cx, event);
        }
    }

    pub fn set_cursor(&self, cursor: wt::CursorKind) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_cursor(cursor);
        }
    }

    pub fn set_fallback_bg(&self, cx: &mut Cx, color: Vec4f) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_fallback_bg(cx, color);
        }
    }

    /// Runs `f` on the surface's pictures and redraws.
    pub fn with_resources<R>(&self, cx: &mut Cx, f: impl FnOnce(&mut Cx, &mut WebResourceStore) -> R) -> Option<R> {
        let mut inner = self.borrow_mut()?;
        let result = f(cx, &mut inner.resources);
        inner.redraw(cx);
        Some(result)
    }

    /// The input the user gave this surface among `actions`, in order.
    pub fn inputs(&self, actions: &Actions) -> Vec<wt::WebInputEvent> {
        let mut inputs = Vec::new();
        for action in actions.filter_widget_actions(self.widget_uid()) {
            if let WebSurfaceAction::Input(input) = action.cast() {
                inputs.push(input);
            }
        }
        inputs
    }

    pub fn paint_stats(&self) -> PaintStats {
        self.borrow().map(|inner| inner.paint_stats()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(viewport: (f32, f32), content: (f32, f32), scroll: Option<(f32, f32)>) -> wt::DisplayList {
        let mut items = vec![wt::DisplayItem::PushOpacity(1.0)];
        if let Some((x, y)) = scroll {
            items.push(wt::DisplayItem::PushScroll { id: wt::ScrollId(7), offset: wt::Point::new(1.0, 2.0) });
            items.push(wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(x, y) });
        }
        wt::DisplayList {
            viewport: wt::Size::new(viewport.0, viewport.1),
            content_size: wt::Size::new(content.0, content.1),
            background: wt::Color::WHITE,
            items,
        }
    }

    #[test]
    fn scrollbar_geometry_and_drag_math() {
        // Nothing to scroll, no bar: content that fits, to the half pixel, and an empty track.
        assert_eq!(compute_bar_geom(600.0, 600.0, 0.0, 600.0, 32.0), None, "content as tall as the viewport");
        assert_eq!(compute_bar_geom(600.0, 600.4, 0.0, 600.0, 32.0), None, "rounding slack is no scroll range");
        assert_eq!(compute_bar_geom(600.0, 300.0, 0.0, 600.0, 32.0), None, "content shorter than the viewport");
        assert_eq!(compute_bar_geom(600.0, 2400.0, 0.0, 0.0, 32.0), None, "no track to draw on");

        // The thumb is the viewport's share of the content and travels the rest of the track.
        let bar = compute_bar_geom(600.0, 2400.0, 0.0, 600.0, 32.0).expect("a page four viewports tall");
        assert_eq!((bar.thumb_len, bar.thumb_pos, bar.max_scroll), (150.0, 0.0, 1800.0), "thumb at the top");
        let mid = compute_bar_geom(600.0, 2400.0, 900.0, 600.0, 32.0).unwrap();
        assert_eq!(mid.thumb_pos, 225.0, "half way down the page is half way down the travel");
        let end = compute_bar_geom(600.0, 2400.0, 1800.0, 600.0, 32.0).unwrap();
        assert_eq!(end.thumb_pos + end.thumb_len, 600.0, "thumb ends at the end of the track");
        assert_eq!(compute_bar_geom(600.0, 2400.0, 9999.0, 600.0, 32.0).unwrap().thumb_pos, 450.0, "overscroll is clamped");
        assert_eq!(compute_bar_geom(600.0, 2400.0, -50.0, 600.0, 32.0).unwrap().thumb_pos, 0.0, "underscroll is clamped");

        // Dragging maps the thumb's place back to the scroll offset, exactly at both ends.
        assert_eq!(bar.scroll_at(0.0), 0.0, "thumb at the start");
        assert_eq!(bar.scroll_at(450.0), 1800.0, "thumb at the end");
        assert_eq!(bar.scroll_at(225.0), 900.0, "thumb in the middle");
        assert_eq!(bar.scroll_at(-80.0), 0.0, "dragged past the start");
        assert_eq!(bar.scroll_at(5000.0), 1800.0, "dragged past the end");
        for scroll in [0.0, 1.0, 450.0, 1799.0, 1800.0] {
            let at = compute_bar_geom(600.0, 2400.0, scroll, 600.0, 32.0).unwrap();
            assert!((at.scroll_at(at.thumb_pos) - scroll).abs() < 0.01, "drag undoes layout at {scroll}");
        }

        // A very long page keeps a thumb one can take hold of, and still reaches both ends.
        let long = compute_bar_geom(600.0, 600_000.0, 0.0, 600.0, 32.0).unwrap();
        assert_eq!(long.thumb_len, 32.0, "minimum thumb length");
        assert_eq!(long.scroll_at(600.0 - 32.0), 599_400.0, "the end of the travel is the end of the page");
        // A track shorter than the minimum thumb: the thumb fills it and cannot move.
        let tiny = compute_bar_geom(20.0, 400.0, 100.0, 20.0, 32.0).unwrap();
        assert_eq!((tiny.thumb_len, tiny.thumb_pos, tiny.scroll_at(10.0)), (20.0, 0.0, 0.0), "thumb as long as its track");

        // The viewport's offset is the outermost scroll's, not a scrolled box's; none is (0, 0).
        assert_eq!(scroll_offset_of(&list((800.0, 600.0), (800.0, 2400.0), Some((30.0, 900.0)))), wt::Point::new(30.0, 900.0));
        assert_eq!(scroll_offset_of(&list((800.0, 600.0), (800.0, 2400.0), None)), wt::Point::ZERO);

        // One bar takes the whole edge; two leave the corner to each other.
        let down_only = bars_of(&list((800.0, 600.0), (800.0, 2400.0), None), wt::Point::ZERO);
        assert_eq!((down_only[0], down_only[1].map(|b| b.track_len)), (None, Some(600.0)), "vertical bar alone");
        let both = bars_of(&list((800.0, 600.0), (1600.0, 2400.0), None), wt::Point::new(400.0, 0.0));
        assert_eq!(both.map(|b| b.map(|b| b.track_len)), [Some(800.0 - BAR_TRACK), Some(600.0 - BAR_TRACK)], "corner left free");
        assert_eq!(both[0].unwrap().thumb_pos, (788.0 - 394.0) * 0.5, "the bar across follows the x offset");
        assert_eq!(bars_of(&list((800.0, 600.0), (800.0, 600.0), None), wt::Point::ZERO), [None; 2], "a page that fits has no bars");
    }
}
