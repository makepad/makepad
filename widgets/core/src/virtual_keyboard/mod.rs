//! The renderstack virtual keyboard: the soft keyboard every Makepad app gets on a touch browser
//! (and on a desktop with `MAKEPAD_VIRTUAL_KEYBOARD=1`), drawn by the GPU in the window's own
//! overlay instead of a DOM `<input>`.
//!
//! The pure parts (geometry, dictionary, emoji pages and the gesture engine) live in the
//! submodules; `render` draws it. [`VirtualKeyboard`] is what `Window` owns: it opens and
//! closes with the focused text field (`Cx`'s IME mirror), slides in and out, takes the
//! touches and clicks that land on it before the window's body sees them, and turns what the
//! engine types into the same events a platform keyboard sends (`TextInput`, key presses,
//! `TextRangeReplace`, `ImeAction`), queued with `Cx::push_synthetic_event`.
//!
//! It costs nothing while closed: no layout, no draw list, no timer, no event work beyond a
//! flag check.

pub mod emoji;
pub mod engine;
pub mod layout;
pub mod predict;
pub mod render;

#[cfg(test)]
mod tests;

pub use emoji::{EmojiCategory, EMOJI_CATEGORIES};
pub use engine::{KeyboardEngine, PanelMode, PressView, ShiftState, VirtualKeyboardOutput};
pub use layout::{
    compute_docked_metrics, compute_metrics, flick_direction, key_at, layout_layer, EmojiPanelLayout, FlickAction, FlickDir,
    KeyKind, KeyRect, KeyboardDock, KeyboardMetrics, Layer as VirtualKeyboardLayer,
};
pub use predict::{InlineKind, InlineOffer, Predictor};
pub use render::{script_mod, DrawKeyboardBackdrop, DrawVirtualKeyboardKey};

use crate::makepad_platform::display_context::FoldHinge;
use crate::makepad_platform::event::{Ease, TouchState, TouchUpdateEvent};
use crate::makepad_draw::*;
use std::collections::HashSet;

/// The slide up, and the slide down.
pub const OPEN_SECS: f64 = 0.18;
pub const CLOSE_SECS: f64 = 0.16;
const SLIDE_EASE: Ease = Ease::OutCubic;
/// The engine's pointer id for the mouse; touches use their platform uid.
const MOUSE_ID: u64 = u64::MAX;

/// Where the keyboard's slide is. `from` is the shown fraction the slide started at (a close
/// that turns back into an open starts part way up); `elapsed` counts the frames' own clock
/// from the slide's first frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum VirtualKeyboardAnim {
    #[default]
    Closed,
    Opening { from: f64, elapsed: f64, last_frame: Option<f64> },
    Open,
    Closing { from: f64, elapsed: f64, last_frame: Option<f64> },
}

/// What `Window` does with an event after the keyboard saw it.
#[derive(Debug)]
pub enum InterceptResult {
    /// Not the keyboard's: the window's body gets it as it is.
    NotHandled,
    /// All the keyboard's: the body never sees it.
    Consumed,
    /// A touch update with fingers on the keyboard and elsewhere: the body gets this copy,
    /// which holds only the others.
    Filtered(Event),
}

#[derive(Script, ScriptHook)]
pub struct VirtualKeyboard {
    #[live]
    draw_list: DrawList2d,
    #[live]
    draw_backdrop: DrawKeyboardBackdrop,
    #[live]
    draw_key: DrawVirtualKeyboardKey,
    #[live]
    draw_key_label: DrawText,
    #[live]
    draw_key_bold: DrawText,
    #[live]
    draw_key_hint: DrawText,
    /// The opaque face of a floating surface (preview bubble, flick wheel).
    #[live]
    color_surface: Vec4f,
    /// Letter and space keys, and any key while lit (pressed).
    #[live]
    color_key: Vec4f,
    #[live]
    color_key_lit: Vec4f,
    /// Shift, backspace, the layer keys.
    #[live]
    color_modifier: Vec4f,
    /// The send key's face and the newline key's label.
    #[live]
    color_primary: Vec4f,
    #[live]
    color_on_primary: Vec4f,
    /// The `@` flick key.
    #[live]
    color_teal: Vec4f,
    #[live]
    color_teal_border: Vec4f,
    #[live]
    color_border: Vec4f,
    #[live]
    color_label: Vec4f,
    #[live]
    color_hint: Vec4f,

