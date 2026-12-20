//! Input: evdev events as virtio-input carries them (`EvdevEvent`) turned into the window
//! manager's `WmInputEvent`s, with Makepad `KeyCode` ordinals, Desk Link's modifier bits and
//! button numbers, the pointer in screen pixels; and the window manager's pointer and keyboard
//! rules that need no state of the compositor's own: hit-testing, a titlebar drag, `Alt+Tab`.
//!
//! The `KeyCode` ordinals are the indices of `KEYCODE_VARIANTS` in
//! `platform/key_code/src/lib.rs` (102 entries, `Unknown` last); Desk Link and Makepad apps
//! read the same numbers.

#[cfg(all(feature = "no_std", not(test)))]
use alloc::vec::Vec;
use crate::surface::{abs_to_px, mods, Hit, WmInputEvent, WmRect, WmWindow, TITLEBAR_H, TOP_BAR_H, WM_EV_KEY, WM_EV_POINTER_BUTTON, WM_EV_POINTER_MOVE, WM_EV_SCROLL};

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
/// The wheels in 1/120 notches. A mouse that has them sends them beside the notch counts in the
/// same report; the report then scrolls by these and its notch counts are not added again.
pub const REL_WHEEL_HI_RES: u16 = 11;
pub const REL_HWHEEL_HI_RES: u16 = 12;
/// `BTN_LEFT` .. `BTN_EXTRA` are Desk Link's buttons 0 .. 4 (left, right, middle, back, forward).
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_EXTRA: u16 = 0x114;
/// A touchscreen's first contact down or up: the left button, pressed where the contact is.
pub const BTN_TOUCH: u16 = 0x14a;
/// Multi-touch (protocol B): the slot the following events are about, its contact's id (-1:
/// lifted) and position. Positions are 0..=32767 over the screen, as a USB HID digitizer
/// reports them; the first contact still down moves the pointer.
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
/// Wheel units per notch.
pub const SCROLL_UNITS_PER_NOTCH: i32 = 120;

/// The evdev key codes this file names.
pub mod evdev {
    pub const KEY_ESC: u16 = 1;
    pub const KEY_1: u16 = 2;
    pub const KEY_BACKSPACE: u16 = 14;
    pub const KEY_TAB: u16 = 15;
    pub const KEY_U: u16 = 22;
    pub const KEY_I: u16 = 23;
    pub const KEY_ENTER: u16 = 28;
    pub const KEY_LEFTCTRL: u16 = 29;
    pub const KEY_H: u16 = 35;
    pub const KEY_LEFTSHIFT: u16 = 42;
    pub const KEY_RIGHTSHIFT: u16 = 54;
    pub const KEY_LEFTALT: u16 = 56;
    pub const KEY_SPACE: u16 = 57;
    pub const KEY_CAPSLOCK: u16 = 58;
    pub const KEY_NUMLOCK: u16 = 69;
    pub const KEY_102ND: u16 = 86;
    pub const KEY_RIGHTCTRL: u16 = 97;
    pub const KEY_RIGHTALT: u16 = 100;
    pub const KEY_LEFTMETA: u16 = 125;
    pub const KEY_RIGHTMETA: u16 = 126;
}

