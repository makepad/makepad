//! Desk Link input for the resident desktop or the KVM firmware framebuffer.
#![forbid(unsafe_code)]
#![cfg(target_arch = "x86_64")]

use makepad_hal::{input, session::World, window_kind, Hal, Id, RawEvent};
use makepad_os_wm::{
    input::{keycode, keycode_to_ascii, EvdevEvent, EvdevTranslator, SCROLL_UNITS_PER_NOTCH},
    surface::{WmInputEvent, WM_EV_KEY, WM_EV_POINTER_BUTTON, WM_EV_POINTER_MOVE, WM_EV_SCROLL},
};
use std::cell::RefCell;
use std::sync::Mutex;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    session: u32,
    window: Id,
}

#[derive(Clone, Copy)]
enum Pointer {
    Desktop([i32; 2]),
    #[cfg(any(feature = "cpu-gop", test))]
    Firmware { screen: [u32; 2], abs: [u16; 2] },
}

impl Pointer {
    fn position(self, size: [u32; 2]) -> [f64; 2] {
        match self {
            Self::Desktop([x, y]) => [x.clamp(0, size[0] as i32 - 1) as f64, y.clamp(0, size[1] as i32 - 1) as f64],
            #[cfg(any(feature = "cpu-gop", test))]
            Self::Firmware { screen, abs } => Self::firmware_position(screen, abs, size),
        }
    }

    /// Inverse of nv_bridge::cpu_gop::present, including its integer rounding.
    /// Clamp drags in the black bars to the closest visible source pixel.
    #[cfg(any(feature = "cpu-gop", test))]
    fn firmware_position(screen: [u32; 2], abs: [u16; 2], size: [u32; 2]) -> [f64; 2] {
        use makepad_os_wm::surface::abs_to_px;
        let [fw, fh] = screen.map(u64::from);
        let [sw, sh] = size.map(u64::from);
        let (w, h) = if sw * fh >= sh * fw {
            (fw, (sh * fw / sw).max(1))
        } else {
            ((sw * fh / sh).max(1), fh)
        };
        let axis = |v: u16, screen: u64, extent: u64, source: u64| {
            let pixel = abs_to_px(i32::from(v), screen as u32) as u64;
            let local = pixel.saturating_sub((screen - extent) / 2).min(extent - 1);
            (local * source / extent) as f64
        };
        [axis(abs[0], fw, w, sw), axis(abs[1], fh, h, sh)]
    }
}

enum Action {
    Move(Pointer),
    Button(bool, u8),
    Key(bool, u32),
    Scroll(i32, i32),
}

struct RemoteInput {
    shown: Option<(Target, [u32; 2])>,
    pointer: Option<Pointer>,
    motion: Option<(Target, [i32; 2])>,
    // A release from the server (including disconnect) belongs to the window
    // that took the press, even if a different session presented meanwhile.
    buttons: [Option<(Target, [u32; 2])>; u8::BITS as usize],
    keys: [Option<Target>; keycode::UNKNOWN as usize],
}

impl RemoteInput {
    const fn new() -> Self {
        Self { shown: None, pointer: None, motion: None, buttons: [None; u8::BITS as usize], keys: [None; keycode::UNKNOWN as usize] }
    }

    fn close(&mut self, session: u32, window: Option<Id>) {
        let matches = |t: Target| t.session == session && window.is_none_or(|id| t.window == id);
        if self.shown.is_some_and(|(t, _)| matches(t)) { self.shown = None; }
        if self.motion.is_some_and(|(t, _)| matches(t)) { self.motion = None; }
        for held in &mut self.keys {
            if held.is_some_and(matches) { *held = None; }
        }
        for held in &mut self.buttons {
            if held.is_some_and(|(t, _)| matches(t)) { *held = None; }
        }
    }