    #[rust]
    engine: KeyboardEngine,
    #[rust]
    anim_state: VirtualKeyboardAnim,
    #[rust]
    next_frame: NextFrame,
    /// Hold, repeat and caret-scrub timers of the engine, one at a time (the earliest due).
    #[rust]
    repeat_timer: Timer,
    /// Touches that landed on the keyboard; theirs until they lift.
    #[rust]
    active_touches: HashSet<u64>,
    #[rust]
    mouse_down_inside: bool,
    /// Where the keyboard is on the window now, for hit testing; empty while closed or closing.
    #[rust]
    last_rect: Rect,
    #[rust]
    viewport: Vec2d,
    #[rust]
    safe_area: SafeAreaInsets,
    /// At the bottom, or in the bottom segment of a fold bent along a horizontal crease.
    #[rust]
    dock: KeyboardDock,
    /// The clipboard read a Paste asked for (`Cx::read_clipboard`), 0 for none.
    #[rust]
    paste_read: u64,
    /// The suggestion chips last drawn, with the word each puts in.
    #[rust]
    chips: Vec<(Rect, String)>,
    /// Pointers pressed on the suggestion strip, with the chip each landed on.
    #[rust]
    chip_presses: Vec<(u64, Option<usize>)>,
    /// The list holds a drawn keyboard, which a close has to clear.
    #[rust]
    drawn: bool,
    /// The list has been drawn once, so redrawing it redraws the window.
    #[rust]
    ever_drawn: bool,
    /// The field, its text revision and the vocabulary the engine last took.
    #[rust]
    context_key: Option<(crate::makepad_platform::ime::TextInputConfig, Option<u64>, u64)>,
}

/// The modifiers that make a backspace delete a word in `TextInput`: Alt on Apple's
/// platforms and the web, Control elsewhere.
fn word_delete_modifiers() -> KeyModifiers {
    if cfg!(any(target_arch = "wasm32", target_vendor = "apple")) {
        KeyModifiers { alt: true, ..Default::default() }
    } else {
        KeyModifiers { control: true, ..Default::default() }
    }
}

/// The focused field syncs its text with `Cx::sync_ime_state`: the IME mirror's text belongs to
/// it (`ime_text_synced_area == ime_area`, with the field holding the key focus).

impl VirtualKeyboard {
    /// True from the moment the keyboard starts to open until it has slid out.
    pub fn is_active(&self) -> bool {
        self.anim_state != VirtualKeyboardAnim::Closed
    }

    pub fn anim_state(&self) -> VirtualKeyboardAnim {
        self.anim_state
    }

    pub fn engine(&self) -> &KeyboardEngine {
        &self.engine
    }

    /// Where the keyboard is on the window, empty while it is closed or closing.
    pub fn rect(&self) -> Rect {
        self.last_rect
    }

    fn shown_fraction(&self) -> f64 {
        match self.anim_state {
            VirtualKeyboardAnim::Closed => 0.0,
            VirtualKeyboardAnim::Open => 1.0,
            VirtualKeyboardAnim::Opening { from, elapsed, .. } => {
                let t = (elapsed / (OPEN_SECS * (1.0 - from)).max(1e-6)).clamp(0.0, 1.0);
                from + (1.0 - from) * SLIDE_EASE.map(t)
            }
            VirtualKeyboardAnim::Closing { from, elapsed, .. } => {
                let t = (elapsed / (CLOSE_SECS * from).max(1e-6)).clamp(0.0, 1.0);
                from * (1.0 - SLIDE_EASE.map(t))
            }
        }
    }

    fn panel_top(&self) -> f64 {
        self.viewport.y - self.engine.metrics().total_height * self.shown_fraction()
    }