/// Makepad `KeyCode` ordinals this file names (the index in `KEYCODE_VARIANTS`).
pub mod keycode {
    pub const ESCAPE: u32 = 0;
    pub const BACK: u32 = 1;
    pub const BACKTICK: u32 = 2;
    pub const KEY0: u32 = 3;
    pub const KEY1: u32 = 4;
    pub const KEY9: u32 = 12;
    pub const MINUS: u32 = 13;
    pub const EQUALS: u32 = 14;
    pub const BACKSPACE: u32 = 15;
    pub const TAB: u32 = 16;
    pub const KEY_Q: u32 = 17;
    pub const KEY_I: u32 = 24;
    pub const KEY_P: u32 = 26;
    pub const LBRACKET: u32 = 27;
    pub const RBRACKET: u32 = 28;
    pub const RETURN_KEY: u32 = 29;
    pub const KEY_A: u32 = 30;
    pub const KEY_H: u32 = 35;
    pub const KEY_L: u32 = 38;
    pub const SEMICOLON: u32 = 39;
    pub const QUOTE: u32 = 40;
    pub const BACKSLASH: u32 = 41;
    pub const KEY_Z: u32 = 42;
    pub const KEY_M: u32 = 48;
    pub const COMMA: u32 = 49;
    pub const PERIOD: u32 = 50;
    pub const SLASH: u32 = 51;
    pub const CONTROL: u32 = 52;
    pub const ALT: u32 = 53;
    pub const SHIFT: u32 = 54;
    pub const LOGO: u32 = 55;
    pub const SPACE: u32 = 56;
    pub const CAPSLOCK: u32 = 57;
    pub const F1: u32 = 58;
    pub const F12: u32 = 69;
    pub const ARROW_UP: u32 = 97;
    pub const ARROW_RIGHT: u32 = 100;
    pub const UNKNOWN: u32 = 101;
}

/// One input event as virtio-input carries it (`struct virtio_input_event`: type, code, value).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvdevEvent {
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

impl EvdevEvent {
    pub const fn new(event_type: u16, code: u16, value: i32) -> Self {
        Self { event_type, code, value }
    }
}

/// The Makepad `KeyCode` ordinal of evdev key `code` (`keycode::UNKNOWN` for one Makepad has
/// no name for).
pub fn evdev_to_keycode(code: u16) -> u32 {
    let c = code as u32;
    match code {
        1 => 0,              // Escape
        2..=10 => c + 2,     // Key1 .. Key9
        11 => 3,             // Key0
        12 => 13,            // Minus
        13 => 14,            // Equals
        14 => 15,            // Backspace
        15 => 16,            // Tab
        16..=25 => c + 1,    // KeyQ .. KeyP
        26 => 27,            // LBracket
        27 => 28,            // RBracket
        28 => 29,            // ReturnKey
        29 | 97 => 52,       // Control (left, right)
        30..=38 => c,        // KeyA .. KeyL
        39 => 39,            // Semicolon
        40 => 40,            // Quote
        41 => 2,             // Backtick
        42 | 54 => 54,       // Shift (left, right)
        43 => 41,            // Backslash
        44..=50 => c - 2,    // KeyZ .. KeyM
        51 => 49,            // Comma
        52 => 50,            // Period
        53 => 51,            // Slash
        55 => 93,            // NumpadMultiply
        56 | 100 => 53,      // Alt (left, right)
        57 => 56,            // Space
        58 => 57,            // Capslock
        59..=68 => c - 1,    // F1 .. F10
        69 => 95,            // Numlock
        70 => 71,            // ScrollLock
        71 => 86,            // Numpad7
        72 => 87,            // Numpad8
        73 => 88,            // Numpad9
        74 => 90,            // NumpadSubtract
        75 => 83,            // Numpad4
        76 => 84,            // Numpad5
        77 => 85,            // Numpad6
        78 => 91,            // NumpadAdd
        79 => 80,            // Numpad1
        80 => 81,            // Numpad2
        81 => 82,            // Numpad3
        82 => 79,            // Numpad0
        83 => 92,            // NumpadDecimal
        87 => 68,            // F11
        88 => 69,            // F12
        96 => 96,            // NumpadEnter
        98 => 94,            // NumpadDivide
        99 => 70,            // PrintScreen
        102 => 75,           // Home
        103 => 97,           // ArrowUp
        104 => 77,           // PageUp
        105 => 99,           // ArrowLeft
        106 => 100,          // ArrowRight
        107 => 76,           // End
        108 => 98,           // ArrowDown
        109 => 78,           // PageDown
        110 => 73,           // Insert
        111 => 74,           // Delete
        117 => 89,           // NumpadEquals
        119 => 72,           // Pause
        125 | 126 => 55,     // Logo (left, right)
        158 => 1,            // Back
        _ => keycode::UNKNOWN,
    }
}

