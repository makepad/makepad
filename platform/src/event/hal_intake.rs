//! Event intake from the HAL: `RawEvent` -> `Event`, with the finger, tap count, hover cycle,
//! capture and dpi-override bookkeeping every backend used to repeat.
//!
//! This is the one copy (HAL.md section 1): macos.rs `cocoa_event_callback`, the X11 and Windows
//! callbacks and the iOS touch path each did the same work on their own event types. The HAL
//! delivers window-local points, modifier bits and key indices (`makepad_hal::input`); what the
//! apps see is unchanged.
//!
//! What the HAL's event table cannot carry yet is dropped with a one-time warning naming the gap:
//! scroll gesture phases, external drag items (the string table only runs Cx -> HAL), window
//! drag queries, and a paste source.

use crate::{
    cx::Cx,
    cx_api::CxOsApi,
    event::*,
    makepad_live_id::*,
    makepad_math::*,
    thread::SignalToUI,
    window::WindowId,
};
use makepad_hal::{buffers::{read_domains, read_drag_items, read_items, read_strs}, domain_state, input, window_state, HalEvent, Id};
use std::{cell::Cell, rc::Rc, sync::{Arc, Mutex}};

#[path = "../os/hal/makepados_input.rs"]
#[allow(dead_code)]
pub(crate) mod makepados_input;

/// Why every pass paints again ([`Cx::hal_repaint_all`]).
#[derive(Clone, Copy)]
pub(crate) enum RepaintAll {
    SurfaceBack,
    FrameDropped,
    PipelineReady,
    PipelineFailed,
    BufferEvicted,
    DeviceReset,
    DisplaysChanged,
}

impl RepaintAll {
    const ALL: [(RepaintAll, &'static str); 7] = [
        (RepaintAll::SurfaceBack, "surface back"),
        (RepaintAll::FrameDropped, "hosted frame dropped"),
        (RepaintAll::PipelineReady, "pipeline ready"),
        (RepaintAll::PipelineFailed, "pipeline failed"),
        (RepaintAll::BufferEvicted, "buffer evicted"),
        (RepaintAll::DeviceReset, "device reset"),
        (RepaintAll::DisplaysChanged, "displays changed"),
    ];
}

/// The causes of every pass painting again, counted over a second. Each costs a frame of the
/// whole app's GPU work, and a pass painted again every frame never shows a paint complete
/// (`DrawPass::painted_whole_since`): ten or more in a second is traced with its causes (topic
/// `hal`), at most every ten seconds.
#[derive(Default)]
pub(crate) struct RepaintAllLog {
    since: f64,
    counts: [u32; RepaintAll::ALL.len()],
    logged: f64,
}

impl RepaintAllLog {
    fn count(&mut self, why: RepaintAll, now: f64) -> Option<String> {
        let elapsed = now - self.since;
        let mut line = None;
        if elapsed >= 1.0 {
            let total: u32 = self.counts.iter().sum();
            // a window the calls left long ago says nothing about now
            if elapsed < 2.0 && total >= 10 && now - self.logged >= 10.0 {
                self.logged = now;
                let causes: Vec<String> = RepaintAll::ALL.iter().zip(self.counts)
                    .filter(|(_, n)| *n > 0).map(|((_, name), n)| format!("{name} {n}")).collect();
                line = Some(format!("hal: every pass painted again {total} times in {elapsed:.1} s: {}", causes.join(", ")));
            }
            self.counts = [0; RepaintAll::ALL.len()];
            self.since = now;
        }
        self.counts[why as usize] += 1;
        line
    }
}

pub(crate) fn window_id(id: Id) -> WindowId {
    WindowId(id.index as usize, id.gen as u64)
}

pub(crate) fn hal_window_id(id: WindowId) -> Id {
    Id::new(id.0 as u32, id.1 as u32)
}

pub(crate) fn key_modifiers(bits: u32) -> KeyModifiers {
    KeyModifiers {
        shift: bits & input::MOD_SHIFT != 0,
        control: bits & input::MOD_CONTROL != 0,
        alt: bits & input::MOD_ALT != 0,
        logo: bits & input::MOD_LOGO != 0,
    }
}

fn pinch_phase(phase: u32) -> PinchPhase {
    match phase {
        input::pinch::BEGIN => PinchPhase::Begin,
        input::pinch::END => PinchPhase::End,
        _ => PinchPhase::Update,
    }
}

fn scroll_phase(phase: u32) -> ScrollPhase {
    match phase {
        input::scroll::BEGAN => ScrollPhase::Began,
        input::scroll::TOUCHED => ScrollPhase::Touched,
        input::scroll::CHANGED => ScrollPhase::Changed,
        input::scroll::ENDED => ScrollPhase::Ended,
        input::scroll::MOMENTUM => ScrollPhase::Momentum,
        input::scroll::MOMENTUM_ENDED => ScrollPhase::MomentumEnded,
        _ => ScrollPhase::None,
    }
}

/// The dragged items of an event payload (strings ride in the payload).
fn drag_items(payload: &[u8], count: u32) -> Vec<DragItem> {
    read_drag_items(payload, count)
        .into_iter()
        .map(|(kind, value)| match kind {
            input::drag_item::FILE => DragItem::FilePath { path: value, internal_id: None },
            _ => DragItem::String { value, internal_id: None },
        })
        .collect()
}

fn domain_status(state: u32) -> DomainStatus {
    match state {
        domain_state::RUNNING => DomainStatus::Running,
        domain_state::CRASHED => DomainStatus::Crashed,
        domain_state::EXITED => DomainStatus::Exited,
        _ => DomainStatus::Compiling,
    }
}

fn touch_state(phase: u32) -> TouchState {
    match phase {
        input::touch::START => TouchState::Start,
        input::touch::STOP => TouchState::Stop,
        input::touch::STABLE => TouchState::Stable,
        _ => TouchState::Move,
    }
}

impl Cx {
    pub(crate) fn hal_cancel_internal_drag(&mut self) {
        let hal_drag = self.hal.internal_drag_items.take().is_some();
        let internal_drag = self.drag_drop.cancel_internal_drag();
        if hal_drag || internal_drag {
            self.call_event_handler(&Event::DragEnd);
            self.drag_drop.cycle_drag();
        }
    }