    fn update_rect(&mut self) {
        self.last_rect = match self.anim_state {
            VirtualKeyboardAnim::Opening { .. } | VirtualKeyboardAnim::Open => {
                let top = self.panel_top();
                Rect { pos: dvec2(0.0, top), size: dvec2(self.viewport.x, (self.viewport.y - top).max(0.0)) }
            }
            _ => Rect::default(),
        };
    }

    fn redraw(&mut self, cx: &mut Cx) {
        if self.ever_drawn {
            self.draw_list.redraw(cx);
        } else {
            // A list that was never drawn has no parent yet to bring the window's draw along.
            cx.redraw_all();
        }
    }

    fn announce(cx: &mut Cx, event: VirtualKeyboardEvent) {
        cx.keyboard.note_virtual_keyboard_event(&event);
        cx.push_synthetic_event(Event::VirtualKeyboard(event));
    }

    /// Hands the engine the focused field's configuration, text and the app's vocabulary, and
    /// the viewport. True when anything it shows may have changed.
    fn sync_engine(&mut self, cx: &Cx) -> bool {
        let synced = cx.is_ime_text_synced();
        let config = cx.keyboard.ime_config();
        let state = cx.keyboard.ime_text_state();
        let (vocab, vocab_rev) = cx.keyboard.ime_vocabulary();
        let key = (config, synced.then_some(state.revision), vocab_rev);
        let before = self.engine.metrics().total_height;
        self.engine.resize(self.viewport.x, self.viewport.y, self.safe_area, self.dock);
        let changed = self.context_key != Some(key);
        if changed {
            self.context_key = Some(key);
            self.engine.sync_context(config, synced.then_some(state), (vocab, vocab_rev));
        }
        changed || self.engine.metrics().total_height != before
    }

    /// Opens or closes the keyboard to follow the focused field: up while a text field asks
    /// for it (`CxKeyboard::should_show_renderstack_keyboard`), down when none does. Announces
    /// each slide with `VirtualKeyboard` events (`WillShow` / `DidShow` / `WillHide` /
    /// `DidHide`) carrying its height, which `KeyboardView` moves the content by.
    ///
    /// Called for the events that can change it. A close found here waits for the next draw: a
    /// field handing the focus to another hides the keyboard for a moment, and the new field
    /// shows it again when it draws. A window bent along a horizontal crease (`hinge`) gets
    /// the keyboard in its bottom segment, its reported height reaching up to the crease.
    pub fn sync_ime_visibility(&mut self, cx: &mut Cx, viewport: Vec2d, safe_area: SafeAreaInsets, hinge: Option<FoldHinge>) {
        self.reconcile(cx, viewport, safe_area, hinge, false);
    }

    fn reconcile(&mut self, cx: &mut Cx, viewport: Vec2d, safe_area: SafeAreaInsets, hinge: Option<FoldHinge>, settled: bool) {
        if !cx.keyboard.uses_renderstack_keyboard() && self.anim_state == VirtualKeyboardAnim::Closed {
            return;
        }
        let show = cx.keyboard.should_show_renderstack_keyboard();
        if !show && self.anim_state == VirtualKeyboardAnim::Closed {
            return;
        }
        if viewport.x > 0.0 && viewport.y > 0.0 {
            self.viewport = viewport;
        }
        self.safe_area = safe_area;
        self.dock = KeyboardDock::for_hinge(hinge);
        let height_before = self.engine.metrics().total_height;
        let changed = self.sync_engine(cx);
        match self.anim_state {
            VirtualKeyboardAnim::Closed | VirtualKeyboardAnim::Closing { .. } if show => self.begin_open(cx),
            VirtualKeyboardAnim::Open | VirtualKeyboardAnim::Opening { .. } if !show => {
                if settled {
                    self.begin_close(cx);
                } else {
                    self.redraw(cx);
                }
            }
            VirtualKeyboardAnim::Open => {
                let height = self.engine.metrics().total_height;
                if height != height_before {
                    // The suggestion strip came or went, the viewport turned, or it folded.
                    let time = cx.seconds_since_app_start();
                    Self::announce(cx, VirtualKeyboardEvent::DidShow { time, height });
                }
                if changed {
                    self.redraw(cx);
                }
            }
            _ => {
                if changed {
                    self.redraw(cx);
                }
            }
        }
        self.update_rect();
    }