    fn dispatch(&mut self, world: &mut World, action: Action, mods: u8) -> Option<u32> {
        // The wire and WM use the same low four modifier bits as the HAL.
        let mods = u32::from(mods);
        let flags = (mods & (input::MOD_SHIFT | input::MOD_CONTROL | input::MOD_ALT | input::MOD_LOGO)) | input::MOD_INJECTED;
        if let Action::Move(pointer) = action {
            self.pointer = Some(pointer);
        }
        let position = |size| self.pointer.map_or([0.0; 2], |p| p.position(size));
        let (target, event) = match action {
            Action::Move(_) => {
                let (t, size) = self.shown?;
                let [x, y] = position(size);
                self.motion = Some((t, [x as i32, y as i32]));
                (t, RawEvent::mouse_move(t.window, x, y, 0.0, 0.0, flags))
            }
            Action::Button(down, button) => {
                let held = self.buttons.get_mut(usize::from(button))?;
                let (t, size) = if down {
                    if held.is_some() { return None; }
                    *held = self.shown;
                    self.shown?
                } else {
                    held.take()?
                };
                let [x, y] = position(size);
                let mask = 1u32 << button;
                (t, if down { RawEvent::mouse_down(t.window, x, y, mask, flags) } else { RawEvent::mouse_up(t.window, x, y, mask, flags) })
            }
            Action::Key(down, key) => {
                let held = self.keys.get_mut(key as usize)?;
                if down {
                    let repeat = held.is_some();
                    let t = *held.get_or_insert(self.shown?.0);
                    (t, RawEvent::key_down(t.window, key, repeat, flags))
                } else {
                    let t = held.take()?;
                    (t, RawEvent::key_up(t.window, key, flags))
                }
            }
            Action::Scroll(dx, dy) => {
                let (t, size) = self.shown?;
                let [x, y] = position(size);
                // Desk Link's positive vertical delta scrolls up. HAL points run down.
                let unit = 40.0 / f64::from(SCROLL_UNITS_PER_NOTCH);
                (t, RawEvent::scroll(t.window, x, y, f64::from(dx) * unit, -f64::from(dy) * unit, flags, false, input::scroll::NONE))
            }
        };
        let Target { session, window } = target;
        let s = world.session(session)?;
        if s.closing || s.windows.get(session, window).is_err() { return None; }
        world.window_event(session, event, &[]);
        if let Action::Key(true, key) = action {
            if let Some(ch) = keycode_to_ascii(key, mods) {
                let mut bytes = [0; 4];
                let text = RawEvent::text(window, input::text::TYPED, Default::default(), input::MOD_INJECTED);
                world.window_event(session, text, ch.encode_utf8(&mut bytes).as_bytes());
            }
        }
        Some(session)
    }
}

static INPUT: Mutex<RemoteInput> = Mutex::new(RemoteInput::new());

pub fn take_motion(session: u32) -> Option<(Id, [i32; 2])> {
    let mut state = INPUT.lock().unwrap_or_else(|e| e.into_inner());
    let (target, position) = state.motion.filter(|(target, _)| target.session == session)?;
    state.motion = None;
    Some((target.window, position))
}

pub fn present(session: u32, window: Id, width: u32, height: u32) {
    let mut state = INPUT.lock().unwrap_or_else(|e| e.into_inner());
    state.shown = (width != 0 && height != 0).then_some((Target { session, window }, [width, height]));
}

/// Child apps and popups must not redirect input away from the desktop.
pub fn present_desktop(world: &World, session: u32, window: Id, width: u32, height: u32) {
    if session == makepad_hal::session::HOST { return }
    let Some(s) = world.session(session).filter(|s| s.privileged && s.parent == 0 && !s.closing) else { return };
    let Ok(w) = s.windows.get(session, window) else { return };
    if matches!(w.val.kind & 0xff, window_kind::NORMAL | window_kind::CHROMELESS) && w.val.parent.is_none() {
        present(session, window, width, height);
    }
}

pub fn closed(session: u32, window: Option<Id>) {
    INPUT.lock().unwrap_or_else(|e| e.into_inner()).close(session, window);
}

fn inject(action: Action, mods: u8) {
    // Presentation and close run under Hal.state. Take the locks in the same
    // order, and wake the session only after both guards have been dropped.
    let hal = Hal::global();
    let session = hal.with_world(|world| INPUT.lock().unwrap_or_else(|e| e.into_inner()).dispatch(world, action, mods));
    if let Some(session) = session {
        hal.wake_session(session);
    }
}

/// Each viewer's reader delivers whole evdev reports and releases its held
/// keys before exiting. Keep its modifier state and reuse its event buffer.
pub fn inject_desktop(event_type: u16, code: u16, value: i32) {
    thread_local! {
        // A first report at the origin must replace the previous viewer's position.
        static DESKTOP: RefCell<(EvdevTranslator, Vec<WmInputEvent>)> = RefCell::new((EvdevTranslator::new(-1, -1), Vec::new()));
    }
    DESKTOP.with_borrow_mut(|(translator, events)| {
        // The WM has already converted the viewer's absolute axes to pixels.
        // A 2^16 extent makes the translator's 16-bit ABS conversion the identity.
        translator.feed(EvdevEvent::new(event_type, code, value), 1 << 16, 1 << 16, events);
        for ev in events.drain(..) {
            let action = match ev.kind {
                WM_EV_POINTER_MOVE => Action::Move(Pointer::Desktop([ev.a, ev.b])),
                WM_EV_POINTER_BUTTON => Action::Button(ev.b != 0, ev.a as u8),
                WM_EV_KEY => Action::Key(ev.b != 0, ev.a as u32),
                WM_EV_SCROLL => Action::Scroll(ev.a, ev.b),
                _ => continue,
            };
            inject(action, ev.mods as u8);
        }
    });
}