    /// Feeds one HAL event to Cx. Returns false when the app is done (the last window closed).
    pub(crate) fn hal_intake(&mut self, time_ns: u64, event: HalEvent<'_>) -> bool {
        let time = self.hal.secs(time_ns);
        #[cfg(not(target_arch = "wasm32"))]
        let _origin = match event {
            HalEvent::MouseDown { window, mods, .. } | HalEvent::MouseMove { window, mods, .. }
            | HalEvent::MouseUp { window, mods, .. } | HalEvent::MouseCancel { window, mods, .. }
            | HalEvent::Scroll { window, mods, .. } | HalEvent::KeyDown { window, mods, .. }
            | HalEvent::KeyUp { window, mods, .. } | HalEvent::Text { window, flags: mods, .. }
            | HalEvent::Pinch { window, flags: mods, .. } | HalEvent::A11yAction { window, flags: mods, .. }
                if mods & input::MOD_INJECTED != 0 => Some(crate::remote::remote_input_scope_for(self, "", Some(window))),
            _ => None,
        };
        if matches!(
            event,
            HalEvent::MouseDown { .. } | HalEvent::MouseMove { .. } | HalEvent::MouseUp { .. } | HalEvent::Scroll { .. } | HalEvent::Pinch { .. } | HalEvent::Touch { .. } | HalEvent::KeyDown { .. } | HalEvent::KeyUp { .. } | HalEvent::Text { .. } | HalEvent::Ime { .. }
        ) {
            self.hal.frame_trace.work_from(time_ns as f64 * 1e-9);
            // the oldest input a frame consumes is its cause (FrameMeta::input_ns)
            if self.hal.input_ns == 0 {
                self.hal.input_ns = time_ns;
            }
        }
        if makepad_hal::profile::on() {
            use makepad_hal::profile::{input, Input};
            match event {
                HalEvent::MouseMove { .. } => input(Input::Move),
                HalEvent::MouseDown { .. } => input(Input::ButtonDown),
                HalEvent::MouseUp { .. } => input(Input::ButtonUp),
                HalEvent::Scroll { .. } => input(Input::Scroll),
                _ => {}
            }
        }
        // A pending IME hide needs to know when there's no draw coming to wait for.
        #[cfg(target_os = "android")]
        if let HalEvent::Lifecycle { kind } = event {
            match kind {
                makepad_hal::lifecycle::PAUSE => self.hal.activity_paused = true,
                makepad_hal::lifecycle::RESUME => self.hal.activity_paused = false,
                makepad_hal::lifecycle::SURFACE_LOST => self.hal.no_surface = true,
                makepad_hal::lifecycle::SURFACE_AVAILABLE => self.hal.no_surface = false,
                _ => {}
            }
        }
        match event {
            HalEvent::NativeLayerState { id, what, a, b, data } => self.hal_native_layer_state(id, what, a, b, data),
            HalEvent::GpuProfRecording { bytes } => match makepad_gpu_trace::Recording::decode(bytes) {
                Ok(rec) => self.hal.gpu_prof = Some(rec),
                Err(error) => crate::error!("hal gpu profile: {error}"),
            },
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            HalEvent::HostedNativeOut { bytes } => self.hal_hosted_native_out(bytes),
            #[cfg(any(not(target_os = "linux"), makepad_os))]
            HalEvent::HostedNativeOut { .. } => {}
            // ---- pointer
            HalEvent::MouseDown { window, x, y, button, mods } => {
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                if button == MouseButton::PRIMARY.bits() {
                    // the shell's caption press, whose drag query came first, is the window system's
                    self.hal.caption_press = None;
                    if self.hal.caption_query.take() == Some((window, x, y)) {
                        self.hal.caption_press = Some(window);
                        return true;
                    }
                }
                self.activate_window_on_pointer_down(window_id);
                let mut abs = dvec2(x, y);
                if mods & input::MOD_LAYOUT_POINTS == 0 { self.dpi_override_scale(&mut abs, window_id); }
                self.fingers.process_tap_count(abs, time);
                let button = MouseButton::from_bits_retain(button);
                self.fingers.mouse_down(button, window_id);
                self.call_event_handler(&Event::MouseDown(MouseDownEvent {
                    abs,
                    button,
                    window_id,
                    modifiers: key_modifiers(mods),
                    handled: Cell::new(Default::default()),
                    time,
                }));
                // the press took its area by now, and any key focus it gave is queued
                if button == MouseButton::MIDDLE {
                    self.hal.middle_press_on_key_focus = self.fingers.is_area_captured(self.keyboard.next_key_focus());
                }
                self.update_pointer_capture_pacing();
            }
            HalEvent::MouseMove { window, x, y, dx, dy, mods } => {
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                let mut abs = dvec2(x, y);
                if mods & input::MOD_LAYOUT_POINTS == 0 { self.dpi_override_scale(&mut abs, window_id); }
                let modifiers = key_modifiers(mods);
                self.call_event_handler(&Event::MouseMove(MouseMoveEvent {
                    abs,
                    lock_delta: dvec2(dx, dy),
                    window_id,
                    modifiers,
                    time,
                    handled: Cell::new(Default::default()),
                }));
                // the in-window drag protocol: a drag the app started follows the pointer
                if let Some(items) = self.hal.internal_drag_items.as_ref() {
                    self.call_event_handler(&Event::Drag(DragEvent {
                        window_id,
                        modifiers,
                        handled: Arc::new(Mutex::new(false)),
                        abs,
                        items: items.clone(),
                        response: Arc::new(Mutex::new(DragResponse::None)),
                    }));
                    self.drag_drop.cycle_drag();
                }
                self.fingers.cycle_hover_area(id!(mouse).into());
                self.fingers.switch_captures();
            }
            HalEvent::MouseCancel { window, x, y, button, mods } => {
                let window_id = window_id(window);
                if MouseButton::from_bits_retain(button).is_primary() {
                    self.hal_cancel_internal_drag();
                }
                if self.windows.is_valid(window_id) {
                    self.dispatch_hosted_mouse_cancel(&makepad_studio_protocol::RemoteMouseUp {
                        time, x, y, button_raw_bits: button,
                        modifiers: makepad_studio_protocol::RemoteKeyModifiers::from_key_modifiers(&key_modifiers(mods)),
                    }, window_id, dvec2(0.0, 0.0));
                    self.update_pointer_capture_pacing();
                }
            }
            HalEvent::MouseUp { window, x, y, button, mods } => {
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                if button == MouseButton::PRIMARY.bits() && self.hal.caption_press.take() == Some(window) {
                    return true;
                }
                let mut abs = dvec2(x, y);
                if mods & input::MOD_LAYOUT_POINTS == 0 { self.dpi_override_scale(&mut abs, window_id); }
                let button = MouseButton::from_bits_retain(button);
                let modifiers = key_modifiers(mods);
                self.call_event_handler(&Event::MouseUp(MouseUpEvent { abs, button, window_id, modifiers, time }));
                self.fingers.mouse_up(button);
                self.fingers.cycle_hover_area(id!(mouse).into());
                self.update_pointer_capture_pacing();
                if button == MouseButton::PRIMARY {
                    if let Some(items) = self.hal.internal_drag_items.take() {
                        self.call_event_handler(&Event::Drop(DropEvent {
                            window_id,
                            modifiers,
                            handled: Arc::new(Mutex::new(false)),
                            abs,
                            items,
                        }));
                        self.drag_drop.cycle_drag();
                        self.call_event_handler(&Event::DragEnd);
                        self.drag_drop.cycle_drag();
                    }
                }
            }
            HalEvent::MouseLeave { window, x, y } => {
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                let mut abs = dvec2(x, y);
                self.dpi_override_scale(&mut abs, window_id);
                self.call_event_handler(&Event::MouseLeave(MouseLeaveEvent {
                    abs,
                    window_id,
                    modifiers: Default::default(),
                    time,
                    handled: Cell::new(Default::default()),
                }));
                self.fingers.cycle_hover_area(id!(mouse).into());
                self.fingers.switch_captures();
            }
            HalEvent::Scroll { window, x, y, dx, dy, mods, precise, phase } => {
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                let mut abs = dvec2(x, y);
                self.dpi_override_scale(&mut abs, window_id);
                self.call_event_handler(&Event::Scroll(ScrollEvent {
                    window_id,
                    scroll: dvec2(dx, dy),
                    abs,
                    modifiers: key_modifiers(mods),
                    handled_x: Cell::new(false),
                    handled_y: Cell::new(false),
                    is_mouse: !precise,
                    time,
                    phase: scroll_phase(phase),
                }));
            }
            HalEvent::Pinch { window, x, y, scale, phase, .. } => {
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                let mut abs = dvec2(x, y);
                self.dpi_override_scale(&mut abs, window_id);
                self.call_event_handler(&Event::Pinch(PinchEvent { window_id, abs, scale, phase: pinch_phase(phase), modifiers: Default::default(), time }));
            }
            HalEvent::Touch { window, count, touches } => {
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                let touches: Vec<TouchPoint> = read_items::<makepad_hal::TouchPoint>(touches, count)
                    .map(|t| {
                        let mut abs = dvec2(t.x as f64, t.y as f64);
                        self.dpi_override_scale(&mut abs, window_id);
                        TouchPoint {
                            state: touch_state(t.phase),
                            abs,
                            time,
                            uid: t.id as u64,
                            rotation_angle: 0.0,
                            force: t.force as f64,
                            radius: dvec2(0.0, 0.0),
                            handled: Cell::new(Default::default()),
                            sweep_lock: Cell::new(Default::default()),
                        }
                    })
                    .collect();
                self.touch_update(TouchUpdateEvent { time, window_id, modifiers: Default::default(), touches });
            }

            HalEvent::TouchCancel { window, count, touches } => {
                // The OS took the pointers away; they were not lifted.
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                let touches: Vec<TouchPoint> = read_items::<makepad_hal::TouchPoint>(touches, count)
                    .map(|t| {
                        let mut abs = dvec2(t.x as f64, t.y as f64);
                        self.dpi_override_scale(&mut abs, window_id);
                        TouchPoint {
                            state: TouchState::Cancel,
                            abs,
                            time,
                            uid: t.id as u64,
                            rotation_angle: 0.0,
                            force: t.force as f64,
                            radius: dvec2(0.0, 0.0),
                            handled: Cell::new(Default::default()),
                            sweep_lock: Cell::new(Default::default()),
                        }
                    })
                    .collect();
                let ends_internal_drag = self.hal.internal_drag_items.take().is_some();
                self.dispatch_touch_cancel(TouchUpdateEvent { time, window_id, modifiers: Default::default(), touches }, ends_internal_drag);
            }
            HalEvent::BackGesture { window, state, x, y, progress, edge } => {
                let window_id = window_id(window);
                let abs = (!x.is_nan() && !y.is_nan()).then(|| {
                    let mut abs = dvec2(x, y);
                    self.dpi_override_scale(&mut abs, window_id);
                    abs
                });
                let state = match state {
                    input::back_state::START => BackGestureState::Start,
                    input::back_state::MOVE => BackGestureState::Move,
                    _ => BackGestureState::Cancel,
                };
                let edge = match edge {
                    input::back_edge::LEFT => BackGestureEdge::Left,
                    input::back_edge::RIGHT => BackGestureEdge::Right,
                    _ => BackGestureEdge::None,
                };
                self.call_event_handler(&Event::BackGesture(BackGestureEvent { state, abs, progress, edge, time }));
            }
            HalEvent::BackPressed { .. } => {
                let event = Event::BackPressed { handled: Cell::new(false) };
                self.call_event_handler(&event);
                let Event::BackPressed { handled } = event else { unreachable!() };
                if !handled.get() {
                    self.hal.frames.w.back_unhandled();
                }
            }
            HalEvent::LongPress { window, x, y, pointer } => {
                let window_id = window_id(window);
                let mut abs = dvec2(x, y);
                self.dpi_override_scale(&mut abs, window_id);
                self.call_event_handler(&Event::LongPress(LongPressEvent { window_id, abs, uid: pointer as u64, time }));
            }
            HalEvent::SelectionHandle { window, handle, phase, x, y } => {
                let window_id = window_id(window);
                let handle = match handle {
                    0 => SelectionHandleKind::Start,
                    1 => SelectionHandleKind::End,
                    _ => return true,
                };
                let phase = match phase {
                    0 => SelectionHandlePhase::Begin,
                    1 => SelectionHandlePhase::Move,
                    2 => SelectionHandlePhase::End,
                    _ => return true,
                };
                let mut abs = dvec2(x, y);
                self.dpi_override_scale(&mut abs, window_id);
                self.call_event_handler(&Event::SelectionHandleDrag(SelectionHandleDragEvent { handle, phase, abs, time }));
            }

            // ---- keyboard and text
            HalEvent::KeyDown { window: _, key, repeat, mods } => {
                let e = KeyEvent { key_code: KeyCode::from_index(key), is_repeat: repeat, modifiers: key_modifiers(mods), time };
                // the copy / cut chords ask the focused widget for its text; the answer is the clipboard
                if e.modifiers.logo || e.modifiers.control {
                    match e.key_code {
                        KeyCode::KeyC => self.hal_clipboard_chord(true),
                        KeyCode::KeyX => self.hal_clipboard_chord(false),
                        _ => {}
                    }
                }
                self.keyboard.process_key_down(e.clone());
                self.call_event_handler(&Event::KeyDown(e));
            }
            HalEvent::KeyUp { window: _, key, mods } => {
                let e = KeyEvent { key_code: KeyCode::from_index(key), is_repeat: false, modifiers: key_modifiers(mods), time };
                self.keyboard.process_key_up(e.clone());
                self.call_event_handler(&Event::KeyUp(e));
            }
            HalEvent::Text { kind, text, .. } => {
                if kind == input::text::PRIMARY_PASTE && !self.hal.middle_press_on_key_focus {
                    return true;
                }
                let input = String::from_utf8_lossy(text).into_owned();
                let was_paste = kind == input::text::PASTE || kind == input::text::PRIMARY_PASTE;
                self.call_event_handler(&Event::TextInput(TextInputEvent { input, replace_last: false, was_paste, ..Default::default() }));
            }
            HalEvent::PayloadSize { bytes } => {
                self.hal.event_arena.ask(bytes as usize);
            }
            #[cfg(target_os = "linux")]
            HalEvent::DirectDisplays { window, generation, inventory } => self.hal_display_inventory(window, generation, inventory),
            #[cfg(target_os = "linux")]
            HalEvent::DirectFrameTiming { window, generation, output, last_present_ns, refresh_interval } => {
                self.hal_display_timing(window, generation, output, last_present_ns, refresh_interval);
            }
            #[cfg(target_os = "linux")]
            HalEvent::DirectDisplayResult { req, command, ok, message } => self.hal_display_result(req, command, ok, message),
            #[cfg(target_os = "linux")]
            HalEvent::DirectInput { window, mouse_speed, touchpad_speed, natural_scroll_mouse, natural_scroll_touchpad, tap_to_click } => {
                if self.hal.direct_display.window == Some(window) {
                    crate::linux_input::report([mouse_speed, touchpad_speed], [natural_scroll_mouse, natural_scroll_touchpad], tap_to_click);
                }
            }
            #[cfg(not(target_os = "linux"))]
            HalEvent::DirectDisplays { .. } | HalEvent::DirectFrameTiming { .. }
                | HalEvent::DirectDisplayResult { .. } | HalEvent::DirectInput { .. } => {}
            HalEvent::Clipboard { req, supported, content } => {
                use crate::clipboard_read::{ClipboardContent, ClipboardEvent, ClipboardFile, ClipboardImage};
                let content = match makepad_hal::clipboard::ClipboardData::read(content) {
                    Some(data) if supported => ClipboardContent {
                        supported: true,
                        text: (!data.text.is_empty()).then_some(data.text),
                        html: (!data.html.is_empty()).then_some(data.html),
                        markdown: (!data.markdown.is_empty()).then_some(data.markdown),
                        image: if !data.png.is_empty() {
                            Some(ClipboardImage::Png(Arc::new(data.png)))
                        } else {
                            data.rgba.map(|(width, height, bytes)| ClipboardImage::Rgba {
                                width,
                                height,
                                rgba: Arc::new(bytes),
                            })
                        },
                        files: data.files.into_iter().map(|(url, path)| ClipboardFile { url, path }).collect(),
                    },
                    _ => ClipboardContent::default(),
                };
                self.call_event_handler(&Event::Clipboard(ClipboardEvent { request: req, content: Arc::new(content) }));
            }
            HalEvent::ImeState { window: _, sel_start, sel_end, comp_start, comp_end, text } => {
                // the editor's full state; offsets are UTF-16 code units, u32::MAX is no composition
                let text = String::from_utf8_lossy(text).into_owned();
                let offset = |at: u32| CharOffset::from_utf16_index(&text, at as usize);
                let composition = (comp_start != u32::MAX && comp_end != u32::MAX).then(|| offset(comp_start)..offset(comp_end));
                let selection = offset(sel_start)..offset(sel_end);
                self.call_event_handler(&Event::TextInput(TextInputEvent {
                    full_state_sync: Some(FullTextState { text, selection, composition }),
                    ..Default::default()
                }));
            }
            HalEvent::ImeAction { window: _, action } => {
                let action = ImeAction::from_android_action_code(action as i32);
                self.call_event_handler(&Event::ImeAction(ImeActionEvent { action }));
            }
            HalEvent::ImeResize { window, height, open } => {
                // Every closed report lets the next show go out, even one the checks below ignore.
                #[cfg(target_os = "android")]
                if !open { self.hal.ime_shown = None; }
                let window_id = window_id(window);
                if !self.windows.is_valid(window_id) {
                    return true;
                }
                let height = self.windows[window_id].native_points_to_layout(height);
                if open {
                    if self.hal.ime_visible && (height - self.hal.ime_height).abs() < 0.5 {
                        return true;
                    }
                    self.hal.ime_visible = true;
                    self.hal.ime_height = height;
                    self.call_event_handler(&Event::VirtualKeyboard(VirtualKeyboardEvent::DidShow { height, time }));
                } else {
                    if !self.hal.ime_visible {
                        return true;
                    }
                    self.hal.ime_visible = false;
                    self.hal.ime_height = 0.0;
                    // With a physical keyboard the soft one hides while the focused TextInput
                    // stays active; dismissing it would stop hardware-key composition.
                    if !self.keyboard.has_physical_keyboard() {
                        self.text_ime_was_dismissed();
                    }
                    self.call_event_handler(&Event::VirtualKeyboard(VirtualKeyboardEvent::DidHide { time }));
                }
            }
            HalEvent::ImeAnimate { window, height, open, duration, curve } => {
                // the soft keyboard starts to move; its settled state follows as `ImeResize`
                let window_id = window_id(window);
                if !self.windows.is_valid(window_id) {
                    return true;
                }
                let height = self.windows[window_id].native_points_to_layout(height);
                // UIKit's standard timing curves as cubic beziers
                let ease = match curve {
                    input::ime_curve::EASE_IN_OUT => Ease::Bezier { cp0: 0.42, cp1: 0.0, cp2: 0.58, cp3: 1.0 },
                    input::ime_curve::EASE_IN => Ease::Bezier { cp0: 0.42, cp1: 0.0, cp2: 1.0, cp3: 1.0 },
                    input::ime_curve::EASE_OUT => Ease::Bezier { cp0: 0.0, cp1: 0.0, cp2: 0.58, cp3: 1.0 },
                    _ => Ease::Linear,
                };
                if open {
                    self.call_event_handler(&Event::VirtualKeyboard(VirtualKeyboardEvent::WillShow { time, height, ease, duration }));
                } else {
                    // the keyboard goes away (its hide key, a hardware keyboard): the focused field
                    // must not raise it again on its next draw; with a hardware keyboard the field
                    // stays first responder and keeps composing
                    if !self.keyboard.has_physical_keyboard() {
                        self.text_ime_was_dismissed();
                    }
                    self.call_event_handler(&Event::VirtualKeyboard(VirtualKeyboardEvent::WillHide { time, height: 0.0, ease, duration }));
                }
            }
            HalEvent::PhysicalKeyboard { window: _, connected } => self.update_physical_keyboard_state(connected),
            HalEvent::SafeArea { window, top, right, bottom, left } => {
                // kept: a window created after this event (the Activity reports its insets before
                // the app's window exists) takes them with its first geometry
                let native = SafeAreaInsets { top, right, bottom, left };
                self.hal.safe_area = native;
                let window_id = window_id(window);
                if !self.windows.is_valid(window_id) {
                    return true;
                }
                let w = &mut self.windows[window_id];
                let old_geom = w.window_geom.clone();
                w.window_geom.safe_area_insets = w.native_safe_area_insets_to_layout(native);
                let new_geom = w.window_geom.clone();
                if old_geom != new_geom {
                    self.call_event_handler(&Event::WindowGeomChange(WindowGeomChangeEvent { window_id, new_geom, old_geom }));
                    self.redraw_all();
                }
            }
            HalEvent::Ime { window: _, kind, start, end, text } => {
                let input = String::from_utf8_lossy(text).into_owned();
                // a composition preview replaces the previous preview; a commit replaces it when
                // it ends a composition or names a replaced range
                let (input, replace_last, composition) = match kind {
                    input::ime::START | input::ime::UPDATE => {
                        self.hal.composing = true;
                        let s = (start as usize).min(input.len());
                        let e = (end as usize).clamp(s, input.len());
                        (input, true, Some(s..e))
                    }
                    input::ime::CANCEL => {
                        self.hal.composing = false;
                        (String::new(), true, None)
                    }
                    _ => {
                        self.hal.composing = false;
                        (input, end != start, None)
                    }
                };
                self.call_event_handler(&Event::TextInput(TextInputEvent {
                    input,
                    replace_last,
                    was_paste: false,
                    composition,
                    ..Default::default()
                }));
            }

            // ---- windows
            HalEvent::Focus { window, focused } => {
                let window_id = window_id(window);
                if !self.windows.is_valid(window_id) {
                    return true;
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.windows[window_id].key = focused;
                }
                if focused {
                    self.hal.focused = Some(window_id);
                    // repaint all window passes: a window can come back without its frame
                    for id in self.windows.id_iter().collect::<Vec<_>>() {
                        if let Some(main_pass_id) = self.windows[id].main_pass_id {
                            self.repaint_pass(main_pass_id);
                        }
                    }
                    self.call_event_handler(&Event::WindowGotFocus(window_id));
                } else {
                    self.hal_cancel_internal_drag();
                    self.call_event_handler(&Event::WindowLostFocus(window_id));
                }
                self.app_activity_focus(window_id, focused);
            }
            HalEvent::Geom { window, x, y, w, h, dpi, state } => self.hal_window_geom(window_id(window), dvec2(x, y), dvec2(w, h), dpi as f64, state),
            HalEvent::Display { window, dpi, refresh: _ } => {
                #[cfg(target_os = "android")]
                self.hal_update_android_os_type();
                let window_id = window_id(window);
                if self.windows.is_valid(window_id) {
                    let geom = self.windows[window_id].window_geom.clone();
                    // the state the backend last reported: maximized first, since a hosted window's
                    // `is_fullscreen` can come from its host while the backend has it maximized
                    let state = if geom.is_maximized { window_state::MAXIMIZE } else if geom.is_fullscreen { window_state::FULLSCREEN } else { window_state::RESTORE };
                    // the layout geometry back to what the OS reported (`native_window_geom_to_layout` inverse)
                    let scale = geom.dpi_factor / self.windows[window_id].native_dpi_factor();
                    self.hal_window_geom(window_id, geom.position, geom.inner_size * scale, dpi as f64, state);
                }
            }
            HalEvent::Chrome { window, x, y, w, h, topmost } => {
                #[cfg(target_os = "linux")]
                if w > 0.0 && h > 0.0 {
                    if let crate::cx::OsType::LinuxWindow(params) = &mut self.os_type { params.custom_window_chrome = true; }
                }
                // the window buttons' rect and the window level, ahead of the `Geom` that carries them on
                let window_id = window_id(window);
                if self.windows.is_valid(window_id) {
                    // Do not mix native points into the current layout geometry: it is the
                    // old side of the next change, and repeated Geom events must scale once.
                    self.hal.windows.entry(window_id.0).or_default().chrome = Some((Rect { pos: dvec2(x, y), size: dvec2(w, h) }, topmost));
                    #[cfg(target_os = "linux")]
                    {
                        let window = &mut self.windows[window_id];
                        window.uses_client_side_decorations = w > 0.0 && h > 0.0;
                        window.draws_chrome_buttons = window.uses_client_side_decorations;
                    }
                }
            }
            HalEvent::CloseRequested { window } => {
                let window_id = window_id(window);
                if !self.windows.is_valid(window_id) {
                    return true;
                }
                let accept_close = Rc::new(Cell::new(true));
                self.call_event_handler(&Event::WindowCloseRequested(WindowCloseRequestedEvent { window_id, accept_close: accept_close.clone() }));
                if accept_close.get() {
                    crate::remote::note_window_close_requested(window_id.id());
                    // the user dismissed it: the app does not close its own window this way
                    self.windows[window_id].is_created = false;
                    self.hal.frames.w.window_close(window);
                    self.hal.close_pending = Some(std::time::Instant::now());
                } else {
                    // kept: the app draws on
                    self.hal.close_pending = None;
                }
            }
            HalEvent::Closed { window } => {
                self.hal.close_pending = None;
                let window_id = window_id(window);
                if !self.windows.is_valid(window_id) {
                    return true;
                }
                let user_closed = crate::remote::take_window_close_requested(window_id.id()) || self.windows[window_id].is_created;
                let title = self.windows[window_id].create_title.clone();
                self.a11y.close_window(window_id);
                self.hal_cancel_internal_drag();
                self.call_event_handler(&Event::WindowClosed(WindowClosedEvent { window_id }));
                self.app_activity_focus(window_id, false);
                self.windows[window_id].is_created = false;
                if user_closed {
                    crate::remote::note_user_closed_window(window_id.id(), &title);
                }
                self.hal.windows.remove(&window_id.0);
                if self.hal_hosted_extra_window(window_id) {
                    Self::send_hosted_window(makepad_hal::window_controls::HostedWindow::new(window_id.id(), makepad_hal::window_controls::hosted_window_op::CLOSED));
                }
                if let Some(hosted) = self.hal.hosted.as_mut() {
                    hosted.window_closed(window_id);
                }
                self.hal.frames.window_closed(hal_window_id(window_id));
                // a tray app lives on in its tray without windows; an offscreen XR window (a remote
                // headset's slot, `info_flags::XR_OFFSCREEN`) is on no screen: the app ends with its
                // last window that is (Sandbox serving a headset closed by its caption)
                let offscreen_xr = self.hal.xr.as_ref().filter(|_| self.xr_offscreen()).map(|xr| xr.window.0);
                if !self.hal.windows.iter().any(|(id, w)| w.confirmed && Some(*id) != offscreen_xr) && !self.has_tray() {
                    if user_closed {
                        crate::remote::note_user_closed_last_window();
                    }
                    // why it closed is the backend's line before this one (makepad-hal: ...)
                    if Self::log_says_ends() {
                        crate::log!("hal: the last window closed ({title:?})");
                    }
                    self.call_event_handler(&Event::Shutdown);
                    return false;
                }
            }
            HalEvent::PopupDismissed { window } => {
                let window_id = window_id(window);
                self.call_event_handler(&Event::PopupDismissed(PopupDismissedEvent { window_id, reason: PopupDismissReason::FocusLost }));
                // a dismissed popup may hear of no focus loss of its own
                self.app_activity_focus(window_id, false);
            }
            HalEvent::DragQuery { window, x, y } => {
                let answer = self.hal_drag_query(window, x, y);
                // only AppKit sends the press after the query was asked and before it is answered
                self.hal.caption_query = (cfg!(target_os = "macos") && answer == Some(input::drag_query::CAPTION)).then_some((window, x, y));
                if let Some(answer) = answer {
                    // what a double click there does: the window's own declaration (a host WM reads it)
                    let fullscreen = self.windows[window_id(window)].double_click_fullscreen;
                    self.hal.frames.w.drag_reply(window, input::reply::QUERY, answer, fullscreen);
                }
            }
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            HalEvent::AppMessage { message, .. } if message == makepad_hal::wm_socket::HOST_ATTACHED.as_bytes() => {
                self.call_event_handler(&Event::HostAttached);
            }
            HalEvent::AppMessage { window, message } => {
                self.dispatch_studio_msg(makepad_studio_protocol::StudioToApp::Custom(String::from_utf8_lossy(message).into_owned()),
                    window_id(window), dvec2(0.0, 0.0));
            }
            HalEvent::ChildMessage { child, message } => {
                self.call_event_handler(&Event::ChildMessage { child, message: String::from_utf8_lossy(message).into_owned() });
            }
            HalEvent::ParentDragQuery { window, request, x, y } => {
                if let Some(answer) = self.hal_drag_query(window, x, y) {
                    self.hal.frames.w.child_drag_reply(window, request, answer);
                }
            }
            HalEvent::DragOver { window, x, y, phase: _, count, items } => {
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                let mut abs = dvec2(x, y);
                self.dpi_override_scale(&mut abs, window_id);
                let response = Arc::new(Mutex::new(DragResponse::None));
                self.call_event_handler(&Event::Drag(DragEvent {
                    window_id,
                    modifiers: Default::default(),
                    handled: Arc::new(Mutex::new(false)),
                    abs,
                    items: Arc::new(drag_items(items, count)),
                    response: response.clone(),
                }));
                self.drag_drop.cycle_drag();
                let answer = match *response.lock().unwrap() {
                    DragResponse::None => input::drag_response::NONE,
                    DragResponse::Copy => input::drag_response::COPY,
                    DragResponse::Link => input::drag_response::LINK,
                    DragResponse::Move => input::drag_response::MOVE,
                };
                self.hal.frames.w.drag_reply(window, input::reply::OVER, answer, false);
            }
            HalEvent::DragDrop { window, x, y, dropped, count, items } => {
                let window_id = window_id(window);
                if !self.window_accepts_input(window_id) {
                    return true;
                }
                if dropped {
                    let mut abs = dvec2(x, y);
                    self.dpi_override_scale(&mut abs, window_id);
                    self.call_event_handler(&Event::Drop(DropEvent {
                        window_id,
                        modifiers: Default::default(),
                        handled: Arc::new(Mutex::new(false)),
                        abs,
                        items: Arc::new(drag_items(items, count)),
                    }));
                    self.drag_drop.cycle_drag();
                } else {
                    // a drag that ended without a drop: the buttons are released all the same
                    self.call_event_handler(&Event::MouseUp(MouseUpEvent {
                        abs: dvec2(-100000.0, -100000.0),
                        button: MouseButton::PRIMARY,
                        window_id,
                        modifiers: Default::default(),
                        time,
                    }));
                    self.fingers.mouse_up(MouseButton::PRIMARY);
                    self.fingers.cycle_hover_area(id!(mouse).into());
                }
                self.call_event_handler(&Event::DragEnd);
                self.drag_drop.cycle_drag();
            }
            HalEvent::ResizeLoop { .. } => {} // the main thread tracks the resize, the sessions run on
            HalEvent::MenuCmd { cmd } => self.call_event_handler(&Event::MacosMenuCommand(LiveId(cmd))),
            HalEvent::TrayMenu { tray, item } => self.call_event_handler(&Event::TrayMenu(crate::tray::TrayMenuEvent { tray: LiveId(tray), item: LiveId(item) })),
            HalEvent::TrayClick { tray, x, y, w, h, screen } => {
                use crate::makepad_math::{dvec2, Rect};
                let anchor = Rect { pos: dvec2(x, y), size: dvec2(w, h) };
                let screen = Rect { pos: dvec2(screen[0] as f64, screen[1] as f64), size: dvec2(screen[2] as f64, screen[3] as f64) };
                self.call_event_handler(&Event::TrayClick(crate::tray::TrayClickEvent { tray: LiveId(tray), anchor, screen }))
            }
            HalEvent::NotifyClick { id } => self.call_event_handler(&Event::NotificationClick(crate::notification::NotificationClickEvent { id: LiveId(id) })),

            // ---- app
            // (a background launch holds it until the app asks for its UI)
            HalEvent::Startup {} => {
                self.hal.startup_held = true;
                self.hal_try_start_ui();
            }
            HalEvent::Lifecycle { kind } => match kind {
                makepad_hal::lifecycle::FOREGROUND => {
                    self.hal.in_background = false;
                    if !self.hal.font_events.is_empty() {
                        self.redraw_all();
                    }
                    self.call_event_handler(&Event::Foreground);
                }
                makepad_hal::lifecycle::BACKGROUND => {
                    self.hal.in_background = true;
                    self.call_event_handler(&Event::Background);
                }
                makepad_hal::lifecycle::PAUSE => {
                    #[cfg(any(target_os = "android", target_os = "ios", target_os = "tvos"))]
                    self.app_activity_resumed(false);
                    self.call_event_handler(&Event::Pause);
                }
                makepad_hal::lifecycle::RESUME => {
                    #[cfg(any(target_os = "android", target_os = "ios", target_os = "tvos"))]
                    self.app_activity_resumed(true);
                    // Java may cover the surface across a pause, and only a present lifts that.
                    #[cfg(target_os = "android")]
                    self.redraw_all();
                    self.call_event_handler(&Event::Resume);
                }
                // the window's focus has its own event; the surface is the backend's (it rebuilds
                // the swapchain and reports the geometry), Cx only paints into the new one
                makepad_hal::lifecycle::FOCUS_GAINED | makepad_hal::lifecycle::FOCUS_LOST => {}
                makepad_hal::lifecycle::SURFACE_LOST => {
                    self.hal.surface_lost = true;
                    self.remote_activity.clear_held();
                    self.hal_cancel_internal_drag();
                }
                makepad_hal::lifecycle::SURFACE_AVAILABLE => {
                    self.hal.surface_lost = false;
                    self.hal_repaint_all(RepaintAll::SurfaceBack);
                }
                makepad_hal::lifecycle::SHUTDOWN => {
                    crate::log!("hal: the app ends: the system is ending the session");
                    self.call_event_handler(&Event::Shutdown);
                    return false;
                }
                _ => {
                    self.request_quit(QuitReason::App);
                    if !self.hal_handle_platform_ops() {
                        if Self::log_says_ends() {
                            crate::log!("hal: the app quit: the window system asked it to (lifecycle {kind})");
                        }
                        self.call_event_handler(&Event::Shutdown);
                        return false;
                    }
                }
            },
            HalEvent::Timer { timer } => {
                let e = TimerEvent { time: Some(time), timer_id: timer as u64 };
                self.handle_script_timer(&e);
                self.call_event_handler(&Event::Timer(e));
            }
            HalEvent::Wake {} => self.hal.wake = true,
            HalEvent::AppOpen { count, items } => {
                // the OS asks the app to open files and URLs
                let items: Vec<AppOpenItem> = read_drag_items(items, count)
                    .into_iter()
                    .map(|(kind, value)| match kind {
                        input::drag_item::FILE => AppOpenItem::Path(value.into()),
                        _ => AppOpenItem::Url(value),
                    })
                    .collect();
                // none: the user opened the running app again with no window on screen (macOS
                // reopen, its Dock icon): like a later launch of a single-instance app
                let source = if items.is_empty() { AppOpenSource::SecondInstance } else { AppOpenSource::System };
                crate::app_open::post(items, source);
            }

            // ---- child windows and domains (this app is a parent)
            HalEvent::ChildWindow { window, child, texture, w, h, dpi, title } => {
                self.call_event_handler(&Event::ChildWindow(ChildWindowEvent {
                    child,
                    window: crate::os::hal::lent_id(window),
                    texture: crate::os::hal::lent_id(texture),
                    width: w,
                    height: h,
                    dpi: dpi as f64,
                    title: String::from_utf8_lossy(title).into_owned(),
                }));
                self.hal_repaint_lent(Some(texture));
            }
            HalEvent::ChildChrome { window, child, own } => {
                self.call_event_handler(&Event::ChildWindowAction(ChildWindowActionEvent {
                    child, window: LentId { index: window.index, gen: window.gen }, action: ChildWindowAction::OwnChrome(own),
                }));
            }
            HalEvent::ChildDragAnswer { window, child, request, answer } => {
                let response = match answer {
                    input::drag_query::CAPTION => WindowDragQueryResponse::Caption,
                    input::drag_query::CLIENT => WindowDragQueryResponse::Client,
                    input::drag_query::SYS_MENU => WindowDragQueryResponse::SysMenu,
                    _ => WindowDragQueryResponse::NoAnswer,
                };
                self.call_event_handler(&Event::ChildWindowAction(ChildWindowActionEvent {
                    child, window: LentId { index: window.index, gen: window.gen }, action: ChildWindowAction::DragAnswer { request, response },
                }));
            }
            HalEvent::ChildTopmost { window, child, on } => {
                self.call_event_handler(&Event::ChildWindowAction(ChildWindowActionEvent {
                    child, window: LentId { index: window.index, gen: window.gen }, action: ChildWindowAction::Topmost(on),
                }));
            }
            HalEvent::ChildWindowState { window, child, state } => {
                self.call_event_handler(&Event::ChildWindowAction(ChildWindowActionEvent {
                    child, window: LentId { index: window.index, gen: window.gen }, action: ChildWindowAction::State(state),
                }));
            }
            HalEvent::ChildFrame { window, child, texture, frame } => {
                self.call_event_handler(&Event::ChildFrame(ChildFrameEvent {
                    child,
                    window: crate::os::hal::lent_id(window),
                    texture: crate::os::hal::lent_id(texture),
                    frame,
                }));
            }
            HalEvent::ChildWindowClosed { window, child } => {
                self.call_event_handler(&Event::ChildWindowClosed(ChildWindowClosedEvent { child, window: crate::os::hal::lent_id(window) }));
                self.hal_repaint_lent(None);
            }
            HalEvent::DomainState { domain, state, phase, pct, req, text } => {
                let strs = read_strs(text, 2);
                self.call_event_handler(&Event::DomainState(DomainStateEvent {
                    domain,
                    status: domain_status(state),
                    phase,
                    percent: pct,
                    request: req,
                    app: strs.first().cloned().unwrap_or_default(),
                    message: strs.get(1).cloned().unwrap_or_default(),
                }));
            }
            // ---- the font service
            HalEvent::FontOpened { .. } | HalEvent::AtlasInfo { .. } | HalEvent::GlyphsReady { .. } | HalEvent::AtlasEvicted { .. } => self.hal_font_event(event),
            HalEvent::DomainListed { req, count, list } => {
                let domains = read_domains(list, count)
                    .into_iter()
                    .map(|d| DomainEntry { domain: d.domain, status: domain_status(d.state), phase: d.phase, percent: d.pct, app: d.app })
                    .collect();
                self.call_event_handler(&Event::DomainList(DomainListEvent { request: req, domains }));
            }

            // ---- GPU
            HalEvent::GpuBudget { epoch, device_bytes, used_bytes } => {
                if self.gpu_admission.update(epoch, device_bytes, used_bytes) {
                    crate::thread::SignalToUI::set_ui_signal();
                }
            }
            HalEvent::XrFrame { window: _, display_ns, frame } => {
                self.hal_xr_frame(display_ns, frame);
            }
            HalEvent::XrDepth { window: _, display_ns, depth } => {
                self.hal_xr_depth(display_ns, depth);
            }
            HalEvent::XrSpace { window: _, generation } => {
                self.hal_xr_space(generation);
            }
            HalEvent::XrDisplay { window: _, views, kind } => {
                self.hal_xr_display(views, kind);
            }
            HalEvent::ArFrame { seq, time_ns, tracking, camera, intrinsics, image, picture, depth, depth_confidence } => {
                let frame = makepad_hal::ArFrameInfo { seq, time_ns, tracking, camera, intrinsics, image, picture, depth, depth_confidence };
                self.call_event_handler(&Event::ArFrame(frame.into()));
            }
            HalEvent::ArState { state, code } => {
                if let Some(event) = crate::ArStateEvent::from_hal(state, code) {
                    self.call_event_handler(&Event::ArState(event));
                }
            }
            HalEvent::FrameReady { window, next_ns } => {
                let window_id = window_id(window);
                if self.windows.is_valid(window_id) {
                    self.hal.beat = true;
                    self.hal.ready_flip = Some(next_ns);
                    if let Some(xr) = self.hal.xr.as_ref().filter(|xr| xr.window == window_id) {
                        self.hal.xr_beat = true;
                        // the headset's frame comes right before this and is stamped on the same clock
                        self.hal.frame_interval = next_ns.saturating_sub(xr.display_ns) as f64 / 1e9;
                    } else {
                        let flags = self.hal_info_flags();
                        if flags & makepad_hal::info_flags::DISPLAY_CLOCK != 0 {
                            self.hal.frame_tick = Some(time);
                        }
                        if next_ns > time_ns && flags & makepad_hal::info_flags::DIRECT_DISPLAY == 0 {
                            // a direct display's `next_ns` is only its next vblank, so there we stay at 0 and wait for the due
                            self.hal.frame_interval = (next_ns - time_ns) as f64 / 1e9;
                        }
                    }
                    if let Some(w) = self.hal.windows.get_mut(&window_id.0) {
                        w.paced = true;
                        w.credit = true;
                    }
                    makepad_hal::profile::credit();
                }
            }
            HalEvent::Redraw { window: _, owners } => {
                if owners {
                    self.arm_draw_owners();
                }
                self.redraw_all();
            }
            HalEvent::FramePartial { window: _, frame } => {
                // its pipeline's PipelineReady repaints; an offscreen render asks `frames_partial`
                let partial = &mut self.textures.1.partial;
                if partial.len() >= 256 {
                    partial.pop_front();
                }
                partial.push_back(frame);
                // a paint the backend left draws out of was not whole after all
                for id in self.passes.id_iter().collect::<Vec<_>>() {
                    self.passes[id].frame_left_out(frame);
                }
            }
            HalEvent::DispatchTime { name, gpu_ns } => {
                if let Ok(name) = std::str::from_utf8(name) { crate::gpu_frame_timer::record_dispatch(name, gpu_ns); }
            }
            HalEvent::FrameDone { window, frame, gpu_ns, present_ns, gpu_start, gpu_end } => {
                self.pass_load.done(frame, gpu_ns);
                self.hal.frames.gpu_times.done(frame, gpu_ns);
                if let Some((group, name, closes)) = self.hal.frames.timings.remove(&frame) {
                    if gpu_ns > 0 {
                        crate::gpu_frame_timer::record_pass(group, &name, gpu_start, gpu_end);
                    }
                    if closes { crate::gpu_frame_timer::finish_frame(group); }
                }
                let presented = self.hal.frames.frame_done(window, frame);
                let window_frame = presented.is_some();
                if window_frame && gpu_ns > 0 {
                    let recent = &mut self.hal.window_gpu_ns;
                    recent[self.hal.window_gpu_next % recent.len()] = gpu_ns;
                    self.hal.window_gpu_next += 1;
                    // PerfMonitor "gpu" channel: a presented window frame's GPU time
                    // (a no-op unless the monitor is enabled)
                    crate::perf_monitor::perf_gpu_frame_completed(gpu_ns as f64 * 1e-9);
                }
                self.hal_a11y_presented();
                // a draw item's backing is reusable once the frame that last read it is done
                self.textures.1.serials.complete(frame);
                self.fb_retire_free_items(frame);
                self.poll_texture_lifetimes();
                self.hal.frames_done += 1;
                match self.hal.hosted.as_mut().map(|h| h.completed(window, frame)) {
                    Some(crate::os::hal::HostedDone::Publish(draw)) => {
                        use std::sync::atomic::{AtomicBool, Ordering};
                        static APP_DRAWN: AtomicBool = AtomicBool::new(false);
                        if window_frame { self.hal_window_presented(present_ns, frame); }
                        #[cfg(all(target_os = "linux", not(makepad_os)))]
                        self.hal.frames.w.hosted_presented(window, frame);
                        Self::send_studio_message(crate::studio::AppToStudio::DrawCompleteAndFlip(draw));
                        if !APP_DRAWN.swap(true, Ordering::Relaxed) {
                            Self::send_studio_message(crate::studio::AppToStudio::Custom(makepad_hal::window_controls::HostedAppFrame.to_json()));
                        }
                    }
                    // a hosted frame the GPU dropped: nothing to publish, paint it again
                    #[cfg(all(target_os = "linux", not(makepad_os)))]
                    Some(crate::os::hal::HostedDone::Dropped) => self.hal_repaint_all(RepaintAll::FrameDropped),
                    // the HAL presented the window's frame itself (other targets' frames are passes)
                    Some(crate::os::hal::HostedDone::Unknown) | None => if window_frame { self.hal_window_presented(present_ns, frame) },
                }
                // (the first frame the HAL finished is the first one on the glass; once per app)
                crate::startup_trace_first_present();
                // The FPS and frame-gap clocks follow window presentations. A single
                // presentation can finish many texture passes. XR counts its stereo window.
                if self.hal.xr.as_ref().map_or(true, |xr| hal_window_id(xr.window) == window) {
                    // the patches the frame on the glass was built with: a tool's "→ frame" of a
                    // live edit is the first one that has it (an animating app's frame count says
                    // nothing about the edit)
                    if let Some(patches) = presented {
                        crate::cx::relax_frame_patch(patches);
                        crate::cx::relax_frame_done();
                    }
                }
            }
            HalEvent::PipelineReady { pipeline } => {
                // a draw built before the pipeline was ready was skipped by the HAL: paint again
                if self.hal.frames.pipeline_ready(pipeline) {
                    self.hal_repaint_all(RepaintAll::PipelineReady);
                }
            }
            HalEvent::PipelineLayoutReady { pipeline, layout } => {
                if self.hal.frames.pipeline_layout_ready(pipeline, layout) {
                    self.hal_repaint_all(RepaintAll::PipelineReady);
                }
            }
            HalEvent::PipelineLayoutFailed { pipeline, layout, log } => {
                let log = String::from_utf8_lossy(log);
                if let Some(shader) = self.hal.frames.pipeline_layout_failed(pipeline, layout, &log) {
                    let name = self.draw_shaders.shaders.get(shader).map(|s| s.debug_id).unwrap_or_default();
                    crate::error!("hal: shader {:?} pipeline variant failed: {}", name, log);
                    self.hal_repaint_all(RepaintAll::PipelineFailed);
                }
            }
            HalEvent::PipelineFailed { pipeline, log } => {
                let log = String::from_utf8_lossy(log);
                if let Some((shader, waited)) = self.hal.frames.pipeline_failed(pipeline, &log) {
                    let name = self.draw_shaders.shaders.get(shader).map(|s| s.debug_id).unwrap_or_default();
                    let error = format!("hal: pipeline of shader {:?} failed: {}", name, log);
                    crate::shader_error::note(error.clone());
                    crate::error!("{}", error);
                    // a pass that kept its picture for this pipeline paints again
                    if waited { self.hal_repaint_all(RepaintAll::PipelineFailed); }
                }
            }
            HalEvent::BufferEvicted { buffer } => {
                let Some(evicted) = self.hal.frames.buffer_evicted(buffer) else { return true };
                for (list, item) in evicted {
                    if list < self.draw_lists.0.pool.len() && !self.draw_lists.is_slot_freed(list) {
                        let items = &mut self.draw_lists.0.pool[list].item.draw_items;
                        if item < items.len() {
                            let it = items.binding_mut(item);
                            it.retained_gpu_evicted = true;
                            if let Some(call) = it.kind.draw_call_mut() {
                                call.instance_dirty = true;
                            }
                        }
                    }
                }
                self.hal_repaint_all(RepaintAll::BufferEvicted);
            }
            HalEvent::TextureEvicted { texture } => {
                // the HAL gave back the storage of a transient target nothing used for a while:
                // the allocation is released here too, and the producers paint it when it is
                // sampled again (the builder notices)
                // The pool slot may have been freed and handed to a new texture
                // after the HAL sent this: only a live generation is released.
                if let Some(id) = self.hal.frames.texture_pool_id(texture) {
                    if self.textures.0.is_live_generation(id.0, id.generation()) {
                        self.release_texture_allocation(id);
                        // A volume that could not be staged retains the edited CPU image.
                        // Wake a static scene as well so the next draw retries the upload.
                        if matches!(self.textures[id].format, crate::TextureFormat::VecVolume(_)) {
                            self.redraw_all();
                        }
                    }
                }
            }
            HalEvent::DeviceLost { generation, dispatches } => {
                // Nothing is drawn until DeviceReset: the event loop waits on the HAL's events
                // (no frames are built or asked of a host meanwhile), so this is said once.
                if !std::mem::replace(&mut self.hal.device_lost, true) {
                    let next = if self.gpu_device_recovers() { "waiting for the HAL to replace it" } else { "this backend cannot replace a device: it is gone for this session" };
                    crate::error!("hal: GPU device {generation} was lost; pending compute=[{}]; {next}", String::from_utf8_lossy(dispatches));
                    self.hal_fail_device_readbacks();
                    self.call_event_handler(&Event::GpuLost);
                }
                // frames sent to the lost device are never published to a host; its shared
                // images are imported again after the reset
                if let Some(hosted) = self.hal.hosted.as_mut() {
                    hosted.device_lost();
                }
            }
            HalEvent::DeviceReset { generation } => self.hal_device_reset(generation),
            HalEvent::BackendChanged { info } => match makepad_hal::HalInfo::from_bytes(info) {
                Some(info) => self.hal_backend_changed(info),
                None => crate::error!("hal: BackendChanged came without the new backend's info"),
            },
            HalEvent::GpuPressure { wanted_mb, free_mb, budget_mb, reserve_mb, failed } => {
                self.call_event_handler(&Event::GpuPressure(GpuPressureEvent { wanted_mb, free_mb, budget_mb, reserve_mb, failed }));
            }
            HalEvent::TextureShared { texture, handle } => {
                self.hal.frames.texture_shared(texture, handle);
                self.redraw_all();
            }
            #[cfg(not(target_os = "android"))]
            HalEvent::GlShare { display, config, context } => self.hal.gl.share = Some([display, config, context]),
            #[cfg(target_os = "android")]
            HalEvent::GlShare { .. } => {}
            HalEvent::TextureImported { texture, ok } => {
                // Forget the failed binding so a cached plane is imported again.
                // A late reply must not invalidate a new occupant of the slot.
                if !ok {
                    if let Some(id) = self.hal.frames.texture_pool_id(texture) {
                        if self.textures.0.is_live_generation(id.0, id.generation())
                            && matches!(self.textures[id].format, crate::TextureFormat::VideoYuvPlane) {
                            self.release_texture_allocation(id);
                        }
                    }
                }
                if let Some(draw) = self.hal.hosted.as_mut().and_then(|hosted| hosted.imported(texture, ok)) {
                    Self::send_studio_message(crate::studio::AppToStudio::DrawCompleteAndFlip(draw));
                }
            }
            HalEvent::Readback { req, status, rect, lease } => {
                use makepad_hal::buffers::Wire;
                let pixels = (lease.len() == makepad_hal::lease::Record::SIZE).then(|| {
                    let record = makepad_hal::lease::Record::read(lease);
                    // SAFETY: this event transfers one lease from the HAL in this process.
                    unsafe { texture_readback_pixels(record) }
                });
                self.hal_readback(req, status, rect, pixels);
            }
            HalEvent::BufferLeases { req, status, records } => self.hal_buffer_leases(req, status, records),

            // ---- results
            HalEvent::PrintResult { req, status, message } => {
                use crate::print::{PrintResult, PrintResultEvent};
                use makepad_hal::print_status;
                let Some(id) = self.hal.prints.remove(&req) else { return true };
                let result = match status {
                    print_status::PRINTED => PrintResult::Printed,
                    print_status::CANCELLED => PrintResult::Cancelled,
                    print_status::UNSUPPORTED => PrintResult::Unsupported,
                    print_status::FAILED => PrintResult::Failed(String::from_utf8_lossy(message).into_owned()),
                    _ => PrintResult::Failed(format!("unknown print status {status}: {}", String::from_utf8_lossy(message))),
                };
                self.call_event_handler(&Event::PrintResult(PrintResultEvent { id, result }));
            }
            HalEvent::DialogResult { req, count, paths } => {
                use crate::file_dialogs::FileDialogAction as A;
                use crate::os::DialogKind as K;
                let Some(dialog) = self.hal.dialogs.remove(&req) else { return true };
                let mut paths: Vec<std::path::PathBuf> = makepad_hal::buffers::read_strs(paths, count).into_iter().map(Into::into).collect();
                let id = dialog.id;
                let action = match (dialog.kind, paths.is_empty()) {
                    (K::SelectFile, true) => A::FileCancelled { id },
                    (K::SelectFile, false) => A::FileSelected { id, paths },
                    (K::SaveFile, true) => A::SaveFileCancelled { id },
                    (K::SaveFile, false) => A::SaveFileSelected { id, path: paths.swap_remove(0) },
                    (K::SelectFolder | K::SaveFolder, true) => A::FolderCancelled,
                    (K::SelectFolder | K::SaveFolder, false) => A::FolderSelected(paths.swap_remove(0)),
                };
                Cx::post_action(action);
            }
            HalEvent::A11yState { consumers, .. } => {
                self.a11y_native_consumers = consumers;
                self.a11y_consumers_changed(consumers | self.a11y_host_consumers);
            }
            HalEvent::A11yAction { window, bytes, .. } => {
                match makepad_a11y::wire::decode_action(bytes) {
                    Ok(action) => self.dispatch_a11y_action(window_id(window), action),
                    Err(error) => crate::error!("{error}"),
                }
            }
            HalEvent::A11yLookup { seq, query } => {
                match std::str::from_utf8(query) {
                    Ok(query) => self.a11y_lookup(seq, query),
                    Err(error) => crate::error!("semantic lookup: {error}"),
                }
            }
            HalEvent::Query { req, bytes } => self.hal_answer_query(req, bytes),

            // ---- media
            e @ (HalEvent::VideoPrepared { .. } | HalEvent::VideoFrame { .. } | HalEvent::VideoStatus { .. } | HalEvent::VideoRanges { .. } | HalEvent::AudioDevices { .. } | HalEvent::MidiPorts { .. } | HalEvent::GameDevices { .. } | HalEvent::GameInput { .. } | HalEvent::Location { .. } | HalEvent::Permission { .. }) => self.hal_media_event(e),
            e @ (HalEvent::VideoInputs { .. } | HalEvent::CameraFrame { .. }) => self.hal_camera_event(e),
            e @ HalEvent::ScreenSurface { .. } => self.hal_media_event(e),
            HalEvent::MidiData { port, data } => self.hal_midi_data(port, data, time_ns),
        }
        true
    }