    fn begin_open(&mut self, cx: &mut Cx) {
        let from = self.shown_fraction();
        self.anim_state = VirtualKeyboardAnim::Opening { from, elapsed: 0.0, last_frame: None };
        let height = self.engine.metrics().total_height;
        let time = cx.seconds_since_app_start();
        Self::announce(
            cx,
            VirtualKeyboardEvent::WillShow { time, height, duration: OPEN_SECS * (1.0 - from), ease: SLIDE_EASE },
        );
        self.next_frame = cx.new_next_frame();
        self.update_rect();
        self.redraw(cx);
    }

    fn begin_close(&mut self, cx: &mut Cx) {
        if matches!(self.anim_state, VirtualKeyboardAnim::Closed | VirtualKeyboardAnim::Closing { .. }) {
            return;
        }
        let from = self.shown_fraction();
        self.anim_state = VirtualKeyboardAnim::Closing { from, elapsed: 0.0, last_frame: None };
        self.engine.close();
        self.chip_presses.clear();
        cx.stop_timer(self.repeat_timer);
        self.repeat_timer = Timer::empty();
        let time = cx.seconds_since_app_start();
        Self::announce(
            cx,
            VirtualKeyboardEvent::WillHide { time, height: 0.0, duration: CLOSE_SECS * from, ease: SLIDE_EASE },
        );
        self.next_frame = cx.new_next_frame();
        self.update_rect();
        self.redraw(cx);
    }

    /// One frame of the slide, on the frames' own clock.
    fn step_slide(&mut self, cx: &mut Cx, frame_time: f64) {
        let advance = |elapsed: &mut f64, last_frame: &mut Option<f64>| {
            if let Some(last) = *last_frame {
                *elapsed += (frame_time - last).max(0.0);
            }
            *last_frame = Some(frame_time);
        };
        match &mut self.anim_state {
            VirtualKeyboardAnim::Opening { elapsed, last_frame, .. } | VirtualKeyboardAnim::Closing { elapsed, last_frame, .. } => {
                advance(elapsed, last_frame)
            }
            _ => return,
        }
        let time = cx.seconds_since_app_start();
        match self.anim_state {
            VirtualKeyboardAnim::Opening { .. } if self.shown_fraction() >= 1.0 => {
                self.anim_state = VirtualKeyboardAnim::Open;
                let height = self.engine.metrics().total_height;
                Self::announce(cx, VirtualKeyboardEvent::DidShow { time, height });
            }
            VirtualKeyboardAnim::Closing { .. } if self.shown_fraction() <= 0.0 => {
                self.anim_state = VirtualKeyboardAnim::Closed;
                self.active_touches.clear();
                self.mouse_down_inside = false;
                Self::announce(cx, VirtualKeyboardEvent::DidHide { time });
            }
            _ => self.next_frame = cx.new_next_frame(),
        }
        self.update_rect();
        self.redraw(cx);
    }

    fn schedule_timer(&mut self, cx: &mut Cx, now_ms: f64) {
        cx.stop_timer(self.repeat_timer);
        self.repeat_timer = match self.engine.next_timer_ms(now_ms) {
            Some(ms) => cx.start_timeout(ms / 1000.0),
            None => Timer::empty(),
        };
    }

    /// The engine's clock, in ms: the input event's own time, which every platform stamps on
    /// the clock of `seconds_since_app_start`.
    fn event_ms(time: f64) -> f64 {
        time * 1000.0
    }

    fn on_strip(&self, local_y: f64) -> bool {
        let metrics = self.engine.metrics();
        self.engine.panel() == PanelMode::Keys
            && local_y >= metrics.strip_top()
            && local_y < metrics.strip_top() + metrics.suggestion_height
    }