/// The character a key types on a US layout, with Shift as `mods` has it; none for a key that
/// types none, or while Control, Alt or Logo is held.
pub fn keycode_to_ascii(code: u32, mods: u32) -> Option<char> {
    if mods & (mods::CONTROL | mods::ALT | mods::LOGO) != 0 {
        return None;
    }
    let shift = mods & mods::SHIFT != 0;
    let caps = mods & mods::CAPS_LOCK != 0;
    let letter = |row: &[u8], first: u32| {
        let ch = row[(code - first) as usize] as char;
        Some(if shift ^ caps { ch.to_ascii_uppercase() } else { ch })
    };
    let pick = |plain: char, shifted: char| Some(if shift { shifted } else { plain });
    match code {
        17..=26 => letter(b"qwertyuiop", 17),
        30..=38 => letter(b"asdfghjkl", 30),
        42..=48 => letter(b"zxcvbnm", 42),
        3..=12 => {
            let digit = (code - 3) as usize;
            Some(if shift { b")!@#$%^&*("[digit] as char } else { (b'0' + digit as u8) as char })
        }
        56 => Some(' '),
        2 => pick('`', '~'),
        13 => pick('-', '_'),
        14 => pick('=', '+'),
        27 => pick('[', '{'),
        28 => pick(']', '}'),
        39 => pick(';', ':'),
        40 => pick('\'', '"'),
        41 => pick('\\', '|'),
        49 => pick(',', '<'),
        50 => pick('.', '>'),
        51 => pick('/', '?'),
        _ => None,
    }
}

/// The modifier keys held, one bit each (left and right apart): `mods` is their union.
const HELD_SHIFT: u32 = 0b11;
const HELD_CONTROL: u32 = 0b1100;
const HELD_LALT: u32 = 1 << 4;
const HELD_RALT: u32 = 1 << 5;
const HELD_ALT: u32 = HELD_LALT | HELD_RALT;
const HELD_LOGO: u32 = 0b1100_0000;

fn held_bit(code: u16) -> u32 {
    match code {
        evdev::KEY_LEFTSHIFT => 1,
        evdev::KEY_RIGHTSHIFT => 1 << 1,
        evdev::KEY_LEFTCTRL => 1 << 2,
        evdev::KEY_RIGHTCTRL => 1 << 3,
        evdev::KEY_LEFTALT => HELD_LALT,
        evdev::KEY_RIGHTALT => HELD_RALT,
        evdev::KEY_LEFTMETA => 1 << 6,
        evdev::KEY_RIGHTMETA => 1 << 7,
        _ => 0,
    }
}

/// Wheel movement for one evdev report. On either axis, fine counts replace
/// the matching whole notches even when they arrive in separate reads.
#[derive(Clone, Debug, Default)]
pub struct WheelReport {
    units: [i32; 2],
    fine: [bool; 2],
}

impl WheelReport {
    pub fn push(&mut self, code: u16, value: i32) {
        let axis = match code {
            REL_HWHEEL | REL_HWHEEL_HI_RES => 0,
            REL_WHEEL | REL_WHEEL_HI_RES => 1,
            _ => return,
        };
        let delta = if matches!(code, REL_WHEEL_HI_RES | REL_HWHEEL_HI_RES) {
            if !self.fine[axis] {
                self.units[axis] = 0;
                self.fine[axis] = true;
            }
            value
        } else if self.fine[axis] {
            return;
        } else {
            value.saturating_mul(SCROLL_UNITS_PER_NOTCH)
        };
        self.units[axis] = self.units[axis].saturating_add(delta);
    }

    /// True for a report carrying fine deltas, even alongside compatibility notches.
    pub fn high_resolution(&self) -> bool {
        self.fine[0] || self.fine[1]
    }

    pub fn take(&mut self) -> Option<(i32, i32)> {
        let [x, y] = core::mem::take(self).units;
        (x != 0 || y != 0).then_some((x, y))
    }
}