    fn window_accepts_input(&self, window_id: WindowId) -> bool {
        self.windows.is_valid(window_id) && self.windows[window_id].is_created
    }

    /// Every pass paints again (a pipeline became ready, a retained buffer was given back).
    /// `DeviceReset`: the HAL made a new GPU device and kept every id; what the old device held
    /// is uploaded again and every target painted again. Frames the old device dropped are done.
    pub(crate) fn hal_device_reset(&mut self, generation: u32) {
        self.hal_retire_device_reads();
        crate::log!("hal: GPU device {generation} is up; uploading and painting again");
        self.hal.device_lost = false;
        self.hal.device_generation += 1;
        let serial = self.frame_submission_serial();
        self.textures.1.serials.complete(serial);
        self.fb_retire_free_items(serial);
        self.poll_texture_lifetimes();
        let textures = &self.textures;
        let reupload = |slot: usize, gen: u64| {
            textures.0.is_live_generation(slot, gen) && textures[crate::texture::TextureId::from_pool_slot(slot, gen)].format.is_vec()
        };
        let items = self.hal.frames.device_reset(reupload);
        for (list, item) in items {
            if list < self.draw_lists.0.pool.len() && !self.draw_lists.is_slot_freed(list) {
                let items = &mut self.draw_lists.0.pool[list].item.draw_items;
                if item < items.len() {
                    let it = items.binding_mut(item);
                    it.retained_gpu_evicted = true;
                    if let Some(call) = it.kind.draw_call_mut() {
                        call.instance_dirty = true;
                    }
                }
            }
        }
        self.hal_repaint_all(RepaintAll::DeviceReset);
        // what only the GPU held is the app's to redo (`Event::GpuReset`)
        self.call_event_handler(&Event::GpuReset);
        self.redraw_all();
    }