    fn pointer_down(&mut self, cx: &mut Cx, id: u64, abs: Vec2d, now: f64) -> Vec<VirtualKeyboardOutput> {
        self.sync_engine(cx);
        let local_y = abs.y - self.last_rect.pos.y;
        if self.on_strip(local_y) {
            let chip = self.chips.iter().position(|(rect, _)| rect.contains(abs));
            self.chip_presses.retain(|(p, _)| *p != id);
            self.chip_presses.push((id, chip));
            return Vec::new();
        }
        self.engine.pointer_down(id, abs.x, local_y, now)
    }

    fn pointer_move(&mut self, id: u64, abs: Vec2d, now: f64) -> Vec<VirtualKeyboardOutput> {
        if self.chip_presses.iter().any(|(p, _)| *p == id) {
            return Vec::new();
        }
        self.engine.pointer_move(id, abs.x, abs.y - self.last_rect.pos.y, now)
    }

    fn pointer_up(&mut self, id: u64, abs: Vec2d, now: f64) -> Vec<VirtualKeyboardOutput> {
        if let Some(i) = self.chip_presses.iter().position(|(p, _)| *p == id) {
            let (_, chip) = self.chip_presses.remove(i);
            // A tap on a chip puts its word in; a press that slid off it does nothing.
            let word = chip
                .and_then(|c| self.chips.get(c))
                .filter(|(rect, _)| rect.contains(abs))
                .map(|(_, word)| word.clone());
            return word.map_or_else(Vec::new, |word| self.engine.choose_suggestion(&word));
        }
        self.engine.pointer_up(id, Some(abs.x), Some(abs.y - self.last_rect.pos.y), now)
    }

    fn pointer_cancel(&mut self, id: u64) {
        self.chip_presses.retain(|(p, _)| *p != id);
        self.engine.pointer_cancel(id);
    }

    /// After the engine moved: what it typed goes out, its next timer is set, and it redraws.
    fn after_input(&mut self, cx: &mut Cx, out: Vec<VirtualKeyboardOutput>, now: f64) {
        self.emit(cx, out);
        if self.is_active() {
            self.schedule_timer(cx, now);
        }
        self.redraw(cx);
    }

    /// Takes the events that are the keyboard's before the window's body sees them: touches and
    /// clicks on it, its timers and its slide. Every press that lands on it keeps the key focus
    /// where it is, so the field being typed into stays focused.
    pub fn intercept_event(&mut self, cx: &mut Cx, event: &Event) -> InterceptResult {
        if let Some(frame) = self.next_frame.is_event(event) {
            self.step_slide(cx, frame.time);
            return InterceptResult::NotHandled;
        }
        // The clipboard a Paste read goes in as the platform's own paste does.
        if let Event::Clipboard(e) = event {
            if self.paste_read != 0 && e.request == self.paste_read {
                self.paste_read = 0;
                if let Some(input) = e.content.text.clone().filter(|text| !text.is_empty()) {
                    cx.push_synthetic_event(Event::TextInput(TextInputEvent { input, was_paste: true, ..Default::default() }));
                }
                return InterceptResult::Consumed;
            }
        }
        if let Some(timer) = self.repeat_timer.is_event(event) {
            self.repeat_timer = Timer::empty();
            let now = Self::event_ms(timer.time.unwrap_or_else(|| cx.seconds_since_app_start()));
            let out = self.engine.tick(now);
            self.after_input(cx, out, now);
            return InterceptResult::Consumed;
        }
        if !self.is_active() && self.active_touches.is_empty() && !self.mouse_down_inside {
            return InterceptResult::NotHandled;
        }
        match event {
            Event::TouchUpdate(e) => self.intercept_touches(cx, e),
            Event::MouseDown(e) if e.button.is_primary() && self.last_rect.contains(e.abs) => {
                self.mouse_down_inside = true;
                cx.fingers.mark_press_as_keeping_key_focus(live_id!(mouse).into());
                let now = Self::event_ms(e.time);
                let out = self.pointer_down(cx, MOUSE_ID, e.abs, now);
                self.after_input(cx, out, now);
                InterceptResult::Consumed
            }
            Event::MouseMove(e) if self.mouse_down_inside => {
                let now = Self::event_ms(e.time);
                let out = self.pointer_move(MOUSE_ID, e.abs, now);
                self.after_input(cx, out, now);
                InterceptResult::Consumed
            }
            // No hover reaches what the keyboard covers.
            Event::MouseMove(e) if self.last_rect.contains(e.abs) => InterceptResult::Consumed,
            Event::MouseUp(e) if self.mouse_down_inside && e.button.is_primary() => {
                self.mouse_down_inside = false;
                let now = Self::event_ms(e.time);
                let out = self.pointer_up(MOUSE_ID, e.abs, now);
                // Nothing else sees this release, so the mark ends with it.
                cx.fingers.unmark_press_as_keeping_key_focus(live_id!(mouse).into());
                self.after_input(cx, out, now);
                InterceptResult::Consumed
            }
            Event::FingerCancel(e) => {
                let ours = match e.device {
                    DigitDevice::Touch { uid } if self.active_touches.remove(&uid) => Some(uid),
                    DigitDevice::Mouse { .. } if self.mouse_down_inside => {
                        self.mouse_down_inside = false;
                        Some(MOUSE_ID)
                    }
                    _ => None,
                };
                match ours {
                    Some(id) => {
                        self.pointer_cancel(id);
                        self.redraw(cx);
                        InterceptResult::Consumed
                    }
                    None => InterceptResult::NotHandled,
                }
            }
            _ => InterceptResult::NotHandled,
        }
    }