#[cfg(any(feature = "cpu-gop", test))]
pub fn inject_pointer(width: u32, height: u32, x: u16, y: u16, mods: u8) {
    if width != 0 && height != 0 {
        inject(Action::Move(Pointer::Firmware { screen: [width, height], abs: [x, y] }), mods);
    }
}

#[cfg(any(feature = "cpu-gop", test))]
pub fn inject_button(down: bool, button: u8, mods: u8) {
    inject(Action::Button(down, button), mods);
}

#[cfg(any(feature = "cpu-gop", test))]
pub fn inject_key(down: bool, keycode: u32, mods: u8) {
    inject(Action::Key(down, keycode), mods);
}

#[cfg(any(feature = "cpu-gop", test))]
pub fn inject_scroll(dx: i32, dy: i32, mods: u8) {
    inject(Action::Scroll(dx, dy), mods);
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_hal::session::WindowObj;

    static HAL_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn pointer_matches_gop_sampling_with_both_letterbox_orientations() {
        let at = |screen, abs| Pointer::Firmware { screen, abs }.position([640, 480]);
        assert_eq!(at([1920, 1080], [32768, 32768]), [320., 240.]);
        assert_eq!(at([1920, 1080], [8192, 0]), [0., 0.]);
        assert_eq!(at([1920, 1080], [0, 65535]), [0., 479.]);
        assert_eq!(at([1920, 1080], [65535, 32768]), [639., 240.]);
        assert_eq!(at([800, 800], [16384, 8192]), [160., 0.]);
        assert_eq!(at([800, 800], [49152, 65535]), [480., 479.]);
        assert_eq!(at([320, 240], [65535, 65535]), [638., 478.]);
    }

    fn window(world: &mut World, window: Id) -> u32 {
        let sid = world.open(0);
        world.session_mut(sid).unwrap().windows.insert(sid, window, sid, WindowObj::default()).unwrap();
        sid
    }

    fn drain(world: &mut World, sid: u32) -> Vec<(RawEvent, Vec<u8>)> {
        let mut events = Vec::new();
        world.session_mut(sid).unwrap().events.drain_with(|mut e, bytes| {
            e.time_ns = 0;
            e.data = Default::default();
            events.push((e, bytes.to_vec()));
        });
        events
    }

    #[test]
    fn native_reports_use_desktop_pixels_and_only_the_resident_window() {
        use makepad_os_wm::input::{evdev, ABS_X, ABS_Y, BTN_LEFT, EV_ABS, EV_KEY, EV_REL, EV_SYN, REL_HWHEEL, REL_WHEEL};

        let _guard = HAL_TEST.lock().unwrap();
        let hal = Hal::global();
        let win = Id::new(1, 1);
        let (desktop, child) = hal.with_world(|world| {
            let desktop = window(world, win);
            let wm = world.session_mut(desktop).unwrap();
            wm.privileged = true;
            wm.windows.get_mut(desktop, win).unwrap().val.kind |= makepad_hal::window_style::EXACT_SIZE;
            let child = window(world, win);
            present_desktop(world, desktop, win, 3440, 1440);
            present_desktop(world, child, win, 640, 480);
            let app = world.session_mut(child).unwrap();
            app.privileged = true;
            app.parent = desktop;
            present_desktop(world, child, win, 640, 480);
            let popup = Id::new(2, 1);
            let obj = WindowObj { kind: window_kind::POPUP, ..WindowObj::default() };
            world.session_mut(desktop).unwrap().windows.insert(desktop, popup, desktop, obj).unwrap();
            present_desktop(world, desktop, popup, 80, 60);
            (desktop, child)
        });
        let syn = || inject_desktop(EV_SYN, 0, 0);
        let key = |code, value| { inject_desktop(EV_KEY, code, value); syn(); };
        inject_desktop(EV_ABS, ABS_X, 0);
        inject_desktop(EV_ABS, ABS_Y, 0);
        syn();
        hal.with_world(|world| assert_eq!(drain(world, desktop), [
            (RawEvent::mouse_move(win, 0., 0., 0., 0., input::MOD_INJECTED), Vec::new()),
        ]));
        inject_desktop(EV_ABS, ABS_X, 3439);
        inject_desktop(EV_ABS, ABS_Y, 827);
        hal.with_world(|world| assert!(drain(world, desktop).is_empty()));
        syn();
        assert_eq!(take_motion(child), None);
        assert_eq!(take_motion(desktop), Some((win, [3439, 827])));
        assert_eq!(take_motion(desktop), None);
        key(BTN_LEFT, 1);
        inject_desktop(EV_REL, REL_HWHEEL, 1);
        inject_desktop(EV_REL, REL_WHEEL, -2);
        syn();
        key(evdev::KEY_LEFTSHIFT, 1);
        key(evdev::KEY_H, 1);
        key(evdev::KEY_H, 0);
        key(evdev::KEY_LEFTSHIFT, 0);
        inject_desktop(EV_ABS, ABS_X, -1);
        inject_desktop(EV_ABS, ABS_Y, 1500);
        syn();
        key(BTN_LEFT, 0);
        closed(desktop, Some(win));
        key(BTN_LEFT, 1);
        let f = input::MOD_INJECTED;
        let shift = f | input::MOD_SHIFT;
        let event = |e| (e, Vec::new());
        hal.with_world(|world| {
            assert_eq!(drain(world, desktop), [
                event(RawEvent::mouse_move(win, 3439., 827., 0., 0., f)),
                event(RawEvent::mouse_down(win, 3439., 827., 1, f)),
                event(RawEvent::scroll(win, 3439., 827., 40., 80., f, false, input::scroll::NONE)),
                event(RawEvent::key_down(win, keycode::SHIFT, false, shift)),
                event(RawEvent::key_down(win, keycode::KEY_H, false, shift)),
                (RawEvent::text(win, input::text::TYPED, Default::default(), f), b"H".to_vec()),
                event(RawEvent::key_up(win, keycode::KEY_H, shift)),
                event(RawEvent::key_up(win, keycode::SHIFT, f)),
                event(RawEvent::mouse_move(win, 0., 1439., 0., 0., f)),
                event(RawEvent::mouse_up(win, 0., 1439., 1, f)),
            ]);
            assert!(drain(world, child).is_empty());
            world.close(child);
            world.close(desktop);
        });
    }

    #[test]
    fn desktop_input_reaches_the_presented_window_and_releases_the_original_press() {
        let _guard = HAL_TEST.lock().unwrap();
        let hal = Hal::global();
        let win = Id::new(1, 1);
        let (first, next) = hal.with_world(|world| (window(world, win), window(world, win)));
        present(first, win, 640, 480);
        inject_pointer(1920, 1080, 32768, 32768, 0);
        inject_button(true, 1, 0);
        inject_scroll(60, 120, 0);
        inject_key(true, keycode::KEY_A, 1);
        inject_key(true, keycode::KEY_A, 1);
        present(next, win, 640, 480);
        inject_button(false, 1, 0);
        inject_key(false, keycode::KEY_A, 0);
        inject_key(true, keycode::KEY_A, 2);
        inject_key(false, keycode::KEY_A, 2);
        inject_button(true, 255, 0);
        inject_key(true, u32::MAX, 0);
        closed(next, Some(win));
        inject_pointer(1920, 1080, 1, 2, 0);
        let f = input::MOD_INJECTED;
        let event = |e| (e, Vec::new());
        let text = (RawEvent::text(win, input::text::TYPED, Default::default(), f), b"A".to_vec());
        hal.with_world(|world| {
            assert_eq!(drain(world, first), [
                event(RawEvent::mouse_move(win, 320., 240., 0., 0., f)),
                event(RawEvent::mouse_down(win, 320., 240., 2, f)),
                event(RawEvent::scroll(win, 320., 240., 20., -40., f, false, input::scroll::NONE)),
                event(RawEvent::key_down(win, keycode::KEY_A, false, f | input::MOD_SHIFT)), text.clone(),
                event(RawEvent::key_down(win, keycode::KEY_A, true, f | input::MOD_SHIFT)), text,
                event(RawEvent::mouse_up(win, 320., 240., 2, f)),
                event(RawEvent::key_up(win, keycode::KEY_A, f)),
            ]);
            assert_eq!(drain(world, next), [
                event(RawEvent::key_down(win, keycode::KEY_A, false, f | input::MOD_CONTROL)),
                event(RawEvent::key_up(win, keycode::KEY_A, f | input::MOD_CONTROL)),
            ]);
            world.close(first);
            world.close(next);
        });
    }
}