    /// The HAL draws with another backend now (Android's GLES fallback): we take its info and
    /// compile every shader for its dialect. The `DeviceReset` right after repaints everything.
    pub(crate) fn hal_backend_changed(&mut self, info: makepad_hal::HalInfo) {
        let info = makepad_hal::HalInfo { session: self.hal.info.map_or(info.session, |i| i.session), ..info };
        crate::log!("hal: the HAL moved to another backend ({}), compiling every shader for it", info.device_name());
        self.hal_take_info(info);
        self.hal.frames.backend_changed(info);
        self.hal_recompile_shaders();
    }

    /// Paints the passes that show `surface` of a child again, or with `None` any child's: its
    /// window came, changed or went. What shows those passes follows, as after any repaint.
    fn hal_repaint_lent(&mut self, surface: Option<Id>) {
        let surface = surface.map(|id| (id.index as u64) << 32 | id.gen as u64);
        for id in self.passes.id_iter().collect::<Vec<_>>() {
            if self.passes[id].main_draw_list_id.is_some_and(|list| self.list_shows_lent(list, surface)) {
                self.passes[id].paint_dirty = true;
            }
        }
    }

    fn list_shows_lent(&self, list: crate::draw_list::DrawListId, surface: Option<u64>) -> bool {
        let list = &self.draw_lists[list];
        (0..list.draw_items.len()).any(|i| {
            let kind = &list.draw_items[i].kind;
            kind.sub_list().is_some_and(|sub| self.list_shows_lent(sub, surface))
                || kind.draw_call().is_some_and(|call| call.texture_slots.iter().flatten().any(|texture| {
                    self.hal.frames.lent_surface(texture.texture_id()).is_some_and(|lent| surface.is_none_or(|s| s == lent))
                }))
        })
    }