    fn intercept_touches(&mut self, cx: &mut Cx, e: &TouchUpdateEvent) -> InterceptResult {
        let now = Self::event_ms(e.time);
        let mut mine = 0;
        let mut others = Vec::new();
        let mut out = Vec::new();
        for t in &e.touches {
            let tracked = self.active_touches.contains(&t.uid);
            if !tracked && !(t.state == TouchState::Start && self.last_rect.contains(t.abs)) {
                others.push(t.clone());
                continue;
            }
            mine += 1;
            match t.state {
                TouchState::Start if !tracked => {
                    self.active_touches.insert(t.uid);
                    cx.fingers.mark_press_as_keeping_key_focus(live_id_num!(touch, t.uid).into());
                    out.extend(self.pointer_down(cx, t.uid, t.abs, now));
                }
                TouchState::Start | TouchState::Move | TouchState::Stable => out.extend(self.pointer_move(t.uid, t.abs, now)),
                TouchState::Stop => {
                    self.active_touches.remove(&t.uid);
                    out.extend(self.pointer_up(t.uid, t.abs, now));
                }
                TouchState::Cancel => {
                    self.active_touches.remove(&t.uid);
                    self.pointer_cancel(t.uid);
                }
            }
        }
        if mine == 0 {
            return InterceptResult::NotHandled;
        }
        self.after_input(cx, out, now);
        if others.is_empty() {
            InterceptResult::Consumed
        } else {
            InterceptResult::Filtered(Event::TouchUpdate(TouchUpdateEvent {
                time: e.time,
                window_id: e.window_id,
                modifiers: e.modifiers,
                touches: others,
            }))
        }
    }

    /// The keyboard's part of `Window::handle_event`: follows the focused field on the events
    /// that can change it, then takes what is the keyboard's.
    pub fn handle_window_event(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        viewport: Vec2d,
        safe_area: SafeAreaInsets,
        hinge: Option<FoldHinge>,
    ) -> InterceptResult {
        if matches!(
            event,
            Event::Actions(_) | Event::TouchUpdate(_) | Event::KeyFocus(_) | Event::PhysicalKeyboard(_) | Event::WindowGeomChange(_)
        ) {
            self.sync_ime_visibility(cx, viewport, safe_area, hinge);
        }
        self.intercept_event(cx, event)
    }