/// Turns a stream of evdev events into `WmInputEvent`s: the pointer in screen pixels (moved
/// once per `EV_SYN` report, or before a button so the button lands where the pointer is),
/// buttons, keys with `KeyCode` ordinals, wheel notches, and the modifiers in every event.
#[derive(Clone, Debug, Default)]
pub struct EvdevTranslator {
    pub x: i32,
    pub y: i32,
    held: u32,
    caps_lock: bool,
    num_lock: bool,
    alt_gr_enabled: bool,
    moved: bool,
    wheel: WheelReport,
    /// The multi-touch slot being described, the slot whose contact moves the pointer, and
    /// whether this report had multi-touch events (its `ABS_X`/`ABS_Y` repeat the primary).
    mt_slot: i32,
    mt_primary: Option<i32>,
    mt_report: bool,
    /// A `BTN_TOUCH` of this report: sent at its end, after the contact's motion.
    touch: Option<bool>,
}

impl EvdevTranslator {
    pub fn new(x: i32, y: i32) -> Self {
        Self { x, y, ..Self::default() }
    }

    /// Enable AltGr semantics for `KEY_RIGHTALT` on non-US international layouts (UK/DE/FR/NL).
    pub fn set_alt_gr_enabled(&mut self, enabled: bool) {
        self.alt_gr_enabled = enabled;
    }

    /// Desk Link's modifier bits plus international/lock bits for what is active now.
    pub fn mods(&self) -> u32 {
        let mut m = 0;
        if self.held & HELD_SHIFT != 0 {
            m |= mods::SHIFT;
        }
        if self.held & HELD_CONTROL != 0 {
            m |= mods::CONTROL;
        }
        if self.alt_gr_enabled {
            if self.held & HELD_LALT != 0 {
                m |= mods::ALT;
            }
            if self.held & HELD_RALT != 0 {
                m |= mods::ALTGR;
            }
        } else if self.held & HELD_ALT != 0 {
            m |= mods::ALT;
        }
        if self.held & HELD_LOGO != 0 {
            m |= mods::LOGO;
        }
        if self.caps_lock {
            m |= mods::CAPS_LOCK;
        }
        if self.num_lock {
            m |= mods::NUM_LOCK;
        }
        m
    }

    /// Takes one event of a screen `screen_w` x `screen_h`; appends what it makes to `out`.
    pub fn feed(&mut self, ev: EvdevEvent, screen_w: u32, screen_h: u32, out: &mut Vec<WmInputEvent>) {
        let (max_x, max_y) = (screen_w.max(1) as i32 - 1, screen_h.max(1) as i32 - 1);
        match ev.event_type {
            EV_ABS => match ev.code {
                ABS_X if !self.mt_report => self.move_to(abs_to_px(ev.value, screen_w), self.y),
                ABS_Y if !self.mt_report => self.move_to(self.x, abs_to_px(ev.value, screen_h)),
                ABS_MT_SLOT => {
                    self.mt_report = true;
                    self.mt_slot = ev.value;
                }
                ABS_MT_TRACKING_ID => {
                    self.mt_report = true;
                    if ev.value >= 0 && self.mt_primary.is_none() {
                        self.mt_primary = Some(self.mt_slot);
                    } else if ev.value < 0 && self.mt_primary == Some(self.mt_slot) {
                        self.mt_primary = None;
                    }
                }
                ABS_MT_POSITION_X | ABS_MT_POSITION_Y => {
                    self.mt_report = true;
                    if self.mt_primary == Some(self.mt_slot) {
                        if ev.code == ABS_MT_POSITION_X {
                            self.move_to(touch_to_px(ev.value, screen_w), self.y);
                        } else {
                            self.move_to(self.x, touch_to_px(ev.value, screen_h));
                        }
                    }
                }
                _ => {}
            },
            EV_REL => match ev.code {
                REL_X => self.move_to(self.x.saturating_add(ev.value).clamp(0, max_x), self.y),
                REL_Y => self.move_to(self.x, self.y.saturating_add(ev.value).clamp(0, max_y)),
                _ => self.wheel.push(ev.code, ev.value),
            },
            EV_KEY if ev.code == BTN_TOUCH => {
                if ev.value != 2 {
                    self.touch = Some(ev.value != 0);
                }
            }
            EV_KEY => {
                self.flush(out);
                let down = i32::from(ev.value != 0);
                if (BTN_LEFT..=BTN_EXTRA).contains(&ev.code) {
                    if ev.value != 2 {
                        out.push(WmInputEvent::new(WM_EV_POINTER_BUTTON, (ev.code - BTN_LEFT) as i32, down, self.mods()));
                    }
                } else {
                    let is_repeat = ev.value == 2;
                    let bit = held_bit(ev.code);
                    if ev.value != 0 {
                        self.held |= bit;
                    } else {
                        self.held &= !bit;
                    }
                    if ev.value == 1 {
                        match ev.code {
                            evdev::KEY_CAPSLOCK => self.caps_lock = !self.caps_lock,
                            evdev::KEY_NUMLOCK => self.num_lock = !self.num_lock,
                            _ => {}
                        }
                    }
                    let m = if is_repeat { self.mods() | mods::REPEAT } else { self.mods() };
                    out.push(WmInputEvent::new(WM_EV_KEY, evdev_to_keycode(ev.code) as i32, down, m));
                }
            }
            EV_SYN => {
                self.flush(out);
                if let Some(down) = self.touch.take() {
                    out.push(WmInputEvent::new(WM_EV_POINTER_BUTTON, 0, i32::from(down), self.mods()));
                }
                self.mt_report = false;
            }
            _ => {}
        }
    }