    pub(crate) fn hal_repaint_all(&mut self, why: RepaintAll) {
        for id in self.passes.id_iter().collect::<Vec<_>>() {
            if self.passes[id].main_draw_list_id.is_some() {
                self.passes[id].paint_dirty = true;
            }
        }
        if let Some(line) = self.hal.repaint_all.count(why, Self::time_now()) {
            crate::trace!("hal", "{line}");
        }
    }

    fn hal_drag_query(&mut self, window: Id, x: f64, y: f64) -> Option<u32> {
        let window_id = window_id(window);
        if !self.window_accepts_input(window_id) { return None; }
        let mut abs = dvec2(x, y);
        self.dpi_override_scale(&mut abs, window_id);
        let response = Rc::new(Cell::new(WindowDragQueryResponse::NoAnswer));
        self.call_event_handler(&Event::WindowDragQuery(WindowDragQueryEvent { window_id, abs, response: response.clone() }));
        Some(match response.get() {
            WindowDragQueryResponse::NoAnswer => input::drag_query::NO_ANSWER,
            WindowDragQueryResponse::Client => input::drag_query::CLIENT,
            WindowDragQueryResponse::Caption => input::drag_query::CAPTION,
            WindowDragQueryResponse::SysMenu => input::drag_query::SYS_MENU,
        })
    }

