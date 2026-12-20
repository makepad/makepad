//! Window manager input records shared with application hosts.

/// `a` = x, `b` = y. In the queue to the window manager: screen pixels; to an app: pixels of its
/// surface (its window's content area).
pub const WM_EV_POINTER_MOVE: u32 = 1;
/// `a` = button (`button::*`), `b` = down (0/1).
pub const WM_EV_POINTER_BUTTON: u32 = 2;
/// `a` = Makepad `KeyCode` ordinal (`input::keycode`), `b` = down (0/1).
pub const WM_EV_KEY: u32 = 3;
/// `a` = dx, `b` = dy, in 1/120 of a wheel notch.
pub const WM_EV_SCROLL: u32 = 4;
/// `a` = focused (0/1).
pub const WM_EV_FOCUS: u32 = 5;
/// `a` = width, `b` = height: the content area the surface should have now.
pub const WM_EV_RESIZE: u32 = 6;
pub const WM_EV_CLOSE: u32 = 7;
/// `a` = payload_id, `b` = byte_len (UTF-8 payload fetched via `mkp_wm_take_event_bytes`).
pub const WM_EV_TEXT_UTF8: u32 = 8;
/// `a` = payload_id, `b` = `(hl_start_u16 << 16) | hl_end_u16`.
pub const WM_EV_IME_PREEDIT: u32 = 9;
/// `a` = payload_id, `b` = byte_len.
pub const WM_EV_IME_COMMIT: u32 = 10;
/// `a` = 0, `b` = 0: active IME composition cancelled.
pub const WM_EV_IME_CANCEL: u32 = 11;
/// `a` = request_id_lo, `b` = payload_id.
pub const WM_EV_CLIPBOARD_READY: u32 = 12;

/// Pack IME preedit highlight byte range `(start, end)` into `WmInputEvent::b`.
pub const fn pack_ime_highlight(start: u16, end: u16) -> i32 {
    (((start as u32) << 16) | (end as u32)) as i32
}

/// Unpack IME preedit highlight byte range `(start, end)` from `WmInputEvent::b`.
pub const fn unpack_ime_highlight(b: i32) -> (u16, u16) {
    let bits = b as u32;
    ((bits >> 16) as u16, (bits & 0xFFFF) as u16)
}

/// Modifier bits of `WmInputEvent::mods` (Desk Link's `mods` + international/lock/repeat bits).
pub mod mods {
    pub const SHIFT: u32 = 1;
    pub const CONTROL: u32 = 2;
    pub const ALT: u32 = 4;
    pub const LOGO: u32 = 8;
    pub const ALTGR: u32 = 16;
    pub const CAPS_LOCK: u32 = 32;
    pub const NUM_LOCK: u32 = 64;
    pub const REPEAT: u32 = 128;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WmInputEvent {
    pub kind: u32,
    pub a: i32,
    pub b: i32,
    pub mods: u32,
    pub timestamp_ns: u64,
}

impl WmInputEvent {
    pub const fn new(kind: u32, a: i32, b: i32, mods: u32) -> Self {
        Self { kind, a, b, mods, timestamp_ns: 0 }
    }
}

const _: () = assert!(core::mem::size_of::<WmInputEvent>() == 24);