    fn move_to(&mut self, x: i32, y: i32) {
        if (x, y) != (self.x, self.y) {
            self.x = x;
            self.y = y;
            self.moved = true;
        }
    }

    /// The motion and wheel turns gathered since the last report.
    fn flush(&mut self, out: &mut Vec<WmInputEvent>) {
        if self.moved {
            out.push(WmInputEvent::new(WM_EV_POINTER_MOVE, self.x, self.y, self.mods()));
            self.moved = false;
        }
        if let Some((x, y)) = self.wheel.take() {
            out.push(WmInputEvent::new(WM_EV_SCROLL, x, y, self.mods()));
        }
    }
}

/// A multi-touch position (0..=32767) as a pixel of a dimension of `dim`.
fn touch_to_px(v: i32, dim: u32) -> i32 {
    ((v.clamp(0, 32767) as u64 * u64::from(dim)) >> 15).min(u64::from(dim.max(1) - 1)) as i32
}

/// The topmost window under `(px, y)` (`z` holds surface ids bottom to top) and where it was
/// hit.
pub fn hit_test(windows: &[WmWindow], z: &[u32], px: i32, py: i32) -> Option<(u32, Hit)> {
    for id in z.iter().rev() {
        if let Some(win) = windows.iter().find(|w| w.surface_id == *id) {
            let hit = win.hit(px, py);
            if hit != Hit::Outside {
                return Some((*id, hit));
            }
        }
    }
    None
}

/// A window dragged by its titlebar: where in the frame the pointer took hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Drag {
    pub surface_id: u32,
    pub grab_dx: i32,
    pub grab_dy: i32,
}

impl Drag {
    pub fn start(win: &WmWindow, px: i32, py: i32) -> Drag {
        Drag { surface_id: win.surface_id, grab_dx: px - win.frame.x, grab_dy: py - win.frame.y }
    }

    /// The frame `frame` moved so the pointer at `(px, py)` holds it where it took hold, kept
    /// below the top bar and with 24 pixels of its titlebar on the screen.
    pub fn frame_at(&self, frame: WmRect, px: i32, py: i32, screen_w: u32, screen_h: u32) -> WmRect {
        let keep = 24;
        let x = (px - self.grab_dx).clamp(keep - frame.w as i32, screen_w as i32 - keep);
        let y = (py - self.grab_dy).clamp(TOP_BAR_H as i32, (screen_h as i32 - TITLEBAR_H as i32).max(TOP_BAR_H as i32));
        WmRect::new(x, y, frame.w, frame.h)
    }
}

/// Whether `ev` is `Alt+Tab` pressed (with Shift: backwards).
pub fn is_alt_tab(ev: &WmInputEvent) -> bool {
    ev.kind == WM_EV_KEY && ev.a == keycode::TAB as i32 && ev.b != 0 && ev.mods & mods::ALT != 0
}