    /// Sends what the engine typed as the events a platform keyboard sends. A field that syncs
    /// its text gets corrections as `TextRangeReplace` and the send key as `ImeAction`; any
    /// other text widget (a code editor, a terminal) gets plain keys and text.
    fn emit(&mut self, cx: &mut Cx, outputs: Vec<VirtualKeyboardOutput>) {
        if outputs.is_empty() {
            return;
        }
        let synced = cx.is_ime_text_synced();
        let time = cx.seconds_since_app_start();
        let key = |cx: &mut Cx, key_code: KeyCode, modifiers: KeyModifiers| {
            let e = KeyEvent { key_code, is_repeat: false, modifiers, time };
            cx.push_synthetic_event(Event::KeyDown(e));
            cx.push_synthetic_event(Event::KeyUp(e));
        };
        let text = |cx: &mut Cx, input: String| {
            cx.push_synthetic_event(Event::TextInput(TextInputEvent { input, ..Default::default() }));
        };
        for output in outputs {
            match output {
                VirtualKeyboardOutput::InsertText(s) => text(cx, s),
                VirtualKeyboardOutput::ReplaceRange { start_chars, end_chars, text: with, replaced_text } => {
                    if synced {
                        cx.push_synthetic_event(Event::TextRangeReplace(TextRangeReplaceEvent {
                            start: start_chars,
                            end: end_chars,
                            text: with,
                            replaced_text,
                            fallback_to_insert: false,
                        }));
                    } else {
                        // The engine replaces the word before the caret: take it back, then type.
                        for _ in start_chars..end_chars {
                            key(cx, KeyCode::Backspace, KeyModifiers::default());
                        }
                        text(cx, with);
                    }
                }
                VirtualKeyboardOutput::Backspace { word } => {
                    let mods = if word { word_delete_modifiers() } else { KeyModifiers::default() };
                    key(cx, KeyCode::Backspace, mods);
                }
                VirtualKeyboardOutput::MoveCaret { dx, dy } => {
                    let across = if dx < 0 { KeyCode::ArrowLeft } else { KeyCode::ArrowRight };
                    for _ in 0..dx.unsigned_abs() {
                        key(cx, across, KeyModifiers::default());
                    }
                    let down = if dy < 0 { KeyCode::ArrowUp } else { KeyCode::ArrowDown };
                    for _ in 0..dy.unsigned_abs() {
                        key(cx, down, KeyModifiers::default());
                    }
                }
                VirtualKeyboardOutput::Newline => key(cx, KeyCode::ReturnKey, KeyModifiers { shift: true, ..Default::default() }),
                VirtualKeyboardOutput::Submit(action) => {
                    if synced {
                        cx.push_synthetic_event(Event::ImeAction(ImeActionEvent { action }));
                    } else {
                        key(cx, KeyCode::ReturnKey, KeyModifiers::default());
                    }
                }
                VirtualKeyboardOutput::Dismiss => {
                    cx.text_ime_was_dismissed();
                    self.begin_close(cx);
                }
                // No dictation hook in the core widgets: the engine offers no dictation key.
                VirtualKeyboardOutput::Dictate => {}
                // Asked in the tap's own turn: a browser reads the clipboard only in the
                // user's gesture.
                VirtualKeyboardOutput::Paste => self.paste_read = cx.read_clipboard(),
            }
        }
    }

    /// Draws the keyboard into its own last overlay list, over the window's body and its
    /// overlays. Call it from `Window::end`, right before the window's overlay ends.
    pub fn draw_overlay(&mut self, cx: &mut Cx2d, viewport: Vec2d, safe_area: SafeAreaInsets, hinge: Option<FoldHinge>) {
        if !self.drawn && self.anim_state == VirtualKeyboardAnim::Closed && !cx.keyboard.uses_renderstack_keyboard() {
            return;
        }
        // The fields drew this frame: whether one wants the keyboard is settled now.
        self.reconcile(cx, viewport, safe_area, hinge, true);
        if self.anim_state == VirtualKeyboardAnim::Closed {
            if self.drawn {
                self.draw_list.begin_overlay_last(cx);
                self.draw_list.end(cx);
                self.drawn = false;
            }
            self.chips.clear();
            return;
        }
        let top = self.panel_top();
        self.draw_list.begin_overlay_last(cx);
        self.paint(cx, top, self.viewport);
        self.draw_list.end(cx);
        self.drawn = true;
        self.ever_drawn = true;
    }
}