    /// The window's geometry as the HAL reports it: the same bookkeeping macOS did when Cocoa
    /// told it (dpi override, layout size, redraw on a size or dpi change).
    pub(crate) fn hal_window_geom(&mut self, window_id: WindowId, position: Vec2d, inner_size: Vec2d, dpi: f64, state: u32) {
        if !self.windows.is_valid(window_id) {
            return;
        }
        let hal_window = self.hal.windows.entry(window_id.0).or_default();
        let first = !hal_window.confirmed;
        hal_window.confirmed = true;
        let old_geom = self.windows[window_id].window_geom.clone();
        let mut new_geom = old_geom.clone();
        if let Some((buttons, topmost)) = hal_window.chrome {
            new_geom.window_chrome_buttons = buttons;
            new_geom.is_topmost = topmost;
        }
        new_geom.position = position;
        new_geom.inner_size = inner_size;
        new_geom.outer_size = inner_size;
        new_geom.dpi_factor = dpi;
        // A hosted window is fullscreen when its host window manager says so (`HostedFullscreen`).
        new_geom.is_fullscreen = state == window_state::FULLSCREEN || self.windows[window_id].hosted_fullscreen;
        new_geom.is_maximized = state == window_state::MAXIMIZE;
        let safe = self.hal.safe_area;
        let window = &mut self.windows[window_id];
        if state == window_state::RESTORE && !window.hosted_fullscreen
            && position.x.is_finite() && position.y.is_finite()
            && inner_size.x.is_finite() && inner_size.y.is_finite()
            && inner_size.x > 0.0 && inner_size.y > 0.0
        {
            window.windowed_frame = Some((position, inner_size));
        }
        window.os_dpi_factor = Some(dpi);
        #[cfg(target_os = "linux")]
        { window.wayland_is_fullscreen = new_geom.is_fullscreen; }
        let mut new_geom = window.native_window_geom_to_layout(new_geom);
        new_geom.safe_area_insets = window.native_safe_area_insets_to_layout(safe);
        window.window_geom = new_geom.clone();
        if first || old_geom.dpi_factor != new_geom.dpi_factor || old_geom.inner_size != new_geom.inner_size {
            if let Some(main_pass_id) = self.windows[window_id].main_pass_id {
                self.redraw_pass_and_child_passes(main_pass_id);
            }
        }
        self.call_event_handler(&Event::WindowGeomChange(WindowGeomChangeEvent { window_id, old_geom, new_geom }));
    }

