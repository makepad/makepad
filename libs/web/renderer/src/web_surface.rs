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
//! `WebSurfaceAction::ScrollTo`. The bars use the current drawable for their tracks and the
//! shown page for the scroll range. A draw adds up to five quads for them.

#![forbid(unsafe_code)]

use crate::compositor::{CompositorFrame, CompositorScrollResult, CompositorState, FrameInstallAction, ScrollFallbackReason};
use crate::image_store::WebResourceStore;
use crate::draw_web_box::premultiplied;
use crate::painter::{Affine, DisplayListPainter, PaintStats, PaintViewport};
use crate::perf_stats::RenderProfileSnapshot;
use crate::text_measurer::MakepadTextMeasurer;
use crate::wt;
use makepad_widgets::*;
use makepad_widgets::event::ScrollPhase;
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

/// Scroll gesture phase forwarded from Makepad `Event::Scroll` to the host browser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SurfaceScrollPhase {
    #[default]
    None,
    Began,
    /// A finger touched the trackpad with no delta: it catches a coast, nothing else.
    Touched,
    Changed,
    Ended,
    Momentum,
    MomentumEnded,
}

impl From<ScrollPhase> for SurfaceScrollPhase {
    fn from(phase: ScrollPhase) -> Self {
        match phase {
            ScrollPhase::None => Self::None,
            ScrollPhase::Began => Self::Began,
            ScrollPhase::Touched => Self::Touched,
            ScrollPhase::Changed => Self::Changed,
            ScrollPhase::Ended => Self::Ended,
            ScrollPhase::Momentum => Self::Momentum,
            ScrollPhase::MomentumEnded => Self::MomentumEnded,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum WebSurfaceAction {
    #[default]
    None,
    /// What the user did, for `PageCommand::Input`.
    Input(wt::WebInputEvent),
    /// A wheel or trackpad scroll with its gesture phase, sent instead of
    /// `Input(WebInputEvent::Wheel)` once the host opts in with
    /// [`WebSurface::set_emit_wheel_actions`]. In CSS px from the surface's top-left corner.
    Wheel {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        phase: SurfaceScrollPhase,
        /// A discrete mouse wheel rather than a trackpad.
        is_mouse: bool,
    },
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

/// The viewport's scroll offset in `list`.
pub fn scroll_offset_of(list: &wt::DisplayList) -> wt::Point {
    list.root_scroll()
}

/// The breadth of the bars' tracks: their gutter's, or that of the overlay bars.
fn bar_breadth(list: &wt::DisplayList, view: wt::Size) -> f32 {
    let thickness = list.scrollbars.thickness;
    if thickness > 0.0 { thickness.min(view.width).min(view.height) } else { BAR_TRACK }
}

/// Where the tracks that show begin along the edges of `view`, and how long they are: across,
/// then down. Each leaves the corner free when the other one shows.
fn bar_tracks(list: &wt::DisplayList, view: wt::Size) -> [Option<(f32, f32)>; 2] {
    let (style, port, content) = (&list.scrollbars, list.scrollbars.port(list.viewport), list.content_size);
    let shows = |axis: usize, extent: f32| {
        let extent = if extent > 0.5 { extent } else { 0.0 };
        // An empty track shows only in a gutter: an overlay bar without a thumb is nothing.
        (extent > 0.0 || style.thickness > 0.0) && style.shows(axis, extent)
    };
    let (x, y) = (shows(0, content.width - port.width), shows(1, content.height - port.height));
    let breadth = bar_breadth(list, view);
    let corner = |other: bool| if other { breadth } else { 0.0 };
    [x.then(|| (corner(y && style.left), view.width - corner(y))), y.then(|| (0.0, view.height - corner(x)))]
}

/// The bars of a list scrolled to `scroll` on the edges of `track`: across, then down.
fn bars_of(list: &wt::DisplayList, scroll: wt::Point, track: wt::Size) -> [Option<BarGeom>; 2] {
    let (style, port, content) = (&list.scrollbars, list.scrollbars.port(list.viewport), list.content_size);
    let [x, y] = bar_tracks(list, track);
    let bar = |axis: usize, track: Option<(f32, f32)>, port: f32, content: f32, scroll: f32| {
        compute_bar_geom(port, content, scroll - style.min_scroll(axis, content - port), track?.1, BAR_MIN_THUMB)
    };
    [bar(0, x, port.width, content.width, scroll.x), bar(1, y, port.height, content.height, scroll.y)]
}

/// What happened when the compositor was offered a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPresentation {
    /// Keep a pending source's first picture due for a later display beat.
    Refused,
    /// Accepted by the store. A later visible recording will import it.
    Offscreen,
    /// Accepted by a recorded draw or a pending repaint.
    Visible,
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
    /// The installed scene's block ranges in this view. The blocks themselves stay shared.
    #[rust]
    scene_ink: Option<Rc<crate::layers::SceneInk>>,
    #[rust]
    opacity_changes: Vec<usize>,
    #[rust]
    surface_paths: std::cell::OnceCell<crate::surface_hit::SurfacePaths>,
    #[rust]
    spatial_index: Option<crate::spatial_plan::DisplayListSpatialIndex>,
    /// The `(structure_gen, zoom bits)` the shown list was installed with, `None` when its
    /// structure is unknown (a legacy install, a release or a clear).
    #[rust]
    spatial_structure_gen: Option<(u64, u32)>,
    /// Installs that updated the spatial index in place instead of rebuilding it.
    #[rust]
    spatial_reuse_count: u64,
    /// Scene installs that retained the visible list and refreshed only changed ink.
    #[rust]
    scene_reuse_count: u64,
    /// Scrolls go out as `WebSurfaceAction::Wheel` rather than `Input(Wheel)`.
    #[rust]
    emit_wheel_actions: bool,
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
    /// Density requested by a page zoom that immediately scaled the list.
    #[rust]
    zoom_dpi: Option<f32>,
    /// Local IME anchor inside the surface so macOS AppKit forwards keystrokes to `TextInput`.
    #[rust]
    ime_pos: Vec2d,
    /// An input method is composing text, told as `Composition*` inputs.
    #[rust]
    composing: bool,
    /// The viewport's scroll offset in the shown list.
    #[rust]
    scroll: wt::Point,
    /// The bar (0 across, 1 down) under the pointer.
    #[rust]
    bar_hover: Option<usize>,
    /// The bar being dragged and the fraction along its thumb where it was grabbed.
    #[rust]
    bar_drag: Option<(usize, f32)>,
    /// Draws still to time: `render_profile_snapshot` sets it, each draw takes one.
    #[rust]
    profile_draws: std::cell::Cell<u8>,
    /// The shown tab's async compositor; the host swaps it with the tab's on a tab switch.
    #[rust]
    compositor: CompositorState,
    #[rust]
    compositor_frame_wake: NextFrame,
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
    #[cfg(test)]
    pub(crate) fn cache_test_state(&mut self) -> (&mut DisplayListPainter, bool) {
        (&mut self.painter, self.spatial_index.is_some())
    }

    /// Shows `list` from the next draw on.
    pub fn set_display_list(&mut self, cx: &mut Cx, list: Rc<wt::DisplayList>) {
        if !self.display_list.as_ref().is_some_and(|cur| Rc::ptr_eq(cur, &list)) {
            self.spatial_structure_gen = None;
            let reuse = self.display_list.as_ref().zip(self.spatial_index.as_ref())
                .is_some_and(|(prev, index)| crate::spatial_plan::can_reuse_for_scroll_update(prev, &list, index));
            self.install(list, reuse);
        }
        self.redraw(cx);
    }

    /// Installs the visible ink and its provenance together. A scene has already culled its
    /// blocks, so no second spatial index of the flattened viewport is built.
    pub fn set_scene(&mut self, cx: &mut Cx, view: &crate::SceneView, viewport: wt::Rect) {
        use makepad_web_paint::{refresh_scene_properties, refresh_scene_visibility, SceneRefresh};
        let spatial = view.compositor().spatial();
        let head = view.compositor().culler().head();
        let selection = (view.compositor().visibility.clone(), viewport);
        let previous = self.scene_ink.as_mut().and_then(Rc::get_mut)
            .filter(|ink| (ink.head.placement_id, ink.head.doc_incarnation, ink.head.nav_epoch, ink.head.surface_id)
                == (head.placement_id, head.doc_incarnation, head.nav_epoch, head.surface_id))
            .zip(self.display_list.as_mut().and_then(Rc::get_mut));
        // A fade leaves the showing runs unchanged. Feed those very ranges
        // back into the wrapper walk, without a cull or a second index list.
        let same = previous.as_ref().is_some_and(|(ink, _)| ink.selection == selection
            && std::sync::Arc::ptr_eq(&ink.blocks, &spatial.scene().blocks));
        let show = (!same).then(|| spatial.visible_block_indices(viewport));
        if let Some((ink, list)) = previous {
            let refresh = match &show {
                Some(show) => refresh_scene_visibility(&spatial, view.fonts(), show, &ink.blocks, &mut ink.ranges,
                    list, &mut self.opacity_changes),
                None => refresh_scene_properties(&spatial, ink.ranges.iter().map(|&(_, i)| i), &ink.blocks, &ink.ranges,
                    list, &mut self.opacity_changes),
            };
            if refresh != SceneRefresh::Rebuild {
                ink.head = head;
                ink.selection = selection;
                ink.blocks = spatial.scene().blocks.clone();
                self.scene_reuse_count += 1;
                if refresh == SceneRefresh::Opacity {
                    for &slot in &self.opacity_changes {
                        let wt::DisplayItem::PushOpacity(alpha) = list.items[slot] else { unreachable!() };
                        self.painter.patch_opacity(slot, alpha);
                    }
                    // Even an offscreen change needs a current recording.
                    if !self.painter.refresh_opacity(cx, &self.resources, &self.opacity_changes) { self.redraw(cx); }
                    return;
                }
                let list = self.display_list.take().unwrap();
                self.install_view(list, false);
                self.redraw(cx);
                return;
            }
        }
        let mut ink = crate::layers::SceneInk {
            head,
            selection,
            blocks: spatial.scene().blocks.clone(),
            ranges: Vec::new(),
        };
        let show = show.unwrap_or_else(|| spatial.visible_block_indices(viewport));
        let list = makepad_web_paint::flatten_scene_with_blocks(&spatial, view.fonts(), show, |index, range| {
            ink.ranges.push((range.start, index));
        });
        self.spatial_structure_gen = None;
        self.spatial_index = None;
        self.scene_ink = Some(Rc::new(ink));
        self.install_view(Rc::new(list), false);
        self.redraw(cx);
    }

    /// Installs `list` with a runtime-supplied `structure_gen` and `zoom` factor.
    /// When `(structure_gen, zoom)` matches the previously installed list and item count
    /// matches, skips the O(N) `can_reuse_for_scroll_update` structural equality scan
    /// and calls `DisplayListSpatialIndex::apply_scroll_update` directly in O(N_fixed + N_sticky).
    pub fn set_display_list_with_gen(&mut self, cx: &mut Cx, list: Rc<wt::DisplayList>, structure_gen: u64, zoom: f32) {
        let key = Some((structure_gen, zoom.to_bits()));
        if self.spatial_structure_gen != key || !self.display_list.as_ref().is_some_and(|cur| Rc::ptr_eq(cur, &list)) {
            let reuse = self.spatial_structure_gen == key
                && self.display_list.as_ref().zip(self.spatial_index.as_ref()).is_some_and(|(prev, index)| {
                    prev.items.len() == list.items.len() && prev.viewport == list.viewport
                        && prev.content_size == list.content_size && prev.background == list.background
                        && index.follows_scroll_shift(&list.items)
                });
            self.spatial_structure_gen = key;
            self.compositor.layers.overrides.zoom_slot = usize::from((zoom - 1.).abs() >= 0.001);
            self.install(list, reuse);
            // The compositor's shown scroll is the installed list's (kept when it agrees).
            let (d, at) = (self.compositor.displayed_scroll, self.scroll);
            if (d.x * zoom - at.x).abs() > 0.01 || (d.y * zoom - at.y).abs() > 0.01 {
                self.compositor.set_displayed_scroll(wt::Point::new(at.x / zoom, at.y / zoom));
            }
        }
        self.redraw(cx);
    }

    /// Takes `list` as the shown one: updates the spatial index in place when `reuse`, else
    /// rebuilds it (long lists only).
    fn install(&mut self, list: Rc<wt::DisplayList>, reuse: bool) {
        self.scene_ink = None;
        self.install_view(list, reuse);
    }

    fn install_view(&mut self, list: Rc<wt::DisplayList>, reuse: bool) {
        if !reuse { self.surface_paths.take(); }
        self.scroll = scroll_offset_of(&list);
        match self.spatial_index.as_mut() {
            Some(index) if reuse => {
                index.apply_scroll_update(self.scroll, &list.items);
                self.spatial_reuse_count += 1;
            }
            _ => {
                self.spatial_index = (self.scene_ink.is_none() && list.items.len() >= 256)
                    .then(|| crate::spatial_plan::DisplayListSpatialIndex::build(&list));
            }
        }
        self.painter.invalidate_plan();
        self.display_list = Some(list);
    }

    pub fn reset_pinch(&mut self, cx: &mut Cx) {
        if self.compositor.layers.overrides.pinch.take().is_some() {
            self.painter.invalidate_plan();
            self.redraw(cx);
        }
    }

    /// The host scales the old list immediately while the page lays out at
    /// the new zoom. A change of drawable size or monitor takes precedence.
    pub fn begin_page_zoom(&mut self, zoom: f32) {
        self.zoom_dpi = self.reported.map(|(_, _, dpi)| dpi * zoom);
    }

    /// The shown tab's async compositor.
    pub fn compositor(&self) -> &CompositorState {
        &self.compositor
    }

    pub fn compositor_mut(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    /// Bind property slots after installing the accepted frame and its zoomed view.
    pub fn install_compositor_layers(&mut self, cx: &mut Cx, structure_gen: u64, slots: &[wt::display_list::CompositorLayerSlot<impl crate::compositor::LayerNode>]) -> bool {
        let Some((gen, zoom)) = self.spatial_structure_gen else { return false };
        let offset = usize::from((f32::from_bits(zoom) - 1.).abs() >= 0.001);
        if gen != structure_gen || !self.display_list.as_ref().zip(self.compositor.committed.as_ref())
            .is_some_and(|(view, frame)| view.items.len() == frame.display_list.items.len() + 2 * offset)
        { return false; }
        let Some(changed) = self.compositor.update_layers(structure_gen, slots) else { return false };
        // Acknowledgments of the same immutable list keep the recorded video draws.
        if !changed && self.compositor.layers.overrides.zoom_slot == offset { return true; }
        self.compositor.layers.overrides.zoom_slot = offset;
        self.painter.invalidate_plan();
        self.redraw(cx);
        true
    }

    pub fn install_compositor_animations(&mut self, structure_gen: u64, tracks: &[wt::display_list::CompositorAnimTrack]) -> bool {
        self.compositor.install_animations(structure_gen, tracks)
    }

    pub fn tick_compositor_animations(&mut self, cx: &mut Cx, vsync_ns: u64) -> bool {
        let changed = self.shows_compositor_frame() && self.compositor.tick_animations(vsync_ns);
        if changed { self.painter.invalidate_plan(); }
        let pictures = self.resources.tick_animated_images(cx, vsync_ns);
        if changed || pictures { self.redraw(cx); }
        self.schedule_compositor(cx);
        changed || pictures
    }

    fn schedule_compositor(&mut self, cx: &mut Cx) {
        let active = self.shows_compositor_frame() && self.compositor.animation_frame_needed();
        if (active || self.resources.has_animated_images()) && !cx.next_frame_is_pending(self.compositor_frame_wake) {
            self.compositor_frame_wake = cx.new_next_frame();
        }
    }

    fn shows_compositor_frame(&self) -> bool {
        self.compositor.committed.as_ref().is_some_and(|f|
            self.spatial_structure_gen.is_some_and(|(gen, _)| gen == f.structure_gen))
    }

    /// A wheel of `(dx, dy)` at `(x, y)` (the page's CSS px) that the compositor takes by
    /// itself when it can: the shown list scrolls now, in this event, and the host tells the
    /// site the new scroll. Otherwise the reason the page has to take it.
    pub fn apply_compositor_scroll(&mut self, cx: &mut Cx, x_css: f32, y_css: f32, dx_css: f32, dy_css: f32, zoom: f32) -> CompositorScrollResult {
        let wheel = self.compositor.wheel(x_css, y_css, dx_css, dy_css).and_then(|wheel| {
            if !wheel.offsets.is_empty() && (!self.shows_compositor_frame()
                || !self.spatial_structure_gen.is_some_and(|(_, z)| z == zoom.to_bits())) {
                return Err(ScrollFallbackReason::CannotShift);
            }
            if !self.shift_active_display_list(cx, wheel.target, zoom) {
                return Err(ScrollFallbackReason::CannotShift);
            }
            if !wheel.offsets.is_empty() {
                self.painter.invalidate_plan();
                self.redraw(cx);
            }
            Ok(wheel)
        });
        self.compositor.apply_wheel(wheel)
    }

    /// The caller resolves the CSS transform origin before updating the layer.
    pub fn set_layer_transform(&mut self, cx: &mut Cx, node: crate::LayoutNodeId, matrix: [f32; 6]) -> bool {
        if !self.shows_compositor_frame() || !self.compositor.set_layer_transform(node, matrix) { return false; }
        self.painter.invalidate_plan();
        self.redraw(cx);
        true
    }

    pub fn set_layer_opacity(&mut self, cx: &mut Cx, node: crate::LayoutNodeId, opacity: f32) -> bool {
        if !self.shows_compositor_frame() || !self.compositor.set_layer_opacity(node, opacity) { return false; }
        self.opacity_changes.clear();
        let zoom_slot = self.compositor.layers.overrides.zoom_slot;
        for &i in self.compositor.opacity_slots(node) {
            self.painter.patch_opacity(i + zoom_slot, opacity);
            self.opacity_changes.push(i + zoom_slot);
        }
        if !self.painter.refresh_opacity(cx, &self.resources, &self.opacity_changes) { self.redraw(cx); }
        true
    }

    /// Takes in a committed frame of the shown tab ([`CompositorState::on_frame_committed`]).
    /// A frame that carries the list already shown moves it to the frame's scroll here; a new
    /// list is the host's to install, shifted to the returned scroll. When the move fails,
    /// `displayed_scroll` stays where the shown list is, so the host installs it afresh.
    pub fn install_compositor_frame(&mut self, cx: &mut Cx, frame: CompositorFrame, zoom: f32) -> FrameInstallAction {
        let same_list = self.compositor.committed.as_ref().is_some_and(|c| c.frame_rev == frame.frame_rev);
        let patched = !self.compositor.layers.overrides.values.is_empty();
        let shown = self.compositor.displayed_scroll;
        let action = self.compositor.on_frame_committed(frame);
        if patched && self.compositor.layers.overrides.values.is_empty() {
            self.painter.invalidate_plan();
            self.redraw(cx);
        }
        if let (true, FrameInstallAction::Install { scroll, .. }) = (same_list, action) {
            if !self.shift_active_display_list(cx, scroll, zoom) { self.compositor.set_displayed_scroll(shown); }
        }
        action
    }

    /// Once the caller has verified the same immutable base, applies its opacity
    /// overrides in O(touched slots) while the surface owns the list. A mismatched
    /// generation, zoom or scroll leaves it untouched for a full install.
    pub fn patch_display_list_opacity(&mut self, cx: &mut Cx, previous_gen: u64, zoom: f32, values: &[(usize, f32)]) -> bool {
        let Some(frame) = &self.compositor.committed else { return false };
        let Some(shown) = self.display_list.as_mut() else { return false };
        let offset = usize::from((zoom - 1.0).abs() >= 0.001);
        let scroll = self.compositor.displayed_scroll;
        if self.spatial_structure_gen != Some((previous_gen, zoom.to_bits()))
            || self.scroll != wt::Point::new(scroll.x * zoom, scroll.y * zoom)
            || shown.items.len() != frame.display_list.items.len() + 2 * offset
            || values.is_empty() || values.iter().any(|&(i, value)| {
                !(0.0..=1.0).contains(&value) || !matches!(frame.display_list.items.get(i), Some(wt::DisplayItem::PushOpacity(_)))
                    || !matches!(shown.items.get(i + offset), Some(wt::DisplayItem::PushOpacity(_)))
            })
        { return false; }
        self.opacity_changes.clear();
        for &(i, opacity) in values {
            let slot = i + offset;
            let wt::DisplayItem::PushOpacity(old) = shown.items[slot] else { unreachable!() };
            if old == opacity { continue; }
            Rc::make_mut(shown).items[slot] = wt::DisplayItem::PushOpacity(opacity);
            self.painter.patch_opacity(slot, opacity);
            self.opacity_changes.push(slot);
        }
        self.spatial_structure_gen = Some((frame.structure_gen, zoom.to_bits()));
        if self.spatial_index.is_some() { self.spatial_reuse_count += 1; }
        if !self.opacity_changes.is_empty() && !self.painter.refresh_opacity(cx, &self.resources, &self.opacity_changes) {
            self.redraw(cx);
        }
        true
    }

    /// Moves the shown list's root scroll, with its fixed and sticky boxes, to `new_scroll_css`
    /// in place (by the committed frame's shift plan; zoomed lists keep their one scale
    /// transform at index 1): O(1 + fixed + sticky), no copy while the surface alone holds
    /// the list; `displayed_scroll` follows. False when the list is not of the committed
    /// frame's shape (it is left as it was).
    pub fn shift_active_display_list(&mut self, cx: &mut Cx, new_scroll_css: wt::Point, zoom: f32) -> bool {
        let Some(plan) = self.compositor.committed.as_ref().filter(|c| c.can_shift_scroll).map(|c| c.shift_plan.clone()) else { return false };
        let Some(shown) = self.display_list.as_mut() else { return false };
        let scroll = wt::Point::new(new_scroll_css.x * zoom, new_scroll_css.y * zoom);
        if self.scroll == scroll {
            self.compositor.set_displayed_scroll(new_scroll_css);
            return true;
        }
        self.painter.invalidate_plan();
        let list = Rc::make_mut(shown);
        let index_offset = usize::from((zoom - 1.0).abs() >= 0.001);
        if !makepad_web_paint::shift_display_list_root_scroll(list, &plan, index_offset, new_scroll_css, zoom) {
            return false;
        }
        self.scroll = scroll;
        self.compositor.set_displayed_scroll(new_scroll_css);
        match self.spatial_index.as_mut() {
            Some(index) if index.follows_scroll_shift(&list.items) => index.apply_scroll_update(scroll, &list.items),
            Some(_) => self.spatial_index = Some(crate::spatial_plan::DisplayListSpatialIndex::build(list)),
            None => {}
        }
        self.redraw(cx);
        true
    }

    /// How many installs updated the spatial index in place instead of rebuilding it.
    pub fn spatial_reuse_count(&self) -> u64 {
        self.spatial_reuse_count
    }

    pub fn scene_reuse_count(&self) -> u64 {
        self.scene_reuse_count
    }

    /// Reports scrolls as `WebSurfaceAction::Wheel` (with phase and device) instead of
    /// `WebSurfaceAction::Input(WebInputEvent::Wheel)`. Off by default.
    pub fn set_emit_wheel_actions(&mut self, enable: bool) {
        self.emit_wheel_actions = enable;
    }

    pub fn hit_surface(&self, point: wt::Point) -> Option<crate::SurfaceHit> {
        if !self.resources.has_embedded_surfaces() { return None; }
        let list = self.display_list.as_ref()?;
        // A child can register after the scene arrived. Avoid walking every
        // new visible list on pages where input never targets a child.
        let paths = self.surface_paths.get_or_init(|| crate::surface_hit::SurfacePaths::build(list));
        let empty = Default::default();
        let overrides = if self.shows_compositor_frame() { &self.compositor.layers.overrides } else { &empty };
        paths.hit(list, &self.resources, point, overrides)
    }

    pub fn display_list(&self) -> Option<&Rc<wt::DisplayList>> {
        self.display_list.as_ref()
    }

    /// Releases the kept GPU layers and cached SVG textures and repaints them when next shown.
    pub fn release_layers(&mut self, cx: &mut Cx) {
        self.painter.clear_document(cx, self.resources.clear_generation());
        self.zoom_dpi = None;
        // Another tab's list may come next under the same structure generation.
        self.spatial_structure_gen = None;
        self.redraw(cx);
    }

    /// Removes an SVG resource and frees its cached GPU meshes and Tier-2 raster textures.
    pub fn remove_svg(&mut self, handle: wt::SvgHandle) {
        self.resources.remove_svg(handle);
        self.painter.remove_svg(handle);
    }

    /// Shows the bare ground again until the next list.
    pub fn clear_display_list(&mut self, cx: &mut Cx) {
        self.painter.clear_document(cx, self.resources.clear_generation());
        self.zoom_dpi = None;
        self.display_list = None;
        self.scene_ink = None;
        self.surface_paths = Default::default();
        self.spatial_index = None;
        self.spatial_structure_gen = None;
        (self.scroll, self.bar_hover, self.bar_drag) = (wt::Point::ZERO, None, None);
        self.redraw(cx);
    }

    /// Discards the document and its CPU and GPU resources.
    pub fn clear_with_cx(&mut self, cx: &mut Cx) {
        self.resources.clear_with_cx(cx);
        self.clear_display_list(cx);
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

    /// Offscreen pictures replace the decoder backing without generating any
    /// upload or import commands. Showing the item again imports its latest frame.
    /// Call [`Self::redraw_video`] after a visible upload.
    pub fn offer_video_frame(&mut self, cx: &mut Cx, id: wt::VideoHandle, frame: wt::media::VideoFrameSurface) -> VideoPresentation {
        if self.display_list.is_none() || self.painter.offscreen(cx, wt::ExternalSurfaceId::Video(id)) {
            if !self.resources.defer_video_frame(cx, id, frame) { return VideoPresentation::Refused; }
            self.painter.refresh_stats.offscreen += 1;
            return VideoPresentation::Offscreen;
        }
        if !self.resources.put_video_frame(cx, id, frame) { return VideoPresentation::Refused; }
        VideoPresentation::Visible
    }

    /// A frame of an installed picture can rebind its recorded draws in place.
    pub fn redraw_video(&mut self, cx: &mut Cx, handle: wt::VideoHandle) {
        self.refresh_surface(cx, wt::ExternalSurfaceId::Video(handle));
    }

    /// Hold this canvas's backing until the next visible paint.
    pub fn defer_canvas_upload(&mut self, cx: &Cx, handle: wt::CanvasHandle) -> bool {
        let hidden = self.display_list.is_none() || self.painter.offscreen(cx, wt::ExternalSurfaceId::Canvas(handle));
        if hidden { self.painter.refresh_stats.offscreen += 1; }
        hidden
    }

    pub fn redraw_canvas(&mut self, cx: &mut Cx, handle: wt::CanvasHandle) {
        self.refresh_surface(cx, wt::ExternalSurfaceId::Canvas(handle));
    }

    fn will_redraw(&self, cx: &Cx) -> bool {
        self.draw_bg.area().draw_list_id().is_some_and(|list| !cx.draw_lists.is_id_freed(list)
            && cx.new_draw_event.draw_list_will_redraw(cx, list))
    }

    /// Without another scheduled wake, poll the last GPU reads on the next beat.
    /// A pending draw can release the last recording of a page being closed.
    pub fn retirement_beat_due(&self, cx: &Cx) -> bool {
        cx.get_global_ref::<crate::SurfaceRetirement<crate::SurfacePicture>>()
            .is_some_and(|queue| queue.needs_beat() || (queue.waiting() != 0 && self.will_redraw(cx)))
    }

    fn refresh_surface(&mut self, cx: &mut Cx, id: wt::ExternalSurfaceId) {
        if self.display_list.is_none() {
            self.painter.refresh_stats.offscreen += 1;
            return;
        }
        if !self.painter.refresh_surface(cx, &mut self.resources, id) {
            if self.will_redraw(cx) {
                self.painter.refresh_stats.pending += 1;
                return;
            }
            self.painter.refresh_stats.redraws_requested += 1;
            self.redraw(cx);
        }
    }

    /// Cumulative scene effect reuse and the bytes of targets currently retained.
    pub fn effect_cache_stats(&self) -> (crate::EffectCacheStats, u64) {
        self.painter.layers.effect_stats()
    }

    pub fn layer_memory_stats(&self) -> crate::LayerMemoryStats {
        self.painter.layers.memory_stats()
    }

    /// Gesture boundaries let the renderer release idle scratch targets
    /// without scheduling a cleanup frame or interrupting a pending paint.
    pub fn set_scroll_gesture_active(&mut self, cx: &mut Cx, active: bool) {
        let pending = !active && self.will_redraw(cx);
        self.painter.layers.scroll_gesture(cx, active, pending);
    }

    pub fn surface_refresh_stats(&self) -> crate::SurfaceRefreshStats {
        self.painter.refresh_stats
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

    /// What the last draw cost and how the renderer's caches are doing.
    ///
    /// Reading a snapshot is what turns paint timing on: it arms the next two draws, so a
    /// caller that reads one after every draw (DevTools, while its Performance tab shows) gets
    /// the plan and draw times of each, and a surface nobody reads never reads the clock.
    /// The times are zero until an armed draw has run. The cache counts are cumulative.
    pub fn render_profile_snapshot(&self) -> RenderProfileSnapshot {
        self.profile_draws.set(2);
        let [paint_plan_us, draw_submit_us] = self.painter.last_times;
        let [glyph_width_cache, font_metrics_cache, font_style_cache] = self.painter.fonts.cache_counters();
        RenderProfileSnapshot {
            paint_plan_us,
            draw_submit_us,
            total_raster_us: paint_plan_us.saturating_add(draw_submit_us),
            paint_stats: self.paint_stats(),
            glyph_width_cache,
            font_metrics_cache,
            font_style_cache,
            image_cache: self.resources.image_cache_counter(),
            svg_raster_cache: self.painter.svg_raster_counter(),
            web_fonts_loaded: self.resources.web_font_count() as u32,
        }
    }

    fn input(&self, cx: &mut Cx, input: wt::WebInputEvent) {
        cx.widget_action(self.uid, WebSurfaceAction::Input(input));
    }

    /// The drawable bounds the page and positions its scrollbars. The scroll
    /// range stays in page coordinates until the site commits its reflow.
    fn viewport(&self, list: &wt::DisplayList) -> wt::Size {
        let Some((w, h, _)) = self.reported else { return list.viewport };
        let Some(frame) = &self.compositor.committed else { return list.viewport };
        if !(w > 0. && h > 0. && w.is_finite() && h.is_finite() && list.viewport.width > 0. && list.viewport.height > 0.) {
            return list.viewport;
        }
        if self.zoom_dpi.is_some_and(|dpi| frame.dpi != dpi) { return list.viewport; }
        wt::Size::new(w, h)
    }

    fn report_viewport(&mut self, cx: &mut Cx, size: (f32, f32, f32)) {
        if self.reported != Some(size) {
            self.reported = Some(size);
            self.zoom_dpi = None;
            self.painter.invalidate_plan();
            self.input(cx, wt::WebInputEvent::Resize { width: size.0, height: size.1, dpi: size.2 });
        }
    }

    fn input_transform(&self) -> Affine {
        self.compositor.layers.overrides.pinch.and_then(|m| Affine::from_array(m).invert()).unwrap_or(Affine::IDENTITY)
    }

    fn bars(&self) -> [Option<BarGeom>; 2] {
        let Some(list) = &self.display_list else { return [None; 2] };
        bars_of(list, self.scroll, self.viewport(list))
    }

    /// The bar whose track holds the point `(x, y)` of the surface: 0 across, 1 down. A thin
    /// track is as easy to catch as any other.
    fn bar_at(&self, x: f32, y: f32) -> Option<usize> {
        let list = self.display_list.as_ref()?;
        let view = self.viewport(list);
        let reach = bar_breadth(list, view).max(BAR_TRACK);
        let (bars, tracks) = (self.bars(), bar_tracks(list, view));
        let on = |axis: usize, along: f32, off: f32| bars[axis].is_some() && (0.0..=reach).contains(&off)
            && tracks[axis].is_some_and(|(start, len)| along >= start && along <= start + len);
        if on(1, y, if list.scrollbars.left { x } else { view.width - x }) {
            Some(1)
        } else if on(0, x, view.height - y) {
            Some(0)
        } else {
            None
        }
    }

    /// `along` the surface as a length down the track of `axis`.
    fn on_track(&self, axis: usize, along: f32) -> f32 {
        let start = self.display_list.as_ref().and_then(|list| bar_tracks(list, self.viewport(list))[axis]).map_or(0.0, |(start, _)| start);
        along - start
    }

    fn set_bar_hover(&mut self, cx: &mut Cx, bar: Option<usize>) {
        if self.bar_hover != bar {
            self.bar_hover = bar;
            self.redraw(cx);
        }
    }

    /// A press on bar `axis`, `along` px down the surface. On the thumb it takes the thumb where
    /// it is; on the track it brings the middle of the thumb under the pointer. Either way the
    /// thumb then follows the pointer until the release.
    fn press_bar(&mut self, cx: &mut Cx, axis: usize, along: f32) {
        let Some(bar) = self.bars()[axis] else { return };
        let at = self.on_track(axis, along) - bar.thumb_pos;
        let on_thumb = (0.0..=bar.thumb_len).contains(&at);
        self.bar_drag = Some((axis, if on_thumb { at / bar.thumb_len } else { 0.5 }));
        if !on_thumb {
            self.drag_bar(cx, along);
        }
        self.redraw(cx);
    }

    /// Asks for the scroll offset that keeps the held thumb under the pointer, `along` px down
    /// the surface.
    fn drag_bar(&mut self, cx: &mut Cx, along: f32) {
        let Some((axis, grab)) = self.bar_drag else { return };
        let Some(bar) = self.bars()[axis] else { return };
        let min = self.display_list.as_ref().map_or(0.0, |list| list.scrollbars.min_scroll(axis, bar.max_scroll));
        let to = min + bar.scroll_at(self.on_track(axis, along) - grab * bar.thumb_len);
        let (x, y) = if axis == 0 { (to, self.scroll.y) } else { (self.scroll.x, to) };
        cx.widget_action(self.uid, WebSurfaceAction::ScrollTo { x, y });
    }

    /// Draws the bars over the page whose top-left corner is at `origin`: a pill for each thumb,
    /// broader under the pointer or in the hand. A page that sets `scrollbar-color` gets its two
    /// colors and nothing else. Any other gets a grey thumb with a hairline that is dark on a
    /// light page and light on a dark one, so it shows on both, and a track while it is lit.
    fn draw_bars(&mut self, cx: &mut Cx2d, origin: Vec2d, list: &wt::DisplayList) {
        let (view, bg, style) = (self.viewport(list), list.background, &list.scrollbars);
        let (bars, tracks) = (self.bars(), bar_tracks(list, view));
        if tracks == [None; 2] {
            return;
        }
        let (left, top) = (origin.x as f32, origin.y as f32);
        let light_page = bg.a == 0 || 0.2126 * bg.r as f32 + 0.7152 * bg.g as f32 + 0.0722 * bg.b as f32 > 127.5;
        let rim = if light_page { vec4(0.0, 0.0, 0.0, 0.3) } else { vec4(0.4, 0.4, 0.4, 0.4) };
        let grey = |alpha: f32| vec4(0.5 * alpha, 0.5 * alpha, 0.5 * alpha, alpha);
        let track_breadth = bar_breadth(list, view);
        let narrow = (track_breadth * 0.5).max(4.0).min(track_breadth);
        let wide = (track_breadth * 2.0 / 3.0).max(5.0).min(track_breadth);
        let draw = &mut self.painter.draw_box;
        // Over everything the page drew, whatever shader drew it last.
        draw.new_draw_call(cx);
        for axis in 0..2 {
            let Some((start, track_len)) = tracks[axis] else { continue };
            let held = self.bar_drag.is_some_and(|(dragged, _)| dragged == axis);
            let lit = held || (self.bar_drag.is_none() && self.bar_hover == Some(axis));
            let (breadth, alpha) = if held { (wide, 0.92) } else if lit { (wide, 0.78) } else { (narrow, 0.55) };
            // A stretch of the bar, `breadth` px broad and centred in the track.
            let place = |pos: f32, len: f32, breadth: f32| {
                let inset = (track_breadth - breadth) * 0.5;
                if axis == 0 {
                    wt::Rect::new(left + start + pos, top + view.height - track_breadth + inset, len, breadth)
                } else {
                    let edge = if style.left { 0.0 } else { view.width - track_breadth };
                    wt::Rect::new(left + edge + inset, top + start + pos, breadth, len)
                }
            };
            let track = match style.colors {
                Some([_, track]) => premultiplied(track, 1.0),
                None => grey(if lit { 0.16 } else { 0.0 }),
            };
            if track.w > 0.0 {
                draw.draw_fill(cx, Affine::IDENTITY, place(0.0, track_len, track_breadth), wt::BorderRadii::ZERO, track, None);
            }
            let Some(bar) = bars[axis] else { continue };
            let thumb = place(bar.thumb_pos + 1.0, (bar.thumb_len - 2.0).max(0.0), breadth);
            let radii = wt::BorderRadii::all(breadth * 0.5);
            if let Some([color, _]) = style.colors {
                draw.draw_fill(cx, Affine::IDENTITY, thumb, radii, premultiplied(color, 1.0), None);
                continue;
            }
            draw.draw_fill(cx, Affine::IDENTITY, thumb, radii, grey(alpha), None);
            draw.draw_border(cx, Affine::IDENTITY, thumb, radii, wt::EdgeSizes::all(1.0), [rim; 4], [wt::BorderStyle::Solid; 4], None);
        }
    }
}

impl Widget for WebSurface {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if matches!(event, Event::GpuPressure(p) if p.failed || p.wanted_mb != 0) {
            // Release recordings as well as the store's references. The next
            // paint restores only visible pictures from the retained sources.
            self.painter.clear_document(cx, self.resources.clear_generation());
            self.resources.shed_background_memory();
            self.redraw(cx);
        }
        if let Some(frame) = self.compositor_frame_wake.is_event(event) {
            let time = (frame.time * 1e9) as u64;
            self.tick_compositor_animations(cx, time);
        }
        let area = self.draw_bg.area();
        let hit = event.hits(cx, area);
        if matches!(hit, Hit::Nothing) {
            return;
        }
        let origin = area.rect(cx).pos;
        let input = self.input_transform();
        let surface = |abs: Vec2d| ((abs.x - origin.x) as f32, (abs.y - origin.y) as f32);
        let local = |abs: Vec2d| {
            let (x, y) = surface(abs);
            (x * input.a + input.tx, y * input.d + input.ty)
        };
        match hit {
            Hit::FingerPinch(e) => {
                if let Some(list) = &self.display_list {
                    let (x, y) = surface(e.abs);
                    let focus = wt::Point::new(x, y);
                    self.compositor.pinch(focus, e.scale as f32, list.viewport);
                    self.painter.invalidate_plan();
                    self.redraw(cx);
                }
            }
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
                let (u, v) = surface(e.abs);
                let (bar, was_on_bar) = (self.bar_at(u, v), self.bar_hover.is_some());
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
                let (u, v) = surface(e.abs);
                if let Some(axis) = self.bar_at(u, v) {
                    return self.press_bar(cx, axis, if axis == 0 { u } else { v });
                }
                cx.set_key_focus_from_user(area);
                self.ime_pos = dvec2(u as f64, v as f64);
                cx.show_text_ime(area, self.ime_pos);
                let clicks = e.tap_count.clamp(1, u8::MAX as u32) as u8;
                self.input(cx, wt::WebInputEvent::MouseDown { x, y, button: dom_button(&e.device), clicks });
            }
            Hit::FingerMove(e) => {
                let (x, y) = local(e.abs);
                // The held thumb follows the pointer wherever it goes, off the bar too.
                if let Some((axis, _)) = self.bar_drag {
                    let (u, v) = surface(e.abs);
                    return self.drag_bar(cx, if axis == 0 { u } else { v });
                }
                self.input(cx, wt::WebInputEvent::MouseMove { x, y });
            }
            Hit::FingerUp(e) => {
                let (x, y) = local(e.abs);
                if self.bar_drag.take().is_some() {
                    let (u, v) = surface(e.abs);
                    self.bar_hover = self.bar_at(u, v);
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
                let (dx, dy) = (scroll.x as f32 * input.a, scroll.y as f32 * input.d);
                if !self.emit_wheel_actions {
                    return self.input(cx, wt::WebInputEvent::Wheel { x, y, dx, dy });
                }
                // The finger event names every scroll a mouse's; the window event knows.
                let is_mouse = match event {
                    Event::Scroll(event) => event.is_mouse,
                    _ => e.phase == ScrollPhase::None,
                };
                let phase = e.phase.into();
                cx.widget_action(self.uid, WebSurfaceAction::Wheel { x, y, dx, dy, phase, is_mouse });
            }
            Hit::KeyDown(e) => {
                // A page moves its own focus on Tab, so the keyboard stays with it wherever the
                // window's tab stops would take it.
                if e.key_code == KeyCode::Tab && !(e.modifiers.control || e.modifiers.logo || e.modifiers.alt) {
                    cx.set_key_focus(area);
                }
                self.input(cx, key_input(&e, true))
            }
            Hit::KeyUp(e) => self.input(cx, key_input(&e, false)),
            Hit::TextInput(e) if e.was_paste => {
                self.input(cx, wt::WebInputEvent::Paste { text: Some(e.input), html: None, png: None });
            }
            Hit::TextInput(e) if e.composition.is_some() => {
                if !std::mem::replace(&mut self.composing, true) {
                    self.input(cx, wt::WebInputEvent::CompositionStart);
                }
                self.input(cx, wt::WebInputEvent::CompositionUpdate { text: e.input });
            }
            Hit::TextInput(e) if std::mem::take(&mut self.composing) => {
                self.input(cx, wt::WebInputEvent::CompositionEnd { text: e.input });
            }
            Hit::TextInput(e) => {
                if !e.input.is_empty() {
                    self.input(cx, wt::WebInputEvent::TextInput { text: e.input });
                }
            }
            // The page writes the clipboard itself, through its host's `ClipboardHost`.
            Hit::TextCopy(_) => self.input(cx, wt::WebInputEvent::Copy),
            Hit::TextCut(_) => self.input(cx, wt::WebInputEvent::Cut),
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let ground = self.draw_bg.color;
        let size = cx.peek_walk_turtle(walk).size;
        let hidden = self.display_list.as_ref().is_some_and(|list| {
            let page = self.viewport(list);
            list.background.a == 255 && f64::from(page.width) >= size.x && f64::from(page.height) >= size.y
        });
        let rect = if hidden {
            // The page paints over all of it. The area still takes the input.
            let mut area = self.draw_bg.area();
            let rect = cx.walk_turtle_with_area(&mut area, walk);
            self.draw_bg.draw_vars.area = area;
            rect
        } else {
            if self.display_list.is_some() {
                self.draw_bg.color = vec4(1.0, 1.0, 1.0, 1.0);
            }
            self.draw_bg.draw_walk(cx, walk)
        };
        self.draw_bg.color = ground;
        let size = (rect.size.x as f32, rect.size.y as f32, cx.current_dpi_factor() as f32);
        self.report_viewport(cx, size);
        self.schedule_compositor(cx);
        if let Some(list) = self.display_list.clone() {
            let armed = self.profile_draws.get();
            self.painter.profile_timing = armed > 0;
            self.profile_draws.set(armed.saturating_sub(1));
            use crate::layers::SharedList;
            let mut viewport_layers = crate::compositor::CompositorLayers::default();
            viewport_layers.overrides.pinch = self.compositor.layers.overrides.pinch;
            let viewport = PaintViewport { target: self.viewport(&list), committed: list.viewport };
            let surface = match (&self.compositor.committed, self.spatial_structure_gen) {
                (Some(frame), Some((gen, zoom))) if frame.structure_gen == gen => {
                    let layers = &mut self.compositor.layers;
                    layers.overrides.zoom_slot = usize::from((f32::from_bits(zoom) - 1.).abs() >= 0.001);
                    (SharedList::Frame(frame.display_list.clone(), layers.overrides.zoom_slot), layers)
                }
                _ => (match &self.scene_ink {
                    Some(ink) => SharedList::Scene(ink.clone()),
                    None => SharedList::View(list.clone()),
                }, &mut viewport_layers),
            };
            self.painter.paint_list(cx, rect.pos, viewport, &list, self.spatial_index.as_ref(), &mut self.resources, Some(surface));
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

    pub fn set_display_list_with_gen(&self, cx: &mut Cx, list: Rc<wt::DisplayList>, structure_gen: u64, zoom: f32) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_display_list_with_gen(cx, list, structure_gen, zoom);
        }
    }

    pub fn set_emit_wheel_actions(&self, enable: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_emit_wheel_actions(enable);
        }
    }

    /// `WebSurface::spatial_reuse_count`, or zero when the surface is gone.
    pub fn spatial_reuse_count(&self) -> u64 {
        self.borrow().map_or(0, |inner| inner.spatial_reuse_count())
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

    /// `WebSurface::render_profile_snapshot` of the surface, or zeros when it is gone.
    pub fn render_profile_snapshot(&self) -> RenderProfileSnapshot {
        self.borrow().map(|inner| inner.render_profile_snapshot()).unwrap_or_default()
    }
}

#[cfg(test)]
#[path = "web_surface_tests.rs"]
mod tests;