/// The window after `current` in `order` (before it when `backwards`), wrapping; the first
/// when nothing has the focus.
pub fn next_focus(order: &[u32], current: Option<u32>, backwards: bool) -> Option<u32> {
    if order.is_empty() {
        return None;
    }
    let n = order.len();
    let at = current.and_then(|id| order.iter().position(|&o| o == id));
    let next = match at {
        None => 0,
        Some(i) if backwards => (i + n - 1) % n,
        Some(i) => (i + 1) % n,
    };
    Some(order[next])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::{button, px_to_norm};

    fn feed_all(t: &mut EvdevTranslator, events: &[EvdevEvent]) -> Vec<WmInputEvent> {
        let mut out = Vec::new();
        for &ev in events {
            t.feed(ev, 640, 480, &mut out);
        }
        out
    }

    #[test]
    fn evdev_to_makepad_keycode_and_abs_scaling() {
        // KeyCode ordinals of platform/key_code's KEYCODE_VARIANTS.
        assert_eq!(evdev_to_keycode(evdev::KEY_ESC), keycode::ESCAPE);
        assert_eq!(evdev_to_keycode(evdev::KEY_1), keycode::KEY1);
        assert_eq!(evdev_to_keycode(11), keycode::KEY0);
        assert_eq!(evdev_to_keycode(10), keycode::KEY9);
        assert_eq!(evdev_to_keycode(evdev::KEY_TAB), 16);
        assert_eq!(evdev_to_keycode(evdev::KEY_I), 24);
        assert_eq!(evdev_to_keycode(16), keycode::KEY_Q);
        assert_eq!(evdev_to_keycode(25), keycode::KEY_P);
        assert_eq!(evdev_to_keycode(evdev::KEY_ENTER), 29);
        assert_eq!(evdev_to_keycode(30), keycode::KEY_A);
        assert_eq!(evdev_to_keycode(evdev::KEY_H), 35);
        assert_eq!(evdev_to_keycode(38), keycode::KEY_L);
        assert_eq!(evdev_to_keycode(44), keycode::KEY_Z);
        assert_eq!(evdev_to_keycode(50), keycode::KEY_M);
        assert_eq!(evdev_to_keycode(evdev::KEY_LEFTCTRL), 52);
        assert_eq!(evdev_to_keycode(evdev::KEY_RIGHTCTRL), keycode::CONTROL);
        assert_eq!(evdev_to_keycode(evdev::KEY_LEFTALT), 53);
        assert_eq!(evdev_to_keycode(evdev::KEY_RIGHTALT), keycode::ALT);
        assert_eq!(evdev_to_keycode(evdev::KEY_LEFTSHIFT), 54);
        assert_eq!(evdev_to_keycode(evdev::KEY_RIGHTSHIFT), keycode::SHIFT);
        assert_eq!(evdev_to_keycode(evdev::KEY_LEFTMETA), 55);
        assert_eq!(evdev_to_keycode(evdev::KEY_SPACE), 56);
        assert_eq!(evdev_to_keycode(59), keycode::F1);
        assert_eq!(evdev_to_keycode(88), keycode::F12);
        assert_eq!(evdev_to_keycode(103), keycode::ARROW_UP);
        assert_eq!(evdev_to_keycode(106), keycode::ARROW_RIGHT);
        assert_eq!(evdev_to_keycode(0x2ff), 101);

        // ASCII on a US layout, with and without Shift.
        assert_eq!(keycode_to_ascii(keycode::KEY_H, mods::SHIFT), Some('H'));
        assert_eq!(keycode_to_ascii(keycode::KEY_I, 0), Some('i'));
        assert_eq!(keycode_to_ascii(keycode::KEY1, mods::SHIFT), Some('!'));
        assert_eq!(keycode_to_ascii(keycode::KEY0, 0), Some('0'));
        assert_eq!(keycode_to_ascii(keycode::SPACE, 0), Some(' '));
        assert_eq!(keycode_to_ascii(keycode::KEY_A, mods::CONTROL), None);
        assert_eq!(keycode_to_ascii(keycode::TAB, 0), None);

        // ABS 0..=65535 over 640x480.
        assert_eq!(abs_to_px(49152, 640), 480);
        assert_eq!(abs_to_px(32768, 480), 240);
        assert_eq!(abs_to_px(65535, 640), 639);
        assert_eq!(abs_to_px(65535, 480), 479);
        assert_eq!(abs_to_px(0, 640), 0);
        assert_eq!(abs_to_px(-5, 640), 0);
        assert_eq!(abs_to_px(70000, 480), 479);
        assert_eq!((abs_to_px(49357, 640), abs_to_px(35499, 480)), (482, 260));
        assert_eq!(px_to_norm(0, 640), 0);
        assert_eq!(px_to_norm(639, 640), 65434);
        assert_eq!(px_to_norm(320, 640), 32768);

        // A pointer report moves once; buttons are Desk Link's numbers; modifiers ride along.
        let mut t = EvdevTranslator::new(0, 0);
        let out = feed_all(&mut t, &[EvdevEvent::new(EV_ABS, ABS_X, 49357), EvdevEvent::new(EV_ABS, ABS_Y, 35499), EvdevEvent::new(EV_SYN, 0, 0)]);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_POINTER_MOVE, 482, 260, 0)]);
        let out = feed_all(&mut t, &[EvdevEvent::new(EV_KEY, BTN_LEFT, 1), EvdevEvent::new(EV_SYN, 0, 0), EvdevEvent::new(EV_KEY, BTN_LEFT + 1, 1), EvdevEvent::new(EV_KEY, BTN_EXTRA, 0)]);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_POINTER_BUTTON, button::LEFT, 1, 0), WmInputEvent::new(WM_EV_POINTER_BUTTON, button::RIGHT, 1, 0), WmInputEvent::new(WM_EV_POINTER_BUTTON, button::FORWARD, 0, 0)]);
        let out = feed_all(&mut t, &[EvdevEvent::new(EV_KEY, evdev::KEY_LEFTSHIFT, 1), EvdevEvent::new(EV_KEY, evdev::KEY_H, 1), EvdevEvent::new(EV_KEY, evdev::KEY_RIGHTSHIFT, 1), EvdevEvent::new(EV_KEY, evdev::KEY_LEFTSHIFT, 0), EvdevEvent::new(EV_KEY, evdev::KEY_ENTER, 1)]);
        assert_eq!(out[0], WmInputEvent::new(WM_EV_KEY, keycode::SHIFT as i32, 1, mods::SHIFT));
        assert_eq!(out[1], WmInputEvent::new(WM_EV_KEY, keycode::KEY_H as i32, 1, mods::SHIFT));
        // The right Shift still holds after the left one went up.
        assert_eq!(out[4], WmInputEvent::new(WM_EV_KEY, keycode::RETURN_KEY as i32, 1, mods::SHIFT));
        // Relative motion is clamped to the screen; wheel notches are 120 units each.
        let out = feed_all(&mut t, &[EvdevEvent::new(EV_REL, REL_X, 10_000), EvdevEvent::new(EV_REL, REL_WHEEL, -1), EvdevEvent::new(EV_SYN, 0, 0)]);
        assert_eq!(out[0].kind, WM_EV_POINTER_MOVE);
        assert_eq!((out[0].a, out[0].b), (639, 260));
        assert_eq!((out[1].kind, out[1].a, out[1].b), (WM_EV_SCROLL, 0, -120));
    }

    #[test]
    fn wm_evdev_hires_wheel_and_usb_touch_translation() {
        let ev = EvdevEvent::new;
        let syn = ev(EV_SYN, 0, 0);
        let mut t = EvdevTranslator::new(100, 100);
        // Notch counts alone still scroll 120 per notch.
        let out = feed_all(&mut t, &[ev(EV_REL, REL_WHEEL, 2), syn]);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_SCROLL, 0, 240, 0)], "low-res notches");
        // A hi-res mouse sends a quarter notch: the report scrolls by exactly that.
        let out = feed_all(&mut t, &[ev(EV_REL, REL_WHEEL_HI_RES, 30), syn]);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_SCROLL, 0, 30, 0)], "sub-notch scrolling");
        // The full notch arrives as both counts in one report: scrolled once, not twice.
        let out = feed_all(&mut t, &[ev(EV_REL, REL_WHEEL, -1), ev(EV_REL, REL_WHEEL_HI_RES, -120), ev(EV_REL, REL_HWHEEL, 1), ev(EV_REL, REL_HWHEEL_HI_RES, 120), syn]);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_SCROLL, 120, -120, 0)], "hi-res replaces the notch count of its report");
        let out = feed_all(&mut t, &[ev(EV_REL, REL_HWHEEL, 1), syn]);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_SCROLL, 120, 0, 0)], "the next report without hi-res counts notches again");

        // A USB touchscreen (usb_hid's order): BTN_TOUCH first, then the contact, then the
        // primary's ABS_X/Y on the 15-bit scale. One move to the touch, then the press there.
        let down = [
            ev(EV_KEY, BTN_TOUCH, 1),
            ev(EV_ABS, ABS_MT_SLOT, 0),
            ev(EV_ABS, ABS_MT_TRACKING_ID, 7),
            ev(EV_ABS, ABS_MT_POSITION_X, 16384),
            ev(EV_ABS, ABS_MT_POSITION_Y, 8192),
            ev(EV_ABS, ABS_X, 16384),
            ev(EV_ABS, ABS_Y, 8192),
            syn,
        ];
        let out = feed_all(&mut t, &down);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_POINTER_MOVE, 320, 120, 0), WmInputEvent::new(WM_EV_POINTER_BUTTON, button::LEFT, 1, 0)], "touch down clicks where it touches");
        // A second finger does not move the pointer; the first one drags it.
        let out = feed_all(&mut t, &[ev(EV_ABS, ABS_MT_SLOT, 1), ev(EV_ABS, ABS_MT_TRACKING_ID, 8), ev(EV_ABS, ABS_MT_POSITION_X, 0), ev(EV_ABS, ABS_MT_POSITION_Y, 0), syn]);
        assert!(out.is_empty(), "second contact ignored: {out:?}");
        let out = feed_all(&mut t, &[ev(EV_ABS, ABS_MT_SLOT, 0), ev(EV_ABS, ABS_MT_POSITION_X, 32767), ev(EV_ABS, ABS_X, 32767), syn]);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_POINTER_MOVE, 639, 120, 0)], "primary drag, right edge clamps");
        // Lifting both: one release, and no stray motion from the duplicate ABS_X/Y.
        let up = [ev(EV_KEY, BTN_TOUCH, 0), ev(EV_ABS, ABS_MT_SLOT, 0), ev(EV_ABS, ABS_MT_TRACKING_ID, -1), ev(EV_ABS, ABS_MT_SLOT, 1), ev(EV_ABS, ABS_MT_TRACKING_ID, -1), syn];
        let out = feed_all(&mut t, &up);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_POINTER_BUTTON, button::LEFT, 0, 0)], "touch up releases");
        // After the touch, a tablet's ABS_X/Y (0..65535) moves the pointer as before.
        let out = feed_all(&mut t, &[ev(EV_ABS, ABS_X, 32768), syn]);
        assert_eq!(out, vec![WmInputEvent::new(WM_EV_POINTER_MOVE, 320, 120, 0)], "absolute pointer unaffected");
    }

    #[test]
    fn alt_tab_and_focus_order() {
        let alt_tab = WmInputEvent::new(WM_EV_KEY, keycode::TAB as i32, 1, mods::ALT);
        assert!(is_alt_tab(&alt_tab));
        assert!(!is_alt_tab(&WmInputEvent::new(WM_EV_KEY, keycode::TAB as i32, 1, 0)));
        assert_eq!(next_focus(&[3, 5, 9], Some(9), false), Some(3));
        assert_eq!(next_focus(&[3, 5, 9], Some(3), true), Some(9));
        assert_eq!(next_focus(&[3, 5, 9], None, false), Some(3));
        assert_eq!(next_focus(&[], None, false), None);
    }
}