    /// Copy or cut: asks the focused widget for its text and puts the answer on the clipboard.
    /// A copy or cut of nothing (no selection) leaves the clipboard as it is.
    pub(crate) fn hal_clipboard_chord(&mut self, copy: bool) {
        let e = TextClipboardEvent::default();
        let event = if copy { Event::TextCopy(e.clone()) } else { Event::TextCut(e.clone()) };
        self.call_event_handler(&event);
        if let Some(write) = e.written() {
            if let Some(sender) = self.injected_by() {
                *self.injected_clipboard(sender) = write;
            } else {
                self.hal_clipboard_write(write);
            }
        }
    }

    /// Puts a copy on the clipboard: a hosted child's goes to its host's.
    pub(crate) fn hal_clipboard_write(&mut self, write: ClipboardWrite) {
        if self.hal.hosted.is_some() {
            Self::send_hosted_clipboard(write);
        } else {
            let data = makepad_hal::clipboard::ClipboardData {
                text: write.text,
                html: write.html.unwrap_or_default(),
                markdown: write.markdown.unwrap_or_default(),
                ..Default::default()
            };
            self.hal.frames.w.clip_set(&data.pack());
        }
    }

    /// A touch update (`TouchUpdate` carries every touch, a lifted one as `Stop`: the widgets turn
    /// it into the finger up). A cancel is `HalEvent::TouchCancel`, never a `Stop`.
    fn touch_update(&mut self, e: TouchUpdateEvent) {
        if e.touches.is_empty() {
            return;
        }
        self.fingers.process_touch_update_start(e.time, &e.touches);
        let e = Event::TouchUpdate(e);
        self.call_event_handler(&e);
        let Event::TouchUpdate(e) = e else { return };
        // an internal drag rides the touch: a lifted finger drops it, a moving one drags it
        if self.hal.internal_drag_items.is_some() {
            if let Some(touch) = e.touches.iter().find(|t| t.state == TouchState::Stop) {
                if let Some(items) = self.hal.internal_drag_items.take() {
                    self.call_event_handler(&Event::Drop(DropEvent {
                        window_id: e.window_id,
                        modifiers: e.modifiers,
                        handled: Arc::new(Mutex::new(false)),
                        abs: touch.abs,
                        items,
                    }));
                    self.drag_drop.cycle_drag();
                    self.call_event_handler(&Event::DragEnd);
                    self.drag_drop.cycle_drag();
                }
            } else if let Some(touch) = e.touches.iter().find(|t| t.state == TouchState::Move) {
                if let Some(items) = self.hal.internal_drag_items.as_ref() {
                    self.call_event_handler(&Event::Drag(DragEvent {
                        window_id: e.window_id,
                        modifiers: e.modifiers,
                        handled: Arc::new(Mutex::new(false)),
                        abs: touch.abs,
                        items: items.clone(),
                        response: Arc::new(Mutex::new(DragResponse::None)),
                    }));
                    self.drag_drop.cycle_drag();
                }
            }
        }
        self.end_touch_update(&e.touches);
    }

    /// Signals, actions, script tasks and network events the loop services on a wake and on
    /// every beat (the work macOS did on its timer-0 beat).
    pub(crate) fn hal_service_signals(&mut self) -> bool {
        let _phase = crate::thread::ui_phase(crate::thread::UiPhase::Signals);
        let internal_signal = SignalToUI::check_and_clear_internal_signal();
        // `makepad run`'s sources moved (a checkout, its upstream, an update's progress): the
        // runner woke us, and the app hears a Signal to read them (makepad_hal::sources)
        let sources = makepad_hal::sources::sources_generation();
        let sources_moved = std::mem::replace(&mut self.hal.sources_seen, sources) != sources;
        let ui_signal = SignalToUI::check_and_clear_ui_signal() | sources_moved | crate::os::hal::encode_surface::completions_open();
        let hook_signal = SignalToUI::check_and_clear_hook_signal();
        let mut did = false;
        if internal_signal || ui_signal {
            #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "macos", target_os = "windows"))]
            self.handle_termination_signal();
            self.settle_app_activity();
            self.handle_script_signals();
            did = true;
        }
        // a held Startup: the app asked for its UI, or the window system told the launch
        self.hal_try_start_ui();
        if ui_signal {
            // the signal hooks run first in it
            self.call_event_handler(&Event::Signal);
        } else if hook_signal {
            self.run_signal_hooks();
        }
        did |= hook_signal;
        // a headset linked to the app's XR server: the remote headset slot is there from now on
        // (an XR display), the app's next drawing finds it
        if !self.hal.xr_remote_seen && makepad_hal::xr_remote::hal_xr_remote_enabled() {
            self.hal.xr_remote_seen = true;
            self.redraw_all();
            did = true;
        }
        if SignalToUI::check_and_clear_action_signal() {
            self.pump_action_receiver_if_started();
            did = true;
        }
        // A network answer wakes the loop (the runtime's wake fn) with no frame to draw: read
        // here it reaches the app now. Read only on a beat, an idle app (a login page waiting
        // for its answer) left it unread until something else asked for a frame.
        self.handle_networking_events();
        self.poll_control_channel();
        self.poll_texture_readbacks();
        self.handle_actions();
        did
    }

    /// The app starts: `Event::Startup`, then every backend paints its windows once.
    pub(crate) fn hal_start_ui(&mut self) {
        #[cfg(target_os = "android")]
        self.hal_update_android_os_type();
        if self.hal.hosted.is_some() {
            Self::send_studio_message(crate::studio::AppToStudio::BeforeStartup);
            self.set_physical_keyboard_state(true);
        }
        self.call_event_handler(&Event::Startup);
        // (their pipelines compile while the windows open and the first frame is drawn)
        self.hal_startup_shaders();
        self.redraw_all();
        if crate::app_open::shown_for_person() {
            self.open_for_shown_launch();
        }
        if self.hal.hosted.is_some() {
            use crate::studio::AppToStudio;
            Self::send_studio_message(AppToStudio::AfterStartup);
            for json in crate::ime::connect_announcements() {
                Self::send_studio_message(AppToStudio::Custom(json));
            }
        }
    }

    /// The time the app clock reads, for events the loop makes itself.
    pub(crate) fn hal_now(&self) -> f64 {
        self.seconds_since_app_start()
    }

    /// Window frame `frame` reached the window system (or the host): counted, and traced at the
    /// backend's present time (`present_ns`, 0 for a frame the backend never presented).
    fn hal_window_presented(&mut self, present_ns: u64, frame: u64) {
        crate::frame_trace::note_presented();
        if present_ns != 0 {
            self.hal.frame_trace.present(present_ns as f64 * 1e-9, frame);
        }
    }
}

fn release_texture_lease(token: u64) { makepad_hal::hal_lease_release(token); }

/// # Safety
/// The HAL delivered this record in this process; its one release obligation moves here.
pub(crate) unsafe fn texture_readback_pixels(record: makepad_hal::lease::Record) -> crate::HostBuf {
    // SAFETY: the caller transfers immutable storage and its release obligation.
    unsafe { crate::HostBuf::from_lease(record.ptr as *const u8, record.len as usize, record.token, release_texture_lease) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_cancel_and_focus_loss_end_internal_drag() {
        use crate::window::WindowHandle;
        use std::{cell::RefCell, time::{Duration, Instant}};

        let events = Rc::new(RefCell::new(Vec::new()));
        let seen = events.clone();
        let clock = Rc::new(Cell::new(Instant::now()));
        let event_clock = clock.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| {
            // Observe the dispatched events even with the remote endpoint off in the harness.
            cx.remote_activity.note_native_at(event, false, event_clock.get());
            match event {
                Event::MouseMove(_) => seen.borrow_mut().push("move"),
                Event::Drag(_) => seen.borrow_mut().push("drag"),
                Event::DragEnd => seen.borrow_mut().push("end"),
                Event::Drop(_) => seen.borrow_mut().push("drop"),
                _ => {}
            }
        }));
        let first = WindowHandle::new(&mut cx);
        let other = WindowHandle::new(&mut cx);
        for id in [first.window_id(), other.window_id()] {
            cx.windows[id].is_created = true;
            cx.hal.windows.entry(id.id()).or_default().confirmed = true;
        }
        let window = hal_window_id(first.window_id());
        let moved = |window| HalEvent::MouseMove { window, x: 1.0, y: 2.0, dx: 0.0, dy: 0.0, mods: 0 };
        let cancel = |button: MouseButton| HalEvent::MouseCancel { window, x: 1.0, y: 2.0, button: button.bits(), mods: 0 };
        for (hal_drag, end) in [
            (true, cancel(MouseButton::PRIMARY)),
            (false, HalEvent::Focus { window, focused: false }),
            (true, HalEvent::Lifecycle { kind: makepad_hal::lifecycle::SURFACE_LOST }),
            (false, HalEvent::Closed { window }),
        ] {
            if hal_drag {
                cx.hal.internal_drag_items = Some(Arc::new(Vec::new()));
            } else {
                cx.drag_drop.start_internal_drag(Vec::new());
            }
            events.borrow_mut().clear();
            cx.hal_intake(0, cancel(MouseButton::SECONDARY));
            cx.hal_intake(0, moved(window));
            assert_eq!(&*events.borrow(), &["move", "drag"], "secondary cancel preserves a primary drag");
            assert!(cx.remote_activity.held_at(clock.get()));

            let clear_only = !matches!(end, HalEvent::MouseCancel { .. });
            clock.set(clock.get() + Duration::from_secs(3));
            events.borrow_mut().clear();
            assert!(cx.hal_intake(0, end));
            assert_eq!(&*events.borrow(), &["end"], "the drag ends exactly once without a drop");
            if clear_only {
                assert!(!cx.remote_activity.active_at(clock.get()), "cleanup preserved the last input time");
            }
            cx.hal_intake(0, moved(hal_window_id(other.window_id())));
            assert_eq!(&*events.borrow(), &["end", "move"], "the next move reaches the app without a drag");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_caption_press_is_not_delivered_as_a_click() {
        use crate::window::WindowHandle;
        use std::cell::RefCell;

        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        let mut cx = Cx::new(Box::new(move |_, event| match event {
            Event::WindowDragQuery(query) if query.abs.y < 10.0 => query.response.set(WindowDragQueryResponse::Caption),
            Event::MouseDown(_) => log.borrow_mut().push("down"),
            Event::MouseUp(_) => log.borrow_mut().push("up"),
            _ => {}
        }));
        let handle = WindowHandle::new(&mut cx);
        cx.windows[handle.window_id()].is_created = true;
        let window = hal_window_id(handle.window_id());
        let press = |cx: &mut Cx, y: f64| {
            cx.hal_intake(0, HalEvent::DragQuery { window, x: 5.0, y });
            cx.hal_intake(0, HalEvent::MouseDown { window, x: 5.0, y, button: MouseButton::PRIMARY.bits(), mods: 0 });
            cx.hal_intake(0, HalEvent::MouseUp { window, x: 5.0, y, button: MouseButton::PRIMARY.bits(), mods: 0 });
        };
        press(&mut cx, 3.0);
        assert!(seen.borrow().is_empty(), "the caption took the press and its release");
        press(&mut cx, 50.0);
        assert_eq!(&*seen.borrow(), &["down", "up"], "a press below the caption reaches the app");
        press(&mut cx, 3.0);
        assert_eq!(seen.borrow().len(), 2, "a later caption press is taken again");
    }

    #[test]
    fn every_pass_painting_again_most_frames_is_logged_with_its_causes() {
        let mut log = RepaintAllLog::default();
        // a second of 120 Hz frames, each with an evicted buffer, then a pipeline ready
        for frame in 0..120 {
            assert!(log.count(RepaintAll::BufferEvicted, 100.5 + frame as f64 / 120.0).is_none(), "the second is not over");
        }
        let line = log.count(RepaintAll::PipelineReady, 101.6).expect("the churn is logged");
        assert!(line.contains("120 times") && line.contains("buffer evicted 120"), "{line}");
        // at most every ten seconds, and never for a few in a second
        for frame in 0..130 {
            assert!(log.count(RepaintAll::BufferEvicted, 101.6 + frame as f64 / 120.0).is_none(), "logged a second ago");
        }
        let mut quiet = RepaintAllLog::default();
        for t in [100.5, 100.9, 101.6, 102.7, 103.8] {
            assert!(quiet.count(RepaintAll::PipelineReady, t).is_none(), "one a second is not churn");
        }
    }

    /// A child's window that came or changed paints again only what shows its surface; one that
    /// went, only what shows any child.
    #[test]
    fn a_child_window_repaints_only_the_passes_that_show_it() {
        use crate::{draw_list::{CxDrawCall, CxDrawKind, DrawCallUniforms, DrawList}, draw_pass::DrawPass, draw_shader::{CxDrawShaderOptions, DrawShaderId}, texture::Texture};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let surfaces = [Id::new(7, 1), Id::new(8, 1)];
        let mut passes = Vec::new();
        for surface in surfaces.into_iter().map(Some).chain([None]) {
            let (pass, list) = (DrawPass::new(&mut cx), DrawList::new(&mut cx));
            cx.passes[pass.draw_pass_id()].main_draw_list_id = Some(list.id());
            let mut call = CxDrawCall {
                draw_shader_id: DrawShaderId { index: 0 },
                options: CxDrawShaderOptions::default(),
                append_group_id: 0,
                total_instance_slots: 0,
                draw_call_uniforms: DrawCallUniforms::default(),
                geometry_id: None,
                dyn_uniforms: Vec::new(),
                #[cfg(not(target_arch = "wasm32"))]
                storage_buffers: Vec::new(),
                texture_slots: Default::default(),
                uniform_buffer_slots: Default::default(),
                instance_dirty: false,
                uniforms_dirty: false,
                uniforms_gen: 0,
                turtle_depth: 0.0,
                pick_id: 0,
            };
            call.texture_slots[0] = surface.map(|s| Texture::from_hal_lent(&mut cx, LentId { index: s.index, gen: s.gen }));
            let redraw = cx.redraw_id;
            cx.draw_lists[list.id()].draw_items.push_item(redraw, CxDrawKind::DrawCall(call));
            passes.push((pass, list));
        }
        let mut dirty_after = |event: HalEvent| {
            for (pass, _) in &passes { cx.passes[pass.draw_pass_id()].paint_dirty = false; }
            cx.hal_intake(0, event);
            passes.iter().map(|(pass, _)| cx.passes[pass.draw_pass_id()].paint_dirty).collect::<Vec<_>>()
        };
        let window = Id::new(1, 1);
        assert_eq!(dirty_after(HalEvent::ChildWindow { window, child: 3, texture: surfaces[1], w: 64, h: 32, dpi: 1.0, title: b"" }), [false, true, false]);
        assert_eq!(dirty_after(HalEvent::ChildWindowClosed { window, child: 3 }), [true, true, false]);
    }

    #[test]
    fn notification_click_reaches_the_app() {
        use std::{cell::Cell, rc::Rc};
        let clicked = Rc::new(Cell::new(None));
        let seen = clicked.clone();
        let mut cx = Cx::new(Box::new(move |_, event| {
            if let Event::NotificationClick(e) = event {
                seen.set(Some(e.id));
            }
        }));
        cx.hal_intake(0, HalEvent::NotifyClick { id: 7 });
        assert_eq!(clicked.get(), Some(LiveId(7)), "the notification id reaches the app");
    }

    #[test]
    fn modifier_bits_map_to_key_modifiers() {
        let m = key_modifiers(input::MOD_SHIFT | input::MOD_LOGO);
        assert!(m.shift && m.logo && !m.control && !m.alt);
        assert_eq!(key_modifiers(0), KeyModifiers::default());
    }

    #[test]
    fn window_ids_round_trip_through_hal_ids() {
        let w = WindowId(7, 3);
        assert_eq!(window_id(hal_window_id(w)), w);
    }

    #[test]
    fn key_indices_round_trip() {
        for k in [KeyCode::Escape, KeyCode::KeyA, KeyCode::ArrowRight, KeyCode::Unknown] {
            assert_eq!(KeyCode::from_index(k.to_index()), k);
        }
        assert_eq!(KeyCode::from_index(100_000), KeyCode::Unknown);
    }

    #[test]
    fn scroll_phases_and_drag_items_decode() {
        assert_eq!(scroll_phase(input::scroll::MOMENTUM_ENDED), ScrollPhase::MomentumEnded);
        assert_eq!(scroll_phase(0), ScrollPhase::None);
        let payload = makepad_hal::buffers::pack_drag_items(&[(input::drag_item::FILE, "/a/b"), (input::drag_item::STRING, "x")]);
        let items = drag_items(&payload, 2);
        assert_eq!(items[0], DragItem::FilePath { path: "/a/b".into(), internal_id: None });
        assert_eq!(items[1], DragItem::String { value: "x".into(), internal_id: None });
    }

    /// A maximized window says so (`is_maximized`, not `is_fullscreen`), and a display change,
    /// which sends its geometry again at the new dpi, keeps it maximized, also while its host has
    /// it fullscreen: the maximize button restores it then.
    #[test]
    fn a_maximized_window_stays_maximized_through_a_display_change() {
        let mut cx = Cx::new(Box::new(|_: &mut Cx, _: &Event| {}));
        let window = crate::window::WindowHandle::new(&mut cx);
        let id = window.window_id();
        cx.hal_window_geom(id, dvec2(0.0, 0.0), dvec2(800.0, 600.0), 1.0, window_state::MAXIMIZE);
        assert!(window.is_maximized(&cx) && !window.is_fullscreen(&cx), "maximized, not fullscreen");
        cx.windows[id].hosted_fullscreen = true;
        cx.hal_intake(0, HalEvent::Display { window: hal_window_id(id), dpi: 2.0, refresh: 60.0 });
        assert_eq!(cx.windows[id].window_geom.dpi_factor, 2.0, "the geometry at the new dpi");
        assert!(window.is_maximized(&cx) && window.is_fullscreen(&cx), "still maximized, and fullscreen by its host");
        cx.windows[id].hosted_fullscreen = false;
        cx.hal_window_geom(id, dvec2(0.0, 0.0), dvec2(400.0, 300.0), 2.0, window_state::RESTORE);
        assert!(!window.is_maximized(&cx) && !window.is_fullscreen(&cx), "restored");
    }

    #[test]
    fn touch_and_pinch_phases() {
        assert_eq!(touch_state(input::touch::STOP), TouchState::Stop);
        assert_eq!(touch_state(99), TouchState::Move);
        assert_eq!(pinch_phase(input::pinch::BEGIN), PinchPhase::Begin);
        assert_eq!(pinch_phase(7), PinchPhase::Update);
    }

    #[test]
    fn hal_intake_ime_propagates_composition_range() {
        use std::cell::RefCell;

        let seen = Rc::new(RefCell::new(Vec::<TextInputEvent>::new()));
        let seen_clip = Rc::new(RefCell::new(None::<crate::clipboard_read::ClipboardImage>));
        let sink = seen.clone();
        let clip_sink = seen_clip.clone();
        let mut cx = Cx::new(Box::new(move |_, event| match event {
            Event::TextInput(e) => sink.borrow_mut().push(e.clone()),
            Event::Clipboard(e) => *clip_sink.borrow_mut() = e.content.image.clone(),
            _ => {}
        }));

        // UPDATE with end=3 exceeding byte len of "é" (2 bytes) clamps cleanly to 0..2
        cx.hal_intake(0, HalEvent::Ime {
            window: Id::NONE,
            kind: input::ime::UPDATE,
            start: 0,
            end: 3,
            text: "é".as_bytes(),
        });
        // COMMIT clears composition range
        cx.hal_intake(0, HalEvent::Ime {
            window: Id::NONE,
            kind: input::ime::COMMIT,
            start: 0,
            end: 2,
            text: "é".as_bytes(),
        });
        // CANCEL emits empty replace_last with no composition
        cx.hal_intake(0, HalEvent::Ime {
            window: Id::NONE,
            kind: input::ime::CANCEL,
            start: 0,
            end: 0,
            text: &[],
        });

        let evs = seen.borrow();
        assert_eq!(evs.len(), 3);
        assert_eq!(evs[0].input, "é");
        assert!(evs[0].replace_last);
        assert_eq!(evs[0].composition, Some(0..2));
        assert_eq!(evs[1].input, "é");
        assert!(evs[1].replace_last);
        assert_eq!(evs[1].composition, None);
        assert_eq!(evs[2].input, "");
        assert!(evs[2].replace_last);
        assert_eq!(evs[2].composition, None);

        // Clipboard RGBA propagates to ClipboardImage::Rgba when png is empty
        let packed = makepad_hal::clipboard::ClipboardData {
            rgba: Some((2, 1, vec![1, 2, 3, 255, 4, 5, 6, 255])),
            ..Default::default()
        }.pack();
        cx.hal_intake(0, HalEvent::Clipboard { req: 7, supported: true, content: &packed });
        let clip = seen_clip.borrow();
        match &*clip {
            Some(crate::clipboard_read::ClipboardImage::Rgba { width, height, rgba }) => {
                assert_eq!((*width, *height, rgba.as_slice()), (2, 1, &[1, 2, 3, 255, 4, 5, 6, 255][..]));
            }
            other => panic!("expected ClipboardImage::Rgba, got {other:?}"),
        }
    }
}
